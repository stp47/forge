use std::io::{Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use forge_protocol::{EventEnvelope, EventKind, SessionStatus, TurnPhase};
use forge_server::store::App;
use http_body_util::BodyExt;
use tower::ServiceExt;

mod support;
use support::{TOKEN, config as test_config};

struct Fixture {
    _data: tempfile::TempDir,
    _projects: tempfile::TempDir,
    app: Arc<App>,
}

fn fixture() -> Fixture {
    let data = tempfile::tempdir().unwrap();
    let projects = tempfile::tempdir().unwrap();
    std::fs::create_dir(projects.path().join("demo")).unwrap();
    let mut config = test_config(data.path(), projects.path());
    Arc::get_mut(&mut config).unwrap().static_dir =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../client/web");
    let app = App::load(config).unwrap();
    Fixture {
        _data: data,
        _projects: projects,
        app,
    }
}

async fn call(
    app: &Arc<App>,
    method: &str,
    uri: &str,
    body: Option<serde_json::Value>,
) -> (StatusCode, axum::http::HeaderMap, axum::body::Body) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"));
    let body = match body {
        Some(b) => {
            req = req.header(header::CONTENT_TYPE, "application/json");
            Body::from(b.to_string())
        }
        None => Body::empty(),
    };
    let resp = forge_server::router(app.clone())
        .oneshot(req.body(body).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    (status, headers, resp.into_body())
}

async fn json_body(body: axum::body::Body) -> serde_json::Value {
    let bytes = body.collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null)
}

async fn open_events(app: &Arc<App>, id: &str, query: &str) -> axum::body::Body {
    let resp = forge_server::router(app.clone())
        .oneshot(
            Request::builder()
                .uri(format!("/api/sessions/{id}/events{query}"))
                .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "open events{query}");
    resp.into_body()
}

async fn wait_for_subscriber(session: &Arc<forge_server::store::Session>) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while session.subscriber_count() == 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the SSE pump never subscribed"
        );
        tokio::task::yield_now().await;
    }
}

async fn ids_until(body: &mut axum::body::Body, want: u64) -> Vec<u64> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut ids = Vec::new();
    while !ids.contains(&want) {
        let frame = tokio::time::timeout_at(deadline, body.frame())
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for SSE id {want}; got {ids:?}"))
            .expect("SSE body ended before the terminal event")
            .expect("SSE frame error");
        let Ok(data) = frame.into_data() else {
            continue;
        };
        let text = String::from_utf8_lossy(&data);
        ids.extend(
            text.lines()
                .filter_map(|line| line.strip_prefix("id: "))
                .filter_map(|value| value.trim().parse::<u64>().ok()),
        );
    }
    ids
}

#[tokio::test]
async fn granting_a_permission_announces_running_again() {
    let f = fixture();
    let session = f.app.create_session("demo", None).unwrap();
    let turn = session.try_begin_turn().expect("turn");
    let req_id = "6f1a2b3c-4d5e-4f60-8a1b-2c3d4e5f6071";
    let answer = session.request_permission(
        req_id.into(),
        "t1".into(),
        "write".into(),
        vec![forge_protocol::PermissionChoice::new(
            "allow",
            "Allow",
            "allow_once",
        )],
    );
    let mut live = session.subscribe();
    let (status, _, _) = call(
        &f.app,
        "POST",
        &format!("/api/sessions/{}/permission/{req_id}", session.id),
        Some(serde_json::json!({ "option_id": "allow" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(answer.await.unwrap().as_deref(), Some("allow"));
    assert_eq!(session.phase(), TurnPhase::Running);
    let (again, _, _) = call(
        &f.app,
        "POST",
        &format!("/api/sessions/{}/permission/{req_id}", session.id),
        Some(serde_json::json!({ "option_id": "allow" })),
    )
    .await;
    assert_eq!(
        again,
        StatusCode::NOT_FOUND,
        "a resolved request must leave the pending map"
    );

    let states: Vec<TurnPhase> = std::iter::from_fn(|| live.try_recv().ok())
        .filter_map(|wire| {
            let env: EventEnvelope = serde_json::from_str(wire.line()).ok()?;
            match env.kind {
                EventKind::TurnState { state } => Some(state),
                _ => None,
            }
        })
        .collect();
    assert_eq!(
        states,
        vec![TurnPhase::Running],
        "a grant must publish exactly one TurnState{{running}}"
    );
    session.finish_turn(turn);
}

#[tokio::test]
async fn an_oversized_title_cannot_orphan_a_session() {
    let f = fixture();
    let huge = "É".repeat(1_200_000);
    let (status, _, body) = call(
        &f.app,
        "POST",
        "/api/sessions",
        Some(serde_json::json!({ "project": "demo", "title": huge })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let summary = json_body(body).await;
    let title = summary["title"].as_str().unwrap_or_default();
    assert!(
        title.chars().count() <= 201,
        "title must be clamped, got {} chars",
        title.chars().count()
    );
    let id = summary["id"].as_str().unwrap().to_owned();
    let meta = f.app.get(&id).unwrap().meta();
    assert!(serde_json::to_vec(&meta).unwrap().len() < 4096);

    let reloaded = App::load(f.app.cfg.clone()).unwrap();
    assert!(reloaded.get(&id).is_some(), "a restart must not orphan it");
}

#[tokio::test]
async fn live_subscription_and_api_progress_while_sqlite_writer_is_blocked() {
    let f = fixture();
    let s = f.app.create_session("demo", None).unwrap();
    let other = f.app.create_session("demo", None).unwrap();
    let blocker = rusqlite::Connection::open(f._data.path().join("forge.db")).unwrap();
    blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
    s.publish(EventKind::SystemNotice {
        text: "pending".into(),
    });
    let write = tokio::spawn({
        let s = s.clone();
        async move { s.commit().await }
    });
    tokio::time::timeout(Duration::from_secs(2), async {
        let mut body = open_events(&f.app, &s.id, "?after_seq=1").await;
        wait_for_subscriber(&s).await;
        s.publish(EventKind::SystemNotice {
            text: "live".into(),
        });
        assert_eq!(ids_until(&mut body, 2).await, [2]);
        let url = format!("/api/sessions/{}/history", other.id);
        assert_eq!(call(&f.app, "GET", &url, None).await.0, StatusCode::OK);
        assert_eq!(
            call(&f.app, "GET", "/api/status", None).await.0,
            StatusCode::OK
        );
        assert!(!write.is_finished());
    })
    .await
    .expect("unrelated reads or the live subscription waited for a write");
    blocker.execute_batch("ROLLBACK").unwrap();
    write.await.unwrap().unwrap();
    assert_eq!(s.commit().await.unwrap(), 2);
    assert_eq!(s.events(0, 2).await.unwrap().len(), 2);
}

#[tokio::test]
async fn http1_tabs_replay_without_blocking_navigation_and_reclaim_stream_slots() {
    let f = fixture();
    let session = f.app.create_session("demo", None).unwrap();
    let login = forge_server::router(f.app.clone())
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/login")
                .header(header::HOST, "127.0.0.1:8787")
                .header(header::ORIGIN, "http://127.0.0.1:8787")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(format!(r#"{{"token":"{TOKEN}"}}"#)))
                .unwrap(),
        )
        .await
        .unwrap();
    let cookie = login.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    let open = |after, http1| {
        let path = format!(
            "/api/sessions/{}/events?after_seq={after}&http1={http1}",
            session.id
        );
        forge_server::router(f.app.clone()).oneshot(
            Request::builder()
                .uri(path)
                .header(header::COOKIE, cookie)
                .body(Body::empty())
                .unwrap(),
        )
    };
    let mut streams = Vec::new();
    for _ in 0..4 {
        let response = open(0, true).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(!response.headers().contains_key("x-forge-replay"));
        streams.push(response);
    }
    let idle = open(0, true).await.unwrap();
    assert_eq!(idle.headers()["x-forge-replay"], "1");
    assert!(
        tokio::time::timeout(Duration::from_secs(2), idle.into_body().frame())
            .await
            .unwrap()
            .is_none()
    );
    session.publish(EventKind::MessageDone);
    session.publish(EventKind::MessageDone);
    let response = open(1, true).await.unwrap();
    assert_eq!(response.headers()["x-forge-replay"], "1");
    let mut page = response.into_body();
    assert_eq!(ids_until(&mut page, 2).await, [2]);
    assert!(
        tokio::time::timeout(Duration::from_secs(2), page.frame())
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        !open(2, false)
            .await
            .unwrap()
            .headers()
            .contains_key("x-forge-replay")
    );
    streams.pop();
    let response = open(2, true).await.unwrap();
    assert!(!response.headers().contains_key("x-forge-replay"));
    session.publish(EventKind::MessageDone);
    assert_eq!(ids_until(&mut response.into_body(), 3).await, [3]);
}

#[tokio::test]
async fn sse_asks_proxies_not_to_buffer() {
    let f = fixture();
    let session = f.app.create_session("demo", None).unwrap();
    session.publish(EventKind::MessageDone);
    let resp = forge_server::router(f.app.clone())
        .oneshot(
            Request::builder()
                .uri(format!("/api/sessions/{}/events", session.id))
                .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    assert_eq!(
        resp.headers()
            .get("x-accel-buffering")
            .and_then(|v| v.to_str().ok()),
        Some("no")
    );
    assert_eq!(
        resp.headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
}

#[tokio::test]
async fn logout_requires_auth_so_a_cross_site_form_cannot_wipe_the_cookie() {
    let f = fixture();

    let anon = forge_server::router(f.app.clone())
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/logout")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = anon.status();
    let headers = anon.headers().clone();
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(
        !headers.contains_key(axum::http::header::SET_COOKIE),
        "an unauthenticated request must not be able to clear the cookie"
    );

    let (status, headers, _) =
        call(&f.app, "POST", "/api/logout", Some(serde_json::json!({}))).await;
    assert_eq!(status, StatusCode::OK);
    let cookie = headers
        .get(axum::http::header::SET_COOKIE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    assert!(cookie.contains("Max-Age=0"), "{cookie}");
    assert!(cookie.contains("HttpOnly"), "{cookie}");
    assert!(cookie.contains("SameSite=Strict"), "{cookie}");
}

#[tokio::test]
async fn unauthenticated_is_rejected() {
    let f = fixture();
    let resp = forge_server::router(f.app.clone())
        .oneshot(
            Request::builder()
                .uri("/api/bootstrap")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    let resp = forge_server::router(f.app.clone())
        .oneshot(
            Request::builder()
                .uri("/api/bootstrap")
                .header(header::AUTHORIZATION, "Bearer wrong")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn logout_revokes_its_stream_but_preserves_the_other_browser() {
    let f = fixture();
    let session = f.app.create_session("demo", None).unwrap();
    let events = format!("/api/sessions/{}/events", session.id);
    const ORIGIN: &str = "http://127.0.0.1:8787";
    let request = |path: &str, cookie: &str, origin: &str| {
        let mut req = Request::builder()
            .uri(path)
            .method(if ["/api/login", "/api/logout"].contains(&path) {
                "POST"
            } else {
                "GET"
            })
            .header(header::HOST, "127.0.0.1:8787")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::COOKIE, cookie);
        if !origin.is_empty() {
            req = req.header(header::ORIGIN, origin);
        }
        let body = if path == "/api/login" {
            Body::from(format!(r#"{{"token":"{TOKEN}"}}"#))
        } else {
            Body::empty()
        };
        forge_server::router(f.app.clone()).oneshot(req.body(body).unwrap())
    };
    let get_cookie = |r: axum::response::Response| {
        assert_eq!(r.status(), StatusCode::OK);
        let header = &r.headers()[header::SET_COOKIE];
        assert!(header.is_sensitive());
        let pair = header.to_str().unwrap().split(';').next().unwrap();
        assert!(!pair.contains(TOKEN));
        pair.to_owned()
    };
    let a = get_cookie(request("/api/login", "", ORIGIN).await.unwrap());
    let b = get_cookie(request("/api/login", "", ORIGIN).await.unwrap());
    assert_ne!(a, b);
    let old = format!("forge_token={TOKEN}");
    assert_eq!(
        request("/api/bootstrap", &old, "").await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    for origin in ["https://other.example", "http://127.0.0.1:9999", "null"] {
        assert_eq!(
            request("/api/login", &a, origin).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            request("/api/logout", &a, origin).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
    }
    assert_eq!(
        request("/api/logout", &a, "").await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    let response = request(&events, &a, "").await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body();
    wait_for_subscriber(&session).await;
    let (ready, started) = tokio::sync::oneshot::channel();
    let pending = Body::from_stream(futures_util::stream::once(async move {
        ready.send(()).unwrap();
        std::future::pending::<Result<String, std::io::Error>>().await
    }));
    let upload = tokio::spawn(
        forge_server::router(f.app.clone()).oneshot(
            Request::post("/api/projects")
                .header(header::HOST, "127.0.0.1:8787")
                .header(header::ORIGIN, ORIGIN)
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::COOKIE, &a)
                .body(pending)
                .unwrap(),
        ),
    );
    tokio::time::timeout(Duration::from_secs(2), started)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        request("/api/logout", &a, ORIGIN).await.unwrap().status(),
        StatusCode::OK
    );
    let response = tokio::time::timeout(Duration::from_secs(2), upload)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert!(
        tokio::time::timeout(Duration::from_secs(2), body.frame())
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        request("/api/bootstrap", &a, "").await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        request("/api/bootstrap", &b, "").await.unwrap().status(),
        StatusCode::OK
    );
}

#[tokio::test]
async fn shutdown_interrupts_an_incomplete_authenticated_upload() {
    let f = fixture();
    let (ready, started) = tokio::sync::oneshot::channel();
    let pending = Body::from_stream(futures_util::stream::once(async move {
        ready.send(()).unwrap();
        std::future::pending::<Result<String, std::io::Error>>().await
    }));
    let upload = tokio::spawn(
        forge_server::router(f.app.clone()).oneshot(
            Request::post("/api/sessions")
                .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(pending)
                .unwrap(),
        ),
    );
    tokio::time::timeout(Duration::from_secs(2), started)
        .await
        .unwrap()
        .unwrap();
    f.app.begin_shutdown();
    let response = tokio::time::timeout(Duration::from_secs(2), upload)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn auth_probe_is_private_uncached_and_bodyless() {
    let f = fixture();
    let (status, headers, body) = call(&f.app, "HEAD", "/api/auth", None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert!(body.collect().await.unwrap().to_bytes().is_empty());
    let response = forge_server::router(f.app)
        .oneshot(
            Request::builder()
                .method("HEAD")
                .uri("/api/auth")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
}

#[tokio::test]
async fn login_sets_cookie_and_cookie_authorizes() {
    let f = fixture();
    let resp = forge_server::router(f.app.clone())
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/login")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(format!(r#"{{"token":"{TOKEN}"}}"#)))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let cookie = resp
        .headers()
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    assert!(cookie.contains("HttpOnly"));
    assert!(cookie.contains("SameSite=Strict"));
    assert!(cookie.contains("Max-Age=2592000"));

    let pair = cookie.split(';').next().unwrap().to_owned();
    let resp = forge_server::router(f.app.clone())
        .oneshot(
            Request::builder()
                .uri("/api/bootstrap")
                .header(header::COOKIE, pair)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let resp = forge_server::router(f.app.clone())
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/login")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"token":"nope"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn path_traversal_is_rejected() {
    let f = fixture();
    let entries = |dir: &std::path::Path| -> std::collections::BTreeSet<std::ffi::OsString> {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.file_name()))
            .collect()
    };
    let before = entries(&f.app.cfg.projects_dir);
    for bad in ["../etc", "..", "a/b", ".hidden", "UPPER", ""] {
        let (status, _, _) = call(
            &f.app,
            "POST",
            "/api/projects",
            Some(serde_json::json!({ "name": bad })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "project {bad:?}");
        let (status, _, _) = call(
            &f.app,
            "POST",
            "/api/sessions",
            Some(serde_json::json!({ "project": bad })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "session project {bad:?}");
    }
    assert_eq!(
        before,
        entries(&f.app.cfg.projects_dir),
        "a rejected name must not create anything on disk"
    );
}

#[tokio::test]
async fn git_previews_enforce_one_policy_across_slash_and_http() {
    if !forge_server::engine::sandbox::available()
        || !std::path::Path::new("/usr/bin/git").is_file()
    {
        return;
    }
    let f = fixture();
    let id = f.app.create_session("demo", None).unwrap().id.clone();
    let project = f._projects.path().join("demo");
    let git = project.join(".git");
    std::fs::create_dir_all(git.join("refs")).unwrap();
    std::fs::create_dir(git.join("objects")).unwrap();
    std::fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::write(project.join("example.txt"), "test").unwrap();
    std::fs::write(
        git.join("filters"),
        "[filter \"example\"]\nrequired = true\n",
    )
    .unwrap();
    let api = format!("/api/sessions/{id}/diff");
    let slash = format!("/api/slash?session={id}");
    let (status, _, body) = call(&f.app, "GET", &api, None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        json_body(body).await["status"]
            .as_str()
            .unwrap()
            .contains("example.txt")
    );
    for (config, reason) in [
        ("[include]\npath = filters\n", "attribute filters"),
        ("[invalid", "cannot inspect Git filters"),
    ] {
        std::fs::write(git.join("config"), config).unwrap();
        let (status, _, body) = call(&f.app, "GET", &api, None).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(
            json_body(body).await["error"]
                .as_str()
                .unwrap()
                .contains(reason)
        );
        for command in ["/diff", "/status"] {
            let (_, _, body) = call(
                &f.app,
                "POST",
                &slash,
                Some(serde_json::json!({"command":command})),
            )
            .await;
            let reply = json_body(body).await;
            assert_eq!(reply["ok"], command == "/status", "{reply}");
            assert!(
                if command == "/status" {
                    &reply["report"]["session"]["git"]
                } else {
                    &reply["output"]
                }
                .as_str()
                .unwrap()
                .contains(reason),
                "{reply}"
            );
        }
    }
}

#[tokio::test]
async fn session_lifecycle_and_bootstrap() {
    let f = fixture();
    let (status, _, body) = call(
        &f.app,
        "POST",
        "/api/sessions",
        Some(serde_json::json!({ "project": "demo" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let created = json_body(body).await;
    let id = created["id"].as_str().unwrap().to_owned();
    assert_eq!(created["project"], "demo");
    assert_eq!(created["status"], "idle");

    let (status, _, body) = call(&f.app, "GET", "/api/bootstrap", None).await;
    assert_eq!(status, StatusCode::OK);
    let boot = json_body(body).await;
    assert_eq!(boot["version"], env!("CARGO_PKG_VERSION"));
    assert!(
        boot["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["id"] == id)
    );
    assert!(
        boot["projects"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["name"] == "demo")
    );
    assert!(
        boot["commands"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["name"] == "context")
    );

    let dir = &f.app.cfg.data_dir;
    assert!(dir.join("forge.db").is_file());
}

#[tokio::test]
async fn sse_replay_is_gapless_and_resumable() {
    let f = fixture();
    let session = f.app.create_session("demo", None).unwrap();
    session.publish(EventKind::UserMessage { text: "one".into() });
    session.publish(EventKind::MessageDelta { text: "a".into() });
    session.publish(EventKind::MessageDelta { text: "b".into() });
    session.publish(EventKind::MessageDone);

    let resp = forge_server::router(f.app.clone())
        .oneshot(
            Request::builder()
                .uri(format!("/api/sessions/{}/events?after_seq=1", session.id))
                .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap(),
        "text/event-stream"
    );
    let mut body = resp.into_body();
    let frame = tokio::time::timeout(Duration::from_secs(3), body.frame())
        .await
        .expect("no frame")
        .expect("body ended")
        .expect("frame error");
    let text = String::from_utf8_lossy(&frame.into_data().unwrap()).into_owned();
    assert!(text.contains("id: 2"), "{text}");
    assert!(text.contains("message_delta"), "{text}");

    let resp = forge_server::router(f.app.clone())
        .oneshot(
            Request::builder()
                .uri(format!("/api/sessions/{}/events?after_seq=0", session.id))
                .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                .header("last-event-id", "3")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let mut body = resp.into_body();
    let frame = tokio::time::timeout(Duration::from_secs(3), body.frame())
        .await
        .expect("no frame")
        .expect("body ended")
        .expect("frame error");
    let text = String::from_utf8_lossy(&frame.into_data().unwrap()).into_owned();
    assert!(text.contains("id: 4"), "{text}");
}

#[tokio::test]
async fn sse_replay_to_live_overlap_delivers_each_seq_exactly_once() {
    let f = fixture();
    let session = f.app.create_session("demo", None).unwrap();

    for text in ["one", "two", "three", "four"] {
        session.publish(EventKind::UserMessage { text: text.into() });
    }
    session.commit().await.unwrap();

    let mut body = open_events(&f.app, &session.id, "?after_seq=2").await;
    wait_for_subscriber(&session).await;

    session.publish(EventKind::MessageDone);

    let ids = ids_until(&mut body, 5).await;
    assert_eq!(ids, vec![3, 4, 5], "exactly one delivery per seq");
}

#[tokio::test]
async fn sse_lag_recovery_delivers_every_seq_once() {
    let f = fixture();
    let session = f.app.create_session("demo", None).unwrap();
    for text in ["one", "two", "three", "four"] {
        session.publish(EventKind::UserMessage { text: text.into() });
    }
    session.commit().await.unwrap();
    let mut body = open_events(&f.app, &session.id, "?after_seq=2").await;
    wait_for_subscriber(&session).await;

    for i in 0..402 {
        session.publish(EventKind::MessageDelta {
            text: format!("{i}"),
        });
    }
    let ids = ids_until(&mut body, 406).await;
    assert_eq!(ids, (3..=406).collect::<Vec<_>>(), "no gap, no duplicate");
}

#[tokio::test]
async fn sse_cursor_past_the_end_is_clamped_and_still_live() {
    let f = fixture();
    let session = f.app.create_session("demo", None).unwrap();
    for text in ["one", "two", "three", "four"] {
        session.publish(EventKind::UserMessage { text: text.into() });
    }
    session.commit().await.unwrap();

    let mut body = open_events(&f.app, &session.id, "?after_seq=18446744073709551615").await;
    wait_for_subscriber(&session).await;
    session.publish(EventKind::MessageDone);
    let ids = ids_until(&mut body, 5).await;
    assert_eq!(
        ids,
        vec![5],
        "the clamped cursor still receives live events"
    );
}

#[tokio::test]
async fn cancel_is_scoped_to_the_observed_turn() {
    let f = fixture();
    let s = f.app.create_session("demo", None).unwrap();
    let url = format!("/api/sessions/{}/cancel", s.id);
    let old = s.try_begin_turn().unwrap();
    s.publish(EventKind::SystemNotice {
        text: "first".into(),
    });
    let observed = s.max_seq();
    assert!(s.finish_turn(old));
    let new = s.try_begin_turn().unwrap();
    s.publish(EventKind::SystemNotice {
        text: "second".into(),
    });
    let cursor = s.max_seq();
    for body in [
        serde_json::json!({}),
        serde_json::json!({"observed_seq":observed}),
        serde_json::json!({"request_id":"stale"}),
    ] {
        let (status, _, _) = call(&f.app, "POST", &url, Some(body)).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(s.max_seq(), cursor);
    }
    let (status, _, _) = call(
        &f.app,
        "POST",
        &url,
        Some(serde_json::json!({"observed_seq":cursor})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(s.finish_turn(new));
}

#[tokio::test]
async fn cancelling_an_idle_session_is_a_conflict_and_publishes_nothing() {
    let f = fixture();
    let session = f.app.create_session("demo", None).unwrap();
    let before = session.max_seq();
    let (status, _, body) = call(
        &f.app,
        "POST",
        &format!("/api/sessions/{}/cancel", session.id),
        Some(serde_json::json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(json_body(body).await["error"], "nothing is running");
    assert_eq!(
        session.max_seq(),
        before,
        "an idle cancel must not append a transcript entry"
    );
}

#[tokio::test]
async fn permission_after_the_turn_ended_is_404_and_cancelled_on_the_wire() {
    let f = fixture();
    let session = f.app.create_session("demo", None).unwrap();
    let req_id = "perm-0001";
    let mut live = session.subscribe();
    let turn = session.try_begin_turn().unwrap();
    let answer =
        session.request_permission(req_id.into(), "tool-0001".into(), "write".into(), vec![]);
    assert!(session.finish_turn(turn));
    assert_eq!(answer.await.unwrap(), None);

    let (status, _, body) = call(
        &f.app,
        "POST",
        &format!("/api/sessions/{}/permission/{req_id}", session.id),
        Some(serde_json::json!({ "option_id": "allow" })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        json_body(body).await["error"],
        "permission request not found"
    );

    let live_resolved: Vec<(String, Option<String>)> = std::iter::from_fn(|| live.try_recv().ok())
        .filter_map(|wire| serde_json::from_str::<EventEnvelope>(wire.line()).ok())
        .filter_map(|env| match env.kind {
            EventKind::PermissionResolved { req_id, option_id } => Some((req_id, option_id)),
            _ => None,
        })
        .collect();
    assert_eq!(
        live_resolved,
        vec![(req_id.to_owned(), None)],
        "the live stream must carry the cancellation"
    );

    let events = session
        .events(0, session.commit().await.unwrap())
        .await
        .unwrap();
    let resolved = events
        .iter()
        .find(|e| matches!(e.kind, EventKind::PermissionResolved { .. }))
        .expect("PermissionResolved must be persisted");
    let line = serde_json::to_string(resolved).unwrap();
    assert!(line.contains(req_id), "{line}");
    assert!(
        !line.contains("option_id"),
        "a cancellation must omit option_id, not write null: {line}"
    );
    assert!(events.iter().any(|env| matches!(
        &env.kind,
        EventKind::PermissionResolved { req_id: id, option_id: None } if id == req_id
    )));
}

#[tokio::test]
async fn access_changes_are_consistent_across_session_views() {
    let f = fixture();
    let session = f.app.create_session("demo", None).unwrap();
    let url = format!("/api/sessions/{}", session.id);
    use forge_protocol::AccessPolicy::{Ask, Auto, ReadOnly};
    for text in ["/yolo", "/readonly", "/model test", "/stresstest"] {
        let (status, _, _) = call(
            &f.app,
            "POST",
            &format!("{url}/prompt"),
            Some(serde_json::json!({"text": text, "request_id": "a".repeat(32)})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(session.access(), Ask);
        assert_eq!(session.max_seq(), 0);
    }
    for (text, ok, access) in [
        ("/yolo", true, Auto),
        ("/readonly", true, ReadOnly),
        ("/yolo", false, ReadOnly),
        ("/readonly", true, Ask),
        ("/yolo", true, Auto),
    ] {
        let (status, _, res) = call(
            &f.app,
            "POST",
            &format!("{url}/prompt"),
            Some(serde_json::json!({"text": text})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json_body(res).await["ok"], ok);
        assert_eq!(session.access(), access);
        assert_eq!(f.app.session_summaries()[0].access, access);
        let (_, _, res) = call(&f.app, "GET", &url, None).await;
        assert_eq!(
            json_body(res).await["meta"]["access"],
            serde_json::json!(access)
        );
    }
    assert_eq!(session.phase(), TurnPhase::Idle);
    for removed in [
        "/continue",
        "/close",
        "/purge",
        "/help",
        "/plan",
        "/build",
        "/stop",
        "/new",
        "/sessions",
        "/projects",
    ] {
        let (status, _, _) = call(
            &f.app,
            "POST",
            &format!("{url}/prompt"),
            Some(serde_json::json!({"text": removed})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{removed}");
    }
}
#[tokio::test]
async fn static_assets_are_cache_validated_and_typed() {
    let f = fixture();

    let (status, first, body) = call(&f.app, "GET", "/pkg/document-worker.js", None).await;
    assert_eq!(status, StatusCode::OK);
    let etag = first[header::ETAG].to_str().unwrap().to_owned();
    assert!(etag.starts_with('"') && etag.len() > 2, "{etag}");
    assert!(!body.collect().await.unwrap().to_bytes().is_empty());

    let resp = forge_server::router(f.app.clone())
        .oneshot(
            Request::builder()
                .uri("/pkg/document-worker.js")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.headers()[header::ETAG], etag);
    let resp = forge_server::router(f.app.clone())
        .oneshot(
            Request::builder()
                .uri("/pkg/document-worker.js")
                .header(header::IF_NONE_MATCH, &etag)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(resp.headers()[header::ETAG], etag);
    assert!(
        resp.into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .is_empty(),
        "a 304 must not carry a body"
    );

    let (status, headers, _) = call(&f.app, "GET", "/app.css", None).await;
    assert_eq!(status, StatusCode::OK);
    let cache = headers[header::CACHE_CONTROL].to_str().unwrap();
    assert_eq!(cache, "public, max-age=0, must-revalidate");
    assert!(!cache.contains("immutable"), "{cache}");

    let (status, headers, _) = call(&f.app, "GET", "/boot.js", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers[header::CONTENT_TYPE],
        "text/javascript; charset=utf-8"
    );

    let (status, headers, _) = call(&f.app, "GET", "/", None).await;
    assert_eq!(status, StatusCode::OK);
    let csp = headers["content-security-policy"].to_str().unwrap();
    assert!(csp.contains("frame-ancestors 'none'"), "{csp}");
    assert!(!csp.contains("'unsafe-eval'"), "{csp}");
}

#[tokio::test]
async fn slash_commands_and_errors() {
    let f = fixture();
    let (status, _, body) = call(
        &f.app,
        "POST",
        "/api/slash",
        Some(serde_json::json!({ "command": "/status" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let res = json_body(body).await;
    assert_eq!(res["ok"], true);
    assert_eq!(res["report"]["kind"], "status");
    assert!(res["report"]["live"].is_number());

    let (status, _, body) = call(
        &f.app,
        "POST",
        "/api/slash",
        Some(serde_json::json!({ "command": "/bogus" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let res = json_body(body).await;
    assert_eq!(res["ok"], false);
    assert!(
        res["output"]
            .as_str()
            .unwrap()
            .contains("unknown command /bogus")
    );
}

#[tokio::test]
async fn unknown_slash_command_is_rejected_not_forwarded() {
    let f = fixture();
    let session = f.app.create_session("demo", None).unwrap();
    let (status, _, body) = call(
        &f.app,
        "POST",
        &format!("/api/sessions/{}/prompt", session.id),
        Some(serde_json::json!({ "text": "/compact" })),
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    let res = json_body(body).await;
    assert!(res["error"].as_str().unwrap().contains("/compact"), "{res}");
    assert!(
        session.max_seq() == 0,
        "a rejected command must not publish events"
    );
    assert_eq!(session.phase(), forge_protocol::TurnPhase::Idle);

    let (status, _, _) = call(
        &f.app,
        "POST",
        &format!("/api/sessions/{}/prompt", session.id),
        Some(serde_json::json!({ "text": "/etc/passwd please" })),
    )
    .await;
    assert_ne!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn prompt_validation_and_conflicts() {
    let f = fixture();
    let session = f.app.create_session("demo", None).unwrap();
    let (status, _, _) = call(
        &f.app,
        "POST",
        &format!("/api/sessions/{}/prompt", session.id),
        Some(serde_json::json!({ "text": "   " })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    session.begin_close();
    let (status, _, _) = call(
        &f.app,
        "POST",
        &format!("/api/sessions/{}/prompt", session.id),
        Some(serde_json::json!({ "text": "hi" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    let (status, _, _) = call(&f.app, "GET", "/api/sessions/nope-nope-nope", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = call(
        &f.app,
        "POST",
        &format!("/api/sessions/{}/permission/bad!id", session.id),
        Some(serde_json::json!({ "option_id": null })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn sessions_survive_restart_with_their_log() {
    let data = tempfile::tempdir().unwrap();
    let projects = tempfile::tempdir().unwrap();
    std::fs::create_dir(projects.path().join("demo")).unwrap();
    let cfg = test_config(data.path(), projects.path());

    let app = App::load(cfg.clone()).unwrap();
    let session = app.create_session("demo", Some("keep me".into())).unwrap();
    session.publish(EventKind::UserMessage {
        text: "hello".into(),
    });
    session.publish(EventKind::MessageDelta {
        text: "world".into(),
    });
    session.publish(EventKind::MessageDone);
    session.commit().await.unwrap();
    drop(app);

    let app = App::load(cfg).unwrap();
    let restored = app.get(&session.id).expect("session restored");
    assert_eq!(restored.meta().status, SessionStatus::Idle);
    assert_eq!(restored.meta().title, "keep me");
    assert_eq!(
        restored.meta().last_seq,
        3,
        "boot must recover the exact high-water mark"
    );

    let events = restored.events(0, restored.max_seq()).await.unwrap();
    assert_eq!(events.len(), 3);
    assert!(matches!(events[1].kind, EventKind::MessageDelta { .. }));
    assert!(
        restored.try_begin_turn().is_some(),
        "a session restored after a restart accepts a new prompt"
    );
}

#[tokio::test]
async fn static_assets_carry_csp_and_boot_module() {
    let f = fixture();

    for uri in ["/", "/boot.js", "/app.css", "/pkg/document-worker.js"] {
        let resp = forge_server::router(f.app.clone())
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{uri}");
        let csp = resp
            .headers()
            .get("content-security-policy")
            .unwrap_or_else(|| panic!("no CSP on {uri}"))
            .to_str()
            .unwrap()
            .to_owned();
        assert!(csp.contains("frame-ancestors 'none'"), "{uri}: {csp}");
        assert!(csp.contains("'wasm-unsafe-eval'"), "{uri}: {csp}");
        assert_eq!(
            resp.headers()
                .get_all("content-security-policy")
                .iter()
                .count(),
            1,
            "{uri} must not carry the header twice"
        );
        assert!(
            !csp.contains("'unsafe-eval'"),
            "{uri} must not allow eval: {csp}"
        );
        assert_eq!(
            resp.headers()[header::X_CONTENT_TYPE_OPTIONS],
            "nosniff",
            "{uri}"
        );
        assert_eq!(
            resp.headers()[header::REFERRER_POLICY],
            "no-referrer",
            "{uri}"
        );
    }

    let resp = forge_server::router(f.app.clone())
        .oneshot(
            Request::builder()
                .uri("/boot.js")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()[header::CONTENT_TYPE],
        "text/javascript; charset=utf-8"
    );
    assert_eq!(
        resp.headers()[header::CACHE_CONTROL],
        "public, max-age=0, must-revalidate",
        "boot.js keeps a stable URL, so it revalidates like pkg/*"
    );
    assert!(
        resp.headers()[header::ETAG]
            .to_str()
            .unwrap()
            .starts_with('"'),
        "boot.js must carry a strong ETag like pkg/*"
    );
    let boot = resp.into_body().collect().await.unwrap().to_bytes();
    assert!(String::from_utf8_lossy(&boot).contains("module_or_path"));

    let resp = forge_server::router(f.app.clone())
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let html = resp.into_body().collect().await.unwrap().to_bytes();
    let html = String::from_utf8_lossy(&html);
    assert!(
        html.contains(r#"<script type="module" src="/boot.js" fetchpriority="high"></script>"#),
        "the bootstrap must be an external module"
    );
    assert!(
        !html.contains(r#"<script type="module">"#),
        "an inline module would break script-src 'self'"
    );

    for (uri, status) in [
        ("/api/bootstrap", StatusCode::UNAUTHORIZED),
        ("/pkg/missing.js", StatusCode::NOT_FOUND),
        ("/no-such-route", StatusCode::NOT_FOUND),
    ] {
        let resp = forge_server::router(f.app.clone())
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), status, "{uri}");
        let csp = resp
            .headers()
            .get("content-security-policy")
            .unwrap_or_else(|| panic!("no CSP on {status} body"))
            .to_str()
            .unwrap()
            .to_owned();
        assert!(!csp.contains("'unsafe-eval'"), "{uri}: {csp}");
    }
}

#[tokio::test]
async fn an_oversized_prompt_is_rejected_before_it_is_published() {
    let f = fixture();
    let session = f.app.create_session("demo", None).unwrap();
    let big = "x".repeat(forge_protocol::MAX_PROMPT_BYTES - 1);
    let (status, _, body) = call(
        &f.app,
        "POST",
        &format!("/api/sessions/{}/prompt", session.id),
        Some(serde_json::json!({ "text": big })),
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    let msg = json_body(body).await["error"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    assert!(msg.contains("prompt too large"), "{msg}");
    assert!(session.max_seq() == 0, "nothing may be published");
    assert_eq!(session.phase(), TurnPhase::Idle);
    let (status, _, _) = call(
        &f.app,
        "POST",
        &format!("/api/sessions/{}/prompt", session.id),
        Some(serde_json::json!({ "text": "x".repeat(24_000) })),
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(session.max_seq(), 0);
    let at_cap = "y".repeat(8_000);
    let (status, _, _) = call(
        &f.app,
        "POST",
        &format!("/api/sessions/{}/prompt", session.id),
        Some(serde_json::json!({ "text": at_cap })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "a prompt within both limits can start"
    );

    assert!(f.app.close_all().await);
}

#[tokio::test]
async fn full_window_attachment_passes_the_wire_limit_and_is_durable() {
    let data = tempfile::tempdir().unwrap();
    let projects = tempfile::tempdir().unwrap();
    std::fs::create_dir(projects.path().join("demo")).unwrap();
    let mut cfg = test_config(data.path(), projects.path());
    Arc::get_mut(&mut cfg).unwrap().model.context_limit = 1_000_000;
    let app = App::load(cfg).unwrap();
    let session = app.create_session("demo", None).unwrap();
    let (status, _, boot) = call(&app, "GET", "/api/bootstrap", None).await;
    assert_eq!(status, StatusCode::OK);
    let boot: forge_protocol::BootstrapResponse =
        serde_json::from_value(json_body(boot).await).unwrap();
    assert_eq!(boot.prompt_limits.attachment_tokens, 350_000);
    let framing = "\n\n[document: report.pdf]\n\n[/document]";
    let payload = "x".repeat(boot.prompt_limits.attachment_bytes() - framing.len());
    let prompt = format!("inspect\n\n[document: report.pdf]\n{payload}\n[/document]");
    assert!(prompt.len() > 1024 * 1024);
    let (status, _, _) = call(
        &app,
        "POST",
        &format!("/api/sessions/{}/prompt", session.id),
        Some(serde_json::json!({ "text": prompt })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let log = session
        .events(0, session.commit().await.unwrap())
        .await
        .unwrap();
    assert!(
        log.iter()
            .any(|e| matches!(&e.kind, EventKind::UserMessage { text } if *text == prompt))
    );
    assert!(app.close_all().await);
}

#[tokio::test]
async fn body_limit_and_static_assets() {
    let f = fixture();
    let big = "x".repeat(9 * 1024 * 1024);
    let (status, _, _) = call(
        &f.app,
        "POST",
        "/api/slash",
        Some(serde_json::json!({ "command": big })),
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);

    let resp = forge_server::router(f.app.clone())
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(
        resp.headers()[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("text/html")
    );

    let resp = forge_server::router(f.app.clone())
        .oneshot(
            Request::builder()
                .uri("/pkg/../index.html")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(
        resp.status() == StatusCode::NOT_FOUND || resp.status() == StatusCode::BAD_REQUEST,
        "{}",
        resp.status()
    );
}

struct ServerGuard(Child);

impl Drop for ServerGuard {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn free_port() -> u16 {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("reserve a port");
    listener.local_addr().unwrap().port()
}

fn http_request(port: u16, request: &str) -> std::io::Result<String> {
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", port))?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.write_all(request.as_bytes())?;
    stream.flush()?;
    let mut out = Vec::new();
    stream.read_to_end(&mut out)?;
    Ok(String::from_utf8_lossy(&out).into_owned())
}

fn http_post_json(port: u16, path: &str, body: &str) -> String {
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {TOKEN}\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    http_request(port, &request).expect("POST failed")
}

fn wait_ready(port: u16) -> bool {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if http_request(
            port,
            "GET /api/bootstrap HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
        )
        .is_ok_and(|resp| resp.starts_with("HTTP/1.1 401"))
        {
            return true;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    false
}

#[test]
fn instance_lock_and_graceful_shutdown_with_an_open_sse_stream() {
    let exe = env!("CARGO_BIN_EXE_forge");
    let data = tempfile::tempdir().unwrap();
    let projects = tempfile::tempdir().unwrap();
    std::fs::create_dir(projects.path().join("demo")).unwrap();
    let static_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../client/web")
        .canonicalize()
        .unwrap();
    let port = free_port();
    let env_file = data.path().join("env.sh");
    std::fs::write(
        &env_file,
        "FORGE_LLM_BASE_URL=http://127.0.0.1:1/v1\nFORGE_LLM_MODEL=test\nFORGE_LLM_API_KEY=test-key\n",
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&env_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    let envs: Vec<(String, String)> = vec![
        ("FORGE_BIND".into(), format!("127.0.0.1:{port}")),
        (
            "FORGE_DATA_DIR".into(),
            data.path().join("sessions").display().to_string(),
        ),
        (
            "FORGE_PROJECTS_DIR".into(),
            projects.path().display().to_string(),
        ),
        ("FORGE_STATIC_DIR".into(), static_dir.display().to_string()),
        ("FORGE_TOKEN".into(), TOKEN.to_owned()),
        ("FORGE_ENV_FILE".into(), env_file.display().to_string()),
    ];

    let mut first = ServerGuard(
        Command::new(exe)
            .envs(envs.clone())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn forge"),
    );
    assert!(wait_ready(port), "the first instance never answered 401");
    let tasks = std::fs::read_dir(format!("/proc/{}/task", first.0.id())).unwrap();
    let mut checked = 0;
    for task in tasks {
        match std::fs::read_to_string(task.unwrap().path().join("status")) {
            Ok(status) => {
                assert!(status.lines().any(|line| line == "NoNewPrivs:\t1"));
                checked += 1;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => panic!("read worker status: {e}"),
        }
    }
    assert!(checked > 1);

    let second = Command::new(exe)
        .envs(envs.clone())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .expect("spawn the second forge");
    assert!(!second.status.success(), "the second instance must fail");
    let stderr = String::from_utf8_lossy(&second.stderr);
    assert!(
        stderr.contains("already owns"),
        "expected the instance-lock error, got: {stderr}"
    );

    let resp = http_request(
        port,
        "GET /api/bootstrap HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
    )
    .unwrap();
    assert!(
        resp.starts_with("HTTP/1.1 401"),
        "the first instance stopped serving: {}",
        resp.lines().next().unwrap_or("")
    );

    let created = http_post_json(port, "/api/sessions", r#"{"project":"demo"}"#);
    assert!(created.starts_with("HTTP/1.1 201"), "{created}");
    let id = created
        .split(r#""id":""#)
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .expect("session id")
        .to_owned();
    let mut sse = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    sse.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    write!(
        sse,
        "GET /api/sessions/{id}/events HTTP/1.1\r\nHost: 127.0.0.1\r\n\
         Authorization: Bearer {TOKEN}\r\n\r\n"
    )
    .unwrap();
    let mut head = String::new();
    let mut buf = [0u8; 1024];
    while !head.contains("\r\n\r\n") {
        let n = sse.read(&mut buf).expect("SSE headers");
        assert!(n > 0, "the SSE stream closed before its headers");
        head.push_str(&String::from_utf8_lossy(&buf[..n]));
    }
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert!(
        head.to_ascii_lowercase()
            .contains("content-type: text/event-stream"),
        "{head}"
    );

    let pid = first.0.id() as i32;
    assert!(
        rustix::process::kill_process(
            rustix::process::Pid::from_raw(pid).expect("pid"),
            rustix::process::Signal::TERM
        )
        .is_ok()
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = first.0.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "the server did not exit within 10 s with an SSE stream open"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(status.success(), "graceful shutdown exit: {status}");
    drop(sse);
}

#[tokio::test]
async fn the_http_contract_is_uniform_at_its_edges() {
    let f = fixture();

    let resp = forge_server::router(f.app.clone())
        .oneshot(
            Request::builder()
                .uri("/api/status")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        resp.headers()
            .get(header::WWW_AUTHENTICATE)
            .and_then(|v| v.to_str().ok()),
        Some("Bearer realm=\"forge\"")
    );
    assert_eq!(json_body(resp.into_body()).await["error"], "unauthorized");

    let resp = forge_server::router(f.app.clone())
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/projects")
                .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                .body(Body::from("{"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert_eq!(
        resp.headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("application/json"),
        "an extractor rejection must use the JSON error envelope"
    );
    assert_eq!(
        json_body(resp.into_body()).await["error"],
        "expected application/json"
    );

    let (status, headers, body) = call(
        &f.app,
        "POST",
        "/api/sessions",
        Some(serde_json::json!({ "project": "demo" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let id = json_body(body).await["id"].as_str().unwrap().to_owned();
    assert_eq!(
        headers.get(header::LOCATION).and_then(|v| v.to_str().ok()),
        Some(format!("/api/sessions/{id}").as_str())
    );

    for query in ["?after_seq=abc", "?after_seq=", "?after_seq=-1"] {
        let resp = forge_server::router(f.app.clone())
            .oneshot(
                Request::builder()
                    .uri(format!("/api/sessions/{id}/events{query}"))
                    .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{query}");
    }

    let resp = forge_server::router(f.app.clone())
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    assert!(
        String::from_utf8_lossy(&body).contains("rel=\"icon\""),
        "the page declares its icon"
    );
}

#[tokio::test]
async fn login_limits_slow_uploads_without_blocking_authenticated_requests() {
    let f = fixture();
    let login = |mime: &str, body: Body| {
        forge_server::router(f.app.clone()).oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/login")
                .header(header::CONTENT_TYPE, mime)
                .body(body)
                .unwrap(),
        )
    };
    assert_eq!(
        login("text/plain", Body::empty()).await.unwrap().status(),
        StatusCode::UNSUPPORTED_MEDIA_TYPE
    );
    let mut uploads = Vec::new();
    for _ in 0..4 {
        let pending = futures_util::stream::pending::<Result<axum::body::Bytes, std::io::Error>>();
        let mut upload = Box::pin(login("application/json", Body::from_stream(pending)));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(upload.as_mut().poll(&mut cx).is_pending());
        uploads.push(upload);
    }
    assert_eq!(
        login("application/json", Body::empty())
            .await
            .unwrap()
            .status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        call(&f.app, "GET", "/api/bootstrap", None).await.0,
        StatusCode::OK
    );
    drop(uploads);
    assert_eq!(
        login("application/json", Body::empty())
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn the_pre_auth_body_is_capped_at_its_schema_size() {
    let f = fixture();
    let big = serde_json::json!({ "token": "x".repeat(2_000) });
    let resp = forge_server::router(f.app.clone())
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/login")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(big.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::PAYLOAD_TOO_LARGE,
        "the pre-auth body must be capped, not buffered up to 8 MiB"
    );

    let resp = forge_server::router(f.app.clone())
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/login")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"token":"wrong"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(json_body(resp.into_body()).await["error"], "invalid token");
}

#[tokio::test]
async fn the_json_surface_is_uniform_and_checked() {
    let f = fixture();

    let (status, headers, body) = call(&f.app, "PUT", "/api/sessions", None).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("application/json")
    );
    assert_eq!(json_body(body).await["error"], "method not allowed");

    let (status, _, body) = call(&f.app, "GET", "/api/nope", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(json_body(body).await["error"], "not found");

    let (status, _, _) = call(
        &f.app,
        "POST",
        "/api/projects",
        Some(serde_json::json!({"name": "demo"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, _, body) = call(
        &f.app,
        "POST",
        "/api/sessions",
        Some(serde_json::json!({ "project": "demo" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let id = json_body(body).await["id"].as_str().unwrap().to_owned();

    let (status, _, body) = call(
        &f.app,
        "POST",
        "/api/projects",
        Some(serde_json::json!({"name": "demo"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(
        json_body(body).await["sessions"],
        1,
        "an existing project reports its sessions"
    );

    let (status, _, body) = call(&f.app, "GET", &format!("/api/sessions/{id}/diff"), None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(json_body(body).await["error"], "not a git repository");

    let (status, _, _) = call(
        &f.app,
        "POST",
        &format!("/api/sessions/{id}/permission/req-0001-aaaaaaaa"),
        Some(serde_json::json!({ "optionId": "allow" })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "a misspelled field must not silently cancel the request"
    );

    let session = f.app.get(&id).unwrap();
    let turn = session.try_begin_turn().unwrap();
    let rx = session.request_permission(
        "req-0001-aaaaaaaa".into(),
        "call".into(),
        "write".into(),
        vec![
            forge_protocol::PermissionChoice::new("allow", "Allow", "allow_once"),
            forge_protocol::PermissionChoice::new("deny", "Deny", "reject_once"),
        ],
    );
    let (status, _, _) = call(
        &f.app,
        "POST",
        &format!("/api/sessions/{id}/permission/req-0001-aaaaaaaa"),
        Some(serde_json::json!({ "option_id": "other" })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "an unoffered option is refused"
    );
    assert!(!rx.is_terminated(), "the request is still answerable");
    let (status, _, _) = call(
        &f.app,
        "POST",
        &format!("/api/sessions/{id}/permission/req-0001-aaaaaaaa"),
        Some(serde_json::json!({ "option_id": "allow" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(rx.await.unwrap(), Some("allow".to_owned()));
    assert!(session.finish_turn(turn));
}

#[tokio::test]
async fn a_storage_failure_is_not_reported_as_a_bad_request() {
    let f = fixture();
    std::fs::write(f._data.path().join("scratch"), b"occupied").unwrap();
    let (status, _, body) = call(
        &f.app,
        "POST",
        "/api/sessions",
        Some(serde_json::json!({ "project": "demo" })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "a disk fault is not the client's fault"
    );
    let msg = json_body(body).await["error"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    assert!(msg.contains("cannot create"), "{msg}");
}

#[tokio::test]
async fn deleting_a_session_unlinks_it_and_ends_its_stream() {
    let f = fixture();
    let (status, _, body) = call(
        &f.app,
        "POST",
        "/api/sessions",
        Some(serde_json::json!({ "project": "demo" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let id = json_body(body).await["id"].as_str().unwrap().to_owned();
    let session = f.app.get(&id).expect("session");

    let mut stream = open_events(&f.app, &id, "").await;
    wait_for_subscriber(&session).await;

    let (status, headers, body) =
        call(&f.app, "DELETE", &format!("/api/sessions/{id}"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store"),
        "session JSON must never reach a shared cache"
    );
    assert_eq!(json_body(body).await["ok"], true);

    assert!(f.app.get(&id).is_none(), "the map no longer holds it");
    assert!(f.app.all_sessions().is_empty());
    assert!(f.app.session_summaries().is_empty());
    assert!(App::load(f.app.cfg.clone()).unwrap().get(&id).is_none());

    let (status, _, body) = call(&f.app, "GET", &format!("/api/sessions/{id}"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(json_body(body).await["error"], "session not found");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        match tokio::time::timeout_at(deadline, stream.frame()).await {
            Ok(Some(Ok(_))) => {}
            Ok(Some(Err(e))) => panic!("the stream broke instead of ending: {e}"),
            Ok(None) => break,
            Err(_) => panic!("the SSE stream outlived the deletion"),
        }
    }
}

#[tokio::test]
async fn deleting_the_same_session_twice_is_not_found() {
    let f = fixture();
    let (status, _, body) = call(
        &f.app,
        "POST",
        "/api/sessions",
        Some(serde_json::json!({ "project": "demo" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let id = json_body(body).await["id"].as_str().unwrap().to_owned();

    let (status, _, _) = call(&f.app, "DELETE", &format!("/api/sessions/{id}"), None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, body) = call(&f.app, "DELETE", &format!("/api/sessions/{id}"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(json_body(body).await["error"], "session not found");
    assert!(f.app.get(&id).is_none());

    let (status, _, _) = call(
        &f.app,
        "DELETE",
        "/api/sessions/0199c2a1-0000-0000-0000-000000000000",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "an unknown id is 404");
}

#[tokio::test]
async fn a_live_turn_blocks_deletion() {
    let f = fixture();
    let session = f.app.create_session("demo", None).unwrap();
    let turn = session.try_begin_turn().expect("turn");
    let (status, _, body) = call(
        &f.app,
        "DELETE",
        &format!("/api/sessions/{}", session.id),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(json_body(body).await["error"], "a turn is running");
    assert!(f.app.get(&session.id).is_some(), "the session survives");

    let _answer = session.request_permission("a".into(), "call".into(), "check".into(), vec![]);
    let (status, _, body) = call(
        &f.app,
        "DELETE",
        &format!("/api/sessions/{}", session.id),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        json_body(body).await["error"],
        "waiting for a permission decision"
    );

    assert!(session.finish_turn(turn));
    let (status, _, _) = call(
        &f.app,
        "DELETE",
        &format!("/api/sessions/{}", session.id),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "an idle session can go");
    assert!(f.app.get(&session.id).is_none());
}

async fn stress_events(session: &Arc<forge_server::store::Session>) -> Vec<EventEnvelope> {
    session
        .events(0, session.commit().await.unwrap())
        .await
        .unwrap()
}

#[tokio::test]
async fn the_hidden_stress_command_is_answered_by_the_server_alone() {
    let f = fixture();
    let session = f.app.create_session("demo", None).unwrap();
    let (status, _, body) = call(
        &f.app,
        "POST",
        &format!("/api/sessions/{}/prompt", session.id),
        Some(serde_json::json!({ "text": "/stresstest" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let res = json_body(body).await;
    assert_eq!(res["ok"], true);
    assert_eq!(res["output"], "", "the client is taught to stay silent");
    assert_eq!(session.phase(), TurnPhase::Idle);
    assert!(session.agent().is_none(), "no child was ever spawned");
    assert_eq!(session.meta().turns, 0);

    let events = stress_events(&session).await;
    assert_eq!(events.len(), 3, "{events:#?}");
    assert!(matches!(events[0].kind, EventKind::MessageDelta { .. }));
    assert!(matches!(events[1].kind, EventKind::MessageDone));
    assert!(
        matches!(&events[2].kind, EventKind::TurnState { state } if *state == TurnPhase::Idle),
        "the claimed turn is released"
    );
    assert!(
        !events
            .iter()
            .any(|env| matches!(env.kind, EventKind::UserMessage { .. })),
        "the command is not part of the transcript"
    );

    let (status, _, body) = call(&f.app, "GET", "/api/bootstrap", None).await;
    assert_eq!(status, StatusCode::OK);
    let boot = json_body(body).await;
    let names: Vec<&str> = boot["commands"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["name"].as_str())
        .collect();
    assert_eq!(
        names,
        [
            "yolo",
            "readonly",
            "context",
            "diff",
            "status",
            "model",
            "reasoning"
        ]
    );

    let (status, _, body) = call(
        &f.app,
        "POST",
        &format!("/api/slash?session={}", session.id),
        Some(serde_json::json!({ "command": "/stresstest" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_body(body).await["ok"], true);
    assert_eq!(
        session.max_seq(),
        6,
        "/api/slash publishes its delta, its done and the released turn"
    );

    let (status, _, body) = call(
        &f.app,
        "POST",
        "/api/slash",
        Some(serde_json::json!({ "command": "/stresstest" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let res = json_body(body).await;
    assert_eq!(res["ok"], false);
    assert_eq!(res["output"], "no active session");

    let (status, _, _) = call(
        &f.app,
        "POST",
        &format!("/api/sessions/{}/prompt", session.id),
        Some(serde_json::json!({ "text": "a real prompt" })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "a plain prompt still takes the engine path, not the hidden arm"
    );
    let events = stress_events(&session).await;
    assert!(
        events
            .iter()
            .any(|env| matches!(env.kind, EventKind::UserMessage { .. })),
        "the accepted prompt published a user turn"
    );
    assert!(
        matches!(events[0].kind, EventKind::MessageDelta { .. })
            && matches!(events[1].kind, EventKind::MessageDone),
        "the stress document is still the only assistant output"
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while session.phase() != TurnPhase::Idle && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(session.phase(), TurnPhase::Idle);
    assert!(
        session.agent().is_some(),
        "the in-process engine survives a model failure so the user can retry"
    );
}

#[tokio::test]
async fn a_live_turn_refuses_the_hidden_stress_command() {
    let f = fixture();
    let session = f.app.create_session("demo", None).unwrap();
    let turn = session
        .try_begin_turn()
        .expect("claim the slot a live turn holds");

    let before = session.max_seq();
    let (status, _, body) = call(
        &f.app,
        "POST",
        &format!("/api/sessions/{}/prompt", session.id),
        Some(serde_json::json!({ "text": "/stresstest" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let res = json_body(body).await;
    assert_eq!(res["ok"], false, "a running turn must refuse it");
    assert_eq!(res["output"], "a turn is already running");
    assert_eq!(session.max_seq(), before, "a refusal publishes nothing");
    assert_eq!(session.phase(), TurnPhase::Running);
    assert!(session.finish_turn(turn));
}

#[tokio::test]
async fn history_uses_stable_boundaries_and_export_pins_a_cursor() {
    let f = fixture();
    let session = f.app.create_session("demo", None).unwrap();
    let root = format!("/api/sessions/{}", session.id);
    for n in 1..=64 {
        session.publish(EventKind::SystemNotice {
            text: n.to_string(),
        });
    }
    let (status, _, body) = call(&f.app, "GET", &format!("{root}/history"), None).await;
    assert_eq!(status, StatusCode::OK);
    let latest = json_body(body).await;
    assert_eq!(latest["through"], 64);
    let instance = latest["instance"].as_str().unwrap();
    let (status, _, _) = call(
        &f.app,
        "GET",
        &format!("{root}/events?instance={instance}&after_seq=65"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(latest["before"], 15);
    assert_eq!(latest["events"].as_array().unwrap().len(), 50);
    let (status, _, export) = call(&f.app, "GET", &format!("{root}/export"), None).await;
    assert_eq!(status, StatusCode::OK);
    session.publish(EventKind::MessageDone);
    session.commit().await.unwrap();
    let bytes = export.collect().await.unwrap().to_bytes();
    let lines = std::str::from_utf8(&bytes).unwrap().lines();
    assert_eq!(lines.count(), 64);
    let (_, _, body) = call(&f.app, "GET", &format!("{root}/history?before=15"), None).await;
    let earlier = json_body(body).await;
    assert_eq!(earlier["events"].as_array().unwrap().len(), 14);
    assert_eq!(earlier["through"], 14);
    assert!(earlier["before"].is_null());
    let (status, _, _) = call(
        &f.app,
        "GET",
        &format!("{root}/events?instance=obsolete"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn prompt_retries_share_one_durable_turn_even_after_restart() {
    let f = fixture();
    let s = f.app.create_session("demo", None).unwrap();
    let url = format!("/api/sessions/{}/prompt", s.id);
    let request_id = "1234567890abcdef1234567890abcdef";
    let body = serde_json::json!({"text":"one prompt", "request_id":request_id});
    let (a, b) = tokio::join!(
        call(&f.app, "POST", &url, Some(body.clone())),
        call(&f.app, "POST", &url, Some(body.clone()))
    );
    assert_eq!((a.0, b.0), (StatusCode::ACCEPTED, StatusCode::ACCEPTED));
    let seq = json_body(a.2).await["seq"].as_u64().unwrap();
    assert_eq!(json_body(b.2).await["seq"], seq);
    let conflict = serde_json::json!({"text":"other", "request_id":request_id});
    assert_eq!(
        call(&f.app, "POST", &url, Some(conflict)).await.0,
        StatusCode::CONFLICT
    );
    assert!(f.app.close_all().await);
    f.app.shutdown_storage().await.unwrap();

    let reopened = App::load(test_config(f._data.path(), f._projects.path())).unwrap();
    let (status, _, reply) = call(&reopened, "POST", &url, Some(body)).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(json_body(reply).await["seq"], seq);
    let s = reopened.get(&s.id).unwrap();
    let events = s.events(0, s.max_seq()).await.unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e.kind, EventKind::UserMessage { .. }))
            .count(),
        1
    );
}

#[tokio::test]
async fn large_backlogs_only_invalidate_snapshot_aware_subscribers() {
    let f = fixture();
    let s = f.app.create_session("demo", None).unwrap();
    let root = format!("/api/sessions/{}", s.id);
    let (_, _, body) = call(&f.app, "GET", &format!("{root}/history"), None).await;
    let page = json_body(body).await;
    let instance = page["instance"].as_str().unwrap();
    for _ in 0..2049 {
        s.publish(EventKind::MessageDelta { text: "x".into() });
    }
    s.commit().await.unwrap();
    let url = format!("{root}/events?after_seq=0&instance={instance}");
    assert_eq!(
        call(&f.app, "GET", &url, None).await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        call(&f.app, "GET", &format!("{root}/events"), None).await.0,
        StatusCode::OK
    );
    let (_, _, body) = call(&f.app, "GET", &format!("{root}/history"), None).await;
    let page = json_body(body).await;
    assert_eq!(page["through"], 2049);
    assert_eq!(page["events"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn process_death_recovers_exactly_the_committed_stream_prefix() {
    const ROOT: &str = "FORGE_TEST_WAL_CHILD_DIR";
    if let Some(dir) = std::env::var_os(ROOT) {
        let root = std::path::PathBuf::from(dir);
        let app = App::load(test_config(&root.join("data"), &root.join("projects"))).unwrap();
        let s = app.create_session("demo", None).unwrap();
        s.publish(EventKind::TurnState {
            state: TurnPhase::Running,
        });
        s.publish(EventKind::MessageDelta {
            text: "committed".into(),
        });
        s.commit().await.unwrap();
        s.publish(EventKind::MessageDelta {
            text: "volatile".into(),
        });
        std::fs::write(root.join("ready"), b"ready").unwrap();
        tokio::time::sleep(Duration::from_secs(30)).await;
        panic!("child was never stopped");
    }

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("projects/demo")).unwrap();
    let mut child = ServerGuard(
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "process_death_recovers_exactly_the_committed_stream_prefix",
            ])
            .env(ROOT, root)
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while !root.join("ready").exists() {
        assert!(
            child.0.try_wait().unwrap().is_none(),
            "child exited before commit"
        );
        assert!(Instant::now() < deadline, "child never committed");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    child.0.kill().unwrap();
    child.0.wait().unwrap();
    let config = test_config(&root.join("data"), &root.join("projects"));
    let recovered = App::load(config.clone()).unwrap();
    let s = recovered.all_sessions().pop().unwrap();
    assert_eq!(s.phase(), TurnPhase::Idle);
    let end = s.max_seq();
    let events = s.events(0, end).await.unwrap();
    let text: Vec<_> = events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::MessageDelta { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(text, ["committed"]);
    assert!(
        events
            .iter()
            .any(|e| matches!(e.kind, EventKind::MessageDone))
    );
    recovered.shutdown_storage().await.unwrap();
    let again = App::load(config).unwrap();
    assert_eq!(again.get(&s.id).unwrap().max_seq(), end);
}
