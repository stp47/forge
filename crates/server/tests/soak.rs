use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use forge_protocol::EventKind;
use forge_server::store::App;
use http_body_util::BodyExt;
use tower::ServiceExt;

#[path = "soak/turns.rs"]
mod turns;

mod support;
use support::{TOKEN, config};

static MEASURE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn env_usize(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(default)
}

fn rss_kib() -> u64 {
    process_counter("status", "VmRSS:")
}

fn process_counter(file: &str, name: &str) -> u64 {
    std::fs::read_to_string(format!("/proc/self/{file}"))
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix(name))
        .and_then(|s| s.split_whitespace().next()?.parse().ok())
        .unwrap_or_else(|| panic!("missing {name} in /proc/self/{file}"))
}

fn fd_count() -> usize {
    std::fs::read_dir("/proc/self/fd")
        .map(|dir| dir.count())
        .unwrap_or(0)
}

async fn events_body(app: &Arc<App>, id: &str, after: Option<u64>) -> Body {
    let uri = match after {
        Some(seq) => format!("/api/sessions/{id}/events?after_seq={seq}"),
        None => format!("/api/sessions/{id}/events"),
    };
    get_body(app, uri).await
}

async fn get_body(app: &Arc<App>, uri: String) -> Body {
    let resp = forge_server::router(app.clone())
        .oneshot(
            Request::builder()
                .uri(uri)
                .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    resp.into_body()
}

struct Seen {
    ids: Vec<u64>,
    at: Vec<u128>,
}

async fn drain_until(body: &mut Body, want: u64, seen: &mut Seen, epoch: std::time::Instant) {
    loop {
        if seen.ids.last() == Some(&want) {
            return;
        }
        let frame = tokio::time::timeout(Duration::from_secs(60), body.frame())
            .await
            .expect("the stream stalled under load")
            .expect("the stream ended before the last event")
            .expect("frame error");
        let Ok(data) = frame.into_data() else {
            continue;
        };
        let now = epoch.elapsed().as_millis();
        let text = String::from_utf8_lossy(&data);
        for line in text.lines() {
            if let Some(value) = line.strip_prefix("id: ") {
                let id: u64 = value.trim().parse().unwrap();
                seen.ids.push(id);
                seen.at.push(now);
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_server_stays_correct_and_stable_under_sustained_load() {
    if std::env::var("FORGE_SOAK").is_err() {
        eprintln!("skipping the soak run; set FORGE_SOAK=1 (or `just soak`) to arm it");
        eprintln!(
            "tunables: FORGE_SOAK_EVENTS (20000), FORGE_SOAK_SUBSCRIBERS (10), FORGE_SOAK_RECONNECTS (3)"
        );
        return;
    }
    let _measure = MEASURE.lock().await;
    let subscribers = env_usize("FORGE_SOAK_SUBSCRIBERS", 10).max(1);
    let events = env_usize("FORGE_SOAK_EVENTS", 20_000).max(1);
    let blips = env_usize("FORGE_SOAK_RECONNECTS", 3);
    let last_seq = events as u64 + 1;

    let data = tempfile::tempdir().unwrap();
    let projects = tempfile::tempdir().unwrap();
    std::fs::create_dir(projects.path().join("demo")).unwrap();
    let app = App::load(config(data.path(), projects.path())).unwrap();
    let session = app.create_session("demo", Some("soak".to_owned())).unwrap();
    let id = session.meta().id.clone();

    let rss_start = rss_kib();
    let fd_start = fd_count();
    let epoch = std::time::Instant::now();

    let mut readers = Vec::new();
    for _ in 0..subscribers {
        let mut body = events_body(&app, &id, None).await;
        readers.push(tokio::spawn(async move {
            let mut seen = Seen {
                ids: Vec::new(),
                at: Vec::new(),
            };
            drain_until(&mut body, last_seq, &mut seen, epoch).await;
            seen
        }));
    }

    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while session.subscriber_count() < subscribers {
        assert!(
            tokio::time::Instant::now() < deadline,
            "only {} of {subscribers} SSE pumps subscribed",
            session.subscriber_count()
        );
        tokio::task::yield_now().await;
    }

    let chunk = "lorem ipsum dolor sit amet, consectetur adipiscing elit ".repeat(4);
    for n in 0..events {
        session.publish(EventKind::MessageDelta {
            text: chunk.clone(),
        });
        if n % 4096 == 4095 {
            session.commit().await.unwrap();
        }
        if n % 64 == 0 {
            tokio::task::yield_now().await;
        }
    }
    let last_publish = epoch.elapsed().as_millis();
    session.publish(EventKind::MessageDone);

    let publish_done = epoch.elapsed();
    let mut worst_lag = 0u128;
    let mut total = 0usize;
    for reader in readers {
        let seen = tokio::time::timeout(Duration::from_secs(120), reader)
            .await
            .expect("a subscriber never caught up")
            .unwrap();
        assert_eq!(
            seen.ids.len(),
            events + 1,
            "a subscriber missed events ({} of {})",
            seen.ids.len(),
            events + 1
        );
        for (i, id) in seen.ids.iter().enumerate() {
            assert_eq!(
                *id,
                i as u64 + 1,
                "the stream must be gapless and ordered at index {i}"
            );
        }
        let lag = seen.at[events] - last_publish;
        worst_lag = worst_lag.max(lag);
        total += seen.ids.len();
    }
    eprintln!(
        "soak: {subscribers} subscribers x {} events = {total} deliveries, publish took {} ms, worst settle lag {worst_lag} ms",
        events + 1,
        publish_done.as_millis()
    );
    assert!(
        worst_lag < 15_000,
        "a subscriber settled {worst_lag} ms after the last publish"
    );

    let through = session.commit().await.unwrap();
    let mut cursor = 0;
    let mut bytes = 0;
    while cursor < through {
        let batch = session.events(cursor, through).await.unwrap();
        assert!(!batch.is_empty());
        for event in batch {
            assert_eq!(event.seq, cursor + 1);
            cursor = event.seq;
            bytes += serde_json::to_vec(&event).unwrap().len() + 1;
        }
    }
    assert_eq!(cursor, events as u64 + 1);

    let replay_start = std::time::Instant::now();
    let mut body = events_body(&app, &id, Some(0)).await;
    let mut seen = Seen {
        ids: Vec::new(),
        at: Vec::new(),
    };
    drain_until(&mut body, events as u64 + 1, &mut seen, epoch).await;
    let replay_ms = replay_start.elapsed().as_millis();
    assert_eq!(seen.ids.len(), events + 1, "a cold replay is complete");
    eprintln!(
        "soak: replay of a {:.1} MiB log took {replay_ms} ms",
        bytes as f64 / 1048576.0
    );
    assert!(
        replay_ms < 20_000,
        "a {:.1} MiB replay took {replay_ms} ms",
        bytes as f64 / 1048576.0
    );
    drop(body);

    for _ in 0..blips {
        let resume = session.max_seq() / 2;
        let mut body = events_body(&app, &id, Some(resume)).await;
        let mut seen = Seen {
            ids: Vec::new(),
            at: Vec::new(),
        };
        drain_until(&mut body, events as u64 + 1, &mut seen, epoch).await;
        assert_eq!(
            seen.ids.first(),
            Some(&(resume + 1)),
            "a resumed stream starts right after the cursor"
        );
        assert_eq!(
            seen.ids.len(),
            (last_seq - resume) as usize,
            "a resumed stream delivers exactly what follows the cursor, once"
        );
        drop(body);
    }

    let rss_end = rss_kib();
    let fd_end = fd_count();
    eprintln!(
        "soak: rss {rss_start} -> {rss_end} KiB (delta {} MiB), fds {fd_start} -> {fd_end}",
        (rss_end as i64 - rss_start as i64) / 1024
    );
    assert!(
        rss_end < rss_start + 256 * 1024,
        "rss grew by {} KiB under {subscribers} streams",
        rss_end as i64 - rss_start as i64
    );
    assert!(fd_end <= fd_start + 4, "fds leaked: {fd_start} -> {fd_end}");

    assert_eq!(app.storage_write_failures.load(Ordering::Relaxed), 0);

    assert!(app.close_all().await);
    app.shutdown_storage().await.unwrap();
    let after_shutdown = fd_count();
    assert!(
        after_shutdown <= fd_start + 4,
        "shutdown left descriptors behind: {fd_start} -> {after_shutdown}"
    );
}

#[tokio::test]
async fn idle_catalog() {
    if std::env::var_os("FORGE_SOAK").is_none() {
        return;
    }
    let _measure = MEASURE.lock().await;
    let count = env_usize("FORGE_SOAK_IDLE", 512);
    let data = tempfile::tempdir().unwrap();
    let projects = tempfile::tempdir().unwrap();
    std::fs::create_dir(projects.path().join("demo")).unwrap();
    let app = App::load(config(data.path(), projects.path())).unwrap();
    let rss = rss_kib();
    for _ in 0..count {
        app.create_session("demo", None).unwrap();
    }
    let delta = rss_kib().saturating_sub(rss);
    let mut samples = Vec::new();
    for _ in 0..100 {
        let start = Instant::now();
        let summaries = app.session_summaries();
        samples.push(start.elapsed());
        assert_eq!(summaries.len(), count);
        assert!(
            summaries
                .windows(2)
                .all(|s| s[0].updated_at >= s[1].updated_at)
        );
    }
    eprintln!(
        "idle: {count} sessions, RSS +{delta} KiB, summaries {}",
        latency(samples)
    );
    assert!(app.close_all().await);
    app.shutdown_storage().await.unwrap();
}

fn latency(mut samples: Vec<Duration>) -> String {
    samples.sort_unstable();
    let at = |p: usize| samples[(samples.len() * p).div_ceil(100) - 1].as_micros();
    format!("p50={} p95={} max={} us", at(50), at(95), at(100))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn history_from_small_deltas() {
    if std::env::var_os("FORGE_SOAK").is_none() {
        return;
    }
    let _measure = MEASURE.lock().await;
    let data = tempfile::tempdir().unwrap();
    let projects = tempfile::tempdir().unwrap();
    std::fs::create_dir(projects.path().join("demo")).unwrap();
    let app = App::load(config(data.path(), projects.path())).unwrap();
    let session = app.create_session("demo", None).unwrap();
    let parts = ["alpha", "β", "\"", "\n"];
    for i in 0..20_000 {
        session.publish(EventKind::MessageDelta {
            text: parts[i % parts.len()].into(),
        });
    }
    session.publish(EventKind::MessageDone);
    session.commit().await.unwrap();
    let expected = parts.concat().repeat(5000);
    let mut samples = Vec::new();
    for _ in 0..20 {
        let start = Instant::now();
        let body = get_body(&app, format!("/api/sessions/{}/history", session.id)).await;
        let bytes = body.collect().await.unwrap().to_bytes();
        samples.push(start.elapsed());
        let page: forge_protocol::HistoryPage = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(page.through, 20_001);
        assert_eq!(page.events.len(), 2);
        assert_eq!(page.events[0].seq, 20_000);
        assert!(
            matches!(&page.events[0].kind, EventKind::MessageDelta { text } if *text == expected)
        );
        assert!(matches!(page.events[1].kind, EventKind::MessageDone));
    }
    eprintln!("history: 20000 small deltas, {}", latency(samples));
    assert!(app.close_all().await);
    app.shutdown_storage().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconnect_near_the_end() {
    if std::env::var_os("FORGE_SOAK").is_none() || std::env::var_os("FORGE_SOAK_LARGE").is_none() {
        return;
    }
    let _measure = MEASURE.lock().await;
    let data = tempfile::tempdir().unwrap();
    let projects = tempfile::tempdir().unwrap();
    std::fs::create_dir(projects.path().join("demo")).unwrap();
    let app = App::load(config(data.path(), projects.path())).unwrap();
    let s = app.create_session("demo", None).unwrap();
    let text = "a".repeat(4096);
    let mut mib = 0;
    for size in [1, 10, 100] {
        while mib < size {
            for _ in 0..4 {
                for _ in 0..64 {
                    s.publish(EventKind::MessageDelta { text: text.clone() });
                }
                s.publish(EventKind::MessageDone);
            }
            s.commit().await.unwrap();
            mib += 1;
        }
        let end = s.max_seq();
        let mut samples = Vec::new();
        for _ in 0..30 {
            let start = Instant::now();
            let mut body = events_body(&app, &s.id, Some(end - 20)).await;
            let mut seen = Seen {
                ids: vec![],
                at: vec![],
            };
            drain_until(&mut body, end, &mut seen, start).await;
            samples.push(start.elapsed());
            assert!(seen.ids.into_iter().eq(end - 19..=end));
        }
        eprintln!(
            "tail: {size} MiB text, last 20 events {}, RSS {} KiB",
            latency(samples),
            rss_kib()
        );
    }
    assert!(app.close_all().await);
    app.shutdown_storage().await.unwrap();
}
