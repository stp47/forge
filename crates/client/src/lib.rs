mod attach;
mod auth;
mod files;
mod locale;
mod pacing;
mod render;
mod reports;
mod sse;
mod timeline;

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;

use forge_protocol::{
    AccessPolicy, BootstrapResponse, CommandResult, EventEnvelope, EventKind, HistoryPage,
    PermissionChoice, ProjectInfo, PromptAccepted, SessionSummary, SlashCommandInfo, ToolStatus,
    TurnPhase,
};
use serde::de::DeserializeOwned;
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::{JsFuture, spawn_local};
use web_sys::{
    AbortController, Document, Element, Headers, HtmlButtonElement, HtmlInputElement,
    HtmlTextAreaElement, ReadableStreamDefaultReader, Request, RequestCredentials, RequestInit,
    Response, Text,
};

use crate::attach::{DOC_OPEN, split_documents};
use crate::sse::Sse;

const LS_SESSION: &str = "forge.session";

const TOOL_TEXT_MAX: usize = 256 * 1024;

const THOUGHT_MAX: usize = 256 * 1024;

const DOUBLE_TAP_MS: f64 = 400.0;
const TOGGLE_DEDUPE_MS: f64 = 300.0;
const REMOVE_SETTLE_MS: i32 = 220;

const INPUT_MAX_LINES: f64 = 3.0;
const INPUT_LINE_RATIO: f64 = 1.4;
const INPUT_FONT_FALLBACK: f64 = 16.0;

thread_local! {
    static APP: RefCell<Option<Rc<RefCell<App>>>> = const { RefCell::new(None) };
    static COPY_CB: RefCell<Option<Closure<dyn FnMut()>>> = const { RefCell::new(None) };
}

#[wasm_bindgen]
pub fn start(initial: Option<js_sys::Promise>, waiting: bool, http1: bool) -> Result<(), JsValue> {
    let window = web_sys::window().ok_or("no window")?;
    let doc = window.document().ok_or("no document")?;
    locale::init(
        doc.document_element()
            .is_some_and(|root| root.get_attribute("lang").as_deref() == Some("ru")),
    );
    let app = Rc::new(RefCell::new(App::new(&doc, http1)?));
    APP.with(|cell| *cell.borrow_mut() = Some(app.clone()));
    COPY_CB.with(|c| {
        *c.borrow_mut() = Some(Closure::wrap(
            Box::new(render::clear_copy_ok) as Box<dyn FnMut()>
        ));
    });
    install_handlers(&app)?;
    let Some(initial) = initial else {
        show_login(&app);
        return Ok(());
    };
    spawn_local(async move {
        let history = if waiting && !app.borrow().doc.hidden() {
            local_get(LS_SESSION)
                .filter(|id| valid_session_id(id))
                .and_then(|id| StreamRequest::start(history_url(&id)).ok())
        } else {
            None
        };
        let _ = boot(app, Some(initial), history).await;
    });
    Ok(())
}

struct App {
    http1: bool,
    doc: Document,
    messages: Element,
    timeline: timeline::Timeline,
    reconnecting: bool,
    input: HtmlTextAreaElement,
    send: HtmlButtonElement,
    send_arm: Cell<Option<(bool, f64)>>,
    phase_live: Element,
    tb_left: Element,
    project_name: Element,
    session_title: Element,
    drawer_button: HtmlButtonElement,
    usage_el: Element,
    perm_bar: Element,
    perm_title: Element,
    perm_opts: Element,
    drafts: RefCell<HashMap<String, (String, Vec<attach::Attach>)>>,
    pending_drafts: HashMap<String, u64>,
    palette: Element,
    drawer: Element,
    drawer_epoch: Cell<u64>,
    files: RefCell<files::Browser>,
    scrim: Element,
    projects_box: Element,
    sessions_box: Element,
    attach_row: Element,
    app_root: Element,
    login: Element,
    login_err: Element,
    boot_hint: Element,
    token_input: HtmlInputElement,
    version: Element,
    commands: Vec<SlashCommandInfo>,
    current: Option<SessionSummary>,
    turn: Option<Rc<RefCell<render::Turn>>>,
    thought: Option<Rc<RefCell<Thought>>>,

    tools: HashMap<String, ToolText>,
    usage: Option<(u32, u32)>,
    uploads: attach::Uploads,
    phase: TurnPhase,
    last_seq: u64,
    instance: Option<String>,
    history_before: Option<u64>,
    loading_history: bool,
    trim_point: Option<(Element, u64)>,
    last_details: Option<(Element, f64)>,
    storage_failed: bool,
    generation: u64,
    stream_epoch: u64,
    request_id: Option<String>,
    accepted_seq: u64,
    abort: Option<AbortController>,
    pending_perm: Option<String>,
    perm_queue: RefCell<VecDeque<QueuedPerm>>,

    sending: Option<u64>,
    saving_model: bool,
    send_abort: Option<AbortController>,
    send_cancel: Option<u64>,
    cancel_seq: Option<u64>,
    login_pending: bool,
    auth_epoch: u64,

    upload_queue: VecDeque<web_sys::File>,
    last_removal: Cell<(usize, f64)>,
    prompt_limits: forge_protocol::PromptLimits,
    upload_abort: Option<AbortController>,
    deleting: HashSet<String>,
    creating: Cell<bool>,

    projects: RefCell<Vec<ProjectInfo>>,
    sessions: RefCell<Vec<SessionSummary>>,
    lists_sig: Cell<Option<u64>>,
    lists_epoch: Cell<u64>,
    expanded: RefCell<Option<String>>,
    restore: RefCell<HashMap<String, PendingRestore>>,
    project_cbs: RefCell<Vec<EventCb>>,
    session_cbs: RefCell<Vec<Closure<dyn FnMut()>>>,
    del_cbs: RefCell<Vec<EventCb>>,

    palette_cbs: RefCell<Vec<Closure<dyn FnMut()>>>,
    perm_cbs: RefCell<Vec<Closure<dyn FnMut()>>>,
}

struct PendingRestore {
    target: u64,
    states: Vec<bool>,
}

fn restore_plan(count: usize, saved: &[bool]) -> Option<&[bool]> {
    (count == saved.len()).then_some(saved)
}

fn collapsible(root: &Element) -> Vec<Element> {
    let Ok(list) = root.query_selector_all("details, pre.clamped, .msg.user.clamped") else {
        return Vec::new();
    };
    (0..list.length())
        .filter_map(|i| list.item(i))
        .filter_map(|n| n.dyn_into::<Element>().ok())
        .collect()
}

fn node_open(node: &Element) -> bool {
    if node.tag_name() == "DETAILS" {
        node.has_attribute("open")
    } else {
        node.class_list().contains("expanded")
    }
}

fn set_node_open(node: &Element, open: bool) {
    if node.tag_name() == "DETAILS" {
        if open {
            let _ = node.set_attribute("open", "");
        } else {
            let _ = node.remove_attribute("open");
        }
        return;
    }
    let _ = node.class_list().toggle_with_force("expanded", open);
    let _ = node.set_attribute("aria-expanded", if open { "true" } else { "false" });
}

fn snapshot_states(root: &Element) -> Vec<bool> {
    collapsible(root).iter().map(node_open).collect()
}

fn apply_states(root: &Element, saved: &[bool]) {
    let nodes = collapsible(root);
    let Some(states) = restore_plan(nodes.len(), saved) else {
        return;
    };
    for (node, open) in nodes.iter().zip(states) {
        if node_open(node) != *open {
            set_node_open(node, *open);
        }
    }
}

fn stash_states(a: &mut App, session: &str) {
    let states = snapshot_states(&a.messages);
    let mut map = a.restore.borrow_mut();
    if states.is_empty() {
        map.remove(session);
    } else {
        let target = a.last_seq;
        map.insert(session.to_owned(), PendingRestore { target, states });
    }
}

fn restore_if_due(app: &Rc<RefCell<App>>) {
    let a = app.borrow();
    let Some(current) = &a.current else {
        return;
    };
    let id = &current.id;
    let due = a
        .restore
        .borrow()
        .get(id)
        .is_some_and(|p| a.last_seq >= p.target);
    if !due {
        return;
    }
    if let Some(p) = a.restore.borrow_mut().remove(id) {
        apply_states(&a.messages, &p.states);
    }
}

impl App {
    fn new(doc: &Document, http1: bool) -> Result<Self, JsValue> {
        let q = |id: &str| -> Result<Element, JsValue> {
            doc.get_element_by_id(id)
                .ok_or_else(|| JsValue::from_str(&format!("missing #{id}")))
        };
        Ok(Self {
            messages: q("transcript")?,
            timeline: timeline::Timeline::new(q("messages")?, q("jump")?),
            reconnecting: false,
            input: q("input")?.unchecked_into::<HtmlTextAreaElement>(),
            send: q("send-btn")?.unchecked_into::<HtmlButtonElement>(),
            send_arm: Cell::new(None),
            phase_live: q("phase-status")?,
            tb_left: q("tb-left")?,
            project_name: q("project-name")?,
            session_title: q("session-title")?,
            drawer_button: q("drawer-btn")?.unchecked_into::<HtmlButtonElement>(),
            usage_el: q("usage")?,
            perm_bar: q("perm-bar")?,
            perm_title: q("perm-title")?,
            perm_opts: q("perm-opts")?,
            drafts: RefCell::new(HashMap::new()),
            pending_drafts: HashMap::new(),
            palette: q("slash-palette")?,
            drawer: q("drawer")?,
            drawer_epoch: Cell::new(0),
            files: RefCell::default(),
            scrim: q("scrim")?,
            projects_box: q("projects")?,
            sessions_box: q("sessions")?,
            attach_row: q("attach-row")?,
            app_root: q("app")?,
            login: q("login")?,
            login_err: q("login-err")?,
            boot_hint: q("boot-hint")?,
            token_input: q("token")?.unchecked_into::<HtmlInputElement>(),
            version: q("version")?,
            http1,
            doc: doc.clone(),
            commands: Vec::new(),
            current: None,
            turn: None,
            thought: None,
            tools: HashMap::new(),
            usage: None,
            uploads: Rc::new(RefCell::new(Vec::new())),
            phase: TurnPhase::Idle,
            last_seq: 0,
            instance: None,
            history_before: None,
            loading_history: false,
            trim_point: None,
            last_details: None,
            storage_failed: false,
            generation: 0,
            stream_epoch: 0,
            request_id: None,
            accepted_seq: 0,
            abort: None,
            pending_perm: None,
            perm_queue: RefCell::new(VecDeque::new()),
            sending: None,
            saving_model: false,
            send_abort: None,
            send_cancel: None,
            cancel_seq: None,
            login_pending: false,
            auth_epoch: 0,
            upload_queue: VecDeque::new(),
            last_removal: Cell::new((usize::MAX, 0.0)),
            prompt_limits: Default::default(),
            upload_abort: None,
            deleting: HashSet::new(),
            creating: Cell::new(false),
            projects: RefCell::new(Vec::new()),
            sessions: RefCell::new(Vec::new()),
            lists_sig: Cell::new(None),
            lists_epoch: Cell::new(0),
            expanded: RefCell::new(None),
            restore: RefCell::new(HashMap::new()),
            project_cbs: RefCell::new(Vec::new()),
            session_cbs: RefCell::new(Vec::new()),
            del_cbs: RefCell::new(Vec::new()),
            palette_cbs: RefCell::new(Vec::new()),
            perm_cbs: RefCell::new(Vec::new()),
        })
    }

    fn busy(&self) -> bool {
        !matches!(self.phase, TurnPhase::Idle)
    }

    fn confirm_send(&self, keyboard: bool) -> bool {
        let now = js_sys::Date::now();
        if let Some((previous, time)) = self.send_arm.take()
            && previous == keyboard
            && (0.0..=DOUBLE_TAP_MS).contains(&(now - time))
        {
            return true;
        }
        self.send_arm.set(Some((keyboard, now)));
        false
    }

    fn set_phase(&mut self, phase: TurnPhase) {
        let busy = self.busy();
        self.phase = phase;
        if self.busy() != busy {
            self.send_arm.set(None);
            self.cancel_seq = None;
            if !self.palette.has_attribute("hidden")
                || (busy && self.doc.active_element().as_ref() == Some(self.input.as_ref()))
            {
                update_palette(self);
            }
        }
    }
}

type EventCb = Closure<dyn FnMut(web_sys::Event)>;

fn app_rc() -> Rc<RefCell<App>> {
    APP.with(|a| a.borrow().clone().expect("app not installed"))
}

fn win() -> web_sys::Window {
    thread_local! {
        static WINDOW: web_sys::Window = web_sys::window().unwrap();
    }
    WINDOW.with(Clone::clone)
}

fn el(doc: &Document, tag: &str, class: &str) -> Result<Element, JsValue> {
    let e = doc.create_element(tag)?;
    if !class.is_empty() {
        e.set_class_name(class);
    }
    Ok(e)
}

fn show(e: &Element, visible: bool) {
    if visible {
        let _ = e.remove_attribute("hidden");
    } else {
        let _ = e.set_attribute("hidden", "");
    }
}

fn focus(e: &Element) {
    if let Some(h) = e.dyn_ref::<web_sys::HtmlElement>() {
        let _ = h.focus();
    }
}

fn set_drawer(app: &Rc<RefCell<App>>, open: bool) {
    change_drawer(&app.borrow(), open, false);
}

fn change_drawer(a: &App, open: bool, files: bool) {
    if a.drawer.has_attribute("hidden") != open {
        return;
    }
    a.drawer_epoch.set(a.drawer_epoch.get() + 1);
    a.send_arm.set(None);
    let file_mode = if open { files } else { a.files.borrow().active };
    let trigger = if file_mode {
        "files-btn"
    } else if a.current.is_some() {
        "drawer-btn"
    } else {
        "open-projects"
    };
    let owner = if open {
        a.doc.get_element_by_id(trigger)
    } else {
        a.app_root
            .query_selector("[aria-controls=drawer][aria-expanded=true]")
            .ok()
            .flatten()
    };
    if let Some(button) = owner {
        button
            .set_attribute("aria-expanded", if open { "true" } else { "false" })
            .ok();
    }
    if open {
        show(
            &a.doc.get_element_by_id("projects-panel").unwrap(),
            !file_mode,
        );
        show(&a.doc.get_element_by_id("files-panel").unwrap(), file_mode);
        a.drawer
            .set_attribute(
                "aria-labelledby",
                if file_mode {
                    "files-title"
                } else {
                    "drawer-title"
                },
            )
            .ok();
        if file_mode {
            files::start(a);
        } else {
            let reset = a.expanded.borrow_mut().take().is_some();
            if reset {
                render_lists(a);
            }
        }
        a.app_root.set_attribute("inert", "").ok();
        a.drawer.remove_attribute("inert").ok();
        if let Some(error) = a.doc.get_element_by_id("drawer-error") {
            error.set_text_content(None);
        }
    } else {
        if file_mode {
            files::close(a);
        }
        a.app_root.remove_attribute("inert").ok();
        a.drawer.set_attribute("inert", "").ok();
    }
    show(&a.drawer, open);
    show(&a.scrim, open);
    if open {
        focus(&a.drawer);
    } else if let Some(button) = a.doc.get_element_by_id(trigger) {
        focus(&button);
    }
}

fn toggle_expanded(msg: &Element) {
    let expanded = msg.class_list().toggle("expanded").unwrap_or(false);
    let _ = msg.set_attribute("aria-expanded", if expanded { "true" } else { "false" });
}

fn toggle_details(details: &Element) {
    set_node_open(details, !node_open(details));
}

fn toggle_code(app: &Rc<RefCell<App>>, pre: &Element) {
    set_node_open(pre, !node_open(pre));
    if let Some(idx) = pre
        .get_attribute("data-i")
        .and_then(|v| v.parse::<usize>().ok())
    {
        let a = app.borrow();
        if let Some(t) = &a.turn
            && render::owns(t, pre)
        {
            render::toggle_clamp(t, idx);
        }
    }
}

fn js_str(e: JsValue) -> String {
    e.as_string().unwrap_or_else(|| locale::offline().into())
}

async fn sleep_ms(ms: i32) {
    let promise = js_sys::Promise::new(&mut move |resolve, _reject| {
        let cb = Closure::once_into_js(move || {
            let _ = resolve.call0(&JsValue::NULL);
        });
        let _ = win().set_timeout_with_callback_and_timeout_and_arguments_0(cb.unchecked_ref(), ms);
    });
    let _ = JsFuture::from(promise).await;
}

async fn fetch(
    method: &str,
    url: &str,
    body: Option<String>,
    ctrl: &AbortController,
) -> Result<Response, String> {
    begin_fetch(method, url, body, ctrl)?
        .await
        .map(JsCast::unchecked_into)
        .map_err(js_str)
}

fn begin_fetch(
    method: &str,
    url: &str,
    body: Option<String>,
    ctrl: &AbortController,
) -> Result<JsFuture, String> {
    let headers = Headers::new().map_err(js_str)?;
    if body.is_some() {
        headers
            .set("Content-Type", "application/json")
            .map_err(js_str)?;
    }
    let init = RequestInit::new();
    init.set_method(method);
    init.set_cache(web_sys::RequestCache::NoStore);
    init.set_headers(headers.as_ref());
    init.set_credentials(RequestCredentials::SameOrigin);
    if let Some(b) = body {
        init.set_body(&JsValue::from_str(&b));
    }
    init.set_signal(Some(&ctrl.signal()));
    let req = Request::new_with_str_and_init(url, &init).map_err(js_str)?;
    Ok(JsFuture::from(win().fetch_with_request(&req)))
}

fn char_head(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

async fn json<T: DeserializeOwned>(resp: Response) -> Result<T, String> {
    let buffer = JsFuture::from(resp.array_buffer().map_err(js_str)?)
        .await
        .map_err(js_str)?;
    decode_json(&buffer)
}

fn decode_json<T: DeserializeOwned>(buffer: &JsValue) -> Result<T, String> {
    let bytes = js_sys::Uint8Array::new(buffer).to_vec();
    serde_json::from_slice(&bytes).map_err(|e| {
        let head = String::from_utf8_lossy(&bytes[..bytes.len().min(800)]);
        format!("{e}: {}", char_head(&head, 200))
    })
}

struct RequestTimer {
    ctrl: AbortController,
    handle: i32,
    _callback: Closure<dyn FnMut()>,
}

impl RequestTimer {
    fn start(ms: i32, progress: Option<Rc<Cell<bool>>>) -> Result<Self, String> {
        let ctrl = AbortController::new().map_err(js_str)?;
        let target = ctrl.clone();
        let callback = Closure::<dyn FnMut()>::new(move || {
            if !progress.as_ref().is_some_and(|pulse| pulse.replace(false)) {
                target.abort();
            }
        });
        let handle = win()
            .set_interval_with_callback_and_timeout_and_arguments_0(
                callback.as_ref().unchecked_ref(),
                ms,
            )
            .map_err(js_str)?;
        Ok(Self {
            ctrl,
            handle,
            _callback: callback,
        })
    }
}

impl Drop for RequestTimer {
    fn drop(&mut self) {
        win().clear_interval_with_handle(self.handle);
    }
}

fn abort_after(ms: i32) -> Result<RequestTimer, String> {
    RequestTimer::start(ms, None)
}

async fn get_json_with_timeout<T: DeserializeOwned>(url: &str, ms: i32) -> Result<T, String> {
    let timer = abort_after(ms)?;
    let resp = fetch("GET", url, None, &timer.ctrl).await?;
    read_json_response(resp).await
}

async fn read_json_response<T: DeserializeOwned>(resp: Response) -> Result<T, String> {
    if !resp.ok() {
        return Err(format!("HTTP {}", resp.status()));
    }
    json(resp).await
}

async fn post_json<T: DeserializeOwned>(url: &str, body: String) -> Result<T, PostError> {
    post_json_with_timeout(url, body, 15_000).await
}

async fn fetch_action(method: &str, url: &str, body: Option<String>) -> Result<(), PostError> {
    let timer = abort_after(15_000).map_err(PostError::net)?;
    let resp = fetch(method, url, body, &timer.ctrl)
        .await
        .map_err(PostError::net)?;
    if !resp.ok() {
        return Err(PostError {
            status: Some(resp.status()),
            text: error_text(resp).await,
        });
    }
    Ok(())
}

struct PostError {
    status: Option<u16>,
    text: String,
}

impl PostError {
    fn net(text: String) -> Self {
        Self { status: None, text }
    }
}

async fn post_json_with_timeout<T: DeserializeOwned>(
    url: &str,
    body: String,
    ms: i32,
) -> Result<T, PostError> {
    let timer = abort_after(ms).map_err(PostError::net)?;
    let resp = fetch("POST", url, Some(body), &timer.ctrl)
        .await
        .map_err(PostError::net)?;
    let status = resp.status();
    if status >= 400 {
        return Err(PostError {
            status: Some(status),
            text: error_text(resp).await,
        });
    }
    json(resp).await.map_err(PostError::net)
}

async fn error_text(resp: Response) -> String {
    let status = resp.status();
    match json::<forge_protocol::ApiError>(resp).await {
        Ok(err) if !err.error.is_empty() => err.error,
        _ if status == 413 => locale::too_large().to_owned(),
        _ => format!("HTTP {status}"),
    }
}

fn refresh_cbs<C>(slot: &RefCell<Vec<C>>, build: impl FnOnce(&mut Vec<C>)) {
    let mut cbs = slot.borrow_mut();
    cbs.clear();
    build(&mut cbs);
}

fn apply_tool_snapshot(text: &mut String, content: &str) -> Option<usize> {
    let marker = locale::truncated();
    if content.len() > TOOL_TEXT_MAX {
        let prefix = &content[..content.floor_char_boundary(TOOL_TEXT_MAX)];
        if text.strip_suffix(marker) == Some(prefix) {
            return None;
        }
        text.clear();
        text.push_str(prefix);
        text.push_str(marker);
        return Some(0);
    }
    if let Some(delta) = content.strip_prefix(text.as_str()) {
        if delta.is_empty() {
            return None;
        }
        let offset = text.len();
        text.push_str(delta);
        return Some(offset);
    }
    text.clear();
    text.push_str(content);
    Some(0)
}

fn diff_hunk(line: &str) -> bool {
    line.strip_prefix("@@ -")
        .is_some_and(|rest| rest.contains(" @@"))
}

fn diff_marker(line: &str) -> Option<u8> {
    let b = line.as_bytes();
    match b.first() {
        Some(&c @ (b'+' | b'-')) if b.len() > 1 && b[1] != b' ' => Some(c),
        _ => None,
    }
}

fn looks_like_diff(text: &str) -> bool {
    let mut prev = 0u8;
    for line in text.lines() {
        if line.starts_with("diff --git ") || diff_hunk(line) {
            return true;
        }
        if line.starts_with("--- ") || line.starts_with("+++ ") {
            continue;
        }
        match diff_marker(line) {
            Some(marker) => {
                if prev != 0 && prev != marker {
                    return true;
                }
                prev = marker;
            }
            None => prev = 0,
        }
    }
    false
}

fn diff_line_class(line: &str) -> &'static str {
    if diff_hunk(line) {
        return "hunk";
    }
    if line.starts_with("diff --git ") || line.starts_with("--- ") || line.starts_with("+++ ") {
        return "ctx";
    }
    match line.as_bytes().first() {
        Some(b'+') => "add",
        Some(b'-') => "del",
        _ => "ctx",
    }
}

fn diff_runs<'a>(text: &'a str, mut emit: impl FnMut(&'static str, &'a str)) {
    let mut start = 0;
    let mut end = 0;
    let mut class = "";
    for line in text.split_inclusive('\n') {
        let next = diff_line_class(line);
        if next != class || !line.ends_with('\n') {
            if end > start {
                emit(class, &text[start..end]);
            }
            start = end;
            class = next;
        }
        end += line.len();
    }
    if end > start {
        emit(class, &text[start..end]);
    }
}

fn paint_diff(doc: &Document, pre: &Element, text: &str, painted: usize) {
    let mut from = painted;
    if painted == 0 {
        pre.set_text_content(None);
        let _ = pre.class_list().add_1("diff");
        pre.set_attribute("tabindex", "0").ok();
    } else if !text[..painted].ends_with('\n')
        && let Some(open) = pre.last_element_child()
    {
        let start = text[..painted].rfind('\n').map_or(0, |i| i + 1);
        from = text[painted..]
            .find('\n')
            .map_or(text.len(), |i| painted + i + 1);
        open.set_class_name(diff_line_class(&text[start..from]));
        if !render::extend_text(&open, doc, &text[painted..from]) {
            open.set_text_content(Some(&text[start..from]));
        }
    }
    diff_runs(&text[from..], |class, chunk| {
        if let Ok(span) = el(doc, "span", class) {
            span.set_text_content(Some(chunk));
            let _ = pre.append_child(&span);
        }
    });
}

fn drop_send(a: &mut App) {
    a.request_id = None;
    a.accepted_seq = 0;
    a.send_abort = None;
    a.send_cancel = None;
    a.sending = None;
}

const PILL_PROJECT_CHARS: usize = 16;

fn pill_project(project: &str) -> String {
    if project.chars().count() <= PILL_PROJECT_CHARS {
        return project.to_owned();
    }
    project.chars().take(PILL_PROJECT_CHARS).collect()
}

fn menu_access(access: AccessPolicy) -> (&'static str, &'static str) {
    match access {
        AccessPolicy::ReadOnly => ("read_only", locale::menu_read_only()),
        AccessPolicy::Ask => ("ask", locale::menu_ask()),
        AccessPolicy::Auto => ("auto", locale::menu_auto()),
    }
}

fn update_access(a: &App) {
    let Some(session) = &a.current else {
        return;
    };
    let (value, label) = menu_access(session.access);
    if a.drawer_button.get_attribute("data-access").as_deref() != Some(value) {
        a.drawer_button.set_attribute("data-access", value).ok();
        a.drawer_button.set_attribute("aria-label", label).ok();
    }
}

fn usage_line(usage: (u32, u32)) -> String {
    let (prompt, completion) = usage;
    let input = locale::input();
    let output = locale::output();
    match (prompt, completion) {
        (0, 0) => format!("{input} — · {output} —"),
        (0, _) => format!("{input} — · {output} {completion}"),
        _ => format!("{input} {prompt} · {output} {completion}"),
    }
}

fn set_usage(a: &mut App, usage: Option<(u32, u32)>) {
    if a.usage == usage {
        return;
    }
    let line = usage.map(usage_line);
    a.usage = usage;
    a.usage_el.set_text_content(line.as_deref());
    show(&a.usage_el, line.is_some());
}

fn reset_session(a: &mut App) {
    a.send_arm.set(None);
    if a.files.borrow().active {
        change_drawer(a, false, false);
    }
    files::clear(a);
    a.generation += 1;
    stop_stream(a);
    a.upload_queue.clear();
    a.last_removal.set((usize::MAX, 0.0));
    if let Some(ctrl) = a.upload_abort.take() {
        ctrl.abort();
    }
    a.cancel_seq = None;
    render::clear_copy_ok();
    drop_send(a);
    clear_history(a);
    a.current = None;
    a.last_seq = 0;
    a.storage_failed = false;
    a.reconnecting = false;
    a.phase = TurnPhase::Idle;
    a.timeline.restore(0);
    a.input.set_value("");
    a.uploads.borrow_mut().clear();
    a.attach_row.set_inner_html("");
    show(&a.palette, false);
    show(&a.tb_left, false);
    a.project_name.set_text_content(None);
    a.session_title.set_text_content(None);
}

fn forget_session(a: &mut App, id: &str) {
    a.sessions.borrow_mut().retain(|s| s.id != id);
    a.restore.borrow_mut().remove(id);
    a.drafts.borrow_mut().remove(id);
    a.pending_drafts.remove(id);
    if a.current.as_ref().is_some_and(|c| c.id == id) {
        reset_session(a);
        update_controls(a);
    }
}

fn show_login(app: &Rc<RefCell<App>>) {
    set_drawer(app, false);
    let mut a = app.borrow_mut();
    a.auth_epoch += 1;
    a.creating.set(false);
    a.saving_model = false;
    a.login_pending = false;
    a.boot_hint.set_attribute("hidden", "").ok();
    a.login_err.set_text_content(None);
    reset_session(&mut a);
    reset_attach_input(&a.doc);
    if let Some(input) = a
        .doc
        .get_element_by_id("new-project")
        .and_then(|e| e.dyn_into::<HtmlInputElement>().ok())
    {
        input.set_value("");
    }
    if let Some(error) = a.doc.get_element_by_id("drawer-error") {
        error.set_text_content(None);
    }
    a.lists_epoch.set(a.lists_epoch.get() + 1);
    a.drafts.borrow_mut().clear();
    a.pending_drafts.clear();
    a.deleting.clear();
    a.restore.borrow_mut().clear();
    a.projects.borrow_mut().clear();
    a.sessions.borrow_mut().clear();
    a.palette.set_text_content(None);
    a.palette_cbs.borrow_mut().clear();
    a.token_input.set_value("");
    render_lists(&a);
    update_controls(&mut a);
    show(&a.login, true);
    show(&a.app_root, false);
}

struct SendView {
    class: &'static str,
    aria: &'static str,
    disabled: bool,
}

fn send_view(phase: TurnPhase, sending: bool, unavailable: bool) -> SendView {
    if unavailable {
        return SendView {
            class: "cbtn send idle",
            aria: locale::no_session(),
            disabled: true,
        };
    }
    if sending {
        return SendView {
            class: "cbtn send running",
            aria: locale::stop(),
            disabled: false,
        };
    }
    match phase {
        TurnPhase::Idle => SendView {
            class: "cbtn send idle",
            aria: locale::send(),
            disabled: false,
        },
        TurnPhase::Running => SendView {
            class: "cbtn send running",
            aria: locale::stop(),
            disabled: false,
        },
        TurnPhase::WaitingPermission => SendView {
            class: "cbtn send waiting",
            aria: locale::stop(),
            disabled: false,
        },
    }
}

fn update_controls(app: &mut App) {
    if app.sending.is_some_and(|g| g != app.generation) {
        app.sending = None;
    }
    let unavailable = app.current.is_none() || app.storage_failed;
    update_access(app);
    let sending = app.sending == Some(app.generation);
    let phase = composer_phase(app);
    let view =
        if (app.saving_model || app.upload_abort.is_some()) && phase == TurnPhase::Idle && !sending
        {
            SendView {
                class: "cbtn send idle",
                aria: if app.upload_abort.is_some() {
                    locale::loading()
                } else {
                    locale::saving()
                },
                disabled: true,
            }
        } else {
            send_view(phase, sending, unavailable)
        };
    app.send.set_class_name(view.class);
    app.send.set_attribute("aria-label", view.aria).ok();
    if view.disabled {
        app.send.set_attribute("disabled", "").ok();
    } else {
        app.send.remove_attribute("disabled").ok();
    }
    let (state, phase) = if app.current.is_none() {
        ("none", "")
    } else if app.storage_failed {
        ("error", locale::save_failed())
    } else if app.reconnecting {
        ("connecting", locale::reconnecting())
    } else if app.pending_perm.is_some() {
        ("waiting", locale::waiting())
    } else if app.upload_abort.is_some() && !app.busy() {
        ("loading", locale::loading())
    } else if sending {
        ("sending", locale::sending())
    } else {
        match app.phase {
            TurnPhase::Idle => ("idle", ""),
            TurnPhase::Running => ("running", locale::working()),
            TurnPhase::WaitingPermission => ("waiting", locale::waiting()),
        }
    };
    if app.app_root.get_attribute("data-state").as_deref() != Some(state) {
        app.app_root.set_attribute("data-state", state).ok();
        app.phase_live.set_text_content(Some(phase));
    }
}

thread_local! {
    static LOCAL_FALLBACK: RefCell<HashMap<String, String>> =
        RefCell::new(HashMap::new());
}

fn local_get(key: &str) -> Option<String> {
    let stored = win()
        .local_storage()
        .ok()
        .flatten()
        .and_then(|s| s.get_item(key).ok().flatten())
        .filter(|v| !v.is_empty());
    stored.or_else(|| LOCAL_FALLBACK.with(|m| m.borrow().get(key).cloned()))
}

fn local_set(key: &str, value: &str) {
    let saved = win()
        .local_storage()
        .ok()
        .flatten()
        .is_some_and(|s| s.set_item(key, value).is_ok());
    LOCAL_FALLBACK.with(|m| {
        let mut fallback = m.borrow_mut();
        if saved {
            fallback.remove(key);
        } else {
            fallback.insert(key.to_owned(), value.to_owned());
        }
    });
}

fn submission(session: &str, text: &str) -> Result<(String, String), JsValue> {
    let mut hash = 0xcbf29ce484222325;
    mix(&mut hash, text.trim().as_bytes());
    let key = format!("forge.pending.{session}.{hash:016x}");
    if let Some(id) = local_get(&key)
        && id.len() == 32
        && id.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Ok((key, id));
    }
    let mut random = [0u8; 16];
    win()
        .crypto()?
        .get_random_values_with_u8_array(&mut random)?;
    let id = format!("{:032x}", u128::from_be_bytes(random));
    local_set(&key, &id);
    Ok((key, id))
}

fn forget_submission(key: &str, id: &str) {
    if local_get(key).as_deref() != Some(id) {
        return;
    }
    LOCAL_FALLBACK.with(|m| {
        m.borrow_mut().remove(key);
    });
    if let Ok(Some(s)) = win().local_storage() {
        let _ = s.remove_item(key);
    }
}

async fn boot(
    app: Rc<RefCell<App>>,
    initial: Option<js_sys::Promise>,
    history: Option<StreamRequest>,
) -> Result<(), String> {
    let epoch = app.borrow().auth_epoch;
    let waiting = Rc::new(Cell::new(true));
    {
        let app = app.clone();
        let waiting = waiting.clone();
        spawn_local(async move {
            sleep_ms(1_200).await;
            if waiting.get() && app.borrow().auth_epoch == epoch {
                let a = app.borrow();
                a.boot_hint.set_attribute("hidden", "").ok();
                a.token_input.set_value("");
                show(&a.login, true);
                show(&a.app_root, false);
                a.login_err.set_text_content(Some(locale::connecting()));
            }
        });
    }
    let result = if let Some(initial) = initial {
        JsFuture::from(initial)
            .await
            .and_then(JsCast::dyn_into::<js_sys::ArrayBuffer>)
            .map_err(js_str)
            .and_then(|bytes| decode_json::<BootstrapResponse>(&bytes))
    } else {
        get_json_with_timeout("/api/bootstrap", 15_000).await
    };
    waiting.set(false);
    if app.borrow().auth_epoch != epoch {
        return Ok(());
    }
    match result {
        Ok(boot) => {
            let target = local_get(LS_SESSION)
                .and_then(|id| boot.sessions.iter().find(|s| s.id == id))
                .or_else(|| boot.sessions.first())
                .cloned();
            {
                let mut a = app.borrow_mut();
                a.login_err.set_text_content(None);
                a.prompt_limits = boot.prompt_limits;
                a.commands = locale::commands(boot.commands);
                a.version
                    .set_text_content(Some(&format!("forge {}", boot.version)));
                a.projects.replace(boot.projects);
                a.sessions.replace(boot.sessions);
                if target.is_none() {
                    render_lists(&a);
                }
                update_controls(&mut a);
                show(&a.login, false);
                show(&a.app_root, true);
                a.boot_hint.set_attribute("hidden", "").ok();
            }

            if let Some(s) = target {
                select_session(&app, s, history);
            }
            Ok(())
        }
        Err(e) => {
            set_drawer(&app, false);
            let a = app.borrow();
            a.boot_hint.set_attribute("hidden", "").ok();
            show(&a.login, true);
            show(&a.app_root, false);
            if e == "HTTP 401" {
                a.login_err.set_text_content(None);
            } else {
                a.login_err.set_text_content(Some(&locale::unreachable(&e)));
            }
            Err(e)
        }
    }
}

async fn do_login(app: Rc<RefCell<App>>, epoch: u64) {
    let token = app.borrow().token_input.value();
    let body = serde_json::json!({ "token": token.trim() }).to_string();
    let result = fetch_action("POST", "/api/login", Some(body)).await;
    if app.borrow().auth_epoch != epoch {
        return;
    }
    if let Err(e) = result {
        let message = if e.status == Some(401) {
            locale::invalid_token().to_owned()
        } else {
            locale::login_failed(&e.text)
        };
        app.borrow().login_err.set_text_content(Some(&message));
        return;
    }
    {
        let a = app.borrow();
        a.login_err.set_text_content(Some(""));
        a.token_input.set_value("");
    }
    match boot(app.clone(), None, None).await {
        Ok(()) => {}
        Err(e) if e == "HTTP 401" => {
            let a = app.borrow();
            a.login_err.set_text_content(Some(locale::cookie()));
        }
        Err(_) => {}
    }
}

fn mix(h: &mut u64, bytes: &[u8]) {
    for b in bytes {
        *h ^= u64::from(*b);
        *h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    *h = h.wrapping_mul(0x0000_0100_0000_01b3);
}

fn lists_signature(
    projects: &[ProjectInfo],
    sessions: &[SessionSummary],
    current: Option<&str>,
) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for p in projects {
        mix(&mut h, p.name.as_bytes());
        mix(&mut h, &p.sessions.to_le_bytes());
    }
    for s in sessions {
        mix(&mut h, s.id.as_bytes());
        mix(&mut h, s.project.as_bytes());
        mix(&mut h, s.title.as_bytes());
        mix(&mut h, status_class(s).as_bytes());
        mix(&mut h, &s.turns.to_le_bytes());
        mix(&mut h, &s.updated_at.to_le_bytes());
        mix(&mut h, &s.last_seq.to_le_bytes());
        mix(&mut h, &[s.access as u8]);
    }
    mix(&mut h, current.unwrap_or("").as_bytes());
    h
}

fn render_lists(app: &App) {
    app.project_cbs.borrow_mut().clear();
    app.session_cbs.borrow_mut().clear();
    app.del_cbs.borrow_mut().clear();
    let slot = capture_focus(app);
    let projects = app.projects.borrow();
    let sessions = app.sessions.borrow();
    let stale = match app.expanded.borrow().as_deref() {
        Some(name) => !projects.iter().any(|p| p.name == name),
        None => false,
    };
    if stale {
        app.expanded.borrow_mut().take();
    }
    let current = app.current.as_ref().map(|c| c.id.as_str());
    render_projects(app, &projects, &sessions);
    render_sessions(app, &sessions);
    app.lists_sig
        .set(Some(lists_signature(&projects, &sessions, current)));
    if let Some(slot) = slot {
        restore_focus(app, &slot);
    }
}

fn newest_first(a: &SessionSummary, b: &SessionSummary) -> std::cmp::Ordering {
    b.updated_at
        .cmp(&a.updated_at)
        .then_with(|| a.id.cmp(&b.id))
}

fn recent_sessions<'a>(
    all: &'a [SessionSummary],
    current: Option<&str>,
) -> Vec<&'a SessionSummary> {
    let mut selected = None;
    let mut top: Vec<&SessionSummary> = Vec::with_capacity(3);
    for s in all {
        if Some(s.id.as_str()) == current {
            selected.get_or_insert(s);
            continue;
        }
        let pos = top.partition_point(|prev| !newest_first(prev, s).is_gt());
        if pos < 3 {
            if top.len() == 3 {
                top.pop();
            }
            top.insert(pos, s);
        }
    }
    if let Some(row) = selected {
        top.truncate(2);
        top.insert(0, row);
    }
    top
}

fn project_sessions<'a>(all: &'a [SessionSummary], project: &str) -> Vec<&'a SessionSummary> {
    let mut rows: Vec<_> = all.iter().filter(|s| s.project == project).collect();
    rows.sort_unstable_by(|a, b| newest_first(a, b));
    rows
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum DrawerList {
    Projects,
    Sessions,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum RowControl {
    Row,
    Del,
    Btn,
}

#[derive(Clone, PartialEq, Eq, Debug)]
enum FocusKey {
    Project(String),
    Session(String),
}

#[derive(Clone, PartialEq, Eq, Debug)]
struct FocusSlot {
    list: DrawerList,
    key: FocusKey,
    control: RowControl,
    index: usize,
}

fn nearest_row(index: usize, count: usize) -> Option<usize> {
    (count > 0).then(|| index.min(count - 1))
}

fn container_of(app: &App, list: DrawerList) -> &Element {
    match list {
        DrawerList::Projects => &app.projects_box,
        DrawerList::Sessions => &app.sessions_box,
    }
}

fn rows_in(container: &Element) -> Vec<Element> {
    let Ok(list) = container.query_selector_all(".row") else {
        return Vec::new();
    };
    (0..list.length())
        .filter_map(|i| list.item(i))
        .filter_map(|n| n.dyn_into::<Element>().ok())
        .filter(|row| !row.class_list().contains("removing"))
        .collect()
}

fn capture_focus(app: &App) -> Option<FocusSlot> {
    let active = app.doc.active_element()?;
    for list in [DrawerList::Projects, DrawerList::Sessions] {
        let container = container_of(app, list);
        if !container.contains(Some(&active)) {
            continue;
        }
        let row = active.closest(".row").ok().flatten()?;
        let key = match row.get_attribute("data-project") {
            Some(name) => FocusKey::Project(name),
            None => FocusKey::Session(row.get_attribute("data-id")?),
        };
        let control = if active.class_list().contains("row-del") {
            RowControl::Del
        } else if active.class_list().contains("row-btn") {
            RowControl::Btn
        } else {
            RowControl::Row
        };
        let index = rows_in(container)
            .iter()
            .position(|r| r.is_same_node(Some(&row)))?;
        return Some(FocusSlot {
            list,
            key,
            control,
            index,
        });
    }
    None
}

fn focus_control(row: &Element, control: RowControl) -> Element {
    let selector = match control {
        RowControl::Del => ".row-del",
        RowControl::Btn => ".row-btn",
        RowControl::Row => ".row-main",
    };
    row.query_selector(selector)
        .ok()
        .flatten()
        .unwrap_or_else(|| row.clone())
}

fn restore_focus(app: &App, slot: &FocusSlot) {
    let container = container_of(app, slot.list);
    let rows = rows_in(container);
    let hit = rows.iter().find(|row| match &slot.key {
        FocusKey::Project(name) => row.get_attribute("data-project").as_deref() == Some(name),
        FocusKey::Session(id) => row.get_attribute("data-id").as_deref() == Some(id),
    });
    if let Some(row) = hit {
        focus(&focus_control(row, slot.control));
        return;
    }
    match nearest_row(slot.index, rows.len()) {
        Some(i) => focus(&focus_control(&rows[i], RowControl::Row)),
        None => focus(container),
    }
}

fn focus_row(container: &Element, attr: &str, value: &str) {
    if let Ok(Some(row)) = container.query_selector(&format!("[{attr}=\"{value}\"]")) {
        focus(&focus_control(&row, RowControl::Row));
    }
}

fn render_projects(app: &App, projects: &[ProjectInfo], sessions: &[SessionSummary]) {
    app.projects_box.set_inner_html("");
    for p in projects {
        let Ok(row) = el(&app.doc, "div", "row") else {
            return;
        };
        let open = app.expanded.borrow().as_deref() == Some(p.name.as_str());
        row.set_attribute("data-project", &p.name).ok();
        let Ok(main) = el(&app.doc, "button", "row-main") else {
            return;
        };
        main.set_attribute("type", "button").ok();
        main.set_attribute("aria-expanded", if open { "true" } else { "false" })
            .ok();
        let name = el(&app.doc, "span", "row-name").unwrap();
        name.set_text_content(Some(&p.name));
        let count = el(&app.doc, "span", "row-meta").unwrap();
        count.set_text_content(Some(&format!("{}", p.sessions)));
        let new = el(&app.doc, "button", "row-btn").unwrap();
        new.set_attribute("aria-label", &locale::new_session(&p.name))
            .ok();
        new.set_attribute("type", "button").ok();
        let project = p.name.clone();
        let app2 = app_rc();
        let cb = Closure::<dyn FnMut(web_sys::Event)>::new(move |ev: web_sys::Event| {
            ev.stop_propagation();
            if !claim(&app2.borrow().creating) {
                return;
            }
            let project = project.clone();
            let app2 = app2.clone();
            let epoch = app2.borrow().auth_epoch;
            let generation = app2.borrow().generation;
            let drawer_epoch = app2.borrow().drawer_epoch.get();
            spawn_local(async move {
                let body = serde_json::json!({ "project": project }).to_string();
                let posted = post_json::<SessionSummary>("/api/sessions", body).await;
                if app2.borrow().auth_epoch != epoch {
                    return;
                }
                if matches!(&posted, Err(e) if e.status == Some(401)) {
                    return show_login(&app2);
                }
                if posted.is_ok() {
                    refresh_lists(app2.clone()).await;
                    if app2.borrow().auth_epoch != epoch {
                        return;
                    }
                }
                app2.borrow().creating.set(false);
                if app2.borrow().generation != generation
                    || app2.borrow().drawer_epoch.get() != drawer_epoch
                {
                    return;
                }
                match posted {
                    Ok(s) => {
                        set_drawer(&app2, false);
                        select_session(&app2, s, None);
                    }
                    Err(e) => {
                        let a = app2.borrow();
                        drawer_error(&a, &locale::session_failed(&e.text));
                    }
                }
            });
        });
        let _ = new.add_event_listener_with_callback(
            "click",
            cb.as_ref().unchecked_ref::<js_sys::Function>(),
        );
        app.project_cbs.borrow_mut().push(cb);
        {
            let app2 = app_rc();
            let project = p.name.clone();
            let cb = Closure::<dyn FnMut(web_sys::Event)>::new(move |_| {
                let app2 = app2.clone();
                let project = project.clone();
                spawn_local(async move {
                    {
                        let a = app2.borrow();
                        let mut expanded = a.expanded.borrow_mut();
                        *expanded = if expanded.as_deref() == Some(project.as_str()) {
                            None
                        } else {
                            Some(project.clone())
                        };
                    }
                    let a = app2.borrow();
                    render_lists(&a);
                    focus_row(&a.projects_box, "data-project", &project);
                });
            });
            let _ = main.add_event_listener_with_callback(
                "click",
                cb.as_ref().unchecked_ref::<js_sys::Function>(),
            );
            app.project_cbs.borrow_mut().push(cb);
        }
        let _ = main.append_child(&name);
        let _ = main.append_child(&count);
        let _ = row.append_child(&main);
        let _ = row.append_child(&new);
        let _ = app.projects_box.append_child(&row);
        if open {
            let Ok(list) = el(&app.doc, "div", "rows sub") else {
                return;
            };
            for s in project_sessions(sessions, &p.name) {
                let Ok(sub) = session_row(app, s, "row session sub") else {
                    return;
                };
                let _ = list.append_child(&sub);
            }
            let _ = app.projects_box.append_child(&list);
        }
    }
}

fn render_sessions(app: &App, sessions: &[SessionSummary]) {
    app.sessions_box.set_inner_html("");
    let current = app.current.as_ref().map(|c| c.id.clone());
    for s in recent_sessions(sessions, current.as_deref()) {
        let Ok(row) = session_row(app, s, "row session") else {
            return;
        };
        let _ = app.sessions_box.append_child(&row);
    }
}

fn session_row(app: &App, s: &SessionSummary, class: &str) -> Result<Element, JsValue> {
    let row = el(&app.doc, "div", class)?;
    row.set_attribute("data-id", &s.id).ok();
    if app.current.as_ref().is_some_and(|c| c.id == s.id) {
        row.set_attribute("aria-current", "true").ok();
        row.set_class_name(&format!("{class} current"));
    }
    let main = el(&app.doc, "button", "row-main")?;
    main.set_attribute("type", "button").ok();
    main.set_attribute(
        "aria-label",
        &format!("{} · {} · {}", s.title, s.project, status_text(s)),
    )
    .ok();
    let dot = el(&app.doc, "span", &format!("dot {}", status_class(s))).unwrap();
    let mid = el(&app.doc, "span", "row-mid")?;
    let title = el(&app.doc, "span", "row-name").unwrap();
    title.set_text_content(Some(&s.title));
    let meta = el(&app.doc, "span", "row-meta").unwrap();
    meta.set_text_content(Some(&format!("{} · {}", s.project, status_text(s))));
    let _ = mid.append_child(&title);
    let _ = mid.append_child(&meta);
    main.append_child(&dot)?;
    main.append_child(&mid)?;
    row.append_child(&main)?;
    let del = delete_button(app, &s.id)?;
    del.set_attribute("aria-label", &locale::delete_session(&s.title))
        .ok();
    let _ = row.append_child(&del);
    let summary = s.clone();
    let app2 = app_rc();
    let own = row.clone();
    let cb = Closure::<dyn FnMut()>::new(move || {
        if own.class_list().contains("removing") {
            return;
        }
        let app = app2.clone();
        let session = summary.clone();
        spawn_local(async move {
            set_drawer(&app, false);
            select_session(&app, session, None);
        });
    });
    main.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
    app.session_cbs.borrow_mut().push(cb);
    Ok(row)
}

fn delete_button(app: &App, id: &str) -> Result<Element, JsValue> {
    let btn = el(&app.doc, "button", "row-del")?;
    btn.set_attribute("type", "button").ok();
    let arm = Rc::new(Cell::new(0.0f64));
    let session = id.to_owned();
    let own = btn.clone();
    let cb = Closure::<dyn FnMut(web_sys::Event)>::new(move |ev: web_sys::Event| {
        ev.stop_propagation();
        ev.prevent_default();
        if own
            .parent_element()
            .is_some_and(|row| row.class_list().contains("removing"))
        {
            return;
        }
        if !armed(&arm, js_sys::Date::now(), DOUBLE_TAP_MS) {
            return;
        }
        spawn_local(delete_session(app_rc(), session.clone()));
    });
    let _ = btn
        .add_event_listener_with_callback("click", cb.as_ref().unchecked_ref::<js_sys::Function>());
    app.del_cbs.borrow_mut().push(cb);
    Ok(btn)
}

fn status_text(s: &SessionSummary) -> &'static str {
    use forge_protocol::SessionStatus::*;
    match s.status {
        Idle => locale::done(),
        Running => locale::active(),
        WaitingPermission => locale::needs_approval(),
    }
}

fn status_class(s: &SessionSummary) -> &'static str {
    use forge_protocol::SessionStatus::*;
    match s.status {
        Idle => "idle",
        Running => "running",
        WaitingPermission => "waiting",
    }
}

async fn refresh_current(app: &Rc<RefCell<App>>, generation: u64) {
    let stream_epoch = app.borrow().stream_epoch;
    let Some(id) = app.borrow().current.as_ref().map(|s| s.id.clone()) else {
        return;
    };
    #[derive(serde::Deserialize)]
    struct Detail {
        meta: SessionSummary,
    }

    let url = format!("/api/sessions/{id}");
    let result = get_json_with_timeout::<Detail>(&url, 4000).await;
    let mut a = app.borrow_mut();
    if a.generation != generation
        || a.stream_epoch != stream_epoch
        || !a.current.as_ref().is_some_and(|s| s.id == id)
    {
        return;
    }
    let fresh = match result {
        Ok(detail) => detail.meta,
        Err(e) if e == "HTTP 401" => {
            drop(a);
            return show_login(app);
        }
        Err(e) if e == "HTTP 404" => {
            forget_session(&mut a, &id);
            render_lists(&a);
            return;
        }
        Err(_) => return,
    };
    if fresh.last_seq < a.accepted_seq
        || a.current
            .as_ref()
            .is_some_and(|s| fresh.last_seq < s.last_seq)
    {
        return;
    }
    if fresh.last_seq >= a.last_seq {
        a.set_phase(fresh.status);
    }
    if let Some(row) = a.sessions.borrow_mut().iter_mut().find(|row| row.id == id) {
        row.clone_from(&fresh);
    }
    a.session_title.set_text_content(Some(&fresh.title));
    a.current = Some(fresh);
    update_controls(&mut a);
}

async fn refresh_lists(app: Rc<RefCell<App>>) {
    let epoch = app.borrow().lists_epoch.get() + 1;
    app.borrow().lists_epoch.set(epoch);
    let result = get_json_with_timeout::<BootstrapResponse>("/api/bootstrap", 4000).await;
    if app.borrow().lists_epoch.get() != epoch {
        return;
    }
    match result {
        Ok(boot) => {
            let mut a = app.borrow_mut();
            a.prompt_limits = boot.prompt_limits;
            let current = a.current.as_ref().map(|c| c.id.as_str());
            let changed =
                a.lists_sig.get() != Some(lists_signature(&boot.projects, &boot.sessions, current));
            a.projects.replace(boot.projects);
            a.sessions.replace(boot.sessions);
            if changed {
                render_lists(&a);
            }
        }
        Err(e) if e == "HTTP 401" => show_login(&app),
        Err(e) => {
            let a = app.borrow();
            drawer_error(&a, &locale::refresh_failed(&e));
        }
    }
}

fn reduced_motion() -> bool {
    win()
        .match_media("(prefers-reduced-motion: reduce)")
        .ok()
        .flatten()
        .is_some_and(|media| media.matches())
}

async fn delete_session(app: Rc<RefCell<App>>, id: String) {
    if !app.borrow_mut().deleting.insert(id.clone()) {
        return;
    }
    let url = format!("/api/sessions/{id}");
    let epoch = app.borrow().auth_epoch;
    let result = fetch_action("DELETE", &url, None).await;
    if app.borrow().auth_epoch != epoch {
        return;
    }
    if let Err(e) = result
        && e.status != Some(404)
    {
        app.borrow_mut().deleting.remove(&id);
        if e.status == Some(401) {
            return show_login(&app);
        }
        let text = e.text;
        let a = app.borrow();
        if e.status == Some(409) {
            let hint = if text.trim().is_empty() {
                locale::busy().to_owned()
            } else {
                text.trim().to_owned()
            };
            drawer_error(&a, &locale::cannot_delete(&hint));
        } else {
            drawer_error(&a, &locale::delete_failed(&text));
        }
        return;
    }
    let rows = {
        let mut a = app.borrow_mut();
        let slot = capture_focus(&a);
        let rows: Vec<_> = rows_in(&a.drawer)
            .into_iter()
            .filter(|row| row.get_attribute("data-id").as_deref() == Some(id.as_str()))
            .collect();
        for row in &rows {
            row.set_attribute("inert", "").ok();
            row.class_list().add_1("removing").ok();
        }
        forget_session(&mut a, &id);
        if let Some(slot) = &slot {
            restore_focus(&a, slot);
        }
        rows
    };
    if !rows.is_empty() && !reduced_motion() {
        sleep_ms(REMOVE_SETTLE_MS).await;
    }
    for row in rows {
        row.remove();
    }
    if app.borrow().auth_epoch == epoch {
        refresh_lists(app.clone()).await;
        if app.borrow().auth_epoch == epoch {
            app.borrow_mut().deleting.remove(&id);
        }
    }
}

fn select_session(app: &Rc<RefCell<App>>, s: SessionSummary, history: Option<StreamRequest>) {
    let same = app.borrow().current.as_ref().is_some_and(|c| c.id == s.id);
    if same {
        set_drawer(app, false);
        return;
    }
    {
        let mut a = app.borrow_mut();
        if let Some(old) = a.current.as_ref().map(|c| c.id.clone()) {
            stash_states(&mut a, &old);
            let text = a.input.value();
            let docs = a.uploads.take();
            if text.trim().is_empty() && docs.is_empty() {
                a.drafts.borrow_mut().remove(&old);
            } else {
                a.drafts.borrow_mut().insert(old, (text, docs));
            }
        }
        reset_session(&mut a);
        a.phase = s.status;
        a.current = Some(s.clone());
        if let Some((draft, docs)) = a.drafts.borrow_mut().remove(&s.id) {
            a.input.set_value(&draft);
            if !docs.is_empty() {
                attach::render_attach_row(&a.attach_row, &docs);
                a.uploads.replace(docs);
            }
        }
        if let Some(p) = a.restore.borrow_mut().get_mut(&s.id) {
            p.target = s.last_seq;
        }
        a.project_name
            .set_text_content(Some(&pill_project(&s.project)));
        a.session_title.set_text_content(Some(&s.title));
        a.tb_left.remove_attribute("hidden").ok();
        update_controls(&mut a);
        fit_input(&a.input);
        local_set(LS_SESSION, &s.id);
    }
    {
        let a = app.borrow();
        render_lists(&a);
    }
    reconnect_now(app, history);
}

fn older_button(a: &App) -> Option<Element> {
    a.messages
        .first_element_child()
        .filter(|node| node.class_list().contains("older-history"))
}

fn history_button(a: &App) {
    let existing = older_button(a);
    if a.history_before.is_none() {
        if let Some(button) = existing {
            button.remove();
        }
        return;
    }
    let button = if let Some(button) = existing {
        button
    } else {
        let Ok(button) = el(&a.doc, "button", "older-history") else {
            return;
        };
        let _ = a
            .messages
            .insert_before(&button, a.messages.first_child().as_ref());
        button
    };
    button.set_text_content(Some(if a.loading_history {
        locale::loading()
    } else {
        locale::earlier()
    }));
}

fn install_history(app: &Rc<RefCell<App>>, page: HistoryPage) -> Result<(), JsValue> {
    let previous_top = {
        let mut a = app.borrow_mut();
        let top = a
            .messages
            .first_element_child()
            .map(|_| a.timeline.view.scroll_top());
        clear_history(&mut a);
        a.history_before = page.before;
        top
    };
    let mut users = Vec::new();
    for env in page.events {
        handle_envelope(app, env, Some(&mut users))?;
    }
    clamp_users(users);
    if let Some(turn) = &app.borrow().turn {
        render::show_snapshot(turn);
    }
    if let Some(thought) = &app.borrow().thought {
        thought.borrow_mut().flush()?;
    }
    {
        let mut a = app.borrow_mut();
        a.instance = Some(page.instance);
        a.last_seq = page.through;
        if let Some(s) = &mut a.current {
            s.last_seq = page.through;
        }
        if page.through >= a.accepted_seq {
            a.set_phase(page.phase);
        }
        history_button(&a);
        update_controls(&mut a);
    }
    restore_if_due(app);
    let a = app.borrow();
    if let Some(top) = previous_top {
        a.timeline.restore(top);
    } else {
        a.timeline.jump_to_end();
    }
    Ok(())
}

async fn load_older(app: Rc<RefCell<App>>) {
    let (generation, instance, before, url) = {
        let mut a = app.borrow_mut();
        if a.loading_history {
            return;
        }
        let (Some(s), Some(instance), Some(before)) =
            (&a.current, a.instance.clone(), a.history_before)
        else {
            return;
        };
        let url = format!(
            "/api/sessions/{}/history?before={before}&instance={instance}",
            s.id
        );
        a.loading_history = true;
        history_button(&a);
        (a.stream_epoch, instance, before, url)
    };
    let page = get_json_with_timeout::<HistoryPage>(&url, 30_000).await;
    let (messages, turn, thought, tools, usage, page) = {
        let mut a = app.borrow_mut();
        if a.stream_epoch != generation
            || a.instance.as_ref() != Some(&instance)
            || a.history_before != Some(before)
        {
            return;
        }
        a.loading_history = false;
        let Ok(page) = page else {
            if page.err().as_deref() == Some("HTTP 401") {
                drop(a);
                return show_login(&app);
            }
            history_button(&a);
            return;
        };
        if page.instance != instance || page.through.checked_add(1) != Some(before) {
            history_button(&a);
            return;
        }
        let Ok(container) = el(&a.doc, "div", "") else {
            history_button(&a);
            return;
        };
        (
            std::mem::replace(&mut a.messages, container),
            a.turn.take(),
            a.thought.take(),
            std::mem::take(&mut a.tools),
            a.usage,
            page,
        )
    };
    let mut ok = true;
    let mut users = Vec::new();
    for event in page.events {
        match event.kind {
            EventKind::TurnState { .. }
            | EventKind::Usage { .. }
            | EventKind::AccessChanged
            | EventKind::PermissionRequest { .. }
            | EventKind::PermissionResolved { .. } => {}
            _ => {
                if handle_envelope(&app, event, Some(&mut users)).is_err() {
                    ok = false;
                    break;
                }
            }
        }
    }
    let mut a = app.borrow_mut();
    finish_turn(&mut a);
    reset_thought(&mut a);
    let container = std::mem::replace(&mut a.messages, messages);
    a.turn = turn;
    a.thought = thought;
    a.tools = tools;
    set_usage(&mut a, usage);
    if !ok {
        history_button(&a);
        return;
    }
    let first = match older_button(&a) {
        Some(button) => button.next_element_sibling(),
        None => a.messages.first_element_child(),
    };
    let anchor = first
        .as_ref()
        .map(|el| (el, el.get_bounding_client_rect().top()));

    if render::take_children(&a.doc, &container)
        .and_then(|fragment| {
            a.messages
                .insert_before(&fragment, first.as_ref().map(AsRef::as_ref))
        })
        .is_err()
    {
        history_button(&a);
        return;
    }
    a.history_before = page.before;
    clamp_users(users);
    history_button(&a);
    if let Some((el, y)) = anchor {
        a.timeline.restore_anchor(el, y);
    }
}

fn valid_session_id(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

fn history_url(id: &str) -> String {
    format!("/api/sessions/{id}/history")
}

struct StreamRequest {
    url: String,
    timer: RequestTimer,
    progress: Rc<Cell<bool>>,
    response: JsFuture,
}

impl StreamRequest {
    fn start(url: String) -> Result<Self, String> {
        let progress = Rc::new(Cell::new(false));
        let timer = RequestTimer::start(45_000, Some(progress.clone()))?;
        let response = begin_fetch("GET", &url, None, &timer.ctrl)?;
        Ok(Self {
            url,
            timer,
            progress,
            response,
        })
    }
}

impl Drop for StreamRequest {
    fn drop(&mut self) {
        self.timer.ctrl.abort();
    }
}

async fn connect(
    app: Rc<RefCell<App>>,
    session_id: String,
    generation: u64,
    mut history: Option<StreamRequest>,
) {
    let mut attempt = 0u32;

    let mut noted_failure = false;

    loop {
        if app.borrow().stream_epoch != generation || app.borrow().doc.hidden() {
            return;
        }
        let since = app.borrow().last_seq;
        let instance = app.borrow().instance.clone();
        let url = match &instance {
            Some(id) => {
                let hint = if app.borrow().http1 {
                    "&http1=true"
                } else {
                    ""
                };
                format!("/api/sessions/{session_id}/events?after_seq={since}&instance={id}{hint}")
            }
            None => history_url(&session_id),
        };
        let mut request = match history.take().filter(|pending| pending.url == url) {
            Some(pending) => pending,
            None => {
                let Ok(request) = StreamRequest::start(url) else {
                    return;
                };
                request
            }
        };
        if let Some(old) = app.borrow_mut().abort.replace(request.timer.ctrl.clone()) {
            old.abort();
        }
        let response = (&mut request.response)
            .await
            .map(JsCast::unchecked_into::<Response>)
            .map_err(js_str);
        if app.borrow().stream_epoch != generation {
            return;
        }
        match response {
            Ok(resp) if resp.status() == 401 => {
                show_login(&app);
                return;
            }
            Ok(resp) if resp.status() == 507 && instance.is_some() => {
                let mut a = app.borrow_mut();
                if !a.storage_failed {
                    a.storage_failed = true;
                    a.set_phase(TurnPhase::Idle);
                    a.pending_perm = None;
                    a.perm_queue.borrow_mut().clear();
                    hide_perm(&mut a);
                    append_notice(&a, locale::storage_failed());
                    update_controls(&mut a);
                }
            }
            Ok(resp) if resp.status() == 409 && instance.is_some() => {
                let mut a = app.borrow_mut();
                a.instance = None;
                a.storage_failed = false;
                a.loading_history = false;
                a.history_before = None;
                a.last_seq = 0;
                a.accepted_seq = 0;
                if let Some(s) = &mut a.current {
                    s.access = s.access.persistent();
                    s.last_seq = 0;
                }
                a.pending_perm = None;
                a.perm_queue.borrow_mut().clear();
                hide_perm(&mut a);
                update_controls(&mut a);
                continue;
            }
            Ok(resp) if resp.status() < 300 && instance.is_none() => {
                let page = json::<HistoryPage>(resp).await;
                if app.borrow().stream_epoch != generation {
                    return;
                }
                match page.and_then(|page| install_history(&app, page).map_err(js_str)) {
                    Ok(()) => {
                        attempt = 0;
                        noted_failure = false;
                        continue;
                    }
                    Err(e) => eprintln!("history: {e}"),
                }
            }
            Ok(resp) if resp.status() < 300 => {
                {
                    let mut a = app.borrow_mut();
                    if a.reconnecting || a.storage_failed {
                        a.reconnecting = false;
                        a.storage_failed = false;
                        update_controls(&mut a);
                    }
                }
                let replay = resp.headers().has("x-forge-replay").unwrap_or(false);
                if !replay {
                    let current = app.clone();
                    let session_generation = app.borrow().generation;
                    spawn_local(async move { refresh_current(&current, session_generation).await });
                }
                match pump(app.clone(), resp, generation, &request.progress).await {
                    Ok(true) => return,
                    Ok(false) if replay => {
                        drop(request);
                        let delay = if app.borrow().busy() { 250 } else { 1000 };
                        sleep_ms(delay).await;
                        continue;
                    }
                    Ok(false) => {}
                    Err(e) => {
                        if app.borrow().stream_epoch == generation && e == "refresh history" {
                            app.borrow_mut().instance = None;
                        }
                        eprintln!("sse: {e}");
                    }
                }
                if app.borrow().stream_epoch != generation || app.borrow().current.is_none() {
                    return;
                }
            }
            Ok(resp) => {
                let status = resp.status();
                eprintln!("sse: HTTP {status}");
                if status == 404 {
                    let mut a = app.borrow_mut();
                    forget_session(&mut a, &session_id);
                    render_lists(&a);
                    return;
                }
                if !noted_failure {
                    noted_failure = true;
                    let a = app.borrow();
                    append_notice(&a, &locale::stream_failed(status));
                }
            }
            Err(_) => {}
        }
        if app.borrow().stream_epoch != generation {
            return;
        }

        {
            let mut a = app.borrow_mut();
            if !a.reconnecting && !a.storage_failed {
                a.reconnecting = true;
                update_controls(&mut a);
            }
        }
        drop(request);
        if app.borrow().last_seq > since {
            attempt = 0;
        }
        let delay = 1000u32 << attempt.min(3);
        attempt = attempt.saturating_add(1);
        sleep_ms(delay.min(10_000) as i32).await;
    }
}

async fn pump(
    app: Rc<RefCell<App>>,
    resp: Response,
    generation: u64,
    progress: &Cell<bool>,
) -> Result<bool, String> {
    let body = resp.body().ok_or("no body")?;
    let reader = body
        .get_reader()
        .dyn_into::<ReadableStreamDefaultReader>()
        .map_err(|_| "no reader".to_string())?;
    let mut sse = Sse::default();
    loop {
        let chunk = JsFuture::from(reader.read()).await.map_err(js_str)?;
        let res = chunk.unchecked_into::<web_sys::ReadableStreamReadResult>();
        if res.get_done().unwrap_or(false) {
            return Ok(false);
        }
        if app.borrow().stream_epoch != generation {
            return Ok(true);
        }
        let u8a = res.get_value().unchecked_into::<js_sys::Uint8Array>();
        progress.set(true);
        let mut refresh = false;
        let last = app.borrow().last_seq;
        sse.receive(&u8a, last, |env, end| {
            refresh |= handle_live(&app, env).map_err(|_| ())?;
            app.borrow_mut().last_seq = end;
            Ok(())
        })
        .map_err(|_| "refresh history")?;
        restore_if_due(&app);
        if refresh
            && !app.borrow().drawer.has_attribute("hidden")
            && !app.borrow().files.borrow().active
        {
            let epoch = app.borrow().lists_epoch.get() + 1;
            app.borrow().lists_epoch.set(epoch);
            let current = app.clone();
            spawn_local(async move {
                sleep_ms(200).await;
                let due = {
                    let a = current.borrow();
                    a.stream_epoch == generation
                        && a.lists_epoch.get() == epoch
                        && !a.drawer.has_attribute("hidden")
                        && !a.files.borrow().active
                };
                if due {
                    refresh_lists(current).await;
                }
            });
        }
    }
}

fn stop_stream(a: &mut App) {
    a.stream_epoch += 1;
    if let Some(stream) = a.abort.take() {
        stream.abort();
    }
}

fn reconnect_now(app: &Rc<RefCell<App>>, history: Option<StreamRequest>) {
    let Some(s) = app.borrow().current.clone() else {
        return;
    };
    {
        let mut a = app.borrow_mut();
        stop_stream(&mut a);
        a.loading_history = false;
        history_button(&a);
        update_controls(&mut a);
    }
    let generation = app.borrow().stream_epoch;
    spawn_local(connect(app.clone(), s.id, generation, history));
}

fn document_status(filled: bool) -> String {
    let (path, label) = if filled {
        ("M5 12L10 17L19 7", locale::document_text())
    } else {
        ("M6 6L18 18M6 18L18 6", locale::document_empty())
    };
    format!(
        r#"<svg class="doc-status" viewBox="0 0 24 24" role="img" aria-label="{label}"><path d="{path}"/></svg>"#
    )
}

fn render_user_message(
    a: &App,
    text: &str,
    users: Option<&mut Vec<Element>>,
) -> Result<(), JsValue> {
    let wrap = el(
        &a.doc,
        "div",
        if users.is_some() {
            "uwrap"
        } else {
            "uwrap live"
        },
    )?;
    let div = el(&a.doc, "div", "msg user")?;
    let (prompt, docs) = split_documents(text);
    div.set_text_content(Some(prompt));
    if !docs.is_empty() {
        let mut html = String::with_capacity(docs.len() * 160);
        let included = document_status(true);
        let mut empty = None;
        for (i, (name, filled)) in docs.into_iter().enumerate() {
            if i != 0 || !prompt.is_empty() {
                html.push_str("\n\n");
            }
            html.push_str(DOC_OPEN);
            render::esc_attr(name, &mut html);
            html.push_str("]\u{a0}");
            html.push_str(if filled {
                &included
            } else {
                empty.get_or_insert_with(|| document_status(false))
            });
        }
        div.insert_adjacent_html("beforeend", &html)?;
    }
    wrap.append_child(&div)?;
    a.messages.append_child(&wrap)?;
    if let Some(list) = users {
        list.push(div);
    } else if div.scroll_height() > div.client_height() + 1 {
        mark_clamped(&div);
    }
    Ok(())
}

fn clamp_users(mut users: Vec<Element>) {
    users.retain(|div| div.scroll_height() > div.client_height() + 1);
    for div in users {
        mark_clamped(&div);
    }
}
fn mark_clamped(div: &Element) {
    let _ = div.set_attribute("role", "button");
    let _ = div.set_attribute("tabindex", "0");
    let _ = div.set_attribute("aria-expanded", "false");
    let _ = div.class_list().add_1("clamped");
}

fn handle_live(app: &Rc<RefCell<App>>, env: EventEnvelope) -> Result<bool, JsValue> {
    let seq = env.seq;
    let boundary = matches!(
        &env.kind,
        EventKind::UserMessage { .. }
            | EventKind::ToolCall { .. }
            | EventKind::MessageDelta { .. }
            | EventKind::ThoughtDelta { .. }
            | EventKind::SystemNotice { .. }
    );
    let count = if boundary {
        let a = app.borrow();
        if a.tools.is_empty()
            && a.turn.is_none()
            && a.thought.is_none()
            && a.pending_perm.is_none()
            && !a.loading_history
        {
            Some(a.messages.child_element_count())
        } else {
            None
        }
    } else {
        None
    };
    let changed = handle_envelope(app, env, None)?;
    let Some(count) = count.filter(|n| *n >= 160) else {
        return Ok(changed);
    };
    let mut a = app.borrow_mut();
    if count < 320 && a.trim_point.is_some() {
        return Ok(changed);
    }
    if a.messages.child_element_count() <= count {
        return Ok(changed);
    }
    let next = a.messages.children().item(count);
    if count >= 320
        && let Some((marker, before)) = a.trim_point.clone()
    {
        let list = &a.messages;
        if marker.parent_element().as_ref() == Some(list) {
            if !a.timeline.take_movement() {
                return Ok(changed);
            }
            let y = marker.get_bounding_client_rect().top();
            if y > a.timeline.view.get_bounding_client_rect().top() {
                return Ok(changed);
            }
            let range = a.doc.create_range()?;
            range.set_start(list, 0)?;
            range.set_end_before(&marker)?;
            range.delete_contents()?;
            a.last_details = None;
            a.history_before = Some(before);
            history_button(&a);
            a.timeline.restore_anchor(&marker, y);
        }
        a.trim_point = None;
    }
    if a.trim_point.is_none()
        && a.messages.child_element_count() >= 160
        && let Some(node) = next
    {
        a.trim_point = Some((node, seq));
    }
    Ok(changed)
}

fn handle_envelope(
    app: &Rc<RefCell<App>>,
    env: EventEnvelope,
    history: Option<&mut Vec<Element>>,
) -> Result<bool, JsValue> {
    if matches!(env.kind, EventKind::PermissionRequest { .. }) {
        let open = !app.borrow().drawer.has_attribute("hidden");
        if open {
            set_drawer(app, false);
        }
    }
    let stateful = matches!(
        env.kind,
        EventKind::TurnState { .. }
            | EventKind::PermissionRequest { .. }
            | EventKind::PermissionResolved { .. }
    );
    let mut a = app.borrow_mut();

    match env.kind {
        EventKind::UserMessage { text } => {
            finish_turn(&mut a);
            reset_thought(&mut a);
            render_user_message(&a, &text, history)?;
        }
        EventKind::MessageDelta { text } => {
            let t = ensure_turn(&mut a)?;
            render::push_delta(&t, &text, history.is_none());
        }
        EventKind::MessageDone => {
            finish_turn(&mut a);
            reset_thought(&mut a);
        }
        EventKind::AccessChanged => {
            if a.current.as_ref().is_some_and(|s| env.seq > s.last_seq) {
                let current = app.clone();
                let generation = a.generation;
                spawn_local(async move { refresh_current(&current, generation).await });
            }
        }
        EventKind::Usage {
            prompt_tokens,
            completion_tokens,
        } => set_usage(&mut a, Some((prompt_tokens, completion_tokens))),
        EventKind::ThoughtDelta { text } => {
            append_thought(&mut a, &text, history.is_none())?;
        }
        EventKind::ThoughtDone => reset_thought(&mut a),
        EventKind::ToolCall {
            id,
            title,
            kind,
            status,
            input,
        } => {
            add_tool(&mut a, &id, &title, &kind, status, input.as_deref())?;
        }
        EventKind::ToolCallUpdate {
            id,
            status,
            title,
            content,
        } => {
            update_tool(&mut a, &id, status, title.as_deref(), content.as_deref())?;
        }
        EventKind::PermissionRequest {
            req_id,
            title,
            options,
            ..
        } => {
            if a.current.is_some() {
                if a.pending_perm.is_some() {
                    a.perm_queue
                        .borrow_mut()
                        .push_back((req_id, title, options));
                } else {
                    show_permission(&mut a, &req_id, &title, &options);
                }
            }
        }
        EventKind::PermissionResolved { req_id, .. } => {
            drop_queued(&mut a.perm_queue.borrow_mut(), &req_id);
            if a.pending_perm.as_deref() == Some(req_id.as_str()) {
                a.pending_perm = None;
                hide_perm(&mut a);
            }
        }
        EventKind::TurnState { state } => {
            if history.is_some() || env.seq < a.accepted_seq {
                return Ok(false);
            }
            let phase = if a.current.is_some() {
                state
            } else {
                TurnPhase::Idle
            };
            a.set_phase(phase);
            update_controls(&mut a);
        }
        EventKind::SystemNotice { text } => {
            append_notice(&a, &text);
        }
        EventKind::Error { message } => {
            reset_thought(&mut a);
            finish_turn(&mut a);
            let div = el(&a.doc, "div", "msg assistant error")?;
            div.set_text_content(Some(&message));
            a.messages.append_child(&div)?;
        }
    }
    Ok(stateful)
}

fn reset_tools(a: &mut App) {
    for (_, tool) in a.tools.drain() {
        set_card_status(&tool.card, ToolStatus::Cancelled);
    }
}

fn finish_turn(a: &mut App) {
    if let Some(t) = a.turn.take() {
        render::finish(&t);
    }
    reset_tools(a);
    set_usage(a, None);
}

fn clear_history(a: &mut App) {
    if let Some(t) = a.turn.take() {
        render::discard(&t);
    }
    a.tools.clear();
    a.thought = None;
    a.pending_perm = None;
    a.perm_queue.borrow_mut().clear();
    hide_perm(a);
    a.instance = None;
    a.history_before = None;
    a.loading_history = false;
    a.trim_point = None;
    a.last_details = None;
    a.messages.set_text_content(None);
    set_usage(a, None);
}

fn ensure_turn(a: &mut App) -> Result<Rc<RefCell<render::Turn>>, JsValue> {
    if let Some(t) = &a.turn {
        return Ok(t.clone());
    }
    let div = el(&a.doc, "div", "msg assistant")?;
    a.messages.append_child(&div)?;
    let t = render::new_turn(&a.doc, div);
    a.turn = Some(t.clone());
    Ok(t)
}

struct Thought {
    details: Element,
    text: Text,
    units: usize,
    pending: String,
    rendered: usize,
    pacer: pacing::Pacer,
    raf: render::Animation,
}

impl Thought {
    fn flush(&mut self) -> Result<(), JsValue> {
        if self.rendered < self.pending.len() {
            self.text.append_data(&self.pending[self.rendered..])?;
        }
        self.pending.clear();
        self.rendered = 0;
        self.pacer = pacing::Pacer::default();
        Ok(())
    }

    fn tick(owner: &Rc<RefCell<Self>>, now: f64) {
        let mut t = owner.borrow_mut();
        t.raf.fired();
        if !t.details.has_attribute("open") {
            let _ = t.flush();
            return;
        }
        let t = &mut *t;
        let end = t.pacer.advance(&t.pending, t.rendered, now);
        if end > t.rendered {
            if t.text.append_data(&t.pending[t.rendered..end]).is_err() {
                return;
            }
            t.rendered = end;
        }
        let more = t.rendered < t.pending.len();
        if (more && !t.raf.request(owner, Self::tick)) || (!more && t.rendered >= 8192) {
            let _ = t.flush();
        }
    }
}

fn append_thought(a: &mut App, text: &str, live: bool) -> Result<(), JsValue> {
    if text.is_empty() {
        return Ok(());
    }
    let owner = match &a.thought {
        Some(owner) => owner,
        None => {
            let thought = new_thought(a)?;
            a.thought.insert(Rc::new(RefCell::new(thought)))
        }
    };
    let mut t = owner.borrow_mut();
    let remaining = THOUGHT_MAX - t.units;
    if remaining > 0 {
        let (part, units) = utf16_prefix(text, remaining);
        t.pending.push_str(part);
        t.units += units;
        if part.len() < text.len() {
            t.units = THOUGHT_MAX;
        }
        if live && !t.raf.request(owner, Thought::tick) {
            t.flush()?;
        }
    }
    Ok(())
}

fn utf16_prefix(text: &str, budget: usize) -> (&str, usize) {
    let mut units = 0;
    for (offset, ch) in text.char_indices() {
        if units + ch.len_utf16() > budget {
            return (&text[..offset], units);
        }
        units += ch.len_utf16();
    }
    (text, units)
}

fn new_thought(a: &App) -> Result<Thought, JsValue> {
    let details = el(&a.doc, "details", "thought streaming")?;
    let summary = a.doc.create_element("summary")?;
    summary.set_text_content(Some(locale::thinking()));
    details.append_child(&summary)?;
    let pre = el(&a.doc, "pre", "thought-body")?;
    let text = a.doc.create_text_node("");
    pre.append_child(&text)?;
    details.append_child(&pre)?;
    a.messages.append_child(&details)?;
    Ok(Thought {
        details,
        text,
        units: 0,
        pending: String::new(),
        rendered: 0,
        pacer: pacing::Pacer::default(),
        raf: render::Animation::default(),
    })
}

fn reset_thought(a: &mut App) {
    if let Some(thought) = a.thought.take() {
        let mut t = thought.borrow_mut();
        let _ = t.flush();
        let _ = t.details.class_list().remove_1("streaming");
    }
}

fn add_tool(
    a: &mut App,
    id: &str,
    title: &str,
    kind: &str,
    status: ToolStatus,
    input: Option<&str>,
) -> Result<(), JsValue> {
    if a.tools.contains_key(id) {
        return update_tool(a, id, Some(status), Some(title), None);
    }
    let subagent = kind == "task" || is_subagent(title);
    let card = el(&a.doc, "details", "tool-card")?;
    card.set_attribute("data-id", id).ok();
    let summary = a.doc.create_element("summary")?;
    let indicator = a.doc.create_element("span")?;
    if subagent {
        mark_subagent(&card, &indicator);
    } else {
        indicator.set_class_name("dot");
    }
    summary.append_child(&indicator)?;
    let task = el(&a.doc, "span", "tt")?;
    task.set_text_content(Some(subagent_title(title)));
    summary.append_child(&task)?;
    let sr = el(&a.doc, "span", "sr")?;
    summary.append_child(&sr)?;
    card.append_child(&summary)?;
    if let Some(input) = input {
        let pre = a.doc.create_element("pre")?;
        pre.set_text_content(Some(input));
        card.append_child(&pre)?;
    }
    let output = el(&a.doc, "pre", "tool-out")?;
    card.append_child(&output)?;
    set_card_status(&card, status);
    let host = parent_of(id)
        .and_then(|owner| a.tools.get(owner))
        .filter(|tool| tool.subagent)
        .map_or(&a.messages, |tool| &tool.card);
    host.append_child(&card)?;
    if !matches!(status, ToolStatus::Pending | ToolStatus::Running) {
        return Ok(());
    }
    a.tools.insert(
        id.to_owned(),
        ToolText {
            subagent,
            image: kind == "image",
            card,
            text: String::new(),
            output,
            diff: false,
            status,
        },
    );
    Ok(())
}

const SUBAGENT_PREFIX: &str = "subagent ";

fn is_subagent(title: &str) -> bool {
    title.starts_with(SUBAGENT_PREFIX)
}

fn subagent_title(title: &str) -> &str {
    let Some((head, tail)) = title
        .strip_prefix(SUBAGENT_PREFIX)
        .and_then(|rest| rest.split_once(": "))
    else {
        return title;
    };
    if head.is_empty() || !head.bytes().all(|b| b.is_ascii_digit()) || tail.is_empty() {
        return title;
    }
    tail
}

fn parent_of(id: &str) -> Option<&str> {
    id.rfind(':').map(|at| &id[..at])
}

fn mark_subagent(card: &Element, tag: &Element) {
    let _ = card.class_list().add_1("subagent");
    tag.set_class_name("sa");
    tag.set_text_content(Some("subagent"));
}

fn update_tool(
    a: &mut App,
    id: &str,
    status: Option<ToolStatus>,
    title: Option<&str>,
    content: Option<&str>,
) -> Result<(), JsValue> {
    let Some(tool) = a.tools.get_mut(id) else {
        return Err(JsValue::from_str("tool card missing"));
    };
    let card = &tool.card;
    let changed = status.is_some_and(|s| tool.status != s);
    if let Some(status) = status {
        tool.status = status;
    }
    let retitle = match title.map(|t| (t, card.query_selector(".tt"))) {
        Some((t, Ok(Some(el)))) => {
            el.set_text_content(Some(subagent_title(t)));
            if !tool.subagent && is_subagent(t) {
                if let Ok(Some(tag)) = card.query_selector(":scope > summary > .dot") {
                    mark_subagent(card, &tag);
                }
                tool.subagent = true;
            }
            true
        }
        _ => false,
    };
    if changed || retitle {
        set_card_status(card, tool.status);
    }
    if let Some(from) = content.and_then(|s| apply_tool_snapshot(&mut tool.text, s)) {
        let pre = &tool.output;
        if looks_like_diff(&tool.text) {
            paint_diff(&a.doc, pre, &tool.text, if tool.diff { from } else { 0 });
            tool.diff = true;
        } else if tool.diff || from == 0 {
            if tool.diff {
                let _ = pre.class_list().remove_1("diff");
                let _ = pre.remove_attribute("tabindex");
                tool.diff = false;
            }
            pre.set_text_content(Some(&tool.text));
        } else if !render::extend_text(pre, &a.doc, &tool.text[from..]) {
            pre.set_text_content(Some(&tool.text));
        }
    }
    let thumb = if tool.image && matches!(status, Some(ToolStatus::Ok)) {
        scratch_image_path(&tool.text)
    } else {
        None
    };
    if let Some(path) = thumb
        && let Some(session) = &a.current
    {
        let url = thumbnail_url(&session.id, &path);
        add_thumb(&a.doc, card, &url, &path);
    }
    if matches!(
        status,
        Some(ToolStatus::Ok | ToolStatus::Error | ToolStatus::Cancelled)
    ) {
        a.tools.remove(id);
    }
    Ok(())
}

struct ToolText {
    subagent: bool,
    image: bool,
    card: Element,
    text: String,
    output: Element,
    diff: bool,
    status: ToolStatus,
}

fn add_thumb(doc: &Document, card: &Element, url: &str, alt: &str) {
    let kids = card.children();
    for i in 0..kids.length() {
        if let Some(kid) = kids.item(i)
            && kid.class_list().contains("thumb")
        {
            return;
        }
    }
    let Ok(img) = el(doc, "img", "thumb") else {
        return;
    };
    img.set_attribute("src", url).ok();
    img.set_attribute("alt", alt).ok();
    img.set_attribute("loading", "lazy").ok();
    img.set_attribute("decoding", "async").ok();
    let _ = card.append_child(&img);
}

fn scratch_image_path(content: &str) -> Option<String> {
    let path = content.lines().find_map(|line| {
        let (_, rest) = line.split_once("[Image ")?;
        let (n, rest) = rest.split_once(": ")?;
        if n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        match rest.find(']') {
            Some(at) => Some(&rest[..at]),
            None => Some(match rest.rsplit_once(' ') {
                Some((head, size)) if is_pixels(size) => head.trim_end(),
                _ => rest.trim_end(),
            }),
        }
    })?;
    let path = path.trim();
    if path.is_empty()
        || path.starts_with('/')
        || path.contains("..")
        || path.contains('%')
        || !path.starts_with("scratch/")
    {
        return None;
    }
    Some(path.to_owned())
}

fn is_pixels(size: &str) -> bool {
    match size.split_once('x') {
        Some((w, h)) => {
            !w.is_empty()
                && !h.is_empty()
                && w.bytes().all(|b| b.is_ascii_digit())
                && h.bytes().all(|b| b.is_ascii_digit())
        }
        None => false,
    }
}

fn thumbnail_url(session_id: &str, path: &str) -> String {
    let relative = path.strip_prefix("scratch/").unwrap_or(path);
    format!("/api/sessions/{session_id}/scratch/{relative}")
}

fn set_card_status(card: &Element, status: ToolStatus) {
    card.set_attribute("data-status", tool_class(status)).ok();
    if let Ok(Some(sr)) = card.query_selector(".sr") {
        sr.set_text_content(Some(tool_status_text(status)));
    }
    let name = card
        .query_selector(".tt")
        .ok()
        .flatten()
        .and_then(|t| t.text_content())
        .unwrap_or_default();
    let label = match name.trim() {
        "" => tool_status_text(status).to_owned(),
        name => format!("{name} — {}", tool_status_text(status)),
    };
    card.set_attribute("aria-label", &label).ok();
}

fn tool_status_text(s: ToolStatus) -> &'static str {
    match s {
        ToolStatus::Pending => locale::pending(),
        ToolStatus::Running => locale::running(),
        ToolStatus::Ok => locale::done(),
        ToolStatus::Error => locale::error(),
        ToolStatus::Cancelled => locale::cancelled(),
    }
}

fn tool_class(s: ToolStatus) -> &'static str {
    match s {
        ToolStatus::Pending => "pending",
        ToolStatus::Running => "running",
        ToolStatus::Ok => "ok",
        ToolStatus::Error => "error",
        ToolStatus::Cancelled => "cancelled",
    }
}

fn is_question(options: &[PermissionChoice]) -> bool {
    options.iter().any(|o| o.kind == "answer")
}

fn show_permission(a: &mut App, req_id: &str, title: &str, options: &[PermissionChoice]) {
    a.send_arm.set(None);
    a.pending_perm = Some(req_id.to_owned());
    a.perm_title.set_text_content(Some(title));
    let question = is_question(options);
    let _ = a
        .perm_bar
        .class_list()
        .toggle_with_force("question", question);

    a.perm_opts.set_inner_html("");
    let mut buttons: Vec<(String, String, Option<String>)> = Vec::new();
    for opt in options {
        buttons.push((
            format!("perm-btn {}", opt.kind),
            locale::permission(opt),
            Some(opt.id.clone()),
        ));
    }

    buttons.push((
        "perm-btn reject_once".to_owned(),
        locale::cancel().to_owned(),
        None,
    ));
    let doc = a.doc.clone();
    let opts = a.perm_opts.clone();
    set_perm_modal(a, true);
    refresh_cbs(&a.perm_cbs, |cbs| {
        for (class, label, choice) in buttons {
            let Ok(btn) = el(&doc, "button", &class) else {
                return;
            };
            btn.set_attribute("type", "button").ok();
            btn.set_text_content(Some(&label));
            let id = req_id.to_owned();
            let app = app_rc();
            let cb = Closure::<dyn FnMut()>::new(move || {
                let app = app.clone();
                let id = id.clone();
                let choice = choice.clone();
                spawn_local(async move { respond_permission(app, id, choice).await });
            });
            let _ = btn.add_event_listener_with_callback(
                "click",
                cb.as_ref().unchecked_ref::<js_sys::Function>(),
            );
            let _ = opts.append_child(&btn);
            cbs.push(cb);
        }
    });
    show(&a.perm_bar, true);
    update_controls(a);
    if question {
        match a.perm_opts.query_selector("button") {
            Ok(Some(first)) => focus(&first),
            _ => focus(&a.perm_bar),
        }
    } else {
        focus(&a.perm_bar);
    }
}

type QueuedPerm = (String, String, Vec<PermissionChoice>);

fn drop_queued(queue: &mut VecDeque<QueuedPerm>, req_id: &str) {
    queue.retain(|(id, _, _)| id.as_str() != req_id);
}

fn set_perm_modal(a: &App, on: bool) {
    for selector in [
        ".topbar",
        ".conversation",
        "#input-form",
        "#attach-row",
        "#slash-palette",
    ] {
        let Ok(Some(el)) = a.doc.query_selector(selector) else {
            continue;
        };
        if on {
            el.set_attribute("inert", "").ok();
        } else {
            el.remove_attribute("inert").ok();
        }
    }
    if on {
        a.perm_bar.set_attribute("aria-modal", "true").ok();
    } else {
        a.perm_bar.remove_attribute("aria-modal").ok();
    }
}

fn hide_perm(a: &mut App) {
    let visible = !a.perm_bar.has_attribute("hidden");
    show(&a.perm_bar, false);
    if visible {
        a.perm_opts.set_text_content(None);
        a.perm_title.set_text_content(None);
        a.perm_cbs.borrow_mut().clear();
        set_perm_modal(a, false);
        update_controls(a);
        fit_input(&a.input);
    }
    if a.pending_perm.is_none() {
        let next = a.perm_queue.borrow_mut().pop_front();
        if let Some((req_id, title, options)) = next {
            show_permission(a, &req_id, &title, &options);
        }
    }
}

fn set_perm_buttons_enabled(opts: &Element, enabled: bool) {
    let buttons = opts.children();
    for i in 0..buttons.length() {
        if let Some(b) = buttons
            .item(i)
            .and_then(|n| n.dyn_into::<HtmlButtonElement>().ok())
        {
            b.set_disabled(!enabled);
        }
    }
}

async fn respond_permission(app: Rc<RefCell<App>>, req_id: String, option_id: Option<String>) {
    let (generation, url) = {
        let a = app.borrow();
        let Some(session) = &a.current else { return };
        if a.pending_perm.as_deref() != Some(req_id.as_str())
            || a.perm_opts
                .first_element_child()
                .is_none_or(|b| b.has_attribute("disabled"))
        {
            return;
        }
        set_perm_buttons_enabled(&a.perm_opts, false);
        (
            a.generation,
            format!("/api/sessions/{}/permission/{}", session.id, req_id),
        )
    };
    let body = serde_json::json!({ "option_id": option_id }).to_string();
    let result = post_json_with_timeout::<serde_json::Value>(&url, body, 15_000).await;
    let mut a = app.borrow_mut();
    if a.generation != generation || a.pending_perm.as_deref() != Some(req_id.as_str()) {
        return;
    }
    if let Err(e) = result {
        match e.status {
            Some(401) => {
                drop(a);
                return show_login(&app);
            }
            Some(404) => append_notice(&a, locale::expired()),
            _ => {
                set_perm_buttons_enabled(&a.perm_opts, true);
                append_notice(&a, &locale::reply_failed(&e.text));
                return;
            }
        }
    }
    a.pending_perm = None;
    hide_perm(&mut a);
}

fn notice_if_current(app: &Rc<RefCell<App>>, session_id: &str, text: &str) {
    let a = app.borrow();
    if a.current.as_ref().is_some_and(|s| s.id == session_id) {
        append_notice(&a, text);
    }
}

fn notice_visible(text: &str) -> bool {
    !text.trim().is_empty()
}

fn drawer_error(a: &App, text: &str) {
    if !a.drawer.has_attribute("hidden")
        && let Some(error) = a.doc.get_element_by_id("drawer-error")
    {
        error.set_text_content(Some(text));
        error.scroll_into_view_with_bool(false);
    } else if a.current.is_some() {
        append_notice(a, text);
    }
}

fn append_notice(a: &App, text: &str) {
    if !notice_visible(text) {
        return;
    }
    if let Some(last) = a.messages.last_element_child()
        && last.class_list().contains("notice")
        && last.text_content().as_deref() == Some(text)
    {
        return;
    }
    if looks_like_diff(text)
        && let (Ok(div), Ok(pre)) = (el(&a.doc, "div", "notice"), el(&a.doc, "pre", "diff"))
    {
        paint_diff(&a.doc, &pre, text, 0);
        let _ = div.append_child(&pre);
        let _ = a.messages.append_child(&div);
        return;
    }
    if let Ok(div) = el(&a.doc, "div", "notice") {
        div.set_text_content(Some(text));
        let _ = a.messages.append_child(&div);
    }
}

fn model_command(text: &str) -> bool {
    text.split_whitespace().next().is_some_and(|name| {
        name.eq_ignore_ascii_case("/model") || name.eq_ignore_ascii_case("/reasoning")
    })
}

fn outside_turn(text: &str) -> bool {
    model_command(text)
        || ["/status", "/context", "/diff"]
            .iter()
            .any(|name| text.trim().eq_ignore_ascii_case(name))
}

fn composer_phase(app: &App) -> TurnPhase {
    if app.busy() && outside_turn(&app.input.value()) {
        TurnPhase::Idle
    } else {
        app.phase
    }
}

async fn on_send_key(app: Rc<RefCell<App>>) {
    let blocked = {
        let a = app.borrow();
        composer_phase(&a) != TurnPhase::Idle || a.sending.is_some()
    };
    if blocked {
        return;
    }
    on_send(app).await;
}

async fn on_send(app: Rc<RefCell<App>>) {
    {
        let a = app.borrow();
        if a.storage_failed
            || ((a.saving_model || a.upload_abort.is_some())
                && a.sending.is_none()
                && composer_phase(&a) == TurnPhase::Idle)
        {
            return;
        }
    }
    let (session, busy, sending, text, generation) = {
        let a = app.borrow();
        (
            a.current.clone(),
            a.busy(),
            a.sending,
            a.input.value().trim().to_owned(),
            a.generation,
        )
    };
    let Some(session) = session else {
        let a = app.borrow();
        if a.current.is_none() && a.generation == generation {
            append_notice(&a, locale::start_session());
        }
        return;
    };
    if sending == Some(generation) {
        let request_id = {
            let mut a = app.borrow_mut();
            if a.send_cancel == Some(generation) {
                return;
            }
            let Some(id) = a.request_id.clone() else {
                return;
            };
            a.send_cancel = Some(generation);
            if let Some(c) = a.send_abort.take() {
                c.abort();
            }
            id
        };
        let body = serde_json::json!({"request_id":request_id}).to_string();
        let url = format!("/api/sessions/{}/cancel", session.id);
        let mut refused = false;

        let mut failed = false;
        for attempt in 0..24 {
            let stale = {
                let a = app.borrow();
                a.generation != generation
                    || !a.current.as_ref().is_some_and(|c| c.id == session.id)
            };
            if stale {
                return;
            }
            match post_json_with_timeout::<serde_json::Value>(&url, body.clone(), 1500).await {
                Ok(_) => {
                    refused = true;
                    break;
                }
                Err(e) => {
                    if app.borrow().generation != generation {
                        return;
                    }
                    if e.status == Some(401) {
                        return show_login(&app);
                    }
                    if e.status != Some(409) {
                        failed = true;
                        break;
                    }
                }
            }
            if attempt < 23 {
                sleep_ms(250).await;
            }
        }
        if !refused && !failed {
            notice_if_current(&app, &session.id, locale::unconfirmed());
        } else if failed {
            notice_if_current(&app, &session.id, locale::cannot_cancel());
        }
        return;
    }
    if outside_turn(&text) {
        let saving = model_command(&text) && text.split_whitespace().nth(1).is_some();
        {
            let mut a = app.borrow_mut();
            if saving {
                a.saving_model = true;
            }
            a.input.set_value("");
            fit_input(&a.input);
            show(&a.palette, false);
            update_controls(&mut a);
        }
        let url = format!("/api/slash?session={}", session.id);
        let body = serde_json::json!({ "command": text }).to_string();
        let epoch = app.borrow().auth_epoch;
        let result = post_json_with_timeout::<CommandResult>(&url, body, 45_000).await;
        if app.borrow().auth_epoch != epoch {
            return;
        }
        if saving {
            let mut a = app.borrow_mut();
            a.saving_model = false;
            update_controls(&mut a);
        }
        match result {
            Ok(result) => notice_if_current(&app, &session.id, &reports::display(result)),
            Err(e) if e.status == Some(401) => show_login(&app),
            Err(e) => notice_if_current(&app, &session.id, &e.text),
        }
        return;
    }
    let command = forge_protocol::slash_parts(&text).is_some();
    if busy && command {
        notice_if_current(&app, &session.id, locale::available());
        return;
    }
    if busy {
        let url = format!("/api/sessions/{}/cancel", session.id);
        let a_seq = {
            let mut a = app.borrow_mut();
            if a.cancel_seq.is_some() {
                return;
            }
            let seq = a.last_seq.max(a.accepted_seq);
            a.cancel_seq = Some(seq);
            seq
        };
        let result = post_json::<serde_json::Value>(
            &url,
            serde_json::json!({"observed_seq":a_seq}).to_string(),
        )
        .await;
        {
            let mut a = app.borrow_mut();
            if a.generation != generation || a.cancel_seq != Some(a_seq) {
                return;
            }
            a.cancel_seq = None;
        }
        if let Err(e) = result {
            if e.status == Some(401) {
                return show_login(&app);
            }
            notice_if_current(&app, &session.id, &locale::cancel_failed(&e.text));
        }
        return;
    }
    if command && !app.borrow().uploads.borrow().is_empty() {
        notice_if_current(&app, &session.id, locale::remove_files());
        return;
    }
    let docs = if command {
        Vec::new()
    } else {
        app.borrow().uploads.borrow().clone()
    };
    let mut composed = String::new();
    attach::compose(&text, &docs, &mut composed);
    if !command && !attach::fits_prompt(&composed, &docs, app.borrow().prompt_limits) {
        notice_if_current(&app, &session.id, locale::prompt_too_large());
        return;
    }
    if composed.trim().is_empty() {
        return;
    }
    let timer = match abort_after(150_000) {
        Ok(timer) => timer,
        Err(e) => {
            notice_if_current(&app, &session.id, &locale::send_failed(&e));
            return;
        }
    };
    let request = if command {
        None
    } else {
        match submission(&session.id, &composed) {
            Ok(pair) => Some(pair),
            Err(_) => {
                notice_if_current(&app, &session.id, locale::request_id());
                return;
            }
        }
    };
    {
        let mut a = app.borrow_mut();
        a.sending = Some(generation);
        a.pending_drafts.insert(session.id.clone(), generation);
        a.request_id = request.as_ref().map(|(_, id)| id.clone());
        a.input.set_value("");
        fit_input(&a.input);
        a.uploads.borrow_mut().clear();
        a.attach_row.set_inner_html("");
        show(&a.palette, false);
        update_controls(&mut a);
    }
    let url = format!("/api/sessions/{}/prompt", session.id);
    let body = serde_json::to_string(&forge_protocol::PromptBody {
        text: composed,
        request_id: request.as_ref().map(|(_, id)| id.clone()),
    })
    .expect("prompt contains only strings");
    app.borrow_mut().send_abort = Some(timer.ctrl.clone());
    let epoch = app.borrow().auth_epoch;
    let response = fetch("POST", &url, Some(body), &timer.ctrl).await;
    if app.borrow().auth_epoch != epoch {
        return;
    }
    match response {
        Ok(resp) => {
            if let Some((key, id)) = &request
                && matches!(resp.status(), 202 | 400 | 413)
            {
                forget_submission(key, id);
            }
            prompt_response(&app, resp, &session.id, generation, &text, &docs).await;
        }
        Err(e) => {
            restore_composer(&app, &session.id, generation, &text, &docs);
            let cancelled = app.borrow().send_cancel == Some(generation);
            let reason = if timer.ctrl.signal().aborted() {
                locale::timeout().to_owned()
            } else {
                e
            };
            if !cancelled && app.borrow().generation == generation {
                notice_if_current(&app, &session.id, &locale::send_failed(&reason));
            }
        }
    }
    let mut a = app.borrow_mut();
    if a.pending_drafts.get(&session.id) == Some(&generation) {
        a.pending_drafts.remove(&session.id);
    }
    if a.sending == Some(generation) {
        a.send_arm.set(None);
        a.sending = None;
        a.send_abort = None;
        a.request_id = None;
        a.send_cancel = None;
        update_controls(&mut a);
    }
}

async fn prompt_response(
    app: &Rc<RefCell<App>>,
    resp: Response,
    session_id: &str,
    generation: u64,
    text: &str,
    docs: &[attach::Attach],
) {
    let status = resp.status();
    let epoch = app.borrow().auth_epoch;
    if status == 202 {
        if let Ok(accepted) = json::<PromptAccepted>(resp).await {
            let mut a = app.borrow_mut();
            let current = a.current.as_ref().is_some_and(|s| s.id == session_id);
            if current && a.generation == generation && accepted.seq > a.last_seq {
                a.accepted_seq = accepted.seq;
                if let Some(s) = a.current.as_mut() {
                    s.status = accepted.status;
                }

                a.set_phase(accepted.status);
                update_controls(&mut a);
            }
        }
    } else if status < 300 {
        let reply = json::<CommandResult>(resp).await;
        if app.borrow().auth_epoch != epoch {
            return;
        }
        if !matches!(&reply, Ok(r) if r.ok) {
            restore_composer(app, session_id, generation, text, docs);
        }
        if app.borrow().generation != generation {
            return;
        }
        match reply {
            Ok(result) => {
                notice_if_current(app, session_id, &reports::display(result));
                refresh_current(app, generation).await;
            }
            Err(e) => {
                notice_if_current(app, session_id, &locale::invalid_response(&e));
            }
        }
    } else if status == 401 {
        show_login(app);
    } else {
        let msg = error_text(resp).await;
        if app.borrow().auth_epoch != epoch {
            return;
        }
        if app.borrow().send_cancel != Some(generation) {
            restore_composer(app, session_id, generation, text, docs);
            if app.borrow().generation != generation {
                return;
            }
            notice_if_current(app, session_id, &msg);
        }
        if status == 409 {
            refresh_current(app, generation).await;
        }
    }
}

fn restore_composer(
    app: &Rc<RefCell<App>>,
    session_id: &str,
    generation: u64,
    text: &str,
    docs: &[attach::Attach],
) {
    let mut a = app.borrow_mut();
    if a.pending_drafts.get(session_id) != Some(&generation) {
        return;
    }
    if !a.current.as_ref().is_some_and(|s| s.id == session_id) {
        if a.sessions.borrow().iter().any(|s| s.id == session_id) {
            a.drafts
                .borrow_mut()
                .entry(session_id.to_owned())
                .or_insert_with(|| (text.to_owned(), docs.to_vec()));
        }
        return;
    }
    if !a.input.value().is_empty() || !a.uploads.borrow().is_empty() || a.upload_abort.is_some() {
        return;
    }
    a.input.set_value(text);
    a.send_arm.set(None);
    fit_input(&a.input);
    a.uploads.borrow_mut().extend_from_slice(docs);
    attach::render_attach_row(&a.attach_row, &a.uploads.borrow());
    update_controls(&mut a);
}

fn parse_px(value: &str) -> Option<f64> {
    value
        .trim()
        .strip_suffix("px")
        .and_then(|n| n.trim().parse::<f64>().ok())
        .filter(|n| n.is_finite() && *n > 0.0)
}

fn input_cap(line_height: f64, font_size: f64, padding_y: f64) -> f64 {
    let line = if line_height.is_finite() && line_height > 0.0 {
        line_height
    } else if font_size.is_finite() && font_size > 0.0 {
        font_size * INPUT_LINE_RATIO
    } else {
        INPUT_FONT_FALLBACK * INPUT_LINE_RATIO
    };
    (INPUT_MAX_LINES * line).ceil() + padding_y.max(0.0)
}

fn fit_input(input: &HtmlTextAreaElement) {
    let preserve = input
        .selection_end()
        .ok()
        .flatten()
        .filter(|&end| end < input.text_length())
        .map(|_| input.scroll_top());
    let style = input.style();
    let _ = style.set_property("height", "auto");
    let cap = win()
        .get_computed_style(input)
        .ok()
        .flatten()
        .map(|computed| {
            let px = |name: &str| {
                computed
                    .get_property_value(name)
                    .ok()
                    .as_deref()
                    .and_then(parse_px)
                    .unwrap_or(0.0)
            };
            input_cap(
                px("line-height"),
                px("font-size"),
                px("padding-top") + px("padding-bottom"),
            )
        })
        .unwrap_or_else(|| input_cap(0.0, 0.0, 0.0));
    let content = input.scroll_height();
    if content == 0 {
        return;
    }
    let capped = f64::from(content) > cap;
    let h = f64::from(content).min(cap);
    let _ = style.set_property("height", &format!("{h}px"));
    input.set_scroll_top(preserve.unwrap_or_else(|| scroll_target(content, cap as i32, capped)));
}

fn scroll_target(scroll_h: i32, client_h: i32, capped: bool) -> i32 {
    if capped && scroll_h > client_h {
        scroll_h
    } else {
        0
    }
}

fn refit_on(
    target: &web_sys::EventTarget,
    name: &str,
    app: &Rc<RefCell<App>>,
) -> Result<(), JsValue> {
    let app = app.clone();
    let cb = Closure::<dyn FnMut()>::new(move || {
        let input = app.borrow().input.clone();
        fit_input(&input);
    });
    target.add_event_listener_with_callback(name, cb.as_ref().unchecked_ref())?;
    cb.forget();
    Ok(())
}

fn reset_attach_input(doc: &Document) {
    if let Some(input) = doc
        .get_element_by_id(attach::ATTACH_INPUT_ID)
        .and_then(|e| e.dyn_into::<HtmlInputElement>().ok())
    {
        input.set_value("");
    }
}

fn command_choices(
    value: &str,
    commands: &[SlashCommandInfo],
    busy: bool,
) -> Vec<SlashCommandInfo> {
    let Some(rest) = value.strip_prefix('/') else {
        return Vec::new();
    };
    let query = rest.to_ascii_lowercase();
    if let Some((name, args)) = query.split_once(char::is_whitespace) {
        if !commands.iter().any(|cmd| cmd.name == name) {
            return Vec::new();
        }
        let options: &[&str] = match name {
            "reasoning" => forge_protocol::REASONING_EFFORTS,
            "model" => &[],
            _ => return Vec::new(),
        };
        return options
            .iter()
            .copied()
            .chain(std::iter::once("reset"))
            .filter(|option| option.starts_with(args.trim_start()))
            .map(|option| {
                let help = match option {
                    "reset" => locale::reset(),
                    "auto" => locale::automatic(),
                    _ => locale::global(),
                };
                SlashCommandInfo::new(&format!("{name} {option}"), "", help)
            })
            .collect();
    }
    commands
        .iter()
        .filter(|c| c.name.starts_with(&query))
        .filter(|c| !busy || outside_turn(&format!("/{}", c.name)))
        .take(12)
        .cloned()
        .collect()
}

fn update_palette(a: &mut App) {
    let items = command_choices(&a.input.value(), &a.commands, a.busy());
    if items.is_empty() {
        show(&a.palette, false);
        return;
    }
    let doc = a.doc.clone();
    let palette = a.palette.clone();
    palette.set_inner_html("");
    refresh_cbs(&a.palette_cbs, |cbs| {
        for c in items {
            let Ok(b) = el(&doc, "button", "pitem") else {
                return;
            };
            b.set_attribute("type", "button").ok();
            let label = if c.args.is_empty() {
                format!("/{}", c.name)
            } else {
                format!("/{} {}", c.name, c.args)
            };
            b.set_text_content(Some(&label));
            if let Ok(desc) = el(&doc, "span", "pdesc") {
                desc.set_text_content(Some(&c.description));
                let _ = b.append_child(&desc);
            }
            let app = app_rc();
            let insert = if c.args.is_empty() {
                format!("/{}", c.name)
            } else {
                format!("/{} ", c.name)
            };
            let cb = Closure::<dyn FnMut()>::new(move || {
                let mut a = app.borrow_mut();
                a.input.set_value(&insert);
                a.send_arm.set(None);
                update_controls(&mut a);
                fit_input(&a.input);
                show(&a.palette, false);
                let _ = a.input.focus();
                if insert.ends_with(' ') {
                    let app = app_rc();
                    spawn_local(async move { update_palette(&mut app.borrow_mut()) });
                }
            });
            let _ = b.add_event_listener_with_callback(
                "click",
                cb.as_ref().unchecked_ref::<js_sys::Function>(),
            );
            let _ = palette.append_child(&b);
            cbs.push(cb);
        }
    });
    show(&a.palette, true);
}

fn claim(in_flight: &Cell<bool>) -> bool {
    !in_flight.replace(true)
}

fn armed(arm: &Cell<f64>, now: f64, window: f64) -> bool {
    let t0 = arm.get();
    let hit = t0 != 0.0 && now >= t0 && now - t0 <= window;
    arm.set(if hit { 0.0 } else { now });
    hit
}

fn once_per_gesture(last: &Cell<(usize, f64)>, key: usize, now: f64, window: f64) -> bool {
    let (last_key, t0) = last.get();
    let go = key != last_key || now - t0 > window;
    if go {
        last.set((key, now));
    }
    go
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum EnterAction {
    Arm,
    Newline,
    Inert,
    Ignore,
}

fn enter_action(phase: TurnPhase, ctrl: bool, composing: bool) -> EnterAction {
    if composing {
        return EnterAction::Ignore;
    }
    if ctrl {
        return if phase == TurnPhase::Idle {
            EnterAction::Arm
        } else {
            EnterAction::Inert
        };
    }
    EnterAction::Newline
}

fn within_dedupe(t0: f64, now: f64) -> bool {
    now >= t0 && now - t0 <= TOGGLE_DEDUPE_MS
}

fn activate_details(app: &Rc<RefCell<App>>, target: &Element) -> bool {
    let now = js_sys::Date::now();
    let last = &mut app.borrow_mut().last_details;
    let hit = matches!(last.as_ref(), Some((prev, t0)) if prev.is_same_node(Some(target)) && within_dedupe(*t0, now));
    if hit {
        *last = None;
        return false;
    }
    *last = Some((target.clone(), now));
    true
}

fn has_selection() -> bool {
    win()
        .get_selection()
        .ok()
        .flatten()
        .is_some_and(|s| s.range_count() > 0 && !s.is_collapsed())
}

async fn create_project(app: Rc<RefCell<App>>, input: HtmlInputElement) {
    let name = input.value().trim().to_lowercase();
    if name.is_empty() {
        return;
    }
    input.set_value(&name);
    if !input.check_validity() {
        drawer_error(&app.borrow(), locale::project_name());
        return;
    }
    let body = serde_json::json!({ "name": name }).to_string();
    let epoch = app.borrow().auth_epoch;
    let result = post_json::<ProjectInfo>("/api/projects", body).await;
    if app.borrow().auth_epoch != epoch {
        return;
    }
    match result {
        Ok(_) => {
            if input.value() == name {
                input.set_value("");
            }
            if let Some(error) = app.borrow().doc.get_element_by_id("drawer-error") {
                error.set_text_content(None);
            }
            refresh_lists(app).await;
        }
        Err(e) if e.status == Some(401) => show_login(&app),
        Err(e) => {
            let a = app.borrow();
            drawer_error(&a, &locale::project_failed(&e.text));
        }
    }
}

fn install_handlers(app: &Rc<RefCell<App>>) -> Result<(), JsValue> {
    auth::install()?;
    files::install(app)?;
    let doc = app.borrow().doc.clone();

    for id in ["attach-btn", "send-btn"] {
        if let Some(btn) = doc.get_element_by_id(id) {
            let cb = Closure::<dyn FnMut(web_sys::Event)>::new(|ev: web_sys::Event| {
                ev.prevent_default();
            });
            btn.add_event_listener_with_callback("pointerdown", cb.as_ref().unchecked_ref())?;
            cb.forget();
        }
    }

    let login_form = doc.get_element_by_id("login-form").unwrap();
    {
        let app = app.clone();
        let cb = Closure::<dyn FnMut(web_sys::Event)>::new(move |ev: web_sys::Event| {
            ev.prevent_default();
            let epoch = {
                let mut a = app.borrow_mut();
                if a.login_pending {
                    return;
                }
                a.login_pending = true;
                a.auth_epoch += 1;
                a.auth_epoch
            };
            let app = app.clone();
            spawn_local(async move {
                do_login(app.clone(), epoch).await;
                let mut a = app.borrow_mut();
                if a.auth_epoch == epoch {
                    a.login_pending = false;
                }
            });
        });
        login_form.add_event_listener_with_callback("submit", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }

    {
        let form = doc.get_element_by_id("input-form").unwrap();
        let cb = Closure::<dyn FnMut(web_sys::Event)>::new(move |ev: web_sys::Event| {
            ev.prevent_default();
        });
        form.add_event_listener_with_callback("submit", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    {
        let app = app.clone();
        let send = app.borrow().send.clone();
        let cb = Closure::<dyn FnMut(web_sys::Event)>::new(move |ev: web_sys::Event| {
            ev.prevent_default();
            if app.borrow().confirm_send(false) {
                spawn_local(on_send(app.clone()));
            }
        });
        send.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }

    {
        let app = app.clone();
        let input = app.borrow().input.clone();
        let cb = Closure::<dyn FnMut(web_sys::Event)>::new(move |_ev: web_sys::Event| {
            app.borrow().send_arm.set(None);
            {
                let a = app.borrow();
                fit_input(&a.input);
            }
            let mut a = app.borrow_mut();
            update_palette(&mut a);
            if a.busy() {
                update_controls(&mut a);
            }
        });
        input.add_event_listener_with_callback("input", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    {
        let app = app.clone();
        let input = app.borrow().input.clone();
        let cb =
            Closure::<dyn FnMut(web_sys::KeyboardEvent)>::new(move |ev: web_sys::KeyboardEvent| {
                if ev.key() != "Enter" {
                    return;
                }
                let action = enter_action(
                    composer_phase(&app.borrow()),
                    ev.ctrl_key() || ev.meta_key(),
                    ev.is_composing() || ev.key_code() == 229,
                );
                match action {
                    EnterAction::Ignore | EnterAction::Newline => {}
                    EnterAction::Inert => ev.prevent_default(),
                    EnterAction::Arm => {
                        ev.prevent_default();
                        if !ev.repeat() && app.borrow().confirm_send(true) {
                            spawn_local(on_send_key(app.clone()));
                        }
                    }
                }
            });
        input.add_event_listener_with_callback("keydown", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }

    {
        let app = app.clone();
        let arm = Rc::new(Cell::new(0.0f64));
        let cb = Closure::<dyn FnMut()>::new(move || {
            if !armed(&arm, js_sys::Date::now(), DOUBLE_TAP_MS) {
                return;
            }
            let open = app.borrow().drawer.has_attribute("hidden");
            set_drawer(&app, open);
            if open {
                let epoch = app.borrow().lists_epoch.get() + 1;
                app.borrow().lists_epoch.set(epoch);
                let app = app.clone();
                spawn_local(async move {
                    sleep_ms(310).await;
                    if app.borrow().lists_epoch.get() != epoch
                        || app.borrow().drawer.has_attribute("hidden")
                        || app.borrow().files.borrow().active
                    {
                        return;
                    }
                    refresh_lists(app).await;
                });
            }
        });
        for id in ["drawer-btn", "open-projects"] {
            if let Some(button) = doc.get_element_by_id(id) {
                button.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
            }
        }
        cb.forget();
    }
    {
        let app = app.clone();
        let scrim = app.borrow().scrim.clone();
        let cb = Closure::<dyn FnMut()>::new(move || set_drawer(&app, false));
        scrim.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    {
        let app = app.clone();
        let cb = Closure::<dyn FnMut()>::new(move || set_drawer(&app, false));
        let btn = doc.get_element_by_id("drawer-close").unwrap();
        btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    {
        let app = app.clone();
        let cb =
            Closure::<dyn FnMut(web_sys::KeyboardEvent)>::new(move |ev: web_sys::KeyboardEvent| {
                if ev.repeat()
                    && matches!(ev.key().as_str(), "Enter" | " ")
                    && ev
                        .target()
                        .is_some_and(|target| target.is_instance_of::<HtmlButtonElement>())
                {
                    ev.prevent_default();
                    return;
                }
                if ev.key() != "Escape" || ev.repeat() || ev.is_composing() {
                    return;
                }
                {
                    let a = app.borrow();
                    if let Some(req_id) = a.pending_perm.clone() {
                        drop(a);
                        ev.prevent_default();
                        let app2 = app.clone();
                        spawn_local(async move { respond_permission(app2, req_id, None).await });
                        return;
                    }
                    if a.drawer.has_attribute("hidden") {
                        return;
                    }
                    if a.files.borrow().active && files::dismiss_options(&a) {
                        ev.prevent_default();
                        return;
                    }
                }
                ev.prevent_default();
                set_drawer(&app, false);
            });
        doc.add_event_listener_with_callback("keydown", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }

    {
        let app = app.clone();
        let cb = Closure::<dyn FnMut()>::new(move || {
            let app = app.clone();
            let (epoch, stream) = {
                let mut a = app.borrow_mut();
                stop_stream(&mut a);
                (a.auth_epoch, a.stream_epoch)
            };
            spawn_local(async move {
                let result = fetch_action("POST", "/api/logout", Some("{}".into())).await;
                if app.borrow().auth_epoch != epoch {
                    return;
                }
                match result {
                    Ok(()) => auth::logged_out(&app),
                    Err(e) if e.status == Some(401) => {
                        auth::logged_out(&app);
                        app.borrow()
                            .login_err
                            .set_text_content(Some(locale::sign_in_again()));
                    }
                    Err(e) => {
                        let message = match e.status {
                            Some(status) => locale::logout_http(status),
                            None => locale::logout_failed(&e.text),
                        };
                        drawer_error(&app.borrow(), &message);
                        if app.borrow().stream_epoch == stream {
                            reconnect_now(&app, None);
                        }
                    }
                }
            });
        });
        let btn = doc.get_element_by_id("logout-btn").unwrap();
        btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }

    {
        let cb = Closure::<dyn FnMut(web_sys::Event)>::new(move |ev: web_sys::Event| {
            ev.prevent_default();
        });
        let form = doc.get_element_by_id("new-project-form").unwrap();
        form.add_event_listener_with_callback("submit", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    {
        let app = app.clone();
        let busy = Rc::new(Cell::new(false));
        let cb = Closure::<dyn FnMut(web_sys::Event)>::new(move |ev: web_sys::Event| {
            ev.prevent_default();
            if busy.replace(true) {
                return;
            }
            let doc = app.borrow().doc.clone();
            let app2 = app.clone();
            let busy = busy.clone();
            spawn_local(async move {
                if let Some(input) = doc
                    .get_element_by_id("new-project")
                    .and_then(|e| e.dyn_into::<HtmlInputElement>().ok())
                {
                    create_project(app2, input).await;
                }
                busy.set(false);
            });
        });
        let add = doc.get_element_by_id("new-project-add").unwrap();
        add.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }

    {
        let app = app.clone();
        let arm = Rc::new(Cell::new(0.0f64));
        let cb = Closure::<dyn FnMut()>::new(move || {
            {
                let a = app.borrow();
                if a.busy() || a.sending.is_some() {
                    arm.set(0.0);
                    return;
                }
            }
            if !armed(&arm, js_sys::Date::now(), DOUBLE_TAP_MS) {
                return;
            }
            if let Ok(Some(selection)) = win().get_selection() {
                let _ = selection.remove_all_ranges();
            }
            if let Some(input) = app.borrow().doc.get_element_by_id(attach::ATTACH_INPUT_ID)
                && let Ok(input) = input.dyn_into::<HtmlInputElement>()
            {
                input.click();
            }
        });
        let btn = doc.get_element_by_id("attach-btn").unwrap();
        btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    {
        let app = app.clone();
        let cb = Closure::<dyn FnMut(web_sys::Event)>::new(move |_ev: web_sys::Event| {
            let app = app.clone();
            spawn_local(async move {
                let (generation, signal, uploads) = {
                    let mut a = app.borrow_mut();
                    if a.busy() || a.sending.is_some() {
                        reset_attach_input(&a.doc);
                        append_notice(&a, locale::upload_busy());
                        return;
                    }
                    attach::enqueue(&a.doc.clone(), &mut a.upload_queue);
                    if a.upload_abort.is_some() || a.upload_queue.is_empty() {
                        return;
                    }
                    let Ok(ctrl) = AbortController::new() else {
                        a.upload_queue.clear();
                        append_notice(&a, locale::invalid_document());
                        return;
                    };
                    let signal = ctrl.signal();
                    a.upload_abort = Some(ctrl);
                    a.send_arm.set(None);
                    update_controls(&mut a);
                    (a.generation, signal, a.uploads.clone())
                };
                loop {
                    let (files, limits) = {
                        let mut a = app.borrow_mut();
                        (std::mem::take(&mut a.upload_queue), a.prompt_limits)
                    };
                    let (docs, errors) =
                        attach::ingest_files(files, &uploads, &signal, limits).await;
                    let mut a = app.borrow_mut();
                    if a.generation != generation {
                        return;
                    }
                    for e in errors {
                        attach::attach_error(&a.messages, &e);
                    }
                    if !docs.is_empty() {
                        if a.attach_row
                            .insert_adjacent_html("beforeend", &attach::attach_row_html(&docs))
                            .is_ok()
                        {
                            uploads.borrow_mut().extend(docs);
                        } else {
                            attach::attach_error(&a.messages, locale::invalid_document());
                        }
                    }
                    if a.upload_queue.is_empty() {
                        if let Some(ctrl) = a.upload_abort.take() {
                            ctrl.abort();
                        }
                        update_controls(&mut a);
                        break;
                    }
                }
            });
        });
        let input = doc.get_element_by_id(attach::ATTACH_INPUT_ID).unwrap();
        input.add_event_listener_with_callback("change", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    {
        let app = app.clone();
        let row = app.borrow().attach_row.clone();
        let cb = Closure::<dyn FnMut(web_sys::Event)>::new(move |ev: web_sys::Event| {
            let Some(target) = ev.target().and_then(|t| t.dyn_into::<Element>().ok()) else {
                return;
            };
            if ev.type_() == "click" && !target.class_list().contains("af-x") {
                return;
            }
            let Ok(Some(card)) = target.closest(".af") else {
                return;
            };
            let a = app.borrow();
            let Ok(index) = usize::try_from(attach::card_index(&a.attach_row, &card)) else {
                return;
            };
            ev.prevent_default();
            if !once_per_gesture(&a.last_removal, index, js_sys::Date::now(), DOUBLE_TAP_MS) {
                return;
            }
            let mut uploads = a.uploads.borrow_mut();
            if index < uploads.len() {
                a.send_arm.set(None);
                uploads.remove(index);
                card.remove();
            }
        });
        for event in ["click", "dblclick"] {
            row.add_event_listener_with_callback(event, cb.as_ref().unchecked_ref())?;
        }
        cb.forget();
    }
    {
        let messages = app.borrow().messages.clone();
        let current = app.clone();
        let scrolled = Closure::<dyn FnMut(web_sys::Event)>::new(move |ev: web_sys::Event| {
            let a = current.borrow();
            if let Some(turn) = &a.turn
                && let Some(target) = ev.target().and_then(|t| t.dyn_into::<Element>().ok())
                && target != a.messages
            {
                render::track_scroll(turn, &target);
            }
        });
        messages.add_event_listener_with_callback_and_bool(
            "scroll",
            scrolled.as_ref().unchecked_ref(),
            true,
        )?;
        scrolled.forget();
        let cb = {
            let app = app.clone();
            Closure::<dyn FnMut(web_sys::Event)>::new(move |ev: web_sys::Event| {
                let Some(target) = ev.target().and_then(|t| t.dyn_into::<Element>().ok()) else {
                    return;
                };
                if target.class_list().contains("older-history") {
                    spawn_local(load_older(app.clone()));
                    return;
                }
                if target.class_list().contains("cb") {
                    let a = app.borrow();
                    COPY_CB.with(|c| {
                        if let Some(cb) = c.borrow().as_ref() {
                            render::copy_code(&target, &a.messages, cb);
                        }
                    });
                    return;
                }
                if let Ok(Some(summary)) = target.closest("summary")
                    && let Ok(Some(details)) = summary.closest("details")
                {
                    if !activate_details(&app, &details) {
                        ev.prevent_default();
                    }
                    return;
                }
                if let Ok(Some(pre)) = target.closest("pre.clamped") {
                    if target.closest("a, button").ok().flatten().is_some() || has_selection() {
                        return;
                    }
                    toggle_code(&app, &pre);
                    return;
                }
                if let Ok(Some(msg)) = target.closest(".msg.user.clamped") {
                    if target.closest("a, button").ok().flatten().is_some() || has_selection() {
                        return;
                    }
                    toggle_expanded(&msg);
                }
            })
        };
        messages.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
        cb.forget();

        let app2 = app_rc();
        let cb = {
            Closure::<dyn FnMut(web_sys::KeyboardEvent)>::new(move |ev: web_sys::KeyboardEvent| {
                if ev.key() != "Enter" && ev.key() != " " {
                    return;
                }
                let Some(target) = ev.target().and_then(|t| t.dyn_into::<Element>().ok()) else {
                    return;
                };
                if let Ok(Some(summary)) = target.closest("summary")
                    && let Ok(Some(details)) = summary.closest("details")
                {
                    ev.prevent_default();
                    if !ev.repeat() && activate_details(&app2, &details) {
                        toggle_details(&details);
                    }
                    return;
                }
                if let Ok(Some(msg)) = target.closest(".msg.user.clamped") {
                    ev.prevent_default();
                    if !ev.repeat() {
                        toggle_expanded(&msg);
                    }
                    return;
                }
                if let Ok(Some(pre)) = target.closest("pre.clamped") {
                    ev.prevent_default();
                    if !ev.repeat() {
                        toggle_code(&app2, &pre);
                    }
                }
            })
        };
        messages.add_event_listener_with_callback("keydown", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }

    {
        let app = app.clone();
        let cb = Closure::<dyn FnMut()>::new(move || {
            let hidden = app.borrow().doc.hidden();
            if hidden {
                let mut a = app.borrow_mut();
                if let Some(turn) = &a.turn {
                    turn.borrow_mut().clear_fade();
                }
                stop_stream(&mut a);
            } else {
                auth::resume(&app);
            }
        });
        doc.add_event_listener_with_callback("visibilitychange", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    {
        let app = app.clone();
        let cb = Closure::<dyn FnMut()>::new(move || auth::resume(&app));
        win().add_event_listener_with_callback("online", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }

    if let Ok(window) = win().dyn_into::<web_sys::EventTarget>() {
        refit_on(&window, "resize", app)?;
    }
    timeline::install(app)?;
    fit_input(&app.borrow().input);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn a_resolved_request_never_reaches_the_front_of_the_queue() {
        let mut q = VecDeque::new();
        let choice = PermissionChoice::new("allow", "Yes", "allow");
        q.push_back(("b".to_owned(), "second".to_owned(), vec![choice.clone()]));
        q.push_back(("c".to_owned(), "third".to_owned(), vec![choice]));
        drop_queued(&mut q, "b");
        assert_eq!(q.len(), 1);
        assert_eq!(q[0].0, "c");
        drop_queued(&mut q, "missing");
        assert_eq!(q.len(), 1);
        drop_queued(&mut q, "c");
        assert!(q.is_empty());
    }

    #[test]
    fn char_head_never_splits_a_char() {
        let text = "€".repeat(300);
        assert!(!text.is_char_boundary(200));
        let head = char_head(&text, 200);
        assert_eq!(head.chars().count(), 200);
        assert_eq!(head, "€".repeat(200));
        assert_eq!(head.len(), 600);
    }

    #[test]
    fn char_head_keeps_short_and_ascii_text() {
        assert_eq!(char_head("ok", 200), "ok");
        assert_eq!(char_head(&"a".repeat(500), 200), "a".repeat(200));
    }

    struct Tracked(Rc<Cell<usize>>);

    impl Drop for Tracked {
        fn drop(&mut self) {
            self.0.set(self.0.get() + 1);
        }
    }

    #[test]
    fn pill_project_cuts_abruptly_at_sixteen_chars() {
        assert_eq!(pill_project(&"a".repeat(40)), "a".repeat(16));
        assert_eq!(pill_project(&"b".repeat(16)), "b".repeat(16));
        assert_eq!(pill_project(&"c".repeat(17)), "c".repeat(16));
        let multibyte = "é".repeat(17);
        let cut = pill_project(&multibyte);
        assert_eq!(cut.chars().count(), 16);
        assert_eq!(cut, "é".repeat(16));
    }

    #[test]
    fn diagnostics_and_global_preferences_can_be_sent_during_a_turn() {
        for name in [
            "/context",
            "/STATUS",
            " /diff ",
            "/MODEL org/id",
            "/reasoning max",
            "/model",
        ] {
            assert!(outside_turn(name));
        }
        for text in [
            "/yolo",
            "/readonly",
            "/stresstest",
            "/context file",
            "/models",
            "/reasoningX",
            "message",
        ] {
            assert!(!outside_turn(text));
        }
    }

    #[test]
    fn reasoning_choices_follow_the_prefix_and_offer_reset() {
        let commands = [
            SlashCommandInfo::new("reasoning", "[level]", ""),
            SlashCommandInfo::new("model", "[ID]", ""),
        ];
        let options = command_choices("/reasoning ma", &commands, true);
        assert_eq!(options.len(), 1);
        assert_eq!(options[0].name, "reasoning max");
        assert_eq!(
            command_choices("/model ", &commands, false)[0].name,
            "model reset"
        );
        assert!(command_choices("/model org/id", &commands, false).is_empty());
        assert!(command_choices("/reasoning ", &[], false).is_empty());
    }

    #[test]
    fn usage_line_reads_prompt_and_completion() {
        assert_eq!(usage_line((120, 34)), "in 120 · out 34");
        assert_eq!(usage_line((0, 0)), "in — · out —");
        assert_eq!(usage_line((u32::MAX, 1)), "in 4294967295 · out 1");
    }

    #[test]
    fn menu_logo_describes_project_access() {
        for (access, state, hint) in [
            (AccessPolicy::Ask, "ask", "approval"),
            (AccessPolicy::ReadOnly, "read_only", "Read-only"),
            (AccessPolicy::Auto, "auto", "YOLO"),
        ] {
            let (value, aria) = menu_access(access);
            assert_eq!(value, state);
            assert!(aria.contains(hint));
        }
    }

    #[test]
    fn split_documents_without_attachments_keeps_the_text_whole() {
        let (prompt, docs) = split_documents("hello\n\nsecond paragraph");
        assert_eq!(prompt, "hello\n\nsecond paragraph");
        assert!(docs.is_empty());

        let stray = "close [/document]\n\n[document: x]\nmissing closer";
        assert_eq!(split_documents(stray), (stray, Vec::new()));
    }

    #[test]
    fn literal_document_example_keeps_the_real_attachment_body_hidden() {
        let question =
            "Read this example:\n\n[document: note]\nexample\n[/document]\nNext question";
        let text = format!("{question}\n\n[document: real.txt]\nPRIVATE BODY\n[/document]");
        assert_eq!(split_documents(&text), (question, vec![("real.txt", true)]));
    }

    #[test]
    fn document_header_in_body_is_not_a_second_attachment() {
        let text = "q\n\n[document: real.txt]\nA\n\n[document: example]\nB\n[/document]";
        assert_eq!(split_documents(text), ("q", vec![("real.txt", true)]));
    }

    #[test]
    fn split_documents_reads_one_document() {
        let (prompt, docs) = split_documents("hello\n\n[document: a.md]\nbody\n[/document]");
        assert_eq!(prompt, "hello");
        assert_eq!(docs, vec![("a.md", true)]);
    }

    #[test]
    fn split_documents_survives_an_empty_prompt() {
        let (prompt, docs) = split_documents("\n\n[document: a.md]\nA\n[/document]");
        assert_eq!(prompt, "");
        assert_eq!(docs, vec![("a.md", true)]);
    }

    #[test]
    fn split_documents_marks_an_empty_body() {
        let (prompt, docs) = split_documents("hello\n\n[document: a.md]\n\n[/document]");
        assert_eq!(prompt, "hello");
        assert_eq!(docs, vec![("a.md", false)]);

        let blank = "hello\n\n[document: a.md]\n  \n\n[/document]";
        assert_eq!(split_documents(blank).1, vec![("a.md", false)]);
    }

    #[test]
    fn split_documents_reads_three_mixed_documents() {
        let text = "hi\n\n[document: a.md]\nA\n[/document]\n\n[document: b.md]\n\n[/document]\n\n\
                    [document: c.pdf]\nC\n[/document]";
        assert_eq!(
            split_documents(text),
            (
                "hi",
                vec![("a.md", true), ("b.md", false), ("c.pdf", true),]
            )
        );
    }

    #[test]
    fn split_documents_keeps_brackets_in_a_name() {
        let (prompt, docs) = split_documents("q\n\n[document: a]b.txt]\nbody\n[/document]");
        assert_eq!(prompt, "q");
        assert_eq!(docs, vec![("a]b.txt", true)]);
    }

    #[test]
    fn a_body_that_mentions_the_terminator_does_not_swallow_the_next_document() {
        let text = "q\n\n[document: a.md]\nx [/document] y\n[/document]\n\n\
                    [document: b.md]\nB\n[/document]";
        assert_eq!(
            split_documents(text),
            ("q", vec![("a.md", true), ("b.md", true),])
        );
    }

    #[test]
    fn split_documents_handles_crlf_bodies() {
        let filled = "question\r\n\n\n[document: a.md]\nline1\r\nline2\r\n\n[/document]";
        assert_eq!(
            split_documents(filled),
            ("question\r\n", vec![("a.md", true)])
        );

        let blank = "question\n\n[document: a.md]\n\r\n\n[/document]";
        assert_eq!(split_documents(blank), ("question", vec![("a.md", false)]));
    }

    #[test]
    fn compose_then_split_round_trips_the_prompt() {
        let docs = vec![
            attach::Attach::new("a.md".into(), "A".into(), 0),
            attach::Attach::new("b.md".into(), "\r\n".into(), 0),
        ];
        let mut out = String::new();
        attach::compose("hello", &docs, &mut out);
        assert_eq!(
            split_documents(&out),
            ("hello", vec![("a.md", true), ("b.md", false)])
        );
    }

    #[test]
    fn the_chat_never_prints_a_document_body() {
        let text = "hi\n\n[document: a.md]\nSECRET BODY\n[/document]\n\n\
                    [document: b.md]\n\n[/document]";
        let (prompt, docs) = split_documents(text);
        assert_eq!(prompt, "hi");
        assert_eq!(docs, [("a.md", true), ("b.md", false)]);
        assert_ne!(document_status(true), document_status(false));
    }

    #[test]
    fn a_stale_send_marker_never_blocks_the_composer() {
        struct Probe(u64, Option<u64>);
        impl Probe {
            fn reconcile(&mut self) {
                if self.1.is_some_and(|g| g != self.0) {
                    self.1 = None;
                }
            }
            fn busy(&self) -> bool {
                self.1.is_some()
            }
        }
        let mut probe = Probe(7, Some(3));
        probe.reconcile();
        assert!(!probe.busy());
        let mut live = Probe(7, Some(7));
        live.reconcile();
        assert!(live.busy());
    }

    #[test]
    fn the_send_button_never_loses_its_classes() {
        for (phase, sending, unavailable) in [
            (TurnPhase::Idle, false, false),
            (TurnPhase::Running, false, false),
            (TurnPhase::WaitingPermission, false, false),
            (TurnPhase::Idle, true, false),
            (TurnPhase::Idle, false, true),
        ] {
            let view = send_view(phase, sending, unavailable);
            let parts: Vec<&str> = view.class.split(' ').collect();
            assert_eq!(parts.len(), 3, "{}", view.class);
            assert_eq!(parts[0], "cbtn");
            assert_eq!(parts[1], "send");
            assert!(
                matches!(parts[2], "idle" | "running" | "waiting"),
                "{}",
                view.class
            );
            assert!(!view.aria.is_empty());
        }
    }

    #[test]
    fn the_send_states_read_for_a_screen_reader() {
        assert_eq!(send_view(TurnPhase::Idle, false, false).aria, "Send");
        assert_eq!(
            send_view(TurnPhase::Running, false, false).aria,
            "Stop response"
        );
        assert_eq!(
            send_view(TurnPhase::WaitingPermission, false, false).aria,
            "Stop response"
        );
        assert!(!send_view(TurnPhase::Running, false, false).disabled);

        let sending = send_view(TurnPhase::Idle, true, false);
        assert_eq!(sending.class, "cbtn send running", "two states, no third");
        assert!(!sending.disabled, "an in-flight send stays cancellable");
        assert_eq!(sending.aria, "Stop response");

        let unavailable = send_view(TurnPhase::Idle, false, true);
        assert_eq!(unavailable.class, "cbtn send idle");
        assert!(unavailable.disabled);
        assert_eq!(unavailable.aria, "No session selected");
    }

    #[test]
    fn parse_px_reads_computed_lengths() {
        assert_eq!(parse_px("22.4px"), Some(22.4));
        assert_eq!(parse_px(" 16px "), Some(16.0));
        assert_eq!(parse_px("normal"), None);
        assert_eq!(parse_px("0px"), None);
        assert_eq!(parse_px(""), None);
        assert_eq!(parse_px("NaNpx"), None);
    }

    #[test]
    fn the_textarea_cap_is_three_measured_lines() {
        assert_eq!(input_cap(22.4, 16.0, 0.0), 68.0);
        assert_eq!(input_cap(20.0, 16.0, 0.0), 60.0);
        assert_eq!(input_cap(0.0, 16.0, 0.0), 68.0);
        assert_eq!(input_cap(f64::NAN, 10.0, 0.0), 42.0);
        assert_eq!(input_cap(0.0, 0.0, 0.0), 68.0);
    }

    #[test]
    fn the_textarea_cap_includes_its_vertical_padding() {
        assert_eq!(input_cap(22.4, 16.0, 22.0), 90.0);
        assert_eq!(input_cap(22.4, 16.0, 6.0), 74.0);
        assert_eq!(input_cap(0.0, 16.0, 22.0), 90.0);
        assert_eq!(input_cap(0.0, 0.0, 22.0), 90.0);
        assert_eq!(input_cap(22.4, 16.0, f64::NAN), 68.0);
        assert_eq!(input_cap(22.4, 16.0, -11.0), 68.0);
    }

    #[test]
    fn a_capped_textarea_scrolls_to_its_newest_line() {
        assert_eq!(scroll_target(300, 112, true), 300, "six lines clamp down");
        assert_eq!(scroll_target(113, 112, true), 113, "one pixel over");
        assert_eq!(scroll_target(112, 112, true), 0, "exactly the cap");
        assert_eq!(scroll_target(22, 22, false), 0, "one line stays at the top");
        assert_eq!(
            scroll_target(30, 28, false),
            0,
            "a short field never scrolls, even when a border steals 2 px"
        );
    }

    #[test]
    fn a_plain_enter_always_inserts_a_newline() {
        for phase in [
            TurnPhase::Idle,
            TurnPhase::Running,
            TurnPhase::WaitingPermission,
        ] {
            assert_eq!(
                enter_action(phase, false, false),
                EnterAction::Newline,
                "{phase:?}"
            );
        }
    }

    #[test]
    fn ctrl_enter_only_arms_the_send_while_the_turn_is_idle() {
        let waiting = TurnPhase::WaitingPermission;
        assert_eq!(enter_action(TurnPhase::Idle, true, false), EnterAction::Arm);
        assert_eq!(
            enter_action(TurnPhase::Running, true, false),
            EnterAction::Inert
        );
        assert_eq!(enter_action(waiting, true, false), EnterAction::Inert);
    }

    #[test]
    fn enter_never_fires_during_an_ime_composition() {
        for phase in [
            TurnPhase::Idle,
            TurnPhase::Running,
            TurnPhase::WaitingPermission,
        ] {
            for ctrl in [false, true] {
                assert_eq!(
                    enter_action(phase, ctrl, true),
                    EnterAction::Ignore,
                    "{phase:?} ctrl={ctrl}"
                );
            }
        }
    }

    #[test]
    fn a_send_needs_two_taps_within_the_window() {
        let arm = Cell::new(0.0f64);
        assert!(!armed(&arm, 1000.0, DOUBLE_TAP_MS));
        assert!(armed(&arm, 1400.0, DOUBLE_TAP_MS), "exactly 400 ms fires");
        assert!(
            !armed(&arm, 1500.0, DOUBLE_TAP_MS),
            "a consumed arm re-arms"
        );
        assert!(armed(&arm, 1900.0, DOUBLE_TAP_MS));
    }

    #[test]
    fn a_stale_arm_expires() {
        let arm = Cell::new(0.0f64);
        assert!(!armed(&arm, 1000.0, 400.0));
        assert!(!armed(&arm, 1400.1, 400.0));
        assert!(armed(&arm, 1800.0, 400.0));
    }

    #[test]
    fn a_backwards_clock_disarms_the_gesture() {
        let arm = Cell::new(0.0f64);
        assert!(!armed(&arm, 1000.0, 400.0));
        assert!(!armed(&arm, 900.0, 400.0));
        assert!(armed(&arm, 1200.0, 400.0));
    }

    #[test]
    fn a_card_removal_fires_once_per_gesture() {
        let last = Cell::new((usize::MAX, f64::NEG_INFINITY));
        assert!(once_per_gesture(&last, 0, 1000.0, 400.0));
        assert!(!once_per_gesture(&last, 0, 1200.0, 400.0));
        assert!(!once_per_gesture(&last, 0, 1400.0, 400.0));
        assert!(once_per_gesture(&last, 0, 1400.1, 400.0));
        assert!(
            once_per_gesture(&last, 1, 1450.0, 400.0),
            "a different card is its own gesture"
        );
        assert!(!once_per_gesture(&last, 1, 1500.0, 400.0));
    }

    fn summary(id: &str, updated_at: u64) -> SessionSummary {
        SessionSummary {
            id: id.to_owned(),
            project: "p".to_owned(),
            title: id.to_owned(),
            status: TurnPhase::Idle,
            created_at: 1,
            updated_at,
            last_seq: 0,
            turns: 0,
            access: AccessPolicy::Ask,
        }
    }

    fn ids(rows: Vec<&SessionSummary>) -> Vec<String> {
        rows.into_iter().map(|s| s.id.clone()).collect()
    }

    #[test]
    fn recent_sessions_without_a_current_shows_the_three_newest() {
        let all = vec![
            summary("a", 10),
            summary("b", 30),
            summary("c", 20),
            summary("d", 40),
        ];
        assert_eq!(ids(recent_sessions(&all, None)), ["d", "b", "c"]);
    }

    #[test]
    fn recent_sessions_puts_a_newest_current_first() {
        let all = vec![summary("a", 10), summary("b", 30), summary("c", 20)];
        assert_eq!(ids(recent_sessions(&all, Some("b"))), ["b", "c", "a"]);
    }

    #[test]
    fn recent_sessions_puts_an_oldest_current_first() {
        let all = vec![
            summary("a", 10),
            summary("b", 30),
            summary("c", 20),
            summary("d", 40),
        ];
        assert_eq!(ids(recent_sessions(&all, Some("a"))), ["a", "d", "b"]);
    }

    #[test]
    fn reasoning_limit_respects_utf16_and_scalar_boundaries() {
        assert_eq!(utf16_prefix("é🙂z", 2), ("é", 1));
        assert_eq!(utf16_prefix("é🙂z", 3), ("é🙂", 3));
        assert_eq!(utf16_prefix("é🙂z", 4), ("é🙂z", 4));
    }

    #[test]
    fn tool_snapshots_stay_bounded_across_rewrites() {
        let mut text = String::new();
        assert_eq!(apply_tool_snapshot(&mut text, "abc"), Some(0));
        assert_eq!(apply_tool_snapshot(&mut text, "abcd"), Some(3));
        assert_eq!(apply_tool_snapshot(&mut text, "abc"), Some(0));
        assert_eq!(apply_tool_snapshot(&mut text, "abc"), None);
        let big = format!("{}🙂", "a".repeat(TOOL_TEXT_MAX - 1));
        assert_eq!(apply_tool_snapshot(&mut text, &big), Some(0));
        assert!(text.ends_with("[output truncated]"));
        assert_eq!(apply_tool_snapshot(&mut text, &format!("{big}extra")), None);
        assert_eq!(
            apply_tool_snapshot(&mut text, &"b".repeat(TOOL_TEXT_MAX * 2)),
            Some(0)
        );
        assert!(text.len() < TOOL_TEXT_MAX + 64);
        assert_eq!(apply_tool_snapshot(&mut text, "done"), Some(0));
        assert_eq!(text, "done");
    }

    #[test]
    fn recent_sessions_keeps_short_lists_whole() {
        assert!(recent_sessions(&[], None).is_empty());
        assert!(recent_sessions(&[], Some("a")).is_empty());
        let one = vec![summary("a", 10)];
        assert_eq!(ids(recent_sessions(&one, None)), ["a"]);
        assert_eq!(ids(recent_sessions(&one, Some("a"))), ["a"]);
        assert_eq!(ids(recent_sessions(&one, Some("missing"))), ["a"]);
        let two = vec![summary("a", 10), summary("b", 20)];
        assert_eq!(ids(recent_sessions(&two, Some("a"))), ["a", "b"]);
        assert_eq!(ids(recent_sessions(&two, None)), ["b", "a"]);
    }

    #[test]
    fn recent_sessions_caps_at_three_and_never_repeats_the_current() {
        let all: Vec<SessionSummary> = (0..5).map(|i| summary(&format!("s{i}"), i)).collect();
        assert_eq!(ids(recent_sessions(&all, None)), ["s4", "s3", "s2"]);
        assert_eq!(ids(recent_sessions(&all, Some("s4"))), ["s4", "s3", "s2"]);
        assert_eq!(ids(recent_sessions(&all, Some("s0"))), ["s0", "s4", "s3"]);
        let dup = vec![summary("s4", 4), summary("s4", 4), summary("s3", 3)];
        assert_eq!(ids(recent_sessions(&dup, Some("s4"))), ["s4", "s3"]);
    }

    #[test]
    fn recent_sessions_breaks_ties_by_id() {
        let all = vec![
            summary("d", 7),
            summary("b", 7),
            summary("c", 7),
            summary("a", 7),
        ];
        assert_eq!(ids(recent_sessions(&all, None)), ["a", "b", "c"]);
        assert_eq!(ids(recent_sessions(&all, Some("d"))), ["d", "a", "b"]);
        assert_eq!(ids(recent_sessions(&all, Some("b"))), ["b", "a", "c"]);
    }

    #[test]
    fn project_sessions_are_newest_first_and_scoped() {
        let mut other = summary("b", 5);
        other.project = "other".to_owned();
        let mut newer = summary("c", 3);
        newer.project = "other".to_owned();
        let all = vec![summary("a", 1), other, newer];
        assert_eq!(ids(project_sessions(&all, "p")), ["a"]);
        assert_eq!(ids(project_sessions(&all, "other")), ["b", "c"]);
        assert!(project_sessions(&all, "missing").is_empty());
    }

    #[test]
    fn a_state_snapshot_restores_only_on_a_matching_count() {
        assert_eq!(
            restore_plan(3, &[true, false, true]),
            Some(&[true, false, true][..])
        );
        assert_eq!(restore_plan(4, &[true, false, true]), None);
        assert_eq!(restore_plan(2, &[true, false, true]), None);
        assert_eq!(restore_plan(0, &[]), Some(&[][..]));
        assert_eq!(restore_plan(1, &[]), None);
    }

    #[test]
    fn a_second_activation_inside_the_window_is_collapsed() {
        assert!(within_dedupe(1000.0, 1000.0));
        assert!(within_dedupe(1000.0, 1150.0));
        assert!(within_dedupe(1000.0, 1300.0), "exactly 300 ms is inside");
        assert!(!within_dedupe(1000.0, 1300.1), "a later click is its own");
        assert!(
            !within_dedupe(1000.0, 999.9),
            "a backwards clock never hits"
        );
    }

    #[test]
    fn a_row_that_is_gone_hands_focus_to_its_nearest_neighbour() {
        assert_eq!(nearest_row(0, 3), Some(0));
        assert_eq!(nearest_row(1, 3), Some(1));
        assert_eq!(nearest_row(2, 3), Some(2));
        assert_eq!(nearest_row(2, 2), Some(1), "the last row was deleted");
        assert_eq!(nearest_row(5, 2), Some(1), "a shrunk list clamps");
        assert_eq!(
            nearest_row(0, 0),
            None,
            "an empty list falls back to the container"
        );
        assert_eq!(nearest_row(3, 0), None);
    }

    #[test]
    fn a_second_project_add_inside_the_flight_is_dropped() {
        let in_flight = Cell::new(false);
        assert!(claim(&in_flight), "the first activation posts");
        assert!(!claim(&in_flight), "a second one is swallowed");
        assert!(!claim(&in_flight), "a third one too");
        in_flight.set(false);
        assert!(claim(&in_flight), "a later activation posts again");
        assert!(!claim(&in_flight));
    }

    #[test]
    fn a_blank_notice_is_never_printed() {
        assert!(!notice_visible(""));
        assert!(!notice_visible(" \n\t "));
        assert!(notice_visible("done"));
        assert!(notice_visible("  done  "));
    }

    #[test]
    fn a_git_diff_is_recognised_and_prose_is_not() {
        let git = "diff --git a/src/x.rs b/src/x.rs\n\
                   index 83f2c31..91be7d2 100644\n\
                   --- a/src/x.rs\n\
                   +++ b/src/x.rs\n\
                   @@ -1,3 +1,3 @@\n\
                    let a = 1;\n\
                   -let b = 2;\n\
                   +let b = 3;\n";
        assert!(looks_like_diff(git));
        assert!(looks_like_diff("--- a/x\n+++ b/x\n@@ -1 +1 @@\n-old\n+new"));
        assert!(looks_like_diff("-old line\n+new line"));
        assert!(
            looks_like_diff(&format!("{git}\n…[output truncated]")),
            "a capped diff keeps its shape"
        );

        for prose in [
            "done",
            "plain text without markup",
            "- first item\n- second item",
            "+ first item\n+ second item",
            "- item\n+ item",
            "let x = -1;\nlet y = +2;",
            "printf '%d\\n' -1 +2",
            "x -= 1\ny += 1",
            "see. diff --git in the docs",
            "",
        ] {
            assert!(!looks_like_diff(prose), "{prose:?}");
        }
    }

    #[test]
    fn diff_runs_preserve_text_and_isolate_partial_lines() {
        let header = "diff --git a/x b/x\r\n--- a/x\r\n+++ b/x\r\n";
        let input = format!("{header}@@ -1 +1 @@\n-<script>\n-α\n+<img>\n+β\n+more");
        let mut runs = Vec::new();
        diff_runs(&input, |class, body| runs.push((class, body)));
        assert_eq!(
            runs,
            [
                ("ctx", header),
                ("hunk", "@@ -1 +1 @@\n"),
                ("del", "-<script>\n-α\n"),
                ("add", "+<img>\n+β\n"),
                ("add", "+more"),
            ]
        );
        assert_eq!(runs.iter().map(|r| r.1).collect::<String>(), input);
        diff_runs("", |_, _| panic!("empty diff emitted a span"));
    }

    #[test]
    fn diff_markers_respect_header_boundaries() {
        for (line, class) in [
            ("@@ -1,3 +1,3 @@", "hunk"),
            ("@@ -1", "ctx"),
            ("+++ b/x", "ctx"),
            ("--- a/x", "ctx"),
            ("++ b/x", "add"),
            ("-- a/x", "del"),
            ("-    indent", "del"),
            ("+    indent", "add"),
            ("\\ No newline at end of file", "ctx"),
            (" context", "ctx"),
        ] {
            assert_eq!(diff_line_class(line), class, "{line}");
        }
    }

    #[test]
    fn a_subagent_title_is_recognised_but_a_shell_is_not() {
        assert!(is_subagent("subagent 1: find callers"));
        assert!(is_subagent("subagent 12:"));
        assert!(!is_subagent("subagent"));
        assert!(!is_subagent("subagents 1: x"));
        assert!(!is_subagent("bash"));
        assert!(!is_subagent("bash: subagent 1"));
        assert!(!is_subagent(""));
    }

    #[test]
    fn a_subagent_heading_keeps_only_the_task() {
        assert_eq!(subagent_title("subagent 3: fix the build"), "fix the build");
        assert_eq!(subagent_title("subagent 3: a: b"), "a: b");
        assert_eq!(subagent_title("subagent 3:"), "subagent 3:");
        assert_eq!(subagent_title("subagent : x"), "subagent : x");
        assert_eq!(subagent_title("subagent x: y"), "subagent x: y");
        assert_eq!(subagent_title("subagent 3 (a) b: x"), "subagent 3 (a) b: x");
        assert_eq!(
            subagent_title("subagent 3 (write: x"),
            "subagent 3 (write: x"
        );
        assert_eq!(subagent_title("subagent 3 (): x"), "subagent 3 (): x");
        assert_eq!(subagent_title("subagent "), "subagent ");
        assert_eq!(subagent_title("bash: ls"), "bash: ls");
        assert_eq!(subagent_title(""), "");
    }

    #[test]
    fn a_nested_tool_id_names_its_parent() {
        assert_eq!(parent_of("call-7:call-1"), Some("call-7"));
        assert_eq!(parent_of("call-7:call-1:nested-2"), Some("call-7:call-1"));
        assert_eq!(parent_of("call-7:call-1:"), Some("call-7:call-1"));
        assert_eq!(parent_of(":call-1"), Some(""));
        assert_eq!(parent_of("call-7"), None);
        assert_eq!(parent_of(""), None);
    }

    #[test]
    fn a_scratch_image_line_yields_its_path() {
        assert_eq!(
            scratch_image_path("ok\n[Image 1: scratch/shots/s.png] 40x20\n"),
            Some("scratch/shots/s.png".to_owned())
        );
        assert_eq!(
            scratch_image_path("[Image 1: scratch/a.png] 40x20\n[Image 2: scratch/b.png] 8x8"),
            Some("scratch/a.png".to_owned()),
            "the first image line wins"
        );
        assert_eq!(
            scratch_image_path("[Image 2: scratch/a b.png] 800x600"),
            Some("scratch/a b.png".to_owned())
        );
        assert_eq!(
            scratch_image_path("[Image 1: scratch/a.png]"),
            Some("scratch/a.png".to_owned())
        );
        assert_eq!(
            scratch_image_path("[Image 1: scratch/a.png 40x20"),
            Some("scratch/a.png".to_owned()),
            "a missing bracket still drops the pixel suffix"
        );
        assert_eq!(
            scratch_image_path("[Image 1: scratch/outputs/x.txt] 40x20"),
            Some("scratch/outputs/x.txt".to_owned()),
            "the helper never guesses a mime"
        );
    }

    #[test]
    fn a_scratch_image_line_never_escapes_the_session() {
        for content in [
            "[Image 1: ../../etc/passwd] 1x1",
            "[Image 1: scratch/../../etc/passwd] 1x1",
            "[Image 1: /etc/passwd] 1x1",
            "[Image 1: ] 1x1",
            "[Image 1: notes/a.png] 1x1",
            "[Image : scratch/a.png] 1x1",
            "",
            "no image here",
        ] {
            assert_eq!(scratch_image_path(content), None, "{content:?}");
        }
    }

    #[test]
    fn a_thumbnail_url_lives_under_the_scratch_route() {
        assert_eq!(
            thumbnail_url("s1", "scratch/shots/s.png"),
            "/api/sessions/s1/scratch/shots/s.png"
        );
        assert_eq!(
            thumbnail_url("s1", "shots/s.png"),
            "/api/sessions/s1/scratch/shots/s.png"
        );
        assert_eq!(thumbnail_url("s1", ""), "/api/sessions/s1/scratch/");
    }

    #[test]
    fn an_answer_option_turns_the_permission_dialog_into_a_question() {
        let answer = vec![
            PermissionChoice::new("opt-0", "Yes", "answer"),
            PermissionChoice::new("opt-1", "No", "answer"),
        ];
        let permission = vec![
            PermissionChoice::new("allow", "Allow", "allow_once"),
            PermissionChoice::new("deny", "Reject", "reject_once"),
        ];
        assert!(is_question(&answer));
        assert!(is_question(&[PermissionChoice::new(
            "opt-0", "Yes", "answer"
        )]));
        assert!(!is_question(&permission));
        assert!(!is_question(&[]));
    }

    fn project(name: &str, sessions: usize) -> ProjectInfo {
        ProjectInfo {
            name: name.to_owned(),
            path: format!("/{name}"),
            sessions,
        }
    }

    #[test]
    fn a_lists_signature_moves_only_when_the_rows_move() {
        let projects = vec![project("p", 2), project("q", 0)];
        let sessions = vec![summary("a", 10), summary("b", 20)];
        let base = lists_signature(&projects, &sessions, Some("a"));
        assert_eq!(
            base,
            lists_signature(&projects, &sessions.clone(), Some("a"))
        );
        assert_ne!(base, lists_signature(&projects, &sessions, Some("b")));
        assert_ne!(base, lists_signature(&projects, &sessions, None));
        let mut title = sessions.clone();
        title[1].title.push('!');
        assert_ne!(base, lists_signature(&projects, &title, Some("a")));
        let mut status = sessions.clone();
        status[0].status = TurnPhase::Running;
        assert_ne!(base, lists_signature(&projects, &status, Some("a")));
        let mut turns = sessions.clone();
        turns[0].turns += 1;
        assert_ne!(base, lists_signature(&projects, &turns, Some("a")));
        let mut restricted = sessions.clone();
        restricted[0].access = AccessPolicy::ReadOnly;
        assert_ne!(base, lists_signature(&projects, &restricted, Some("a")));
        let mut updated = sessions.clone();
        updated[1].updated_at += 1;
        assert_ne!(base, lists_signature(&projects, &updated, Some("a")));
        let mut seq = sessions.clone();
        seq[0].last_seq += 1;
        assert_ne!(base, lists_signature(&projects, &seq, Some("a")));
        let mut order = sessions.clone();
        order.reverse();
        assert_ne!(base, lists_signature(&projects, &order, Some("a")));
        let mut counts = projects.clone();
        counts[0].sessions += 1;
        assert_ne!(base, lists_signature(&counts, &sessions, Some("a")));
        assert_ne!(base, lists_signature(&[], &sessions, Some("a")));
        assert_ne!(base, lists_signature(&projects, &[], Some("a")));
    }

    #[test]
    fn rebuilding_a_container_drops_the_previous_callbacks() {
        let dropped = Rc::new(Cell::new(0));
        let make =
            |n: usize| -> Vec<Tracked> { (0..n).map(|_| Tracked(dropped.clone())).collect() };
        let slot = RefCell::new(Vec::new());
        refresh_cbs(&slot, |cbs| cbs.extend(make(3)));
        assert_eq!(slot.borrow().len(), 3);
        assert_eq!(dropped.get(), 0, "live callbacks must not be dropped");
        refresh_cbs(&slot, |cbs| cbs.extend(make(2)));
        assert_eq!(dropped.get(), 3, "the second render must free the first 3");
        assert_eq!(slot.borrow().len(), 2);
    }
}
