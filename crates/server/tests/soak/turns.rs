use super::*;
use axum::{Json, Router, routing::post};
use forge_protocol::{HistoryPage, PromptAccepted, TurnPhase};
use serde_json::{Value, json};
use std::sync::atomic::AtomicUsize;

#[derive(Default)]
struct Model {
    requests: AtomicUsize,
    reads: usize,
    waiting: tokio::sync::Notify,
}

async fn reply(
    axum::extract::State(model): axum::extract::State<Arc<Model>>,
    Json(body): Json<Value>,
) -> impl axum::response::IntoResponse {
    let n = model.requests.fetch_add(1, Ordering::Relaxed);
    let messages = body["messages"].as_array().unwrap();
    let last = messages.last().unwrap();
    if last["content"] == "pause" {
        model.waiting.notify_one();
        std::future::pending::<()>().await;
    }
    let completed = messages
        .iter()
        .rev()
        .take_while(|m| m["role"] != "user")
        .filter(|m| m["role"] == "tool")
        .count();
    if completed > 0 {
        assert_eq!(last["role"], "tool");
        assert!(last["content"].as_str().unwrap().contains("fixture"));
    } else {
        assert_eq!(last["role"], "user");
    }
    let (delta, reason) = if completed == model.reads {
        (json!({"content":"verified"}), "stop")
    } else {
        let args = json!({"path":"notes.txt", "offset": completed+1, "limit":1});
        (
            json!({"tool_calls":[{"index":0,"id":format!("call_{n}"),
            "function":{"name":"read","arguments":args.to_string()}}]}),
            "tool_calls",
        )
    };
    (
        [(header::CONTENT_TYPE, "text/event-stream")],
        format!(
            "data: {{\"choices\":[{{\"delta\":{delta}}}]}}\n\ndata: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"{reason}\"}}]}}\n\ndata: [DONE]\n\n"
        ),
    )
}

async fn api(router: &Router, path: &str, body: Option<Value>, status: StatusCode) -> Vec<u8> {
    let request = Request::builder()
        .uri(format!("/api/{path}"))
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header(header::CONTENT_TYPE, "application/json")
        .method(if body.is_some() { "POST" } else { "GET" })
        .body(body.map_or_else(Body::empty, |v| Body::from(v.to_string())))
        .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    let code = response.status();
    let data = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(code, status, "{}", String::from_utf8_lossy(&data));
    data.to_vec()
}

async fn submit(router: &Router, id: &str, text: &str, n: usize) -> u64 {
    let bytes = api(
        router,
        &format!("sessions/{id}/prompt"),
        Some(json!({"text":text, "request_id":format!("{n:032x}")})),
        StatusCode::ACCEPTED,
    )
    .await;
    serde_json::from_slice::<PromptAccepted>(&bytes)
        .unwrap()
        .seq
}

async fn settled(session: &Arc<forge_server::store::Session>) {
    while !session.turn_is_free() {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    session.commit().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_turns() {
    if std::env::var_os("FORGE_SOAK").is_none() {
        return;
    }
    let _measure = MEASURE.lock().await;
    tokio::time::timeout(Duration::from_secs(300), exercise())
        .await
        .expect("turn load stalled");
}

async fn exercise() {
    let clients = env_usize("FORGE_SOAK_CLIENTS", 4).max(1);
    let rounds = env_usize("FORGE_SOAK_ROUNDS", 12).max(1);
    let reads = env_usize("FORGE_SOAK_READS", 1).clamp(1, 5999);
    let model = Arc::new(Model {
        reads,
        ..Model::default()
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mock = Router::new()
        .route("/v1/chat/completions", post(reply))
        .with_state(model.clone());
    let server = tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });
    let data = tempfile::tempdir().unwrap();
    let projects = tempfile::tempdir().unwrap();
    std::fs::create_dir(projects.path().join("demo")).unwrap();
    std::fs::write(
        projects.path().join("demo/notes.txt"),
        "fixture\n".repeat(reads),
    )
    .unwrap();
    let mut cfg = config(data.path(), projects.path());
    let settings = &mut Arc::get_mut(&mut cfg).unwrap().model;
    settings.api_key = "local-test-key".into();
    settings.base_url = format!("http://{address}/v1");
    settings.context_limit = 1_000_000;
    let app = App::load(cfg.clone()).unwrap();
    let router = forge_server::router(app.clone());
    let cancel = app.create_session("demo", None).unwrap();
    let sessions: Vec<_> = (0..clients)
        .map(|_| app.create_session("demo", None).unwrap())
        .collect();
    let written = process_counter("io", "write_bytes:");
    let start = Instant::now();
    let mut tasks = tokio::task::JoinSet::new();
    for session in sessions {
        let api_router = router.clone();
        tasks.spawn(async move {
            let router = &api_router;
            let mut accept = Vec::new();
            let mut history = Vec::new();
            let mut total = Vec::new();
            for n in 1..=rounds {
                let t = Instant::now();
                let seq = submit(router, &session.id, "check file", n).await;
                accept.push(t.elapsed());
                if n == 1 {
                    assert_eq!(submit(router, &session.id, "check file", n).await, seq);
                }
                settled(&session).await;
                total.push(t.elapsed());
                let t = Instant::now();
                let bytes = api(
                    router,
                    &format!("sessions/{}/history", session.id),
                    None,
                    StatusCode::OK,
                )
                .await;
                history.push(t.elapsed());
                let page: HistoryPage = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(page.through, session.max_seq());
                assert_eq!(page.phase, TurnPhase::Idle);
                assert!(page.events.iter().any(|e| e.seq > seq
                    && matches!(&e.kind, EventKind::MessageDelta {text} if text == "verified")));
                assert_eq!(session.meta().turns as usize, n);
            }
            (accept, history, total)
        });
    }
    submit(&router, &cancel.id, "pause", 1).await;
    model.waiting.notified().await;
    let t = Instant::now();
    api(
        &router,
        &format!("sessions/{}/cancel", cancel.id),
        Some(json!({"request_id":format!("{:032x}",1)})),
        StatusCode::OK,
    )
    .await;
    settled(&cancel).await;
    let cancelled = t.elapsed();
    assert_eq!(cancel.meta().turns, 0);
    let (mut accepted, mut histories, mut times) = (Vec::new(), Vec::new(), Vec::new());
    while let Some(task) = tasks.join_next().await {
        let (a, h, t) = task.unwrap();
        accepted.extend(a);
        histories.extend(h);
        times.extend(t);
    }
    assert_eq!(
        model.requests.load(Ordering::Relaxed),
        clients * rounds * (reads + 1) + 1
    );
    assert_eq!(app.storage_write_failures.load(Ordering::Relaxed), 0);
    let io = process_counter("io", "write_bytes:").saturating_sub(written);
    eprintln!(
        "process: write {} KiB, peak RSS {} KiB",
        io / 1024,
        process_counter("status", "VmHWM:")
    );
    eprintln!(
        "turns: {clients} x {rounds} with {reads} reads in {:?}, cancel {cancelled:?}, ack {}, history {}, durable {}, RSS {} KiB, fds {}",
        start.elapsed(),
        latency(accepted),
        latency(histories),
        latency(times),
        rss_kib(),
        fd_count()
    );
    let before = app.session_summaries();
    assert!(app.close_all().await);
    app.shutdown_storage().await.unwrap();
    drop(router);
    drop(cancel);
    drop(app);
    server.abort();
    let _ = server.await;
    let restored = App::load(cfg).unwrap();
    assert_eq!(restored.session_summaries(), before);
    for session in restored.all_sessions() {
        let context = session.context().await.unwrap();
        assert_eq!(session.phase(), TurnPhase::Idle);
        if session.meta().turns == 0 {
            assert_eq!(context.len(), 1);
            assert_eq!(context[0].content.as_deref(), Some("pause"));
            continue;
        }
        assert_eq!(context.len(), rounds * (2 + 2 * reads));
        for turn in context.chunks_exact(2 + 2 * reads) {
            assert_eq!(turn[0].content.as_deref(), Some("check file"));
            assert_eq!(turn.last().unwrap().content.as_deref(), Some("verified"));
            for [request, result] in turn[1..turn.len() - 1].as_chunks::<2>().0 {
                assert_eq!(request.tool_calls.len(), 1);
                assert_eq!(
                    result.tool_call_id.as_ref(),
                    Some(&request.tool_calls[0].id)
                );
            }
        }
    }
    restored.shutdown_storage().await.unwrap();
}
