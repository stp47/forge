use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use forge_protocol::EventEnvelope;
use std::io::Write;
use tokio::sync::broadcast;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::mpsc;

use crate::store::{Session, Wire};

pub const KEEPALIVE_SECS: u64 = 15;

const PUMP_BUFFER: usize = 64;

fn encode(buf: &mut Vec<u8>, event: &EventEnvelope) -> serde_json::Result<()> {
    write!(buf, "id: {}\ndata: ", event.seq).expect("writing to a Vec");
    serde_json::to_writer(&mut *buf, event)?;
    buf.extend_from_slice(b"\n\n");
    Ok(())
}

impl Wire {
    pub(crate) fn new(event: &EventEnvelope) -> serde_json::Result<Self> {
        let text_len = match &event.kind {
            forge_protocol::EventKind::MessageDelta { text }
            | forge_protocol::EventKind::ThoughtDelta { text } => text.len(),
            _ => 0,
        };
        let mut buf = Vec::with_capacity(128 + text_len);
        encode(&mut buf, event)?;
        Ok(Self {
            seq: event.seq,
            frame: buf.into(),
        })
    }

    pub fn line(&self) -> &str {
        std::str::from_utf8(&self.frame)
            .unwrap()
            .split_once("\ndata: ")
            .unwrap()
            .1
            .trim_end()
    }
}

pub fn replay_only(session: Arc<Session>, after_seq: u64) -> Response {
    let (tx, rx) = mpsc::channel::<Bytes>(PUMP_BUFFER);
    if after_seq < session.max_seq() {
        tokio::spawn(async move {
            let mut last = after_seq;
            replay(&session, after_seq, &tx, &mut last).await;
        });
    }
    let mut response = event_stream(rx, None);
    response
        .headers_mut()
        .insert("x-forge-replay", axum::http::HeaderValue::from_static("1"));
    response
}

pub fn sse(
    session: Arc<Session>,
    after_seq: u64,
    permit: Option<tokio::sync::OwnedSemaphorePermit>,
) -> Response {
    let (tx, rx) = mpsc::channel::<Bytes>(PUMP_BUFFER);
    tokio::spawn(pump(session, after_seq, tx));
    event_stream(rx, permit)
}

fn event_stream(
    rx: mpsc::Receiver<Bytes>,
    permit: Option<tokio::sync::OwnedSemaphorePermit>,
) -> Response {
    let stream = futures_util::stream::unfold((rx, permit), |(mut rx, permit)| async move {
        let frame = match tokio::time::timeout(Duration::from_secs(KEEPALIVE_SECS), rx.recv()).await
        {
            Ok(frame) => frame?,
            Err(_) => Bytes::from_static(b": keepalive\n\n"),
        };
        Some((Ok::<_, Infallible>(frame), (rx, permit)))
    });
    (
        [("content-type", "text/event-stream")],
        Body::from_stream(stream),
    )
        .into_response()
}

async fn pump(session: Arc<Session>, after_seq: u64, tx: mpsc::Sender<Bytes>) {
    let rx = session.subscribe();
    let streams_closed = session.streams_closed_rx();
    let mut last = after_seq;
    if after_seq < session.max_seq() && !replay(&session, after_seq, &tx, &mut last).await {
        return;
    }
    forward(session, rx, streams_closed, tx, last).await;
}

async fn forward(
    session: Arc<Session>,
    mut rx: broadcast::Receiver<Wire>,
    mut streams_closed: tokio::sync::watch::Receiver<bool>,
    tx: mpsc::Sender<Bytes>,
    mut last: u64,
) {
    if *streams_closed.borrow() {
        catch_up(&session, &tx, &mut last).await;
        return;
    }
    loop {
        let received = tokio::select! {
            () = tx.closed() => return,
            closed = wait_for_close(&mut streams_closed) => {
                debug_assert!(closed);
                catch_up(&session, &tx, &mut last).await;
                return;
            }
            received = rx.recv() => received,
        };
        match received {
            Ok(wire) => {
                if wire.seq > last {
                    last = wire.seq;
                    if !deliver(&tx, wire.frame, Some(&mut streams_closed)).await {
                        return;
                    }
                }
            }
            Err(RecvError::Lagged(_)) => {
                if !replay(&session, last, &tx, &mut last).await {
                    return;
                }
            }
            Err(RecvError::Closed) => return,
        }
    }
}

async fn wait_for_close(streams_closed: &mut tokio::sync::watch::Receiver<bool>) -> bool {
    let _ = streams_closed.wait_for(|value| *value).await;
    true
}

const CLOSE_SETTLE: Duration = Duration::from_millis(50);
const SEND_TIMEOUT: Duration = Duration::from_secs(5);

async fn deliver(
    tx: &mpsc::Sender<Bytes>,
    wire: Bytes,
    sealed: Option<&mut tokio::sync::watch::Receiver<bool>>,
) -> bool {
    use tokio::sync::mpsc::error::TrySendError;
    match tx.try_send(wire) {
        Ok(()) => true,
        Err(TrySendError::Closed(_)) => false,
        Err(TrySendError::Full(wire)) => match sealed {
            Some(sealed) => tokio::select! {
                biased;
                _ = wait_for_close(sealed) => false,
                sent = tokio::time::timeout(SEND_TIMEOUT, tx.send(wire)) => {
                    matches!(sent, Ok(Ok(())))
                }
            },
            None => matches!(
                tokio::time::timeout(SEND_TIMEOUT, tx.send(wire)).await,
                Ok(Ok(()))
            ),
        },
    }
}

async fn catch_up(session: &Arc<Session>, tx: &mpsc::Sender<Bytes>, last: &mut u64) {
    for _ in 0..3 {
        let max = session.max_seq();
        if *last < max {
            if !replay(session, *last, tx, last).await {
                return;
            }
            continue;
        }
        tokio::time::sleep(CLOSE_SETTLE).await;
        if session.max_seq() == max {
            return;
        }
    }
    let _ = replay(session, *last, tx, last).await;
}

async fn replay(
    session: &Arc<Session>,
    after_seq: u64,
    tx: &mpsc::Sender<Bytes>,
    last: &mut u64,
) -> bool {
    let Ok(through) = session.commit().await else {
        return false;
    };
    *last = (*last).max(after_seq);
    while *last < through {
        if tx.is_closed() {
            return false;
        }
        let batch = match session.events(*last, through).await {
            Ok(events) if !events.is_empty() => events,
            Ok(_) => return false,
            Err(e) => {
                tracing::error!(session = %session.id, "cannot replay events: {e}");
                return false;
            }
        };
        let mut frame = Vec::with_capacity((batch.len() * 128).min(16 * 1024));
        let mut end = *last;
        for env in batch {
            if env.seq != end + 1 || encode(&mut frame, &env).is_err() {
                return false;
            }
            end = env.seq;
            if frame.len() >= 16 * 1024 {
                if !deliver(tx, std::mem::take(&mut frame).into(), None).await {
                    return false;
                }
                *last = end;
            }
        }
        if !frame.is_empty() {
            if !deliver(tx, frame.into(), None).await {
                return false;
            }
            *last = end;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use forge_protocol::EventKind;

    use super::*;
    use crate::config::Config;
    use crate::store::App;

    fn app(dir: &std::path::Path, projects: &std::path::Path) -> Arc<App> {
        App::load(Arc::new(Config::for_test(dir, projects))).unwrap()
    }

    fn frame_ids(frame: &[u8]) -> impl Iterator<Item = u64> + '_ {
        std::str::from_utf8(frame)
            .unwrap()
            .lines()
            .filter_map(|line| line.strip_prefix("id: ").map(|s| s.parse().unwrap()))
    }

    fn collect(tx: &mut mpsc::Receiver<Bytes>) -> Vec<u64> {
        let mut out = Vec::new();
        while let Ok(wire) = tx.try_recv() {
            out.extend(frame_ids(&wire));
        }
        out
    }

    #[tokio::test]
    async fn live_and_replay_frames_preserve_multiline_json_and_cursors() {
        let data = tempfile::tempdir().unwrap();
        let projects = tempfile::tempdir().unwrap();
        std::fs::create_dir(projects.path().join("demo")).unwrap();
        let app = app(data.path(), projects.path());
        let session = app.create_session("demo", None).unwrap();
        let mut live = session.subscribe();
        let mut expected = Vec::new();
        for i in 1..=140 {
            let event = session.publish(EventKind::MessageDelta {
                text: format!("line {i}\r\n\nid: 999\ndata: {}\0", "🔥".repeat(40)),
            });
            let wire = live.try_recv().unwrap();
            assert_eq!(frame_ids(&wire.frame).collect::<Vec<_>>(), [i]);
            assert_eq!(
                serde_json::from_str::<EventEnvelope>(wire.line()).unwrap(),
                *event
            );
            if i > 7 {
                expected.extend_from_slice(&wire.frame);
            }
        }
        let (tx, mut rx) = mpsc::channel(16);
        let mut cursor = 7;
        assert!(replay(&session, 7, &tx, &mut cursor).await);
        assert_eq!(cursor, 140);
        assert!(rx.len() > 1 && rx.len() < 16);
        let mut actual = Vec::new();
        while let Ok(frame) = rx.try_recv() {
            assert!(frame.ends_with(b"\n\n"));
            actual.extend_from_slice(&frame);
        }
        assert_eq!(actual, expected);
    }

    #[tokio::test]
    async fn replay_covers_committed_and_staged_events() {
        let data = tempfile::tempdir().unwrap();
        let projects = tempfile::tempdir().unwrap();
        std::fs::create_dir(projects.path().join("demo")).unwrap();
        let app = app(data.path(), projects.path());
        let s = app.create_session("demo", None).unwrap();

        s.publish(EventKind::UserMessage { text: "one".into() });
        s.publish(EventKind::MessageDelta { text: "a".into() });
        s.commit().await.unwrap();
        for text in ["b", "c", "d"] {
            s.publish(EventKind::MessageDelta { text: text.into() });
        }

        let (tx, mut rx) = mpsc::channel(64);
        let mut last = 0;
        assert!(replay(&s, 0, &tx, &mut last).await);
        assert_eq!(collect(&mut rx), vec![1, 2, 3, 4, 5]);
        assert_eq!(last, 5);

        let (tx, mut rx) = mpsc::channel(64);
        let mut last = 2;
        assert!(replay(&s, 2, &tx, &mut last).await);
        assert_eq!(collect(&mut rx), vec![3, 4, 5]);
        assert_eq!(last, 5);
    }

    #[tokio::test]
    async fn replay_is_exact_after_full_flush() {
        let data = tempfile::tempdir().unwrap();
        let projects = tempfile::tempdir().unwrap();
        std::fs::create_dir(projects.path().join("demo")).unwrap();
        let app = app(data.path(), projects.path());
        let s = app.create_session("demo", None).unwrap();
        for i in 0..50 {
            s.publish(EventKind::MessageDelta {
                text: format!("{i}"),
            });
        }
        s.commit().await.unwrap();
        let (tx, mut rx) = mpsc::channel(128);
        let mut last = 0;
        assert!(replay(&s, 0, &tx, &mut last).await);
        let seqs = collect(&mut rx);
        assert_eq!(seqs.len(), 50);
        assert_eq!(seqs.first(), Some(&1));
        assert_eq!(seqs.last(), Some(&50));
    }

    #[tokio::test]
    async fn live_handoff_never_duplicates_a_replayed_event() {
        let data = tempfile::tempdir().unwrap();
        let projects = tempfile::tempdir().unwrap();
        std::fs::create_dir(projects.path().join("demo")).unwrap();
        let app = app(data.path(), projects.path());
        let s = app.create_session("demo", None).unwrap();

        let rx = s.subscribe();
        for i in 0..3 {
            s.publish(EventKind::MessageDelta {
                text: format!("{i}"),
            });
        }
        let (tx, mut out) = mpsc::channel(8);
        let streams_closed = s.streams_closed_rx();
        let task = tokio::spawn(forward(s.clone(), rx, streams_closed, tx, 3));

        s.publish(EventKind::MessageDelta { text: "4".into() });
        s.publish(EventKind::MessageDelta { text: "5".into() });

        let mut seqs = Vec::new();
        while let Ok(Some(wire)) = tokio::time::timeout(Duration::from_secs(5), out.recv()).await {
            seqs.extend(frame_ids(&wire));
            if seqs.len() == 2 {
                break;
            }
        }
        assert_eq!(seqs, vec![4, 5], "stale ring entries must be dropped");
        drop(out);
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("the forward task must exit when the client hangs up")
            .unwrap();
    }

    #[tokio::test]
    async fn lag_recovery_replays_missing_prefix() {
        let data = tempfile::tempdir().unwrap();
        let projects = tempfile::tempdir().unwrap();
        std::fs::create_dir(projects.path().join("demo")).unwrap();
        let app = app(data.path(), projects.path());
        let s = Arc::new(app.create_session("demo", None).unwrap());
        let (tx, mut rx) = mpsc::channel(1024);
        for i in 0..10 {
            s.publish(EventKind::MessageDelta {
                text: format!("{i}"),
            });
        }

        let mut last = 4;
        assert!(replay(&s, last, &tx, &mut last).await);
        assert_eq!(collect(&mut rx), vec![5, 6, 7, 8, 9, 10]);
        assert_eq!(last, 10);
    }

    async fn wait_for_subscriber(session: &Arc<Session>) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while session.subscriber_count() == 0 {
            assert!(tokio::time::Instant::now() < deadline, "never subscribed");
            tokio::task::yield_now().await;
        }
    }

    async fn collect_until_closed(rx: &mut mpsc::Receiver<Bytes>) -> Vec<u64> {
        let mut out = Vec::new();
        while let Some(wire) = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("the stream did not end")
        {
            out.extend(frame_ids(&wire));
        }
        out
    }

    #[tokio::test]
    async fn a_sealed_session_ends_the_stream_after_the_replay() {
        let data = tempfile::tempdir().unwrap();
        let projects = tempfile::tempdir().unwrap();
        std::fs::create_dir(projects.path().join("demo")).unwrap();
        let app = app(data.path(), projects.path());
        let s = app.create_session("demo", None).unwrap();
        s.publish(EventKind::UserMessage { text: "hi".into() });
        s.seal_streams();

        let (tx, mut rx) = mpsc::channel(8);
        pump(s.clone(), 0, tx).await;
        assert_eq!(collect_until_closed(&mut rx).await, vec![1]);
    }

    #[tokio::test]
    async fn a_closing_stream_delivers_the_events_published_after_sealing() {
        let data = tempfile::tempdir().unwrap();
        let projects = tempfile::tempdir().unwrap();
        std::fs::create_dir(projects.path().join("demo")).unwrap();
        let app = app(data.path(), projects.path());
        let s = app.create_session("demo", None).unwrap();
        s.publish(EventKind::UserMessage { text: "hi".into() });
        let (tx, mut rx) = mpsc::channel(8);
        let task = tokio::spawn(pump(s.clone(), 0, tx));
        wait_for_subscriber(&s).await;
        s.seal_streams();

        tokio::time::sleep(Duration::from_millis(10)).await;
        s.publish(EventKind::SystemNotice {
            text: "session closed".into(),
        });
        assert_eq!(collect_until_closed(&mut rx).await, vec![1, 2]);
        let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
    }

    #[tokio::test]
    async fn sealing_a_live_session_ends_its_stream() {
        let data = tempfile::tempdir().unwrap();
        let projects = tempfile::tempdir().unwrap();
        std::fs::create_dir(projects.path().join("demo")).unwrap();
        let app = app(data.path(), projects.path());
        let s = app.create_session("demo", None).unwrap();
        let (tx, mut rx) = mpsc::channel(8);
        let task = tokio::spawn(pump(s.clone(), 0, tx));
        wait_for_subscriber(&s).await;
        s.publish(EventKind::MessageDelta { text: "x".into() });
        s.seal_streams();
        assert_eq!(collect_until_closed(&mut rx).await, vec![1]);
        let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
    }

    #[tokio::test]
    async fn pump_exits_when_the_client_hangs_up() {
        let data = tempfile::tempdir().unwrap();
        let projects = tempfile::tempdir().unwrap();
        std::fs::create_dir(projects.path().join("demo")).unwrap();
        let app = app(data.path(), projects.path());
        let s = app.create_session("demo", None).unwrap();

        let (tx, rx) = mpsc::channel(8);
        let pump = tokio::spawn(pump(s.clone(), 0, tx));
        tokio::task::yield_now().await;
        assert!(!pump.is_finished(), "a subscribed pump must stay alive");

        drop(rx);
        tokio::time::timeout(Duration::from_secs(5), pump)
            .await
            .expect("the pump leaked after the client hung up")
            .unwrap();
    }
}
