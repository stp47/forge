use serde::{Deserialize, Serialize};

pub const MAX_PROMPT_BYTES: usize = 7 * 1024 * 1024;
pub const TEXT_BYTES_PER_TOKEN: usize = 3;

pub fn text_tokens(bytes: usize) -> usize {
    bytes.div_ceil(TEXT_BYTES_PER_TOKEN)
}

pub fn slash_parts(text: &str) -> Option<(&str, &str)> {
    let rest = text.trim().strip_prefix('/')?;
    let (name, args) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return None;
    }
    Some((name, args.trim()))
}

pub fn prompt_fits_wire(text: &str) -> bool {
    if text.len() > MAX_PROMPT_BYTES - 2 {
        return false;
    }
    text.len() <= (MAX_PROMPT_BYTES - 2) / 6
        || text
            .bytes()
            .map(|b| match b {
                b'"' | b'\\' | b'\n' | b'\r' | b'\t' | 8 | 12 => 2,
                0..=31 => 6,
                _ => 1,
            })
            .sum::<usize>()
            <= MAX_PROMPT_BYTES - 2
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptLimits {
    pub input_tokens: usize,
    pub attachment_tokens: usize,
}

impl PromptLimits {
    pub fn attachment_bytes(self) -> usize {
        self.attachment_tokens * TEXT_BYTES_PER_TOKEN
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventEnvelope {
    pub seq: u64,
    pub ts: u64,
    pub kind: EventKind,
}

impl EventEnvelope {
    #[must_use]
    pub fn new(seq: u64, ts: u64, kind: EventKind) -> Self {
        Self { seq, ts, kind }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EventKind {
    UserMessage {
        text: String,
    },
    ThoughtDelta {
        text: String,
    },
    ThoughtDone,
    MessageDelta {
        text: String,
    },
    MessageDone,
    Usage {
        prompt_tokens: u32,
        completion_tokens: u32,
    },
    AccessChanged,
    ToolCall {
        id: String,
        title: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        kind: String,
        status: ToolStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input: Option<String>,
    },
    ToolCallUpdate {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<ToolStatus>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content: Option<String>,
    },
    PermissionRequest {
        req_id: String,
        tool_call_id: String,
        title: String,
        options: Vec<PermissionChoice>,
    },
    PermissionResolved {
        req_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        option_id: Option<String>,
    },
    TurnState {
        state: TurnPhase,
    },
    SystemNotice {
        text: String,
    },
    Error {
        message: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolStatus {
    Pending,
    Running,
    Ok,
    Error,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnPhase {
    Idle,
    Running,
    WaitingPermission,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionChoice {
    pub id: String,
    pub name: String,
    pub kind: String,
}

impl PermissionChoice {
    #[must_use]
    pub fn new(id: impl Into<String>, name: impl Into<String>, kind: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            kind: kind.into(),
        }
    }
}

pub use TurnPhase as SessionStatus;

#[derive(Debug, Serialize, Deserialize)]
pub struct HistoryPage {
    pub events: Vec<EventEnvelope>,
    pub through: u64,
    pub before: Option<u64>,
    pub instance: String,
    pub phase: TurnPhase,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessPolicy {
    ReadOnly,
    #[default]
    Ask,
    Auto,
}

impl AccessPolicy {
    #[must_use]
    pub fn persistent(self) -> Self {
        match self {
            Self::Auto => Self::Ask,
            policy => policy,
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UsageTotals {
    pub requests: u64,
    pub child_requests: u64,
    pub summary_requests: u64,
    pub summary_cache_input: u64,
    pub summary_cache_hits: u64,
    pub summaries_used: u64,
    pub missing: u64,
    pub last_main_input: Option<u32>,
    pub last_window: u32,
    pub last_selection: u64,
    pub failed_requests: u64,
    pub input: u64,
    pub output: u64,
    pub cache_input: u64,
    pub cache_hits: u64,
    pub compactions: u64,
    pub main_cache_input: u64,
    pub main_cache_hits: u64,
    pub last_main_cached: Option<u32>,
    pub prefix_comparisons: u64,
    pub prefix_matches: u64,
    pub prefix_messages: u64,
    pub prefix_hash: u64,
    pub last_estimate: u64,
    pub last_fixed_estimate: u64,
    pub last_after_compaction: Option<u64>,
    pub last_before_compaction: Option<u64>,
}

impl UsageTotals {
    fn is_empty(&self) -> bool {
        self.requests == 0 && self.compactions == 0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionMeta {
    #[serde(default, skip_serializing_if = "UsageTotals::is_empty")]
    pub usage: UsageTotals,
    pub id: String,
    pub project: String,
    pub title: String,
    pub created_at: u64,
    pub updated_at: u64,
    pub status: SessionStatus,
    pub last_seq: u64,
    pub turns: u32,
    pub access: AccessPolicy,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ProjectFiles {
    pub entries: Vec<ProjectEntry>,
    pub next: Option<String>,
    pub partial: bool,
    pub source_available: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ProjectEntry {
    pub name: String,
    pub size: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectInfo {
    pub name: String,
    pub path: String,
    pub sessions: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSummary {
    pub id: String,
    pub project: String,
    pub title: String,
    pub status: SessionStatus,
    pub created_at: u64,
    pub updated_at: u64,
    pub last_seq: u64,
    pub turns: u32,
    pub access: AccessPolicy,
}

impl SessionSummary {
    #[must_use]
    pub fn from_meta(meta: &SessionMeta) -> Self {
        Self {
            id: meta.id.clone(),
            project: meta.project.clone(),
            title: meta.title.clone(),
            status: meta.status,
            created_at: meta.created_at,
            updated_at: meta.updated_at,
            last_seq: meta.last_seq,
            turns: meta.turns,
            access: meta.access,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskUsage {
    pub total_bytes: u64,
    pub free_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentStatus {
    pub alive: bool,
    pub project: String,
    pub started_at: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub last_error: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusResponse {
    pub version: String,
    pub uptime_s: u64,
    pub sessions: usize,
    pub live_sessions: usize,
    pub running: usize,
    pub waiting_permission: usize,
    pub data_dir: String,
    pub toolchains: DiskUsage,
    pub projects: Vec<String>,

    pub storage_write_failures: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentStatus>,
}

pub const REASONING_EFFORTS: &[&str] = &[
    "auto", "none", "minimal", "low", "medium", "high", "xhigh", "max",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlashCommandInfo {
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub args: String,
    pub description: String,
}

impl SlashCommandInfo {
    #[must_use]
    pub fn new(name: &str, args: &str, description: &str) -> Self {
        Self {
            name: name.to_owned(),
            args: args.to_owned(),
            description: description.to_owned(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandFailure {
    NoSession,
    Busy,
    MissingProject,
    Storage,
    SettingsBusy,
    ReadOnly,
    InvalidCommand,
    Unknown(String),
    UnexpectedArguments(String),
    Preference(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CommandReport {
    Failure { reason: CommandFailure },
    Model { value: String, configured: String },
    Reasoning { value: String, configured: String },
    Selection { model: String, effort: String },
    Access { read_only: bool },
    Yolo { enabled: bool },
    NoChanges,
    Context(ContextReport),
    Status(StatusReport),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextReport {
    pub model: String,
    pub effort: String,
    pub limit: u32,
    pub input: usize,
    pub trigger: usize,
    pub output_limit: Option<u32>,
    pub reserve: u32,
    pub margin: u32,
    pub changed: bool,
    pub usage: UsageTotals,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusReport {
    pub version: String,
    pub uptime_secs: u64,
    pub data_dir: String,
    pub live: usize,
    pub running: usize,
    pub waiting: usize,
    pub failures: u64,
    pub model: String,
    pub effort: String,
    pub storage: String,
    pub free_slots: usize,
    pub shell_slots: usize,
    pub shells_per_agent: usize,
    pub toolchains: Option<String>,
    pub disk_bytes: Option<(u64, u64)>,
    pub session: Option<SessionReport>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionReport {
    pub id: String,
    pub phase: TurnPhase,
    pub project: String,
    pub remaining: Option<usize>,
    pub active: Option<(String, String)>,
    pub access: AccessPolicy,
    pub max_steps: usize,
    pub active_secs: u64,
    pub wait_secs: u64,
    pub bash_secs: u64,
    pub bash_max_secs: u64,
    pub git: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report: Option<Box<CommandReport>>,
    pub ok: bool,
    pub output: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<SessionSummary>,
}

impl CommandResult {
    #[must_use]
    pub fn failure(reason: CommandFailure) -> Self {
        let detail = match &reason {
            CommandFailure::NoSession => "no active session".into(),
            CommandFailure::Busy => "a turn is already running".into(),
            CommandFailure::MissingProject => "project directory missing".into(),
            CommandFailure::Storage => "session storage failed".into(),
            CommandFailure::SettingsBusy => "settings can only change between turns".into(),
            CommandFailure::ReadOnly => {
                "YOLO is unavailable while project access is read-only".into()
            }
            CommandFailure::InvalidCommand => "not a slash command".into(),
            CommandFailure::Unknown(name) => format!("unknown command /{name}"),
            CommandFailure::UnexpectedArguments(name) => format!("/{name} does not take arguments"),
            CommandFailure::Preference(e) => format!("Could not save setting. {e}"),
        };
        Self {
            report: Some(Box::new(CommandReport::Failure { reason })),
            ..Self::error(detail)
        }
    }

    #[must_use]
    pub fn report(report: CommandReport) -> Self {
        Self {
            report: Some(Box::new(report)),
            ..Self::text("")
        }
    }

    #[must_use]
    pub fn text(output: impl Into<String>) -> Self {
        Self {
            ok: true,
            output: output.into(),
            report: None,
            session: None,
        }
    }

    #[must_use]
    pub fn error(message: impl Into<String>) -> Self {
        Self {
            ok: false,
            output: message.into(),
            report: None,
            session: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoginRequest {
    pub token: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OkResponse {
    pub ok: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateSessionRequest {
    pub project: String,
    #[serde(default)]
    pub title: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewProjectRequest {
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptBody {
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptAccepted {
    pub seq: u64,
    pub status: SessionStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PermissionBody {
    #[serde(default)]
    pub option_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlashBody {
    pub command: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffResponse {
    pub project: String,
    pub stat: String,
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BootstrapResponse {
    pub version: String,
    pub data_dir: String,
    pub projects: Vec<ProjectInfo>,
    pub sessions: Vec<SessionSummary>,
    pub commands: Vec<SlashCommandInfo>,
    pub max_body_bytes: usize,
    pub prompt_limits: PromptLimits,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiError {
    pub error: String,
}

impl ApiError {
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            error: message.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TS: u64 = 1_700_000_000_000;

    fn env(seq: u64, kind: EventKind) -> EventEnvelope {
        EventEnvelope::new(seq, TS, kind)
    }

    #[test]
    fn wire_snapshot_every_event_kind() {
        let cases = [
            (
                env(
                    1,
                    EventKind::UserMessage {
                        text: "hi \"there\"\n".into(),
                    },
                ),
                r#"{"seq":1,"ts":1700000000000,"kind":{"type":"user_message","text":"hi \"there\"\n"}}"#,
            ),
            (
                env(2, EventKind::ThoughtDelta { text: "hm".into() }),
                r#"{"seq":2,"ts":1700000000000,"kind":{"type":"thought_delta","text":"hm"}}"#,
            ),
            (
                env(3, EventKind::ThoughtDone),
                r#"{"seq":3,"ts":1700000000000,"kind":{"type":"thought_done"}}"#,
            ),
            (
                env(4, EventKind::MessageDelta { text: "ok".into() }),
                r#"{"seq":4,"ts":1700000000000,"kind":{"type":"message_delta","text":"ok"}}"#,
            ),
            (
                env(5, EventKind::MessageDone),
                r#"{"seq":5,"ts":1700000000000,"kind":{"type":"message_done"}}"#,
            ),
            (
                env(
                    6,
                    EventKind::ToolCall {
                        id: "t1".into(),
                        title: "bash".into(),
                        kind: "execute".into(),
                        status: ToolStatus::Running,
                        input: Some("{\"command\":\"ls\"}".into()),
                    },
                ),
                r#"{"seq":6,"ts":1700000000000,"kind":{"type":"tool_call","id":"t1","title":"bash","kind":"execute","status":"running","input":"{\"command\":\"ls\"}"}}"#,
            ),
            (
                env(
                    7,
                    EventKind::ToolCall {
                        id: "t2".into(),
                        title: "read".into(),
                        kind: String::new(),
                        status: ToolStatus::Pending,
                        input: None,
                    },
                ),
                r#"{"seq":7,"ts":1700000000000,"kind":{"type":"tool_call","id":"t2","title":"read","status":"pending"}}"#,
            ),
            (
                env(
                    8,
                    EventKind::ToolCallUpdate {
                        id: "t1".into(),
                        status: Some(ToolStatus::Ok),
                        title: None,
                        content: Some("file.rs".into()),
                    },
                ),
                r#"{"seq":8,"ts":1700000000000,"kind":{"type":"tool_call_update","id":"t1","status":"ok","content":"file.rs"}}"#,
            ),
            (
                env(
                    9,
                    EventKind::ToolCallUpdate {
                        id: "t1".into(),
                        status: Some(ToolStatus::Cancelled),
                        title: None,
                        content: None,
                    },
                ),
                r#"{"seq":9,"ts":1700000000000,"kind":{"type":"tool_call_update","id":"t1","status":"cancelled"}}"#,
            ),
            (
                env(
                    10,
                    EventKind::PermissionRequest {
                        req_id: "p1".into(),
                        tool_call_id: "t1".into(),
                        title: "write".into(),
                        options: vec![PermissionChoice::new("allow", "Allow", "allow_once")],
                    },
                ),
                r#"{"seq":10,"ts":1700000000000,"kind":{"type":"permission_request","req_id":"p1","tool_call_id":"t1","title":"write","options":[{"id":"allow","name":"Allow","kind":"allow_once"}]}}"#,
            ),
            (
                env(
                    11,
                    EventKind::PermissionResolved {
                        req_id: "p1".into(),
                        option_id: Some("allow".into()),
                    },
                ),
                r#"{"seq":11,"ts":1700000000000,"kind":{"type":"permission_resolved","req_id":"p1","option_id":"allow"}}"#,
            ),
            (
                env(
                    12,
                    EventKind::PermissionResolved {
                        req_id: "p2".into(),
                        option_id: None,
                    },
                ),
                r#"{"seq":12,"ts":1700000000000,"kind":{"type":"permission_resolved","req_id":"p2"}}"#,
            ),
            (
                env(
                    13,
                    EventKind::TurnState {
                        state: TurnPhase::WaitingPermission,
                    },
                ),
                r#"{"seq":13,"ts":1700000000000,"kind":{"type":"turn_state","state":"waiting_permission"}}"#,
            ),
            (
                env(
                    14,
                    EventKind::SystemNotice {
                        text: "note".into(),
                    },
                ),
                r#"{"seq":14,"ts":1700000000000,"kind":{"type":"system_notice","text":"note"}}"#,
            ),
            (
                env(
                    15,
                    EventKind::Error {
                        message: "boom".into(),
                    },
                ),
                r#"{"seq":15,"ts":1700000000000,"kind":{"type":"error","message":"boom"}}"#,
            ),
            (
                env(
                    16,
                    EventKind::Usage {
                        prompt_tokens: 120,
                        completion_tokens: 34,
                    },
                ),
                r#"{"seq":16,"ts":1700000000000,"kind":{"type":"usage","prompt_tokens":120,"completion_tokens":34}}"#,
            ),
        ];
        for (env, want) in cases {
            let got = serde_json::to_string(&env).expect("serialize");
            assert_eq!(
                got, want,
                "seq {} changed the persisted wire bytes",
                env.seq
            );
            assert_eq!(
                serde_json::from_str::<EventEnvelope>(want).expect("every snapshot must parse"),
                env
            );
        }
    }

    #[test]
    fn enum_wire_spellings_are_pinned() {
        for (status, want) in [
            (ToolStatus::Pending, r#""pending""#),
            (ToolStatus::Running, r#""running""#),
            (ToolStatus::Ok, r#""ok""#),
            (ToolStatus::Error, r#""error""#),
            (ToolStatus::Cancelled, r#""cancelled""#),
        ] {
            assert_eq!(serde_json::to_string(&status).unwrap(), want);
        }
        for (phase, want) in [
            (TurnPhase::Idle, r#""idle""#),
            (TurnPhase::Running, r#""running""#),
            (TurnPhase::WaitingPermission, r#""waiting_permission""#),
        ] {
            assert_eq!(serde_json::to_string(&phase).unwrap(), want);
        }
        for (status, want) in [
            (SessionStatus::Idle, r#""idle""#),
            (SessionStatus::Running, r#""running""#),
            (SessionStatus::WaitingPermission, r#""waiting_permission""#),
        ] {
            assert_eq!(serde_json::to_string(&status).unwrap(), want);
        }
    }

    const META_JSON: &str = r#"{"id":"0199-abc","project":"forge","title":"first","created_at":10,"updated_at":20,"status":"idle","last_seq":42,"turns":3,"access":"ask"}"#;
    const SUMMARY_JSON: &str = r#"{"id":"0199-abc","project":"forge","title":"first","status":"idle","created_at":10,"updated_at":20,"last_seq":42,"turns":3,"access":"ask"}"#;
    const BOOT_JSON: &str = r#"{"version":"0.1.0","data_dir":"/tmp/s","projects":[{"name":"forge","path":"/projects/forge","sessions":2}],"sessions":[{"id":"0199-abc","project":"forge","title":"first","status":"idle","created_at":10,"updated_at":20,"last_seq":42,"turns":3,"access":"ask"}],"commands":[{"name":"status","description":"server status"}],"max_body_bytes":8388608,"prompt_limits":{"input_tokens":918080,"attachment_tokens":350000}}"#;

    fn sample_meta() -> SessionMeta {
        SessionMeta {
            usage: Default::default(),
            id: "0199-abc".into(),
            project: "forge".into(),
            title: "first".into(),
            created_at: 10,
            updated_at: 20,
            status: SessionStatus::Idle,
            last_seq: 42,
            turns: 3,
            access: AccessPolicy::Ask,
        }
    }

    #[test]
    fn session_meta_wire_snapshot() {
        let meta = sample_meta();
        assert_eq!(serde_json::to_string(&meta).unwrap(), META_JSON);
        assert_eq!(
            serde_json::from_str::<SessionMeta>(META_JSON).unwrap(),
            meta
        );
    }

    #[test]
    fn session_access_is_carried_from_the_meta_into_the_summary() {
        let mut meta = sample_meta();
        meta.access = AccessPolicy::ReadOnly;
        assert_eq!(
            SessionSummary::from_meta(&meta).access,
            AccessPolicy::ReadOnly
        );
    }

    #[test]
    fn session_summary_wire_snapshot_has_no_defaults() {
        let summary = SessionSummary::from_meta(&sample_meta());
        assert_eq!(serde_json::to_string(&summary).unwrap(), SUMMARY_JSON);
        assert_eq!(
            serde_json::from_str::<SessionSummary>(SUMMARY_JSON).unwrap(),
            summary
        );
    }

    #[test]
    fn slash_commands_are_distinct_from_paths_and_source_text() {
        for text in [
            "/",
            "/src/main.rs explain",
            "// hello",
            "/file.md",
            "/a:b",
            "/etc/hosts\n\n[document]",
        ] {
            assert_eq!(slash_parts(text), None);
        }
        assert_eq!(slash_parts(" /MoDel\t org/id  "), Some(("MoDel", "org/id")));
        assert_eq!(slash_parts("/readonly"), Some(("readonly", "")));
    }

    #[test]
    fn prompt_size_includes_json_escaping() {
        for ch in ['x', '"', '\\', '\n', '\r', '\t', '\u{1}', '\u{8}', '🦀'] {
            let size = serde_json::to_string(&ch).unwrap().len() - 2;
            let mut s = ch.to_string().repeat((MAX_PROMPT_BYTES - 2) / size);
            assert!(prompt_fits_wire(&s));
            s.push(ch);
            assert!(!prompt_fits_wire(&s));
        }
    }

    #[test]
    fn bootstrap_wire_snapshot_skips_empty_command_args() {
        let boot = BootstrapResponse {
            version: "0.1.0".into(),
            data_dir: "/tmp/s".into(),
            projects: vec![ProjectInfo {
                name: "forge".into(),
                path: "/projects/forge".into(),
                sessions: 2,
            }],
            sessions: vec![SessionSummary::from_meta(&sample_meta())],
            commands: vec![SlashCommandInfo::new("status", "", "server status")],
            max_body_bytes: 8 * 1024 * 1024,
            prompt_limits: PromptLimits {
                input_tokens: 918_080,
                attachment_tokens: 350_000,
            },
        };
        assert_eq!(serde_json::to_string(&boot).unwrap(), BOOT_JSON);
        assert_eq!(
            serde_json::from_str::<BootstrapResponse>(BOOT_JSON).unwrap(),
            boot
        );
    }

    #[test]
    fn status_and_agent_wire_snapshots_are_pinned() {
        let status = StatusResponse {
            version: "0.1.0".into(),
            uptime_s: 7,
            sessions: 2,
            live_sessions: 1,
            running: 1,
            waiting_permission: 0,
            data_dir: "/tmp/s".into(),
            toolchains: DiskUsage {
                total_bytes: 100,
                free_bytes: 40,
            },
            projects: vec!["forge".into()],
            storage_write_failures: 3,
            agent: Some(AgentStatus {
                alive: true,
                project: "forge".into(),
                started_at: 11,
                last_error: "warn".into(),
            }),
        };
        assert_eq!(
            serde_json::to_string(&status).unwrap(),
            r#"{"version":"0.1.0","uptime_s":7,"sessions":2,"live_sessions":1,"running":1,"waiting_permission":0,"data_dir":"/tmp/s","toolchains":{"total_bytes":100,"free_bytes":40},"projects":["forge"],"storage_write_failures":3,"agent":{"alive":true,"project":"forge","started_at":11,"last_error":"warn"}}"#
        );
        let bare = AgentStatus {
            alive: false,
            project: "p".into(),
            started_at: 1,
            last_error: String::new(),
        };
        assert_eq!(
            serde_json::to_string(&bare).unwrap(),
            r#"{"alive":false,"project":"p","started_at":1}"#
        );
        assert_eq!(
            serde_json::to_string(&DiskUsage {
                total_bytes: 1,
                free_bytes: 0
            })
            .unwrap(),
            r#"{"total_bytes":1,"free_bytes":0}"#
        );
    }

    #[test]
    fn accepted_and_command_results_are_pinned() {
        assert_eq!(
            serde_json::to_string(&PromptAccepted {
                seq: 5,
                status: SessionStatus::Running
            })
            .unwrap(),
            r#"{"seq":5,"status":"running"}"#
        );
        let meta = sample_meta();
        let result = CommandResult {
            ok: true,
            output: "started".into(),
            report: None,
            session: Some(SessionSummary::from_meta(&meta)),
        };
        assert_eq!(
            serde_json::to_string(&result).unwrap(),
            r#"{"ok":true,"output":"started","session":{"id":"0199-abc","project":"forge","title":"first","status":"idle","created_at":10,"updated_at":20,"last_seq":42,"turns":3,"access":"ask"}}"#
        );
        let bare = CommandResult::text("hi");
        assert_eq!(
            serde_json::to_string(&bare).unwrap(),
            r#"{"ok":true,"output":"hi"}"#
        );
        assert_eq!(
            serde_json::to_string(&SlashCommandInfo::new("new", "demo", "start one")).unwrap(),
            r#"{"name":"new","args":"demo","description":"start one"}"#
        );
        assert_eq!(
            serde_json::to_string(&SlashCommandInfo::new("context", "", "usage")).unwrap(),
            r#"{"name":"context","description":"usage"}"#
        );
    }

    #[test]
    fn a_status_less_tool_update_is_legal_on_the_wire() {
        let env = EventEnvelope::new(
            1,
            2,
            EventKind::ToolCallUpdate {
                id: "t1".into(),
                status: None,
                title: Some("bash".into()),
                content: None,
            },
        );
        assert_eq!(
            serde_json::to_string(&env).unwrap(),
            r#"{"seq":1,"ts":2,"kind":{"type":"tool_call_update","id":"t1","title":"bash"}}"#
        );
        let back: EventEnvelope = serde_json::from_str(
            r#"{"seq":1,"ts":2,"kind":{"type":"tool_call_update","id":"t1"}}"#,
        )
        .unwrap();
        let EventKind::ToolCallUpdate { status, .. } = back.kind else {
            panic!("wrong variant");
        };
        assert_eq!(status, None);
    }

    #[test]
    fn api_error_wire_snapshot() {
        assert_eq!(
            serde_json::to_string(&ApiError::new("nope")).unwrap(),
            r#"{"error":"nope"}"#
        );
        assert_eq!(
            serde_json::from_str::<ApiError>(r#"{"error":"nope"}"#).unwrap(),
            ApiError::new("nope")
        );
    }

    #[test]
    fn unknown_fields_are_ignored_for_forward_compatibility() {
        let meta: SessionMeta = serde_json::from_str(
            r#"{"id":"s","project":"p","created_at":1,"updated_at":2,"status":"idle","access":"ask","title":"t","last_seq":0,"turns":0,"future":{"x":1}}"#,
        )
        .unwrap();
        assert_eq!(meta.id, "s");
        let summary: SessionSummary = serde_json::from_str(
            r#"{"id":"s","project":"p","title":"t","status":"idle","created_at":1,"updated_at":2,"last_seq":0,"turns":0,"access":"ask","future":[1,2]}"#,
        )
        .unwrap();
        assert_eq!(summary.title, "t");
        let boot: BootstrapResponse = serde_json::from_str(BOOT_JSON).unwrap();
        assert_eq!(boot.version, "0.1.0");
        let err: ApiError =
            serde_json::from_str(r#"{"error":"nope","trace_id":"0199","retry_after":3}"#).unwrap();
        assert_eq!(err.error, "nope");
    }

    #[test]
    fn command_result_and_helpers_still_round_trip() {
        let res = CommandResult::error("nope");
        assert!(!res.ok);
        assert!(res.session.is_none());
        assert_eq!(
            serde_json::to_string(&res).unwrap(),
            r#"{"ok":false,"output":"nope"}"#
        );
    }
}
