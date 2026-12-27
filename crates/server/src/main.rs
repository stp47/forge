use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use axum::serve::ListenerExt;
use forge_server::{App, Config, VERSION, bind, routes};
use tokio::signal::unix::{SignalKind, signal};
use tracing_subscriber::EnvFilter;

fn init_tracing() {
    let filter = EnvFilter::try_from_env("FORGE_LOG").unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_writer(std::io::stderr)
        .try_init();
}

fn instance_lock(dir: &Path) -> Result<std::fs::File, String> {
    let path = dir.join(".lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .open(&path)
        .map_err(|e| format!("cannot open the instance lock {}: {e}", path.display()))?;
    rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive)
        .map_err(|e| format!("another forge instance already owns {}: {e}", dir.display()))?;
    Ok(file)
}

fn main() -> ExitCode {
    if let Err(e) = rustix::thread::set_no_new_privs(true) {
        eprintln!("forge: cannot set PR_SET_NO_NEW_PRIVS: {e}");
        return ExitCode::FAILURE;
    }
    let mut args = std::env::args_os().skip(1);
    match (args.next().as_deref(), args.next().as_deref(), args.next()) {
        (None, None, None) => serve(),
        (Some(flag), input, None) if flag == "--check-config" && input.is_none_or(|v| v == "-") => {
            match Config::check_config(input.map(|_| std::io::stdin().lock())) {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("forge: {error}");
                    ExitCode::from(2)
                }
            }
        }
        _ => {
            eprintln!("usage: forge [--check-config [-]]");
            ExitCode::from(2)
        }
    }
}

#[tokio::main]
async fn serve() -> ExitCode {
    init_tracing();
    let cfg = match Config::from_env() {
        Ok(cfg) => Arc::new(cfg),
        Err(e) => {
            eprintln!("forge: {e}");
            return ExitCode::from(2);
        }
    };
    let _lock = match instance_lock(&cfg.data_dir) {
        Ok(file) => file,
        Err(e) => {
            eprintln!("forge: {e}");
            return ExitCode::FAILURE;
        }
    };
    let app = match App::load(cfg.clone()) {
        Ok(app) => app,
        Err(e) => {
            eprintln!("forge: {e}");
            return ExitCode::FAILURE;
        }
    };
    if let Err(error) = forge_server::engine::sandbox::cleanup_interrupted_checks(&cfg.data_dir) {
        tracing::warn!(%error, "cannot inspect interrupted subagent checks");
    }
    let listener = match bind::listener(cfg.bind) {
        Ok(listener) => listener,
        Err(e) => {
            eprintln!("forge: cannot listen on {}: {e}", cfg.bind);
            return ExitCode::FAILURE;
        }
    };
    if cfg.bind.ip().to_canonical().is_unspecified() {
        tracing::warn!(
            "listening on the wildcard address {}: the UI is reachable from every network",
            cfg.bind
        );
    }
    let model = app.default_model();
    tracing::info!(
        version = VERSION,
        bind = %cfg.bind,
        data_dir = %cfg.data_dir.display(),
        projects = %cfg.projects_dir.display(),
        static_dir = %cfg.static_dir.display(),
        token_source = %cfg.token_source,
        model = %model.model,
        reasoning_effort = %model.effort(),
        endpoint = %cfg.model.base_url,
        key = %cfg.model.key_source,
        sandbox = crate::sandbox_available(),
        toolchains = ?cfg.toolchains,
        shell_slots = cfg.limits.shell_slots,
        shells_per_agent = cfg.limits.shell_width(),
        "forge starting"
    );
    if cfg.model.api_key.is_empty() {
        tracing::warn!(
            "no model API key configured in {}. Authenticated endpoints will reject requests",
            cfg.model.key_source
        );
    }
    let flusher = {
        let app = app.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(300));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut eviction = tokio::time::interval(Duration::from_secs(30));
            loop {
                tokio::select! {
                    _ = eviction.tick() => app.evict_idle(),
                    _ = tick.tick() => {}
                    _ = app.flush_requested.notified() => {}
                }
                app.flush_all().await;
            }
        })
    };
    let listener = match tokio::net::TcpListener::from_std(listener) {
        Ok(listener) => listener,
        Err(e) => {
            eprintln!("forge: cannot adopt the listener: {e}");
            return ExitCode::FAILURE;
        }
    };
    let (stop, signal) = tokio::sync::oneshot::channel::<()>();
    let server = axum::serve(
        listener.tap_io(|tcp| {
            let _ = tcp.set_nodelay(true);
        }),
        routes::router(app.clone()),
    )
    .with_graceful_shutdown(async {
        let _ = signal.await;
    })
    .into_future();
    tokio::pin!(server);
    let served = tokio::select! {
        result = &mut server => {
            let clean = app.close_all().await;
            shutdown_result(result, clean)
        }
        _ = shutdown_signal() => {
            tracing::info!("shutdown requested");
            app.begin_shutdown();
            let _ = stop.send(());
            let drain = async {
                let (result, clean) = tokio::join!(&mut server, app.close_all());
                shutdown_result(result, clean)
            };
            tokio::time::timeout(Duration::from_secs(20), drain).await
                .unwrap_or_else(|_| Err(std::io::Error::other("shutdown deadline expired")))
        }
    };
    flusher.abort();
    let _ = flusher.await;
    if let Err(e) = app.shutdown_storage().await {
        tracing::error!("SQLite shutdown failed: {e}");
        return ExitCode::FAILURE;
    }
    match served {
        Ok(()) => {
            tracing::info!("forge stopped");
            ExitCode::SUCCESS
        }
        Err(e) => {
            tracing::error!("server error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn shutdown_result(served: std::io::Result<()>, clean: bool) -> std::io::Result<()> {
    served?;
    if !clean {
        return Err(std::io::Error::other(
            "some sessions did not shut down cleanly",
        ));
    }
    Ok(())
}

fn sandbox_available() -> bool {
    forge_server::engine::sandbox::available()
}

async fn shutdown_signal() {
    let mut term = signal(SignalKind::terminate()).ok();
    match term.as_mut() {
        Some(term) => {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
        }
        None => {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
}
