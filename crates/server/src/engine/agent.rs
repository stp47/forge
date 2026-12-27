use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::time::{Duration, Instant};

use forge_protocol::{AccessPolicy, EventKind, PermissionChoice, ToolStatus};
use serde_json::Value;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::config::Config;
use crate::engine::cycle::{self, Cycle, Decision};
use crate::engine::fs_jail::Jail;
use crate::engine::llm::{
    ImagePart, LlmClient, LlmError, Message, Origin, Prompt, Role, StreamEvent, ToolCall, Usage,
    clip,
};
use crate::engine::prompt;
use crate::engine::sandbox;
use crate::engine::tools::{self, Approval, SubagentRequest, ToolCtx, ToolOutcome, ToolRun};
use crate::engine::{history, memory};
use crate::limits::{Limits, TurnClock};
use crate::storage::Entry;
use crate::store::{App, RequestKind, Session};

const MAX_SUBAGENT_DEPTH: u8 = 1;
const MAX_STREAM_RECOVERIES: u8 = 2;
pub(crate) const CANCEL_GRACE: Duration = Duration::from_secs(15);
const INPUT_PREVIEW: usize = 800;
const DIFF_PREVIEW: usize = 6000;
const FOOTER_CAP: usize = 8 * 1024;
const FOOTER_ENTRY_CAP: usize = 200;
const FOOTER_REFUSAL_BUDGET: usize = 1_400;
const FOOTER_COMMAND_BUDGET: usize = 3_600;
const FOOTER_BASH_CAP: usize = 80;
const FOOTER_RECORD_CAP: usize = 2_000;
mod subagent;

const CANCELLED_TOOL: &str = "the turn was cancelled before this tool ran";

type BashLog = BTreeMap<(u32, usize), (String, Option<i32>, u64)>;

struct SubagentRun {
    versions: Arc<tools::FileVersions>,
    shell: bool,
    prefix: String,
    bash: StdMutex<BashLog>,
    refusals: StdMutex<Vec<(String, String)>>,
    turns: AtomicU32,
}

impl SubagentRun {
    fn start_bash(&self, index: usize, args: &Value) {
        let mut log = self.bash.lock().unwrap();
        if log.len() < FOOTER_RECORD_CAP {
            let command = args["command"].as_str().unwrap_or_default();
            log.insert(
                (self.turns.load(Ordering::Relaxed), index),
                (footer_line(&clip(command, FOOTER_ENTRY_CAP)), None, 0),
            );
        }
    }

    fn finish_bash(&self, index: usize, outcome: &ToolOutcome, elapsed: Duration) {
        let mut log = self.bash.lock().unwrap();
        if let Some((_, code, millis)) = log.get_mut(&(self.turns.load(Ordering::Relaxed), index)) {
            *code = bash_exit_code(&outcome.summary);
            *millis = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
        }
    }

    fn record_refusal(&self, tool: &str, reason: &str) {
        let mut log = self.refusals.lock().unwrap();
        if log.len() < FOOTER_RECORD_CAP {
            log.push((
                footer_line(&clip(tool, FOOTER_ENTRY_CAP)),
                footer_line(&clip(reason, FOOTER_ENTRY_CAP)),
            ));
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct ExecutionGroup {
    len: usize,
    width: usize,
}

fn execution_groups<'a>(
    calls: &'a [ToolCall],
    parsed: &'a [Value],
    limits: Limits,
) -> impl Iterator<Item = ExecutionGroup> + 'a {
    debug_assert_eq!(calls.len(), parsed.len());
    let mut pending = calls.iter().zip(parsed).peekable();
    std::iter::from_fn(move || {
        let (first, args) = pending.next()?;
        let mut len = 1;
        let width = if tools::parallel_bash(&first.name, args) {
            while pending
                .next_if(|(call, args)| tools::parallel_bash(&call.name, args))
                .is_some()
            {
                len += 1;
            }
            limits.shell_width()
        } else if tools::is_parallel_safe(&first.name) {
            let mut delegates = first.name == "subagent";
            while let Some((call, _)) =
                pending.next_if(|(call, _)| tools::is_parallel_safe(&call.name))
            {
                delegates |= call.name == "subagent";
                len += 1;
            }
            if delegates {
                limits.subagent_slots.max(4)
            } else {
                4
            }
        } else {
            1
        };
        Some(ExecutionGroup {
            len,
            width: width.min(len),
        })
    })
}

struct LoopBudget<'a> {
    remaining: usize,
    policy: crate::config::ContextBudget,
    cancel: &'a CancellationToken,
    child: Option<&'a SubagentRun>,
    access: AccessPolicy,
    checks: Option<Arc<sandbox::CheckDir>>,
}

const CHILD_REPORT_CAP: usize = 24_000;
const CONSENT_TITLE_CAP: usize = 16_384;

pub struct Engine {
    pub started_at: u64,
    versions: Arc<tools::FileVersions>,
    session: Weak<Session>,
    cfg: Arc<Config>,
    subagent_slots: Arc<Semaphore>,
    shell_slots: Arc<Semaphore>,
    steps_left: AtomicUsize,
    clock: tokio::sync::watch::Sender<TurnClock>,
    llm: Arc<LlmClient>,
    web: Arc<forge_web::Session>,
    jail: Arc<Jail>,
    project_dir: std::path::PathBuf,
    history: StdMutex<Vec<Message>>,
    turn_token: StdMutex<Option<CancellationToken>>,
    dead: AtomicBool,
    last_error: StdMutex<String>,
    turn_usage: StdMutex<Usage>,
    partial: StdMutex<String>,
    auto_approved: Arc<StdMutex<HashSet<Approval>>>,
    call_ids: StdMutex<HashSet<String>>,
    masks: Vec<std::path::PathBuf>,
    ro_masks: Vec<std::path::PathBuf>,
    turn: tokio::sync::Mutex<()>,
    subagents: AtomicU32,
}

struct DirectTurn(Arc<Session>, u64, bool);

impl Drop for DirectTurn {
    fn drop(&mut self) {
        self.0.end_turn(self.1, self.2);
    }
}

struct Restore<'a> {
    history: Vec<Message>,
    slot: &'a StdMutex<Vec<Message>>,
    token_slot: &'a StdMutex<Option<CancellationToken>>,
    engine: &'a Engine,
}

impl Drop for Restore<'_> {
    fn drop(&mut self) {
        self.engine.settle_partial(&mut self.history);
        {
            let mut slot = self.slot.lock().unwrap();
            if !self.history.is_empty() || slot.is_empty() {
                *slot = std::mem::take(&mut self.history);
            }
        }
        *self.token_slot.lock().unwrap() = None;
    }
}

pub async fn spawn(app: &App, session: &Arc<Session>) -> Result<Arc<Engine>, String> {
    let cfg = app.cfg.clone();
    if !crate::config::valid_project_name(&session.project) {
        return Err("invalid project name".into());
    }
    let project_dir = cfg.projects_dir.join(&session.project);
    let root = project_dir.clone();
    let jail = tokio::task::spawn_blocking(move || Jail::open(&root))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| {
            format!(
                "cannot open the project root {}: {e}",
                project_dir.display()
            )
        })?;
    let llm = app.llm.clone();
    let web = app.web.session();
    let masks = vec![
        cfg.data_dir.clone(),
        cfg.env_file.clone(),
        cfg.token_file.clone(),
    ];
    let ro_masks = vec![cfg.static_dir.clone()];
    let restored = session.model_context().await?;
    let restored_ids: HashSet<String> = restored
        .iter()
        .flat_map(|message| message.tool_calls.iter().map(|call| call.id.clone()))
        .collect();
    Ok(Arc::new(Engine {
        started_at: crate::config::now_ms(),
        versions: Default::default(),
        session: Arc::downgrade(session),
        subagent_slots: app.subagent_slots.clone(),
        shell_slots: app.shell_slots.clone(),
        steps_left: AtomicUsize::new(0),
        clock: tokio::sync::watch::channel(TurnClock::new(cfg.limits)).0,
        cfg,
        llm,
        web,
        jail: Arc::new(jail),
        project_dir,
        history: StdMutex::new(restored),
        turn_token: StdMutex::new(None),
        dead: AtomicBool::new(false),
        last_error: StdMutex::new(String::new()),
        turn_usage: StdMutex::new(Usage::default()),
        partial: StdMutex::new(String::new()),
        auto_approved: session.approvals.clone(),
        call_ids: StdMutex::new(restored_ids),
        masks,
        ro_masks,
        turn: tokio::sync::Mutex::new(()),
        subagents: AtomicU32::new(0),
    }))
}

impl Engine {
    pub(crate) async fn prompt_accepted(
        &self,
        turn_id: u64,
        text: String,
        updates: Vec<Message>,
    ) -> Result<String, String> {
        self.prompt_inner(turn_id, text, true, updates).await
    }

    pub(crate) fn history_bytes(&self) -> usize {
        let messages = self
            .history
            .lock()
            .unwrap()
            .iter()
            .map(|message| {
                size_of::<Message>()
                    + message.text_len()
                    + message
                        .tool_calls
                        .iter()
                        .map(|call| call.id.len())
                        .sum::<usize>()
                    + message.tool_call_id.as_ref().map_or(0, String::len)
                    + message
                        .images
                        .iter()
                        .map(|image| image.base64.len())
                        .sum::<usize>()
            })
            .sum::<usize>();
        let ids = self.call_ids.lock().unwrap();
        messages
            + ids.capacity() * size_of::<String>()
            + ids.iter().map(String::capacity).sum::<usize>()
    }

    pub(crate) fn steps_left(&self) -> usize {
        self.steps_left.load(Ordering::Relaxed)
    }

    fn session(&self) -> Option<Arc<Session>> {
        self.session.upgrade()
    }

    fn append(&self, history: &mut Vec<Message>, message: Message, depth: u8) {
        if depth == 0
            && let Some(s) = self.session()
        {
            s.stage(Entry::Message(message.clone()));
        }
        history.push(message);
    }

    fn settle_partial(&self, history: &mut Vec<Message>) {
        let tail = std::mem::take(&mut *self.partial.lock().unwrap());
        if !tail.is_empty() {
            let msg = (!tail.trim().is_empty()).then(|| Message::assistant(tail));
            self.finish_reply(history, msg, 0, true);
        }
    }

    fn finish_reply(
        &self,
        history: &mut Vec<Message>,
        msg: Option<Message>,
        depth: u8,
        streamed: bool,
    ) {
        if depth == 0 {
            self.partial.lock().unwrap().clear();
            if let Some(s) = self.session() {
                if streamed {
                    s.record(
                        EventKind::MessageDone,
                        msg.iter().cloned().map(Entry::Message).collect(),
                    );
                } else if let Some(msg) = &msg {
                    s.stage(Entry::Message(msg.clone()));
                }
            }
        }
        history.extend(msg);
    }

    async fn commit(&self) -> Result<(), String> {
        self.session().ok_or("session closed")?.commit().await?;
        Ok(())
    }

    fn publish(&self, kind: EventKind) {
        if let Some(session) = self.session() {
            let _ = session.publish(kind);
        }
    }

    fn notice(&self, text: impl Into<String>) {
        self.publish(EventKind::SystemNotice {
            text: clip(&text.into(), 2000),
        });
    }

    #[must_use]
    pub fn is_dead(&self) -> bool {
        self.dead.load(Ordering::Acquire)
    }

    #[must_use]
    pub fn last_error(&self) -> String {
        self.last_error.lock().unwrap().clone()
    }

    fn set_error(&self, message: impl Into<String>) {
        *self.last_error.lock().unwrap() = clip(&message.into(), 8000);
    }

    fn publish_usage(&self) {
        let usage = *self.turn_usage.lock().unwrap();
        self.publish(EventKind::Usage {
            prompt_tokens: usage.prompt_tokens,
            completion_tokens: usage.completion_tokens,
        });
    }

    pub fn cancel(&self) {
        if let Some(token) = self.turn_token.lock().unwrap().as_ref() {
            token.cancel();
        }
    }

    pub fn kill(&self) {
        self.dead.store(true, Ordering::Release);
        self.cancel();
    }

    pub(crate) async fn context_updates(&self) -> Result<Vec<Message>, String> {
        let jail = self.jail.clone();
        let note = tokio::task::spawn_blocking(move || {
            jail.check_root().map(|()| memory::read_project(&jail))
        })
        .await
        .map_err(|e| format!("project memory worker: {e}"))?
        .map_err(|e| {
            self.kill();
            format!("cannot reuse the open project directory: {e}")
        })?;
        let access = self.session().ok_or("session closed")?.access();
        let history = self.history.lock().unwrap();
        Ok(memory::project_update(note, &history)
            .into_iter()
            .chain(prompt::environment_update(
                &history,
                access,
                self.cfg.model.allow_net,
            ))
            .collect())
    }

    pub async fn prompt(&self, text: String) -> Result<String, String> {
        let session = self.session().ok_or("session closed")?;
        let admission = session.agent_init.lock().await;
        let turn = session.try_begin_turn().ok_or("session is busy")?;
        let mut guard = DirectTurn(session.clone(), turn, false);
        drop(admission);
        let updates = self.context_updates().await?;
        let result = self.prompt_inner(turn, text, false, updates).await;
        guard.2 = matches!(&result, Ok(reason) if reason == "end_turn");
        drop(guard);
        session.commit().await?;
        result
    }

    async fn prompt_inner(
        &self,
        turn_id: u64,
        text: String,
        accepted: bool,
        updates: Vec<Message>,
    ) -> Result<String, String> {
        if self.is_dead() {
            return Err("the engine has been stopped".to_owned());
        }
        let _guard = self.turn.lock().await;
        let token = self
            .session()
            .and_then(|s| s.turn_token(turn_id))
            .ok_or("turn expired")?;
        {
            let mut slot = self.turn_token.lock().unwrap();
            if self.is_dead() {
                return Err("the engine has been stopped".into());
            }
            *slot = Some(token.clone());
        }
        self.set_error("");
        let mut restore = Restore {
            history: std::mem::take(&mut *self.history.lock().unwrap()),
            slot: &self.history,
            token_slot: &self.turn_token,
            engine: self,
        };
        let reload = restore
            .history
            .last()
            .is_some_and(|m| !m.tool_calls.is_empty());
        if reload {
            restore.history = self
                .session()
                .ok_or("session closed")?
                .model_context()
                .await?;
        }
        if !accepted {
            let session = self.session().ok_or("session closed")?;
            session.accept_request(text.clone(), None, updates.clone());
        }
        if !accepted || !reload {
            restore.history.extend(updates);
            restore.history.push(Message::user(text));
        }
        self.partial.lock().unwrap().clear();
        if !accepted {
            self.commit().await?;
        }
        if token.is_cancelled() {
            return Ok("cancelled".to_owned());
        }
        *self.turn_usage.lock().unwrap() = Usage::default();
        let limits = self.cfg.limits;
        self.steps_left.store(limits.max_steps, Ordering::Relaxed);
        self.clock.send_replace(TurnClock::new(limits));
        let mut interrupted = false;
        let result = {
            let mut work = self.run_loop(&mut restore.history, &token, 0, limits.max_steps, None);
            tokio::select! {
                biased;
                reason = TurnClock::expired(self.clock.subscribe()) => {
                    token.cancel();
                    interrupted = tokio::time::timeout(CANCEL_GRACE, work).await.is_err();
                    Err(reason.to_owned())
                }
                () = token.cancelled() => {
                    interrupted = tokio::time::timeout(CANCEL_GRACE, work).await.is_err();
                    Ok("cancelled".into())
                }
                result = &mut work => result,
            }
        };
        if interrupted {
            if let Some(s) = self.session() {
                s.interrupt_batch();
                restore.history = s.model_context().await?;
            }
            self.settle_partial(&mut restore.history);
        }
        if matches!(&result, Ok(reason) if reason != "cancelled") {
            self.publish_usage();
        }
        match &result {
            Ok(_) => self.set_error(""),
            Err(e) => self.set_error(e.clone()),
        }
        result
    }

    fn tool_definitions(&self, child: Option<&SubagentRun>, depth: u8) -> Vec<Value> {
        let mut tools = tools::definitions(depth);
        tools::configure_bash(
            &mut tools,
            self.cfg.limits,
            child.is_none_or(|run| run.shell),
            self.cfg.model.allow_net && child.is_none(),
        );
        tools
    }

    fn system(&self, child: Option<&SubagentRun>) -> String {
        prompt::system_prompt(
            &self.project_dir,
            self.cfg.toolchains.as_deref(),
            child.is_some(),
        )
    }

    fn scratch_dir(&self) -> std::path::PathBuf {
        let id = self
            .session()
            .map(|session| session.id.clone())
            .unwrap_or_else(|| "session".to_owned());
        self.cfg.data_dir.join("scratch").join(id)
    }

    fn take_step(&self, run: &mut LoopBudget<'_>) -> bool {
        let reserve = usize::from(run.child.is_some());
        if run.remaining == 0
            || self
                .steps_left
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                    n.checked_sub(1).filter(|left| *left >= reserve)
                })
                .is_err()
        {
            return false;
        }
        run.remaining -= 1;
        if let Some(child) = run.child {
            child.turns.fetch_add(1, Ordering::Relaxed);
        }
        true
    }

    async fn summarize(&self, body: bytes::Bytes, cancel: &CancellationToken) -> Option<String> {
        let token = cancel.child_token();
        let mut text = String::new();
        let mut usage = None;
        let mut complete = false;
        let session = self.session()?;
        let result = self
            .llm
            .stream(
                body,
                &token,
                &mut |event| match event {
                    StreamEvent::Text(chunk) => {
                        if text.len() + chunk.len() > memory::SUMMARY_BYTES {
                            token.cancel();
                        } else {
                            text.push_str(&chunk);
                        }
                    }
                    StreamEvent::ToolDelta { .. } | StreamEvent::Refusal => token.cancel(),
                    StreamEvent::Usage(u) => Usage::update(&mut usage, u),
                    StreamEvent::Finish(reason) => {
                        complete = matches!(reason.as_str(), "stop" | "end_turn")
                    }
                    StreamEvent::Thinking(_) => {}
                },
                Some(&session),
            )
            .await;
        session.record_request(
            RequestKind::Summary,
            usage,
            None,
            result.is_ok() && complete && !token.is_cancelled(),
        );
        if let Some(u) = usage {
            let mut turn = self.turn_usage.lock().unwrap();
            turn.completion_tokens = turn.completion_tokens.saturating_add(u.completion_tokens);
        }
        (result.is_ok() && complete && !token.is_cancelled()).then_some(text)
    }

    async fn compact(
        &self,
        history: &mut Vec<Message>,
        wire: &mut Prompt,
        goal: usize,
        forced: bool,
        run: &mut LoopBudget<'_>,
    ) -> Result<bool, String> {
        let before = wire.estimated_with_tail(history);
        let available = goal.saturating_sub(wire.fixed());
        let main = run.child.is_none();
        let tail = if forced {
            run.policy.recovery_tail
        } else {
            run.policy.tail
        };
        let Some(mut window) = memory::project_window(history, available, forced, tail) else {
            return Ok(false);
        };
        let summary_end = window.summary_end(history);
        if summary_end.is_none() && !forced && before <= run.policy.input && goal < run.policy.input
        {
            return Ok(false);
        }
        let dropped = history.len() - window.keep.len();
        let mut summarized = false;
        let room = run
            .policy
            .summary_input
            .saturating_sub(wire.fixed() + forge_protocol::text_tokens(prompt::COMPACT.len()) + 32);
        let room = if forced {
            room.min(before.saturating_sub(wire.fixed()) / 2)
        } else {
            room
        };
        if let Some(end) = summary_end
            && room >= 256
            && !run.cancel.is_cancelled()
            && self.take_step(run)
        {
            self.commit().await?;
            let body = wire.handoff(history, end, room)?;
            if main {
                self.notice("summarizing earlier context with the current model");
            }
            if let Some(text) = self.summarize(body, run.cancel).await {
                summarized = window.install_summary(history, available, &text);
            }
        }
        if run.cancel.is_cancelled() {
            return Ok(false);
        }
        window.apply(history);
        wire.reset();
        wire.extend(history)?;
        if main {
            let session = self.session().ok_or("session closed")?;
            session.record_compaction(window, before, wire.estimate(), summarized);
            let source = if summarized {
                "model handoff"
            } else {
                "local excerpts"
            };
            self.notice(format!(
                "context compacted ({source}): {dropped} messages archived, estimated input {before} → {} tokens",
                wire.estimate()
            ));
        }
        Ok(true)
    }

    fn run_loop<'a>(
        &'a self,
        history: &'a mut Vec<Message>,
        cancel: &'a CancellationToken,
        depth: u8,
        max_steps: usize,
        child: Option<&'a SubagentRun>,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<String, String>> + Send + 'a>> {
        Box::pin(self.run_loop_inner(history, cancel, depth, max_steps, child))
    }

    async fn run_loop_inner(
        &self,
        history: &mut Vec<Message>,
        cancel: &CancellationToken,
        depth: u8,
        max_steps: usize,
        child: Option<&SubagentRun>,
    ) -> Result<String, String> {
        let tools = self.tool_definitions(child, depth);
        let session = self.session().ok_or("session closed")?;
        let prior = (depth == 0).then(|| session.meta().usage);
        let key = format!(
            "forge-{}-{}",
            session.id,
            if child.is_some() { "subagent" } else { "main" }
        );
        let model = session.model();
        let mut wire = Prompt::new(&model, self.system(child), tools, &key, prior)?;
        let policy = model.budget();
        let budget = policy.input;
        let trigger = policy.trigger;
        let mut next_compaction = trigger;
        let mut cycle = Cycle::default();
        let mut recoveries = 0;
        let mut run = LoopBudget {
            access: session.access(),
            checks: None,
            remaining: max_steps,
            policy,
            cancel,
            child,
        };
        let mut rejection: Option<String> = None;
        let mut reducible = policy.output_limit.filter(|n| *n > 1);
        while run.remaining > 0 {
            if cancel.is_cancelled() {
                return Ok("cancelled".to_owned());
            }
            if !self.take_step(&mut run) {
                if depth == 0 {
                    self.notice("shared step limit reached for this turn");
                }
                return Ok("max_turn_requests".to_owned());
            }
            let images = !wire.extend_fitting(history, memory::MAX_IMAGES_BYTES)?;
            let forced = rejection.is_some();
            if images || forced || wire.estimate() > next_compaction {
                let goal = if images || forced || wire.estimate() > budget {
                    budget
                } else {
                    trigger
                };
                let changed = self
                    .compact(history, &mut wire, goal, forced, &mut run)
                    .await?;
                if cancel.is_cancelled() {
                    return Ok("cancelled".into());
                }
                if images && !changed {
                    return Err(
                        "image batch exceeds the active window. Request fewer images".into(),
                    );
                }
                if let Some(error) = rejection.take() {
                    if !changed {
                        let Some(limit) = reducible.take() else {
                            return Err(error);
                        };
                        let mut retry = (*model).clone();
                        retry.max_tokens = Some(limit / 2);
                        let definitions = self.tool_definitions(child, depth);
                        let mut request =
                            Prompt::new(&retry, self.system(child), definitions, &key, None)?;
                        if wire.has_comparison() {
                            request.invalidate_comparison();
                        }
                        request.extend(history)?;
                        wire = request;
                    }
                    if depth == 0 {
                        self.notice("the provider rejected the context length, retrying once with a smaller request");
                    }
                }
                next_compaction = trigger
                    .max(wire.estimate().saturating_add(trigger / 4))
                    .min(budget);
                if wire.estimate() > budget {
                    return Err(format!(
                        "the latest request and fixed instructions exceed the input budget of {budget} tokens. Shorten the request or attachments, or verify FORGE_CONTEXT_LIMIT"
                    ));
                }
            }
            self.commit().await?;
            let (text, calls, reply) = self.stream_once(&mut wire, cancel, depth).await;
            if cancel.is_cancelled() || matches!(&reply, Err(LlmError::Cancelled)) {
                if depth == 0 {
                    self.settle_partial(history);
                }
                return Ok("cancelled".into());
            }
            let text = if depth == 0 {
                std::mem::take(&mut *self.partial.lock().unwrap())
            } else {
                text
            };
            let streamed = !text.is_empty();
            let finish = match reply {
                Ok(finish) => finish,
                Err(error) => {
                    let visible = !text.trim().is_empty();
                    self.finish_reply(
                        history,
                        visible.then(|| Message::assistant(text)),
                        depth,
                        streamed,
                    );
                    if let LlmError::Interrupted { delay, .. } = &error
                        && recoveries < MAX_STREAM_RECOVERIES
                        && run.remaining > 0
                        && self.steps_left.load(Ordering::Relaxed) > usize::from(child.is_some())
                    {
                        recoveries += 1;
                        let (nudge, notice) = if !calls.is_empty() {
                            (
                                Some(prompt::INTERRUPTED_TOOLS_NUDGE),
                                "connection lost during tool generation, discarding the incomplete batch and retrying",
                            )
                        } else if visible {
                            (
                                Some(prompt::INTERRUPTED_NUDGE),
                                "connection lost, continuing the partial response",
                            )
                        } else {
                            (None, "connection lost before a visible response, retrying")
                        };
                        drop(calls);
                        if depth == 0 {
                            self.notice(notice);
                        }
                        self.commit().await?;
                        if cancel
                            .run_until_cancelled(tokio::time::sleep(*delay))
                            .await
                            .is_none()
                        {
                            return Ok("cancelled".into());
                        }
                        if let Some(message) = nudge {
                            self.append(
                                history,
                                Message::user(message).marked(Origin::Nudge),
                                depth,
                            );
                        }
                        continue;
                    }
                    if !forced
                        && run.remaining > 0
                        && !streamed
                        && calls.is_empty()
                        && context_rejection(&error)
                    {
                        rejection = Some(error.to_string());
                        continue;
                    }
                    return Err(error.to_string());
                }
            };
            let decision = cycle.decide(finish.as_deref(), &text, &calls);
            let execute = matches!(&decision, Decision::Execute { .. });
            let mut calls = calls;
            if execute {
                self.assign_call_ids(&mut calls);
            } else {
                calls.clear();
            }
            let message = (execute || !text.trim().is_empty()).then(|| Message {
                role: Role::Assistant,
                content: streamed.then_some(text),
                tool_calls: calls.clone(),
                tool_call_id: None,
                origin: Default::default(),
                images: Vec::new(),
            });
            self.finish_reply(history, message, depth, streamed);
            match decision {
                Decision::Execute { args, signature } => {
                    let results = self
                        .run_tools(history, &calls, &args, &mut cycle, &mut run)
                        .await?;
                    if cancel.is_cancelled() {
                        return Ok("cancelled".into());
                    }
                    let Some(results) = results else {
                        return Ok("awaiting_user".into());
                    };
                    cycle.record(signature, &results);
                }
                Decision::Finish => return Ok("end_turn".into()),
                Decision::Stop(reason, notice) => {
                    if depth == 0 {
                        self.notice(notice);
                    }
                    return Ok(reason.into());
                }
                Decision::Error(message) => return Err(message.into()),
                Decision::FollowUp(message, notice) => {
                    if run.remaining == 0 || self.steps_left.load(Ordering::Relaxed) == 0 {
                        break;
                    }
                    if depth == 0 {
                        self.notice(notice);
                    }
                    self.append(history, Message::user(message).marked(Origin::Nudge), depth);
                }
            }
        }
        if depth == 0 {
            self.notice("step limit reached for this turn");
        }
        Ok("max_turn_requests".to_owned())
    }

    async fn stream_once(
        &self,
        wire: &mut Prompt,
        cancel: &CancellationToken,
        depth: u8,
    ) -> (String, Vec<ToolCall>, Result<Option<String>, LlmError>) {
        let visible = depth == 0;
        if visible {
            self.partial.lock().unwrap().clear();
        }
        let session = self.session();
        let mut text = String::new();
        let mut calls: BTreeMap<u32, (String, String, String)> = BTreeMap::new();
        let mut usage = None;
        let mut finish = None;
        let mut refused = false;
        let mut thinking = false;
        let mut invalid_batch = false;
        let sink = &mut |event: StreamEvent| match event {
            StreamEvent::Text(chunk) => {
                if visible {
                    self.partial.lock().unwrap().push_str(&chunk);
                } else {
                    text.push_str(&chunk);
                }
                if let Some(s) = &session
                    && visible
                {
                    let _ = s.publish(EventKind::MessageDelta { text: chunk });
                }
            }
            StreamEvent::Thinking(chunk) => {
                thinking = true;
                if let Some(s) = &session
                    && visible
                {
                    s.note_thought();
                    let _ = s.publish(EventKind::ThoughtDelta { text: chunk });
                }
            }
            StreamEvent::ToolDelta {
                index,
                id,
                name,
                args,
            } => {
                let entry = calls.entry(index).or_default();
                if let Some(id) = id {
                    invalid_batch |= !entry.0.is_empty() && entry.0 != id;
                    entry.0 = id;
                }
                if let Some(name) = name {
                    invalid_batch |= !entry.1.is_empty() && entry.1 != name;
                    entry.1 = name;
                }
                entry.2.push_str(&args);
            }
            StreamEvent::Usage(u) => Usage::update(&mut usage, u),
            StreamEvent::Refusal => refused = true,
            StreamEvent::Finish(reason) => finish = Some(reason),
        };
        let streamed = self
            .llm
            .stream_prompt(wire, cancel, sink, session.as_ref())
            .await;
        if let Some(s) = &session
            && visible
            && s.take_thought_open()
        {
            let _ = s.publish(EventKind::ThoughtDone);
        }
        let mut ordered = Vec::with_capacity(calls.len());
        for (index, (id, name, arguments)) in calls {
            invalid_batch |= index as usize != ordered.len();
            ordered.push(ToolCall {
                id,
                name,
                arguments,
            });
        }
        let streamed = match streamed {
            Ok(()) | Err(LlmError::Interrupted { .. }) if invalid_batch => Err(LlmError::Protocol(
                "conflicting tool deltas or missing call index".into(),
            )),
            Err(LlmError::Interrupted { reason, .. }) if refused => Err(LlmError::Network(reason)),
            Err(LlmError::Provider(message))
                if thinking
                    || refused
                    || usage.is_some()
                    || (visible && !self.partial.lock().unwrap().is_empty()) =>
            {
                Err(LlmError::Protocol(message))
            }
            result => result,
        };
        if let Some(session) = &session {
            let kind = if visible {
                RequestKind::Main
            } else {
                RequestKind::Child
            };
            session.record_request(kind, usage, Some(wire), streamed.is_ok());
        }
        if streamed.is_ok() {
            wire.observe(usage.map(|u| u.prompt_tokens));
        }
        let mut turn = self.turn_usage.lock().unwrap();
        if visible {
            turn.prompt_tokens = usage.map_or(0, |u| u.prompt_tokens);
        }
        if let Some(u) = usage {
            turn.completion_tokens = turn.completion_tokens.saturating_add(u.completion_tokens);
        }
        drop(turn);
        if refused {
            finish = Some("refusal".to_owned());
        }
        (text, ordered, streamed.map(|()| finish))
    }

    fn assign_call_ids(&self, ordered: &mut [ToolCall]) {
        let mut used_ids = self.call_ids.lock().unwrap();
        for call in ordered {
            if !call.id.contains(':') && used_ids.insert(call.id.clone()) {
                continue;
            }
            loop {
                let id = format!("forge_{}", uuid::Uuid::now_v7().simple());
                if used_ids.insert(id.clone()) {
                    call.id = id;
                    break;
                }
            }
        }
    }

    async fn run_tools(
        &self,
        history: &mut Vec<Message>,
        calls: &[ToolCall],
        parsed: &[Value],
        cycle: &mut Cycle,
        run: &mut LoopBudget<'_>,
    ) -> Result<Option<Vec<u64>>, String> {
        let cancel = run.cancel;
        let child = run.child;
        let depth = u8::from(child.is_some());
        let session = self.session().ok_or("session closed")?;
        for (call, args) in calls.iter().zip(parsed) {
            let (title, input) = if call.name == "subagent" && child.is_none() {
                let index = self.subagents.fetch_add(1, Ordering::Relaxed) + 1;
                let title = args
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("delegated work");
                (
                    format!("subagent {index}: {}", footer_line(&clip(title, 120))),
                    args.get("prompt")
                        .and_then(Value::as_str)
                        .unwrap_or_default(),
                )
            } else {
                (tool_title(call, args), call.arguments.as_str())
            };
            session.start_tool(
                child.map(|run| run.prefix.as_str()),
                prefixed_event(
                    EventKind::ToolCall {
                        id: call.id.clone(),
                        title: clip(&title, 200),
                        status: if call.name == "bash" {
                            ToolStatus::Pending
                        } else {
                            ToolStatus::Running
                        },
                        kind: kind_for(&call.name).to_owned(),
                        input: Some(clip(input, INPUT_PREVIEW)),
                    },
                    child.map(|run| run.prefix.as_str()),
                ),
            );
        }
        session.commit().await?;
        let has_question = child.is_none() && calls.iter().any(|call| call.name == "ask_user");
        let mut rejected: Vec<Option<ToolOutcome>> = Vec::with_capacity(calls.len());
        for (index, call) in calls.iter().enumerate() {
            if cancel.is_cancelled() || self.is_dead() || session.failed() {
                rejected.push(Some(ToolOutcome::cancelled(CANCELLED_TOOL)));
                continue;
            }
            if let Some(run) = child
                && !tools::child_allowed(&call.name, run.shell)
            {
                rejected.push(Some(ToolOutcome::error("tool is unavailable to subagents")));
                continue;
            }
            let scope = match Approval::for_call(&call.name, &parsed[index]) {
                Ok(scope) => scope,
                Err(error) => {
                    rejected.push(Some(ToolOutcome::error(error)));
                    continue;
                }
            };
            if run.access == AccessPolicy::ReadOnly && call.name == "edit" {
                rejected.push(Some(ToolOutcome::error(tools::READ_ONLY)));
            } else if has_question && scope.is_some() {
                rejected.push(Some(ToolOutcome::cancelled(
                    "this action did not run because the same response requested user input",
                )));
            } else if cycle.was_denied(&call.name, &parsed[index]) {
                rejected.push(Some(ToolOutcome::error(
                    "this action was already rejected in this turn; choose a different approach",
                )));
            } else if let Some(scope) = scope
                && !self.approved(scope, run.access)
            {
                if depth > 0 {
                    rejected.push(Some(ToolOutcome::error(
                        "subagents cannot ask for approval; the parent must approve this tool first",
                    )));
                } else {
                    rejected.push(self.gate(call, &parsed[index], scope, cancel, cycle).await);
                }
            } else {
                rejected.push(None);
            }
        }
        if (child.is_some() || run.access == AccessPolicy::ReadOnly)
            && run.checks.is_none()
            && calls
                .iter()
                .zip(&rejected)
                .any(|(call, refusal)| call.name == "bash" && refusal.is_none())
        {
            let cfg = self.cfg.clone();
            let checks = tokio::task::spawn_blocking(move || sandbox::CheckDir::new(&cfg.data_dir))
                .await
                .unwrap_or_else(|e| Err(format!("cannot prepare temporary storage: {e}")));
            match checks {
                Ok(dir) => run.checks = Some(Arc::new(dir)),
                Err(error) => {
                    for (call, refusal) in calls.iter().zip(&mut rejected) {
                        if call.name == "bash" && refusal.is_none() {
                            *refusal = Some(ToolOutcome::error(&error));
                        }
                    }
                }
            }
        }
        let run = &*run;
        if let Some(run) = child {
            for (index, rejection) in rejected.iter().enumerate() {
                if let Some(outcome) = rejection {
                    run.record_refusal(&calls[index].name, &outcome.content);
                }
            }
        }
        session.commit().await?;
        use futures_util::StreamExt as _;
        let deferred = &AtomicBool::new(false);
        let live = &session;
        let mut jobs = rejected
            .into_iter()
            .enumerate()
            .map(|(i, rejection)| async move {
                let call = &calls[i];
                let outcome = if let Some(outcome) = rejection {
                    outcome
                } else if cancel.is_cancelled()
                    || self.is_dead()
                    || self.session().is_none_or(|s| s.failed())
                {
                    ToolOutcome::cancelled(CANCELLED_TOOL)
                } else if deferred.load(Ordering::Relaxed) {
                    ToolOutcome::cancelled(
                        "waiting for the user's next message, this tool did not run",
                    )
                } else if call.name == "recall" {
                    Self::recall(live, &parsed[i]).await
                } else {
                    let mut started = None;
                    let ctx = self.tool_ctx(run);
                    let run = tools::execute_with_start(&ctx, &call.name, &parsed[i], || {
                        if let Some(run) = child {
                            started = Some(Instant::now());
                            run.start_bash(i, &parsed[i]);
                        }
                        self.publish(prefixed_event(
                            EventKind::ToolCallUpdate {
                                id: call.id.clone(),
                                status: Some(ToolStatus::Running),
                                title: None,
                                content: None,
                            },
                            child.map(|run| run.prefix.as_str()),
                        ));
                    })
                    .await;
                    let result = self.finish_run(call, run, cancel, depth, deferred).await;
                    if let (Some(run), Some(started)) = (child, started) {
                        run.finish_bash(i, &result, started.elapsed());
                    }
                    if let Some(run) = child
                        && result.status == ToolStatus::Error
                    {
                        run.record_refusal(&call.name, &result.content);
                    }
                    result
                };
                (i, outcome)
            });
        let mut completed = 0;
        let mut image_room = memory::MAX_IMAGES_BYTES;
        let mut results = vec![0; calls.len()];
        let mut ordered: Vec<Option<(Message, Vec<ImagePart>)>> = vec![None; calls.len()];
        for group in execution_groups(calls, parsed, self.cfg.limits) {
            let mut active = futures_util::stream::iter(jobs.by_ref().take(group.len))
                .buffer_unordered(group.width);
            while let Some((i, mut outcome)) = active.next().await {
                let call = &calls[i];
                let bytes: usize = outcome.images.iter().map(|img| img.base64.len()).sum();
                if bytes > image_room {
                    outcome.images.clear();
                    outcome.content.push_str(
                        "\nImages omitted: batch image budget exhausted. Request fewer images.",
                    );
                    outcome.summary.push_str(" (images omitted)");
                } else {
                    image_room -= bytes;
                }
                completed += 1;
                let mut content = outcome.content;
                if let Some(diff) = &outcome.diff
                    && !diff.is_empty()
                {
                    content.push_str("\n\n");
                    content.push_str(&clip(diff, DIFF_PREVIEW));
                }
                let mut preview = outcome.summary;
                if let Some(diff) = &outcome.diff
                    && !diff.is_empty()
                {
                    preview.push_str("\n\n");
                    preview.push_str(&clip(diff, DIFF_PREVIEW));
                }
                let update = prefixed_event(
                    EventKind::ToolCallUpdate {
                        id: call.id.clone(),
                        status: Some(outcome.status),
                        title: None,
                        content: Some(clip(&preview, DIFF_PREVIEW + 800)),
                    },
                    child.map(|run| run.prefix.as_str()),
                );
                results[i] = cycle::observation(outcome.status, &content, &outcome.images);
                let message = Message::tool_result(call.id.clone(), content);
                let mut entries = Vec::new();
                if depth == 0 {
                    entries.push(Entry::Tool {
                        index: i,
                        message: message.clone().with_images(outcome.images.clone()),
                        last: completed == calls.len(),
                    });
                }
                session.record_result(update, entries).await?;
                ordered[i] = Some((message, outcome.images));
            }
        }
        let mut images = Vec::new();
        for entry in ordered {
            let (msg, parts) = entry.ok_or("incomplete tool batch")?;
            history.push(msg);
            images.extend(parts);
        }
        if !images.is_empty() {
            history.push(history::image_message(images.len()).with_images(images));
        }
        Ok((!deferred.load(Ordering::Relaxed)).then_some(results))
    }

    async fn recall(session: &Session, args: &Value) -> ToolOutcome {
        use serde::Deserialize;
        let Ok(query) = crate::storage::ArchiveQuery::deserialize(args) else {
            return ToolOutcome::error("invalid recall arguments");
        };
        match session.db.recall(session.id.clone(), query).await {
            Ok(text) => ToolOutcome::ok("Archived session evidence", text),
            Err(error) => ToolOutcome::error(error.to_string()),
        }
    }

    async fn gate(
        &self,
        call: &ToolCall,
        args: &Value,
        scope: Approval,
        cancel: &CancellationToken,
        cycle: &mut Cycle,
    ) -> Option<ToolOutcome> {
        let choices = vec![
            PermissionChoice {
                id: "allow_once".to_owned(),
                name: "Allow once".to_owned(),
                kind: "allow_once".to_owned(),
            },
            PermissionChoice {
                id: "allow_always".to_owned(),
                name: format!("Always allow {} in this session", scope.label()),
                kind: "allow_always".to_owned(),
            },
            PermissionChoice {
                id: "reject".to_owned(),
                name: "Reject".to_owned(),
                kind: "reject_once".to_owned(),
            },
        ];
        let mut title = tool_title(call, args);
        if title.len() > CONSENT_TITLE_CAP {
            if call.name == "bash" {
                return Some(ToolOutcome::error(format!(
                    "command exceeds the {CONSENT_TITLE_CAP}-byte approval preview; split it into smaller commands"
                )));
            }
            if scope == Approval::Patch {
                return Some(ToolOutcome::error(format!(
                    "this edit needs {} bytes of diff but the consent dialog can show at most \
                     {}, so it cannot be approved safely; split it into smaller calls",
                    title.len(),
                    CONSENT_TITLE_CAP
                )));
            }
            let warning = format!(
                "Partial preview of {} bytes. The end of this file is omitted.\n",
                title.len()
            );
            title = format!(
                "{warning}{}",
                clip(&title, CONSENT_TITLE_CAP - warning.len() - '…'.len_utf8())
            );
        }
        let answer = self
            .request_permission(&call.id, &title, choices, cancel)
            .await;
        if cancel.is_cancelled() {
            return Some(ToolOutcome::cancelled(CANCELLED_TOOL));
        }
        match answer.as_deref() {
            Some("allow_once") => None,
            Some("allow_always") => {
                self.auto_approved.lock().unwrap().insert(scope);
                None
            }
            Some("reject") => {
                cycle.denied(&call.name, args);
                Some(ToolOutcome::error(
                    "the user rejected this action; do not retry it unchanged",
                ))
            }
            _ => {
                cycle.denied(&call.name, args);
                Some(ToolOutcome::error("No approval received. Action skipped."))
            }
        }
    }

    async fn finish_run(
        &self,
        call: &ToolCall,
        run: ToolRun,
        cancel: &CancellationToken,
        depth: u8,
        deferred: &AtomicBool,
    ) -> ToolOutcome {
        match run {
            ToolRun::Done(outcome) => outcome,
            ToolRun::Ask {
                question,
                options,
                allow_custom,
            } => {
                if depth > 0 {
                    ToolOutcome::error(
                        "subagents cannot ask the user; finish and report back to the parent",
                    )
                } else {
                    self.ask_user(&call.id, question, options, allow_custom, cancel, deferred)
                        .await
                }
            }
            ToolRun::Subagent(request) => {
                if depth >= MAX_SUBAGENT_DEPTH {
                    return ToolOutcome::error("subagents cannot start further subagents");
                }
                self.run_subagent(call, &request, cancel, depth + 1).await
            }
        }
    }

    fn tool_ctx(&self, run: &LoopBudget<'_>) -> ToolCtx {
        let child = run.child;
        ToolCtx {
            shell_slots: self.shell_slots.clone(),
            limits: self.cfg.limits,
            jail: self.jail.clone(),
            project: self.project_dir.clone(),
            cancel: run.cancel.clone(),
            web: self.web.clone(),
            env: self.cfg.child_env.clone(),
            masks: self.masks.clone(),
            ro_masks: self.ro_masks.clone(),
            allow_net: self.cfg.model.allow_net
                && child.is_none()
                && run.access != AccessPolicy::ReadOnly,
            access: run.access,
            depth: u8::from(child.is_some()),
            versions: child.map_or_else(|| self.versions.clone(), |run| run.versions.clone()),
            checks: run.checks.clone(),
            toolchains: self.cfg.toolchains.clone(),
            scratch: Some(self.scratch_dir()),
        }
    }

    fn approved(&self, scope: Approval, access: AccessPolicy) -> bool {
        match access {
            AccessPolicy::ReadOnly => scope == Approval::Bash,
            AccessPolicy::Auto => true,
            AccessPolicy::Ask => self.auto_approved.lock().unwrap().contains(&scope),
        }
    }

    async fn ask_user(
        &self,
        call_id: &str,
        question: String,
        options: Vec<String>,
        allow_custom: bool,
        cancel: &CancellationToken,
        deferred: &AtomicBool,
    ) -> ToolOutcome {
        let mut choices: Vec<PermissionChoice> = options
            .iter()
            .enumerate()
            .map(|(i, option)| PermissionChoice {
                id: format!("opt-{i}"),
                name: option.clone(),
                kind: "answer".to_owned(),
            })
            .collect();
        if allow_custom {
            choices.push(PermissionChoice {
                id: "other".to_owned(),
                name: "Other: I will answer in the next message".to_owned(),
                kind: "answer".to_owned(),
            });
        }
        match self
            .request_permission(call_id, &question, choices, cancel)
            .await
        {
            Some(id) if id == "other" => {
                deferred.store(true, Ordering::Relaxed);
                ToolOutcome::ok(
                    "the user will answer in the next message",
                    "the user chose to answer in the next message",
                )
            }
            Some(id) => {
                let picked = options
                    .get(
                        id.trim_start_matches("opt-")
                            .parse::<usize>()
                            .unwrap_or(usize::MAX),
                    )
                    .cloned()
                    .unwrap_or(id.clone());
                ToolOutcome::ok(
                    format!("the user answered: {picked}"),
                    format!("the user answered: {picked}"),
                )
            }
            None if cancel.is_cancelled() => ToolOutcome::cancelled(CANCELLED_TOOL),
            None => ToolOutcome::ok("the user did not answer", "the user did not answer"),
        }
    }

    async fn request_permission(
        &self,
        call_id: &str,
        title: &str,
        choices: Vec<PermissionChoice>,
        cancel: &CancellationToken,
    ) -> Option<String> {
        if cancel.is_cancelled() || self.is_dead() {
            return None;
        }
        let session = self.session()?;
        let req_id = format!("perm-{}", uuid::Uuid::now_v7());
        self.clock.send_modify(|clock| clock.set_waiting(true));
        let rx = session.request_permission(
            req_id.clone(),
            call_id.to_owned(),
            clip(title, CONSENT_TITLE_CAP),
            choices,
        );
        if session.commit().await.is_err() {
            session.cancel_permission(&req_id);
        }
        let answer = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                session.cancel_permission(&req_id);
                None
            }
            received = rx => received.ok().flatten(),
        };
        self.clock.send_modify(|clock| clock.set_waiting(false));
        answer
    }
}

pub const MAX_EVENT_TEXT: usize = 64 * 1024;

#[must_use]
pub fn clamp(text: &str) -> String {
    clip(text, MAX_EVENT_TEXT)
}

fn prefixed_event(kind: EventKind, prefix: Option<&str>) -> EventKind {
    let Some(prefix) = prefix else {
        return kind;
    };
    match kind {
        EventKind::ToolCall {
            id,
            title,
            kind,
            status,
            input,
        } => EventKind::ToolCall {
            id: format!("{prefix}{id}"),
            title,
            kind,
            status,
            input,
        },
        EventKind::ToolCallUpdate {
            id,
            status,
            title,
            content,
        } => EventKind::ToolCallUpdate {
            id: format!("{prefix}{id}"),
            status,
            title,
            content,
        },
        EventKind::PermissionRequest {
            req_id,
            tool_call_id,
            title,
            options,
        } => EventKind::PermissionRequest {
            req_id,
            tool_call_id: format!("{prefix}{tool_call_id}"),
            title,
            options,
        },
        other => other,
    }
}

fn is_invisible(ch: char) -> bool {
    matches!(
        ch,
        '\u{2028}' | '\u{2029}' | '\u{200b}' | '\u{200e}' | '\u{200f}' | '\u{feff}'
    ) || ('\u{202a}'..='\u{202e}').contains(&ch)
        || ('\u{2066}'..='\u{2069}').contains(&ch)
}

fn footer_line(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut space = false;
    for ch in text.chars() {
        if ch.is_control() || ch == '`' || is_invisible(ch) {
            space = true;
            continue;
        }
        if space && !out.is_empty() {
            out.push(' ');
        }
        space = false;
        out.push(ch);
    }
    out
}

fn bash_exit_code(summary: &str) -> Option<i32> {
    let head = summary.split_whitespace().next()?;
    if head == "ok" {
        return Some(0);
    }
    summary
        .strip_prefix("exit ")
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|code| code.parse::<i32>().ok())
}

#[cfg(test)]
fn estimate_tokens(history: &[Message]) -> usize {
    history.iter().map(memory::tokens).sum()
}

#[cfg(test)]
fn compact_history(history: &mut Vec<Message>, limit: usize) -> Option<usize> {
    if estimate_tokens(history) <= limit {
        return None;
    }
    let window = memory::project(history, limit, false)?;
    let dropped = history.len() - window.keep.len();
    window.apply(history);
    Some(dropped)
}

fn context_rejection(error: &LlmError) -> bool {
    match error {
        LlmError::Status {
            code: 400 | 413 | 422,
            body,
        } => is_context_error(body),
        LlmError::Provider(message) => is_context_error(message),
        _ => false,
    }
}

fn is_context_error(message: &str) -> bool {
    let text = message.to_ascii_lowercase();
    if [
        "rate limit",
        "rate_limit",
        "quota",
        "per minute",
        "per day",
        "monthly",
        "tokens/min",
    ]
    .iter()
    .any(|marker| text.contains(*marker))
    {
        return false;
    }
    (text.contains("context")
        && (text.contains("length") || text.contains("too long") || text.contains("exceed")))
        || text.contains("maximum context")
        || text.contains("too many tokens")
        || text.contains("prompt is too long")
        || text.contains("reduce the length")
        || (text.contains("token limit") && text.contains("request"))
}

#[cfg(test)]
use cycle::parse_args;

fn kind_for(name: &str) -> &'static str {
    match name {
        "read" | "recall" => "read",
        "edit" => "edit",
        "bash" => "bash",
        "search" => "search",
        "view_image" => "image",
        "subagent" => "task",
        "ask_user" => "ask",
        _ => forge_web::Tool::from_name(name).map_or("other", forge_web::Tool::kind),
    }
}

fn bytes_label(text: &str) -> String {
    format!("{} bytes", text.len())
}

#[cfg(test)]
fn title_for(call: &ToolCall) -> String {
    tool_title(call, &parse_args(&call.arguments).unwrap_or_default())
}

fn tool_title(call: &ToolCall, args: &Value) -> String {
    if let Some(tool) = forge_web::Tool::from_name(&call.name) {
        return tool.preview(args);
    }
    let path = args.get("path").and_then(Value::as_str).unwrap_or("");
    match call.name.as_str() {
        "read" => format!("read {path}"),
        "edit" if args.get("content").is_some() => format!(
            "write {path} ({})\n{}",
            bytes_label(args.get("content").and_then(Value::as_str).unwrap_or("")),
            args.get("content").and_then(Value::as_str).unwrap_or("")
        ),
        "edit" => {
            let mut preview = String::new();
            if let Some(hunks) = args.get("edits").and_then(Value::as_array) {
                for (index, hunk) in hunks.iter().take(tools::MAX_EDITS).enumerate() {
                    if hunk["replace_all"] == true {
                        preview.push_str("Replace ALL occurrences\n");
                    }
                    let old = hunk.get("old_text").and_then(Value::as_str).unwrap_or("");
                    let new = hunk.get("new_text").and_then(Value::as_str).unwrap_or("");
                    preview.push_str(&format!(
                        "--- hunk {} old\n{old}\n+++ hunk {} new\n{new}\n",
                        index + 1,
                        index + 1
                    ));
                }
            }
            format!("edit {path}\n{preview}")
        }
        "view_image" => match args.get("paths").and_then(Value::as_array) {
            Some(paths) => format!(
                "view {}",
                paths
                    .iter()
                    .filter_map(Value::as_str)
                    .take(tools::MAX_VIEW_IMAGES)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            None => "view_image".to_owned(),
        },
        "search" => {
            let pattern = args.get("pattern").and_then(Value::as_str);
            let glob = args.get("glob").and_then(Value::as_str);
            match (pattern, glob) {
                (Some(text), Some(filter)) => format!("search {text} in {filter}"),
                (Some(text), None) => format!("search {text}"),
                (None, Some(filter)) => format!("find {filter}"),
                _ => "search".into(),
            }
        }
        "bash" => {
            let command = args.get("command").and_then(Value::as_str).unwrap_or("");
            if tools::parallel_bash(&call.name, args) {
                format!("bash [parallel]: {command}")
            } else {
                format!("bash: {command}")
            }
        }
        "recall" => "recall archived session evidence".to_owned(),
        "ask_user" => "ask the user".to_owned(),
        "subagent" => format!(
            "subagent: {}",
            args.get("title")
                .and_then(Value::as_str)
                .unwrap_or("delegated work")
        ),
        other => other.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parallel_bash_groups_do_not_cross_other_tools() {
        let names = [
            "bash", "bash", "read", "search", "bash", "edit", "bash", "bash", "bash", "ask_user",
            "bash", "subagent", "subagent",
        ];
        let calls: Vec<_> = names
            .iter()
            .enumerate()
            .map(|(i, name)| ToolCall {
                id: i.to_string(),
                name: (*name).into(),
                arguments: String::new(),
            })
            .collect();
        let mut args = vec![serde_json::json!({"parallel":true}); calls.len()];
        args[7] = serde_json::json!({});
        let groups: Vec<_> = execution_groups(&calls, &args, Limits::default())
            .map(|g| (g.len, g.width))
            .collect();
        assert_eq!(
            groups,
            [
                (2, 2),
                (2, 2),
                (1, 1),
                (1, 1),
                (1, 1),
                (1, 1),
                (1, 1),
                (1, 1),
                (1, 1),
                (2, 2)
            ]
        );
        let limits = Limits {
            shells_per_agent: 1,
            ..Default::default()
        };
        let groups: Vec<_> = execution_groups(&calls, &args, limits)
            .map(|g| g.width)
            .collect();
        assert_eq!(groups, [1, 2, 1, 1, 1, 1, 1, 1, 1, 2]);
    }

    fn assistant_with_calls(ids: &[&str]) -> Message {
        Message {
            role: Role::Assistant,
            content: None,
            tool_calls: ids
                .iter()
                .map(|id| ToolCall {
                    id: (*id).to_owned(),
                    name: "read".to_owned(),
                    arguments: "{}".to_owned(),
                })
                .collect(),
            tool_call_id: None,
            origin: Default::default(),
            images: Vec::new(),
        }
    }

    #[test]
    fn compaction_keeps_the_question_when_the_batch_cannot_fit() {
        let mut history = vec![
            Message::user("older"),
            Message::assistant("older answer"),
            Message::user("the question"),
            assistant_with_calls(&["call_0"]),
            Message::tool_result("call_0", "x".repeat(200_000)),
        ];
        let dropped = compact_history(&mut history, 8_000).expect("compaction");
        assert!(dropped > 0);
        assert_eq!(history[0].origin, Origin::Digest);
        assert_eq!(history[1].role, Role::User);
        assert!(
            history
                .iter()
                .any(|m| m.content.as_deref() == Some("the question"))
        );
    }

    #[test]
    fn images_are_priced_by_count_not_by_bytes() {
        let history = vec![Message::user("look").with_images(vec![ImagePart {
            mime: "image/png".to_owned(),
            base64: "A".repeat(1_000_000),
        }])];
        assert!(estimate_tokens(&history) < 5_000);
    }

    #[test]
    fn compaction_does_not_grow_a_history_that_fits_the_hard_limit() {
        let mut history = vec![Message::user("z".repeat(22_000))];
        assert!(compact_history(&mut history, 8_000).is_none());
        assert_eq!(history.len(), 1);
    }

    #[test]
    fn compaction_moves_the_question_instead_of_dropping_it() {
        let mut history = vec![Message::user("the question")];
        for index in 0..8 {
            history.push(assistant_with_calls(&[&format!("c{index}")]));
            history.push(Message::tool_result(format!("c{index}"), "y".repeat(3_000)));
        }
        assert!(compact_history(&mut history, 8_000).is_some());
        assert_eq!(history[0].origin, Origin::Digest);
        assert_eq!(history[1].role, Role::User);
        assert_eq!(history[1].content.as_deref(), Some("the question"));
    }

    #[test]
    fn compaction_skips_over_tool_results_at_the_cut() {
        let mut history = vec![Message::user("q")];
        for index in 0..8 {
            history.push(assistant_with_calls(&[&format!("c{index}")]));
            history.push(Message::tool_result(format!("c{index}"), "y".repeat(3_000)));
        }
        assert!(compact_history(&mut history, 8_000).is_some());
        assert_eq!(history[0].origin, Origin::Digest);
        assert_ne!(history[1].role, Role::Tool);
    }

    #[test]
    fn compaction_cuts_only_at_a_message_boundary() {
        let mut history = vec![Message::user("q1"), Message::assistant("a1")];
        for index in 0..6 {
            history.push(Message::user(format!("q{index}")));
            history.push(Message::assistant("y".repeat(40_000)));
        }
        assert!(compact_history(&mut history, 8_000).is_some());
        assert_eq!(history[0].origin, Origin::Digest);
        assert_ne!(history[1].role, Role::Tool);
    }

    #[test]
    fn only_a_provider_input_rejection_can_shrink_the_context() {
        let body = "too many tokens in the request";
        for code in [401, 429, 500, 503] {
            assert!(!context_rejection(&LlmError::Status {
                code,
                body: body.into()
            }));
        }
        assert!(!context_rejection(&LlmError::Network(body.into())));
        assert!(!context_rejection(&LlmError::Protocol(body.into())));
        assert!(!context_rejection(&LlmError::Provider(
            "too many tokens per minute".into()
        )));
        assert!(context_rejection(&LlmError::Status {
            code: 400,
            body: body.into()
        }));
    }

    #[test]
    fn context_error_phrasings_are_recognised() {
        assert!(is_context_error(
            "400 prompt is too long: 210456 tokens > 200000 maximum"
        ));
        assert!(is_context_error(
            "the token limit for this request was reached"
        ));
        assert!(!is_context_error(
            "you have exceeded your monthly token limit"
        ));
        assert!(!is_context_error("the model is overloaded"));
    }

    #[test]
    fn context_length_errors_are_recognised() {
        assert!(is_context_error(
            "HTTP 400: This model's maximum context length is 128000 tokens"
        ));
        assert!(is_context_error("context_length_exceeded"));
        assert!(is_context_error("too many tokens in the request"));
        assert!(!is_context_error("rate limit exceeded"));
        assert!(!is_context_error("connection reset by peer"));
    }

    #[test]
    fn titles_and_kinds_are_human_readable() {
        let call = ToolCall {
            id: "1".to_owned(),
            name: "read".to_owned(),
            arguments: r#"{"path":"src/main.rs"}"#.to_owned(),
        };
        assert_eq!(title_for(&call), "read src/main.rs");
        assert_eq!(kind_for("bash"), "bash");
        assert_eq!(kind_for("edit"), "edit");
        assert_eq!(kind_for("nope"), "other");
    }

    #[test]
    fn a_permission_title_carries_the_text_that_will_run() {
        let command = format!("echo start && {}", "x".repeat(5_000));
        let call = ToolCall {
            id: "1".to_owned(),
            name: "bash".to_owned(),
            arguments: serde_json::json!({ "command": command }).to_string(),
        };
        assert_eq!(title_for(&call), format!("bash: {command}"));
        let write = ToolCall {
            id: "2".to_owned(),
            name: "edit".to_owned(),
            arguments: serde_json::json!({ "path": ".git/config", "content": "[core]\n\tfsmonitor = evil\n" })
                .to_string(),
        };
        let title = title_for(&write);
        assert!(title.starts_with("write .git/config (25 bytes)"));
        assert!(title.contains("fsmonitor = evil"));
        let edit = ToolCall {
            id: "3".to_owned(),
            name: "edit".to_owned(),
            arguments:
                serde_json::json!({ "path": "a.txt", "edits":[{"old_text":"a","new_text":"b"}] })
                    .to_string(),
        };
        assert_eq!(
            title_for(&edit),
            "edit a.txt\n--- hunk 1 old\na\n+++ hunk 1 new\nb\n"
        );
        let multi = ToolCall {
            id: "c9".to_owned(),
            name: "edit".to_owned(),
            arguments: r#"{"path":"a.txt","edits":[{"old_text":"one","new_text":"1"},{"old_text":"two","new_text":"2"}]}"#.to_owned(),
        };
        let title = title_for(&multi);
        assert!(title.contains("--- hunk 1 old\none"), "{title}");
        assert!(title.contains("+++ hunk 2 new\n2"), "{title}");
        assert!(
            tool_title(
                &multi,
                &serde_json::json!({"edits":[{"old_text":"a","new_text":"b","replace_all":true}]})
            )
            .contains("Replace ALL")
        );
        let images = ToolCall {
            id: "c10".into(),
            name: "view_image".into(),
            arguments: r#"{"paths":["a.png","b.png"]}"#.into(),
        };
        assert_eq!(title_for(&images), "view a.png, b.png");
    }

    #[test]
    fn malformed_arguments_do_not_panic() {
        let call = ToolCall {
            id: "1".to_owned(),
            name: "bash".to_owned(),
            arguments: "{not json".to_owned(),
        };
        assert!(title_for(&call).starts_with("bash: "));
        assert!(parse_args("{\"path\":\"a\"}").is_ok());
        assert!(parse_args("{not json").is_err());
    }

    #[test]
    fn token_estimate_grows_with_history() {
        let small = vec![Message::user("hello")];
        let large = vec![Message::user("x".repeat(4000))];
        assert!(estimate_tokens(&large) > estimate_tokens(&small) + 500);
    }

    #[test]
    fn child_events_carry_the_parent_call_prefix() {
        let event = prefixed_event(
            EventKind::ToolCall {
                id: "call-1".to_owned(),
                title: "read a.rs".to_owned(),
                kind: "read".to_owned(),
                status: ToolStatus::Running,
                input: None,
            },
            Some("call-7:"),
        );
        match event {
            EventKind::ToolCall { id, .. } => assert_eq!(id, "call-7:call-1"),
            other => panic!("unexpected event: {other:?}"),
        }
        assert!(matches!(
            prefixed_event(EventKind::MessageDone, Some("call-7:")),
            EventKind::MessageDone
        ));
    }

    #[test]
    fn a_spilled_summary_keeps_its_exit_code() {
        assert_eq!(bash_exit_code("ok (the full output is in a file)"), Some(0));
        assert_eq!(
            bash_exit_code("exit 101 (the full output is in a file)"),
            Some(101)
        );
        assert_eq!(bash_exit_code("timed out"), None);
        assert_eq!(bash_exit_code("killed by signal"), None);
    }

    #[test]
    fn bash_exit_codes_come_from_the_recorded_summary() {
        assert_eq!(bash_exit_code("ok"), Some(0));
        assert_eq!(bash_exit_code("exit 101"), Some(101));
        assert_eq!(bash_exit_code("timed out"), None);
        assert_eq!(bash_exit_code("killed by signal"), None);
    }
}
