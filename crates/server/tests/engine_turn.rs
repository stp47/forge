use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::http::header;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use forge_protocol::{AccessPolicy, EventEnvelope, EventKind, ToolStatus};
use forge_server::Config;
use forge_server::store::App;
use tokio::net::TcpListener;

mod support;

#[derive(Default)]
struct Mock {
    calls: AtomicUsize,
    peers: Mutex<Vec<std::net::SocketAddr>>,
    requests: Mutex<Vec<String>>,
    replies: Mutex<Vec<String>>,
}

fn sse(events: &[&str]) -> String {
    let mut out = String::new();
    for event in events {
        out.push_str("data: ");
        out.push_str(event);
        out.push_str("\n\n");
    }
    out.push_str("data: [DONE]\n\n");
    out
}

fn tool_call(id: &str, name: &str, args: &str) -> String {
    sse(&[
        &format!(
            r#"{{"choices":[{{"delta":{{"tool_calls":[{{"index":0,"id":"{id}","function":{{"name":"{name}","arguments":{}}}}}]}},"finish_reason":null}}]}}"#,
            serde_json::to_string(args).unwrap()
        ),
        r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
        r#"{"choices":[],"usage":{"prompt_tokens":11,"completion_tokens":3}}"#,
    ])
}

fn text_reply(text: &str) -> String {
    sse(&[
        &format!(
            r#"{{"choices":[{{"delta":{{"content":{}}},"finish_reason":null}}]}}"#,
            serde_json::to_string(text).unwrap()
        ),
        r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
        r#"{"choices":[],"usage":{"prompt_tokens":20,"completion_tokens":4}}"#,
    ])
}

async fn completions(
    State(mock): State<Arc<Mock>>,
    axum::extract::ConnectInfo(peer): axum::extract::ConnectInfo<std::net::SocketAddr>,
    body: String,
) -> Response {
    mock.peers.lock().unwrap().push(peer);
    let index = mock.calls.fetch_add(1, Ordering::SeqCst);
    mock.requests.lock().unwrap().push(body);
    let reply = mock
        .replies
        .lock()
        .unwrap()
        .get(index)
        .cloned()
        .unwrap_or_else(|| text_reply("done"));
    if reply == "pending" {
        return std::future::pending().await;
    }
    if let Some(json) = reply.strip_prefix("document:") {
        return (
            [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
            json.to_owned(),
        )
            .into_response();
    }
    if let Some(body) = reply.strip_prefix("delayed:") {
        return Response::builder()
            .header("retry-after", "60")
            .header(header::CONTENT_TYPE, "text/event-stream")
            .body(axum::body::Body::from(body.to_owned()))
            .unwrap();
    }
    if let Some(body) = reply.strip_prefix("veto:") {
        return Response::builder()
            .header("x-should-retry", "false")
            .header(header::CONTENT_TYPE, "text/event-stream")
            .body(axum::body::Body::from(body.to_owned()))
            .unwrap();
    }
    if reply == "no-retry" {
        return Response::builder()
            .status(503)
            .header("x-should-retry", "false")
            .body(axum::body::Body::from("gateway unavailable"))
            .unwrap();
    }
    if reply == "ms-limit" {
        return Response::builder()
            .status(429)
            .header("retry-after-ms", "400000")
            .body(axum::body::Body::empty())
            .unwrap();
    }
    if reply == "slow-error" {
        return Response::builder()
            .status(400)
            .body(axum::body::Body::from_stream(
                futures_util::stream::pending::<Result<String, std::io::Error>>(),
            ))
            .unwrap();
    }
    if reply == "redirect" {
        return Response::builder()
            .status(307)
            .header(header::LOCATION, "/v1/chat/completions")
            .body(axum::body::Body::empty())
            .unwrap();
    }
    if let Some(mode) = reply.strip_prefix("ticks:") {
        let mode = mode.to_owned();
        let ticks = futures_util::stream::unfold(0, move |step| {
            let mode = mode.clone();
            async move {
                if step > 20 {
                    return None;
                }
                if step > 0 {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                let tick = match (mode.as_str(), step) {
                    ("json", 0) => r#"{"choices":[{"message":{"role":"assistant","content":""#,
                    ("json", 20) => r#""},"finish_reason":"stop"}]}"#,
                    ("json", _) => "x",
                    ("active", 20) => "data: [DONE]\n\n",
                    ("active", _) | ("heartbeat", 0) => {
                        "data: {\"choices\":[{\"delta\":{\"content\":\"x\"}}]}\n\n"
                    }
                    ("heartbeat", _) => ": keep-alive\n\n",
                    ("usage", _) => "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":1}}\n\n",
                    _ => unreachable!(),
                };
                Some((Ok::<_, std::io::Error>(tick), step + 1))
            }
        });
        return Response::builder()
            .header(
                header::CONTENT_TYPE,
                if reply == "ticks:json" {
                    "application/json"
                } else {
                    "text/event-stream"
                },
            )
            .body(axum::body::Body::from_stream(ticks))
            .unwrap();
    }
    if let Some(body) = reply.strip_prefix("split:") {
        let (head, tail) = body.split_once('\u{1}').expect("a split reply");
        let head = head.to_owned();
        let tail = tail.to_owned();
        let stream = futures_util::stream::unfold(0u8, move |step| {
            let head = head.clone();
            let tail = tail.clone();
            async move {
                match step {
                    0 => Some((Ok::<_, std::io::Error>(head), 1)),
                    1 => {
                        tokio::time::sleep(Duration::from_millis(400)).await;
                        Some((Ok(tail), 2))
                    }
                    _ => None,
                }
            }
        });
        return Response::builder()
            .header(header::CONTENT_TYPE, "text/event-stream")
            .body(axum::body::Body::from_stream(stream))
            .unwrap();
    }
    let reply = match reply.strip_prefix("stall:") {
        Some(rest) => {
            tokio::time::sleep(Duration::from_millis(300)).await;
            rest.to_owned()
        }
        None => reply,
    };
    if let Some(seconds) = reply.strip_prefix("rate:") {
        return Response::builder()
            .status(429)
            .header(header::RETRY_AFTER, seconds)
            .body(axum::body::Body::from("too many tokens in the request"))
            .unwrap();
    }
    if let Some(body) = reply.strip_prefix("status:400\n") {
        return (
            axum::http::StatusCode::BAD_REQUEST,
            [(header::CONTENT_TYPE, "application/json")],
            body.to_owned(),
        )
            .into_response();
    }
    ([(header::CONTENT_TYPE, "text/event-stream")], reply).into_response()
}

struct Harness {
    _server: tokio::task::JoinHandle<()>,
    mock: Arc<Mock>,
    cfg: Arc<Config>,
    app: Arc<App>,
    project: tempfile::TempDir,
    data: tempfile::TempDir,
}

async fn harness(replies: Vec<String>) -> Harness {
    harness_with_limits(replies, Default::default()).await
}

async fn harness_with_limits(
    replies: Vec<String>,
    limits: forge_server::limits::Limits,
) -> Harness {
    harness_with_timeout(replies, limits, Duration::from_secs(20)).await
}

async fn harness_with_timeout(
    replies: Vec<String>,
    limits: forge_server::limits::Limits,
    timeout: Duration,
) -> Harness {
    let mock = Arc::new(Mock::default());
    *mock.replies.lock().unwrap() = replies;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = Router::new()
        .route("/v1/chat/completions", post(completions))
        .with_state(mock.clone());
    let server = tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await;
    });

    let data = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    std::fs::create_dir(project.path().join("demo")).unwrap();
    std::fs::write(
        project.path().join("demo/notes.txt"),
        "alpha\nbeta\ngamma\n",
    )
    .unwrap();
    let mut cfg = support::config(&data.path().join("sessions"), project.path());
    let settings = Arc::get_mut(&mut cfg).unwrap();
    settings.model.base_url = format!("http://{addr}/v1");
    settings.model.api_key = "test-key".into();
    settings.model.model = "test-model".into();
    settings.model.timeout = timeout;
    settings.model.context_limit = 32_000;
    settings.limits = limits;
    settings.child_env = vec![("PATH".into(), "/usr/bin:/bin".into())];
    let app = App::load(cfg.clone()).unwrap();
    Harness {
        _server: server,
        mock,
        cfg,
        app,
        project,
        data,
    }
}

fn parse(line: &str) -> Option<EventEnvelope> {
    serde_json::from_str(line).ok()
}

async fn drive(
    app: &Arc<App>,
    session: &Arc<forge_server::Session>,
    prompt: &str,
    answer: Option<&str>,
) -> Result<String, String> {
    let agent = forge_server::engine::spawn(app, session).await?;
    let mut events = session.subscribe();
    let text = prompt.to_owned();
    let runner = tokio::spawn(async move { agent.prompt(text).await });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let received = tokio::time::timeout(Duration::from_millis(200), events.recv()).await;
        match received {
            Ok(Ok(wire)) => {
                if let Some(env) = parse(wire.line())
                    && let EventKind::PermissionRequest { req_id, .. } = env.kind
                {
                    let choice = answer.unwrap_or("allow_once").to_owned();
                    session.resolve_permission(&req_id, Some(choice));
                }
            }
            Ok(Err(_)) => break,
            Err(_) => {}
        }
        if runner.is_finished() {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "turn timed out");
    }
    runner.await.map_err(|e| e.to_string())?
}

async fn drive_collect(
    app: &Arc<App>,
    session: &Arc<forge_server::Session>,
    prompt: &str,
) -> (Result<String, String>, Vec<EventEnvelope>) {
    let agent = forge_server::engine::spawn(app, session).await.unwrap();
    let mut events = session.subscribe();
    let text = prompt.to_owned();
    let runner = tokio::spawn(async move { agent.prompt(text).await });
    let mut seen = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        if let Ok(Ok(wire)) = tokio::time::timeout(Duration::from_millis(200), events.recv()).await
            && let Some(env) = parse(wire.line())
        {
            if let EventKind::PermissionRequest { req_id, .. } = &env.kind {
                session.resolve_permission(req_id, Some("allow_once".to_owned()));
            }
            seen.push(env);
        }
        if runner.is_finished() {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "turn timed out");
    }
    while let Ok(wire) = events.try_recv() {
        if let Some(env) = parse(wire.line()) {
            seen.push(env);
        }
    }
    (runner.await.map_err(|e| e.to_string()).unwrap(), seen)
}

#[tokio::test]
async fn a_written_file_publishes_its_diff_to_the_client() {
    let h = harness(vec![
        tool_call(
            "w1",
            "edit",
            r#"{"path":"out/new.txt","content":"alpha\nbeta\n"}"#,
        ),
        text_reply("done"),
    ])
    .await;
    let session = h.app.create_session("demo", None).unwrap();
    let (_result, events) = drive_collect(&h.app, &session, "write it").await;
    let diff = events.iter().find_map(|env| match &env.kind {
        EventKind::ToolCallUpdate { content, .. } => content.clone(),
        _ => None,
    });
    let diff = diff.expect("the tool update carries content");
    assert!(diff.contains("+++ b/out/new.txt"), "{diff}");
    assert!(diff.contains("@@"), "{diff}");
}

#[tokio::test]
async fn yolo_allows_a_write_without_a_prompt_and_resets_on_restart() {
    let h = harness(vec![
        tool_call("call_1", "edit", r#"{"path":"yolo.txt","content":"ok"}"#),
        text_reply("done"),
    ])
    .await;
    let s = h.app.create_session("demo", None).unwrap();
    let result = forge_server::slash::handle(&h.app, Some(s.clone()), "/yolo").await;
    assert!(result.ok, "{}", result.output);
    let agent = forge_server::engine::spawn(&h.app, &s).await.unwrap();
    let stop = tokio::time::timeout(Duration::from_secs(5), agent.prompt("write".into()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stop, "end_turn");
    assert_eq!(
        std::fs::read_to_string(h.project.path().join("demo/yolo.txt")).unwrap(),
        "ok"
    );
    let events = s.events(0, s.commit().await.unwrap()).await.unwrap();
    assert!(
        !events
            .iter()
            .any(|e| matches!(e.kind, EventKind::PermissionRequest { .. }))
    );
    let restarted = App::load(h.cfg.clone()).unwrap();
    let restored = restarted.get(&s.id).unwrap();
    assert_eq!(restored.access(), AccessPolicy::Ask);
    let usage = restored.meta().usage;
    assert_eq!((usage.requests, usage.input, usage.output), (2, 31, 7));
    assert_eq!(usage.last_main_input, Some(20));
}

#[tokio::test]
async fn a_child_spends_the_shared_budget_and_a_new_turn_gets_a_fresh_one() {
    let limits = forge_server::limits::Limits {
        max_steps: 3,
        ..Default::default()
    };
    let h = harness_with_limits(
        vec![
            tool_call(
                "child",
                "subagent",
                r#"{"title":"inspect","prompt":"read"}"#,
            ),
            text_reply("child report"),
            text_reply("parent answer"),
            text_reply("new turn"),
        ],
        limits,
    )
    .await;
    let s = h.app.create_session("demo", None).unwrap();
    let agent = forge_server::engine::spawn(&h.app, &s).await.unwrap();
    assert_eq!(agent.prompt("inspect".into()).await.unwrap(), "end_turn");
    assert_eq!(h.mock.calls.load(Ordering::SeqCst), 3);
    assert_eq!(s.meta().usage.child_requests, 1);
    assert_eq!(s.meta().usage.last_main_input, Some(20));
    assert_eq!(agent.prompt("next".into()).await.unwrap(), "end_turn");
}

fn delegation() -> String {
    tool_call(
        "child",
        "subagent",
        r#"{"title":"inspect","prompt":"Review notes independently."}"#,
    )
}

fn request(h: &Harness, index: usize) -> serde_json::Value {
    serde_json::from_str(&h.mock.requests.lock().unwrap()[index]).unwrap()
}

fn delegation_batch() -> String {
    let calls:Vec<_>=["first","second"].into_iter().enumerate().map(|(index,name)|serde_json::json!({"index":index,"id":name,"function":{"name":"subagent","arguments":serde_json::json!({"title":name,"prompt":name}).to_string()}})).collect();
    sse(&[&serde_json::json!({"choices":[{"delta":{"tool_calls":calls},"finish_reason":"tool_calls"}]}).to_string()])
}

#[tokio::test]
async fn the_last_step_is_reserved_for_the_parent() {
    let h = harness_with_limits(
        vec![delegation(), text_reply("parent answer")],
        forge_server::limits::Limits {
            max_steps: 2,
            ..Default::default()
        },
    )
    .await;
    let s = h.app.create_session("demo", None).unwrap();
    let agent = forge_server::engine::spawn(&h.app, &s).await.unwrap();
    assert_eq!(agent.prompt("inspect".into()).await.unwrap(), "end_turn");
    assert_eq!(s.meta().usage.child_requests, 0);
    assert!(request(&h, 1).to_string().contains("no shared steps"));
}

#[tokio::test]
async fn child_has_a_fresh_context_and_no_unapproved_shell() {
    let h = harness(vec![
        delegation(),
        tool_call("cmd", "bash", r#"{"command":"echo hello"}"#),
        text_reply("independent finding"),
        text_reply("parent answer"),
    ])
    .await;
    let s = h.app.create_session("demo", None).unwrap();
    let agent = forge_server::engine::spawn(&h.app, &s).await.unwrap();
    let stop = tokio::time::timeout(
        Duration::from_secs(5),
        agent.prompt("private parent transcript".into()),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(stop, "end_turn");
    let child = request(&h, 1);
    assert!(!child.to_string().contains("private parent transcript"));
    assert_eq!(child["messages"].as_array().unwrap().len(), 2);
    assert_eq!(
        child["messages"][1]["content"],
        "Review notes independently."
    );
    assert_eq!(child["model"], request(&h, 0)["model"]);
    let names: Vec<_> = child["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["function"]["name"].as_str().unwrap())
        .collect();
    for forbidden in ["edit", "ask_user", "recall", "subagent", "bash"] {
        assert!(!names.contains(&forbidden), "{names:?}");
    }
    for required in ["read", "search", "view_image", "web_search", "web_fetch"] {
        assert!(names.contains(&required), "{names:?}");
    }
    assert!(
        request(&h, 2)
            .to_string()
            .contains("unavailable to subagents")
    );
    let parent = request(&h, 3);
    assert!(parent.to_string().contains("independent finding"));
    assert!(parent.to_string().contains("failed or refused calls (1)"));
    let events = s.events(0, s.commit().await.unwrap()).await.unwrap();
    assert!(
        !events
            .iter()
            .any(|e| matches!(e.kind, EventKind::PermissionRequest { .. }))
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(&e.kind,EventKind::ToolCall{id,..} if id=="child"))
            .count(),
        1
    );
}

#[tokio::test]
async fn yolo_allows_child_checks_but_never_writes_or_recursion() {
    if !forge_server::engine::sandbox::available() {
        return;
    }
    let h = harness(vec![
        delegation(),
        tool_call("edit", "edit", r#"{"path":"forbidden","content":"bad"}"#),
        delegation(),
        tool_call(
            "cmd:1",
            "bash",
            r#"{"command":"test ! -w . && echo yes > $FORGE_CHECKS/one"}"#,
        ),
        tool_call("confirm", "bash", r#"{"command":"cat $FORGE_CHECKS/one"}"#),
        text_reply("verified"),
        text_reply("parent answer"),
    ])
    .await;
    let s = h.app.create_session("demo", None).unwrap();
    assert!(
        forge_server::slash::handle(&h.app, Some(s.clone()), "/yolo")
            .await
            .ok
    );
    let agent = forge_server::engine::spawn(&h.app, &s).await.unwrap();
    assert_eq!(agent.prompt("check".into()).await.unwrap(), "end_turn");
    assert!(!h.project.path().join("demo/forbidden").exists());
    let child = request(&h, 1);
    let shell = child["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["function"]["name"] == "bash")
        .unwrap();
    assert!(
        shell
            .pointer("/function/parameters/properties/allow_net")
            .is_none()
    );
    assert!(request(&h, 5).to_string().contains("yes"));
    let report = request(&h, 6).to_string();
    assert!(
        report.contains("failed or refused calls (2)")
            && report.contains("bash commands (2)")
            && report.matches("exit 0").count() == 2,
        "{report}"
    );
    let events = s.events(0, s.commit().await.unwrap()).await.unwrap();
    assert_eq!(events.iter().filter(|e|matches!(&e.kind,EventKind::ToolCall{id,..} if id.starts_with("child:") && id.matches(':').count()==1)).count(),4);
}

#[tokio::test]
async fn parallel_delegations_keep_the_prefix_and_return_reports_in_call_order() {
    let h = harness(vec![
        delegation_batch(),
        format!("stall:{}", text_reply("delayed finding")),
        text_reply("fast finding"),
        text_reply("parent answer"),
    ])
    .await;
    let s = h.app.create_session("demo", None).unwrap();
    let agent = forge_server::engine::spawn(&h.app, &s).await.unwrap();
    assert_eq!(agent.prompt("inspect".into()).await.unwrap(), "end_turn");
    assert_eq!(s.meta().usage.child_requests, 2);
    let first = request(&h, 1);
    let second = request(&h, 2);
    assert_eq!(first["messages"][0], second["messages"][0]);
    assert_eq!(first["tools"], second["tools"]);
    let parent = request(&h, 3);
    let reports: Vec<_> = parent["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "tool")
        .collect();
    assert_eq!(reports.len(), 2);
    for (msg, id) in reports.iter().zip(["first", "second"]) {
        assert_eq!(msg["tool_call_id"], id);
        let expected = if first["messages"][1]["content"] == id {
            "delayed finding"
        } else {
            "fast finding"
        };
        assert!(msg["content"].as_str().unwrap().contains(expected));
    }
}

#[tokio::test]
async fn child_deadline_and_step_limit_release_the_slot_and_leave_the_parent_running() {
    for (reply, status) in [
        ("pending".to_owned(), "timeout"),
        (
            tool_call("read", "read", r#"{"path":"notes.txt"}"#),
            "max_turns",
        ),
    ] {
        let h = harness_with_limits(
            vec![delegation(), reply, text_reply("parent answer")],
            forge_server::limits::Limits {
                subagent_slots: 1,
                subagent_secs: 1,
                subagent_steps: 1,
                ..Default::default()
            },
        )
        .await;
        let s = h.app.create_session("demo", None).unwrap();
        let agent = forge_server::engine::spawn(&h.app, &s).await.unwrap();
        let stop = tokio::time::timeout(Duration::from_secs(5), agent.prompt("inspect".into()))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stop, "end_turn");
        assert_eq!(h.app.subagent_slots.available_permits(), 1);
        let parent = request(&h, 2);
        let report = parent["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap();
        assert!(report.contains(&format!("status: {status}")), "{report}");
        assert!(!report.contains("alpha"));
    }
}

#[tokio::test]
async fn child_timeout_in_the_slot_queue_returns_control_to_the_parent() {
    let h = harness_with_limits(
        vec![delegation(), text_reply("parent answer")],
        forge_server::limits::Limits {
            subagent_slots: 1,
            subagent_secs: 1,
            ..Default::default()
        },
    )
    .await;
    let s = h.app.create_session("demo", None).unwrap();
    let agent = forge_server::engine::spawn(&h.app, &s).await.unwrap();
    let _permit = h.app.subagent_slots.acquire().await.unwrap();
    let stop = tokio::time::timeout(Duration::from_secs(5), agent.prompt("inspect".into()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stop, "end_turn");
    assert!(request(&h, 1).to_string().contains("timeout while waiting"));
    assert_eq!(s.meta().usage.child_requests, 0);
}

#[tokio::test]
async fn cancellation_stops_both_running_and_queued_children() {
    let h = harness_with_limits(
        vec![delegation_batch(), "ticks:heartbeat".into()],
        forge_server::limits::Limits {
            subagent_slots: 1,
            ..Default::default()
        },
    )
    .await;
    let s = h.app.create_session("demo", None).unwrap();
    let agent = forge_server::engine::spawn(&h.app, &s).await.unwrap();
    let turn = tokio::spawn({
        let agent = agent.clone();
        async move { agent.prompt("inspect".into()).await }
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while h.mock.calls.load(Ordering::SeqCst) < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    agent.cancel();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(3), turn)
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        "cancelled"
    );
    assert_eq!(h.mock.calls.load(Ordering::SeqCst), 2);
    assert_eq!(h.app.subagent_slots.available_permits(), 1);
}

#[tokio::test]
async fn unanswered_permission_expires_without_executing_the_write() {
    let limits = forge_server::limits::Limits {
        wait_secs: 1,
        ..Default::default()
    };
    let h = harness_with_limits(
        vec![tool_call(
            "write",
            "edit",
            r#"{"path":"blocked.txt","content":"no"}"#,
        )],
        limits,
    )
    .await;
    let s = h.app.create_session("demo", None).unwrap();
    let agent = forge_server::engine::spawn(&h.app, &s).await.unwrap();
    let error = tokio::time::timeout(Duration::from_secs(5), agent.prompt("write".into()))
        .await
        .unwrap()
        .unwrap_err();
    assert!(error.contains("user response time"), "{error}");
    assert!(s.pending_permissions().is_empty());
    assert!(!h.project.path().join("demo/blocked.txt").exists());
}

#[tokio::test]
async fn a_turn_writes_a_file_through_the_permission_bridge() {
    let h = harness(vec![
        tool_call(
            "call_1",
            "edit",
            r#"{"path":"out/hello.txt","content":"written by the engine"}"#,
        ),
        text_reply("the file is written"),
    ])
    .await;
    let session = h.app.create_session("demo", None).unwrap();
    let stop = drive(&h.app, &session, "create out/hello.txt", Some("allow_once"))
        .await
        .unwrap();
    assert_eq!(stop, "end_turn");
    let written = std::fs::read_to_string(h.project.path().join("demo/out/hello.txt")).unwrap();
    assert_eq!(written, "written by the engine");

    let events = session
        .events(0, session.commit().await.unwrap())
        .await
        .unwrap();
    assert!(events.len() >= 6, "{events:?}");
    assert!(
        events
            .iter()
            .any(|e| matches!(&e.kind, EventKind::PermissionRequest { .. }))
    );
    assert!(events.iter().any(|e| matches!(
        &e.kind,
        EventKind::ToolCall { id, .. } if id == "call_1"
    )));
    assert!(events.iter().any(|e| matches!(
        &e.kind,
        EventKind::ToolCallUpdate { id, status, .. } if id == "call_1" && *status == Some(forge_protocol::ToolStatus::Ok)
    )));
    assert!(
        events.iter().any(
            |e| matches!(&e.kind, EventKind::MessageDelta { text } if text.contains("written"))
        )
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(&e.kind, EventKind::MessageDone))
    );
    assert!(h.mock.requests.lock().unwrap().len() >= 2);
}

#[tokio::test]
async fn approval_cannot_overwrite_changes_made_while_the_dialog_was_open() {
    let h = harness(vec![
        tool_call("read", "read", r#"{"path":"notes.txt"}"#),
        tool_call(
            "write",
            "edit",
            r#"{"path":"notes.txt","content":"my edit"}"#,
        ),
        text_reply("conflict"),
    ])
    .await;
    let session = h.app.create_session("demo", None).unwrap();
    let mut events = session.subscribe();
    let agent = forge_server::engine::spawn(&h.app, &session).await.unwrap();
    let file = h.project.path().join("demo/notes.txt");
    let run = tokio::spawn(async move { agent.prompt("update notes".into()).await });
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let frame = events.recv().await.unwrap();
            if let Some(EventEnvelope {
                kind: EventKind::PermissionRequest { req_id, .. },
                ..
            }) = parse(frame.line())
            {
                std::fs::write(&file, "edited outside Forge").unwrap();
                session.resolve_permission(&req_id, Some("allow_once".to_owned()));
                break;
            }
        }
        assert_eq!(run.await.unwrap().unwrap(), "end_turn");
    })
    .await
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(file).unwrap(),
        "edited outside Forge"
    );
    assert!(h.mock.requests.lock().unwrap()[2].contains("changed on disk"));
}

#[tokio::test]
async fn dismissing_approval_does_not_prompt_again_for_the_same_action() {
    let write = || tool_call("w", "edit", r#"{"path":"skipped.txt","content":"new"}"#);
    let h = harness(vec![write(), write(), text_reply("skipped")]).await;
    let s = h.app.create_session("demo", None).unwrap();
    let mut events = s.subscribe();
    let engine = forge_server::engine::spawn(&h.app, &s).await.unwrap();
    let task = tokio::spawn(async move { engine.prompt("write".into()).await });
    let mut prompts = 0;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let wire = events.recv().await.unwrap();
            match parse(wire.line()).unwrap().kind {
                EventKind::PermissionRequest { req_id, .. } => {
                    prompts += 1;
                    s.resolve_permission(&req_id, None);
                }
                EventKind::TurnState {
                    state: forge_protocol::TurnPhase::Idle,
                } => break,
                _ => {}
            }
        }
        assert_eq!(task.await.unwrap().unwrap(), "end_turn");
    })
    .await
    .unwrap();
    assert_eq!(prompts, 1);
    assert!(!h.project.path().join("demo/skipped.txt").exists());
    assert!(h.mock.requests.lock().unwrap()[2].contains("already rejected"));
}

#[tokio::test]
async fn an_unchanged_rejection_is_not_asked_again_until_the_next_turn() {
    let write = || tool_call("w", "edit", r#"{"path":"blocked.txt","content":"new"}"#);
    let h = harness(vec![
        write(),
        tool_call(
            "retry",
            "edit",
            r#"{ "content": "new", "path": "blocked.txt" }"#,
        ),
        text_reply("understood"),
        write(),
        text_reply("done"),
    ])
    .await;
    let s = h.app.create_session("demo", None).unwrap();
    assert_eq!(
        drive(&h.app, &s, "write", Some("reject")).await.unwrap(),
        "end_turn"
    );
    let events = s.events(0, s.commit().await.unwrap()).await.unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e.kind, EventKind::PermissionRequest { .. }))
            .count(),
        1
    );
    assert!(!h.project.path().join("demo/blocked.txt").exists());
    assert!(h.mock.requests.lock().unwrap()[2].contains("already rejected"));
    assert_eq!(
        drive(&h.app, &s, "now write", Some("allow_once"))
            .await
            .unwrap(),
        "end_turn"
    );
    assert!(h.project.path().join("demo/blocked.txt").exists());
}

#[tokio::test]
async fn rejection_stops_the_tool_and_reports_it_to_the_model() {
    let h = harness(vec![
        tool_call(
            "call_1",
            "edit",
            r#"{"path":"blocked.txt","content":"nope"}"#,
        ),
        text_reply("understood"),
    ])
    .await;
    let session = h.app.create_session("demo", None).unwrap();
    let stop = drive(&h.app, &session, "write blocked.txt", Some("reject"))
        .await
        .unwrap();
    assert_eq!(stop, "end_turn");
    assert!(!h.project.path().join("demo/blocked.txt").exists());
    let second = h.mock.requests.lock().unwrap()[1].clone();
    assert!(
        second.contains("rejected"),
        "the model must see the rejection: {second}"
    );
}

fn bash_batch(args: impl IntoIterator<Item = serde_json::Value>) -> String {
    let calls: Vec<_> = args
        .into_iter()
        .enumerate()
        .map(|(index, args)| {
            serde_json::json!({"index":index, "id":format!("shell-{index}"),
            "function":{"name":"bash","arguments":args.to_string()}})
        })
        .collect();
    sse(&[&serde_json::json!({"choices":[{"delta":{"tool_calls":calls},"finish_reason":"tool_calls"}]}).to_string()])
}

fn parallel(command: &str) -> serde_json::Value {
    serde_json::json!({"command":command,"parallel":true,"timeout_ms":10000})
}

fn shell_transitions(events: &[EventEnvelope], id: &str) -> Vec<ToolStatus> {
    events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::ToolCall {
                id: key, status, ..
            }
            | EventKind::ToolCallUpdate {
                id: key,
                status: Some(status),
                ..
            } if key == id => Some(*status),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn parallel_bash_refills_slots_obeys_barriers_and_preserves_call_order() {
    if !forge_server::engine::sandbox::available() {
        return;
    }
    let batch = bash_batch([
        serde_json::json!({"command":"touch prepared"}),
        parallel(
            "test -f prepared || exit 11; touch started; until test -f release; do sleep .02; done; touch completed; echo result-A",
        ),
        parallel("until test -f started; do sleep .02; done; echo result-B; exit 17"),
        parallel("touch release; echo result-C"),
        serde_json::json!({"command":"test -f completed && echo barrier-ok","parallel":false}),
    ]);
    let limits = forge_server::limits::Limits {
        shells_per_agent: 2,
        ..Default::default()
    };
    let h = harness_with_limits(vec![batch, text_reply("finished")], limits).await;
    let s = h.app.create_session("demo", None).unwrap();
    let (result, events) = drive_collect(&h.app, &s, "run checks").await;
    assert_eq!(result.unwrap(), "end_turn");
    let titles: Vec<_> = events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::PermissionRequest { title, .. } => Some(title),
            _ => None,
        })
        .collect();
    assert_eq!(titles.len(), 5);
    assert_eq!(
        titles
            .iter()
            .filter(|title| title.starts_with("bash [parallel]:"))
            .count(),
        3
    );
    for i in 0..5 {
        let end = if i == 2 {
            ToolStatus::Error
        } else {
            ToolStatus::Ok
        };
        assert_eq!(
            shell_transitions(&events, &format!("shell-{i}")),
            [ToolStatus::Pending, ToolStatus::Running, end]
        );
    }
    let updates: Vec<_> = events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::ToolCallUpdate {
                id,
                status: Some(ToolStatus::Ok | ToolStatus::Error),
                ..
            } => Some(id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(updates.len(), 5, "{updates:?}");
    assert_eq!(&updates[..2], ["shell-0", "shell-2"]);
    assert_eq!(updates[4], "shell-4");
    let next = request(&h, 1);
    let results: Vec<_> = next["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "tool")
        .collect();
    assert_eq!(results.len(), 5);
    let history = s.context().await.unwrap();
    let saved: Vec<_> = history
        .iter()
        .filter(|m| m.tool_call_id.is_some())
        .collect();
    assert_eq!(saved.len(), 5);
    for (index, msg) in results.iter().enumerate() {
        let id = format!("shell-{index}");
        assert_eq!(msg["tool_call_id"], id);
        assert_eq!(saved[index].tool_call_id.as_deref(), Some(id.as_str()));
        assert_eq!(saved[index].content.as_deref(), msg["content"].as_str());
    }
    for (index, marker) in ["result-A", "result-B", "result-C", "barrier-ok"]
        .iter()
        .enumerate()
    {
        assert!(
            results[index + 1]["content"]
                .as_str()
                .unwrap()
                .contains(marker),
            "{results:?}"
        );
    }
}

#[tokio::test]
async fn parallel_bash_in_a_subagent_keeps_the_project_read_only_and_reports_in_order() {
    if !forge_server::engine::sandbox::available() {
        return;
    }
    let batch = bash_batch([
        parallel(
            r#"test ! -w . || exit 42; cd "$FORGE_CHECKS" || exit 43; touch started; until test -f release; do sleep .02; done; echo check-A"#,
        ),
        parallel(
            r#"cd "$FORGE_CHECKS" || exit 44; until test -f started; do sleep .02; done; echo check-B"#,
        ),
        parallel(r#"touch "$FORGE_CHECKS/release"; echo check-C"#),
    ]);
    let limits = forge_server::limits::Limits {
        shells_per_agent: 2,
        ..Default::default()
    };
    let h = harness_with_limits(
        vec![
            delegation(),
            batch,
            text_reply("verified"),
            text_reply("finished"),
        ],
        limits,
    )
    .await;
    let s = h.app.create_session("demo", None).unwrap();
    assert!(
        forge_server::slash::handle(&h.app, Some(s.clone()), "/yolo")
            .await
            .ok
    );
    assert_eq!(
        forge_server::engine::spawn(&h.app, &s)
            .await
            .unwrap()
            .prompt("inspect".into())
            .await
            .unwrap(),
        "end_turn"
    );
    let events = s.events(0, s.commit().await.unwrap()).await.unwrap();
    for i in 0..3 {
        assert_eq!(
            shell_transitions(&events, &format!("child:shell-{i}")),
            [ToolStatus::Pending, ToolStatus::Running, ToolStatus::Ok]
        );
    }
    let child = request(&h, 2);
    let out: Vec<_> = child["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "tool")
        .collect();
    assert_eq!(out.len(), 3);
    for (index, marker) in ["check-A", "check-B", "check-C"].iter().enumerate() {
        assert!(
            out[index]["content"].as_str().unwrap().contains(marker),
            "{out:?}"
        );
    }
    let parent = request(&h, 3);
    let report = parent["messages"].as_array().unwrap().last().unwrap()["content"]
        .as_str()
        .unwrap();
    assert_eq!(report.matches("exit 0").count(), 3, "{report}");
    assert!(report.find("check-A").unwrap() < report.find("check-B").unwrap());
    assert!(report.find("check-B").unwrap() < report.find("check-C").unwrap());
}

#[tokio::test]
async fn parallel_bash_subagent_does_not_claim_a_check_that_timed_out_in_queue() {
    if !forge_server::engine::sandbox::available() {
        return;
    }
    let h = harness_with_limits(
        vec![
            bash_batch([parallel("touch occupied; exec sleep 30")]),
            delegation(),
            bash_batch([
                serde_json::json!({"command":"echo not-run","timeout_ms":1000,"parallel":true}),
            ]),
            text_reply("check unavailable"),
            text_reply("finished"),
        ],
        forge_server::limits::Limits {
            shell_slots: 1,
            ..Default::default()
        },
    )
    .await;
    let holder = h.app.create_session("demo", None).unwrap();
    let s = h.app.create_session("demo", None).unwrap();
    for session in [&holder, &s] {
        assert!(
            forge_server::slash::handle(&h.app, Some(session.clone()), "/yolo")
                .await
                .ok
        );
    }
    let engine = forge_server::engine::spawn(&h.app, &holder).await.unwrap();
    holder.set_agent(Some(engine.clone()));
    let task = tokio::spawn(async move { engine.prompt("occupy".into()).await });
    let marker = h.project.path().join("demo/occupied");
    tokio::time::timeout(Duration::from_secs(5), async {
        while !marker.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let reason = forge_server::engine::spawn(&h.app, &s)
        .await
        .unwrap()
        .prompt("inspect".into())
        .await;
    holder.agent().unwrap().cancel();
    assert_eq!(task.await.unwrap().unwrap(), "cancelled");
    assert_eq!(reason.unwrap(), "end_turn");
    let events = s.events(0, s.commit().await.unwrap()).await.unwrap();
    assert_eq!(
        shell_transitions(&events, "child:shell-0"),
        [ToolStatus::Pending, ToolStatus::Error]
    );
    let parent = request(&h, 4);
    let report = parent["messages"].as_array().unwrap().last().unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(
        report.contains("bash commands: none") && report.contains("command did not start"),
        "{report}"
    );
}

#[tokio::test]
async fn parallel_bash_respects_both_limits_and_cancels_pending_work() {
    if !forge_server::engine::sandbox::available() {
        return;
    }
    let h = harness(
        (0..3)
            .map(|agent| {
                bash_batch(
                    (0..7).map(|n| parallel(&format!("touch ready-{agent}-{n}; exec sleep 30"))),
                )
            })
            .collect(),
    )
    .await;
    let project = h.project.path().join("demo");
    let slots = || async {
        let response = forge_server::slash::handle(&h.app, None, "/status").await;
        let forge_protocol::CommandReport::Status(status) = *response.report.unwrap() else {
            panic!("missing status")
        };
        assert_eq!((status.shell_slots, status.shells_per_agent), (15, 6));
        status.free_slots
    };
    let mut running = Vec::new();
    for (agent, expected) in [6, 6, 3].into_iter().enumerate() {
        let s = h.app.create_session("demo", None).unwrap();
        assert!(
            forge_server::slash::handle(&h.app, Some(s.clone()), "/yolo")
                .await
                .ok
        );
        let engine = forge_server::engine::spawn(&h.app, &s).await.unwrap();
        s.set_agent(Some(engine.clone()));
        let task = tokio::spawn(async move { engine.prompt("start".into()).await });
        running.push((s, task));
        tokio::time::timeout(Duration::from_secs(6), async {
            while (0..7)
                .filter(|n| project.join(format!("ready-{agent}-{n}")).exists())
                .count()
                < expected
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("independent commands did not overlap");
        assert_eq!(slots().await, [9, 3, 0][agent]);
    }
    for (s, _) in running.iter().rev() {
        s.agent().unwrap().cancel();
    }
    for ((s, task), expected) in running.into_iter().zip([6, 6, 3]) {
        let reason = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(reason, "cancelled");
        let events = s.events(0, s.commit().await.unwrap()).await.unwrap();
        for i in 0..7 {
            let statuses = shell_transitions(&events, &format!("shell-{i}"));
            if i < expected {
                assert_eq!(
                    statuses,
                    [
                        ToolStatus::Pending,
                        ToolStatus::Running,
                        ToolStatus::Cancelled
                    ]
                );
            } else {
                assert_eq!(statuses, [ToolStatus::Pending, ToolStatus::Cancelled]);
            }
        }
    }
    assert_eq!(slots().await, 15);
    assert_eq!(
        std::fs::read_dir(&project)
            .unwrap()
            .flatten()
            .filter(|p| p.file_name().to_string_lossy().starts_with("ready-"))
            .count(),
        15
    );
    assert_eq!(h.mock.calls.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn parallel_bash_timeout_is_local_and_releases_capacity() {
    if !forge_server::engine::sandbox::available() {
        return;
    }
    let batch = bash_batch([
        serde_json::json!({"command":"exec sleep 30","timeout_ms":1000,"parallel":true}),
        parallel("until test -f go; do sleep .02; done; echo sibling-completed"),
        parallel("touch go"),
    ]);
    let limits = forge_server::limits::Limits {
        shell_slots: 2,
        ..Default::default()
    };
    let h = harness_with_limits(vec![batch, text_reply("finished")], limits).await;
    let s = h.app.create_session("demo", None).unwrap();
    let (result, events) = drive_collect(&h.app, &s, "check timeouts").await;
    assert_eq!(result.unwrap(), "end_turn");
    let status: Vec<_> = events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::ToolCallUpdate {
                status: Some(status),
                ..
            } if *status != ToolStatus::Running => Some(*status),
            _ => None,
        })
        .collect();
    assert_eq!(status, [ToolStatus::Error, ToolStatus::Ok, ToolStatus::Ok]);
    assert!(request(&h, 1).to_string().contains("sibling-completed"));
}

#[tokio::test]
async fn parallel_bash_denial_survives_a_scheduling_change() {
    let h = harness(vec![
        bash_batch([parallel("touch forbidden")]),
        bash_batch([
            serde_json::json!({"command":"touch forbidden","timeout_ms":20000,"allow_net":false}),
        ]),
        text_reply("stopped"),
    ])
    .await;
    let s = h.app.create_session("demo", None).unwrap();
    assert_eq!(
        drive(&h.app, &s, "check", Some("reject")).await.unwrap(),
        "end_turn"
    );
    let events = s.events(0, s.commit().await.unwrap()).await.unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e.kind, EventKind::PermissionRequest { .. }))
            .count(),
        1
    );
    let ids: Vec<_> = events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::ToolCall { id, .. } => Some(id),
            _ => None,
        })
        .collect();
    assert_eq!(ids.len(), 2);
    assert_ne!(ids[0], ids[1]);
    for id in ids {
        assert_eq!(
            shell_transitions(&events, id),
            [ToolStatus::Pending, ToolStatus::Error]
        );
    }
    assert!(request(&h, 2).to_string().contains("already rejected"));
    assert!(!h.project.path().join("demo/forbidden").exists());
}

#[tokio::test]
async fn parallel_bash_never_asks_to_approve_a_truncated_command() {
    let command = format!("echo {} ; touch forbidden", "x".repeat(17_000));
    let h = harness(vec![
        bash_batch([parallel(&command)]),
        text_reply("stopped"),
    ])
    .await;
    let s = h.app.create_session("demo", None).unwrap();
    let (result, events) = drive_collect(&h.app, &s, "check").await;
    assert_eq!(result.unwrap(), "end_turn");
    assert!(
        !events
            .iter()
            .any(|e| matches!(e.kind, EventKind::PermissionRequest { .. }))
    );
    assert_eq!(
        shell_transitions(&events, "shell-0"),
        [ToolStatus::Pending, ToolStatus::Error]
    );
    assert!(request(&h, 1).to_string().contains("approval preview"));
    assert!(!h.project.path().join("demo/forbidden").exists());
}

#[tokio::test]
async fn parallel_bash_can_be_serialized_by_configuration() {
    if !forge_server::engine::sandbox::available() {
        return;
    }
    let limits = forge_server::limits::Limits {
        shells_per_agent: 1,
        ..Default::default()
    };
    let batch = bash_batch([parallel("sleep .1; touch ready"), parallel("test -f ready")]);
    let h = harness_with_limits(vec![batch, text_reply("done")], limits).await;
    let s = h.app.create_session("demo", None).unwrap();
    let (result, events) = drive_collect(&h.app, &s, "check").await;
    assert_eq!(result.unwrap(), "end_turn");
    let updates: Vec<_> = events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::ToolCallUpdate {
                id,
                status: Some(status),
                ..
            } => Some((id.as_str(), *status)),
            _ => None,
        })
        .collect();
    assert_eq!(
        updates,
        [
            ("shell-0", ToolStatus::Running),
            ("shell-0", ToolStatus::Ok),
            ("shell-1", ToolStatus::Running),
            ("shell-1", ToolStatus::Ok)
        ]
    );
}

#[tokio::test]
async fn parallel_reads_reach_the_model_as_tool_results() {
    let h = harness(vec![
        sse(&[
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_a","function":{"name":"read","arguments":"{\"path\":\"notes.txt\"}"}}]},"finish_reason":null}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":1,"id":"call_b","function":{"name":"read","arguments":"{\"path\":\".\"}"}}]},"finish_reason":null}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
        ]),
        text_reply("read both"),
    ])
    .await;
    let session = h.app.create_session("demo", None).unwrap();
    let stop = drive(&h.app, &session, "look around", None).await.unwrap();
    assert_eq!(stop, "end_turn");
    let second = h.mock.requests.lock().unwrap()[1].clone();
    assert!(
        second.contains("call_a") && second.contains("call_b"),
        "{second}"
    );
    assert!(
        second.contains("alpha"),
        "the file body reached the model: {second}"
    );
    assert!(second.contains("notes.txt"), "{second}");
}

#[tokio::test]
async fn disconnect_before_the_first_event_reuses_the_request() {
    let h = harness(vec![String::new(), text_reply("recovered")]).await;
    let session = h.app.create_session("demo", None).unwrap();
    let agent = forge_server::engine::spawn(&h.app, &session).await.unwrap();
    let result = agent.prompt("hello".to_owned()).await;
    assert_eq!(result.as_deref(), Ok("end_turn"));
    let requests = h.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0], requests[1]);
    assert_eq!(session.meta().usage.requests, 1);
}

#[tokio::test]
async fn a_cached_engine_stops_before_prompting_after_project_replacement() {
    let h = harness(vec![text_reply("unexpected")]).await;
    let s = h.app.create_session("demo", None).unwrap();
    let engine = forge_server::engine::spawn(&h.app, &s).await.unwrap();
    let path = h.project.path().join("demo");
    std::fs::rename(&path, h.project.path().join("retired")).unwrap();
    std::fs::create_dir(&path).unwrap();
    let error = engine.prompt("inspect".into()).await.unwrap_err();
    assert!(error.contains("project root changed"), "{error}");
    assert!(engine.is_dead());
    assert!(s.turn_is_free());
    assert!(s.context().await.unwrap().is_empty());
    assert_eq!(h.mock.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn restored_transcript_reaches_the_model() {
    let h = harness(vec![
        text_reply("earlier answer"),
        text_reply("next answer"),
    ])
    .await;
    let session = h.app.create_session("demo", None).unwrap();
    drive(&h.app, &session, "earlier question", None)
        .await
        .unwrap();
    let agent = forge_server::engine::agent::spawn(&h.app, &session)
        .await
        .unwrap();
    agent.prompt("next question".to_owned()).await.unwrap();

    let body = h.mock.requests.lock().unwrap()[1].clone();
    let question = body.find("earlier question").expect("the restored turn");
    let answer = body.find("earlier answer").expect("the restored reply");
    let next = body.find("next question").expect("the new prompt");
    assert!(
        question < answer && answer < next,
        "the transcript must reach the model in order: {body}"
    );
}

#[tokio::test]
async fn restart_keeps_the_transcript() {
    let h = harness(vec![
        text_reply("first answer"),
        text_reply("second answer"),
    ])
    .await;
    let session = h.app.create_session("demo", None).unwrap();
    let id = session.id.clone();
    drive(&h.app, &session, "first question", None)
        .await
        .unwrap();
    assert_eq!(session.context().await.unwrap().len(), 2);
    drop(session);
    drop(h.app);

    let app = App::load(h.cfg.clone()).unwrap();
    let session = app.get(&id).expect("the session survives the restart");
    assert_eq!(session.meta().status, forge_protocol::SessionStatus::Idle);
    let agent = forge_server::engine::agent::spawn(&app, &session)
        .await
        .unwrap();
    agent.prompt("second question".to_owned()).await.unwrap();

    let body = h.mock.requests.lock().unwrap().last().cloned().unwrap();
    let question = body.find("first question").expect("the first prompt");
    let answer = body.find("first answer").expect("the first reply");
    let next = body.find("second question").expect("the new prompt");
    assert!(
        question < answer && answer < next,
        "the exchange before the restart must still be there: {body}"
    );
}

#[tokio::test]
async fn the_data_dir_holds_the_session_log() {
    let h = harness(vec![text_reply("hi")]).await;
    let session = h.app.create_session("demo", None).unwrap();
    drive(&h.app, &session, "hello", None).await.unwrap();
    let events = session
        .events(0, session.commit().await.unwrap())
        .await
        .unwrap();
    assert!(
        events
            .iter()
            .any(|e| matches!(e.kind, EventKind::MessageDelta { .. }))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e.kind, EventKind::MessageDone))
    );
    assert!(h.data.path().join("sessions/forge.db").is_file());
}

#[tokio::test]
async fn failed_requests_keep_the_last_valid_measurement_and_prefix() {
    let h = harness(vec![
        text_reply("first result"),
        "status:400\n{\"error\":{\"message\":\"invalid request\"}}".to_owned(),
        text_reply("third result"),
    ])
    .await;
    let s = h.app.create_session("demo", None).unwrap();
    let agent = forge_server::engine::spawn(&h.app, &s).await.unwrap();
    agent.prompt("first".into()).await.unwrap();
    let before = s.meta().usage;
    assert!(agent.prompt("second".into()).await.is_err());
    let after = s.meta().usage;
    assert_eq!(after.failed_requests, 1);
    assert_eq!(after.last_main_input, before.last_main_input);
    assert_eq!(after.prefix_hash, before.prefix_hash);
    assert_eq!(after.prefix_comparisons, 0);
    agent.prompt("third".into()).await.unwrap();
    assert_eq!(s.meta().usage.prefix_matches, 1);
    let requests = h.mock.requests.lock().unwrap();
    assert!(requests[2].starts_with(&requests[0][..requests[0].len() - 2]));
}

#[tokio::test]
async fn a_reduced_cap_keeps_the_accepted_prefix_until_the_next_user_turn() {
    let h = harness(vec![
        "status:400\n{\"error\":{\"message\":\"context_length_exceeded\"}}".into(),
        tool_call("read", "read", r#"{"path":"notes.txt"}"#),
        text_reply("read"),
        text_reply("fresh"),
    ])
    .await;
    let s = h.app.create_session("demo", None).unwrap();
    let agent = forge_server::engine::spawn(&h.app, &s).await.unwrap();
    agent.prompt("inspect".into()).await.unwrap();
    assert_eq!(s.meta().usage.prefix_matches, 1);
    agent.prompt("next".into()).await.unwrap();
    let requests = h.mock.requests.lock().unwrap();
    let caps: Vec<_> = requests
        .iter()
        .map(|body| {
            serde_json::from_str::<serde_json::Value>(body).unwrap()["max_tokens"]
                .as_u64()
                .unwrap()
        })
        .collect();
    assert_eq!(caps, [1024, 512, 512, 1024]);
    assert!(requests[2].starts_with(&requests[1][..requests[1].len() - 2]));
}

#[tokio::test]
async fn the_model_receives_exactly_the_displayed_unicode_choice() {
    let choice = "ø".repeat(120);
    let args = serde_json::json!({"question":"Choose","options":[choice],"allow_custom":false});
    let h = harness(vec![
        tool_call("q", "ask_user", &args.to_string()),
        text_reply("noted"),
    ])
    .await;
    let s = h.app.create_session("demo", None).unwrap();
    drive(&h.app, &s, "ask", Some("opt-0")).await.unwrap();
    let events = s.events(0, s.commit().await.unwrap()).await.unwrap();
    let shown = events
        .iter()
        .find_map(|e| match &e.kind {
            EventKind::PermissionRequest { options, .. } => Some(&options[0].name),
            _ => None,
        })
        .unwrap();
    assert_eq!(shown, &choice);
    let next = request(&h, 1);
    let result = next["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(result["content"], format!("the user answered: {shown}"));
}

#[tokio::test]
async fn large_overwrites_warn_before_the_clipped_preview() {
    let content = "x".repeat(20_000);
    let args = serde_json::json!({"path":"large.txt","content":content});
    let h = harness(vec![
        tool_call("w", "edit", &args.to_string()),
        text_reply("stopped"),
    ])
    .await;
    let s = h.app.create_session("demo", None).unwrap();
    drive(&h.app, &s, "write", Some("reject")).await.unwrap();
    let events = s.events(0, s.commit().await.unwrap()).await.unwrap();
    assert!(events.iter().any(|e| matches!(&e.kind,EventKind::PermissionRequest{title,..} if title.starts_with("Partial preview") && title.contains("large.txt") && title.len() <= 16_384)));
    assert!(!h.project.path().join("demo/large.txt").exists());
}

#[tokio::test]
async fn a_question_does_not_preapprove_actions_in_the_same_reply() {
    for auto in [true, false] {
        let batch = sse(&[
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"w","function":{"name":"edit","arguments":"{\"path\":\"unexpected\",\"content\":\"wrong\"}"}},{"index":1,"id":"q","function":{"name":"ask_user","arguments":"{\"question\":\"Which?\",\"options\":[\"Neither\"]}"}},{"index":2,"id":"b","function":{"name":"bash","arguments":"{\"command\":\"touch unexpected\"}"}}]},"finish_reason":"tool_calls"}]}"#,
        ]);
        let h = harness(vec![batch, text_reply("noted")]).await;
        let s = h.app.create_session("demo", None).unwrap();
        if auto {
            assert!(
                forge_server::slash::handle(&h.app, Some(s.clone()), "/yolo")
                    .await
                    .ok
            );
        }
        let agent = forge_server::engine::spawn(&h.app, &s).await.unwrap();
        let mut events = s.subscribe();
        let task = tokio::spawn(async move { agent.prompt("ask first".into()).await });
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let wire = events.recv().await.unwrap();
                if let Some(EventEnvelope {
                    kind:
                        EventKind::PermissionRequest {
                            req_id, options, ..
                        },
                    ..
                }) = parse(wire.line())
                {
                    assert_eq!(options[0].kind, "answer");
                    s.resolve_permission(&req_id, Some("opt-0".into()));
                    break;
                }
            }
            assert_eq!(task.await.unwrap().unwrap(), "end_turn");
        })
        .await
        .unwrap();
        assert!(!h.project.path().join("demo/unexpected").exists());
        let next = request(&h, 1);
        let answers: Vec<_> = next["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "tool")
            .map(|m| m["content"].as_str().unwrap())
            .collect();
        assert!(
            answers[0].contains("did not run")
                && answers[1].contains("Neither")
                && answers[2].contains("did not run")
        );
    }
}

#[tokio::test]
async fn read_only_children_have_separate_storage_and_no_write_tools() {
    if !forge_server::engine::sandbox::available() {
        return;
    }
    let h = harness(vec![
        tool_call("a","bash",r#"{"command":"echo parent > \"$FORGE_CHECKS/private\""}"#),
        delegation(),
        tool_call("b","bash",r#"{"command":"test ! -w . && test ! -e \"$FORGE_CHECKS/private\" && echo independent"}"#),
        text_reply("verified"),
        text_reply("done"),
    ]).await;
    let s = h.app.create_session("demo", None).unwrap();
    assert!(
        forge_server::slash::handle(&h.app, Some(s.clone()), "/readonly")
            .await
            .ok
    );
    let agent = forge_server::engine::spawn(&h.app, &s).await.unwrap();
    let result = tokio::time::timeout(Duration::from_secs(8), agent.prompt("inspect".into()))
        .await
        .unwrap();
    assert_eq!(result.unwrap(), "end_turn");
    let child = request(&h, 2);
    let names: Vec<_> = child["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["function"]["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"bash") && !names.contains(&"edit"));
    let check = request(&h, 3);
    let result = check["messages"].as_array().unwrap().last().unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(
        result.contains("status: ok") && result.contains("independent"),
        "{result}"
    );
}

#[tokio::test]
async fn a_deferred_question_yields_without_running_the_next_call() {
    let batch = sse(&[
        r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"q","function":{"name":"ask_user","arguments":"{\"question\":\"Which?\"}"}},{"index":1,"id":"r","function":{"name":"read","arguments":"{\"path\":\"notes.txt\"}"}}]},"finish_reason":"tool_calls"}]}"#,
    ]);
    let h = harness(vec![batch, text_reply("received")]).await;
    let s = h.app.create_session("demo", None).unwrap();
    assert!(
        forge_server::slash::handle(&h.app, Some(s.clone()), "/yolo")
            .await
            .ok
    );
    assert_eq!(
        drive(&h.app, &s, "plan", Some("other")).await.unwrap(),
        "awaiting_user"
    );
    assert_eq!(h.mock.calls.load(Ordering::SeqCst), 1);
    assert_eq!(s.meta().turns, 0);
    let history = s.context().await.unwrap();
    assert!(
        history
            .last()
            .unwrap()
            .content
            .as_deref()
            .unwrap()
            .contains("did not run")
    );
    assert_eq!(
        drive(&h.app, &s, "my answer", None).await.unwrap(),
        "end_turn"
    );
    assert_eq!(h.mock.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_context_length_rejection_drops_history_and_retries_once() {
    let h = harness(vec![
        "status:400\n{\"error\":{\"message\":\"This model's maximum context length is 128000 tokens\"}}"
            .to_owned(),
        text_reply("recovered"),
    ])
    .await;
    let session = h.app.create_session("demo", None).unwrap();
    let stop = drive(&h.app, &session, "a very long question", None)
        .await
        .unwrap();
    assert_eq!(stop, "end_turn");
    assert_eq!(h.mock.requests.lock().unwrap().len(), 2);

    let events = session
        .events(0, session.commit().await.unwrap())
        .await
        .unwrap();
    assert!(events.iter().any(|e| matches!(
        &e.kind,
        EventKind::SystemNotice { text } if text.contains("context length")
    )));
    let restored = session.context().await.unwrap();
    assert!(restored.iter().any(|message| {
        message
            .content
            .as_deref()
            .is_some_and(|text| text.contains("very long question"))
    }));
}

#[tokio::test]
async fn length_during_reasoning_or_tools_never_replays_a_partial_batch() {
    let thinking = sse(&[
        r#"{"choices":[{"delta":{"reasoning_content":"thinking"},"finish_reason":"length"}]}"#,
    ]);
    let truncated = tool_call("w", "edit", r#"{"path":"blocked.txt","content":"no"}"#).replace(
        r#""finish_reason":"tool_calls""#,
        r#""finish_reason":"length""#,
    );
    let h = harness(vec![thinking, truncated]).await;
    let s = h.app.create_session("demo", None).unwrap();
    let agent = forge_server::engine::spawn(&h.app, &s).await.unwrap();
    for _ in 0..2 {
        let reason = tokio::time::timeout(Duration::from_secs(5), agent.prompt("go".into()))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reason, "max_tokens");
    }
    assert_eq!(h.mock.calls.load(Ordering::SeqCst), 2);
    assert!(
        s.context()
            .await
            .unwrap()
            .iter()
            .all(|m| m.tool_calls.is_empty())
    );
    assert!(!h.project.path().join("demo/blocked.txt").exists());
}

fn interrupted(reply: String) -> String {
    format!("{}\n\n", reply.split_once("\n\n").unwrap().0)
}

#[tokio::test]
async fn an_interrupted_answer_is_continued_once_and_restored_after_restart() {
    let h = harness(vec![
        interrupted(text_reply("first half ")),
        text_reply("second half"),
    ])
    .await;
    let s = h.app.create_session("demo", None).unwrap();
    let (result, events) = drive_collect(&h.app, &s, "answer").await;
    assert_eq!(result.as_deref(), Ok("end_turn"));
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e.kind, EventKind::MessageDone))
            .count(),
        2
    );
    assert_eq!(s.meta().turns, 1);
    let restored = App::load(h.cfg.clone()).unwrap().get(&s.id).unwrap();
    let history = restored.context().await.unwrap();
    let n = history.len();
    assert_eq!(history[n - 3].content.as_deref(), Some("first half "));
    assert_eq!(history[n - 1].content.as_deref(), Some("second half"));
    let requests = h.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let body: serde_json::Value = serde_json::from_str(&requests[1]).unwrap();
    let messages = body["messages"].as_array().unwrap();
    let tail = &messages[messages.len() - 2..];
    assert_eq!(tail[0]["role"], "assistant");
    assert_eq!(tail[0]["content"], "first half ");
    assert_eq!(tail[1]["role"], "user");
    assert!(tail[1]["content"].as_str().unwrap().contains("interrupted"));
}

#[tokio::test]
async fn interrupted_private_output_retries_the_same_context_and_counts_usage() {
    let h = harness(vec![
        "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"thinking\"}}]}\n\n".into(),
        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":9}}\n\n"
            .into(),
        text_reply("recovered"),
    ])
    .await;
    let s = h.app.create_session("demo", None).unwrap();
    assert_eq!(
        drive(&h.app, &s, "start", None).await.as_deref(),
        Ok("end_turn")
    );
    let usage = s.meta().usage;
    assert_eq!((usage.requests, usage.input, usage.output), (3, 32, 13));
    let requests = h.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert!(requests.windows(2).all(|pair| pair[0] == pair[1]));
}

#[tokio::test]
async fn interrupted_streams_stop_at_the_recovery_or_step_limit() {
    for (steps, count) in [(1, 1), (10, 3)] {
        let h = harness_with_limits(
            vec![interrupted(text_reply("fragment")); 4],
            forge_server::limits::Limits {
                max_steps: steps,
                ..Default::default()
            },
        )
        .await;
        let s = h.app.create_session("demo", None).unwrap();
        let err = drive(&h.app, &s, "answer", None).await.unwrap_err();
        assert!(err.contains("complete"), "{err}");
        assert_eq!(h.mock.calls.load(Ordering::SeqCst), count);
        assert_eq!(s.meta().turns, 0);
        let history = s.context().await.unwrap();
        assert_eq!(
            history
                .iter()
                .filter(|m| m.content.as_deref() == Some("fragment"))
                .count(),
            count
        );
        assert_eq!(history.last().unwrap().content.as_deref(), Some("fragment"));
    }
}

#[tokio::test]
async fn a_child_continues_privately_and_returns_both_parts_to_its_parent() {
    let h = harness(vec![
        delegation(),
        interrupted(text_reply("first-")),
        text_reply("second"),
        text_reply("parent"),
    ])
    .await;
    let s = h.app.create_session("demo", None).unwrap();
    let (result, events) = drive_collect(&h.app, &s, "inspect").await;
    assert_eq!(result.as_deref(), Ok("end_turn"));
    assert_eq!(s.meta().usage.child_requests, 2);
    assert!(h.mock.requests.lock().unwrap()[3].contains("first-second"));
    assert!(
        !events
            .iter()
            .any(|e| matches!(&e.kind,EventKind::MessageDelta{text} if text.contains("first-")))
    );
}

#[tokio::test]
async fn cached_agent_uses_global_model_and_effort_on_the_next_prompt() {
    let h = harness(vec![
        text_reply("one"),
        text_reply("two"),
        text_reply("three"),
    ])
    .await;
    let session = h.app.create_session("demo", None).unwrap();
    let other = h.app.create_session("demo", None).unwrap();
    let agent = forge_server::engine::spawn(&h.app, &session).await.unwrap();
    agent.prompt("first".into()).await.unwrap();
    for cmd in ["/model Org/Other", "/reasoning max"] {
        assert!(
            forge_server::slash::handle(&h.app, Some(other.clone()), cmd)
                .await
                .ok
        );
    }
    agent.prompt("second".into()).await.unwrap();
    assert!(
        forge_server::slash::handle(&h.app, Some(other), "/reasoning auto")
            .await
            .ok
    );
    agent.prompt("third".into()).await.unwrap();

    let requests: Vec<serde_json::Value> = h
        .mock
        .requests
        .lock()
        .unwrap()
        .iter()
        .map(|body| serde_json::from_str(body).unwrap())
        .collect();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0]["model"], "test-model");
    assert!(requests[0].get("reasoning_effort").is_none());
    assert_eq!(requests[1]["model"], "Org/Other");
    assert_eq!(requests[1]["reasoning_effort"], "max");
    assert_eq!(requests[2]["model"], "Org/Other");
    assert!(requests[2].get("reasoning_effort").is_none());
}

#[tokio::test]
async fn usage_reports_each_turn_and_not_the_lifetime_maxima() {
    let h = harness(vec![text_reply("one"), text_reply("two")]).await;
    let session = h.app.create_session("demo", None).unwrap();
    let agent = forge_server::engine::spawn(&h.app, &session).await.unwrap();
    let mut events = session.subscribe();
    for expected in [20u32, 20u32] {
        let mut seen: Option<(u32, u32)> = None;
        let turn = tokio::spawn({
            let agent = agent.clone();
            async move { agent.prompt("hi".to_owned()).await }
        });
        while !turn.is_finished() {
            let Ok(Ok(wire)) =
                tokio::time::timeout(Duration::from_millis(200), events.recv()).await
            else {
                continue;
            };
            if let Some(env) = parse(wire.line())
                && let EventKind::Usage {
                    prompt_tokens,
                    completion_tokens,
                    ..
                } = env.kind
            {
                seen = Some((prompt_tokens, completion_tokens));
            }
        }
        let _ = turn.await.unwrap();
        while let Ok(wire) = events.try_recv() {
            if let Some(env) = parse(wire.line())
                && let EventKind::Usage {
                    prompt_tokens,
                    completion_tokens,
                    ..
                } = env.kind
            {
                seen = Some((prompt_tokens, completion_tokens));
            }
        }
        assert_eq!(seen, Some((expected, 4)), "turn usage per turn");
    }
}

#[tokio::test]
async fn a_cancelled_turn_publishes_no_usage() {
    let h = harness(vec![format!("stall:{}", text_reply("never"))]).await;
    let session = h.app.create_session("demo", None).unwrap();
    let agent = forge_server::engine::spawn(&h.app, &session).await.unwrap();
    let mut events = session.subscribe();
    let turn = tokio::spawn({
        let agent = agent.clone();
        async move { agent.prompt("hi".to_owned()).await }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    agent.cancel();
    let reply = turn.await.unwrap();
    assert_eq!(reply.as_deref(), Ok("cancelled"));
    let mut seen = false;
    while let Ok(wire) = events.try_recv() {
        if let Some(env) = parse(wire.line()) {
            seen |= matches!(env.kind, EventKind::Usage { .. });
        }
    }
    assert!(!seen, "a cancelled turn must not report usage");
}

#[tokio::test]
async fn read_only_survives_restart_and_notifies_only_at_access_boundaries() {
    let h = harness((0..6).map(|_| text_reply("ok")).collect()).await;
    let s = h.app.create_session("demo", None).unwrap();
    let agent = forge_server::engine::spawn(&h.app, &s).await.unwrap();
    agent.prompt("one".into()).await.unwrap();
    for (command, text) in [("/yolo", "two"), ("/readonly", "three")] {
        assert!(
            forge_server::slash::handle(&h.app, Some(s.clone()), command)
                .await
                .ok
        );
        agent.prompt(text.into()).await.unwrap();
    }
    let app = App::load(h.cfg.clone()).unwrap();
    let session = app.get(&s.id).unwrap();
    assert_eq!(session.access(), AccessPolicy::ReadOnly);
    let agent = forge_server::engine::spawn(&app, &session).await.unwrap();
    agent.prompt("four".into()).await.unwrap();
    for (command, text) in [("/readonly", "five"), ("/yolo", "six")] {
        assert!(
            forge_server::slash::handle(&app, Some(session.clone()), command)
                .await
                .ok
        );
        agent.prompt(text.into()).await.unwrap();
    }
    let first = request(&h, 0);
    for (i, count) in [0, 0, 1, 1, 2, 2].into_iter().enumerate() {
        let body = request(&h, i);
        assert_eq!(body["tools"], first["tools"]);
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages[0], first["messages"][0]);
        assert!(!body.to_string().to_lowercase().contains("yolo"));
        let records: Vec<_> = messages
            .iter()
            .filter_map(|m| m["content"].as_str())
            .filter(|s| s.starts_with("[Environment]"))
            .collect();
        assert_eq!(records.len(), count);
        if count > 0 {
            assert!(records[0].contains("read-only"));
        }
        if count > 1 {
            assert!(records[1].contains("read-write"));
        }
        if i > 0 {
            let prev = request(&h, i - 1);
            assert!(messages.starts_with(prev["messages"].as_array().unwrap()));
        }
    }
}

#[tokio::test]
async fn read_only_rejects_writes_without_prompts_and_shares_private_checks_within_a_turn() {
    if !forge_server::engine::sandbox::available() {
        return;
    }
    let h = harness(vec![
        tool_call("w", "edit", r#"{"path":"forbidden","content":"bad"}"#),
        tool_call("e", "edit", r#"{"path":"notes.txt","edits":[{"old_text":"alpha","new_text":"bad"}]}"#),
        tool_call("c", "bash", r#"{"command":"test ! -w . && test -z \"$FORGE_SCRATCH\" && test \"$CARGO_NET_OFFLINE\" = true && echo verified > \"$FORGE_CHECKS/data\"","allow_net":true}"#),
        tool_call("d","bash",r#"{"command":"cat \"$FORGE_CHECKS/data\""}"#),
        text_reply("checked"),
        tool_call("f","bash",r#"{"command":"test ! -e \"$FORGE_CHECKS/data\" && echo fresh"}"#),
        text_reply("done")
    ]).await;
    let s = h.app.create_session("demo", None).unwrap();
    assert!(
        forge_server::slash::handle(&h.app, Some(s.clone()), "/readonly")
            .await
            .ok
    );
    let agent = forge_server::engine::spawn(&h.app, &s).await.unwrap();
    for text in ["inspect", "check again"] {
        let result = tokio::time::timeout(Duration::from_secs(8), agent.prompt(text.into()))
            .await
            .unwrap();
        assert_eq!(result.unwrap(), "end_turn");
    }
    assert!(!h.project.path().join("demo/forbidden").exists());
    let last = request(&h, 6);
    let results: Vec<_> = last["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "tool")
        .map(|m| m["content"].as_str().unwrap())
        .collect();
    assert_eq!(results.len(), 5);
    assert!(results[0].contains("read-only") && results[1].contains("read-only"));
    assert!(
        results[2].contains("status: ok")
            && results[3].contains("verified")
            && results[4].contains("fresh"),
        "{results:?}"
    );
    let events = s.events(0, s.commit().await.unwrap()).await.unwrap();
    assert!(
        !events
            .iter()
            .any(|e| matches!(e.kind, EventKind::PermissionRequest { .. }))
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e.kind, EventKind::AccessChanged))
            .count(),
        1
    );
}

#[tokio::test]
async fn targeted_edits_and_whole_file_writes_have_independent_session_grants() {
    for replace_first in [true, false] {
        let replace = r#"{"path":"notes.txt","content":"alpha and gamma"}"#;
        let patch = r#"{"path":"notes.txt","edits":[{"old_text":"alpha","new_text":"delta"}]}"#;
        let (first, second) = if replace_first {
            (replace, patch)
        } else {
            (patch, replace)
        };
        let h = harness(vec![
            tool_call("read-a", "read", r#"{"path":"notes.txt"}"#),
            tool_call("first", "edit", first),
            text_reply("saved"),
            tool_call("read-b", "read", r#"{"path":"notes.txt"}"#),
            tool_call("second", "edit", second),
            text_reply("done"),
        ])
        .await;
        let s = h.app.create_session("demo", None).unwrap();
        drive(&h.app, &s, "first", Some("allow_always"))
            .await
            .unwrap();
        drive(&h.app, &s, "second", Some("reject")).await.unwrap();
        let actual = std::fs::read_to_string(h.project.path().join("demo/notes.txt")).unwrap();
        assert_eq!(
            actual,
            if replace_first {
                "alpha and gamma"
            } else {
                "delta\nbeta\ngamma\n"
            }
        );
        let events = s.events(0, s.commit().await.unwrap()).await.unwrap();
        let labels: Vec<_> = events
            .iter()
            .filter_map(|event| match &event.kind {
                EventKind::PermissionRequest { options, .. } => options
                    .iter()
                    .find(|option| option.id == "allow_always")
                    .map(|option| &option.name),
                _ => None,
            })
            .collect();
        assert_eq!(labels.len(), 2);
        assert_ne!(labels[0], labels[1]);
    }
}

#[tokio::test]
async fn an_ambiguous_edit_never_opens_an_approval_dialog() {
    let h = harness(vec![
        tool_call(
            "bad",
            "edit",
            r#"{"path":"oops","content":"test","edits":[]}"#,
        ),
        text_reply("done"),
    ])
    .await;
    let s = h.app.create_session("demo", None).unwrap();
    drive(&h.app, &s, "test", Some("allow_always"))
        .await
        .unwrap();
    let events = s.events(0, s.commit().await.unwrap()).await.unwrap();
    assert!(
        !events
            .iter()
            .any(|e| matches!(e.kind, EventKind::PermissionRequest { .. }))
    );
    assert!(
        request(&h, 1)["messages"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()["content"]
            .as_str()
            .unwrap()
            .contains("exactly one")
    );
    assert!(!h.project.path().join("demo/oops").exists());
}

#[tokio::test]
async fn a_child_can_discover_and_read_evidence_without_shell_access() {
    let h = harness(vec![
        delegation(),
        tool_call("ls", "read", r#"{"path":"."}"#),
        tool_call("find", "search", r#"{"glob":"*.txt","pattern":"beta"}"#),
        tool_call(
            "line",
            "read",
            r#"{"path":"notes.txt","offset":2,"limit":1}"#,
        ),
        text_reply("found beta"),
        text_reply("done"),
    ])
    .await;
    let s = h.app.create_session("demo", None).unwrap();
    drive(&h.app, &s, "review", Some("reject")).await.unwrap();
    for (index, expected) in [
        (2, "notes.txt"),
        (3, "notes.txt:2: beta"),
        (4, "beta"),
        (5, "found beta"),
    ] {
        let body = request(&h, index);
        let last = body["messages"].as_array().unwrap().last().unwrap();
        assert_eq!(last["role"], "tool");
        assert!(
            last["content"].as_str().unwrap().contains(expected),
            "{last}"
        );
    }
    let events = s.events(0, s.commit().await.unwrap()).await.unwrap();
    assert!(
        !events
            .iter()
            .any(|e| matches!(e.kind, EventKind::PermissionRequest { .. }))
    );
}

#[tokio::test]
async fn access_changes_discard_manual_grants() {
    for command in ["/yolo", "/readonly"] {
        let h = harness(vec![
            tool_call("w1", "edit", r#"{"path":"first","content":"ok"}"#),
            text_reply("saved"),
            tool_call("w2", "edit", r#"{"path":"second","content":"blocked"}"#),
            text_reply("done"),
        ])
        .await;
        let s = h.app.create_session("demo", None).unwrap();
        drive(&h.app, &s, "first", Some("allow_always"))
            .await
            .unwrap();
        for _ in 0..2 {
            assert!(
                forge_server::slash::handle(&h.app, Some(s.clone()), command)
                    .await
                    .ok
            );
        }
        drive(&h.app, &s, "second", Some("reject")).await.unwrap();
        assert!(h.project.path().join("demo/first").exists());
        assert!(!h.project.path().join("demo/second").exists());
        let events = s.events(0, s.commit().await.unwrap()).await.unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e.kind, EventKind::PermissionRequest { .. }))
                .count(),
            2
        );
    }
}

#[tokio::test]
async fn a_dropped_turn_keeps_the_partial_answer() {
    let head = "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n";
    let reply = format!("split:{head}\u{1}data: [DONE]\n\n");
    let h = harness(vec![reply, text_reply("second")]).await;
    let session = h.app.create_session("demo", None).unwrap();
    let agent = forge_server::engine::spawn(&h.app, &session).await.unwrap();
    let dropped =
        tokio::time::timeout(Duration::from_millis(150), agent.prompt("hi".to_owned())).await;
    assert!(dropped.is_err(), "the turn is dropped mid-stream");
    let stored = session.context().await.unwrap();
    assert!(
        stored
            .iter()
            .any(|m| m.content.as_deref() == Some("partial")),
        "the partial answer must survive: {stored:?}"
    );
}

#[tokio::test]
async fn a_killed_turn_flushes_the_partial_answer() {
    let head = "data: {\"choices\":[{\"delta\":{\"content\":\"half\"}}]}\n\n";
    let reply = format!("split:{head}\u{1}data: [DONE]\n\n");
    let h = harness(vec![reply]).await;
    let session = h.app.create_session("demo", None).unwrap();
    let agent = forge_server::engine::spawn(&h.app, &session).await.unwrap();
    let turn = tokio::spawn({
        let agent = agent.clone();
        async move { agent.prompt("hi".to_owned()).await }
    });
    tokio::time::sleep(Duration::from_millis(120)).await;
    agent.kill();
    let _ = turn.await;
    let stored = session.context().await.unwrap();
    assert!(
        stored.iter().any(|m| m.content.as_deref() == Some("half")),
        "a killed turn keeps what the user already saw: {stored:?}"
    );
}

#[tokio::test]
async fn repository_instructions_only_reach_the_model_through_an_explicit_read() {
    let h = harness(vec![
        delegation(),
        text_reply("child report"),
        text_reply("first answer"),
        tool_call("notes", "read", r#"{"path":"AGENTS.md"}"#),
        text_reply("second answer"),
    ])
    .await;
    let s = h.app.create_session("demo", None).unwrap();
    let path = h.project.path().join("demo/AGENTS.md");
    std::fs::write(&path, "original repository note").unwrap();
    let agent = forge_server::engine::spawn(&h.app, &s).await.unwrap();
    assert_eq!(agent.prompt("inspect".into()).await.unwrap(), "end_turn");
    std::fs::write(&path, "updated repository note").unwrap();
    assert_eq!(
        agent.prompt("read the file".into()).await.unwrap(),
        "end_turn"
    );

    let requests = h.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 5);
    assert!(requests[3].starts_with(&requests[2][..requests[2].len() - 2]));
    for request in &requests[..4] {
        assert!(!request.contains("repository note"));
    }
    let last: serde_json::Value = serde_json::from_str(&requests[4]).unwrap();
    let result = last["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(result["role"], "tool");
    assert!(
        result["content"]
            .as_str()
            .unwrap()
            .contains("updated repository note")
    );
    assert_eq!(requests[4].matches("repository note").count(), 1);
}

#[tokio::test]
async fn project_notes_extend_the_prefix_without_rewriting_past_requests() {
    let h = harness(vec![
        text_reply("first"),
        text_reply("second"),
        text_reply("third"),
    ])
    .await;
    let s = h.app.create_session("demo", None).unwrap();
    let dir = h.project.path().join("demo/.forge");
    std::fs::create_dir(&dir).unwrap();
    let file = dir.join("MEMORY.md");
    std::fs::write(&file, "old fact").unwrap();
    drive(&h.app, &s, "a", None).await.unwrap();
    drive(&h.app, &s, "b", None).await.unwrap();
    std::fs::write(&file, "updated fact").unwrap();
    drive(&h.app, &s, "c", None).await.unwrap();
    let requests = h.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    for pair in requests.windows(2) {
        assert!(pair[1].starts_with(&pair[0][..pair[0].len() - 2]));
    }
    assert_eq!(requests[2].matches("old fact").count(), 1);
    assert_eq!(requests[2].matches("updated fact").count(), 1);
    let parsed: serde_json::Value = serde_json::from_str(&requests[2]).unwrap();
    assert_eq!(parsed["messages"][1]["role"], "user");
    assert!(
        !parsed["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("old fact")
    );
}

#[tokio::test]
async fn a_full_attachment_survives_compaction_before_the_next_request() {
    let h = harness(vec![
        text_reply(&"a".repeat(67_200)),
        text_reply("HANDOFF\nEarlier task complete."),
        text_reply("done"),
    ])
    .await;
    let s = h.app.create_session("demo", None).unwrap();
    let agent = forge_server::engine::spawn(&h.app, &s).await.unwrap();
    agent.prompt("earlier work".into()).await.unwrap();
    assert_eq!(s.meta().usage.compactions, 0);
    let framing = "\n\n[document: test.txt]\n\n[/document]";
    let length = 11_200 * forge_protocol::TEXT_BYTES_PER_TOKEN - framing.len();
    let prompt = format!(
        "inspect\n\n[document: test.txt]\n{}\n[/document]",
        "z".repeat(length)
    );
    agent.prompt(prompt.clone()).await.unwrap();
    assert_eq!(s.meta().usage.compactions, 1);
    let history = s.context().await.unwrap();
    assert!(history.iter().any(|m| m.content.as_ref() == Some(&prompt)));
    let requests = h.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert!(!requests[1].contains("[document: test.txt]"));
    let last: serde_json::Value = serde_json::from_str(&requests[2]).unwrap();
    assert_eq!(
        last["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["content"] == prompt)
            .count(),
        1
    );
    assert!(!requests[2].contains(&"a".repeat(5000)));
}

#[tokio::test]
async fn compaction_uses_the_turn_model_and_persists_only_the_handoff() {
    let h = harness(vec![
        text_reply(&"e".repeat(120_000)),
        text_reply("HANDOFF\nPreserve the SQLite transaction."),
        text_reply("finished"),
    ])
    .await;
    let s = h.app.create_session("demo", None).unwrap();
    for cmd in ["/model org/selected", "/reasoning max"] {
        assert!(
            forge_server::slash::handle(&h.app, Some(s.clone()), cmd)
                .await
                .ok
        );
    }
    let agent = forge_server::engine::spawn(&h.app, &s).await.unwrap();
    agent.prompt("inspect".into()).await.unwrap();
    agent.prompt("continue".into()).await.unwrap();
    let usage = s.meta().usage;
    assert_eq!(
        (usage.requests, usage.child_requests, usage.summary_requests),
        (3, 0, 1)
    );
    assert_eq!((usage.compactions, usage.summaries_used), (1, 1));
    let active = s.context().await.unwrap();
    assert!(
        active[0]
            .content
            .as_deref()
            .unwrap()
            .contains("Preserve the SQLite transaction")
    );
    assert!(
        active
            .iter()
            .any(|m| m.content.as_deref() == Some("continue"))
    );
    let events = s.events(0, s.commit().await.unwrap()).await.unwrap();
    assert!(
        !events
            .iter()
            .any(|e| matches!(&e.kind, EventKind::MessageDelta { text }
        if text.contains("Preserve the SQLite transaction")))
    );
    drop(agent);
    h.app.shutdown_storage().await.unwrap();
    let reopened = App::load(h.cfg.clone()).unwrap();
    let session = reopened.get(&s.id).unwrap();
    assert_eq!(session.context().await.unwrap(), active);
    drive(&reopened, &session, "continue after restart", None)
        .await
        .unwrap();
    assert_eq!(
        session.meta().usage.prefix_matches,
        usage.prefix_matches + 1
    );
    let requests = h.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    assert!(requests[3].starts_with(&requests[2][..requests[2].len() - 2]));
    for body in requests.iter() {
        let request: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(request["model"], "org/selected");
        assert_eq!(request["reasoning_effort"], "max");
        assert_eq!(request["max_tokens"], 1024);
    }
    assert!(requests[1].contains("Pause the coding task"));
    assert!(!requests[2].contains("Pause the coding task"));
    assert!(requests[2].contains("Preserve the SQLite transaction"));
}

#[tokio::test]
async fn repeated_compaction_and_restart_preserve_a_project_withdrawal() {
    let h = harness(vec![
        tool_call("read", "read", r#"{"path":"notes.txt"}"#),
        text_reply(&"a".repeat(120_000)),
        text_reply("HANDOFF\nFirst checkpoint"),
        text_reply(&"b".repeat(120_000)),
        text_reply("HANDOFF\nSecond checkpoint"),
        text_reply("finished"),
        text_reply("acknowledged"),
        text_reply("done"),
    ])
    .await;
    let dir = h.project.path().join("demo/.forge");
    std::fs::create_dir(&dir).unwrap();
    let file = dir.join("MEMORY.md");
    let notes = "p".repeat(4096);
    std::fs::write(&file, &notes).unwrap();
    let session = h.app.create_session("demo", None).unwrap();
    let agent = forge_server::engine::spawn(&h.app, &session).await.unwrap();
    for prompt in ["inspect", "continue", "check again"] {
        assert_eq!(agent.prompt(prompt.into()).await.unwrap(), "end_turn");
    }
    let usage = session.meta().usage;
    assert_eq!((usage.compactions, usage.summaries_used), (2, 2));
    let active = session.context().await.unwrap();
    drop(agent);
    h.app.shutdown_storage().await.unwrap();
    std::fs::remove_file(file).unwrap();
    let reopened = App::load(h.cfg.clone()).unwrap();
    let restored = reopened.get(&session.id).unwrap();
    assert_eq!(restored.context().await.unwrap(), active);
    let agent = forge_server::engine::spawn(&reopened, &restored)
        .await
        .unwrap();
    agent.prompt("after restart".into()).await.unwrap();
    agent.prompt("one more".into()).await.unwrap();
    let requests = h.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 8);
    assert!(requests[5].contains("Second checkpoint"));
    assert_eq!(requests[5].matches(&notes).count(), 1);
    for pair in requests[5..].windows(2) {
        assert!(pair[1].starts_with(&pair[0][..pair[0].len() - 2]));
        assert_eq!(pair[1].matches("Project notes removed").count(), 1);
    }
}

#[tokio::test]
async fn cancelling_a_handoff_preserves_the_original_context() {
    let h = harness(vec![
        text_reply(&"e".repeat(120_000)),
        format!("stall:{}", text_reply("HANDOFF\nNever install this.")),
    ])
    .await;
    let s = h.app.create_session("demo", None).unwrap();
    let agent = forge_server::engine::spawn(&h.app, &s).await.unwrap();
    agent.prompt("inspect".into()).await.unwrap();
    let worker = agent.clone();
    let pending = tokio::spawn(async move { worker.prompt("continue".into()).await });
    tokio::time::timeout(Duration::from_secs(5), async {
        while h.mock.calls.load(Ordering::SeqCst) < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    agent.cancel();
    assert_eq!(pending.await.unwrap().unwrap(), "cancelled");
    assert_eq!(s.meta().usage.compactions, 0);
    let active = s.context().await.unwrap();
    assert!(active.iter().any(|m| m.text_len() >= 120_000));
    assert_eq!(active.last().unwrap().content.as_deref(), Some("continue"));
}

#[tokio::test]
async fn last_available_step_is_reserved_for_the_actual_answer() {
    let h = harness_with_limits(
        vec![text_reply(&"e".repeat(120_000)), text_reply("finished")],
        forge_server::limits::Limits {
            max_steps: 1,
            ..Default::default()
        },
    )
    .await;
    let s = h.app.create_session("demo", None).unwrap();
    let agent = forge_server::engine::spawn(&h.app, &s).await.unwrap();
    agent.prompt("inspect".into()).await.unwrap();
    agent.prompt("continue".into()).await.unwrap();
    assert_eq!(s.meta().usage.summary_requests, 0);
    assert_eq!(s.meta().usage.compactions, 1);
    let active = s.context().await.unwrap();
    assert_eq!(active.last().unwrap().content.as_deref(), Some("finished"));
}

#[tokio::test]
async fn compaction_tool_calls_are_ignored_and_local_excerpts_survive() {
    let h = harness(vec![
        text_reply(&"e".repeat(120_000)),
        tool_call("w", "edit", r#"{"path":"blocked.txt","content":"no"}"#),
        text_reply("finished"),
    ])
    .await;
    let s = h.app.create_session("demo", None).unwrap();
    drive(&h.app, &s, "inspect", None).await.unwrap();
    drive(&h.app, &s, "continue", None).await.unwrap();
    assert_eq!(s.meta().usage.summary_requests, 1);
    assert_eq!(s.meta().usage.summaries_used, 0);
    assert!(!h.project.path().join("demo/blocked.txt").exists());
    let active = s.context().await.unwrap();
    assert!(
        active[0]
            .content
            .as_deref()
            .unwrap()
            .contains("Earlier session excerpts")
    );
    assert_eq!(active.last().unwrap().content.as_deref(), Some("finished"));
}

#[tokio::test]
async fn main_agent_can_recover_archived_evidence_after_context_rejection() {
    let h = harness(vec![
        text_reply(&format!("archived evidence {}", "x".repeat(30_000))),
        "status:400\n{\"error\":{\"message\":\"context_length_exceeded\"}}".to_owned(),
        text_reply("HANDOFF\nThe investigation has started. Verify earlier results."),
        tool_call("r", "recall", r#"{"query":"ARCHIVED evidence"}"#),
        text_reply("recovered"),
    ])
    .await;
    let s = h.app.create_session("demo", None).unwrap();
    drive(&h.app, &s, "inspect", None).await.unwrap();
    drive(&h.app, &s, "continue", None).await.unwrap();
    assert_eq!(s.meta().usage.compactions, 1);
    assert_eq!(s.meta().usage.summary_requests, 1);
    assert_eq!(s.meta().usage.summaries_used, 1);
    let active = s.context().await.unwrap();
    assert!(
        active[0]
            .content
            .as_deref()
            .unwrap()
            .contains("Verify earlier results")
    );
    assert!(active.iter().any(|m| {
        m.tool_call_id.as_deref() == Some("r")
            && m.content
                .as_deref()
                .is_some_and(|s| s.contains("archived evidence"))
    }));
    assert!(active.iter().all(|m| m.text_len() < 30_000));
    let restarted = App::load(h.cfg.clone()).unwrap();
    assert_eq!(
        restarted.get(&s.id).unwrap().context().await.unwrap(),
        active
    );
    let requests = h.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 5);
    assert!(requests[4].starts_with(&requests[3][..requests[3].len() - 2]));
}

#[tokio::test]
async fn filtered_unknown_and_unfinished_batches_never_reach_permissions_or_history() {
    let batch = tool_call("w", "edit", r#"{"path":"unexpected.txt","content":"bad"}"#);
    let marker = r#""finish_reason":"tool_calls""#;
    let h = harness(vec![
        batch.replace(marker, r#""finish_reason":"content_filter""#),
        batch.replace(marker, r#""finish_reason":"unknown""#),
        batch.replace(marker, r#""finish_reason":null"#),
        batch.replace(r#""index":0"#, r#""index":2"#),
        batch.replace(r#""delta":{}"#, r#""delta":{"refusal":"declined"}"#),
    ])
    .await;
    let s = h.app.create_session("demo", None).unwrap();
    for i in 0..5 {
        let result = drive(&h.app, &s, "edit", None).await;
        if matches!(i, 0 | 4) {
            assert_eq!(result.as_deref(), Ok("refusal"));
        } else {
            assert!(result.is_err());
        }
    }
    assert_eq!(s.meta().turns, 0);
    assert_eq!(h.mock.calls.load(Ordering::SeqCst), 5);
    assert!(!h.project.path().join("demo/unexpected.txt").exists());
    assert!(
        s.context()
            .await
            .unwrap()
            .iter()
            .all(|m| m.tool_calls.is_empty())
    );
    let events = s.events(0, s.commit().await.unwrap()).await.unwrap();
    assert!(!events.iter().any(|e| matches!(
        e.kind,
        EventKind::ToolCall { .. } | EventKind::PermissionRequest { .. }
    )));
}

#[tokio::test]
async fn a_bad_second_call_rejects_the_whole_batch_before_a_single_correction() {
    let reply = sse(&[
        r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"a","function":{"name":"edit","arguments":"{\"path\":\"bad.txt\",\"content\":\"x\"}"}},{"index":1,"id":"b","function":{"name":"search","arguments":"{"}}]},"finish_reason":"tool_calls"}]}"#,
    ]);
    let h = harness(vec![reply, text_reply("blocked")]).await;
    let s = h.app.create_session("demo", None).unwrap();
    assert_eq!(drive(&h.app, &s, "work", None).await.unwrap(), "end_turn");
    assert_eq!(h.mock.calls.load(Ordering::SeqCst), 2);
    assert!(!h.project.path().join("demo/bad.txt").exists());
    assert!(
        s.context()
            .await
            .unwrap()
            .iter()
            .all(|m| m.tool_calls.is_empty())
    );
    let requests = h.mock.requests.lock().unwrap();
    assert!(requests[1].contains("arguments were malformed"));
    assert!(!requests[1].contains("bad.txt"));
}

#[tokio::test]
async fn a_persistently_empty_answer_is_a_failure_and_a_new_turn_is_independent() {
    let mut replies = vec![text_reply(""); 3];
    replies.push(text_reply("next"));
    let h = harness(replies).await;
    let s = h.app.create_session("demo", None).unwrap();
    let agent = forge_server::engine::spawn(&h.app, &s).await.unwrap();
    assert!(
        agent
            .prompt("answer".into())
            .await
            .unwrap_err()
            .contains("no visible answer")
    );
    assert_eq!(s.meta().turns, 0);
    assert_eq!(h.mock.calls.load(Ordering::SeqCst), 3);
    assert_eq!(agent.prompt("another".into()).await.unwrap(), "end_turn");
    assert_eq!(s.meta().turns, 1);
}

#[tokio::test]
async fn alternating_identical_results_stop_before_the_fifth_execution() {
    let read = tool_call("r", "read", r#"{"path":"notes.txt"}"#);
    let list = tool_call("l", "read", r#"{"path":"."}"#);
    let h = harness(vec![
        read.clone(),
        list.clone(),
        read.clone(),
        list,
        read.clone(),
        read,
    ])
    .await;
    let s = h.app.create_session("demo", None).unwrap();
    let result = drive(&h.app, &s, "inspect", None).await.unwrap();
    assert_eq!(result, "aborted");
    assert_eq!(h.mock.calls.load(Ordering::SeqCst), 6);
    let history = s.context().await.unwrap();
    assert_eq!(
        history.iter().filter(|m| m.tool_call_id.is_some()).count(),
        4
    );
    assert_eq!(s.meta().turns, 0);
}

#[tokio::test]
async fn a_long_rate_limit_is_not_a_context_rejection() {
    let h = harness(vec!["rate:3600".into()]).await;
    let s = h.app.create_session("demo", None).unwrap();
    let result = drive(&h.app, &s, "inspect", None).await;
    assert!(result.unwrap_err().contains("429"));
    assert_eq!(s.meta().usage.compactions, 0);
    assert_eq!(h.mock.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn cancelling_during_retry_after_does_not_send_another_request() {
    for (reply, notice) in [
        ("rate:60".to_owned(), "HTTP 429"),
        (
            format!("delayed:{}", interrupted(text_reply("partial"))),
            "connection lost",
        ),
    ] {
        let h = harness(vec![reply]).await;
        let s = h.app.create_session("demo", None).unwrap();
        let agent = forge_server::engine::spawn(&h.app, &s).await.unwrap();
        let mut events = s.subscribe();
        let runner = tokio::spawn({
            let agent = agent.clone();
            async move { agent.prompt("inspect".into()).await }
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let wire = events.recv().await.unwrap();
                if let Some(env) = parse(wire.line())
                    && matches!(env.kind, EventKind::SystemNotice { text } if text.contains(notice))
                {
                    break;
                }
            }
            agent.cancel();
            assert_eq!(runner.await.unwrap().unwrap(), "cancelled");
        })
        .await
        .unwrap();
        assert_eq!(h.mock.calls.load(Ordering::SeqCst), 1);
        assert_eq!(s.meta().turns, 0);
        if notice == "connection lost" {
            let history = s.context().await.unwrap();
            assert_eq!(history.last().unwrap().content.as_deref(), Some("partial"));
        }
    }
}

#[tokio::test]
async fn only_model_progress_extends_the_output_deadline() {
    let h = harness_with_timeout(
        vec![
            "ticks:heartbeat".into(),
            "ticks:heartbeat".into(),
            "ticks:heartbeat".into(),
            "ticks:usage".into(),
            "ticks:usage".into(),
            "ticks:usage".into(),
            "ticks:active".into(),
        ],
        Default::default(),
        Duration::from_millis(450),
    )
    .await;
    for expected in ["x", "waiting"] {
        let s = h.app.create_session("demo", None).unwrap();
        let err = drive(&h.app, &s, "waiting", None).await.unwrap_err();
        assert!(err.contains("waiting for model output"), "{err}");
        let messages = s.context().await.unwrap();
        assert_eq!(messages.last().unwrap().content.as_deref(), Some(expected));
    }
    let s = h.app.create_session("demo", None).unwrap();
    assert_eq!(
        drive(&h.app, &s, "long answer", None).await.as_deref(),
        Ok("end_turn")
    );
    assert_eq!(
        s.context()
            .await
            .unwrap()
            .last()
            .unwrap()
            .content
            .as_deref(),
        Some("xxxxxxxxxxxxxxxxxxxx")
    );
    assert_eq!(h.mock.calls.load(Ordering::SeqCst), 7);
}

#[tokio::test]
async fn slow_chunked_json_progress_prevents_duplicate_requests() {
    let h = harness_with_timeout(
        vec!["ticks:json".into()],
        Default::default(),
        Duration::from_millis(450),
    )
    .await;
    let s = h.app.create_session("demo", None).unwrap();
    assert_eq!(
        drive(&h.app, &s, "long JSON answer", None).await.as_deref(),
        Ok("end_turn")
    );
    assert_eq!(h.mock.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        s.context()
            .await
            .unwrap()
            .last()
            .unwrap()
            .content
            .as_deref(),
        Some("xxxxxxxxxxxxxxxxxxx")
    );
}

#[tokio::test]
async fn explicit_errors_and_redirects_do_not_repeat_the_request() {
    let h = harness(vec![
        "document:{\"error\":{\"message\":\"quota depleted\"}}".into(),
        "event: error\ndata: {\"message\":\"backend rejected request\"}\n\n".into(),
        "no-retry".into(),
        "ms-limit".into(),
        "redirect".into(),
    ])
    .await;
    for (index, reason) in ["quota depleted", "backend rejected", "503", "429", "307"]
        .iter()
        .enumerate()
    {
        let s = h.app.create_session("demo", None).unwrap();
        let error = drive(&h.app, &s, "check", None).await.unwrap_err();
        assert!(error.contains(reason), "{error}");
        assert_eq!(h.mock.calls.load(Ordering::SeqCst), index + 1);
    }
}

#[tokio::test]
async fn json_completion_without_streaming_uses_the_same_tool_and_usage_path() {
    let h=harness(vec![
        r#"document:{"choices":[{"message":{"role":"assistant","tool_calls":[{"id":"read","type":"function","function":{"name":"read","arguments":"{\"path\":\"notes.txt\"}"}}]},"finish_reason":"tool_calls"}]}"#.into(),
        r#"document:{"choices":[{"message":{"role":"assistant","content":"read notes"},"finish_reason":"stop"}],"usage":{"prompt_tokens":72,"completion_tokens":9,"prompt_cache_hit_tokens":44}}"#.into(),
    ]).await;
    let s = h.app.create_session("demo", None).unwrap();
    assert_eq!(
        drive(&h.app, &s, "read", None).await.as_deref(),
        Ok("end_turn")
    );
    let history = s.context().await.unwrap();
    assert_eq!(
        history.last().unwrap().content.as_deref(),
        Some("read notes")
    );
    let requests = h.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests[1].contains("alpha"));
    assert_eq!(s.meta().usage.last_main_input, Some(72));
    assert_eq!(s.meta().usage.last_main_cached, Some(44));
}

#[tokio::test]
async fn duplicate_fields_do_not_execute_even_with_automatic_approval() {
    let h = harness(vec![
        tool_call(
            "bad",
            "edit",
            r#"{"path":"one","path":"two","content":"bad"}"#,
        ),
        text_reply("corrected"),
    ])
    .await;
    let s = h.app.create_session("demo", None).unwrap();
    assert!(
        forge_server::slash::handle(&h.app, Some(s.clone()), "/yolo")
            .await
            .ok
    );
    drive(&h.app, &s, "work", None).await.unwrap();
    for file in ["demo/one", "demo/two"] {
        assert!(!h.project.path().join(file).exists());
    }
    assert!(
        s.context()
            .await
            .unwrap()
            .iter()
            .all(|m| m.tool_calls.is_empty())
    );
}

#[tokio::test]
async fn streamed_tool_identity_survives_empty_continuations_but_conflicts_stop_dispatch() {
    let stream = sse(&[
        r#"{"choices":[{"delta":{"role":"assistant","tool_calls":[{"index":0,"id":"x","function":{"name":"read","arguments":"{\"path\":"}}]}}]}"#,
        r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"","function":{"name":"","arguments":"\".\"}"}}]},"finish_reason":"tool_calls"}]}"#,
    ]);
    let h = harness(vec![
        stream.clone(),
        text_reply("done"),
        stream.replace(r#""id":"""#, r#""id":"y""#),
        stream.replace(r#""name":"""#, r#""name":"edit""#),
        stream.replace(r#""role":"assistant""#, r#""role":"user""#),
    ])
    .await;
    let s = h.app.create_session("demo", None).unwrap();
    assert_eq!(
        drive(&h.app, &s, "inspect", None).await.unwrap(),
        "end_turn"
    );
    let history = s.context().await.unwrap();
    let call = history.iter().find_map(|m| m.tool_calls.first()).unwrap();
    assert_eq!(call.id, "x");
    assert_eq!(call.name, "read");
    assert_eq!(call.arguments, r#"{"path":"."}"#);
    for _ in 0..3 {
        let other = h.app.create_session("demo", None).unwrap();
        assert!(drive(&h.app, &other, "inspect", None).await.is_err());
        assert!(
            other
                .context()
                .await
                .unwrap()
                .iter()
                .all(|m| m.tool_calls.is_empty())
        );
    }
}

#[tokio::test]
async fn interrupted_tools_discard_the_whole_batch_and_keep_prior_results() {
    let mut batch = interrupted(tool_call(
        "w",
        "edit",
        r#"{"path":"late.txt","content":"bad"}"#,
    ));
    batch.push_str("data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":1,\"id\":\"next\",\"function\":{\"name\":\"edit\",\"arguments\":\"{\"}}]}}]}\n\n");
    let h = harness(vec![
        tool_call("first", "edit", r#"{"path":"prior.txt","content":"prior"}"#),
        batch,
        tool_call("new", "edit", r#"{"path":"new.txt","content":"ok"}"#),
        text_reply("done"),
    ])
    .await;
    let s = h.app.create_session("demo", None).unwrap();
    let (result, events) = drive_collect(&h.app, &s, "write").await;
    assert_eq!(result.as_deref(), Ok("end_turn"));
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e.kind, EventKind::PermissionRequest { .. }))
            .count(),
        2
    );
    let path = h.project.path().join("demo");
    assert!(!path.join("late.txt").exists());
    assert_eq!(std::fs::read_to_string(path.join("new.txt")).unwrap(), "ok");
    let history = s.context().await.unwrap();
    assert_eq!(
        history
            .iter()
            .flat_map(|m| &m.tool_calls)
            .map(|c| c.id.as_str())
            .collect::<Vec<_>>(),
        ["first", "new"]
    );
    let requests = h.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    assert!(requests[2].contains("prior.txt") && !requests[2].contains("late.txt"));
    assert!(requests[2].contains("No calls from that response ran"));
}

#[tokio::test]
async fn refusal_protocol_errors_and_provider_retry_veto_never_resume() {
    let batch = tool_call("w", "edit", r#"{"path":"late.txt","content":"bad"}"#);
    let h = harness(vec![
        batch.replace(
            "data: [DONE]",
            "data: {\"choices\":[{\"delta\":{\"content\":\"late\"}}]}\n\ndata: [DONE]",
        ),
        interrupted(batch) + "data: [DONE]\n\n",
        "data: {\"choices\":[{\"delta\":{\"refusal\":\"declined\"}}]}\n\n".into(),
        format!("veto:{}", interrupted(text_reply("do not retry"))),
        interrupted(text_reply("part"))
            + "event: error\ndata: {\"message\":\"quota depleted\"}\n\n",
    ])
    .await;
    for i in 1..=5 {
        let s = h.app.create_session("demo", None).unwrap();
        assert!(drive(&h.app, &s, "review", None).await.is_err());
        assert_eq!(h.mock.calls.load(Ordering::SeqCst), i);
        assert!(
            s.context()
                .await
                .unwrap()
                .iter()
                .all(|m| m.tool_calls.is_empty())
        );
    }
    assert!(!h.project.path().join("demo/late.txt").exists());
}

#[tokio::test]
async fn terminal_choice_accepts_delayed_usage_or_eof_without_done() {
    let stop = "data: {\"choices\":[{\"delta\":{\"content\":\"complete\"},\"finish_reason\":\"stop\"}]}\n\n";
    let h = harness(vec![
        format!("split:{stop}\u{1}data: {{\"choices\":[],\"usage\":{{\"prompt_tokens\":51}}}}\n\n"),
        stop.into(),
    ])
    .await;
    for i in 1..=2 {
        let s = h.app.create_session("demo", None).unwrap();
        assert_eq!(
            drive(&h.app, &s, "finish", None).await.as_deref(),
            Ok("end_turn")
        );
        if i == 1 {
            assert_eq!(s.meta().usage.last_main_input, Some(51));
        }
        assert_eq!(h.mock.calls.load(Ordering::SeqCst), i);
    }
}

#[tokio::test]
async fn separate_sessions_reuse_http_but_keep_their_own_prompts() {
    let h = harness(vec![
        text_reply("first result"),
        text_reply("second result"),
    ])
    .await;
    for prompt in ["alpha prompt", "beta prompt"] {
        let s = h.app.create_session("demo", None).unwrap();
        assert_eq!(
            drive(&h.app, &s, prompt, None).await.as_deref(),
            Ok("end_turn")
        );
    }
    let peers = h.mock.peers.lock().unwrap();
    assert_eq!(peers.len(), 2);
    assert_eq!(peers[0], peers[1]);
    let requests = h.mock.requests.lock().unwrap();
    assert!(requests[1].contains("beta prompt"));
    assert!(!requests[1].contains("alpha prompt"));
}

#[tokio::test]
async fn a_stalled_http_error_body_does_not_consume_the_generation_budget() {
    let h = harness(vec!["slow-error".into()]).await;
    let s = h.app.create_session("demo", None).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(8), drive(&h.app, &s, "check", None))
        .await
        .unwrap();
    assert!(result.unwrap_err().contains("400"));
    assert_eq!(h.mock.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn content_type_mismatch_never_replays_a_json_error_or_loses_a_stream() {
    let h = harness(vec![
        "\u{feff}   {\"error\":{\"message\":\"invalid selection\"}}".into(),
        format!("document:{}", text_reply("recovered")),
    ])
    .await;
    let s = h.app.create_session("demo", None).unwrap();
    assert!(
        drive(&h.app, &s, "first", None)
            .await
            .unwrap_err()
            .contains("invalid selection")
    );
    assert_eq!(h.mock.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        drive(&h.app, &s, "second", None).await.as_deref(),
        Ok("end_turn")
    );
    assert_eq!(
        s.context()
            .await
            .unwrap()
            .last()
            .unwrap()
            .content
            .as_deref(),
        Some("recovered")
    );
}
