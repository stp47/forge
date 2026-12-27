use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

pub const BWRAP: &str = "/usr/bin/bwrap";
pub const MAX_TIMEOUT_SECS: u64 = 86_400;
pub const MAX_CAPTURE_BYTES: usize = 256 * 1024;

const RUNTIME: &[&str] = &[
    "/bin",
    "/sbin",
    "/lib",
    "/lib32",
    "/lib64",
    "/libx32",
    "/etc/alternatives",
    "/etc/ld.so.cache",
    "/etc/passwd",
    "/etc/group",
    "/etc/hosts",
    "/etc/hostname",
    "/etc/nsswitch.conf",
    "/etc/resolv.conf",
    "/etc/services",
    "/etc/protocols",
    "/etc/localtime",
    "/etc/os-release",
    "/etc/ssl/certs",
    "/etc/ssl/openssl.cnf",
    "/etc/ca-certificates",
    "/etc/fonts",
    "/etc/java-17-openjdk",
    "/etc/java-21-openjdk",
    "/etc/mime.types",
    "/etc/terminfo",
];

#[derive(Debug, Clone)]
pub struct BashResult {
    pub code: Option<i32>,
    pub timed_out: bool,
    pub cancelled: bool,
    pub stdout: String,
    pub stderr: String,
    pub truncated: bool,
}

impl BashResult {
    #[must_use]
    pub fn ok(&self) -> bool {
        self.code == Some(0) && !self.timed_out && !self.cancelled
    }

    #[must_use]
    pub fn summary(&self) -> String {
        if self.cancelled {
            return "cancelled".to_owned();
        }
        if self.timed_out {
            return "timed out".to_owned();
        }
        match self.code {
            Some(0) => "ok".to_owned(),
            Some(c) => format!("exit {c}"),
            None => "killed by signal".to_owned(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SandboxMode {
    #[default]
    ReadWrite,
    ReadOnly,
}

#[derive(Debug, Clone)]
pub struct BashSpec<'a> {
    pub project: &'a Path,
    pub command: &'a str,
    pub timeout: Duration,
    pub allow_net: bool,
    pub env: Vec<(String, String)>,
    pub extra_masks: Vec<PathBuf>,
    pub ro_masks: Vec<PathBuf>,
    pub mode: SandboxMode,
    pub toolchains: Option<PathBuf>,
    pub scratch: Option<PathBuf>,
    pub checks: Option<Arc<CheckDir>>,
}

const CHECK_PREFIX: &str = ".forge-checks-";
const CHECK_RANDOM_LEN: usize = 16;

pub fn cleanup_interrupted_checks(parent: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(parent)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(suffix) = name.to_str().and_then(|s| s.strip_prefix(CHECK_PREFIX)) else {
            continue;
        };
        if suffix.len() != CHECK_RANDOM_LEN
            || !suffix.bytes().all(|b| b.is_ascii_alphanumeric())
            || !entry.file_type()?.is_dir()
        {
            continue;
        }
        if let Err(error) = std::fs::remove_dir_all(entry.path()) {
            tracing::warn!(%error,"cannot remove interrupted check directory");
        }
    }
    Ok(())
}

#[derive(Debug)]
pub struct CheckDir(Option<tempfile::TempDir>);

impl CheckDir {
    pub(crate) fn new(parent: &Path) -> Result<Self, String> {
        tempfile::Builder::new()
            .prefix(CHECK_PREFIX)
            .rand_bytes(CHECK_RANDOM_LEN)
            .tempdir_in(parent)
            .map(|dir| Self(Some(dir)))
            .map_err(|e| format!("cannot create a temporary check directory: {e}"))
    }

    fn path(&self) -> &Path {
        self.0.as_ref().expect("live check directory").path()
    }
}

impl Drop for CheckDir {
    fn drop(&mut self) {
        let Some(dir) = self.0.take() else {
            return;
        };
        let clean = move || {
            if let Err(e) = dir.close() {
                tracing::warn!("cannot remove check directory: {e}");
            }
        };
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn_blocking(clean);
        } else {
            clean();
        }
    }
}

pub(crate) fn configured_toolchains(value: Option<String>) -> Result<Option<PathBuf>, String> {
    let path = Path::new(value.as_deref().unwrap_or("/toolchains"));
    if value.is_none()
        && !path
            .try_exists()
            .map_err(|e| format!("cannot inspect /toolchains: {e}"))?
    {
        return Ok(None);
    }
    if !path.is_absolute() || path.as_os_str().as_encoded_bytes().contains(&b':') {
        return Err("FORGE_TOOLCHAINS_DIR must be an absolute path without ':'".into());
    }
    toolchains_at(path)
        .filter(|root| root.to_str().is_some_and(|s| !s.contains(':')))
        .map(Some)
        .ok_or_else(|| {
            format!(
                "FORGE_TOOLCHAINS_DIR {} is missing or not an eligible toolchain directory",
                path.display()
            )
        })
}

#[must_use]
pub fn toolchains_at(raw: &Path) -> Option<PathBuf> {
    let path = std::fs::canonicalize(raw).ok()?;
    if !path.is_dir() || path == Path::new("/") {
        return None;
    }
    if !toolchains_ok(&path) {
        return None;
    }
    Some(path)
}

fn toolchains_ok(path: &Path) -> bool {
    if PROTECTED.iter().any(|p| path == Path::new(p)) {
        return false;
    }
    const SYSTEM: [&str; 11] = [
        "/proc", "/sys", "/dev", "/tmp", "/run", "/boot", "/root", "/etc", "/var", "/home", "/usr",
    ];
    !SYSTEM.iter().any(|p| path.starts_with(p))
}

fn sandbox_path(toolchains: Option<&Path>) -> String {
    let base = default_path();
    let Some(root) = toolchains else {
        return base;
    };
    let mut parts: Vec<String> = [
        "mise/data/shims",
        "bin",
        "jdk/current/bin",
        "rust/cargo/bin",
        "go/gopath/bin",
        "python/bin",
        "node/bin",
        "android/cmdline-tools/latest/bin",
        "android/platform-tools",
    ]
    .iter()
    .map(|suffix| root.join(suffix).display().to_string())
    .collect();
    for entry in base.split(':') {
        if !entry.is_empty() && !parts.iter().any(|kept| kept == entry) {
            parts.push(entry.to_owned());
        }
    }
    parts.join(":")
}

fn toolchain_env(root: &Path) -> Vec<(String, String)> {
    let at = |suffix: &str| root.join(suffix).display().to_string();
    vec![
        ("TOOLCHAINS_DIR".to_owned(), root.display().to_string()),
        ("XDG_CACHE_HOME".to_owned(), root.display().to_string()),
        ("CARGO_HOME".to_owned(), at("rust/cargo")),
        ("RUSTUP_HOME".to_owned(), at("rust/rustup")),
        ("GOPATH".to_owned(), at("go/gopath")),
        ("PYTHONUSERBASE".to_owned(), at("python")),
        ("npm_config_prefix".to_owned(), at("node")),
        ("npm_config_cache".to_owned(), at("node/cache")),
        ("JAVA_HOME".to_owned(), at("jdk/current")),
        ("ANDROID_HOME".to_owned(), at("android")),
        ("MISE_DATA_DIR".to_owned(), at("mise/data")),
        ("MISE_CACHE_DIR".to_owned(), at("mise/cache")),
        ("MISE_CONFIG_DIR".to_owned(), at("mise/config")),
        ("MISE_STATE_DIR".to_owned(), at("mise/state")),
        ("MISE_YES".to_owned(), "1".to_owned()),
    ]
}

#[must_use]
pub fn available() -> bool {
    Path::new(BWRAP).is_file()
}

fn home_path() -> PathBuf {
    PathBuf::from("/tmp/home")
}

fn writable_binds(spec: &BashSpec<'_>) -> Result<Vec<PathBuf>, String> {
    let mut out = Vec::new();
    match spec.mode {
        SandboxMode::ReadWrite => {
            if let Some(toolchains) = &spec.toolchains
                && *toolchains != spec.project
            {
                out.push(toolchains.clone());
            }
            if let Some(scratch) = &spec.scratch {
                out.push(plain_dir(scratch)?);
            }
        }
        SandboxMode::ReadOnly => {}
    }
    for bind in &out {
        if spec.extra_masks.iter().any(|mask| mask.starts_with(bind)) {
            return Err(format!(
                "refusing to bind {}: it overlaps a masked path",
                bind.display()
            ));
        }
    }
    Ok(out)
}

fn plain_dir(dir: &Path) -> Result<PathBuf, String> {
    match std::fs::symlink_metadata(dir) {
        Ok(meta) if meta.file_type().is_symlink() => {
            std::fs::remove_file(dir)
                .map_err(|e| format!("cannot replace the link at {}: {e}", dir.display()))?;
        }
        Ok(meta) if !meta.is_dir() => {
            std::fs::remove_file(dir)
                .map_err(|e| format!("cannot replace {}: {e}", dir.display()))?;
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("cannot inspect {}: {e}", dir.display())),
    }
    private_dir(dir)?;
    let resolved = dir
        .canonicalize()
        .map_err(|e| format!("cannot resolve {}: {e}", dir.display()))?;
    let parent = dir
        .parent()
        .ok_or_else(|| format!("{} has no parent", dir.display()))?
        .canonicalize()
        .map_err(|e| format!("cannot resolve the parent of {}: {e}", dir.display()))?;
    if resolved != dir
        || resolved.parent() != Some(parent.as_path())
        || resolved.file_name() != dir.file_name()
        || !resolved.is_dir()
    {
        return Err(format!(
            "refusing to mount {}: it is not a plain directory",
            dir.display()
        ));
    }
    Ok(resolved)
}

fn private_dir(dir: &Path) -> Result<(), String> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|e| format!("cannot create {}: {e}", dir.display()))
}

fn build_command(spec: &BashSpec<'_>) -> Result<Command, String> {
    if let Some(root) = &spec.toolchains
        && (!root.is_dir() || root.canonicalize().as_ref().ok() != Some(root))
    {
        return Err(format!(
            "configured toolchains directory {} changed or is unavailable",
            root.display()
        ));
    }
    let binds = writable_binds(spec)?;
    let mut cmd = Command::new(BWRAP);
    cmd.env_clear()
        .arg("--die-with-parent")
        .arg("--new-session")
        .arg("--unshare-user")
        .arg("--unshare-pid")
        .arg("--unshare-ipc")
        .arg("--unshare-uts")
        .arg("--unshare-cgroup-try")
        .arg("--cap-drop")
        .arg("ALL");
    if !spec.allow_net || spec.mode == SandboxMode::ReadOnly {
        cmd.arg("--unshare-net");
    }
    cmd.arg("--clearenv")
        .arg("--ro-bind")
        .arg("/usr")
        .arg("/usr");
    for path in RUNTIME {
        cmd.arg("--ro-bind-try").arg(path).arg(path);
    }
    cmd.arg("--dev")
        .arg("/dev")
        .arg("--proc")
        .arg("/proc")
        .arg("--tmpfs")
        .arg("/tmp")
        .arg("--dir")
        .arg(home_path());
    let project = spec.project;
    if !project.is_absolute()
        || project == Path::new("/")
        || project.is_symlink()
        || project
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        return Err("invalid or replaced project directory".into());
    }
    match spec.mode {
        SandboxMode::ReadOnly => {
            cmd.arg("--ro-bind").arg(project).arg(project);
        }
        SandboxMode::ReadWrite => {
            cmd.arg("--bind").arg(project).arg(project);
        }
    }
    if spec.mode == SandboxMode::ReadOnly
        && let Some(root) = &spec.toolchains
    {
        cmd.arg("--ro-bind").arg(root).arg(root);
    }
    for mask in &spec.extra_masks {
        push_mask(&mut cmd, mask, spec.project);
    }
    for bind in &binds {
        cmd.arg("--bind").arg(bind).arg(bind);
    }
    for mask in &spec.ro_masks {
        if mask.starts_with(project) {
            push_read_only(&mut cmd, mask, project);
        }
    }
    cmd.arg("--chdir")
        .arg(project)
        .arg("--setenv")
        .arg("PATH")
        .arg(sandbox_path(spec.toolchains.as_deref()))
        .arg("--setenv")
        .arg("HOME")
        .arg(home_path())
        .arg("--setenv")
        .arg("LANG")
        .arg("C.UTF-8")
        .arg("--setenv")
        .arg("TERM")
        .arg("dumb")
        .arg("--setenv")
        .arg("FORGE_SANDBOX")
        .arg("1");
    if let Some(t) = &spec.toolchains {
        for (key, value) in toolchain_env(t) {
            cmd.arg("--setenv").arg(key).arg(value);
        }
    }
    if spec.mode == SandboxMode::ReadWrite
        && let Some(scratch) = &spec.scratch
    {
        cmd.arg("--setenv").arg("FORGE_SCRATCH").arg(scratch);
    }
    for (k, v) in &spec.env {
        if k.is_empty() || k.contains('=') {
            continue;
        }
        cmd.arg("--setenv").arg(k).arg(v);
    }
    if let Some(checks) = &spec.checks {
        if spec.mode != SandboxMode::ReadOnly {
            return Err("only a read-only shell accepts a checks directory".into());
        }
        cmd.arg("--bind")
            .arg(checks.path())
            .arg("/tmp/forge-checks");
        for (name, value) in [
            ("FORGE_CHECKS", "/tmp/forge-checks"),
            ("CARGO_TARGET_DIR", "/tmp/forge-checks/target"),
            ("CARGO_NET_OFFLINE", "true"),
            ("XDG_CACHE_HOME", "/tmp/forge-checks/cache"),
            ("PYTHONPYCACHEPREFIX", "/tmp/forge-checks/pycache"),
            ("GOCACHE", "/tmp/forge-checks/go-build"),
            ("npm_config_cache", "/tmp/forge-checks/npm-cache"),
        ] {
            cmd.arg("--setenv").arg(name).arg(value);
        }
    }
    cmd.arg("--remount-ro")
        .arg("/")
        .arg("--")
        .arg("/bin/bash")
        .arg("--noprofile")
        .arg("--norc")
        .arg("-c")
        .arg(spec.command);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    cmd.process_group(0);
    Ok(cmd)
}

const PROTECTED: [&str; 12] = [
    "/",
    "/etc",
    "/usr",
    "/bin",
    "/sbin",
    "/lib",
    "/lib64",
    "/var",
    "/root",
    "/home",
    "/projects",
    "/opt",
];

fn push_mask(cmd: &mut Command, mask: &Path, project: &Path) {
    if !mask.is_absolute() || !mask.exists() || project.starts_with(mask) {
        return;
    }
    let text = mask.to_string_lossy();
    if PROTECTED.contains(&text.as_ref()) {
        return;
    }
    if mask.is_dir() {
        cmd.arg("--tmpfs").arg(mask);
    } else {
        cmd.arg("--ro-bind").arg("/dev/null").arg(mask);
    }
}

fn push_read_only(cmd: &mut Command, mask: &Path, project: &Path) {
    if !mask.is_absolute() || !mask.exists() || project.starts_with(mask) || !mask.is_dir() {
        return;
    }
    cmd.arg("--ro-bind").arg(mask).arg(mask);
}

fn default_path() -> String {
    "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".to_owned()
}

struct Running(tokio::process::Child);

impl Running {
    fn stop(&mut self) {
        if let Some(pid) = self
            .0
            .id()
            .and_then(|id| rustix::process::Pid::from_raw(id as i32))
        {
            let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
            let _ = self.0.start_kill();
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.stop();
    }
}

const CLEANUP: Duration = Duration::from_secs(3);

#[derive(Default)]
struct Capture {
    bytes: Vec<u8>,
    omitted: u64,
}

impl Capture {
    fn push(&mut self, data: &[u8]) {
        let n = data.len().min(MAX_CAPTURE_BYTES - self.bytes.len());
        self.bytes.extend_from_slice(&data[..n]);
        let mut rest = &data[n..];
        let half = MAX_CAPTURE_BYTES / 2;
        while !rest.is_empty() {
            let pos = self.omitted as usize % half;
            let n = rest.len().min(half - pos);
            self.bytes[half + pos..half + pos + n].copy_from_slice(&rest[..n]);
            self.omitted += n as u64;
            rest = &rest[n..];
        }
    }

    async fn drain(
        &mut self,
        mut reader: impl tokio::io::AsyncRead + Unpin,
    ) -> std::io::Result<()> {
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            let n = reader.read(&mut buf).await?;
            if n == 0 {
                return Ok(());
            }
            self.push(&buf[..n]);
        }
    }

    fn finish(mut self) -> (String, bool) {
        let half = MAX_CAPTURE_BYTES / 2;
        if self.omitted > 0 {
            self.bytes[half..].rotate_left(self.omitted as usize % half);
            let marker = format!("\n[... {} bytes omitted ...]\n", self.omitted);
            self.bytes.splice(half..half, marker.bytes());
        }
        let mut changed = self.omitted != 0;
        let mut text = String::from_utf8(self.bytes).unwrap_or_else(|e| {
            changed = true;
            String::from_utf8_lossy(e.as_bytes()).into_owned()
        });
        if text.contains('\0') {
            changed = true;
            text = text.replace('\0', "␀");
        }
        if text.len() > MAX_CAPTURE_BYTES + 128 {
            let head = text.floor_char_boundary(half);
            let tail = text.ceil_char_boundary(text.len() - half);
            text.replace_range(head..tail, "\n[... non-text output clipped ...]\n");
            changed = true;
        }
        (text, changed)
    }
}

fn interrupted(cancelled: bool) -> BashResult {
    BashResult {
        code: None,
        timed_out: !cancelled,
        cancelled,
        stdout: String::new(),
        stderr: "[command did not start]\n".to_owned(),
        truncated: false,
    }
}

pub(crate) async fn run(
    slots: &Arc<Semaphore>,
    spec: BashSpec<'_>,
    cancel: &CancellationToken,
) -> Result<BashResult, String> {
    run_with_start(slots, spec, cancel, || {}).await
}

pub(super) async fn run_with_start(
    slots: &Arc<Semaphore>,
    spec: BashSpec<'_>,
    cancel: &CancellationToken,
    on_start: impl FnOnce() + Send,
) -> Result<BashResult, String> {
    if spec.command.trim().is_empty() {
        return Err("empty command".into());
    }
    let timeout = spec.timeout.clamp(
        Duration::from_secs(1),
        Duration::from_secs(MAX_TIMEOUT_SECS),
    );
    let deadline = tokio::time::Instant::now() + timeout;
    let slot = tokio::select! {
        biased;
        () = cancel.cancelled() => return Ok(interrupted(true)),
        () = tokio::time::sleep_until(deadline) => return Ok(interrupted(false)),
        ready = slots.clone().acquire_owned() => ready.map_err(|_| "shell service closed")?,
    };
    if !available() {
        return Err(format!(
            "{BWRAP} is missing: the shell tool refuses to run commands outside a sandbox"
        ));
    }
    if cancel.is_cancelled() {
        return Ok(interrupted(true));
    }
    let mut cmd = build_command(&spec)?;
    if tokio::time::Instant::now() >= deadline {
        return Ok(interrupted(false));
    }
    if cancel.is_cancelled() {
        return Ok(interrupted(true));
    }
    let child = Running(
        cmd.spawn()
            .map_err(|e| format!("cannot start {BWRAP}: {e}"))?,
    );
    let task = AbortOnDropHandle::new(tokio::spawn(monitor(child, slot, cancel.clone(), deadline)));
    on_start();
    task.await
        .map_err(|e| format!("shell monitor failed: {e}"))?
}

#[cfg(test)]
async fn bash(spec: BashSpec<'_>, cancel: &CancellationToken) -> Result<BashResult, String> {
    run(&Arc::new(Semaphore::new(1)), spec, cancel).await
}

async fn monitor(
    mut child: Running,
    _slot: OwnedSemaphorePermit,
    cancel: CancellationToken,
    until: tokio::time::Instant,
) -> Result<BashResult, String> {
    let stdout = child.0.stdout.take().ok_or("missing shell stdout")?;
    let stderr = child.0.stderr.take().ok_or("missing shell stderr")?;
    let mut out = Capture::default();
    let mut err = Capture::default();
    let mut timed_out = false;
    let mut cancelled = false;
    let mut incomplete = false;
    let status;
    {
        let pipes = async { tokio::try_join!(out.drain(stdout), err.drain(stderr)) };
        tokio::pin!(pipes);
        let deadline = tokio::time::sleep_until(until);
        tokio::pin!(deadline);
        let mut drained = false;
        let exit = loop {
            tokio::select! {
                biased;
                () = cancel.cancelled() => {cancelled = true; break None;}
                waited = child.0.wait() => break Some(waited.map_err(|e|format!("cannot wait for shell: {e}"))?),
                () = &mut deadline => {timed_out = true; break None;}
                read = &mut pipes, if !drained => {
                    read.map_err(|e|format!("cannot read shell output: {e}"))?;
                    drained = true;
                }
            }
        };
        let until = tokio::time::Instant::now() + CLEANUP;
        status = if exit.is_none() {
            child.stop();
            tokio::time::timeout_at(until, child.0.wait())
                .await
                .ok()
                .transpose()
                .map_err(|e| format!("cannot reap shell: {e}"))?
        } else {
            exit
        };
        if !drained {
            match tokio::time::timeout_at(until, &mut pipes).await {
                Ok(Ok(_)) => {}
                Ok(Err(e)) => return Err(format!("cannot read shell output: {e}")),
                Err(_) => incomplete = true,
            }
        }
    }
    let (stdout, t1) = out.finish();
    let (mut stderr, t2) = err.finish();
    if incomplete {
        stderr.push_str("\n[output pipes did not close in time]\n");
    }
    Ok(BashResult {
        code: status.and_then(|s| s.code()),
        timed_out,
        cancelled,
        stdout,
        stderr,
        truncated: t1 || t2 || incomplete,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command<'a>(project: &'a Path, command: &'a str) -> BashSpec<'a> {
        BashSpec {
            project,
            command,
            timeout: Duration::from_secs(10),
            allow_net: false,
            env: Vec::new(),
            extra_masks: Vec::new(),
            ro_masks: Vec::new(),
            mode: SandboxMode::ReadWrite,
            toolchains: None,
            scratch: None,
            checks: None,
        }
    }

    #[test]
    fn interrupted_check_cleanup_preserves_scratch_and_other_entries() {
        let data = tempfile::tempdir().unwrap();
        let root = data.path();
        let mut abandoned = CheckDir::new(root).unwrap();
        let path = abandoned.0.take().unwrap().keep();
        std::fs::write(path.join("artifact"), "build").unwrap();
        let scratch = root.join("scratch");
        std::fs::create_dir(&scratch).unwrap();
        let unrelated = root.join(format!("{CHECK_PREFIX}manual"));
        std::fs::create_dir(&unrelated).unwrap();
        let link = root.join(format!("{CHECK_PREFIX}{}", "z".repeat(CHECK_RANDOM_LEN)));
        std::os::unix::fs::symlink(&scratch, &link).unwrap();
        cleanup_interrupted_checks(root).unwrap();
        assert!(!path.exists());
        assert!(scratch.is_dir() && unrelated.is_dir() && link.is_symlink());
    }

    #[tokio::test]
    async fn subagent_check_directories_are_private_and_reused_between_commands() {
        if !available() {
            return;
        }
        let project = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let checks = std::sync::Arc::new(CheckDir::new(data.path()).unwrap());
        let other = std::sync::Arc::new(CheckDir::new(data.path()).unwrap());
        let path = checks.path().to_owned();
        let cancel = CancellationToken::new();
        for (dir, script) in [
            (
                &checks,
                r#"test "$CARGO_NET_OFFLINE" = true && test -z "$FORGE_SCRATCH" && test ! -w . && mkdir -p "$CARGO_TARGET_DIR" && echo ok > "$CARGO_TARGET_DIR/marker""#,
            ),
            (&other, r#"test ! -e "$CARGO_TARGET_DIR/marker""#),
            (&checks, r#"test "$(cat "$CARGO_TARGET_DIR/marker")" = ok"#),
        ] {
            let spec = BashSpec {
                mode: SandboxMode::ReadOnly,
                extra_masks: vec![data.path().to_owned()],
                checks: Some(dir.clone()),
                ..command(project.path(), script)
            };
            let result = bash(spec, &cancel).await.unwrap();
            assert!(result.ok(), "{result:?}");
        }
        drop(checks);
        tokio::time::timeout(Duration::from_secs(3), async {
            while path.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(other.path().is_dir());
    }

    #[tokio::test]
    async fn cargo_can_test_a_locked_project_in_a_private_target_directory() {
        if !available() {
            return;
        }
        let cargo = Path::new(env!("CARGO"));
        let bin = cargo.parent().unwrap();
        if !bin.join("rustc").is_file() {
            return;
        }
        let project = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let project = project.path();
        std::fs::write(
            project.join("Cargo.toml"),
            r#"[package]
name = "check_fixture"
version = "0.1.0"
edition = "2021"
[lib]
path = "lib.rs"
"#,
        )
        .unwrap();
        std::fs::write(
            project.join("Cargo.lock"),
            r#"version = 4
[[package]]
name = "check_fixture"
version = "0.1.0"
"#,
        )
        .unwrap();
        std::fs::write(
            project.join("lib.rs"),
            "#[test] fn smoke() {assert!(true);}",
        )
        .unwrap();
        let dir = std::sync::Arc::new(CheckDir::new(data.path()).unwrap());
        let script = r#"export PATH="$RUST_BIN:$PATH"; cargo test --lib --locked --offline"#;
        let spec = BashSpec {
            mode: SandboxMode::ReadOnly,
            checks: Some(dir.clone()),
            toolchains: bin
                .parent()
                .filter(|root| !root.starts_with("/usr"))
                .map(|root| root.canonicalize().unwrap()),
            env: vec![("RUST_BIN".into(), bin.display().to_string())],
            timeout: Duration::from_secs(30),
            ..command(project, script)
        };
        let result = bash(spec, &CancellationToken::new()).await.unwrap();
        assert!(
            result.ok() && result.stdout.contains("1 passed"),
            "{result:?}"
        );
        assert!(dir.path().join("target/debug").exists());
        assert!(!project.join("target").exists());
    }

    #[test]
    fn capture_keeps_exact_bounds_across_chunk_and_ring_boundaries() {
        let half = MAX_CAPTURE_BYTES / 2;
        for size in [
            0,
            half,
            MAX_CAPTURE_BYTES,
            MAX_CAPTURE_BYTES + 1,
            MAX_CAPTURE_BYTES * 4 + 501,
        ] {
            let input: Vec<_> = (0..size).map(|i| b'a' + (i % 23) as u8).collect();
            let mut capture = Capture::default();
            for chunk in input.chunks(713) {
                capture.push(chunk);
            }
            assert!(capture.bytes.len() <= MAX_CAPTURE_BYTES);
            let (text, changed) = capture.finish();
            assert_eq!(changed, size > MAX_CAPTURE_BYTES);
            if changed {
                assert!(text.as_bytes().starts_with(&input[..half]));
                assert!(text.as_bytes().ends_with(&input[size - half..]));
                assert!(text.contains(&format!("{} bytes omitted", size - MAX_CAPTURE_BYTES)));
            } else {
                assert_eq!(text.as_bytes(), input);
            }
        }
    }

    #[test]
    fn binary_capture_remains_readable_as_text() {
        let mut capture = Capture::default();
        capture.push(&vec![0xff; MAX_CAPTURE_BYTES]);
        capture.push(b"\0last line\n");
        let (body, incomplete) = capture.finish();
        assert!(incomplete);
        assert!(body.len() <= MAX_CAPTURE_BYTES + 128);
        assert!(body.ends_with("last line\n"));
        assert!(!body.contains('\0'));
    }

    #[tokio::test]
    async fn cancellation_and_timeout_in_queue_never_spawn_the_command() {
        let dir = tempfile::tempdir().unwrap();
        let slots = Arc::new(Semaphore::new(0));
        let token = CancellationToken::new();
        let command = command(dir.path(), "touch ran");
        let cancel = async {
            tokio::task::yield_now().await;
            token.cancel();
        };
        let (result, ()) = tokio::join!(run(&slots, command.clone(), &token), cancel);
        assert!(result.unwrap().cancelled);
        let result = run(
            &slots,
            BashSpec {
                timeout: Duration::from_secs(1),
                ..command
            },
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(result.timed_out && !result.cancelled);
        assert!(!dir.path().join("ran").exists());
    }

    #[tokio::test]
    async fn both_pipes_are_drained_and_retain_the_last_diagnostic() {
        if !available() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let spec = command(
            dir.path(),
            r#"printf 'start-out'; printf 'start-err' >&2
            head -c 700000 /dev/zero | tr '\000' x
            head -c 700000 /dev/zero | tr '\000' y >&2
            printf 'end-out'; printf 'end-err' >&2; exit 23"#,
        );
        let result = bash(spec, &CancellationToken::new()).await.unwrap();
        assert_eq!(result.code, Some(23));
        assert!(result.truncated);
        assert!(result.stdout.starts_with("start-out") && result.stdout.ends_with("end-out"));
        assert!(result.stderr.starts_with("start-err") && result.stderr.ends_with("end-err"));
    }

    #[tokio::test]
    async fn shell_monitor_drains_pipes_and_enforces_deadlines_while_the_caller_is_busy() {
        if !available() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let slots = Arc::new(Semaphore::new(1));
        for (script, timeout, expect_timeout) in [
            (
                "head -c 2097152 /dev/zero; head -c 2097152 /dev/zero >&2; echo done",
                10,
                false,
            ),
            ("exec sleep 30", 1, true),
        ] {
            let cancel = CancellationToken::new();
            let mut spec = command(dir.path(), script);
            spec.timeout = Duration::from_secs(timeout);
            let (started, ready) = tokio::sync::oneshot::channel();
            let task = run_with_start(&slots, spec, &cancel, || started.send(()).unwrap());
            tokio::pin!(task);
            tokio::select! {
                biased;
                started = ready => started.unwrap(),
                result = &mut task => panic!("unexpected early return: {result:?}"),
            }
            let permit = tokio::time::timeout(Duration::from_secs(5), slots.acquire())
                .await
                .expect("shell stalled while its caller was busy")
                .unwrap();
            let result = task.await.unwrap();
            assert_eq!(result.timed_out, expect_timeout);
            if !expect_timeout {
                assert!(
                    result.ok() && result.stdout.ends_with("done\n") && !result.stderr.is_empty()
                );
            }
            drop(permit);
        }
    }

    #[tokio::test]
    async fn dropping_the_waiter_stops_a_running_shell_and_releases_capacity() {
        if !available() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let slots = Arc::new(Semaphore::new(1));
        let cancel = CancellationToken::new();
        let mut task = Box::pin(run(
            &slots,
            command(dir.path(), "touch started; sleep 1; touch late"),
            &cancel,
        ));
        let started = dir.path().join("started");
        tokio::select! {
            result = &mut task => panic!("unexpected early return: {result:?}"),
            () = async {while !started.exists() {tokio::time::sleep(Duration::from_millis(10)).await;}} => {}
        }
        assert_eq!(slots.available_permits(), 0);
        drop(task);
        let permit = tokio::time::timeout(Duration::from_secs(1), slots.acquire())
            .await
            .unwrap()
            .unwrap();
        drop(permit);
        assert_eq!(slots.available_permits(), 1);
        tokio::time::sleep(Duration::from_millis(1250)).await;
        assert!(!dir.path().join("late").exists());
    }

    #[test]
    fn command_line_masks_secrets_and_clears_env() {
        let project = Path::new("/projects/forge");
        let spec = BashSpec {
            project,
            command: "echo hi",
            timeout: Duration::from_secs(5),
            allow_net: false,
            env: vec![("FOO".to_owned(), "bar".to_owned())],
            extra_masks: Vec::new(),
            ro_masks: Vec::new(),
            mode: SandboxMode::ReadWrite,
            toolchains: None,
            scratch: None,
            checks: None,
        };
        let cmd = build_command(&spec).expect("the command builds");
        let args: Vec<String> = cmd
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(args.contains(&"--clearenv".to_owned()));
        assert!(args.contains(&"--unshare-net".to_owned()));
        assert!(!args.windows(3).any(|w| w == ["--ro-bind", "/", "/"]));
        assert!(args.windows(2).any(|w| w == ["--proc", "/proc"]));
        for private in [
            "/etc/forge",
            "/var/lib/forge",
            "/home",
            "/root",
            "/run",
            "/projects",
        ] {
            assert!(!args.iter().any(|path| path == private));
        }
        assert!(args.windows(2).any(|w| w[0] == "--setenv" && w[1] == "FOO"));
        assert_eq!(args.last().map(String::as_str), Some("echo hi"));
        assert!(args.contains(&"--die-with-parent".to_owned()));
    }

    #[test]
    fn file_masks_bind_dev_null_and_protected_dirs_are_skipped() {
        let project = Path::new("/projects/forge");
        let spec = BashSpec {
            project,
            command: "ls",
            timeout: Duration::from_secs(5),
            allow_net: false,
            env: Vec::new(),
            extra_masks: vec![
                PathBuf::from("/etc/hostname"),
                PathBuf::from("/etc"),
                PathBuf::from("/projects"),
                PathBuf::from("relative/path"),
            ],
            ro_masks: Vec::new(),
            mode: SandboxMode::ReadWrite,
            toolchains: None,
            scratch: None,
            checks: None,
        };
        let cmd = build_command(&spec).expect("the command builds");
        let args: Vec<String> = cmd
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(!args.contains(&"/etc".to_owned()), "{args:?}");
        assert!(!args.contains(&"relative/path".to_owned()), "{args:?}");
        assert!(
            args.windows(3)
                .any(|w| w == ["--ro-bind", "/dev/null", "/etc/hostname"]),
            "{args:?}"
        );
    }

    #[test]
    fn a_read_only_mask_is_bound_over_the_writable_project() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("project");
        let assets = project.join("static");
        std::fs::create_dir_all(&assets).unwrap();
        let spec = BashSpec {
            project: &project,
            command: "ls",
            timeout: Duration::from_secs(5),
            allow_net: false,
            env: Vec::new(),
            extra_masks: Vec::new(),
            ro_masks: vec![assets.clone()],
            mode: SandboxMode::ReadWrite,
            toolchains: None,
            scratch: None,
            checks: None,
        };
        let cmd = build_command(&spec).expect("the command builds");
        let args: Vec<String> = cmd
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let bind = args.windows(3).position(|w| {
            w == [
                "--ro-bind",
                assets.to_str().unwrap(),
                assets.to_str().unwrap(),
            ]
        });
        let writable = args
            .windows(2)
            .position(|w| w == ["--bind", project.to_str().unwrap()]);
        assert!(bind.is_some(), "{args:?}");
        assert!(writable.is_some(), "{args:?}");
        assert!(bind > writable, "the read-only bind must win: {args:?}");
    }

    #[test]
    fn network_can_be_shared_when_requested() {
        let spec = BashSpec {
            project: Path::new("/projects/forge"),
            command: "cargo fetch",
            timeout: Duration::from_secs(5),
            allow_net: true,
            env: Vec::new(),
            extra_masks: Vec::new(),
            ro_masks: Vec::new(),
            mode: SandboxMode::ReadWrite,
            toolchains: None,
            scratch: None,
            checks: None,
        };
        let cmd = build_command(&spec).expect("the command builds");
        let args: Vec<String> = cmd
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(!args.contains(&"--unshare-net".to_owned()));
    }

    #[test]
    fn rejects_empty_commands() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let result = rt.block_on(bash(
            BashSpec {
                project: Path::new("/projects/forge"),
                command: "   ",
                timeout: Duration::from_secs(1),
                allow_net: false,
                env: Vec::new(),
                extra_masks: Vec::new(),
                ro_masks: Vec::new(),
                mode: SandboxMode::ReadWrite,
                toolchains: None,
                scratch: None,
                checks: None,
            },
            &CancellationToken::new(),
        ));
        assert!(result.is_err());
    }

    #[test]
    fn a_cancel_before_the_spawn_still_kills_the_command() {
        if !available() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let project = root.path();
        let marker = project.join("marker");
        let command = format!("touch {}", marker.display());
        let cancel = CancellationToken::new();
        cancel.cancel();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let started = std::time::Instant::now();
        let result = rt
            .block_on(bash(
                BashSpec {
                    project,
                    command: &command,
                    timeout: Duration::from_secs(30),
                    allow_net: false,
                    env: Vec::new(),
                    extra_masks: Vec::new(),
                    ro_masks: Vec::new(),
                    mode: SandboxMode::ReadWrite,
                    toolchains: None,
                    scratch: None,
                    checks: None,
                },
                &cancel,
            ))
            .expect("the sandbox runs");
        assert!(result.cancelled, "{result:?}");
        assert!(
            started.elapsed() < Duration::from_secs(8),
            "a cancelled command must not run to completion: {:?}",
            started.elapsed()
        );
        assert!(!marker.exists(), "the command ran after the cancel");
    }

    #[test]
    fn a_cancel_while_the_command_runs_kills_it() {
        if !available() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let project = root.path().to_path_buf();
        let started = project.join("started");
        let finished = project.join("finished");
        let command = format!(
            "touch {}; sleep 20; touch {}",
            started.display(),
            finished.display()
        );
        let cancel = CancellationToken::new();
        let inner_cancel = cancel.clone();
        let inner_project = project.clone();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (result, waited) = rt.block_on(async move {
            let worker = tokio::spawn(async move {
                bash(
                    BashSpec {
                        project: &inner_project,
                        command: &command,
                        timeout: Duration::from_secs(60),
                        allow_net: false,
                        env: Vec::new(),
                        extra_masks: Vec::new(),
                        ro_masks: Vec::new(),
                        mode: SandboxMode::ReadWrite,
                        toolchains: None,
                        scratch: None,
                        checks: None,
                    },
                    &inner_cancel,
                )
                .await
            });
            let mut seen = false;
            for _ in 0..200 {
                if started.exists() {
                    seen = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            assert!(seen, "the payload never started");
            let t0 = std::time::Instant::now();
            cancel.cancel();
            let result = worker.await.unwrap().expect("the sandbox runs");
            (result, t0.elapsed())
        });
        assert!(result.cancelled, "{result:?}");
        assert!(
            waited < Duration::from_secs(8),
            "the cancel must stop the command: {waited:?}"
        );
        assert!(!finished.exists(), "the payload outlived the cancel");
    }

    #[test]
    fn a_read_only_mask_survives_a_bind_alias_inside_the_sandbox() {
        if !available() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("project");
        let assets = project.join("static");
        std::fs::create_dir_all(&assets).unwrap();
        std::fs::write(assets.join("boot.js"), "original\n").unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let command = format!(
            "mkdir -p /tmp/alias; \
             if mount --bind {project} /tmp/alias; then \
                 echo MOUNT_OK; \
                 if echo pwned > /tmp/alias/static/boot.js; then exit 9; fi; \
                 echo WRITE_BLOCKED; \
             else \
                 echo MOUNT_DENIED; \
             fi; \
             echo inside > writable.txt",
            project = project.display()
        );
        let result = rt
            .block_on(bash(
                BashSpec {
                    project: &project,
                    command: &command,
                    timeout: Duration::from_secs(20),
                    allow_net: false,
                    env: Vec::new(),
                    extra_masks: Vec::new(),
                    ro_masks: vec![assets.clone()],
                    mode: SandboxMode::ReadWrite,
                    toolchains: None,
                    scratch: None,
                    checks: None,
                },
                &CancellationToken::new(),
            ))
            .expect("the sandbox runs");
        assert_eq!(
            result.code,
            Some(0),
            "the alias write must fail: {result:?}"
        );
        assert!(
            result.stdout.contains("MOUNT_DENIED") || result.stdout.contains("WRITE_BLOCKED"),
            "the sandbox must either refuse the alias or refuse the write: {result:?}"
        );
        assert_eq!(
            std::fs::read_to_string(assets.join("boot.js")).unwrap(),
            "original\n"
        );
        assert_eq!(
            std::fs::read_to_string(project.join("writable.txt")).unwrap(),
            "inside\n"
        );
    }

    #[test]
    fn the_session_scratch_survives_the_data_dir_mask() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("sessions");
        std::fs::create_dir_all(&data).unwrap();
        let data = data.as_path();
        let scratch = data.join("scratch").join("abc");
        let spec = BashSpec {
            project: Path::new("/projects/forge"),
            command: "true",
            timeout: Duration::from_secs(5),
            allow_net: false,
            env: Vec::new(),
            extra_masks: vec![data.to_path_buf()],
            ro_masks: Vec::new(),
            mode: SandboxMode::ReadWrite,
            toolchains: None,
            scratch: Some(scratch.clone()),
            checks: None,
        };
        let args: Vec<String> = build_command(&spec)
            .expect("the command builds")
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let data_text = data.to_string_lossy().into_owned();
        let mask_at = args
            .windows(2)
            .position(|w| w[0] == "--tmpfs" && w[1] == data_text)
            .unwrap_or_else(|| panic!("the data dir is never masked: {args:?}"));
        let bind_at = args
            .windows(3)
            .position(|w| w[0] == "--bind" && w[1] == scratch.to_string_lossy())
            .unwrap_or_else(|| panic!("the scratch dir is never bound: {args:?}"));
        assert!(
            bind_at > mask_at,
            "the scratch bind must come after the data dir mask: {args:?}"
        );
    }

    #[test]
    fn a_toolchains_root_inside_a_masked_or_protected_tree_is_refused() {
        assert!(toolchains_at(Path::new("/")).is_none());
        assert!(toolchains_at(Path::new("/root")).is_none());
        assert!(toolchains_at(Path::new("/etc")).is_none());
        assert!(toolchains_at(Path::new("/nonexistent-forge-probe")).is_none());
        if Path::new("/toolchains").is_dir() {
            assert!(toolchains_at(Path::new("/toolchains")).is_some());
        }
    }

    #[test]
    fn a_symlinked_scratch_home_never_becomes_a_bind_source() {
        let root = tempfile::tempdir().unwrap();
        let secret = root.path().join("data");
        std::fs::create_dir(&secret).unwrap();
        std::fs::write(secret.join("secret.txt"), "TOP-SECRET").unwrap();
        let project = root.path().join("proj");
        std::fs::create_dir(&project).unwrap();
        let scratch = root.path().join("scratch");
        std::os::unix::fs::symlink(&secret, &scratch).unwrap();
        let spec = BashSpec {
            project: &project,
            command: "true",
            timeout: Duration::from_secs(1),
            allow_net: false,
            env: Vec::new(),
            extra_masks: vec![secret.clone()],
            ro_masks: Vec::new(),
            mode: SandboxMode::ReadWrite,
            toolchains: None,
            scratch: Some(scratch.clone()),
            checks: None,
        };
        let binds = writable_binds(&spec).unwrap();
        assert_eq!(binds, vec![scratch.clone()]);
        let meta = std::fs::symlink_metadata(&scratch).unwrap();
        assert!(
            meta.is_dir() && !meta.file_type().is_symlink(),
            "a link planted at the bind source must be replaced by a real directory"
        );
    }

    #[test]
    fn a_writable_bind_over_a_mask_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("proj");
        std::fs::create_dir(&project).unwrap();
        let data = root.path().join("data");
        std::fs::create_dir(&data).unwrap();
        let spec = BashSpec {
            project: &project,
            command: "true",
            timeout: Duration::from_secs(1),
            allow_net: false,
            env: Vec::new(),
            extra_masks: vec![data.clone()],
            ro_masks: Vec::new(),
            mode: SandboxMode::ReadWrite,
            toolchains: None,
            scratch: Some(data.clone()),
            checks: None,
        };
        assert!(writable_binds(&spec).is_err());
    }

    #[test]
    fn a_toolchains_root_inside_a_mask_is_refused() {
        assert!(toolchains_ok(Path::new("/toolchains")));
        assert!(!toolchains_ok(Path::new("/var/lib/forge/sessions/tc")));
        assert!(!toolchains_ok(Path::new("/var/lib/forge")));
        assert!(!toolchains_ok(Path::new("/root/.config/tc")));
        assert!(!toolchains_ok(Path::new("/etc/forge/tc")));
        assert!(!toolchains_ok(Path::new("/tmp/tc")));
        assert!(!toolchains_ok(Path::new("/proc/tc")));
        assert!(!toolchains_ok(Path::new("/")));
    }

    #[test]
    fn explicitly_configured_toolchains_must_be_an_existing_absolute_directory() {
        for path in [
            "relative",
            "/tmp",
            "/missing-forge-toolchain-test",
            "/opt/one:/opt/two",
        ] {
            assert!(configured_toolchains(Some(path.to_owned())).is_err());
        }
    }

    #[tokio::test]
    async fn writable_shell_receives_the_configured_tools_and_session_scratch() {
        if !available() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("project");
        let tools = root.path().join("shared tools");
        let scratch = root.path().join("scratch");
        std::fs::create_dir(&project).unwrap();
        std::fs::create_dir(&tools).unwrap();
        let spec = BashSpec {
            toolchains: Some(tools.clone()),
            scratch: Some(scratch.clone()),
            checks: None,
            ..command(
                &project,
                r#"set -eu
                test "$PYTHONUSERBASE" = "$TOOLCHAINS_DIR/python"
                test "$npm_config_prefix" = "$TOOLCHAINS_DIR/node"
                printf '%s' "$TOOLCHAINS_DIR" > "$FORGE_SCRATCH/tools"
                touch "$TOOLCHAINS_DIR/installed""#,
            )
        };
        let result = bash(spec, &CancellationToken::new()).await.unwrap();
        assert!(result.ok(), "{result:?}");
        assert_eq!(
            std::fs::read_to_string(scratch.join("tools")).unwrap(),
            tools.to_str().unwrap()
        );
        assert!(tools.join("installed").is_file());
    }

    #[test]
    fn the_sandbox_path_reaches_the_toolchain() {
        let path = sandbox_path(Some(Path::new("/toolchains")));
        assert!(path.starts_with("/toolchains/mise/data/shims:/toolchains/bin:"));
        assert!(path.contains("/toolchains/rust/cargo/bin"));
        let env = toolchain_env(Path::new("/toolchains"));
        let get = |key: &str| {
            env.iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.as_str())
                .unwrap_or("")
        };
        assert!(path.contains("/toolchains/python/bin"));
        assert!(path.contains("/toolchains/node/bin"));
        assert_eq!(get("npm_config_prefix"), "/toolchains/node");
        assert_eq!(get("PYTHONUSERBASE"), "/toolchains/python");
        assert_eq!(get("CARGO_HOME"), "/toolchains/rust/cargo");
        assert_eq!(get("RUSTUP_HOME"), "/toolchains/rust/rustup");
        assert!(
            !env.iter()
                .any(|(k, _)| k.contains("KEY") || k.contains("TOKEN"))
        );
        assert_eq!(sandbox_path(None), default_path());
    }

    #[tokio::test]
    async fn runs_inside_the_sandbox_when_bwrap_exists() {
        if !available() {
            return;
        }
        let project = tempfile::tempdir().unwrap();
        let mut spec = command(project.path(), "pwd; echo marker; id -u");
        spec.timeout = Duration::from_secs(20);
        let result = bash(spec, &CancellationToken::new()).await.unwrap();
        assert!(result.ok(), "{result:?}");
        assert!(result.stdout.contains("marker"), "{result:?}");
        assert_eq!(result.stdout.lines().next(), project.path().to_str());
    }

    #[tokio::test]
    async fn the_host_root_is_unreachable_through_proc() {
        if !available() {
            return;
        }
        let project = tempfile::tempdir().unwrap();
        let probe = format!(
            "readlink /proc/{}/root 2>/dev/null | grep -q . && echo open || echo sealed",
            std::process::id()
        );
        let mut spec = command(project.path(), &probe);
        spec.timeout = Duration::from_secs(20);
        let result = bash(spec, &CancellationToken::new()).await.unwrap();
        assert_eq!(result.stdout.trim(), "sealed", "{result:?}");
    }

    #[tokio::test]
    async fn secrets_are_not_visible_inside_the_sandbox() {
        if !available() {
            return;
        }
        let project = tempfile::tempdir().unwrap();
        let probe = r#"set -eu
            for private in /etc/forge /home /root /run /var/lib/forge /etc/shadow; do
                test ! -e "$private"
            done
            test -r /etc/resolv.conf
            test -z "${FORGE_TOKEN-}${FORGE_LLM_API_KEY-}"
            echo done"#;
        let mut spec = command(project.path(), probe);
        spec.timeout = Duration::from_secs(20);
        let result = bash(spec, &CancellationToken::new()).await.unwrap();
        assert!(result.ok(), "{result:?}");
        assert_eq!(result.stdout.trim(), "done");
    }

    #[tokio::test]
    async fn timeout_kills_the_process_tree() {
        if !available() {
            return;
        }
        let project = tempfile::tempdir().unwrap();
        let started = std::time::Instant::now();
        let mut spec = command(project.path(), "sleep 30");
        spec.timeout = Duration::from_secs(1);
        let result = bash(spec, &CancellationToken::new()).await.unwrap();
        assert!(result.timed_out, "{result:?}");
        assert!(started.elapsed() < Duration::from_secs(15));
    }

    fn host_git(project: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(project)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_AUTHOR_NAME", "forge")
            .env("GIT_AUTHOR_EMAIL", "forge@example.invalid")
            .env("GIT_COMMITTER_NAME", "forge")
            .env("GIT_COMMITTER_EMAIL", "forge@example.invalid")
            .status()
            .expect("git runs on the host");
        assert!(status.success(), "git {args:?} failed");
    }

    #[test]
    fn read_only_mode_refuses_project_writes_but_git_status_succeeds() {
        if !available() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("tracked.txt"), "one\n").unwrap();
        host_git(&project, &["init", "-q"]);
        host_git(&project, &["add", "tracked.txt"]);
        host_git(&project, &["commit", "-q", "-m", "one"]);
        std::fs::write(project.join("tracked.txt"), "two\n").unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let result = rt
            .block_on(bash(
                BashSpec {
                    project: &project,
                    command: "echo x > blocked.txt; touch blocked2.txt; \
                              git status --porcelain; echo DONE",
                    timeout: Duration::from_secs(30),
                    allow_net: false,
                    env: vec![("GIT_OPTIONAL_LOCKS".to_owned(), "0".to_owned())],
                    extra_masks: Vec::new(),
                    ro_masks: Vec::new(),
                    mode: SandboxMode::ReadOnly,
                    toolchains: None,
                    scratch: None,
                    checks: None,
                },
                &CancellationToken::new(),
            ))
            .expect("the sandbox runs");
        assert!(!project.join("blocked.txt").exists(), "{result:?}");
        assert!(!project.join("blocked2.txt").exists(), "{result:?}");
        assert!(result.stdout.contains("tracked.txt"), "{result:?}");
        assert!(result.stdout.contains("DONE"), "{result:?}");
    }

    #[test]
    fn read_write_mode_allows_project_writes() {
        if !available() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let result = rt
            .block_on(bash(
                BashSpec {
                    project: &project,
                    command: "echo x > allowed.txt",
                    timeout: Duration::from_secs(30),
                    allow_net: false,
                    env: Vec::new(),
                    extra_masks: Vec::new(),
                    ro_masks: Vec::new(),
                    mode: SandboxMode::ReadWrite,
                    toolchains: None,
                    scratch: None,
                    checks: None,
                },
                &CancellationToken::new(),
            ))
            .expect("the sandbox runs");
        assert!(result.ok(), "{result:?}");
        assert_eq!(
            std::fs::read_to_string(project.join("allowed.txt"))
                .unwrap()
                .trim(),
            "x"
        );
    }

    #[test]
    fn toolchains_are_writable_only_in_read_write_mode() {
        if !available() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("project");
        let toolchains = project.join("toolchain");
        let scratch = root.path().join("scratch");
        std::fs::create_dir_all(&toolchains).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let probe = toolchains.join("probe");
        let command = format!("touch {}", probe.display());
        let rw = rt
            .block_on(bash(
                BashSpec {
                    project: &project,
                    command: &command,
                    timeout: Duration::from_secs(30),
                    allow_net: false,
                    env: Vec::new(),
                    extra_masks: Vec::new(),
                    ro_masks: Vec::new(),
                    mode: SandboxMode::ReadWrite,
                    toolchains: Some(toolchains.clone()),
                    scratch: None,
                    checks: None,
                },
                &CancellationToken::new(),
            ))
            .expect("the sandbox runs");
        assert!(rw.ok(), "{rw:?}");
        assert!(
            probe.exists(),
            "the toolchains bind must be writable: {rw:?}"
        );
        let ro_probe = toolchains.join("probe_ro");
        let marker = toolchains.join("marker");
        std::fs::write(&marker, "present").unwrap();
        let ok = scratch.join("home").join("ok");
        let args = build_command(&BashSpec {
            project: &project,
            command: "true",
            timeout: Duration::from_secs(1),
            allow_net: false,
            env: Vec::new(),
            extra_masks: Vec::new(),
            ro_masks: Vec::new(),
            mode: SandboxMode::ReadOnly,
            toolchains: Some(toolchains.clone()),
            scratch: Some(scratch.clone()),
            checks: None,
        })
        .unwrap();
        let argv: Vec<String> = args
            .as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(
            !argv
                .windows(2)
                .any(|pair| pair[0] == "--bind" && pair[1] == scratch.display().to_string()),
            "a readonly sandbox must not bind the scratch writable: {argv:?}"
        );
        let command = format!(
            "cat {marker}; if touch {probe} 2>/dev/null; then echo TOOLCHAIN_WRITABLE; fi; \
             if touch {ok} 2>/dev/null; then echo SCRATCH_WRITABLE; fi; echo DONE",
            marker = marker.display(),
            probe = ro_probe.display(),
            ok = ok.display()
        );
        let ro = rt
            .block_on(bash(
                BashSpec {
                    project: &project,
                    command: &command,
                    timeout: Duration::from_secs(30),
                    allow_net: false,
                    env: Vec::new(),
                    extra_masks: Vec::new(),
                    ro_masks: Vec::new(),
                    mode: SandboxMode::ReadOnly,
                    toolchains: Some(toolchains.clone()),
                    scratch: Some(scratch.clone()),
                    checks: None,
                },
                &CancellationToken::new(),
            ))
            .expect("the sandbox runs");
        assert!(
            ro.stdout.contains("present"),
            "the read-only toolchain must still be readable (not merely absent): {ro:?}"
        );
        assert!(
            !ro.stdout.contains("TOOLCHAIN_WRITABLE") && !ro_probe.exists(),
            "toolchains must stay read-only: {ro:?}"
        );
        assert!(
            !ro.stdout.contains("SCRATCH_WRITABLE"),
            "a readonly shell gets no writable scratch: {ro:?}"
        );
        assert!(ro.stdout.contains("DONE"), "{ro:?}");
    }

    #[test]
    fn the_argument_vector_names_the_mode_and_the_writable_binds() {
        let project = Path::new("/projects/forge");
        let text = project.to_str().unwrap().to_owned();
        let args = |spec: &BashSpec<'_>| -> Vec<String> {
            build_command(spec)
                .expect("the command builds")
                .as_std()
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect()
        };
        let ro = BashSpec {
            project,
            command: "ls",
            timeout: Duration::from_secs(5),
            allow_net: false,
            env: Vec::new(),
            extra_masks: Vec::new(),
            ro_masks: Vec::new(),
            mode: SandboxMode::ReadOnly,
            toolchains: None,
            scratch: None,
            checks: None,
        };
        let rw = BashSpec {
            project,
            command: "ls",
            timeout: Duration::from_secs(5),
            allow_net: false,
            env: Vec::new(),
            extra_masks: Vec::new(),
            ro_masks: Vec::new(),
            mode: SandboxMode::ReadWrite,
            toolchains: None,
            scratch: None,
            checks: None,
        };
        let rw_net = BashSpec {
            project,
            command: "ls",
            timeout: Duration::from_secs(5),
            allow_net: true,
            env: Vec::new(),
            extra_masks: Vec::new(),
            ro_masks: Vec::new(),
            mode: SandboxMode::ReadWrite,
            toolchains: None,
            scratch: None,
            checks: None,
        };
        let ro_args = args(&ro);
        let rw_args = args(&rw);
        let net_args = args(&rw_net);
        assert!(
            ro_args
                .windows(3)
                .any(|w| w == ["--ro-bind", text.as_str(), text.as_str()]),
            "{ro_args:?}"
        );
        assert!(
            rw_args.windows(2).any(|w| w == ["--bind", text.as_str()]),
            "{rw_args:?}"
        );
        assert!(
            !rw_args
                .windows(3)
                .any(|w| w == ["--ro-bind", text.as_str(), text.as_str()]),
            "{rw_args:?}"
        );
        let unshare = "--unshare-net".to_owned();
        assert!(ro_args.contains(&unshare), "{ro_args:?}");
        assert!(rw_args.contains(&unshare), "{rw_args:?}");
        assert!(!net_args.contains(&unshare), "{net_args:?}");
    }
}
