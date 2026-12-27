use std::collections::{HashMap, HashSet};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use forge_protocol::{
    EventEnvelope, EventKind, ProjectInfo, SessionMeta, SessionStatus, SessionSummary, TurnPhase,
};
use tokio::sync::{broadcast, oneshot};

use crate::config::{self, Config, valid_project_name};
use crate::engine::Engine;
use crate::engine::llm::Message;
use crate::storage::{self, Database, Entry};

const BUS_CAPACITY: usize = 256;
pub(crate) const MAX_STAGED_BYTES: usize = 32 * 1024 * 1024;
const FLUSH_THRESHOLD: usize = 32 * 1024;

pub struct App {
    pub cfg: Arc<Config>,
    pub(crate) browsers: crate::auth::Browsers,
    pub(crate) web: Arc<forge_web::WebTools>,
    pub(crate) llm: Arc<crate::engine::llm::LlmClient>,
    pub(crate) models: Arc<crate::settings::Models>,
    pub subagent_slots: Arc<tokio::sync::Semaphore>,
    pub(crate) shell_slots: Arc<tokio::sync::Semaphore>,
    pub started: u64,
    pub sessions: RwLock<HashMap<String, Arc<Session>>>,
    pub(crate) db: Arc<Database>,
    dirty_ids: Arc<Mutex<HashSet<String>>>,
    pub(crate) stopping: tokio_util::sync::CancellationToken,
    pub storage_write_failures: Arc<AtomicU64>,
    pub flush_requested: Arc<tokio::sync::Notify>,
}

impl App {
    pub fn load(cfg: Arc<Config>) -> Result<Arc<Self>, String> {
        secure_data_dir(&cfg.data_dir)?;
        let (db, sessions) = Database::open(&cfg.data_dir)
            .map_err(|e| format!("cannot open session database: {e}"))?;
        let models = crate::settings::Models::load(&db, &cfg.model)
            .map_err(|e| format!("cannot load model preferences: {e}"))?;
        let app = Arc::new(Self {
            browsers: crate::auth::Browsers::default(),
            llm: Arc::new(crate::engine::llm::LlmClient::new(&cfg.model)?),
            web: Arc::new(forge_web::WebTools::new(&cfg.web)?),
            models,
            shell_slots: Arc::new(tokio::sync::Semaphore::new(cfg.limits.shell_slots)),
            subagent_slots: Arc::new(tokio::sync::Semaphore::new(cfg.limits.subagent_slots)),
            cfg,
            started: config::now_ms(),
            sessions: RwLock::new(HashMap::new()),
            db,
            dirty_ids: Arc::default(),
            stopping: tokio_util::sync::CancellationToken::new(),
            storage_write_failures: Arc::new(AtomicU64::new(0)),
            flush_requested: Arc::new(tokio::sync::Notify::new()),
        });
        for (meta, isolated) in sessions {
            let session = Arc::new(Session::new(&app, meta));
            session.failed.store(isolated, Ordering::Release);
            app.sessions
                .write()
                .unwrap()
                .insert(session.id.clone(), session);
        }
        Ok(app)
    }

    #[must_use]
    pub fn default_model(&self) -> Arc<config::ModelConfig> {
        self.models.snapshot()
    }

    #[must_use]
    pub fn get(&self, id: &str) -> Option<Arc<Session>> {
        self.sessions.read().unwrap().get(id).cloned()
    }

    #[must_use]
    pub fn all_sessions(&self) -> Vec<Arc<Session>> {
        let mut out: Vec<_> = self
            .sessions
            .read()
            .unwrap()
            .values()
            .map(|s| (s.updated_at(), s.clone()))
            .collect();
        out.sort_unstable_by(|(ta, a), (tb, b)| tb.cmp(ta).then_with(|| a.id.cmp(&b.id)));
        out.into_iter().map(|(_, session)| session).collect()
    }

    #[must_use]
    pub fn session_summaries(&self) -> Vec<SessionSummary> {
        let mut summaries: Vec<_> = self
            .sessions
            .read()
            .unwrap()
            .values()
            .map(|s| SessionSummary::from_meta(&s.meta.read().unwrap()))
            .collect();
        summaries.sort_unstable_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        summaries
    }

    #[must_use]
    pub fn projects(&self) -> Vec<ProjectInfo> {
        let mut counts: HashMap<String, usize> = HashMap::new();
        for s in self.sessions.read().unwrap().values() {
            if let Some(count) = counts.get_mut(&s.project) {
                *count += 1;
            } else {
                counts.insert(s.project.clone(), 1);
            }
        }
        let mut out = Vec::new();
        if let Ok(entries) = std::fs::read_dir(&self.cfg.projects_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                    continue;
                }
                let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if !valid_project_name(name) {
                    continue;
                }
                out.push(ProjectInfo {
                    name: name.to_owned(),
                    path: path.display().to_string(),
                    sessions: counts.get(name).copied().unwrap_or(0),
                });
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    #[must_use]
    pub fn project_dir(&self, project: &str) -> Option<PathBuf> {
        if !valid_project_name(project) {
            return None;
        }
        let dir = self.cfg.projects_dir.join(project);
        dir.symlink_metadata().ok()?.is_dir().then_some(dir)
    }

    pub fn create_project(&self, name: &str) -> Result<ProjectInfo, String> {
        if !valid_project_name(name) {
            return Err("invalid project name".to_owned());
        }
        let dir = self.cfg.projects_dir.join(name);
        std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create {dir:?}: {e}"))?;
        if self.project_dir(name).is_none() {
            return Err("a project must be a directory, not a symbolic link".into());
        }
        let sessions = self
            .sessions
            .read()
            .unwrap()
            .values()
            .filter(|s| s.project == name)
            .count();
        Ok(ProjectInfo {
            name: name.to_owned(),
            path: dir.display().to_string(),
            sessions,
        })
    }

    pub fn create_session(
        self: &Arc<Self>,
        project: &str,
        title: Option<String>,
    ) -> Result<Arc<Session>, String> {
        if self.stopping.is_cancelled() {
            return Err("cannot create session during shutdown".into());
        }
        if self.project_dir(project).is_none() {
            return Err(format!("unknown project {project:?}"));
        }
        let id = uuid::Uuid::new_v4().to_string();
        ensure_scratch(&self.cfg.data_dir, &id)
            .map_err(|e| format!("cannot create session scratch directory: {e}"))?;
        let now = config::now_ms();
        let meta = SessionMeta {
            usage: Default::default(),
            id: id.clone(),
            project: project.to_owned(),

            title: clamp_title(title.unwrap_or_else(|| format!("session {}", &id[..8]))),
            created_at: now,
            updated_at: now,
            status: SessionStatus::Idle,
            last_seq: 0,
            turns: 0,
            access: Default::default(),
        };
        if let Err(e) = self.db.create(meta.clone()) {
            self.storage_write_failures.fetch_add(1, Ordering::Relaxed);
            let _ = remove_scratch(&self.cfg.data_dir, &id);
            return Err(format!("cannot create session: {e}"));
        }
        let session = Arc::new(Session::new(self, meta));
        let mut sessions = self.sessions.write().unwrap();
        if self.stopping.is_cancelled() {
            session.seal_streams();
        }
        sessions.insert(id, session.clone());
        Ok(session)
    }

    pub async fn flush_all(&self) {
        let pending = {
            let sessions = self.sessions.read().unwrap();
            let mut ids = self.dirty_ids.lock().unwrap();
            let mut pending = Vec::with_capacity(ids.len());
            ids.retain(|id| {
                if let Some(session) = sessions.get(id)
                    && session.dirty.load(Ordering::Acquire)
                    && !session.failed()
                {
                    pending.push(session.clone());
                    true
                } else {
                    false
                }
            });
            pending
        };
        for session in pending {
            if session.dirty.load(Ordering::Acquire) && !session.failed() && !session.is_deleted() {
                let _ = session.commit().await;
            }
        }
    }

    #[must_use]
    pub fn counts(&self) -> (usize, usize, usize) {
        let sessions = self.sessions.read().unwrap();
        let live = sessions.len();
        let (mut running, mut waiting) = (0, 0);
        for session in sessions.values() {
            match session.phase() {
                TurnPhase::Running => running += 1,
                TurnPhase::WaitingPermission => waiting += 1,
                TurnPhase::Idle => {}
            }
        }
        (live, running, waiting)
    }

    pub fn evict_idle(&self) {
        self.trim_engines(config::now_ms(), 4, 32 * 1024 * 1024);
    }

    fn trim_engines(&self, now: u64, mut slots: usize, mut budget: usize) {
        let mut idle: Vec<_> = self
            .sessions
            .read()
            .unwrap()
            .values()
            .filter_map(|s| {
                if let Ok(mut out) = s.out.try_lock()
                    && out
                        .bus
                        .as_ref()
                        .is_some_and(|bus| bus.receiver_count() == 0)
                {
                    out.bus = None;
                }
                s.agent()
                    .map(|a| (s.updated_at().max(a.started_at), s.clone()))
            })
            .collect();
        idle.sort_unstable_by_key(|(updated, _)| std::cmp::Reverse(*updated));
        for (used, session) in idle {
            let Ok(_init) = session.agent_init.try_lock() else {
                continue;
            };
            let mut inner = session.inner.lock().unwrap();
            if inner.turn.is_some() || inner.phase != TurnPhase::Idle {
                continue;
            }
            let Some(agent) = inner.agent.as_ref() else {
                continue;
            };
            if Arc::strong_count(agent) > 1 {
                continue;
            }
            let bytes = agent.history_bytes();
            if slots == 0 || bytes > budget || now.saturating_sub(used) >= 600_000 {
                inner.agent.take();
            } else {
                slots -= 1;
                budget -= bytes;
            }
        }
    }

    pub fn begin_shutdown(&self) {
        self.stopping.cancel();
        for s in self.sessions.read().unwrap().values() {
            s.seal_streams();
        }
    }

    pub async fn shutdown_storage(&self) -> Result<(), String> {
        self.db.shutdown().await.map_err(|e| e.to_string())
    }

    pub async fn close_all(&self) -> bool {
        let failures = self.storage_write_failures.load(Ordering::Acquire);
        self.begin_shutdown();
        let sessions: Vec<_> = self.sessions.read().unwrap().values().cloned().collect();
        let mut active = Vec::new();
        for session in &sessions {
            if session.cancel_turn() {
                active.push(session);
            }
        }
        let until = tokio::time::Instant::now()
            + crate::engine::agent::CANCEL_GRACE
            + std::time::Duration::from_secs(1);
        while !active.is_empty() && tokio::time::Instant::now() < until {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            active.retain(|s| !s.turn_is_free());
        }
        let mut clean = true;
        for s in sessions {
            if !s.turn_is_free() {
                clean = false;
                tracing::warn!(session = %s.id, "turn did not stop in time, recovery required");
            }
            if let Some(agent) = s.take_agent() {
                agent.kill();
            }
            if !s.failed()
                && !s.is_deleted()
                && let Err(e) = s.commit().await
                && !s.is_deleted()
            {
                clean = false;
                tracing::error!(session = %s.id, "shutdown commit failed: {e}");
            }
        }
        clean && self.storage_write_failures.load(Ordering::Acquire) == failures
    }

    pub async fn remove(&self, id: &str) -> Result<(), RemoveError> {
        let session = self.get(id).ok_or(RemoveError::NotFound)?;
        let _init = session.agent_init.lock().await;
        if session.is_deleted() {
            return Err(RemoveError::NotFound);
        }
        session.prepare_removal().map_err(RemoveError::Busy)?;
        let removed = session.clone();
        if let Err(e) = self
            .db
            .delete(id.to_owned(), move || {
                removed.deleted.store(true, Ordering::SeqCst)
            })
            .await
        {
            session.closing.store(false, Ordering::SeqCst);
            self.storage_write_failures.fetch_add(1, Ordering::Relaxed);
            return Err(RemoveError::Io(e.to_string()));
        }
        self.sessions.write().unwrap().remove(id);
        session.seal_streams();
        if let Some(agent) = session.take_agent() {
            agent.kill();
        }
        let dir = self.cfg.data_dir.clone();
        let id = id.to_owned();
        tokio::task::spawn_blocking(move || remove_scratch(&dir, &id))
            .await
            .map_err(|e| RemoveError::Io(e.to_string()))?
            .map_err(|e| RemoveError::Io(e.to_string()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoveError {
    NotFound,
    Busy(TurnPhase),
    Io(String),
}

#[derive(Clone)]
pub struct Wire {
    pub seq: u64,
    pub(crate) frame: bytes::Bytes,
}

fn event_heap_bytes(kind: &EventKind) -> usize {
    let optional = |text: &Option<String>| text.as_ref().map_or(0, String::capacity);
    match kind {
        EventKind::UserMessage { text }
        | EventKind::MessageDelta { text }
        | EventKind::ThoughtDelta { text }
        | EventKind::SystemNotice { text }
        | EventKind::Error { message: text } => text.capacity(),
        EventKind::ToolCall {
            id,
            title,
            kind,
            input,
            ..
        } => id.capacity() + title.capacity() + kind.capacity() + optional(input),
        EventKind::ToolCallUpdate {
            id, title, content, ..
        } => id.capacity() + optional(title) + optional(content),
        EventKind::PermissionRequest {
            req_id,
            tool_call_id,
            title,
            options,
        } => {
            req_id.capacity()
                + tool_call_id.capacity()
                + title.capacity()
                + options.capacity() * size_of::<forge_protocol::PermissionChoice>()
                + options
                    .iter()
                    .map(|o| o.id.capacity() + o.name.capacity() + o.kind.capacity())
                    .sum::<usize>()
        }
        EventKind::PermissionResolved { req_id, option_id } => {
            req_id.capacity() + optional(option_id)
        }
        EventKind::AccessChanged
        | EventKind::MessageDone
        | EventKind::ThoughtDone
        | EventKind::Usage { .. }
        | EventKind::TurnState { .. } => 0,
    }
}

pub struct Session {
    pub id: String,
    pub project: String,
    pub meta: RwLock<SessionMeta>,
    pub seq: AtomicU64,
    out: Mutex<Out>,
    inner: Mutex<Inner>,
    models: Arc<crate::settings::Models>,

    pub(crate) db: Arc<Database>,
    failures: Arc<AtomicU64>,
    failed: AtomicBool,
    dirty_ids: Arc<Mutex<HashSet<String>>>,
    drain: AtomicBool,
    pub(crate) approvals: Arc<Mutex<HashSet<crate::engine::tools::Approval>>>,
    flush_requested: Arc<tokio::sync::Notify>,
    dirty: AtomicBool,
    thought_open: AtomicBool,
    deleted: AtomicBool,

    closing: AtomicBool,

    pub agent_init: Arc<tokio::sync::Mutex<()>>,

    streams_closed: tokio::sync::watch::Sender<bool>,
}

struct Out {
    bus: Option<broadcast::Sender<Wire>>,
    entries: Vec<Entry>,
    bytes: usize,
    phase: TurnPhase,
    writing: bool,
    tools: HashMap<String, Option<String>>,
    text: bool,
    thought: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RequestKind {
    Main,
    Child,
    Summary,
}

pub enum Resolve {
    Done,
    Unknown,
    BadOption,
}

struct ActiveTurn {
    id: u64,
    first_seq: u64,
    request_id: Option<String>,
    model: Arc<config::ModelConfig>,
    cancel: tokio_util::sync::CancellationToken,
}

pub struct Inner {
    pub agent: Option<Arc<Engine>>,
    pub phase: TurnPhase,
    pub pending: HashMap<String, (oneshot::Sender<Option<String>>, Vec<String>)>,

    turn: Option<ActiveTurn>,

    turn_counter: u64,
}

impl Session {
    fn new(app: &App, meta: SessionMeta) -> Self {
        let seq = meta.last_seq;
        Self {
            id: meta.id.clone(),
            project: meta.project.clone(),
            meta: RwLock::new(meta),
            seq: AtomicU64::new(seq),
            out: Mutex::new(Out {
                bus: None,
                entries: Vec::new(),
                bytes: 0,
                phase: TurnPhase::Idle,
                writing: false,
                tools: HashMap::new(),
                text: false,
                thought: false,
            }),
            models: app.models.clone(),
            inner: Mutex::new(Inner {
                agent: None,
                phase: TurnPhase::Idle,
                pending: HashMap::new(),
                turn: None,
                turn_counter: 0,
            }),
            db: app.db.clone(),
            failures: app.storage_write_failures.clone(),
            failed: AtomicBool::new(false),
            dirty_ids: app.dirty_ids.clone(),
            drain: AtomicBool::new(false),
            approvals: Arc::default(),
            flush_requested: app.flush_requested.clone(),
            dirty: AtomicBool::new(false),
            thought_open: AtomicBool::new(false),
            deleted: AtomicBool::new(false),
            closing: AtomicBool::new(false),
            agent_init: Arc::default(),

            streams_closed: tokio::sync::watch::channel(false).0,
        }
    }

    #[must_use]
    pub fn streams_closed_rx(&self) -> tokio::sync::watch::Receiver<bool> {
        self.streams_closed.subscribe()
    }

    #[must_use]
    pub fn meta(&self) -> SessionMeta {
        self.meta.read().unwrap().clone()
    }

    #[must_use]
    pub fn updated_at(&self) -> u64 {
        self.meta.read().unwrap().updated_at
    }

    #[must_use]
    pub fn phase(&self) -> TurnPhase {
        self.inner.lock().unwrap().phase
    }

    pub fn phase_and_agent(&self) -> (TurnPhase, Option<Arc<Engine>>) {
        let inner = self.inner.lock().unwrap();
        (inner.phase, inner.agent.clone())
    }

    pub fn set_agent(&self, agent: Option<Arc<Engine>>) {
        self.inner.lock().unwrap().agent = agent;
    }

    pub fn take_agent(&self) -> Option<Arc<Engine>> {
        self.inner.lock().unwrap().agent.take()
    }

    #[must_use]
    pub fn agent(&self) -> Option<Arc<Engine>> {
        self.inner.lock().unwrap().agent.clone()
    }

    pub fn publish(&self, kind: EventKind) -> Arc<EventEnvelope> {
        self.record(kind, Vec::new())
    }

    fn mark_dirty(&self) {
        if !self.dirty.swap(true, Ordering::AcqRel) {
            let mut ids = self.dirty_ids.lock().unwrap();
            if !ids.contains(&self.id) {
                ids.insert(self.id.clone());
            }
        }
    }

    pub(crate) fn needs_drain(&self) -> bool {
        self.drain.load(Ordering::Acquire) || self.failed()
    }

    #[cfg(test)]
    pub(crate) fn accept(&self, text: String) -> u64 {
        self.accept_request(text, None, Vec::new())
    }

    pub(crate) fn accept_request(
        &self,
        text: String,
        request: Option<String>,
        updates: Vec<Message>,
    ) -> u64 {
        let mut extra = Vec::with_capacity(updates.len() + 2);
        extra.extend(updates.into_iter().map(Entry::Message));
        extra.push(Entry::Message(Message::user(text.clone())));
        extra.extend(request.map(Entry::Request));
        let mut out = self.out.lock().unwrap();
        let event = self.record_locked(&mut out, EventKind::UserMessage { text }, extra);
        self.record_locked(
            &mut out,
            EventKind::TurnState {
                state: TurnPhase::Running,
            },
            Vec::new(),
        );
        event.seq
    }

    pub(crate) fn stage(&self, entry: Entry) {
        let mut out = self.out.lock().unwrap();
        if !self.failed() && !self.is_deleted() {
            if !self.reserve(&mut out, entry.buffered_bytes()) {
                return;
            }
            out.entries.push(entry);
            self.mark_dirty();
        }
    }

    fn reserve(&self, out: &mut Out, bytes: usize) -> bool {
        let old = out.bytes;
        if bytes > MAX_STAGED_BYTES.saturating_sub(old) {
            out.entries = Vec::new();
            self.fail("session output queue exhausted");
            return false;
        }
        out.bytes += bytes;
        if out.bytes >= 1024 * 1024 {
            self.drain.store(true, Ordering::Release);
        }
        if old < FLUSH_THRESHOLD && out.bytes >= FLUSH_THRESHOLD {
            self.flush_requested.notify_one();
        }
        true
    }

    pub(crate) async fn record_result(
        self: &Arc<Self>,
        kind: EventKind,
        entries: Vec<Entry>,
    ) -> Result<(), String> {
        let bytes = entries.iter().map(Entry::buffered_bytes).sum::<usize>();
        let pending = self.out.lock().unwrap().bytes;
        if pending > 0 && pending + bytes + 128 * 1024 > MAX_STAGED_BYTES {
            self.commit().await?;
        }
        self.record(kind, entries);
        self.commit().await.map(|_| ())
    }

    pub(crate) fn start_tool(&self, owner: Option<&str>, kind: EventKind) {
        let mut out = self.out.lock().unwrap();
        let event = self.record_locked(&mut out, kind, Vec::new());
        if let EventKind::ToolCall { id, .. } = &event.kind
            && let Some(owner) = owner
        {
            out.tools.insert(id.clone(), Some(owner.to_owned()));
        }
    }

    fn close_tools(&self, out: &mut Out, owner: Option<&str>) {
        let ids: Vec<_> = out
            .tools
            .iter()
            .filter(|(_, parent)| owner.is_none() || parent.as_deref() == owner)
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            self.record_locked(
                out,
                EventKind::ToolCallUpdate {
                    id,
                    status: Some(forge_protocol::ToolStatus::Cancelled),
                    title: None,
                    content: Some("Interrupted. Outcome unknown, verify before retrying.".into()),
                },
                Vec::new(),
            );
        }
    }

    pub(crate) fn interrupt_child(&self, owner: &str) {
        self.close_tools(&mut self.out.lock().unwrap(), Some(owner));
    }

    pub(crate) fn interrupt_batch(&self) {
        let mut out = self.out.lock().unwrap();
        self.close_tools(&mut out, None);
        out.entries.push(Entry::Repair);
        self.mark_dirty();
    }

    pub(crate) fn record(&self, kind: EventKind, extra: Vec<Entry>) -> Arc<EventEnvelope> {
        self.record_locked(&mut self.out.lock().unwrap(), kind, extra)
    }

    fn record_locked(
        &self,
        out: &mut Out,
        kind: EventKind,
        extra: Vec<Entry>,
    ) -> Arc<EventEnvelope> {
        let seq = self.seq.load(Ordering::Relaxed) + 1;
        let ts = config::now_ms();
        let env = Arc::new(EventEnvelope::new(seq, ts, kind));
        if self.failed() || self.is_deleted() {
            return env;
        }
        let bytes = event_heap_bytes(&env.kind)
            + size_of::<Entry>()
            + size_of::<EventEnvelope>()
            + extra.iter().map(Entry::buffered_bytes).sum::<usize>();
        if !self.reserve(out, bytes) {
            return env;
        }
        let wire = if out.bus.as_ref().is_some_and(|bus| bus.receiver_count() > 0) {
            match Wire::new(&env) {
                Ok(wire) => Some(wire),
                Err(e) => {
                    self.fail(&e.to_string());
                    return env;
                }
            }
        } else {
            None
        };
        self.seq.store(seq, Ordering::Release);
        use forge_protocol::ToolStatus;
        match &env.kind {
            EventKind::TurnState { state } => out.phase = *state,
            EventKind::MessageDelta { .. } => out.text = true,
            EventKind::MessageDone => out.text = false,
            EventKind::ThoughtDelta { .. } => out.thought = true,
            EventKind::ThoughtDone => out.thought = false,
            EventKind::ToolCall { id, status, .. }
            | EventKind::ToolCallUpdate {
                id,
                status: Some(status),
                ..
            } => {
                if matches!(*status, ToolStatus::Pending | ToolStatus::Running) {
                    out.tools.entry(id.clone()).or_default();
                } else {
                    out.tools.remove(id);
                }
            }
            _ => {}
        }
        out.entries.push(Entry::Event(env.clone()));
        out.entries.extend(extra);
        {
            let mut meta = self.meta.write().unwrap();
            meta.last_seq = seq;
            meta.updated_at = meta.updated_at.max(ts);
        }
        self.mark_dirty();
        if let (Some(bus), Some(wire)) = (&out.bus, wire) {
            let _ = bus.send(wire);
        }
        env
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Wire> {
        self.out
            .lock()
            .unwrap()
            .bus
            .get_or_insert_with(|| broadcast::Sender::new(BUS_CAPACITY))
            .subscribe()
    }

    pub fn subscriber_count(&self) -> usize {
        self.out
            .lock()
            .unwrap()
            .bus
            .as_ref()
            .map_or(0, broadcast::Sender::receiver_count)
    }

    pub fn failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }

    fn fail(&self, reason: &str) {
        if !self.failed.swap(true, Ordering::AcqRel) {
            self.failures.fetch_add(1, Ordering::Relaxed);
            tracing::error!(session = %self.id, "session persistence failed: {reason}");
            self.streams_closed.send_replace(true);
        }
    }

    fn flush_on_writer(&self, db: &mut rusqlite::Connection) -> storage::Result<u64> {
        let (meta, entries) = {
            let mut out = self.out.lock().unwrap();
            if self.failed() || self.is_deleted() {
                return Err("session storage unavailable".into());
            }
            if !self.dirty.swap(false, Ordering::AcqRel) {
                return Ok(self.max_seq());
            }
            let mut meta = self.meta();
            meta.status = out.phase;
            out.writing = true;
            out.bytes = 0;
            self.drain.store(false, Ordering::Release);
            (meta, std::mem::take(&mut out.entries))
        };
        let result = storage::apply(db, meta, entries).inspect_err(|e| {
            self.fail(&format!("{}: {e}", storage::failure_kind(e.as_ref())));
        });
        {
            let mut out = self.out.lock().unwrap();
            out.writing = false;
            if result.is_err() {
                out.entries = Vec::new();
            }
        }
        if result.is_err() {
            self.cancel_turn();
        }
        result
    }

    pub async fn commit(self: &Arc<Self>) -> Result<u64, String> {
        {
            let out = self.out.lock().unwrap();
            if !out.writing
                && !self.dirty.load(Ordering::Acquire)
                && !self.failed()
                && !self.is_deleted()
            {
                return Ok(self.max_seq());
            }
        }
        let s = self.clone();
        self.db
            .write(move |db| s.flush_on_writer(db))
            .await
            .map_err(|e| {
                if !self.is_deleted() {
                    self.fail(&e.to_string());
                    self.cancel_turn();
                }
                format!("cannot persist session: {e}")
            })
    }

    pub async fn context(self: &Arc<Self>) -> Result<Vec<Message>, String> {
        self.commit().await?;
        self.db.context(self.id.clone()).await.map_err(|e| {
            if storage::failure_kind(e.as_ref()) == "record" {
                self.fail(&format!("invalid model context: {e}"));
            }
            e.to_string()
        })
    }

    pub(crate) async fn model_context(self: &Arc<Self>) -> Result<Vec<Message>, String> {
        let messages = self.context().await?;
        crate::engine::history::validate(&messages).inspect_err(|error| {
            self.fail(&format!("invalid model context: {error}"));
        })?;
        Ok(messages)
    }

    pub async fn events(&self, after: u64, through: u64) -> storage::Result<Vec<EventEnvelope>> {
        self.db.events(self.id.clone(), after, through).await
    }

    pub fn max_seq(&self) -> u64 {
        self.seq.load(Ordering::Relaxed)
    }

    pub fn seal_streams(&self) {
        self.begin_close();
        self.streams_closed.send_replace(true);
    }

    fn prepare_removal(&self) -> Result<(), TurnPhase> {
        let inner = self.inner.lock().unwrap();
        if inner.turn.is_some() || inner.phase != TurnPhase::Idle {
            return Err(inner.phase);
        }
        self.begin_close();
        Ok(())
    }

    pub(crate) fn is_deleted(&self) -> bool {
        self.deleted.load(Ordering::SeqCst)
    }

    fn apply_phase_status(&self, phase: TurnPhase) {
        let mut meta = self.meta.write().unwrap();
        meta.status = phase;
        meta.updated_at = meta.updated_at.max(config::now_ms());
        drop(meta);
        self.mark_dirty();
    }

    #[must_use]
    pub fn is_closing(&self) -> bool {
        self.closing.load(Ordering::SeqCst)
    }

    #[must_use]
    pub fn turn_is_free(&self) -> bool {
        self.inner.lock().unwrap().turn.is_none()
    }

    pub fn begin_close(&self) {
        self.closing.store(true, Ordering::SeqCst);
    }

    pub(crate) fn model(&self) -> Arc<config::ModelConfig> {
        let inner = self.inner.lock().unwrap();
        match &inner.turn {
            Some(turn) => turn.model.clone(),
            None => self.models.snapshot(),
        }
    }

    pub(crate) fn turn_token(&self, id: u64) -> Option<tokio_util::sync::CancellationToken> {
        self.inner
            .lock()
            .unwrap()
            .turn
            .as_ref()
            .filter(|t| t.id == id)
            .map(|t| t.cancel.clone())
    }

    pub(crate) fn cancel_turn(&self) -> bool {
        self.cancel_matching(|_| true)
    }

    pub(crate) fn cancel_observed(&self, request: Option<&str>, observed: Option<u64>) -> bool {
        self.cancel_matching(|turn| match (request, observed) {
            (Some(id), None) => turn.request_id.as_deref() == Some(id),
            (None, Some(seq)) => seq >= turn.first_seq && seq <= self.max_seq(),
            _ => false,
        })
    }

    fn cancel_matching(&self, matches: impl FnOnce(&ActiveTurn) -> bool) -> bool {
        let mut inner = self.inner.lock().unwrap();
        let Some(turn) = &inner.turn else {
            return false;
        };
        if !matches(turn) {
            return false;
        }
        if !turn.cancel.is_cancelled() {
            turn.cancel.cancel();
            self.drain_permissions(&mut inner);
            self.publish(EventKind::SystemNotice {
                text: "cancel requested".into(),
            });
        }
        true
    }

    pub fn try_begin_turn(&self) -> Option<u64> {
        self.try_begin_request(None)
    }

    pub(crate) fn try_begin_request(&self, request_id: Option<String>) -> Option<u64> {
        let turn_id;
        {
            let mut inner = self.inner.lock().unwrap();
            if self.is_closing() || self.failed() {
                return None;
            }
            if inner.phase != TurnPhase::Idle || inner.turn.is_some() {
                return None;
            }

            let mut meta = self.meta.write().unwrap();
            inner.turn_counter = inner.turn_counter.wrapping_add(1);
            turn_id = inner.turn_counter;
            inner.turn = Some(ActiveTurn {
                id: turn_id,
                first_seq: self.max_seq().saturating_add(1),
                request_id,
                model: self.models.snapshot(),
                cancel: tokio_util::sync::CancellationToken::new(),
            });
            inner.phase = TurnPhase::Running;
            meta.status = SessionStatus::Running;
            meta.updated_at = meta.updated_at.max(config::now_ms());
        }
        Some(turn_id)
    }

    pub fn note_thought(&self) {
        self.thought_open.store(true, Ordering::Relaxed);
    }

    #[must_use]
    pub fn take_thought_open(&self) -> bool {
        self.thought_open.swap(false, Ordering::Relaxed)
    }

    pub fn finish_turn(&self, turn_id: u64) -> bool {
        self.end_turn(turn_id, false)
    }

    pub(crate) fn end_turn(&self, turn_id: u64, completed: bool) -> bool {
        {
            let mut inner = self.inner.lock().unwrap();
            if inner.turn.as_ref().map(|turn| turn.id) != Some(turn_id) {
                return false;
            }
            self.drain_permissions(&mut inner);
            inner.turn = None;
            inner.phase = TurnPhase::Idle;

            let mut out = self.out.lock().unwrap();
            {
                let mut meta = self.meta.write().unwrap();
                meta.status = SessionStatus::Idle;
                if completed {
                    meta.turns = meta.turns.saturating_add(1);
                }
                meta.updated_at = meta.updated_at.max(config::now_ms());
            }
            let missing = !out.tools.is_empty();
            self.close_tools(&mut out, None);
            if out.text {
                self.record_locked(&mut out, EventKind::MessageDone, Vec::new());
            }
            if out.thought {
                self.record_locked(&mut out, EventKind::ThoughtDone, Vec::new());
            }
            let _ = self.take_thought_open();
            if missing {
                out.entries.push(Entry::Repair);
                inner.agent.take();
            }
            self.record_locked(
                &mut out,
                EventKind::TurnState {
                    state: TurnPhase::Idle,
                },
                Vec::new(),
            );
        }
        true
    }

    pub fn cancel_permission(&self, req_id: &str) {
        let _ = self.resolve_permission(req_id, None);
    }

    fn drain_permissions(&self, inner: &mut Inner) {
        for (req_id, (tx, _)) in inner.pending.drain() {
            self.publish(EventKind::PermissionResolved {
                req_id,
                option_id: None,
            });
            let _ = tx.send(None);
        }
    }

    pub fn access(&self) -> forge_protocol::AccessPolicy {
        self.meta.read().unwrap().access
    }

    pub(crate) fn set_access(&self, access: forge_protocol::AccessPolicy) {
        let mut out = self.out.lock().unwrap();
        {
            let mut meta = self.meta.write().unwrap();
            if meta.access == access {
                return;
            }
            self.approvals.lock().unwrap().clear();
            meta.access = access;
        }
        self.record_locked(&mut out, EventKind::AccessChanged, Vec::new());
    }

    pub(crate) fn record_compaction(
        &self,
        projection: crate::engine::memory::Window,
        before: usize,
        after: usize,
        summarized: bool,
    ) {
        let crate::engine::memory::Window {
            source_len,
            note,
            keep,
        } = projection;
        let mut out = self.out.lock().unwrap();
        if self.failed() || self.is_deleted() {
            return;
        }
        let window = Entry::Window {
            source_len,
            note,
            keep,
        };
        if !self.reserve(&mut out, window.buffered_bytes()) {
            return;
        }
        out.entries.push(window);
        let mut meta = self.meta.write().unwrap();
        meta.usage.compactions = meta.usage.compactions.saturating_add(1);
        if summarized {
            meta.usage.summaries_used = meta.usage.summaries_used.saturating_add(1);
        }
        meta.usage.last_before_compaction = Some(before as u64);
        meta.usage.last_after_compaction = Some(after as u64);
        meta.usage.prefix_messages = 0;
        self.mark_dirty();
    }

    #[cfg(test)]
    pub fn record_usage(&self, main: bool, usage: Option<crate::engine::llm::Usage>) {
        self.record_request(
            if main {
                RequestKind::Main
            } else {
                RequestKind::Child
            },
            usage,
            None,
            true,
        );
    }

    pub(crate) fn record_request(
        &self,
        kind: RequestKind,
        usage: Option<crate::engine::llm::Usage>,
        prompt: Option<&crate::engine::llm::Prompt>,
        completed: bool,
    ) {
        let mut meta = self.meta.write().unwrap();
        let stats = &mut meta.usage;
        let main = kind == RequestKind::Main;
        stats.requests = stats.requests.saturating_add(1);
        if !completed {
            stats.failed_requests = stats.failed_requests.saturating_add(1);
        }
        if main && completed {
            stats.last_main_input = usage.map(|u| u.prompt_tokens).filter(|n| *n > 0);
            stats.last_main_cached =
                usage.and_then(|u| u.cached_tokens.filter(|n| *n <= u.prompt_tokens));
            if let Some(prompt) = prompt {
                prompt.record(stats);
            }
        } else if kind == RequestKind::Summary {
            stats.summary_requests = stats.summary_requests.saturating_add(1);
        } else if kind == RequestKind::Child {
            stats.child_requests = stats.child_requests.saturating_add(1);
        }
        if let Some(u) = usage {
            let input = u64::from(u.prompt_tokens);
            stats.input = stats.input.saturating_add(input);
            stats.output = stats.output.saturating_add(u64::from(u.completion_tokens));
            if let Some(hits) = u.cached_tokens.filter(|n| *n <= u.prompt_tokens) {
                stats.cache_input = stats.cache_input.saturating_add(input);
                stats.cache_hits = stats.cache_hits.saturating_add(u64::from(hits));
                if main {
                    stats.main_cache_input = stats.main_cache_input.saturating_add(input);
                    stats.main_cache_hits = stats.main_cache_hits.saturating_add(u64::from(hits));
                } else if kind == RequestKind::Summary {
                    stats.summary_cache_input = stats.summary_cache_input.saturating_add(input);
                    stats.summary_cache_hits =
                        stats.summary_cache_hits.saturating_add(u64::from(hits));
                }
            }
        }
        if usage.is_none_or(|u| u.prompt_tokens == 0) {
            stats.missing = stats.missing.saturating_add(1);
        }
        self.mark_dirty();
    }

    pub fn request_permission(
        &self,
        req_id: String,
        call_id: String,
        title: String,
        options: Vec<forge_protocol::PermissionChoice>,
    ) -> oneshot::Receiver<Option<String>> {
        let offered = options.iter().map(|choice| choice.id.clone()).collect();
        let (tx, rx) = oneshot::channel();
        let mut inner = self.inner.lock().unwrap();
        inner.pending.insert(req_id.clone(), (tx, offered));
        inner.phase = TurnPhase::WaitingPermission;
        let mut out = self.out.lock().unwrap();
        self.apply_phase_status(inner.phase);
        self.record_locked(
            &mut out,
            EventKind::TurnState { state: inner.phase },
            Vec::new(),
        );
        self.record_locked(
            &mut out,
            EventKind::PermissionRequest {
                req_id,
                tool_call_id: call_id,
                title,
                options,
            },
            Vec::new(),
        );
        rx
    }

    pub fn resolve_permission(&self, req_id: &str, option_id: Option<String>) -> Resolve {
        {
            let mut inner = self.inner.lock().unwrap();
            let Some((_, offered)) = inner.pending.get(req_id) else {
                return Resolve::Unknown;
            };
            if let Some(id) = option_id.as_deref()
                && !offered.is_empty()
                && !offered.iter().any(|o| o == id)
            {
                return Resolve::BadOption;
            }
            let Some((tx, _)) = inner.pending.remove(req_id) else {
                return Resolve::Unknown;
            };
            let mut out = self.out.lock().unwrap();
            self.record_locked(
                &mut out,
                EventKind::PermissionResolved {
                    req_id: req_id.to_owned(),
                    option_id: option_id.clone(),
                },
                Vec::new(),
            );
            if inner.phase == TurnPhase::WaitingPermission && inner.pending.is_empty() {
                inner.phase = TurnPhase::Running;
                self.apply_phase_status(inner.phase);
                self.record_locked(
                    &mut out,
                    EventKind::TurnState { state: inner.phase },
                    Vec::new(),
                );
            }
            drop(out);
            let _ = tx.send(option_id);
        }
        Resolve::Done
    }

    #[must_use]
    pub fn pending_permissions(&self) -> Vec<String> {
        self.inner.lock().unwrap().pending.keys().cloned().collect()
    }
}

fn clamp_title(title: String) -> String {
    const MAX: usize = 200;
    if title.chars().count() <= MAX {
        return title;
    }
    let mut out: String = title.chars().take(MAX).collect();
    out.push('…');
    out
}

fn secure_data_dir(dir: &Path) -> Result<(), String> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let meta = std::fs::symlink_metadata(dir)
        .map_err(|e| format!("cannot inspect {}: {e}", dir.display()))?;
    if !meta.is_dir() {
        return Err(format!("expected a data directory at {}", dir.display()));
    }
    if meta.permissions().mode() & 0o777 != 0o700 {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("cannot restrict {}: {e}", dir.display()))?;
    }
    Ok(())
}

#[must_use]
pub fn scratch_dir(data_dir: &Path, id: &str) -> PathBuf {
    data_dir.join("scratch").join(id)
}

pub fn ensure_scratch(data_dir: &Path, id: &str) -> std::io::Result<PathBuf> {
    if !config::valid_session_id(id) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid session id",
        ));
    }
    let dir = scratch_dir(data_dir, id);
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    Ok(dir)
}

fn remove_scratch(data_dir: &Path, id: &str) -> std::io::Result<()> {
    if !config::valid_session_id(id) {
        return Ok(());
    }
    match std::fs::remove_dir_all(scratch_dir(data_dir, id)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load_app(data: &Path, projects: &Path) -> Arc<App> {
        App::load(Arc::new(Config::for_test(data, projects))).unwrap()
    }

    fn session() -> (tempfile::TempDir, tempfile::TempDir, Arc<App>, Arc<Session>) {
        let data = tempfile::tempdir().unwrap();
        let projects = tempfile::tempdir().unwrap();
        std::fs::create_dir(projects.path().join("demo")).unwrap();
        let app = load_app(data.path(), projects.path());
        let s = app.create_session("demo", None).unwrap();
        (data, projects, app, s)
    }

    #[test]
    fn try_begin_turn_is_atomic() {
        let (_d, _p, _app, s) = session();
        let winners = Arc::new(AtomicU64::new(0));
        let mut hs = Vec::new();
        for _ in 0..16 {
            let s = s.clone();
            let winners = winners.clone();
            hs.push(std::thread::spawn(move || {
                if s.try_begin_turn().is_some() {
                    winners.fetch_add(1, Ordering::Relaxed);
                }
            }));
        }
        for h in hs {
            h.join().unwrap();
        }
        assert_eq!(
            winners.load(Ordering::Relaxed),
            1,
            "exactly one turn may start"
        );
        assert_eq!(s.phase(), TurnPhase::Running);
    }

    fn events(rx: &mut broadcast::Receiver<Wire>) -> Vec<EventEnvelope> {
        std::iter::from_fn(|| rx.try_recv().ok())
            .map(|wire| serde_json::from_str(wire.line()).expect("wire line is an envelope"))
            .collect()
    }

    fn turn_states(rx: &mut broadcast::Receiver<Wire>) -> Vec<TurnPhase> {
        events(rx)
            .into_iter()
            .filter_map(|env| match env.kind {
                EventKind::TurnState { state } => Some(state),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn the_sealed_flag_is_stored_without_a_subscriber() {
        let (_d, _p, _app, s) = session();
        assert!(!*s.streams_closed_rx().borrow());
        s.seal_streams();
        assert!(
            *s.streams_closed_rx().borrow(),
            "a seal must be visible to a stream opened later"
        );
    }

    #[test]
    fn stale_finish_never_clears_a_turn_owned_by_a_live_task() {
        let (_d, _p, _app, s) = session();
        let turn = s.try_begin_turn().expect("slot claimed");
        let mut rx = s.subscribe();
        assert!(!s.finish_turn(turn.wrapping_sub(1)));
        assert_eq!(s.phase(), TurnPhase::Running);
        assert!(turn_states(&mut rx).is_empty(), "no spurious Idle event");

        assert!(s.finish_turn(turn));
        assert_eq!(s.phase(), TurnPhase::Idle);
    }

    #[test]
    fn a_session_that_is_closing_refuses_a_new_turn() {
        let (_d, _p, _app, s) = session();
        let turn = s.try_begin_turn().expect("a fresh session accepts a turn");
        assert!(s.finish_turn(turn));
        s.begin_close();
        assert!(
            s.try_begin_turn().is_none(),
            "a closing session must not start a turn"
        );
    }

    #[test]
    fn closing_a_running_session_releases_the_turn_slot() {
        let (_d, _p, _app, s) = session();
        let turn = s.try_begin_turn().expect("slot claimed");
        assert_eq!(s.phase(), TurnPhase::Running);
        assert!(s.prepare_removal().is_err(), "a live turn blocks removal");
        assert!(s.finish_turn(turn));
        assert!(
            !s.finish_turn(turn),
            "the unwinding turn must not release twice"
        );
        assert!(
            s.prepare_removal().is_ok(),
            "a closed session can be removed"
        );
    }

    #[test]
    fn finish_turn_mirrors_the_status_inside_the_slot() {
        let (_d, _p, _app, s) = session();
        let first = s.try_begin_turn().unwrap();
        assert_eq!(s.meta().status, SessionStatus::Running);
        assert!(s.finish_turn(first));
        assert_eq!(s.meta().status, SessionStatus::Idle);
        let second = s.try_begin_turn().unwrap();
        assert_eq!(s.meta().status, SessionStatus::Running);
        assert!(!s.finish_turn(first), "a stale id is a no-op");
        assert_eq!(
            s.meta().status,
            SessionStatus::Running,
            "the live turn's status must survive a stale finish"
        );
        assert!(s.finish_turn(second));
    }

    #[test]
    fn cancelling_a_drained_permission_does_not_duplicate_the_decision() {
        let (_d, _p, _app, s) = session();
        let turn = s.try_begin_turn().unwrap();
        let _answer = pending(&s, "gone");
        let mut rx = s.subscribe();
        assert!(s.finish_turn(turn));
        s.cancel_permission("gone");

        let resolved: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok())
            .filter_map(|wire| {
                let env: EventEnvelope = serde_json::from_str(wire.line()).ok()?;
                match env.kind {
                    EventKind::PermissionResolved { req_id, option_id } => {
                        Some((req_id, option_id))
                    }
                    _ => None,
                }
            })
            .collect();
        assert_eq!(resolved, vec![("gone".to_owned(), None)]);
    }

    #[test]
    fn cancellation_survives_admission_and_is_scoped_to_one_turn() {
        let (_d, _p, _app, s) = session();
        assert!(!s.cancel_turn());
        let first = s.try_begin_turn().unwrap();
        assert!(s.cancel_turn());
        let token = s.turn_token(first).unwrap();
        assert!(token.is_cancelled());
        assert!(token.child_token().is_cancelled());
        assert!(s.finish_turn(first));
        let next = s.try_begin_turn().unwrap();
        assert!(s.turn_token(first).is_none());
        assert!(!s.turn_token(next).unwrap().is_cancelled());
        assert!(s.finish_turn(next));
    }

    #[test]
    fn cancellation_cannot_jump_to_the_next_turn() {
        let (_d, _p, _app, s) = session();
        let first = s.try_begin_request(Some("one".into())).unwrap();
        let old = s.accept("one".into());
        assert!(s.cancel_observed(Some("one"), None));
        assert!(s.finish_turn(first));
        let next = s.try_begin_request(Some("two".into())).unwrap();
        let current = s.accept("two".into());
        assert!(!s.cancel_observed(Some("one"), None));
        assert!(!s.cancel_observed(None, Some(old)));
        assert!(!s.cancel_observed(None, None));
        assert!(!s.cancel_observed(None, Some(u64::MAX)));
        assert!(s.cancel_observed(None, Some(current)));
        assert!(s.finish_turn(next));
    }

    #[test]
    fn stale_turn_id_cannot_finish_a_newer_turn() {
        let (_d, _p, _app, s) = session();
        let first = s.try_begin_turn().expect("first turn claims the slot");
        assert!(s.finish_turn(first));
        let second = s.try_begin_turn().expect("second turn claims the slot");
        assert_ne!(first, second, "turn ids are never reused");

        let mut rx = s.subscribe();
        assert!(
            !s.finish_turn(first),
            "a stale id must not finish the newer turn"
        );
        assert_eq!(s.phase(), TurnPhase::Running);
        assert_eq!(s.meta().status, SessionStatus::Running);
        assert!(
            turn_states(&mut rx).is_empty(),
            "a stale finish must not publish an Idle state"
        );
        assert!(s.finish_turn(second));
        assert_eq!(turn_states(&mut rx), vec![TurnPhase::Idle]);
    }

    #[test]
    fn finish_turn_publishes_one_idle_for_the_current_turn() {
        let (_d, _p, _app, s) = session();
        let turn = s.try_begin_turn().unwrap();
        let mut rx = s.subscribe();
        assert!(s.finish_turn(turn));
        assert!(
            !s.finish_turn(turn),
            "finishing the same turn twice is a no-op"
        );
        assert_eq!(turn_states(&mut rx), vec![TurnPhase::Idle]);
        assert_eq!(s.phase(), TurnPhase::Idle);
        assert_eq!(s.meta().status, SessionStatus::Idle);
    }

    fn pending(s: &Session, id: &str) -> oneshot::Receiver<Option<String>> {
        s.request_permission(id.into(), id.into(), "check".into(), Vec::new())
    }

    #[test]
    fn only_the_last_pending_decision_resumes_a_turn() {
        let (_d, _p, _app, s) = session();
        let turn = s.try_begin_turn().unwrap();
        let _first = pending(&s, "a");
        let _second = pending(&s, "b");
        s.cancel_permission("a");
        s.cancel_permission("unknown");
        assert_eq!(s.phase(), TurnPhase::WaitingPermission);
        assert_eq!(s.meta().status, SessionStatus::WaitingPermission);
        s.cancel_permission("b");
        assert_eq!(s.phase(), TurnPhase::Running);
        assert_eq!(s.meta().status, SessionStatus::Running);
        assert!(s.finish_turn(turn));
    }

    #[test]
    fn finishing_a_turn_resolves_each_pending_request_once() {
        let (_d, _p, _app, s) = session();
        let turn = s.try_begin_turn().unwrap();
        let _first = pending(&s, "a");
        let _second = pending(&s, "b");
        let mut rx = s.subscribe();
        assert!(s.finish_turn(turn));
        let mut resolved: Vec<String> = events(&mut rx)
            .into_iter()
            .filter_map(|env| match env.kind {
                EventKind::PermissionResolved { req_id, option_id } => {
                    assert!(option_id.is_none(), "a drain always cancels");
                    Some(req_id)
                }
                _ => None,
            })
            .collect();
        resolved.sort();
        assert_eq!(resolved, vec!["a".to_owned(), "b".to_owned()]);
        assert!(s.pending_permissions().is_empty());
    }

    #[test]
    fn cancelling_a_turn_releases_every_responder() {
        let (_d, _p, _app, s) = session();
        let turn = s.try_begin_turn().unwrap();
        let mut rx1 = pending(&s, "a");
        let mut rx2 = pending(&s, "b");
        assert!(s.cancel_turn());
        assert_eq!(rx1.try_recv().unwrap(), None);
        assert_eq!(rx2.try_recv().unwrap(), None);
        assert!(s.pending_permissions().is_empty());
        assert!(s.finish_turn(turn));
    }

    #[test]
    fn idle_bus_eviction_respects_live_readers_and_resubscription() {
        let (_d, _p, app, session) = session();
        session.publish(EventKind::MessageDone);
        assert!(session.out.lock().unwrap().bus.is_none());
        let mut first = session.subscribe();
        app.evict_idle();
        session.publish(EventKind::MessageDone);
        assert_eq!(first.try_recv().unwrap().seq, 2);
        drop(first);
        app.evict_idle();
        assert!(session.out.lock().unwrap().bus.is_none());
        let mut next = session.subscribe();
        session.publish(EventKind::MessageDone);
        assert_eq!(next.try_recv().unwrap().seq, 3);
    }

    #[test]
    fn broadcast_order_matches_seq_order() {
        let (_d, _p, _app, s) = session();
        let mut rx = s.subscribe();
        let mut hs = Vec::new();
        for _ in 0..4 {
            let s = s.clone();
            hs.push(std::thread::spawn(move || {
                for _ in 0..50 {
                    s.publish(EventKind::MessageDelta { text: "x".into() });
                }
            }));
        }
        for h in hs {
            h.join().unwrap();
        }
        let mut seqs = Vec::new();
        while let Ok(wire) = rx.try_recv() {
            seqs.push(wire.seq);
        }
        assert_eq!(seqs.len(), 200, "every event reached the ring");
        assert!(
            seqs.windows(2).all(|w| w[0] < w[1]),
            "ring order must equal seq order: {seqs:?}"
        );
        assert_eq!(seqs, (1..=200).collect::<Vec<_>>());
    }

    #[test]
    fn project_roots_must_be_directories_inside_the_catalog() {
        let (_data, projects, app, _s) = session();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), projects.path().join("alias")).unwrap();
        assert!(app.project_dir("alias").is_none());
        assert!(!app.projects().iter().any(|entry| entry.name == "alias"));
        assert!(app.create_project("alias").is_err());
        assert!(app.create_session("alias", None).is_err());
        assert!(crate::engine::fs_jail::Jail::open(&projects.path().join("alias")).is_err());
    }

    #[test]
    fn sessions_are_listed_newest_first() {
        let data = tempfile::tempdir().unwrap();
        let projects = tempfile::tempdir().unwrap();
        std::fs::create_dir(projects.path().join("demo")).unwrap();
        let app = load_app(data.path(), projects.path());
        for (title, updated_at) in [("a", 300), ("b", 100), ("c", 200)] {
            let s = app.create_session("demo", Some(title.to_owned())).unwrap();
            s.meta.write().unwrap().updated_at = updated_at;
        }
        let order: Vec<u64> = app.all_sessions().iter().map(|s| s.updated_at()).collect();
        assert_eq!(order, vec![300, 200, 100], "most recently used first");
    }

    #[tokio::test]
    async fn shutdown_reports_a_write_failure_while_waiting_for_a_turn() {
        let (_d, _p, app, s) = session();
        let id = s.try_begin_turn().unwrap();
        let cancel = s.turn_token(id).unwrap();
        let stop = app.close_all();
        let finish = async {
            cancel.cancelled().await;
            s.stage(Entry::Request("missing user event".into()));
            assert!(s.commit().await.is_err());
            assert!(s.finish_turn(id));
        };
        let (clean, ()) = tokio::join!(stop, finish);
        assert!(!clean);
        assert!(s.turn_is_free());
    }

    #[tokio::test]
    async fn close_all_preserves_the_drawer_order() {
        let data = tempfile::tempdir().unwrap();
        let projects = tempfile::tempdir().unwrap();
        std::fs::create_dir(projects.path().join("demo")).unwrap();
        let app = load_app(data.path(), projects.path());
        let old = app.create_session("demo", Some("old".into())).unwrap();
        let new = app.create_session("demo", Some("new".into())).unwrap();
        old.meta.write().unwrap().updated_at = 1_000;
        new.meta.write().unwrap().updated_at = 2_000;
        old.dirty.store(true, Ordering::Release);
        new.dirty.store(true, Ordering::Release);

        assert!(app.close_all().await);
        assert_eq!(old.updated_at(), 1_000, "shutdown must not restamp");
        assert_eq!(new.updated_at(), 2_000, "shutdown must not restamp");
        drop(app);

        let app = load_app(data.path(), projects.path());
        let ids: Vec<String> = app.all_sessions().iter().map(|s| s.id.clone()).collect();
        assert_eq!(
            ids,
            vec![new.id.clone(), old.id.clone()],
            "the most recently used session must stay first after a restart"
        );
    }

    #[test]
    fn data_dir_is_owner_only() {
        let data = tempfile::tempdir().unwrap();
        let projects = tempfile::tempdir().unwrap();
        std::fs::set_permissions(data.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let _app = load_app(data.path(), projects.path());
        let mode = std::fs::metadata(data.path()).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "data dir is 0700, got {mode:o}");
    }

    #[tokio::test]
    async fn remove_refuses_a_live_turn() {
        let (_d, _p, app, s) = session();
        let turn = s.try_begin_turn().expect("turn");
        assert_eq!(
            app.remove(&s.id).await,
            Err(RemoveError::Busy(TurnPhase::Running))
        );
        assert!(app.get(&s.id).is_some(), "the session survives");

        let _answer = pending(&s, "delete");
        assert_eq!(
            app.remove(&s.id).await,
            Err(RemoveError::Busy(TurnPhase::WaitingPermission)),
            "a pending permission is a live turn"
        );

        assert!(s.finish_turn(turn));
        assert_eq!(app.remove(&s.id).await, Ok(()));
        assert!(app.get(&s.id).is_none());
        assert_eq!(
            app.remove("0199c2a1-0000-0000-0000-000000000000").await,
            Err(RemoveError::NotFound)
        );
    }

    #[test]
    fn a_new_session_gets_a_private_scratch_dir() {
        let (data, _p, _app, s) = session();
        let dir = scratch_dir(data.path(), &s.id);
        assert!(dir.is_dir(), "a fresh session owns a scratch dir");
        assert_eq!(dir, data.path().join("scratch").join(&s.id));
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700, "scratch is owner only, got {mode:o}");
        assert_eq!(
            ensure_scratch(data.path(), "../escape").unwrap_err().kind(),
            std::io::ErrorKind::InvalidInput,
            "a crafted id never picks a directory outside scratch"
        );
    }

    #[tokio::test]
    async fn removing_a_session_removes_its_scratch_dir() {
        let (data, _p, app, s) = session();
        let dir = ensure_scratch(data.path(), &s.id).unwrap();
        std::fs::write(dir.join("outputs.txt"), b"spilled").unwrap();

        assert_eq!(app.remove(&s.id).await, Ok(()));
        assert!(!dir.exists(), "the scratch dir goes with the session");
        assert_eq!(app.remove(&s.id).await, Err(RemoveError::NotFound));
        assert!(
            remove_scratch(data.path(), &s.id).is_ok(),
            "an already gone scratch dir is success"
        );
    }

    #[test]
    fn an_active_sessions_scratch_directory_survives_restart() {
        let (data, projects, _app, s) = session();
        let dir = scratch_dir(data.path(), &s.id);
        let again = load_app(data.path(), projects.path());
        assert!(again.get(&s.id).is_some());
        assert!(dir.is_dir(), "a restored session keeps its scratch dir");
    }

    #[tokio::test]
    async fn queued_flush_observes_deletion_before_the_handler_resumes() {
        let (data, _projects, app, s) = session();
        let blocker = rusqlite::Connection::open(data.path().join("forge.db")).unwrap();
        blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
        s.publish(EventKind::SystemNotice {
            text: "pending".into(),
        });
        let remove = app.remove(&s.id);
        tokio::pin!(remove);
        tokio::select! {
            biased;
            result = &mut remove => panic!("unexpected removal: {result:?}"),
            () = std::future::ready(()) => {}
        }
        blocker.execute_batch("ROLLBACK").unwrap();
        assert!(s.commit().await.is_err());
        assert!(s.is_deleted());
        assert!(!s.failed());
        assert_eq!(app.storage_write_failures.load(Ordering::Relaxed), 0);
        remove.await.unwrap();
    }

    #[tokio::test]
    async fn cancelling_a_flush_during_a_slow_write_preserves_the_dirty_index() {
        let (data, _projects, app, a) = session();
        let b = app.create_session(&a.project, None).unwrap();
        let blocker = rusqlite::Connection::open(data.path().join("forge.db")).unwrap();
        blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
        for s in [&a, &b] {
            s.publish(EventKind::SystemNotice {
                text: "pending".into(),
            });
        }
        let flushing = tokio::spawn({
            let app = app.clone();
            async move { app.flush_all().await }
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !a.out.lock().unwrap().writing && !b.out.lock().unwrap().writing {
                tokio::task::yield_now().await;
            }
            assert_eq!(app.db.cursor(a.id.clone()).await.unwrap(), 0);
            assert_eq!(app.db.cursor(b.id.clone()).await.unwrap(), 0);
        })
        .await
        .unwrap();
        flushing.abort();
        assert!(flushing.await.unwrap_err().is_cancelled());
        blocker.execute_batch("ROLLBACK").unwrap();
        app.flush_all().await;
        for s in [&a, &b] {
            assert_eq!(app.db.cursor(s.id.clone()).await.unwrap(), 1);
        }
        app.flush_all().await;
        assert!(app.dirty_ids.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn request_receipts_are_scoped_durable_and_removed_with_their_events() {
        let (data, projects, initial, first) = session();
        let other = initial.create_session("demo", None).unwrap();
        let key = "retry".to_owned();
        for (s, text) in [(&first, "first"), (&other, "second")] {
            let turn = s.try_begin_turn().unwrap();
            let start = s.accept_request(text.into(), Some(key.clone()), Vec::new());
            assert!(s.finish_turn(turn));
            s.commit().await.unwrap();
            assert_eq!(
                s.db.request(s.id.clone(), key.clone()).await.unwrap(),
                Some((start, text.to_owned()))
            );
        }
        initial.shutdown_storage().await.unwrap();
        let reopened = load_app(data.path(), projects.path());
        assert_eq!(
            reopened
                .db
                .request(first.id.clone(), key.clone())
                .await
                .unwrap()
                .unwrap()
                .1,
            "first"
        );
        reopened.remove(&first.id).await.unwrap();
        assert_eq!(
            reopened
                .db
                .request(first.id.clone(), key.clone())
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            reopened
                .db
                .request(other.id.clone(), key)
                .await
                .unwrap()
                .unwrap()
                .1,
            "second"
        );
        reopened
            .db
            .write(|db| {
                assert_eq!(
                    db.query_row("SELECT count(*) FROM receipts", [], |row| row
                        .get::<_, usize>(0))?,
                    1
                );
                assert!(!db.prepare("PRAGMA foreign_key_check")?.exists([])?);
                assert_eq!(
                    db.query_row("PRAGMA quick_check", [], |row| row.get::<_, String>(0))?,
                    "ok"
                );
                Ok(())
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn malformed_tool_result_rolls_back_the_batch_and_recovers_the_pending_call() {
        use crate::engine::llm::ToolCall;
        let (data, projects, initial, s) = session();
        let _turn = s.try_begin_turn().unwrap();
        s.accept("question".into());
        let mut assistant = Message::assistant("");
        assistant.tool_calls.push(ToolCall {
            id: "expected".into(),
            name: "read".into(),
            arguments: r#"{"path":"."}"#.into(),
        });
        s.stage(Entry::Message(assistant));
        s.commit().await.unwrap();
        s.stage(Entry::Tool {
            index: 0,
            message: Message::tool_result("wrong", "invalid result"),
            last: true,
        });
        assert!(s.commit().await.is_err());
        assert!(s.failed());
        drop(initial);
        let reopened = load_app(data.path(), projects.path());
        let restored = reopened.get(&s.id).unwrap();
        let messages = restored.context().await.unwrap();
        crate::engine::history::validate(&messages).unwrap();
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[2].tool_call_id.as_deref(), Some("expected"));
        assert!(messages[2].content.as_deref().unwrap().contains("unknown"));
    }

    #[tokio::test]
    async fn rollback_preserves_the_previous_cursor_and_blocks_the_next_prompt() {
        let (data, projects, _app, s) = session();
        s.accept("first".into());
        let seq = s.commit().await.unwrap();
        s.accept("rolled back".into());
        s.stage(Entry::Window {
            source_len: 1,
            note: Message::system("stale"),
            keep: vec![0],
        });
        assert!(s.commit().await.is_err());
        assert!(s.failed());
        assert!(s.try_begin_turn().is_none());
        let events = s.events(0, s.max_seq()).await.unwrap();
        assert_eq!(events.last().unwrap().seq, seq);
        assert_eq!(s.db.cursor(s.id.clone()).await.unwrap(), seq);
        let reopened = load_app(data.path(), projects.path()).get(&s.id).unwrap();
        assert_eq!(
            reopened.context().await.unwrap(),
            vec![Message::user("first")]
        );
    }

    #[tokio::test]
    async fn recovery_closes_an_unanswered_request_even_after_a_large_tail_once() {
        use crate::engine::llm::{Role, ToolCall};
        use forge_protocol::ToolStatus;
        let (data, projects, _app, s) = session();
        s.accept("inspect".into());
        let call = ToolCall {
            id: "c".into(),
            name: "read".into(),
            arguments: "{}".into(),
        };
        s.stage(Entry::Message(Message {
            role: Role::Assistant,
            content: None,
            tool_calls: vec![call],
            origin: Default::default(),
            tool_call_id: None,
            images: Vec::new(),
        }));
        s.publish(EventKind::ToolCall {
            id: "c".into(),
            title: "inspect".into(),
            kind: "read".into(),
            status: ToolStatus::Running,
            input: None,
        });
        s.publish(EventKind::TurnState {
            state: TurnPhase::WaitingPermission,
        });
        s.publish(EventKind::PermissionRequest {
            req_id: "p".into(),
            tool_call_id: "c".into(),
            title: "allow?".into(),
            options: vec![],
        });
        s.publish(EventKind::SystemNotice {
            text: "x".repeat(300_000),
        });
        let seq = s.commit().await.unwrap();
        let recovered = load_app(data.path(), projects.path()).get(&s.id).unwrap();
        assert_eq!(recovered.meta().status, TurnPhase::Idle);
        assert!(recovered.agent().is_none());
        let events = recovered.events(seq, recovered.max_seq()).await.unwrap();
        assert!(events.iter().any(|e| matches!(
            e.kind,
            EventKind::PermissionResolved {
                option_id: None,
                ..
            }
        )));
        assert!(events.iter().any(|e| matches!(
            e.kind,
            EventKind::ToolCallUpdate {
                status: Some(ToolStatus::Cancelled),
                ..
            }
        )));
        let context = recovered.context().await.unwrap();
        assert_eq!(context.len(), 3);
        assert_eq!(context[2].tool_call_id.as_deref(), Some("c"));
        assert!(context[2].content.as_deref().unwrap().contains("unknown"));
        let again = load_app(data.path(), projects.path()).get(&s.id).unwrap();
        assert_eq!(again.max_seq(), recovered.max_seq());
        assert_eq!(again.context().await.unwrap(), context);
    }

    #[tokio::test]
    async fn oversized_history_group_stays_whole_across_page_and_replay_limits() {
        let (_data, _projects, _app, s) = session();
        s.publish(EventKind::SystemNotice {
            text: "earlier".into(),
        });
        let chunk = "α".repeat(1024);
        for _ in 0..513 {
            s.publish(EventKind::MessageDelta {
                text: chunk.clone(),
            });
        }
        s.publish(EventKind::MessageDone);
        s.publish(EventKind::SystemNotice {
            text: "later".into(),
        });
        let end = s.commit().await.unwrap();
        let page = s.db.page(s.id.clone(), None).await.unwrap();
        assert_eq!(page.before, Some(end));
        let middle = s.db.page(s.id.clone(), page.before).await.unwrap();
        assert_eq!(middle.before, Some(2));
        assert_eq!(middle.events.len(), 2);
        assert!(
            matches!(&middle.events[0].kind, EventKind::MessageDelta { text } if *text == chunk.repeat(513))
        );
        let first = s.db.page(s.id.clone(), middle.before).await.unwrap();
        assert_eq!(first.through, 1);
        assert_eq!(first.before, None);
        let mut cursor = 0;
        while cursor < end {
            let batch = s.events(cursor, end).await.unwrap();
            assert!(!batch.is_empty());
            for event in batch {
                cursor += 1;
                assert_eq!(event.seq, cursor);
            }
        }
        assert_eq!(cursor, end);
    }

    #[tokio::test]
    async fn history_merges_only_adjacent_deltas_and_keeps_the_last_cursor() {
        let (_data, _projects, _app, s) = session();
        for _ in 0..2 {
            for text in ["a", "\nβ"] {
                s.publish(EventKind::ThoughtDelta { text: text.into() });
            }
            s.commit().await.unwrap();
        }
        s.publish(EventKind::ThoughtDone);
        for text in ["one", "\"two\""] {
            s.publish(EventKind::MessageDelta { text: text.into() });
        }
        let end = s.commit().await.unwrap();
        let all = s.events(0, end).await.unwrap();
        assert_eq!(all.len(), 7);
        let page = s.db.page(s.id.clone(), Some(end)).await.unwrap();
        assert_eq!(page.through, end - 1);
        assert_eq!(page.events.len(), 3);
        assert_eq!(
            page.events[0],
            EventEnvelope::new(
                all[3].seq,
                all[3].ts,
                EventKind::ThoughtDelta {
                    text: "a\nβa\nβ".into()
                }
            )
        );
        assert_eq!(page.events[1..], all[4..6]);
        assert_eq!(s.events(1, end - 1).await.unwrap(), all[1..6]);
    }

    #[tokio::test]
    async fn stream_cursors_inside_packed_deltas_and_partial_recovery_are_exact() {
        let (data, projects, _app, s) = session();
        let first = s.accept("q".into()) + 1;
        for text in ["é", "ø", "ö", "ä"] {
            s.publish(EventKind::MessageDelta { text: text.into() });
        }
        let end = s.commit().await.unwrap();
        let middle = s.events(first + 1, end - 1).await.unwrap();
        assert_eq!(middle.len(), 2);
        assert_eq!(middle[0].seq, first + 2);
        assert_eq!(middle[1].kind, EventKind::MessageDelta { text: "ö".into() });
        let page = s.db.page(s.id.clone(), None).await.unwrap();
        assert_eq!(page.through, end);
        assert_eq!(
            page.events.last().unwrap().kind,
            EventKind::MessageDelta {
                text: "éøöä".into()
            }
        );
        let reopened = load_app(data.path(), projects.path()).get(&s.id).unwrap();
        assert_eq!(
            reopened.context().await.unwrap(),
            vec![Message::user("q"), Message::assistant("éøöä")]
        );
        assert_eq!(reopened.meta().status, TurnPhase::Idle);
    }

    #[tokio::test]
    async fn compaction_keeps_images_and_changes_only_the_active_window() {
        use crate::engine::llm::ImagePart;
        let (_d, _p, app, s) = session();
        s.accept("old".into());
        let msg = Message::user("image").with_images(vec![ImagePart {
            mime: "image/png".into(),
            base64: "AQID".into(),
        }]);
        s.stage(Entry::Message(msg.clone()));
        let note = Message::system("summary");
        s.stage(Entry::Window {
            source_len: 2,
            note: note.clone(),
            keep: vec![1],
        });
        assert_eq!(s.context().await.unwrap(), vec![note, msg]);
        let id = s.id.clone();
        let count =
            s.db.write(move |db| {
                Ok(
                    db.query_row("SELECT count(*) FROM messages WHERE session=?", [id], |r| {
                        r.get::<_, i64>(0)
                    })?,
                )
            })
            .await
            .unwrap();
        assert_eq!(count, 3);
        app.remove(&s.id).await.unwrap();
        let count =
            s.db.write(|db| {
                Ok(db.query_row("SELECT count(*) FROM images", [], |r| r.get::<_, i64>(0))?)
            })
            .await
            .unwrap();
        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn receipts_reject_a_payload_from_a_different_sequence() {
        let (_d, _p, _app, s) = session();
        let key = "retry".to_owned();
        let seq = s.accept_request("first".into(), Some(key.clone()), Vec::new());
        s.commit().await.unwrap();
        s.db.write(move |db| {
            let other = EventEnvelope::new(
                seq + 1,
                0,
                EventKind::UserMessage {
                    text: "first".into(),
                },
            );
            db.execute(
                "UPDATE events SET payload=? WHERE seq=?",
                rusqlite::params![serde_json::to_vec(&other)?, seq],
            )?;
            Ok(())
        })
        .await
        .unwrap();
        assert!(s.db.request(s.id.clone(), key).await.is_err());
    }

    #[tokio::test]
    async fn image_links_must_reference_the_preceding_batch_in_order() {
        use crate::engine::llm::{ImagePart, ToolCall};
        for damage in [
            "UPDATE image_groups SET source=(SELECT max(id) FROM messages) WHERE ordinal=0",
            "DELETE FROM image_groups WHERE ordinal=0",
            "UPDATE image_groups SET ordinal=2 WHERE ordinal=0",
            "UPDATE images SET slot=3 WHERE message=(SELECT source FROM image_groups WHERE ordinal=0)",
            "UPDATE messages SET turn=turn+1 WHERE id=(SELECT source FROM image_groups WHERE ordinal=1)",
        ] {
            let (_d, _p, app, s) = session();
            let other = app.create_session("demo", None).unwrap();
            let image = ImagePart {
                mime: "image/png".into(),
                base64: "AQID".into(),
            };
            s.accept("inspect".into());
            let mut request = Message::assistant("");
            for id in ["a", "b"] {
                request.tool_calls.push(ToolCall {
                    id: id.into(),
                    name: "view_image".into(),
                    arguments: "{}".into(),
                });
            }
            s.stage(Entry::Message(request));
            for (index, id) in ["a", "b"].into_iter().enumerate() {
                s.stage(Entry::Tool {
                    index,
                    message: Message::tool_result(id, "ok").with_images(vec![image.clone()]),
                    last: index == 1,
                });
            }
            s.commit().await.unwrap();
            let separate = Message::user("other").with_images(vec![image]);
            other.stage(Entry::Message(separate.clone()));
            other.commit().await.unwrap();
            s.db.write(move |db| {
                assert_eq!(db.execute(damage, [])?, 1);
                Ok(())
            })
            .await
            .unwrap();
            assert!(s.context().await.is_err(), "{damage}");
            assert!(s.failed());
            assert_eq!(other.context().await.unwrap(), [separate]);
        }
    }

    #[tokio::test]
    async fn staged_results_survive_restart_in_call_order_with_image_sources() {
        use crate::engine::llm::{ImagePart, Role, ToolCall};
        use forge_protocol::ToolStatus;
        for complete in [false, true] {
            let (data, projects, initial, s) = session();
            s.accept("inspect".into());
            let calls: Vec<_> = ["a", "b", "c"]
                .into_iter()
                .map(|id| ToolCall {
                    id: id.into(),
                    name: "view_image".into(),
                    arguments: "{}".into(),
                })
                .collect();
            s.stage(Entry::Message(Message {
                role: Role::Assistant,
                tool_calls: calls.clone(),
                content: None,
                origin: Default::default(),
                tool_call_id: None,
                images: vec![],
            }));
            for call in &calls {
                s.start_tool(
                    None,
                    EventKind::ToolCall {
                        id: call.id.clone(),
                        title: "inspect".into(),
                        kind: "image".into(),
                        status: ToolStatus::Running,
                        input: None,
                    },
                );
            }
            s.commit().await.unwrap();
            for index in [2usize, 0, 1] {
                if index == 1 && !complete {
                    break;
                }
                let id = calls[index].id.clone();
                let message =
                    Message::tool_result(id.clone(), format!("done {id}")).with_images(vec![
                        ImagePart {
                            mime: "image/png".into(),
                            base64: ["AQID", "BAUG", "BwgJ"][index].into(),
                        },
                    ]);
                s.record_result(
                    EventKind::ToolCallUpdate {
                        id,
                        status: Some(ToolStatus::Ok),
                        title: None,
                        content: None,
                    },
                    vec![Entry::Tool {
                        index,
                        message,
                        last: index == 1,
                    }],
                )
                .await
                .unwrap();
                if index != 1 {
                    assert_eq!(s.context().await.unwrap().len(), 2);
                    assert_eq!(
                        s.db.recall(s.id.clone(), crate::storage::ArchiveQuery::default())
                            .await
                            .unwrap(),
                        "No matching archived messages."
                    );
                }
            }
            initial.shutdown_storage().await.unwrap();
            let recovered = load_app(data.path(), projects.path());
            let session = recovered.get(&s.id).unwrap();
            let context = session.context().await.unwrap();
            assert_eq!(context.len(), 6);
            for (index, call) in calls.iter().enumerate() {
                let result = &context[2 + index];
                assert_eq!(result.tool_call_id.as_ref(), Some(&call.id));
                assert!(result.images.is_empty());
                let content = result.content.as_deref().unwrap();
                if index == 1 && !complete {
                    assert!(content.contains("unknown"));
                } else {
                    assert_eq!(content, format!("done {}", call.id));
                }
            }
            let payloads: Vec<_> = context[5]
                .images
                .iter()
                .map(|i| i.base64.as_str())
                .collect();
            assert_eq!(
                payloads,
                if complete {
                    vec!["AQID", "BAUG", "BwgJ"]
                } else {
                    vec!["AQID", "BwgJ"]
                }
            );
            recovered.remove(&s.id).await.unwrap();
            let count = session
                .db
                .write(|db| {
                    Ok(db.query_row("SELECT count(*) FROM images", [], |r| r.get::<_, i64>(0))?)
                })
                .await
                .unwrap();
            assert_eq!(count, 0);
        }
    }

    #[tokio::test]
    async fn child_timeout_closes_only_its_own_cards() {
        use forge_protocol::ToolStatus;
        let (_d, _p, _app, s) = session();
        let turn = s.try_begin_turn().unwrap();
        s.accept("test".into());
        for owner in ["one", "two"] {
            s.start_tool(
                Some(owner),
                EventKind::ToolCall {
                    id: format!("{owner}:read"),
                    title: "read".into(),
                    kind: "read".into(),
                    status: ToolStatus::Running,
                    input: None,
                },
            );
        }
        let start = s.commit().await.unwrap();
        s.interrupt_child("two");
        let end = s.commit().await.unwrap();
        let events = s.events(start, end).await.unwrap();
        assert_eq!(events.len(), 1);
        assert!(matches!(&events[0].kind, EventKind::ToolCallUpdate {
            id, status: Some(ToolStatus::Cancelled), ..
        } if id == "two:read"));
        assert!(s.finish_turn(turn));
        s.commit().await.unwrap();
        let count =
            s.db.write(|db| {
                Ok(db.query_row("SELECT count(*) FROM pending", [], |r| r.get::<_, i64>(0))?)
            })
            .await
            .unwrap();
        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn invalid_model_history_is_isolated_without_losing_the_ui_transcript() {
        use crate::engine::llm::Origin;
        let (_d, _p, app, other) = session();
        for invalid in [
            Message::system("unexpected"),
            Message::user("late").marked(Origin::Digest),
            Message::tool_result("missing", "orphan"),
        ] {
            let bad = app.create_session("demo", None).unwrap();
            let turn = bad.try_begin_turn().unwrap();
            bad.accept("keep this".into());
            bad.stage(Entry::Message(invalid));
            bad.finish_turn(turn);
            bad.commit().await.unwrap();
            assert!(crate::engine::spawn(&app, &bad).await.is_err());
            assert!(bad.failed());
            assert!(bad.try_begin_turn().is_none());
            let page = bad.db.page(bad.id.clone(), None).await.unwrap();
            assert!(
                matches!(&page.events[0].kind, EventKind::UserMessage { text } if text == "keep this")
            );
        }
        assert!(crate::engine::spawn(&app, &other).await.is_ok());
    }

    #[tokio::test]
    async fn missing_event_tail_prevents_appending_across_a_gap() {
        let (data, projects, initial, bad) = session();
        let good = initial.create_session("demo", None).unwrap();
        for text in ["first", "lost"] {
            bad.publish(EventKind::SystemNotice { text: text.into() });
        }
        assert_eq!(bad.commit().await.unwrap(), 2);
        let id = bad.id.clone();
        bad.db
            .write(move |db| {
                db.execute("DELETE FROM events WHERE session=? AND seq=2", [id])?;
                Ok(())
            })
            .await
            .unwrap();
        initial.shutdown_storage().await.unwrap();
        let reopened = load_app(data.path(), projects.path());
        let bad = reopened.get(&bad.id).unwrap();
        assert!(bad.failed());
        assert!(bad.try_begin_turn().is_none());
        assert_eq!(bad.meta().project, "demo");
        assert!(!reopened.get(&good.id).unwrap().failed());
    }

    #[tokio::test]
    async fn damaged_header_preserves_the_log_and_other_sessions() {
        let (data, projects, initial, bad) = session();
        let good = initial.create_session("demo", None).unwrap();
        bad.publish(EventKind::SystemNotice {
            text: "readable".into(),
        });
        bad.commit().await.unwrap();
        let id = bad.id.clone();
        bad.db
            .write(move |db| {
                db.execute("UPDATE sessions SET meta=x'00' WHERE id=?", [id])?;
                Ok(())
            })
            .await
            .unwrap();
        initial.shutdown_storage().await.unwrap();
        let reopened = load_app(data.path(), projects.path());
        let bad = reopened.get(&bad.id).unwrap();
        assert!(bad.failed());
        assert!(bad.try_begin_turn().is_none());
        assert_eq!(bad.db.page(bad.id.clone(), None).await.unwrap().through, 1);
        let good = reopened.get(&good.id).unwrap();
        good.publish(EventKind::SystemNotice { text: "ok".into() });
        assert_eq!(good.commit().await.unwrap(), 1);
    }

    #[tokio::test]
    async fn eviction_respects_turn_ownership_and_preserves_session_state() {
        let (_d, _p, app, s) = session();
        s.set_agent(Some(crate::engine::spawn(&app, &s).await.unwrap()));
        s.approvals
            .lock()
            .unwrap()
            .insert(crate::engine::tools::Approval::Patch);
        let turn = s.try_begin_turn().unwrap();
        s.accept("recover".into());
        app.trim_engines(config::now_ms(), 0, 0);
        assert!(s.agent().is_some());
        assert!(s.finish_turn(turn));
        app.trim_engines(config::now_ms(), 0, 0);
        assert!(s.agent().is_none());
        let agent = crate::engine::spawn(&app, &s).await.unwrap();
        assert!(agent.history_bytes() >= "recover".len());
        assert!(
            s.approvals
                .lock()
                .unwrap()
                .contains(&crate::engine::tools::Approval::Patch)
        );
        assert_eq!(s.context().await.unwrap(), vec![Message::user("recover")]);
    }

    #[tokio::test]
    async fn filtered_recall_pages_resume_after_empty_scans_without_losing_matches() {
        use crate::engine::{llm::Origin, memory::Window};
        use crate::storage::ArchiveQuery;
        let (_data, _projects, _app, s) = session();
        let turn = s.try_begin_turn().unwrap();
        s.accept("rule[0]".into());
        for i in 1..15 {
            s.stage(Entry::Message(Message::user(format!("rule[{i}]"))));
        }
        s.stage(Entry::Message(
            Message::user("rule[project]").marked(Origin::Project),
        ));
        for _ in 0..260 {
            s.stage(Entry::Message(Message::assistant("rule[assistant]")));
        }
        s.stage(Entry::Message(Message::user("rule[active]")));
        let note = Message::user("Earlier work").marked(Origin::Digest);
        s.record_compaction(
            Window {
                source_len: 277,
                keep: vec![276],
                note,
            },
            5000,
            50,
            false,
        );
        assert!(s.finish_turn(turn));
        s.commit().await.unwrap();
        let active = s.context().await.unwrap();
        let mut before = None;
        let mut matches = Vec::new();
        for count in [0, 12, 3] {
            let page =
                s.db.recall(
                    s.id.clone(),
                    ArchiveQuery {
                        query: Some("RULE[".into()),
                        user_only: Some(true),
                        before,
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            let rows: Vec<_> = page
                .lines()
                .filter_map(|line| {
                    line.split_once("rule[")
                        .map(|(_, n)| n.trim_end_matches(']').parse::<usize>().unwrap())
                })
                .collect();
            assert_eq!(rows.len(), count);
            matches.extend(rows);
            before = page
                .split_once("[older: before=")
                .map(|(_, s)| s.trim_end_matches(']').parse().unwrap());
            assert_eq!(before.is_some(), count != 3);
        }
        assert_eq!(matches, (0..15).rev().collect::<Vec<_>>());
        assert_eq!(s.context().await.unwrap(), active);
    }

    #[tokio::test]
    async fn recall_uses_session_local_cursors_and_survives_multiple_windows() {
        use crate::engine::{llm::Origin, memory};
        use crate::storage::ArchiveQuery;
        let (data, projects, initial, s) = session();
        let other = initial.create_session("demo", None).unwrap();
        let turn = s.try_begin_turn().unwrap();
        s.accept("pinned request".into());
        let mut h = vec![Message::user("pinned request")];
        for i in 0..2 {
            let msg = Message::assistant(format!("evidence {i} {}", "ø".repeat(20000)));
            s.stage(Entry::Message(msg.clone()));
            h.push(msg);
            let window = memory::project(&h, 8_000, false).unwrap();
            window.apply(&mut h);
            s.record_compaction(window, 14_000, 900, false);
            assert_eq!(s.context().await.unwrap(), h);
            assert_eq!(h[0].origin, Origin::Digest);
        }
        assert!(s.finish_turn(turn));
        s.commit().await.unwrap();
        initial.shutdown_storage().await.unwrap();
        let reopened = load_app(data.path(), projects.path());
        let s = reopened.get(&s.id).unwrap();
        assert_eq!(s.context().await.unwrap(), h);
        let page =
            s.db.recall(s.id.clone(), ArchiveQuery::default())
                .await
                .unwrap();
        assert!(!page.contains("[older:"));
        let line = page
            .lines()
            .find(|line| line.contains("evidence 1"))
            .unwrap();
        assert!(line.contains("turn=") && line.contains("Assistant/Conversation"));
        let id = line.split_whitespace().next().unwrap()[1..]
            .parse::<i64>()
            .unwrap();
        let part =
            s.db.recall(
                s.id.clone(),
                ArchiveQuery {
                    id: Some(id),
                    offset: Some(0),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let next = part
            .split("next_offset=")
            .nth(1)
            .unwrap()
            .trim_end_matches(']')
            .parse()
            .unwrap();
        let more =
            s.db.recall(
                s.id.clone(),
                ArchiveQuery {
                    id: Some(id),
                    offset: Some(next),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(more.starts_with('ø'));
        let foreign =
            s.db.recall(
                other.id.clone(),
                ArchiveQuery {
                    id: Some(id),
                    offset: Some(0),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(foreign, "No matching archived messages.");
        assert!(!page.lines().any(|line| line.ends_with("pinned request")));
    }

    #[tokio::test]
    async fn sqlite_full_rolls_back_the_whole_transaction() {
        let (_d, _p, app, s) = session();
        let other = app.create_session("demo", None).unwrap();
        let first = s.accept("first".into());
        let seq = s.commit().await.unwrap();
        s.db.write(|db| {
            let _: i64 = db.query_row("PRAGMA max_page_count=1", [], |r| r.get(0))?;
            Ok(())
        })
        .await
        .unwrap();
        s.publish(EventKind::SystemNotice {
            text: "in the same transaction".into(),
        });
        s.publish(EventKind::SystemNotice {
            text: "x".repeat(1024 * 1024),
        });
        assert!(s.commit().await.is_err());
        assert!(s.failed());
        assert_eq!(s.db.cursor(s.id.clone()).await.unwrap(), seq);
        assert_eq!(s.events(0, seq).await.unwrap()[0].seq, first);
        other
            .db
            .write(|db| {
                let _: i64 = db.query_row("PRAGMA max_page_count=100000", [], |r| r.get(0))?;
                Ok(())
            })
            .await
            .unwrap();
        other.publish(EventKind::SystemNotice {
            text: "still writable".into(),
        });
        assert_eq!(other.commit().await.unwrap(), 1);
    }
}
