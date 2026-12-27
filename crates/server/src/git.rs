use std::path::Path;
use std::time::Duration;

use crate::engine::sandbox::{self, BashSpec, SandboxMode};
use crate::store::App;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy)]
pub(crate) enum View {
    Status,
    Stat,
    Patch,
}

const CHECK: &str = r#"
git_read() {
    /usr/bin/git --no-pager --no-optional-locks -c core.fsmonitor=false \
        -c core.hooksPath=/dev/null -c submodule.recurse=false "$@"
}
if warning=$(git_read config --includes --name-only --get-regexp '^filter\.' 2>&1 >/dev/null); then
    exit 41
elif [[ $? != 1 || -n "$warning" ]]; then
    exit 42
fi
"#;

pub(crate) async fn inspect(app: &App, dir: &Path, view: View) -> Result<String, String> {
    let args = match view {
        View::Status => "status --short --ignore-submodules=dirty",
        View::Stat => "diff --no-ext-diff --no-textconv --ignore-submodules=dirty --stat",
        View::Patch => "diff --no-ext-diff --no-textconv --ignore-submodules=dirty",
    };
    let command = format!("{CHECK}git_read {args}");
    let spec = BashSpec {
        project: dir,
        command: &command,
        timeout: Duration::from_secs(10),
        allow_net: false,
        extra_masks: vec![
            app.cfg.data_dir.clone(),
            app.cfg.env_file.clone(),
            app.cfg.token_file.clone(),
        ],
        env: vec![
            (
                "GIT_CEILING_DIRECTORIES".into(),
                dir.parent().unwrap_or(dir).display().to_string(),
            ),
            ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
            ("GIT_CONFIG_GLOBAL".into(), "/dev/null".into()),
            ("GIT_TERMINAL_PROMPT".into(), "0".into()),
        ],
        ro_masks: Vec::new(),
        mode: SandboxMode::ReadOnly,
        toolchains: None,
        scratch: None,
        checks: None,
    };
    let result = sandbox::run(&app.shell_slots, spec, &CancellationToken::new()).await?;
    if !result.ok() {
        return Err(match result.code {
            Some(41) => {
                "Git preview disabled because the repository configures attribute filters".into()
            }
            Some(42) => "cannot inspect Git filters".into(),
            _ => format!("Git preview failed ({})", result.summary()),
        });
    }
    let mut out = String::new();
    if result.truncated {
        out.push_str("[git output incomplete or non-text bytes replaced]\n");
    }
    out.push_str(&result.stdout);
    if !result.stderr.is_empty() {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&result.stderr);
    }
    Ok(out)
}
