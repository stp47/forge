use std::collections::HashMap;
use std::path::Path as FsPath;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use bytes::Bytes;

use axum::body::Body;
use axum::extract::rejection::JsonRejection;
use axum::extract::{DefaultBodyLimit, FromRequest, Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use forge_protocol::{
    AgentStatus, ApiError, BootstrapResponse, CreateSessionRequest, DiffResponse, EventKind,
    LoginRequest, NewProjectRequest, OkResponse, PermissionBody, PromptAccepted, PromptBody,
    SessionStatus, SessionSummary, SlashBody, StatusResponse, TurnPhase,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::engine::agent::{self, Engine};

use crate::auth;
use crate::bus;
use crate::config::{self, MAX_BODY_BYTES, VERSION};
use crate::git::{self, View};
use crate::slash;
use crate::store::{App, RemoveError, Session};

mod files;

pub fn router(app: Arc<App>) -> Router {
    let api = Router::new()
        .route(
            "/auth",
            axum::routing::head(|| async { StatusCode::NO_CONTENT }),
        )
        .route("/bootstrap", get(bootstrap))
        .route("/status", get(status))
        .route("/projects", get(list_projects).post(create_project))
        .route("/projects/{project}/files", get(files::list))
        .route("/projects/{project}/download", get(files::download))
        .route("/sessions", get(list_sessions).post(create_session))
        .route("/sessions/{id}", get(session_detail).delete(session_delete))
        .route("/sessions/{id}/events", get(session_events))
        .route("/sessions/{id}/history", get(session_history))
        .route("/sessions/{id}/export", get(session_export))
        .route("/sessions/{id}/prompt", post(session_prompt))
        .route("/sessions/{id}/cancel", post(session_cancel))
        .route(
            "/sessions/{id}/permission/{req_id}",
            post(session_permission),
        )
        .route("/sessions/{id}/diff", get(session_diff))
        .route("/sessions/{id}/scratch/{*path}", get(session_scratch))
        .route("/slash", post(slash_endpoint))
        .route("/logout", post(logout))
        .route_layer(middleware::from_fn_with_state(
            app.clone(),
            auth::require_auth,
        ));

    Router::new()
        .route("/", get(index))
        .route("/assets/{version}/{*path}", get(versioned_asset))
        .route("/app.css", get(app_css))
        .route("/boot.js", get(boot_js))
        .route("/favicon.svg", get(favicon))
        .route("/pkg/{*path}", get(pkg_asset))
        .route("/font/{*path}", get(font_asset))
        .route("/api/login", post(login))
        .nest("/api", api)
        .method_not_allowed_fallback(|| async {
            json_error(StatusCode::METHOD_NOT_ALLOWED, "method not allowed")
        })
        .fallback(|| async { json_error(StatusCode::NOT_FOUND, "not found") })
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .layer(middleware::from_fn_with_state(app.clone(), admission_gate))
        .layer(middleware::from_fn(security_headers))
        .with_state(app)
}

const CSP: &str = "default-src 'self'; script-src 'self' 'wasm-unsafe-eval' 'sha256-DUv5zJbNygOILyZn/y5JsfJqzN7NajNnSpe5SLXpLRw='; style-src 'self' 'unsafe-inline'; img-src 'self' data:; font-src 'self'; connect-src 'self'; object-src 'none'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

async fn admission_gate(State(app): State<Arc<App>>, req: Request, next: Next) -> Response {
    if app.stopping.is_cancelled() {
        return json_error(StatusCode::SERVICE_UNAVAILABLE, "server stopping");
    }
    next.run(req).await
}

async fn security_headers(req: Request, next: Next) -> Response {
    let api = req.uri().path().starts_with("/api");
    let mut resp = next.run(req).await;
    let no_store = api || !resp.status().is_success();
    let headers = resp.headers_mut();
    if no_store && !headers.contains_key(header::CACHE_CONTROL) {
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    headers.insert("content-security-policy", HeaderValue::from_static(CSP));
    headers.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    headers.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    resp
}

const LOGIN_BODY_MAX: usize = 1024;

async fn login(State(app): State<Arc<App>>, req: Request) -> Response {
    if !auth::same_origin(req.headers(), app.cfg.cookie_secure) {
        return StatusCode::FORBIDDEN.into_response();
    }
    if !req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("application/json"))
    {
        return json_error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "expected application/json",
        );
    }
    let Ok(_slot) = app.browsers.login_slots.try_acquire() else {
        return json_error(StatusCode::TOO_MANY_REQUESTS, "login busy");
    };
    let (parts, upload) = req.into_parts();
    let upload = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        axum::body::to_bytes(upload, LOGIN_BODY_MAX),
    )
    .await;
    let body = match upload {
        Err(_) => return json_error(StatusCode::REQUEST_TIMEOUT, "body read timed out"),
        Ok(Err(_)) => return json_error(StatusCode::PAYLOAD_TOO_LARGE, "body too large"),
        Ok(Ok(bytes)) => match serde_json::from_slice::<LoginRequest>(&bytes) {
            Ok(body) => body,
            Err(_) => return json_error(StatusCode::BAD_REQUEST, "invalid JSON body"),
        },
    };
    if !auth::ct_eq(body.token.trim().as_bytes(), app.cfg.token.as_bytes()) {
        tokio::time::sleep(auth::FAILURE_DELAY).await;
        let mut resp = (
            StatusCode::UNAUTHORIZED,
            Json(ApiError::new("invalid token")),
        )
            .into_response();
        resp.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            HeaderValue::from_static("Bearer realm=\"forge\""),
        );
        return resp;
    }
    let Ok(key) = app.browsers.issue(auth::cookie_token(&parts.headers)) else {
        return internal("cannot create a browser session");
    };
    let cookie = auth::set_cookie(&key, auth::LIFETIME.as_secs(), app.cfg.cookie_secure);
    let Ok(mut value) = HeaderValue::from_str(&cookie) else {
        return internal("cannot set a session cookie");
    };
    value.set_sensitive(true);
    let mut resp = Json(OkResponse { ok: true }).into_response();
    resp.headers_mut().insert(header::SET_COOKIE, value);
    resp
}

async fn logout(State(app): State<Arc<App>>, headers: HeaderMap) -> Response {
    if let Some(key) = auth::cookie_token(&headers) {
        app.browsers.revoke(key);
    }
    let cookie = auth::set_cookie("", 0, app.cfg.cookie_secure);
    let mut resp = Json(OkResponse { ok: true }).into_response();
    if let Ok(value) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().insert(header::SET_COOKIE, value);
    } else {
        eprintln!("forge: could not build the logout cookie");
    }
    resp
}

async fn blocking_response<R: IntoResponse>(work: impl FnOnce() -> R + Send + 'static) -> Response {
    tokio::task::spawn_blocking(move || work().into_response())
        .await
        .unwrap_or_else(|e| {
            tracing::error!("request worker failed: {e}");
            internal("request worker failed")
        })
}

async fn bootstrap(State(app): State<Arc<App>>) -> Response {
    blocking_response(move || {
        Json(BootstrapResponse {
            version: VERSION.to_owned(),
            data_dir: app.cfg.data_dir.display().to_string(),
            projects: app.projects(),
            sessions: app.session_summaries(),
            commands: slash::catalog(),
            max_body_bytes: MAX_BODY_BYTES,
            prompt_limits: app.default_model().budget().prompt_limits(),
        })
    })
    .await
}

async fn status(State(app): State<Arc<App>>) -> Response {
    blocking_response(move || {
        let (live, running, waiting) = app.counts();

        let agent = app
            .all_sessions()
            .into_iter()
            .find_map(|s| agent_status(&s));
        Json(StatusResponse {
            version: VERSION.to_owned(),
            uptime_s: config::now_ms().saturating_sub(app.started) / 1000,
            sessions: live,
            live_sessions: live,
            running,
            waiting_permission: waiting,
            data_dir: app.cfg.data_dir.display().to_string(),
            toolchains: app
                .cfg
                .toolchains
                .as_deref()
                .and_then(config::disk_usage)
                .unwrap_or(forge_protocol::DiskUsage {
                    total_bytes: 0,
                    free_bytes: 0,
                }),
            projects: app.projects().into_iter().map(|p| p.name).collect(),
            storage_write_failures: app
                .storage_write_failures
                .load(std::sync::atomic::Ordering::Relaxed),
            agent,
        })
    })
    .await
}

fn agent_status(session: &Arc<Session>) -> Option<AgentStatus> {
    let (_, agent) = session.phase_and_agent();
    agent.map(|a: Arc<Engine>| AgentStatus {
        alive: !a.is_dead(),
        project: session.project.clone(),
        started_at: a.started_at,
        last_error: a.last_error(),
    })
}

async fn list_projects(State(app): State<Arc<App>>) -> Response {
    blocking_response(move || Json(app.projects())).await
}

async fn list_sessions(State(app): State<Arc<App>>) -> Response {
    blocking_response(move || Json(app.session_summaries())).await
}

async fn session_detail(State(app): State<Arc<App>>, Path(id): Path<String>) -> Response {
    let session = match lookup(&app, &id) {
        Ok(s) => s,
        Err(e) => return e,
    };
    let meta = session.meta();
    Json(serde_json::json!({
        "meta": meta,
        "pending": session.pending_permissions(),
        "commands": slash::catalog(),
        "agent": agent_status(&session),
    }))
    .into_response()
}

async fn session_delete(State(app): State<Arc<App>>, Path(id): Path<String>) -> Response {
    if !config::valid_session_id(&id) {
        return bad_request("invalid session id");
    }
    let task = tokio::spawn(async move { app.remove(&id).await });
    let Ok(result) = task.await else {
        return internal("session deletion interrupted");
    };
    match result {
        Ok(()) => Json(OkResponse { ok: true }).into_response(),
        Err(RemoveError::NotFound) => not_found("session not found"),
        Err(RemoveError::Busy(TurnPhase::WaitingPermission)) => {
            conflict("waiting for a permission decision")
        }
        Err(RemoveError::Busy(_)) => conflict("a turn is running"),
        Err(RemoveError::Io(e)) => internal(&e),
    }
}

async fn create_project(
    State(app): State<Arc<App>>,
    ApiJson(body): ApiJson<NewProjectRequest>,
) -> Response {
    blocking_response(move || match app.create_project(&body.name) {
        Ok(p) => (StatusCode::CREATED, Json(p)).into_response(),
        Err(e) => store_error(&e),
    })
    .await
}

async fn create_session(
    State(app): State<Arc<App>>,
    ApiJson(body): ApiJson<CreateSessionRequest>,
) -> Response {
    if !config::valid_project_name(&body.project) {
        return bad_request("invalid project name");
    }

    let session =
        match tokio::task::spawn_blocking(move || app.create_session(&body.project, body.title))
            .await
        {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => return store_error(&e),
            Err(_) => return internal("session creation interrupted"),
        };
    let mut resp = (
        StatusCode::CREATED,
        Json(SessionSummary::from_meta(&session.meta())),
    )
        .into_response();
    if let Ok(value) = HeaderValue::from_str(&format!("/api/sessions/{}", session.id)) {
        resp.headers_mut().insert(header::LOCATION, value);
    }
    resp
}

async fn session_prompt(
    State(app): State<Arc<App>>,
    Path(id): Path<String>,
    ApiJson(body): ApiJson<PromptBody>,
) -> Response {
    let session = match lookup(&app, &id) {
        Ok(s) => s,
        Err(e) => return e,
    };
    let text = body.text.trim();
    if text.is_empty() {
        return bad_request("empty prompt");
    }

    if !forge_protocol::prompt_fits_wire(text) {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(ApiError::new(format!(
                "prompt too large (max {} KiB)",
                forge_protocol::MAX_PROMPT_BYTES / 1024
            ))),
        )
            .into_response();
    }
    match slash::parse(text) {
        Some((name, args)) if slash::is_visible(&name) || slash::is_hidden(&name) => {
            if body.request_id.is_some() {
                return bad_request("request_id is only valid for prompts");
            }
            let result = slash::dispatch(&app, Some(session), name, args).await;
            return Json(result).into_response();
        }
        Some((name, _)) => return bad_request(&format!("unknown command /{name}")),
        None => {}
    }

    if session.failed() {
        return internal("storage unavailable for this session");
    }
    let text = if text.len() == body.text.len() {
        body.text
    } else {
        text.to_owned()
    };
    let request_id = body.request_id;
    if request_id
        .as_deref()
        .is_some_and(|key| key.len() != 32 || !key.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return bad_request("request_id must be 32 hexadecimal characters");
    }
    let admission = session.agent_init.clone().lock_owned().await;
    if let Some(key) = &request_id {
        match session.db.request(id.clone(), key.clone()).await {
            Ok(Some((seq, previous))) if previous == text => {
                return (
                    StatusCode::ACCEPTED,
                    Json(PromptAccepted {
                        seq,
                        status: session.phase(),
                    }),
                )
                    .into_response();
            }
            Ok(Some(_)) => return conflict("request_id already used for a different prompt"),
            Ok(None) => {}
            Err(e) => return internal(&e.to_string()),
        }
    }
    if app.stopping.is_cancelled() || session.is_deleted() {
        return conflict("session closing");
    }
    if forge_protocol::text_tokens(text.len()) > session.model().budget().input {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(ApiError::new(
                "prompt too large for the configured input budget",
            )),
        )
            .into_response();
    }
    let Some(mut guard) = TurnGuard::claim_request(&session, request_id.clone()) else {
        return conflict("session unavailable or a turn is already running");
    };
    let agent = match ensure_agent(&app, &session).await {
        Ok(a) => a,

        Err(e) => return (StatusCode::BAD_GATEWAY, Json(ApiError::new(e))).into_response(),
    };

    if session.is_closing() {
        agent.kill();
        session.take_agent();
        return conflict("session closed");
    }

    let task_session = session.clone();
    let (ack, accepted) = tokio::sync::oneshot::channel();
    let turn_id = guard.release();
    if session.is_closing() {
        session.finish_turn(turn_id);
        return conflict("session closed");
    }
    tokio::spawn(async move {
        if task_session.is_closing() {
            task_session.finish_turn(turn_id);
            return;
        }
        let slot = TurnSlot {
            session: task_session.clone(),
            turn_id: Some(turn_id),
        };
        let updates = match agent.context_updates().await {
            Ok(updates) => updates,
            Err(error) => {
                let _ = ack.send(Err(error));
                return;
            }
        };
        let seq = task_session.accept_request(text.clone(), request_id, updates.clone());
        if let Err(e) = task_session.commit().await {
            let _ = ack.send(Err(e));
            return;
        }
        drop(admission);
        let _ = ack.send(Ok(seq));
        match agent.prompt_accepted(turn_id, text, updates).await {
            Ok(stop) => {
                if stop != "end_turn" {
                    task_session.publish(EventKind::SystemNotice {
                        text: format!("turn ended: {stop}"),
                    });
                }
                slot.finish(stop == "end_turn");
            }
            Err(e) => {
                task_session.publish(EventKind::Error {
                    message: agent::clamp(&e),
                });
                slot.finish(false);
            }
        }
        let _ = task_session.commit().await;
    });
    let seq = match accepted.await {
        Ok(Ok(seq)) => seq,
        Ok(Err(e)) => return internal(&e),
        Err(_) => return internal("turn interrupted during admission"),
    };

    (
        StatusCode::ACCEPTED,
        Json(PromptAccepted {
            seq,
            status: SessionStatus::Running,
        }),
    )
        .into_response()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CancelBody {
    request_id: Option<String>,
    observed_seq: Option<u64>,
}

async fn session_cancel(
    State(app): State<Arc<App>>,
    Path(id): Path<String>,
    ApiJson(target): ApiJson<CancelBody>,
) -> Response {
    let session = match lookup(&app, &id) {
        Ok(s) => s,
        Err(e) => return e,
    };
    if !session.cancel_observed(target.request_id.as_deref(), target.observed_seq) {
        return conflict("nothing is running");
    }
    if let Err(e) = session.commit().await {
        return internal(&e);
    }
    Json(OkResponse { ok: true }).into_response()
}

async fn session_permission(
    State(app): State<Arc<App>>,
    Path((id, req_id)): Path<(String, String)>,
    ApiJson(body): ApiJson<PermissionBody>,
) -> Response {
    let session = match lookup(&app, &id) {
        Ok(s) => s,
        Err(e) => return e,
    };
    if !config::valid_request_id(&req_id) {
        return bad_request("invalid request id");
    }

    match session.resolve_permission(&req_id, body.option_id) {
        crate::store::Resolve::Done => {}
        crate::store::Resolve::Unknown => return not_found("permission request not found"),
        crate::store::Resolve::BadOption => {
            return bad_request("the agent did not offer that option");
        }
    }

    if let Err(e) = session.commit().await {
        return internal(&e);
    }
    Json(OkResponse { ok: true }).into_response()
}

async fn session_diff(State(app): State<Arc<App>>, Path(id): Path<String>) -> Response {
    let session = match lookup(&app, &id) {
        Ok(s) => s,
        Err(e) => return e,
    };
    let app_project = app.clone();
    let project = session.project.clone();
    let dir = match tokio::task::spawn_blocking(move || {
        let dir = app_project.project_dir(&project)?;
        let git = dir.join(".git").exists();
        Some((dir, git))
    })
    .await
    {
        Ok(Some((dir, true))) => dir,
        Ok(Some((_, false))) => return conflict("not a git repository"),
        Ok(None) => return not_found("project directory missing"),
        Err(_) => return internal("project lookup failed"),
    };
    let stat = match git::inspect(&app, &dir, View::Stat).await {
        Ok(stat) => stat,
        Err(e) => return conflict(&e),
    };
    let status = match git::inspect(&app, &dir, View::Status).await {
        Ok(status) => status,
        Err(e) => return conflict(&e),
    };
    Json(DiffResponse {
        project: session.project.clone(),
        stat,
        status,
    })
    .into_response()
}

const SCRATCH_MAX_BYTES: u64 = 8 * 1024 * 1024;

async fn session_scratch(
    State(app): State<Arc<App>>,
    Path((id, path)): Path<(String, String)>,
) -> Response {
    let session = match lookup(&app, &id) {
        Ok(s) => s,
        Err(e) => return e,
    };
    let Some(relative) = scratch_relative(&path) else {
        return not_found("scratch file not found");
    };
    let Some(mime) = scratch_mime(&relative) else {
        return not_found("scratch file not found");
    };
    blocking_response(move || {
        let Ok(scratch_root) = std::fs::canonicalize(app.cfg.data_dir.join("scratch")) else {
            return not_found("scratch file not found");
        };
        let Ok(root) = std::fs::canonicalize(scratch_root.join(&session.id)) else {
            return not_found("scratch file not found");
        };
        if root.parent() != Some(scratch_root.as_path())
            || root.file_name().and_then(|name| name.to_str()) != Some(session.id.as_str())
        {
            return not_found("scratch file not found");
        }
        let Ok(jail) = crate::engine::fs_jail::Jail::open(&root) else {
            return not_found("scratch file not found");
        };
        let Ok(bytes) = jail.read_bytes(&relative, SCRATCH_MAX_BYTES as usize) else {
            return not_found("scratch file not found");
        };
        Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, mime)
            .header(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))
            .body(Body::from(bytes))
            .unwrap_or_else(|_| not_found("scratch file not found"))
    })
    .await
}

#[derive(Deserialize)]
struct SlashQuery {
    #[serde(default)]
    session: Option<String>,
}

async fn slash_endpoint(
    State(app): State<Arc<App>>,
    Query(q): Query<SlashQuery>,
    ApiJson(body): ApiJson<SlashBody>,
) -> Response {
    let session = q.session.as_deref().and_then(|id| app.get(id));
    Json(slash::handle(&app, session, &body.command).await).into_response()
}

#[derive(Deserialize)]
struct HistoryQuery {
    before: Option<u64>,
    instance: Option<String>,
}

async fn session_history(
    State(app): State<Arc<App>>,
    Path(id): Path<String>,
    Query(query): Query<HistoryQuery>,
) -> Response {
    let session = match lookup(&app, &id) {
        Ok(s) => s,
        Err(e) => return e,
    };
    if query
        .instance
        .as_deref()
        .is_some_and(|id| id != session.db.instance)
    {
        return conflict("server restarted");
    }
    if !session.failed() {
        let _ = session.commit().await;
    }
    match session.db.page(id, query.before).await {
        Ok(mut page) => {
            if session.failed() {
                page.phase = TurnPhase::Idle;
                page.events
                    .retain(|e| !matches!(e.kind, EventKind::PermissionRequest { .. }));
            }
            Json(page).into_response()
        }
        Err(e) => internal(&format!("cannot load history: {e}")),
    }
}

async fn session_export(State(app): State<Arc<App>>, Path(id): Path<String>) -> Response {
    let session = match lookup(&app, &id) {
        Ok(s) => s,
        Err(e) => return e,
    };
    let through = if session.failed() {
        match session.db.cursor(id.clone()).await {
            Ok(seq) => seq,
            Err(e) => return internal(&e.to_string()),
        }
    } else {
        match session.commit().await {
            Ok(seq) => seq,
            Err(e) => return internal(&e),
        }
    };
    let stream =
        futures_util::stream::try_unfold((session, 0u64), move |(session, after)| async move {
            if after == through {
                return Ok::<_, std::io::Error>(None);
            }
            let events = session
                .events(after, through)
                .await
                .map_err(std::io::Error::other)?;
            let last = events
                .last()
                .ok_or_else(|| std::io::Error::other("missing events"))?
                .seq;
            let mut bytes = Vec::new();
            for event in events {
                serde_json::to_writer(&mut bytes, &event)?;
                bytes.push(b'\n');
            }
            Ok(Some((Bytes::from(bytes), (session, last))))
        });
    (
        [
            (header::CONTENT_TYPE, "application/x-ndjson".to_owned()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{id}.jsonl\""),
            ),
        ],
        Body::from_stream(stream),
    )
        .into_response()
}

#[derive(Deserialize)]
struct EventsQuery {
    #[serde(default)]
    after_seq: Option<String>,
    instance: Option<String>,
    #[serde(default)]
    http1: bool,
}

async fn session_events(
    State(app): State<Arc<App>>,
    Path(id): Path<String>,
    Query(q): Query<EventsQuery>,
    slots: Option<axum::Extension<auth::StreamSlots>>,
    headers: HeaderMap,
) -> Response {
    let session = match lookup(&app, &id) {
        Ok(s) => s,
        Err(e) => return e,
    };
    if q.instance
        .as_deref()
        .is_some_and(|id| id != session.db.instance)
    {
        return conflict("server restarted");
    }
    if session.failed() {
        return json_error(StatusCode::INSUFFICIENT_STORAGE, "session storage failed");
    }
    let parse = |v: &str| v.trim().parse::<u64>().ok();
    let after = headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .and_then(parse)
        .or_else(|| q.after_seq.as_deref().and_then(parse))
        .unwrap_or(0);
    let end = session.max_seq();
    if q.instance.is_some() && (after > end || end.saturating_sub(after) > 2048) {
        return conflict("refresh history");
    }
    let permit = slots
        .filter(|_| q.http1)
        .map(|axum::Extension(slots)| slots.0.try_acquire_owned());
    let mut resp = match permit {
        Some(Err(_)) => bus::replay_only(session, after.min(end)),
        slot => bus::sse(session, after.min(end), slot.and_then(Result::ok)),
    };

    resp.headers_mut()
        .insert("x-accel-buffering", HeaderValue::from_static("no"));
    resp
}

struct TurnSlot {
    session: Arc<Session>,
    turn_id: Option<u64>,
}

impl TurnSlot {
    fn finish(mut self, completed: bool) {
        if let Some(turn_id) = self.turn_id.take() {
            self.session.end_turn(turn_id, completed);
        }
    }
}

impl Drop for TurnSlot {
    fn drop(&mut self) {
        if let Some(turn_id) = self.turn_id.take() {
            self.session.finish_turn(turn_id);
        }
    }
}

struct TurnGuard {
    session: Arc<Session>,
    turn_id: Option<u64>,
}

impl TurnGuard {
    #[cfg(test)]
    fn claim(session: &Arc<Session>) -> Option<Self> {
        Self::claim_request(session, None)
    }

    fn claim_request(session: &Arc<Session>, request_id: Option<String>) -> Option<Self> {
        Some(Self {
            session: session.clone(),
            turn_id: Some(session.try_begin_request(request_id)?),
        })
    }

    fn release(&mut self) -> u64 {
        self.turn_id.take().expect("turn guard released twice")
    }
}

impl Drop for TurnGuard {
    fn drop(&mut self) {
        if let Some(turn_id) = self.turn_id {
            self.session.finish_turn(turn_id);
        }
    }
}

async fn ensure_agent(app: &Arc<App>, session: &Arc<Session>) -> Result<Arc<Engine>, String> {
    if let Some(agent) = session.agent() {
        if !agent.is_dead() {
            return Ok(agent);
        }

        if let Some(old) = session.take_agent() {
            old.kill();
        }
    }
    let agent = agent::spawn(app, session).await?;
    session.set_agent(Some(agent.clone()));
    Ok(agent)
}

fn not_found(message: &str) -> Response {
    (StatusCode::NOT_FOUND, Json(ApiError::new(message))).into_response()
}

#[allow(clippy::result_large_err)]
fn lookup(app: &Arc<App>, id: &str) -> Result<Arc<Session>, Response> {
    if !config::valid_session_id(id) {
        return Err(bad_request("invalid session id"));
    }
    app.get(id).ok_or_else(|| not_found("session not found"))
}

struct ApiJson<T>(T);

impl<T> FromRequest<Arc<App>> for ApiJson<T>
where
    T: serde::de::DeserializeOwned + Send,
{
    type Rejection = Response;

    async fn from_request(mut req: Request, state: &Arc<App>) -> Result<Self, Response> {
        let lease = req.extensions_mut().remove::<auth::Lease>();
        let read = tokio::time::timeout(
            std::time::Duration::from_secs(120),
            Json::<T>::from_request(req, state),
        );
        let unauthorized = || json_error(StatusCode::UNAUTHORIZED, "unauthorized");
        let revoked = async {
            match lease.clone() {
                Some(lease) => lease.ended().await,
                None => std::future::pending().await,
            }
        };
        let body = tokio::select! {
            biased;
            _ = state.stopping.cancelled() => return Err(json_error(StatusCode::SERVICE_UNAVAILABLE, "server stopping")),
            _ = revoked => return Err(unauthorized()),
            result = read => result,
        };
        if lease.is_some_and(|lease| !lease.active()) {
            return Err(unauthorized());
        }
        let Json(value) = body
            .map_err(|_| json_error(StatusCode::REQUEST_TIMEOUT, "request body timed out"))?
            .map_err(body_error)?;
        Ok(Self(value))
    }
}

fn body_error(e: JsonRejection) -> Response {
    let status = e.status();
    let text = match status {
        StatusCode::PAYLOAD_TOO_LARGE => "body too large".to_owned(),
        StatusCode::UNSUPPORTED_MEDIA_TYPE => "expected application/json".to_owned(),
        _ => e.body_text(),
    };
    json_error(status, &text)
}

fn json_error(status: StatusCode, text: &str) -> Response {
    (status, Json(ApiError::new(text))).into_response()
}

fn bad_request(message: &str) -> Response {
    (StatusCode::BAD_REQUEST, Json(ApiError::new(message))).into_response()
}

fn conflict(message: &str) -> Response {
    (StatusCode::CONFLICT, Json(ApiError::new(message))).into_response()
}

fn internal(message: &str) -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(ApiError::new(message)),
    )
        .into_response()
}

fn store_error(e: &str) -> Response {
    if e.starts_with("cannot ") {
        internal(e)
    } else {
        bad_request(e)
    }
}

#[derive(Clone)]
struct Encoded {
    bytes: Bytes,
    etag: String,
}

impl Encoded {
    fn new(raw: Vec<u8>) -> Self {
        let bytes = Bytes::from(raw);
        let digest = Sha256::digest(&bytes);
        let id = u128::from_be_bytes(digest[..16].try_into().unwrap());
        let etag = format!("\"{id:032x}\"");
        Self { bytes, etag }
    }
}

type FileStamp = Option<(std::time::SystemTime, u64, u64, i64, i64)>;
type Stamp = (FileStamp, FileStamp, FileStamp);

#[derive(Clone)]
struct Asset {
    identity: Encoded,
    gzip: Option<Encoded>,
    br: Option<Encoded>,
    stamp: Stamp,
}

fn assets() -> &'static Mutex<HashMap<PathBuf, Asset>> {
    static ASSETS: OnceLock<Mutex<HashMap<PathBuf, Asset>>> = OnceLock::new();
    ASSETS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn stat(path: &FsPath) -> FileStamp {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path).ok()?;
    Some((
        meta.modified().ok()?,
        meta.len(),
        meta.ino(),
        meta.ctime(),
        meta.ctime_nsec(),
    ))
}

fn stamps(full: &FsPath) -> Stamp {
    let mut gz = full.as_os_str().to_os_string();
    gz.push(".gz");
    let mut br = full.as_os_str().to_os_string();
    br.push(".br");
    (stat(full), stat(FsPath::new(&gz)), stat(FsPath::new(&br)))
}

fn asset(app: &Arc<App>, relative: &str) -> Option<Asset> {
    let joined = app.cfg.static_dir.join(relative);
    let stamp = stamps(&joined);
    if let Some(hit) = assets().lock().unwrap().get(&joined).cloned()
        && (hit.stamp == stamp || stamp.0.is_none())
    {
        return Some(hit);
    }
    let root = std::fs::canonicalize(&app.cfg.static_dir).ok()?;
    let full = std::fs::canonicalize(&joined).ok()?;
    if !full.starts_with(&root) || full == root {
        return None;
    }
    let raw = std::fs::read(&full).ok()?;
    let fresh = Asset {
        identity: Encoded::new(raw),
        gzip: packed_variant(&full, &root, "gz"),
        br: packed_variant(&full, &root, "br"),
        stamp,
    };
    if stamps(&joined) != stamp {
        return None;
    }
    {
        let mut cache = assets().lock().unwrap();
        if cache.len() >= 512 {
            cache.clear();
        }
        cache.insert(joined, fresh.clone());
    }
    Some(fresh)
}

fn packed_variant(full: &FsPath, root: &FsPath, extension: &str) -> Option<Encoded> {
    let mut name = full.as_os_str().to_os_string();
    name.push(".");
    name.push(extension);
    let packed = std::fs::canonicalize(PathBuf::from(name)).ok()?;
    if !packed.starts_with(root) || packed == root {
        return None;
    }
    let plain = std::fs::metadata(full).ok()?;
    let packed_stat = std::fs::metadata(&packed).ok()?;
    let fresh = match (packed_stat.modified().ok(), plain.modified().ok()) {
        (Some(encoded), Some(identity)) => encoded >= identity,
        _ => true,
    };
    if !fresh {
        eprintln!(
            "forge: {} predates the file it encodes, serving that file uncompressed (re-run scripts/build.sh)",
            packed.display()
        );
        return None;
    }
    std::fs::read(&packed).ok().map(Encoded::new)
}

#[derive(Default)]
struct Encodings {
    br: Option<f32>,
    gzip: Option<f32>,
    identity: Option<f32>,
    wildcard: Option<f32>,
}

impl Encodings {
    fn parse(headers: &HeaderMap) -> Self {
        let mut result = Self::default();
        for item in headers
            .get_all(header::ACCEPT_ENCODING)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|list| list.split(','))
        {
            let mut parts = item.split(';');
            let name = parts.next().unwrap_or_default().trim();
            let slot = if name.eq_ignore_ascii_case("gzip") || name.eq_ignore_ascii_case("x-gzip") {
                &mut result.gzip
            } else if name.eq_ignore_ascii_case("br") {
                &mut result.br
            } else if name.eq_ignore_ascii_case("identity") {
                &mut result.identity
            } else if name == "*" {
                &mut result.wildcard
            } else {
                continue;
            };
            let quality = parts.next().map_or(1.0, |param| {
                param
                    .split_once('=')
                    .filter(|(key, _)| key.trim().eq_ignore_ascii_case("q"))
                    .and_then(|(_, value)| value.trim().parse::<f32>().ok())
                    .filter(|q| (0.0..=1.0).contains(q))
                    .unwrap_or(0.0)
            });
            *slot = Some(slot.map_or(quality, |old| old.max(quality)));
        }
        result.br = result.br.or(result.wildcard);
        result.gzip = result.gzip.or(result.wildcard);
        if result.wildcard == Some(0.0) {
            result.identity.get_or_insert(0.0);
        }
        result
    }
}

async fn versioned_asset(
    State(app): State<Arc<App>>,
    Path((version, path)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    if version.len() != 32
        || !version.bytes().all(|c| c.is_ascii_hexdigit())
        || !(matches!(path.as_str(), "app.css" | "boot.js" | "favicon.svg")
            || path.starts_with("pkg/")
            || path.starts_with("font/"))
    {
        return not_found("unknown asset");
    }
    blocking_response(move || serve(&app, &path, Some(&version), &headers)).await
}

async fn index(State(app): State<Arc<App>>, headers: HeaderMap) -> Response {
    blocking_response(move || serve(&app, "index.html", None, &headers)).await
}

async fn app_css(State(app): State<Arc<App>>, headers: HeaderMap) -> Response {
    blocking_response(move || serve(&app, "app.css", None, &headers)).await
}

async fn boot_js(State(app): State<Arc<App>>, headers: HeaderMap) -> Response {
    blocking_response(move || serve(&app, "boot.js", None, &headers)).await
}

async fn favicon(State(app): State<Arc<App>>, headers: HeaderMap) -> Response {
    blocking_response(move || serve(&app, "favicon.svg", None, &headers)).await
}

async fn pkg_asset(
    State(app): State<Arc<App>>,
    Path(path): Path<String>,
    headers: HeaderMap,
) -> Response {
    blocking_response(move || serve_subdir(&app, "pkg", &path, &headers)).await
}

async fn font_asset(
    State(app): State<Arc<App>>,
    Path(path): Path<String>,
    headers: HeaderMap,
) -> Response {
    blocking_response(move || serve_subdir(&app, "font", &path, &headers)).await
}

fn safe_relative(path: &str) -> Option<String> {
    if path.is_empty()
        || path.contains("..")
        || path.starts_with('/')
        || path.contains('\\')
        || path.contains('\0')
    {
        return None;
    }
    let mut clean = String::with_capacity(path.len());
    for segment in path.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if !clean.is_empty() {
            clean.push('/');
        }
        clean.push_str(segment);
    }
    if clean.is_empty() {
        return None;
    }
    Some(clean)
}

fn serve_subdir(app: &Arc<App>, dir: &str, path: &str, req: &HeaderMap) -> Response {
    let Some(path) = safe_relative(path) else {
        return not_found("bad path");
    };
    serve(app, &format!("{dir}/{path}"), None, req)
}

fn serve(app: &Arc<App>, relative: &str, version: Option<&str>, req: &HeaderMap) -> Response {
    let Some(relative) = safe_relative(relative) else {
        return not_found("bad path");
    };
    let Some(asset) = asset(app, &relative) else {
        return not_found("asset not found");
    };
    if version.is_some_and(|v| v != asset.identity.etag.trim_matches('"')) {
        return not_found("asset version unavailable");
    }
    let mime = mime_of(&relative);
    let accept = Encodings::parse(req);
    let compressed = [
        (asset.gzip.as_ref(), accept.gzip, "gzip"),
        (asset.br.as_ref(), accept.br, "br"),
    ]
    .into_iter()
    .filter_map(|(variant, q, name)| Some((variant?, q?, name)))
    .filter(|(_, q, _)| *q > 0.0 && *q >= accept.identity.unwrap_or(0.0))
    .max_by(|a, b| a.1.total_cmp(&b.1));
    let (chosen, encoding) = if let Some((encoded, _, name)) = compressed {
        (encoded, Some(name))
    } else if accept.identity == Some(0.0) {
        return (
            StatusCode::NOT_ACCEPTABLE,
            [(header::VARY, "Accept-Encoding")],
        )
            .into_response();
    } else {
        (&asset.identity, None)
    };
    let etag = &chosen.etag;

    let cache = if version.is_some() {
        "public, max-age=31536000, immutable"
    } else {
        "public, max-age=0, must-revalidate"
    };
    let not_modified = req
        .get(header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|list| {
            list.split(',').any(|tag| {
                let tag = tag.trim();
                tag == "*" || tag == etag || tag.strip_prefix("W/") == Some(etag.as_str())
            })
        });
    let mut builder = Response::builder()
        .status(if not_modified {
            StatusCode::NOT_MODIFIED
        } else {
            StatusCode::OK
        })
        .header(header::CONTENT_TYPE, mime)
        .header(header::CACHE_CONTROL, cache)
        .header(header::ETAG, etag);
    builder = builder.header(header::VARY, "Accept-Encoding");
    if let Some(encoding) = encoding {
        builder = builder.header(header::CONTENT_ENCODING, encoding);
    }
    builder
        .body(if not_modified {
            Body::empty()
        } else {
            Body::from(chosen.bytes.clone())
        })
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn mime_of(path: &str) -> &'static str {
    match path.rsplit_once('.').map(|(_, ext)| ext) {
        Some("js") => "text/javascript; charset=utf-8",
        Some("wasm") => "application/wasm",
        Some("css") => "text/css; charset=utf-8",
        Some("html") => "text/html; charset=utf-8",
        Some("woff2") => "font/woff2",
        Some("svg") => "image/svg+xml",
        Some("json") => "application/json",
        Some("map") => "application/json",
        Some("png") => "image/png",
        Some("ico") => "image/x-icon",
        _ => "application/octet-stream",
    }
}

fn scratch_relative(path: &str) -> Option<String> {
    if path.is_empty() || path.starts_with('/') || path.contains('\\') || path.contains('\0') {
        return None;
    }
    let mut clean = String::with_capacity(path.len());
    for segment in path.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return None;
        }
        if !clean.is_empty() {
            clean.push('/');
        }
        clean.push_str(segment);
    }
    (!clean.is_empty()).then_some(clean)
}

fn scratch_mime(path: &str) -> Option<&'static str> {
    match path.rsplit_once('.').map(|(_, ext)| ext) {
        Some("png") => Some("image/png"),
        Some("jpg" | "jpeg") => Some("image/jpeg"),
        Some("gif") => Some("image/gif"),
        Some("webp") => Some("image/webp"),
        Some("txt" | "log") => Some("text/plain; charset=utf-8"),
        Some("md") => Some("text/markdown; charset=utf-8"),
        Some("json") => Some("application/json"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn app_with_static(data: &FsPath, projects: &FsPath, static_dir: &FsPath) -> Arc<App> {
        let mut cfg = crate::Config::for_test(data, projects);
        cfg.static_dir = static_dir.to_path_buf();
        App::load(Arc::new(cfg)).unwrap()
    }

    fn app() -> (tempfile::TempDir, tempfile::TempDir, Arc<App>) {
        let data = tempfile::tempdir().unwrap();
        let projects = tempfile::tempdir().unwrap();
        std::fs::create_dir(projects.path().join("demo")).unwrap();
        let app = app_with_static(data.path(), projects.path(), FsPath::new("static"));
        (data, projects, app)
    }

    fn static_fixture() -> (
        tempfile::TempDir,
        tempfile::TempDir,
        tempfile::TempDir,
        Arc<App>,
    ) {
        let data = tempfile::tempdir().unwrap();
        let projects = tempfile::tempdir().unwrap();
        let statics = tempfile::tempdir().unwrap();
        std::fs::create_dir(projects.path().join("demo")).unwrap();
        for (name, body) in [
            ("index.html", "<!doctype html><title>t</title>"),
            ("app.css", "body{}\n"),
        ] {
            std::fs::write(statics.path().join(name), body).unwrap();
        }
        std::fs::create_dir(statics.path().join("pkg")).unwrap();
        std::fs::write(statics.path().join("pkg/app.wasm"), b"\0asm").unwrap();
        std::fs::create_dir(statics.path().join("font")).unwrap();
        std::fs::write(statics.path().join("font/x.woff2"), b"wOF2").unwrap();
        let app = app_with_static(data.path(), projects.path(), statics.path());
        (data, projects, statics, app)
    }

    async fn get(
        app: &Arc<App>,
        uri: &str,
        if_none_match: Option<&str>,
    ) -> (StatusCode, HeaderMap, Vec<u8>) {
        get_enc(app, uri, if_none_match, None).await
    }

    async fn get_enc(
        app: &Arc<App>,
        uri: &str,
        if_none_match: Option<&str>,
        accept_encoding: Option<&str>,
    ) -> (StatusCode, HeaderMap, Vec<u8>) {
        use tower::ServiceExt;

        let mut req = axum::http::Request::builder().uri(uri);
        if let Some(tag) = if_none_match {
            req = req.header(header::IF_NONE_MATCH, tag);
        }
        if let Some(encoding) = accept_encoding {
            req = req.header(header::ACCEPT_ENCODING, encoding);
        }
        let resp = crate::router(app.clone())
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = http_body_util::BodyExt::collect(resp.into_body())
            .await
            .unwrap()
            .to_bytes();
        (status, headers, bytes.to_vec())
    }

    fn header_str(headers: &HeaderMap, name: &str) -> String {
        headers[name].to_str().unwrap().to_owned()
    }

    async fn get_auth(app: &Arc<App>, uri: &str) -> (StatusCode, HeaderMap, Vec<u8>) {
        use tower::ServiceExt;
        let resp = crate::router(app.clone())
            .oneshot(
                axum::http::Request::builder()
                    .uri(uri)
                    .header(header::AUTHORIZATION, "Bearer t")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = http_body_util::BodyExt::collect(resp.into_body())
            .await
            .unwrap()
            .to_bytes();
        (status, headers, bytes.to_vec())
    }

    #[tokio::test]
    async fn turn_guard_releases_the_slot_on_drop() {
        let (_d, _p, app) = app();
        let session = app.create_session("demo", None).unwrap();
        {
            let _guard = TurnGuard::claim(&session).expect("slot claimed");
            assert_eq!(session.phase(), TurnPhase::Running);
            assert!(
                TurnGuard::claim(&session).is_none(),
                "a second prompt must not claim the same slot"
            );
        }
        assert_eq!(session.phase(), TurnPhase::Idle);
        assert_eq!(session.meta().status, SessionStatus::Idle);
        assert!(
            TurnGuard::claim(&session).is_some(),
            "the dropped guard released the slot"
        );
    }

    #[tokio::test]
    async fn handed_off_turn_outlives_the_guard() {
        let (_d, _p, app) = app();
        let session = app.create_session("demo", None).unwrap();
        let mut guard = TurnGuard::claim(&session).expect("slot claimed");
        let turn_id = guard.release();
        drop(guard);
        assert_eq!(
            session.phase(),
            TurnPhase::Running,
            "the turn task owns the slot now"
        );
        assert!(session.finish_turn(turn_id));
        assert_eq!(session.phase(), TurnPhase::Idle);
    }

    #[test]
    fn static_paths_are_confined() {
        assert!(safe_relative("index.html").is_some());
        assert!(safe_relative("client.js").is_some());
        assert!(safe_relative("../etc/passwd").is_none());
        assert!(safe_relative("a/../../b").is_none());
        assert!(safe_relative("/abs").is_none());
        assert!(safe_relative("a\\b").is_none());
        assert!(safe_relative("").is_none());
    }

    #[test]
    fn mime_types() {
        assert_eq!(mime_of("x.wasm"), "application/wasm");
        assert_eq!(mime_of("x.woff2"), "font/woff2");
        assert_eq!(mime_of("x.js"), "text/javascript; charset=utf-8");
        assert_eq!(mime_of("nope"), "application/octet-stream");
    }

    #[tokio::test]
    async fn session_data_is_never_stored_by_a_shared_cache() {
        let (_d, _p, _s, app) = static_fixture();
        let session = app.create_session("demo", None).unwrap();
        for uri in [
            "/api/bootstrap".to_owned(),
            "/api/status".to_owned(),
            format!("/api/sessions/{}", session.id),
        ] {
            use tower::ServiceExt;
            let resp = crate::router(app.clone())
                .oneshot(
                    axum::http::Request::builder()
                        .uri(&uri)
                        .header(header::AUTHORIZATION, "Bearer t")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = resp.status();
            let headers = resp.headers().clone();
            assert_eq!(status, StatusCode::OK, "{uri}");
            assert_eq!(
                header_str(&headers, "cache-control"),
                "no-store",
                "{uri} must never reach a shared cache"
            );
        }
        let (status, headers, _) = get(&app, "/app.css", None).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            !header_str(&headers, "cache-control").contains("no-store"),
            "public assets stay cacheable"
        );
    }

    #[tokio::test]
    async fn static_assets_are_cached_and_validated() {
        let (_d, _p, statics, app) = static_fixture();
        let (status, headers, body) = get(&app, "/app.css", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, b"body{}\n");
        let etag = header_str(&headers, "etag");
        assert!(
            etag.starts_with('"') && etag.ends_with('"') && etag.len() > 3,
            "strong ETag expected, got {etag}"
        );
        let cache = header_str(&headers, "cache-control");
        assert_eq!(cache, "public, max-age=0, must-revalidate");
        assert!(!cache.contains("immutable"), "app.css has an unhashed URL");
        assert_eq!(header_str(&headers, "x-content-type-options"), "nosniff");
        assert_eq!(header_str(&headers, "referrer-policy"), "no-referrer");

        std::fs::remove_file(statics.path().join("app.css")).unwrap();
        let (status, headers, again) = get(&app, "/app.css", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(again, body);
        assert_eq!(header_str(&headers, "etag"), etag);

        let (status, headers, weak) = get(&app, "/app.css", Some(&format!("W/{etag}"))).await;
        assert_eq!(status, StatusCode::NOT_MODIFIED);
        assert!(weak.is_empty(), "304 carries no body");
        assert_eq!(header_str(&headers, "etag"), etag);

        let (status, headers, none) = get(&app, "/app.css", Some(&etag)).await;
        assert_eq!(status, StatusCode::NOT_MODIFIED);
        assert!(none.is_empty(), "a 304 carries no body");
        assert_eq!(header_str(&headers, "etag"), etag);
        assert_eq!(
            header_str(&headers, "cache-control"),
            "public, max-age=0, must-revalidate"
        );

        let (status, _, body) = get(&app, "/app.css", Some("\"0-0\"")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, b"body{}\n");
    }

    const PACKED_CSS: &[u8] = &[
        0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x03, 0x4b, 0xca, 0x4f, 0xa9, 0xac,
        0x4e, 0xce, 0xcf, 0xc9, 0x2f, 0xb2, 0x2a, 0x4a, 0x4d, 0xa9, 0xe5, 0x4a, 0x1a, 0x62, 0x7c,
        0x00, 0x12, 0xc1, 0xf8, 0xd8, 0xc0, 0x00, 0x00, 0x00,
    ];

    const BROTLI_CSS: &[u8] = b"brotli-representation";

    fn plain_css() -> Vec<u8> {
        b"body{color:red}\n".repeat(12)
    }

    #[tokio::test]
    async fn replacing_a_file_with_the_same_length_and_mtime_invalidates_cached_versions() {
        let (_d, _p, statics, app) = static_fixture();
        let path = statics.path().join("app.css");
        let mtime = path.metadata().unwrap().modified().unwrap();
        let (_, headers, _) = get(&app, "/app.css", None).await;
        let old = header_str(&headers, "etag");
        let url = format!("/assets/{}/app.css", old.trim_matches('"'));
        let next = path.with_extension("new");
        std::fs::write(&next, b"html{}\n").unwrap();
        std::fs::File::open(&next)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        std::fs::rename(next, path).unwrap();
        let (status, headers, body) = get(&app, "/app.css", Some(&old)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, b"html{}\n");
        assert_ne!(header_str(&headers, "etag"), old);
        let (status, headers, _) = get(&app, &url, Some(&old)).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(header_str(&headers, "cache-control"), "no-store");
    }

    #[test]
    fn encoding_negotiation() {
        fn headers(value: &str) -> HeaderMap {
            let mut map = HeaderMap::new();
            map.insert(
                header::ACCEPT_ENCODING,
                HeaderValue::from_str(value).unwrap(),
            );
            map
        }
        let accepts_gzip = |h: &HeaderMap| Encodings::parse(h).gzip.is_some_and(|q| q > 0.0);
        let mut repeated = headers("gzip");
        repeated.append(
            header::ACCEPT_ENCODING,
            HeaderValue::from_static("br, identity;q=0"),
        );
        let enc = Encodings::parse(&repeated);
        assert_eq!(
            (enc.gzip, enc.br, enc.identity),
            (Some(1.0), Some(1.0), Some(0.0))
        );
        assert!(!accepts_gzip(&headers("gzip;q=NaN")));
        assert!(!accepts_gzip(&headers("gzip;q=2")));
        assert!(accepts_gzip(&headers("gzip")));
        assert!(accepts_gzip(&headers("GZip")));
        assert!(accepts_gzip(&headers("deflate, gzip")));
        assert!(accepts_gzip(&headers("gzip;q=1.0")));
        assert!(accepts_gzip(&headers("gzip;q=0.001")));
        assert!(accepts_gzip(&headers("br, *")));
        assert!(accepts_gzip(&headers("*;q=0.5")));
        assert!(!accepts_gzip(&HeaderMap::new()));
        assert!(!accepts_gzip(&headers("identity")));
        assert!(!accepts_gzip(&headers("br, deflate")));
        assert!(Encodings::parse(&headers("BR")).br.is_some());
        assert!(
            Encodings::parse(&headers("br;q=0.001"))
                .br
                .is_some_and(|q| q > 0.0)
        );
        assert!(
            Encodings::parse(&headers("br;q=0"))
                .br
                .is_some_and(|q| q == 0.0)
        );
        assert!(Encodings::parse(&headers("gzip")).br.is_none());
        assert!(!accepts_gzip(&headers("gzip;q=0")));
        assert!(!accepts_gzip(&headers("gzip;q=0.000")));
        assert!(!accepts_gzip(&headers("gzip;q=bogus")));
        assert!(
            !accepts_gzip(&headers("gzip;q=0, *;q=1")),
            "an explicit refusal wins over the wildcard"
        );
        assert!(!accepts_gzip(&headers("*;q=0")));
    }

    #[tokio::test]
    async fn identity_preferences_and_refusals_apply_to_static_assets() {
        let (_d, _p, statics, app) = static_fixture();
        std::fs::write(statics.path().join("app.css.gz"), PACKED_CSS).unwrap();
        for value in ["br, identity;q=0", "*;q=0", "gzip;q=0, identity;q=0"] {
            let (status, headers, body) = get_enc(&app, "/app.css", None, Some(value)).await;
            assert_eq!(status, StatusCode::NOT_ACCEPTABLE);
            assert_eq!(header_str(&headers, "vary"), "Accept-Encoding");
            assert!(body.is_empty());
        }
        for value in ["gzip;q=0.1, identity", "*;q=0, identity;q=0.5"] {
            let (status, headers, body) = get_enc(&app, "/app.css", None, Some(value)).await;
            assert_eq!(status, StatusCode::OK);
            assert!(headers.get(header::CONTENT_ENCODING).is_none());
            assert_eq!(body, b"body{}\n");
        }
    }

    #[tokio::test]
    async fn gzip_is_negotiated_per_representation() {
        let (_d, _p, statics, app) = static_fixture();
        std::fs::write(statics.path().join("pkg/code.css"), plain_css()).unwrap();
        std::fs::write(statics.path().join("pkg/code.css.gz"), PACKED_CSS).unwrap();

        let (status, identity_headers, identity) = get(&app, "/pkg/code.css", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(identity, plain_css());
        assert_eq!(
            header_str(&identity_headers, "vary"),
            "Accept-Encoding",
            "a shared cache must key on the encoding"
        );
        assert!(identity_headers.get(header::CONTENT_ENCODING).is_none());

        let (status, headers, packed) = get_enc(&app, "/pkg/code.css", None, Some("gzip")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(packed, PACKED_CSS);
        assert_eq!(header_str(&headers, "content-encoding"), "gzip");
        assert_eq!(
            header_str(&headers, "content-type"),
            "text/css; charset=utf-8"
        );
        assert_eq!(header_str(&headers, "vary"), "Accept-Encoding");
        let packed_etag = header_str(&headers, "etag");
        let identity_etag = header_str(&identity_headers, "etag");
        assert_ne!(
            packed_etag, identity_etag,
            "the two representations must not share an ETag"
        );

        let (status, headers, body) =
            get_enc(&app, "/pkg/code.css", Some(&packed_etag), Some("gzip")).await;
        assert_eq!(status, StatusCode::NOT_MODIFIED);
        assert!(body.is_empty());
        assert_eq!(header_str(&headers, "content-encoding"), "gzip");

        let (status, _, body) =
            get_enc(&app, "/pkg/code.css", Some(&identity_etag), Some("gzip")).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "a tag from the other representation is not a match"
        );
        assert_eq!(body, PACKED_CSS);

        let (status, _, body) = get_enc(&app, "/pkg/code.css", None, Some("gzip;q=0")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, plain_css());
    }

    #[tokio::test]
    async fn brotli_is_negotiated_per_representation() {
        let (_d, _p, statics, app) = static_fixture();
        std::fs::write(statics.path().join("pkg/code.css"), plain_css()).unwrap();
        std::fs::write(statics.path().join("pkg/code.css.gz"), PACKED_CSS).unwrap();
        std::fs::write(statics.path().join("pkg/code.css.br"), BROTLI_CSS).unwrap();

        let (status, headers, body) = get_enc(&app, "/pkg/code.css", None, Some("br")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, BROTLI_CSS);
        assert_eq!(header_str(&headers, "content-encoding"), "br");
        assert_eq!(header_str(&headers, "vary"), "Accept-Encoding");
        let br_etag = header_str(&headers, "etag");

        let (_, headers, body) = get_enc(&app, "/pkg/code.css", None, Some("gzip")).await;
        assert_eq!(body, PACKED_CSS);
        assert_eq!(header_str(&headers, "content-encoding"), "gzip");
        assert_ne!(
            br_etag,
            header_str(&headers, "etag"),
            "the two packed forms must not share an ETag"
        );

        let (_, headers, body) =
            get_enc(&app, "/pkg/code.css", None, Some("gzip, deflate, br")).await;
        assert_eq!(header_str(&headers, "content-encoding"), "br");
        assert_eq!(
            body, BROTLI_CSS,
            "brotli is the smaller form and wins a tie"
        );

        let (_, headers, body) =
            get_enc(&app, "/pkg/code.css", None, Some("br;q=0.5, gzip;q=1.0")).await;
        assert_eq!(
            header_str(&headers, "content-encoding"),
            "gzip",
            "a lower q on brotli must be honoured"
        );
        assert_eq!(body, PACKED_CSS);

        let (_, headers, body) = get_enc(&app, "/pkg/code.css", None, Some("br;q=0")).await;
        assert_eq!(
            body,
            plain_css(),
            "an explicit refusal of every form means identity"
        );
        assert!(headers.get(header::CONTENT_ENCODING).is_none());

        let (status, headers, body) =
            get_enc(&app, "/pkg/code.css", Some(&br_etag), Some("br")).await;
        assert_eq!(status, StatusCode::NOT_MODIFIED);
        assert_eq!(header_str(&headers, "content-encoding"), "br");
        assert!(body.is_empty());

        let (status, _, body) = get_enc(&app, "/pkg/code.css", Some(&br_etag), Some("gzip")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body, PACKED_CSS,
            "a brotli tag does not validate the gzip form"
        );
    }

    #[tokio::test]
    async fn a_stale_gzip_variant_is_ignored() {
        let (_d, _p, statics, app) = static_fixture();
        std::fs::write(statics.path().join("pkg/gone.css.gz"), PACKED_CSS).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(statics.path().join("pkg/gone.css"), plain_css()).unwrap();

        let (status, headers, body) = get_enc(&app, "/pkg/gone.css", None, Some("gzip")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, plain_css(), "the newer identity file wins");
        assert!(headers.get(header::CONTENT_ENCODING).is_none());
        assert_eq!(header_str(&headers, "vary"), "Accept-Encoding");
    }

    #[tokio::test]
    async fn cache_policy_follows_url_stability() {
        let (_d, _p, _s, app) = static_fixture();
        for uri in ["/", "/pkg/app.wasm", "/font/x.woff2"] {
            let (status, headers, _) = get(&app, uri, None).await;
            assert_eq!(status, StatusCode::OK, "{uri}");
            assert_eq!(
                header_str(&headers, "cache-control"),
                "public, max-age=0, must-revalidate",
                "{uri}"
            );
            assert!(!header_str(&headers, "etag").is_empty(), "{uri}");
        }

        for name in ["app.css", "pkg/app.wasm", "font/x.woff2"] {
            let (_, plain, data) = get(&app, &format!("/{name}"), None).await;
            let tag = header_str(&plain, "etag");
            let url = format!("/assets/{}/{name}", tag.trim_matches('"'));
            let (status, headers, body) = get(&app, &url, None).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body, data);
            assert_eq!(
                header_str(&headers, "cache-control"),
                "public, max-age=31536000, immutable"
            );
            assert_eq!(
                get(&app, &url, Some(&tag)).await.0,
                StatusCode::NOT_MODIFIED
            );
            let mismatch = format!("/assets/{:032x}/{name}", 0);
            assert_eq!(
                get(&app, &mismatch, Some(&tag)).await.0,
                StatusCode::NOT_FOUND
            );
        }
    }

    #[tokio::test]
    async fn a_symlink_out_of_the_asset_tree_is_not_served() {
        let data = tempfile::tempdir().unwrap();
        let projects = tempfile::tempdir().unwrap();
        let statics = tempfile::tempdir().unwrap();
        std::fs::create_dir(statics.path().join("pkg")).unwrap();
        std::fs::write(statics.path().join("pkg/app.wasm"), b"\0asm").unwrap();
        let secret = data.path().join("web_token");
        std::fs::write(&secret, b"web-token").unwrap();
        std::os::unix::fs::symlink(&secret, statics.path().join("pkg/leak.wasm")).unwrap();
        let app = app_with_static(data.path(), projects.path(), statics.path());
        let (status, _, _) = get(&app, "/pkg/app.wasm", None).await;
        assert_eq!(status, StatusCode::OK);
        let (status, _, body) = get(&app, "/pkg/leak.wasm", None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(!body.starts_with(b"web-token"));
    }

    #[tokio::test]
    async fn missing_asset_is_not_cached() {
        let (_d, _p, statics, app) = static_fixture();
        let (status, _, _) = get(&app, "/pkg/late.wasm", None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        std::fs::write(statics.path().join("pkg/late.wasm"), b"\0asm").unwrap();
        let (status, headers, body) = get(&app, "/pkg/late.wasm", None).await;
        assert_eq!(status, StatusCode::OK, "a 404 must not be cached");
        assert_eq!(body, b"\0asm");
        assert_eq!(header_str(&headers, "content-type"), "application/wasm");
    }

    #[test]
    fn scratch_paths_are_confined() {
        assert_eq!(
            scratch_relative("shots/a.png").as_deref(),
            Some("shots/a.png")
        );
        assert!(scratch_relative("../a.png").is_none());
        assert!(scratch_relative("shots/../../a.png").is_none());
        assert!(scratch_relative("/etc/passwd").is_none());
        assert!(scratch_relative("shots//a.png").is_none());
        assert!(scratch_relative("a\0b").is_none());
        assert!(scratch_relative("").is_none());
        assert_eq!(scratch_mime("a.png"), Some("image/png"));
        assert_eq!(scratch_mime("a.jpeg"), Some("image/jpeg"));
        assert_eq!(scratch_mime("a.rs"), None);
        assert_eq!(scratch_mime("png"), None);
    }

    #[tokio::test]
    async fn project_file_http_edge_cases() {
        use tower::ServiceExt;
        let (_data, projects, app) = app();
        let demo = projects.path().join("demo");
        std::fs::write(demo.join("empty"), b"").unwrap();
        std::fs::write(demo.join("report.txt"), b"hello").unwrap();
        std::os::unix::fs::symlink("report.txt", demo.join("alias")).unwrap();
        for path in [
            "download?path=alias",
            "download?path=report.txt&zip=full",
            "files?path=report.txt",
        ] {
            let uri = format!("/api/projects/demo/{path}");
            assert_eq!(get_auth(&app, &uri).await.0, StatusCode::NOT_FOUND);
        }
        for path in [
            "download?path=",
            "download?path=&zip=unknown",
            "files?after=bad",
            "files?hidden=yes",
            "files?extra=1",
        ] {
            let uri = format!("/api/projects/demo/{path}");
            assert_eq!(get_auth(&app, &uri).await.0, StatusCode::BAD_REQUEST);
        }
        let (status, headers, body) =
            get_auth(&app, "/api/projects/demo/download?path=empty").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.is_empty());
        assert_eq!(headers[header::CONTENT_LENGTH], "0");
        let head = crate::router(app)
            .oneshot(
                axum::http::Request::head("/api/projects/demo/download?path=report.txt")
                    .header(header::AUTHORIZATION, "Bearer t")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(head.status(), StatusCode::OK);
        assert_eq!(head.headers()[header::CONTENT_LENGTH], "5");
        assert!(
            axum::body::to_bytes(head.into_body(), 0)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn project_downloads_preserve_bytes_and_require_login() {
        let (_data, projects, app) = app();
        let demo = projects.path().join("demo");
        let body = vec![0xA7; 2_000_003];
        std::fs::write(demo.join("deck + Ω.pdf"), &body).unwrap();
        for url in [
            "/api/projects/demo/files",
            "/api/projects/demo/download?path=deck%20%2B%20%CE%A9.pdf",
            "/api/projects/demo/download?path=&zip=full",
        ] {
            assert_eq!(get(&app, url, None).await.0, StatusCode::UNAUTHORIZED);
        }
        for path in ["../other", "%2Foutside", "dir%2F..%2Ffile", "abc%00def"] {
            for endpoint in ["files", "download"] {
                let uri = format!("/api/projects/demo/{endpoint}?path={path}");
                assert_eq!(get_auth(&app, &uri).await.0, StatusCode::BAD_REQUEST);
            }
        }
        let (status, headers, bytes) = get_auth(
            &app,
            "/api/projects/demo/download?path=deck%20%2B%20%CE%A9.pdf",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(bytes == body);
        assert_eq!(headers[header::CONTENT_TYPE], "application/octet-stream");
        assert_eq!(headers[header::CACHE_CONTROL], "no-store");
        assert_eq!(headers["x-content-type-options"], "nosniff");
        assert!(
            header_str(&headers, "content-disposition").ends_with("UTF-8''deck%20%2B%20%CE%A9.pdf")
        );
    }

    #[tokio::test]
    async fn revoking_browser_access_interrupts_archive_downloads() {
        use tower::ServiceExt;
        let (_data, _projects, app) = app();
        let key = app.browsers.issue(None).unwrap();
        let response = crate::router(app.clone())
            .oneshot(
                axum::http::Request::builder()
                    .uri("/api/projects/demo/download?path=&zip=full")
                    .header(header::COOKIE, format!("forge_token={key}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        app.browsers.revoke(&key);
        assert!(
            axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn project_files_filter_pages_and_archive_nested_rules() {
        use std::fs::{create_dir_all, write};
        use std::io::{Cursor, Read};

        let (_data, projects, app) = app();
        let demo = projects.path().join("demo");
        let sub = demo.join("notes");
        create_dir_all(sub.join("empty")).unwrap();
        create_dir_all(sub.join("build")).unwrap();
        create_dir_all(sub.join(".git")).unwrap();
        write(demo.join(".gitignore"), "*.tmp\n/notes/cache/\n").unwrap();
        write(sub.join(".gitignore"), "/build/\n!keep.tmp\n").unwrap();
        create_dir_all(sub.join("cache")).unwrap();
        for name in [
            "build/obj",
            ".git/config",
            "cache/file",
            "keep.tmp",
            "omit.tmp",
            ".hidden",
            "doc.typ",
        ] {
            write(sub.join(name), "ZIP content ".repeat(100)).unwrap();
        }
        std::os::unix::fs::symlink(sub.join("doc.typ"), sub.join("link")).unwrap();
        let listing =
            |bytes: &[u8]| serde_json::from_slice::<forge_protocol::ProjectFiles>(bytes).unwrap();
        let (_, _, bytes) = get_auth(&app, "/api/projects/demo/files?path=notes").await;
        let page = listing(&bytes);
        assert!(page.partial);
        assert!(page.source_available);
        for path in ["notes/cache", "notes/build", "notes/.git"] {
            let (_, _, bytes) =
                get_auth(&app, &format!("/api/projects/demo/files?path={path}")).await;
            assert!(!listing(&bytes).source_available);
            let (status, _, _) = get_auth(
                &app,
                &format!("/api/projects/demo/download?path={path}&zip=source"),
            )
            .await;
            assert_eq!(status, StatusCode::CONFLICT);
        }
        assert_eq!(
            page.entries
                .iter()
                .map(|e| e.name.as_str())
                .collect::<Vec<_>>(),
            ["build", "cache", "empty", "doc.typ", "keep.tmp", "omit.tmp"]
        );
        assert_eq!(page.entries[0].size, None);
        assert_eq!(page.entries[3].size, Some(1200));
        let (_, _, bytes) = get_auth(&app, "/api/projects/demo/files?path=notes&hidden=true").await;
        assert!(
            listing(&bytes)
                .entries
                .iter()
                .any(|entry| entry.name == ".hidden")
        );
        for (path, mode) in [("", "source"), ("notes", "source"), ("notes", "full")] {
            let (status, headers, bytes) = get_auth(
                &app,
                &format!("/api/projects/demo/download?path={path}&zip={mode}"),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(headers[header::CONTENT_TYPE], "application/zip");
            let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
            let prefix = if path.is_empty() { "notes/" } else { "" };
            let names = archive
                .file_names()
                .map(|n| n.unwrap().into_owned())
                .collect::<Vec<_>>();
            for name in ["empty/", "doc.typ", "keep.tmp", ".hidden"] {
                assert!(names.contains(&format!("{prefix}{name}")), "{names:?}");
            }
            assert!(!names.contains(&format!("{prefix}link")));
            for name in ["omit.tmp", "build/obj", "cache/file", ".git/config"] {
                assert_eq!(
                    names.contains(&format!("{prefix}{name}")),
                    mode == "full",
                    "{names:?}"
                );
            }
            let mut restored = String::new();
            archive
                .by_name(&format!("{prefix}doc.typ"))
                .unwrap()
                .read_to_string(&mut restored)
                .unwrap();
            assert_eq!(restored, "ZIP content ".repeat(100));
        }
    }

    fn scratch_file(app: &Arc<App>, id: &str, relative: &str, body: &[u8]) -> PathBuf {
        let dir = crate::store::ensure_scratch(&app.cfg.data_dir, id).unwrap();
        let path = dir.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, body).unwrap();
        path
    }

    #[tokio::test]
    async fn a_scratch_image_is_served_without_store_and_only_behind_auth() {
        let (_d, _p, app) = app();
        let session = app.create_session("demo", None).unwrap();
        scratch_file(&app, &session.id, "shots/a.png", b"\x89PNG\r\n\x1a\n");
        let uri = format!("/api/sessions/{}/scratch/shots/a.png", session.id);

        let (status, headers, body) = get_auth(&app, &uri).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(header_str(&headers, "content-type"), "image/png");
        assert_eq!(header_str(&headers, "cache-control"), "no-store");
        assert_eq!(body, b"\x89PNG\r\n\x1a\n");

        let (status, _, _) = get(&app, &uri, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "the route needs auth");
    }

    #[tokio::test]
    async fn a_scratch_path_cannot_leave_the_scratch_root() {
        let (data, _p, app) = app();
        let session = app.create_session("demo", None).unwrap();
        scratch_file(&app, &session.id, "shots/a.png", b"png");
        scratch_file(&app, &session.id, "shots/code.rs", b"fn main() {}");
        let root = crate::store::scratch_dir(data.path(), &session.id);
        let secret = data.path().join("private-data");
        std::fs::write(&secret, b"transcript-secret").unwrap();
        std::fs::create_dir_all(root.join("shots")).unwrap();
        std::os::unix::fs::symlink(&secret, root.join("shots/leak.png")).unwrap();

        let base = format!("/api/sessions/{}/scratch", session.id);
        for tail in [
            "../shots/a.png",
            "shots/../../shots/a.png",
            "%2e%2e/shots/a.png",
            "/etc/passwd",
            "//etc/forge/web_token",
            "shots/code.rs",
            "shots/missing.png",
            "shots/leak.png",
        ] {
            let uri = format!("{base}/{tail}");
            let (status, _, body) = get_auth(&app, &uri).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{uri}");
            assert!(
                !body.windows(17).any(|w| w == &b"transcript-secret"[..]),
                "{uri} leaked the transcript"
            );
        }

        let uri = format!("{base}/shots/a.png");
        let (status, _, _) = get_auth(&app, &uri).await;
        assert_eq!(status, StatusCode::OK, "the safe sibling still works");
    }

    #[tokio::test]
    async fn an_unknown_session_has_no_scratch() {
        let (_d, _p, app) = app();
        let (status, _, _) = get_auth(
            &app,
            "/api/sessions/0199c2a1-0000-0000-0000-000000000000/scratch/a.png",
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    fn make_fifo(path: &std::path::Path) {
        unsafe extern "C" {
            fn mkfifo(path: *const std::ffi::c_char, mode: u32) -> i32;
        }
        let c = std::ffi::CString::new(path.display().to_string()).unwrap();
        assert_eq!(unsafe { mkfifo(c.as_ptr(), 0o600) }, 0);
    }

    #[tokio::test]
    async fn a_fifo_in_the_scratch_dir_is_refused_without_blocking() {
        let (_d, _p, app) = app();
        let session = app.create_session("demo", None).unwrap();
        let dir = crate::store::scratch_dir(&app.cfg.data_dir, &session.id);
        std::fs::create_dir_all(&dir).unwrap();
        let fifo = dir.join("pipe.txt");
        make_fifo(&fifo);
        let uri = format!("/api/sessions/{}/scratch/pipe.txt", session.id);
        let served = tokio::time::timeout(std::time::Duration::from_secs(2), get_auth(&app, &uri))
            .await
            .expect("a FIFO must not block the handler");
        assert_eq!(served.0, StatusCode::NOT_FOUND);
        std::fs::remove_file(&fifo).unwrap();
    }

    #[tokio::test]
    async fn an_oversize_scratch_file_is_not_served() {
        let (_d, _p, app) = app();
        let session = app.create_session("demo", None).unwrap();
        let huge = vec![b'x'; SCRATCH_MAX_BYTES as usize + 1];
        scratch_file(&app, &session.id, "dump.txt", &huge);
        let uri = format!("/api/sessions/{}/scratch/dump.txt", session.id);
        let (status, _, _) = get_auth(&app, &uri).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
}
