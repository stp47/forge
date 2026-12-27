use std::io::Read;
use std::net::SocketAddr;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use forge_protocol::DiskUsage;

pub const DEFAULT_BIND: &str = "127.0.0.1:8787";
pub const DEFAULT_DATA_DIR: &str = "/var/lib/forge/sessions";
pub const DEFAULT_PROJECTS_DIR: &str = "/projects";
pub const DEFAULT_TOKEN_FILE: &str = "/etc/forge/web_token";
pub const DEFAULT_ENV_FILE: &str = "/etc/forge/env.sh";
const DEFAULT_LLM_KEY_ENV: &str = "FORGE_LLM_API_KEY";
pub const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

const MAX_ENV_FILE_BYTES: u64 = 64 * 1024;
const MAX_TOKEN_BYTES: u64 = 512;

#[derive(Clone)]
pub struct ModelConfig {
    pub base_url: String,
    pub api_key: String,
    pub key_source: String,
    pub model: String,
    pub reasoning_effort: Option<String>,
    pub max_tokens: Option<u32>,
    pub temperature: f32,
    pub timeout: Duration,
    pub allow_net: bool,
    pub context_limit: u32,
    pub compact_at: Option<u32>,
}

pub struct Config {
    pub bind: SocketAddr,
    pub data_dir: PathBuf,
    pub projects_dir: PathBuf,
    pub toolchains: Option<PathBuf>,
    pub static_dir: PathBuf,
    pub cookie_secure: bool,
    pub token: String,
    pub token_source: String,
    pub env_file: PathBuf,
    pub token_file: PathBuf,
    pub limits: crate::limits::Limits,
    pub model: ModelConfig,
    pub web: forge_web::WebConfig,
    pub child_env: Vec<(String, String)>,
}

pub const DEFAULT_CONTEXT_LIMIT: u32 = 1_000_000;

fn context_limit(configured: Option<&str>) -> Result<u32, String> {
    let Some(value) = configured else {
        return Ok(DEFAULT_CONTEXT_LIMIT);
    };
    value
        .trim()
        .parse::<u32>()
        .ok()
        .filter(|n| (8_000..=4_000_000).contains(n))
        .ok_or_else(|| "FORGE_CONTEXT_LIMIT must be between 8000 and 4000000".to_owned())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ContextBudget {
    pub output_limit: Option<u32>,
    pub reserve: u32,
    pub margin: u32,
    pub input: usize,
    pub attachment_tokens: usize,
    pub trigger: usize,
    pub summary_input: usize,
    pub tail: usize,
    pub recovery_tail: usize,
}

impl ContextBudget {
    pub fn prompt_limits(self) -> forge_protocol::PromptLimits {
        forge_protocol::PromptLimits {
            input_tokens: self.input,
            attachment_tokens: self.attachment_tokens,
        }
    }

    fn new(window: u32, explicit: Option<u32>, compact_at: Option<u32>) -> Self {
        let scale = |per_million: u32| {
            (u64::from(window) * u64::from(per_million)).div_ceil(1_000_000) as u32
        };
        let margin = scale(16_384);
        let min_input = (window / 2).clamp(4096, 32_768);
        let output_limit = explicit.map(|n| n.min(window.saturating_sub(margin + min_input)));
        let reserve = output_limit.unwrap_or_else(|| scale(65_536));
        let input = window.saturating_sub(margin + reserve);
        let summary_reserve = output_limit.unwrap_or_else(|| scale(16_384));
        Self {
            output_limit,
            reserve,
            margin,
            input: input as usize,
            attachment_tokens: (window * 35 / 100).min(input / 2) as usize,
            trigger: compact_at.unwrap_or(input).min(input) as usize,
            summary_input: window.saturating_sub(margin + summary_reserve) as usize,
            tail: scale(48_000) as usize,
            recovery_tail: scale(16_000) as usize,
        }
    }
}

fn validate_model(id: &str) -> Result<(), String> {
    if id.is_empty()
        || id.len() > 256
        || id.contains("://")
        || id.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err("expected one model ID up to 256 bytes without whitespace or URLs".into());
    }
    Ok(())
}

pub(crate) fn parse_effort(value: &str) -> Result<Option<String>, String> {
    let value = value.to_ascii_lowercase();
    if !forge_protocol::REASONING_EFFORTS.contains(&value.as_str()) {
        return Err(format!(
            "supported values are {}",
            forge_protocol::REASONING_EFFORTS.join(", ")
        ));
    }
    Ok((value != "auto").then_some(value))
}

impl ModelConfig {
    fn load(lookup: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let required = |key: &str| {
            lookup(key)
                .filter(|value| !value.trim().is_empty())
                .ok_or_else(|| format!("{key} is required"))
        };
        let base_url = required("FORGE_LLM_BASE_URL")?;
        let model_name = required("FORGE_LLM_MODEL")?;
        let key_source = lookup("FORGE_LLM_KEY_ENV")
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_LLM_KEY_ENV.to_owned());
        if !valid_env_name(&key_source) {
            return Err("FORGE_LLM_KEY_ENV must name an environment variable".into());
        }
        let api_key = lookup(&key_source).unwrap_or_default();
        if !api_key.bytes().all(|b| b.is_ascii_graphic()) {
            return Err("FORGE_LLM_API_KEY must contain only visible ASCII characters".into());
        }
        let url = reqwest::Url::parse(&base_url)
            .map_err(|e| format!("invalid FORGE_LLM_BASE_URL: {e}"))?;
        if !matches!(url.scheme(), "http" | "https")
            || !url.has_host()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err("FORGE_LLM_BASE_URL must be an HTTP(S) base URL without credentials, query or fragment".into());
        }
        validate_model(&model_name).map_err(|e| format!("FORGE_LLM_MODEL: {e}"))?;
        let effort = lookup("FORGE_LLM_REASONING_EFFORT");
        let reasoning_effort = parse_effort(effort.as_deref().unwrap_or("auto"))
            .map_err(|e| format!("FORGE_LLM_REASONING_EFFORT: {e}"))?;
        let context_limit = context_limit(lookup("FORGE_CONTEXT_LIMIT").as_deref())?;
        let compact_at = lookup("FORGE_COMPACT_AT")
            .map(|value| {
                value
                    .trim()
                    .parse::<u32>()
                    .ok()
                    .filter(|n| (4096..=context_limit).contains(n))
                    .ok_or_else(|| {
                        format!("FORGE_COMPACT_AT must be between 4096 and {context_limit}")
                    })
            })
            .transpose()?;
        Ok(Self {
            base_url,
            api_key,
            key_source,
            model: model_name,
            reasoning_effort,
            max_tokens: lookup("FORGE_MAX_TOKENS")
                .map(|value| {
                    value
                        .trim()
                        .parse::<u32>()
                        .ok()
                        .filter(|n| *n > 0)
                        .ok_or_else(|| {
                            "FORGE_MAX_TOKENS must be a positive integer or omitted".to_owned()
                        })
                })
                .transpose()?,
            temperature: lookup("FORGE_TEMPERATURE")
                .map(|v| {
                    v.trim()
                        .parse::<f32>()
                        .ok()
                        .filter(|n| n.is_finite())
                        .ok_or_else(|| "FORGE_TEMPERATURE must be a finite number".to_owned())
                })
                .transpose()?
                .unwrap_or(0.2)
                .clamp(0.0, 2.0),
            timeout: Duration::from_secs(
                lookup("FORGE_LLM_TIMEOUT_SECS")
                    .map(|v| v.trim().parse::<u64>())
                    .transpose()
                    .map_err(|_| "FORGE_LLM_TIMEOUT_SECS must be a nonnegative integer")?
                    .unwrap_or(600)
                    .clamp(30, 3600),
            ),
            allow_net: flag_from(lookup, "FORGE_SANDBOX_NET")?,
            context_limit,
            compact_at,
        })
    }

    #[must_use]
    pub fn endpoint(&self) -> String {
        let base = self.base_url.trim_end_matches('/');
        if base.ends_with("/chat/completions") {
            base.to_owned()
        } else {
            format!("{base}/chat/completions")
        }
    }

    pub(crate) fn supports_prompt_cache_key(&self) -> bool {
        self.base_url.starts_with("https://api.openai.com/")
    }

    #[must_use]
    pub fn effort(&self) -> &str {
        self.reasoning_effort.as_deref().unwrap_or("auto")
    }

    pub(crate) fn selection_id(&self) -> u64 {
        crate::fnv64(format!("{}\0{}\0{}", self.endpoint(), self.model, self.effort()).as_bytes())
    }

    pub(crate) fn budget(&self) -> ContextBudget {
        ContextBudget::new(self.context_limit, self.max_tokens, self.compact_at)
    }

    pub(crate) fn select_model(&mut self, id: &str) -> Result<(), String> {
        validate_model(id)?;
        self.model = id.to_owned();
        Ok(())
    }
}

struct EnvFile {
    vars: Vec<(String, String)>,
}

#[derive(serde::Deserialize)]
struct Credentials {
    settings: String,
    token: String,
}

impl EnvFile {
    fn load(path: &Path, supplied: Option<String>) -> Result<Self, String> {
        let contents = read_secret(path, MAX_ENV_FILE_BYTES, supplied)?;
        Ok(Self {
            vars: parse_env(&contents),
        })
    }

    fn get(&self, key: &str) -> Option<String> {
        self.vars
            .iter()
            .rev()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.clone())
    }
}

fn valid_env_name(key: &str) -> bool {
    !key.is_empty() && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn parse_env(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line).trim_start();
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if !valid_env_name(key) {
            continue;
        }
        let mut value = value.trim();
        if value.len() >= 2
            && ((value.starts_with('"') && value.ends_with('"'))
                || (value.starts_with('\'') && value.ends_with('\'')))
        {
            value = &value[1..value.len() - 1];
        }
        out.push((key.to_owned(), value.to_owned()));
    }
    out
}

impl Config {
    #[cfg(test)]
    pub(crate) fn for_test(data: &Path, projects: &Path) -> Self {
        Self {
            bind: "127.0.0.1:0".parse().unwrap(),
            data_dir: data.to_path_buf(),
            projects_dir: projects.to_path_buf(),
            static_dir: PathBuf::from("static"),
            cookie_secure: false,
            token: "t".into(),
            token_source: "test".into(),
            model: ModelConfig {
                base_url: "http://127.0.0.1:1/v1".into(),
                api_key: String::new(),
                key_source: "test".into(),
                model: "test".into(),
                max_tokens: Some(1024),
                temperature: 0.0,
                timeout: Duration::from_secs(30),
                allow_net: false,
                context_limit: 8000,
                compact_at: None,
                reasoning_effort: None,
            },
            token_file: "/nonexistent/token".into(),
            toolchains: None,
            web: Default::default(),
            limits: Default::default(),
            child_env: Vec::new(),
            env_file: PathBuf::from("/nonexistent"),
        }
    }

    pub fn from_env() -> Result<Self, String> {
        Self::load(None, prepare_data_dir)
    }

    pub fn check_config(input: Option<impl Read>) -> Result<(), String> {
        use rustix::fs::{Access, access};

        let credentials = input
            .map(|reader| serde_json::from_reader(reader.take(512 * 1024)))
            .transpose()
            .map_err(|_| "invalid credential input".to_owned())?;
        let cfg = Self::load(credentials, validate_data_dir)?;
        for path in [&cfg.data_dir, &cfg.projects_dir]
            .into_iter()
            .chain(cfg.toolchains.as_ref())
        {
            if !path.is_dir()
                || access(path, Access::READ_OK | Access::WRITE_OK | Access::EXEC_OK).is_err()
            {
                return Err(format!(
                    "{} must be a readable, writable and searchable directory",
                    path.display()
                ));
            }
        }
        Ok(())
    }

    fn load(
        credentials: Option<Credentials>,
        data_check: fn(&Path) -> Result<(), String>,
    ) -> Result<Self, String> {
        let env_file = PathBuf::from(
            std::env::var("FORGE_ENV_FILE").unwrap_or_else(|_| DEFAULT_ENV_FILE.to_owned()),
        );
        let env_file = std::fs::canonicalize(&env_file).unwrap_or(env_file);
        let (settings, token_value) = credentials
            .map(|c| (Some(c.settings), Some(c.token)))
            .unwrap_or_default();
        let file = EnvFile::load(&env_file, settings)?;
        let lookup = |key: &str| -> Option<String> {
            std::env::var(key)
                .ok()
                .filter(|v| !v.trim().is_empty())
                .or_else(|| file.get(key))
        };

        let raw_bind = lookup("FORGE_BIND").unwrap_or_else(|| DEFAULT_BIND.to_owned());
        let absolute = |path: PathBuf| -> PathBuf { std::fs::canonicalize(&path).unwrap_or(path) };
        let bind: SocketAddr = raw_bind
            .parse()
            .map_err(|e| format!("invalid FORGE_BIND: {e}"))?;
        let allow_public = flag_from(lookup, "FORGE_ALLOW_PUBLIC")?;
        let cookie_secure = flag_from(lookup, "FORGE_COOKIE_SECURE")?;
        check_bind(bind, allow_public)?;

        let data_dir = absolute(PathBuf::from(
            lookup("FORGE_DATA_DIR").unwrap_or_else(|| DEFAULT_DATA_DIR.to_owned()),
        ));
        let projects_dir = absolute(PathBuf::from(
            lookup("FORGE_PROJECTS_DIR").unwrap_or_else(|| DEFAULT_PROJECTS_DIR.to_owned()),
        ));
        let static_dir = absolute(match lookup("FORGE_STATIC_DIR") {
            Some(p) => PathBuf::from(p),
            None => default_static_dir(),
        });
        data_check(&data_dir)?;
        let data_dir = absolute(data_dir);
        if !static_dir.join("index.html").is_file() {
            return Err(format!(
                "FORGE_STATIC_DIR {} has no index.html — the UI would be a 404",
                static_dir.display()
            ));
        }

        let token_file = absolute(PathBuf::from(
            lookup("FORGE_TOKEN_FILE").unwrap_or_else(|| DEFAULT_TOKEN_FILE.to_owned()),
        ));
        if [&data_dir, &env_file, &token_file]
            .iter()
            .any(|path| path.starts_with(&static_dir))
            || static_dir.starts_with(&data_dir)
        {
            return Err(
                "FORGE_STATIC_DIR must be separate from credentials and session storage".into(),
            );
        }
        if token_file == env_file {
            return Err("FORGE_TOKEN_FILE and FORGE_ENV_FILE must be separate".into());
        }
        for path in [&data_dir, &static_dir, &env_file, &token_file] {
            if path.starts_with(&projects_dir) || projects_dir.starts_with(path) {
                return Err(format!("FORGE_PROJECTS_DIR overlaps {}", path.display()));
            }
        }
        let (token, token_source) = match lookup("FORGE_TOKEN") {
            Some(_) if token_value.is_some() || in_credentials_dir(&token_file) => {
                return Err("remove FORGE_TOKEN to use the service credential".into());
            }
            Some(t) => (t, "the FORGE_TOKEN variable".to_owned()),
            None => token_from_file(&token_file, token_value)?,
        };
        if !crate::auth::valid_token(&token) {
            return Err(format!(
                "the token from {} must be 16-512 printable ASCII characters other than space, \
                 '\"', ';', ',' and '\\'",
                token_source
            ));
        }

        let model = ModelConfig::load(lookup)?;
        let toolchains =
            crate::engine::sandbox::configured_toolchains(lookup("FORGE_TOOLCHAINS_DIR"))?;
        if let Some(root) = &toolchains {
            for path in [
                &projects_dir,
                &data_dir,
                &static_dir,
                &env_file,
                &token_file,
            ] {
                let other = path
                    .canonicalize()
                    .or_else(|_| std::path::absolute(path))
                    .map_err(|e| format!("cannot resolve {}: {e}", path.display()))?;
                if root.starts_with(&other) || other.starts_with(root) {
                    return Err(format!(
                        "FORGE_TOOLCHAINS_DIR {} overlaps {}",
                        root.display(),
                        other.display()
                    ));
                }
            }
        }

        let mut child_env = Vec::new();
        for (k, v) in file.vars.iter().rev() {
            if !reserved(k, &model.key_source)
                && !child_env.iter().any(|(existing, _)| existing == k)
            {
                child_env.push((k.clone(), v.clone()));
            }
        }

        Ok(Self {
            bind,
            data_dir,
            projects_dir,
            toolchains,
            static_dir,
            cookie_secure,
            token,
            token_source,
            env_file,
            token_file,
            limits: crate::limits::Limits::load(lookup)?,
            model,
            web: forge_web::WebConfig::load(lookup),
            child_env,
        })
    }
}

fn reserved(key: &str, key_env: &str) -> bool {
    key == key_env
        || !matches!(
            key,
            "CARGO_BUILD_JOBS"
                | "CARGO_TERM_COLOR"
                | "CARGO_INCREMENTAL"
                | "RUST_LOG"
                | "RUST_BACKTRACE"
                | "RUST_TEST_THREADS"
                | "GOMAXPROCS"
                | "RAYON_NUM_THREADS"
                | "OMP_NUM_THREADS"
                | "NO_COLOR"
                | "CI"
                | "TZ"
        )
}

fn flag_from(lookup: impl Fn(&str) -> Option<String>, key: &str) -> Result<bool, String> {
    match lookup(key).as_deref().map(str::trim) {
        None | Some("") | Some("0") | Some("false") => Ok(false),
        Some("1") | Some("true") => Ok(true),
        Some(_) => Err(format!("{key} must be 0, 1, true or false")),
    }
}

fn check_bind(bind: SocketAddr, allow_public: bool) -> Result<(), String> {
    let ip = bind.ip().to_canonical();
    if bind.port() == 0 {
        return Err(format!("invalid FORGE_BIND {bind}: port must be 1–65535"));
    }
    if ip.is_multicast() || ip == std::net::Ipv4Addr::BROADCAST {
        return Err(format!(
            "invalid FORGE_BIND {bind}: expected a unicast address"
        ));
    }
    if ip.is_unspecified() && !allow_public {
        return Err(format!(
            "refusing to listen on {bind}: a wildcard address exposes the UI to every network. \
             Bind a specific address with FORGE_BIND, or set FORGE_ALLOW_PUBLIC=1 deliberately"
        ));
    }
    Ok(())
}

fn validate_data_dir(path: &Path) -> Result<(), String> {
    use rustix::fs::{Access, access};

    let meta = std::fs::metadata(path)
        .map_err(|e| format!("cannot stat the data dir {}: {e}", path.display()))?;
    if !meta.is_dir() {
        return Err(format!("{} is not a directory", path.display()));
    }
    if meta.permissions().mode() & 0o077 != 0 {
        return Err(format!(
            "{} is readable by other users (mode {:03o}); point FORGE_DATA_DIR at a \
                 private directory or chmod 700 it yourself",
            path.display(),
            meta.permissions().mode() & 0o777
        ));
    }
    for name in [
        ".lock",
        "forge.db",
        "forge.db-wal",
        "forge.db-shm",
        "forge.db-journal",
    ] {
        let file = path.join(name);
        let info = match file.symlink_metadata() {
            Ok(info) => info,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("cannot inspect FORGE_DATA_DIR/{name}: {e}")),
        };
        if !info.is_file() || info.nlink() != 1 {
            return Err(format!(
                "FORGE_DATA_DIR/{name} must be a regular file without links"
            ));
        }
        if let Err(e) = access(&file, Access::READ_OK | Access::WRITE_OK)
            && e != rustix::io::Errno::NOENT
        {
            return Err(format!("cannot read and write FORGE_DATA_DIR/{name}: {e}"));
        }
    }
    Ok(())
}

fn prepare_data_dir(path: &Path) -> Result<(), String> {
    if !path
        .try_exists()
        .map_err(|e| format!("cannot inspect {}: {e}", path.display()))?
    {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)
            .map_err(|e| format!("cannot create the data dir {}: {e}", path.display()))?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("cannot tighten permissions on {}: {e}", path.display()))?;
    }
    validate_data_dir(path)?;
    tempfile::tempfile_in(path)
        .map_err(|e| format!("the data dir {} is not writable: {e}", path.display()))?;
    Ok(())
}

fn in_credentials_dir(path: &Path) -> bool {
    std::env::var_os("CREDENTIALS_DIRECTORY")
        .is_some_and(|dir| !dir.is_empty() && path.parent() == Some(Path::new(&dir)))
}

fn system_credential(path: &Path, meta: &std::fs::Metadata) -> bool {
    let Some(dir) = path.parent() else {
        return false;
    };
    dir.parent() == Some(Path::new("/run/credentials"))
        && in_credentials_dir(path)
        && meta.uid() == 0
        && meta.gid() == 0
        && meta.mode() & 0o777 == 0o440
        && dir
            .metadata()
            .is_ok_and(|d| d.uid() == 0 && d.gid() == 0 && d.mode() & 0o027 == 0)
}

fn read_secret(path: &Path, limit: u64, supplied: Option<String>) -> Result<String, String> {
    if let Some(value) = supplied {
        if value.len() as u64 > limit {
            return Err(format!("{} exceeds {limit} bytes", path.display()));
        }
        return Ok(value);
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .open(path)
        .map_err(|e| format!("cannot open {}: {e}", path.display()))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("cannot stat {}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    if meta.permissions().mode() & 0o077 != 0 && !system_credential(path, &meta) {
        return Err(format!("{} must be private (chmod 600)", path.display()));
    }
    let mut buf = String::new();
    file.take(limit + 1)
        .read_to_string(&mut buf)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    if buf.len() as u64 > limit {
        return Err(format!("{} exceeds {limit} bytes", path.display()));
    }
    Ok(buf)
}

fn token_from_file(path: &Path, supplied: Option<String>) -> Result<(String, String), String> {
    let buf = read_secret(path, MAX_TOKEN_BYTES, supplied)?;
    let token = buf.trim().to_owned();
    if token.is_empty() {
        return Err(format!("the token file {} is empty", path.display()));
    }
    Ok((token, path.display().to_string()))
}

fn default_static_dir() -> PathBuf {
    let candidate = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../static");
    candidate.canonicalize().unwrap_or(candidate)
}

pub fn valid_project_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

pub fn valid_request_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub fn valid_session_id(id: &str) -> bool {
    (8..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn disk_usage(path: &Path) -> Option<DiskUsage> {
    let stat = rustix::fs::statvfs(path).ok()?;
    let block = if stat.f_frsize == 0 {
        stat.f_bsize
    } else {
        stat.f_frsize
    };
    Some(DiskUsage {
        total_bytes: stat.f_blocks.saturating_mul(block),
        free_bytes: stat.f_bavail.saturating_mul(block),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_model_settings_are_named_without_echoing_input() {
        for (setting, value) in [
            ("FORGE_TEMPERATURE", "NaN"),
            ("FORGE_TEMPERATURE", "inf"),
            ("FORGE_LLM_TIMEOUT_SECS", "600s"),
            ("FORGE_SANDBOX_NET", "private-test-value"),
            ("FORGE_LLM_API_KEY", "invalid key"),
        ] {
            let result = ModelConfig::load(|name| match name {
                "FORGE_LLM_BASE_URL" => Some("https://model.example/v1".into()),
                "FORGE_LLM_MODEL" => Some("fixture".into()),
                _ => (name == setting).then(|| value.to_owned()),
            });
            let error = result.err().unwrap();
            assert!(error.contains(setting) && !error.contains(value));
        }
    }

    #[test]
    fn model_requires_an_explicit_destination_and_selects_only_one_key() {
        let load = |text: &str| {
            let file = EnvFile {
                vars: parse_env(text),
            };
            ModelConfig::load(|name| file.get(name))
        };
        let base = "FORGE_LLM_BASE_URL=https://model.example/v1";
        let settings = format!("{base}\nFORGE_LLM_MODEL=local\nFORGE_LLM_API_KEY=default-key");
        for text in ["", "FORGE_LLM_BASE_URL= ", "FORGE_LLM_MODEL=local"] {
            assert!(load(text).err().unwrap().contains("FORGE_LLM_BASE_URL"));
        }
        assert!(load(base).err().unwrap().contains("FORGE_LLM_MODEL"));
        assert_eq!(load(&settings).unwrap().api_key, "default-key");
        assert_eq!(
            load(&settings.replace("default-key", "local"))
                .unwrap()
                .api_key,
            "local"
        );
        let custom = format!("{settings}\nFORGE_LLM_KEY_ENV=CUSTOM_MODEL_KEY");
        assert!(load(&custom).unwrap().api_key.is_empty());
        let model = load(&format!("{custom}\nCUSTOM_MODEL_KEY=selected-key")).unwrap();
        assert_eq!(model.key_source, "CUSTOM_MODEL_KEY");
        assert_eq!(model.api_key, "selected-key");
        assert!(load(&format!("{settings}\nFORGE_LLM_KEY_ENV=bad name")).is_err());
    }

    #[test]
    fn context_policy_is_provider_independent_and_proportional() {
        assert_eq!(context_limit(None).unwrap(), 1_000_000);
        assert!(context_limit(Some("1M")).is_err());
        for (window, reserve, margin, trigger) in [
            (1_000_000, 65_536, 16_384, 918_080),
            (500_000, 32_768, 8_192, 459_040),
            (250_000, 16_384, 4_096, 229_520),
            (4_000_000, 262_144, 65_536, 3_672_320),
            (8_000, 525, 132, 7_343),
        ] {
            let b = ContextBudget::new(
                context_limit(Some(&window.to_string())).unwrap(),
                None,
                None,
            );
            assert_eq!((b.reserve, b.margin, b.trigger), (reserve, margin, trigger));
            assert_eq!(b.input, b.trigger);
            assert!(b.summary_input >= b.input);
            assert!(b.output_limit.is_none());
        }
        let b = ContextBudget::new(500_000, Some(100_000), Some(450_000));
        assert_eq!(b.input, 391_808);
        assert_eq!(b.trigger, b.input);
        assert_eq!(b.summary_input, b.input);
    }

    #[test]
    fn attachments_use_the_window_even_with_an_early_compaction_trigger() {
        for window in [8_000, 32_000, 400_000, 1_000_000, 4_000_000] {
            let b = ContextBudget::new(window, None, Some(4096));
            assert_eq!(b.attachment_tokens, (window * 35 / 100) as usize);
            assert_eq!(
                forge_protocol::text_tokens(b.prompt_limits().attachment_bytes()),
                b.attachment_tokens
            );
            assert_eq!(b.trigger, 4096);
        }
        let b = ContextBudget::new(1_000_000, Some(980_000), None);
        assert_eq!(b.attachment_tokens, b.input / 2);
    }

    #[test]
    fn provider_default_and_explicit_none_are_distinct() {
        assert_eq!(parse_effort("auto").unwrap(), None);
        assert_eq!(parse_effort("none").unwrap().as_deref(), Some("none"));
        assert_eq!(parse_effort("MAX").unwrap().as_deref(), Some("max"));
        assert!(parse_effort("max low").is_err());
    }

    #[test]
    fn env_files_parse_quotes_exports_and_comments() {
        let vars = parse_env("# keys\nexport A=1\nB=\"two words\"\nC='x'\nD=\nBAD KEY=1\nE=a=b\n");
        assert_eq!(vars[0], ("A".to_owned(), "1".to_owned()));
        assert_eq!(vars[1], ("B".to_owned(), "two words".to_owned()));
        assert_eq!(vars[2], ("C".to_owned(), "x".to_owned()));
        assert_eq!(vars[3], ("D".to_owned(), String::new()));
        assert_eq!(vars[4], ("E".to_owned(), "a=b".to_owned()));
        assert!(!vars.iter().any(|(k, _)| k == "BAD"));
    }

    #[test]
    fn listener_policy_covers_both_families_and_mapped_ipv4() {
        for addr in [
            DEFAULT_BIND,
            "[::1]:8787",
            "192.0.2.1:443",
            "[2001:db8::1]:8787",
        ] {
            assert!(check_bind(addr.parse().unwrap(), false).is_ok(), "{addr}");
        }
        for addr in ["0.0.0.0:8787", "[::]:8787", "[::ffff:0.0.0.0]:8787"] {
            let bind = addr.parse().unwrap();
            assert!(check_bind(bind, false).is_err(), "{addr}");
            assert!(check_bind(bind, true).is_ok(), "{addr}");
        }
        for addr in [
            "127.0.0.1:0",
            "255.255.255.255:8787",
            "[::ffff:255.255.255.255]:8787",
            "224.0.0.1:8787",
            "[ff02::1]:8787",
        ] {
            assert!(check_bind(addr.parse().unwrap(), true).is_err(), "{addr}");
        }
    }

    #[test]
    fn project_and_session_validators_reject_traversal() {
        assert!(valid_project_name("forge"));
        assert!(valid_project_name("a-1_b"));
        assert!(!valid_project_name("../etc"));
        assert!(!valid_project_name("Forge"));
        assert!(!valid_project_name(""));
        let id = uuid::Uuid::now_v7().to_string();
        assert!(valid_session_id(&id));
        assert!(valid_session_id("nope-nope-nope"));
        assert!(!valid_session_id("../../etc/passwd"));
        assert!(!valid_session_id("UPPER---"));
        assert!(valid_request_id("perm-0192f0-aa11"));
        assert!(valid_request_id("req-0001-aaaaaaaa"));
        assert!(!valid_request_id("../../x"));
        assert!(!valid_request_id(""));
    }

    #[test]
    fn reserved_keys_never_leak_to_children() {
        let key = "CUSTOM_MODEL_KEY";
        assert!(reserved("FORGE_TOKEN", key));
        assert!(reserved("PROVIDER_API_KEY_TOKEN", key));
        assert!(reserved("LD_PRELOAD", key));
        assert!(reserved("FORGE_LLM_API_KEY", key));
        assert!(reserved("EXTERNAL_API_KEY", key));
        assert!(reserved("CLOUD_SECRET_ACCESS_KEY", key));
        assert!(reserved(key, key));
        assert!(reserved("SOME_KEY", key));
        assert!(reserved("API_KEY", key));
        assert!(reserved("FORGE_TOOLCHAINS_DIR", key));
        assert!(reserved("TOOLCHAINS_DIR", key));
        assert!(reserved("CARGO_HOME", key));
        assert!(reserved("RUST_LOG", "RUST_LOG"));
        assert!(reserved("UNKNOWN_SETTING", key));
        assert!(reserved("SERVICE_TOKEN", key));
        assert!(!reserved("CARGO_TERM_COLOR", key));
        assert!(!reserved("RUST_LOG", key));
    }

    #[test]
    fn data_dir_is_created_with_tight_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("sessions");
        assert!(validate_data_dir(&target).is_err());
        assert!(!target.exists());
        prepare_data_dir(&target).unwrap();
        let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
    }

    #[test]
    fn existing_storage_files_must_be_regular_and_unaliased() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("sessions");
        prepare_data_dir(&data).unwrap();
        assert_eq!(data.read_dir().unwrap().count(), 0);
        let db = data.join("forge.db");
        std::fs::write(&db, b"fixture").unwrap();
        validate_data_dir(&data).unwrap();
        let alias = root.path().join("alias");
        std::fs::hard_link(&db, &alias).unwrap();
        assert!(validate_data_dir(&data).unwrap_err().contains("forge.db"));
        std::fs::remove_file(alias).unwrap();
        let wal = data.join("forge.db-wal");
        std::os::unix::fs::symlink(&db, &wal).unwrap();
        assert!(
            validate_data_dir(&data)
                .unwrap_err()
                .contains("forge.db-wal")
        );
        std::fs::remove_file(wal).unwrap();
        std::fs::create_dir(data.join(".lock")).unwrap();
        assert!(validate_data_dir(&data).unwrap_err().contains(".lock"));
        assert_eq!(std::fs::read(db).unwrap(), b"fixture");
    }

    #[test]
    fn token_files_are_trimmed_and_required() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("web_token");
        assert!(token_from_file(&path, None).is_err());
        std::fs::write(&path, "  abcdefghijklmnop \n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(token_from_file(&path, None).is_err());
        assert!(EnvFile::load(&path, None).is_err());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o440)).unwrap();
        assert!(token_from_file(&path, None).is_err());
        assert!(EnvFile::load(&path, None).is_err());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let (token, source) = token_from_file(&path, None).unwrap();
        assert_eq!(token, "abcdefghijklmnop");
        assert!(source.contains("web_token"));
        std::fs::write(&path, "a".repeat(513)).unwrap();
        assert!(token_from_file(&path, None).is_err());
        std::fs::write(&path, "   \n").unwrap();
        assert!(token_from_file(&path, None).is_err());
    }

    #[test]
    fn now_ms_is_plausible() {
        assert!(now_ms() > 1_700_000_000_000);
    }

    #[test]
    fn disk_usage_reports_a_real_filesystem() {
        let usage = disk_usage(Path::new("/toolchains")).or_else(|| disk_usage(Path::new("/")));
        let usage = usage.expect("statvfs");
        assert!(usage.total_bytes > 0);
        assert!(usage.free_bytes <= usage.total_bytes);
    }
}
