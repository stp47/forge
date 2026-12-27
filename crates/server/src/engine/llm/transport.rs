use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::{
    LlmError, MAX_EVENT_BYTES, Prompt, REPLY_BYTES, StreamEvent, charge_reply, clip,
    handle_payload, install_crypto_provider, sse,
};
use crate::config::ModelConfig;
use crate::store::Session;

const ATTEMPT_LIMIT: u32 = 4;
const MAX_RETRY_WAIT: Duration = Duration::from_secs(300);
const ERROR_BODY_BYTES: usize = 64 * 1024;
const FINISH_GRACE: Duration = Duration::from_secs(2);
const ERROR_BODY_WAIT: Duration = Duration::from_secs(3);

pub struct LlmClient {
    http: reqwest::Client,
    endpoint: String,
    timeout: Duration,
    api_key: String,
}

impl LlmClient {
    pub fn new(config: &ModelConfig) -> Result<Self, String> {
        install_crypto_provider();
        let http = reqwest::Client::builder()
            .retry(reqwest::retry::never())
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(20))
            .read_timeout(config.timeout)
            .pool_idle_timeout(Duration::from_secs(90))
            .pool_max_idle_per_host(4)
            .tcp_nodelay(true)
            .http2_adaptive_window(true)
            .user_agent(concat!("forge/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| format!("cannot build the http client: {e}"))?;
        Ok(Self {
            http,
            endpoint: config.endpoint(),
            api_key: config.api_key.clone(),
            timeout: config.timeout,
        })
    }

    pub(crate) async fn stream_prompt(
        &self,
        prompt: &mut Prompt,
        cancel: &CancellationToken,
        sink: &mut (dyn FnMut(StreamEvent) + Send),
        session: Option<&Arc<Session>>,
    ) -> Result<(), LlmError> {
        let len = prompt.bytes.len();
        prompt.bytes.extend_from_slice(b"]}");
        let body = bytes::Bytes::from(std::mem::take(&mut prompt.bytes));
        let result = self.stream(body.clone(), cancel, sink, session).await;
        prompt.bytes = Vec::from(body);
        prompt.bytes.truncate(len);
        result
    }

    pub(crate) async fn stream(
        &self,
        body: bytes::Bytes,
        cancel: &CancellationToken,
        sink: &mut (dyn FnMut(StreamEvent) + Send),
        session: Option<&Arc<Session>>,
    ) -> Result<(), LlmError> {
        for attempt in 1..=ATTEMPT_LIMIT {
            let mut observed = false;
            let response = self.send(body.clone(), cancel).await;
            let headers = response.as_ref().ok().map(reqwest::Response::headers);
            let retry_allowed = !headers
                .and_then(|h| h.get("x-should-retry"))
                .is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"false"));
            let minimum = headers.and_then(retry_floor);
            let result = match response {
                Ok(response) if response.status().is_success() => {
                    self.receive(
                        response,
                        cancel,
                        &mut |event| {
                            observed = true;
                            sink(event);
                        },
                        session,
                    )
                    .await
                }
                Ok(response) => {
                    let code = response.status().as_u16();
                    let body = tokio::select! {
                        biased;
                        () = cancel.cancelled() => return Err(LlmError::Cancelled),
                        body = error_body(response) => body,
                    };
                    Err(LlmError::Status {
                        code,
                        body: clip(&String::from_utf8_lossy(&body), 2000),
                    })
                }
                Err(error) => Err(error),
            };
            let Err(error) = result else {
                return Ok(());
            };
            if !retry_allowed || attempt == ATTEMPT_LIMIT {
                return Err(error);
            }
            let Some(delay) = retry_delay(&error, attempt, minimum) else {
                return Err(error);
            };
            if observed {
                return Err(match error {
                    LlmError::Network(reason) => LlmError::Interrupted { reason, delay },
                    other => other,
                });
            }
            if let Some(session) = session {
                let reason = match &error {
                    LlmError::Status { code, .. } => format!("HTTP {code}"),
                    _ => "connection interrupted".into(),
                };
                session.publish(forge_protocol::EventKind::SystemNotice {
                    text: format!(
                        "model request failed ({reason}), retry {attempt} in {} ms",
                        delay.as_millis()
                    ),
                });
                session.commit().await.map_err(LlmError::Protocol)?;
            }
            sleep_or_cancel(delay, cancel).await?;
        }
        unreachable!()
    }

    async fn receive(
        &self,
        response: reqwest::Response,
        cancel: &CancellationToken,
        sink: &mut (dyn FnMut(StreamEvent) + Send),
        session: Option<&Arc<Session>>,
    ) -> Result<(), LlmError> {
        let media = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .split(';')
            .next()
            .unwrap_or_default()
            .trim();
        if media.eq_ignore_ascii_case("text/html") {
            return Err(LlmError::Protocol(
                "received HTML instead of Chat Completions".into(),
            ));
        }
        let declared_json =
            media.eq_ignore_ascii_case("application/json") || media.ends_with("+json");
        let mut format = None;
        let mut bom = 0;
        let mut stream = response.bytes_stream();
        let mut decoder = sse::Decoder::default();
        let mut document = Vec::new();
        let mut reply = Reply::default();
        let timer = tokio::time::sleep(self.timeout);
        tokio::pin!(timer);
        loop {
            let next = tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(LlmError::Cancelled),
                () = &mut timer => {
                    if reply.finished { return Ok(()); }
                    return Err(LlmError::Network("timed out waiting for model output".into()));
                }
                next = stream.next() => next,
            };
            let chunk = match next {
                Some(Ok(chunk)) => chunk,
                _ if reply.finished => return Ok(()),
                Some(Err(e)) => return Err(LlmError::Network(e.to_string())),
                None if format == Some(Format::Json) => {
                    let data = std::str::from_utf8(&document)
                        .map_err(|_| LlmError::Protocol("invalid UTF-8 in JSON response".into()))?;
                    reply.accept(data, true, sink)?;
                    return Ok(());
                }
                None => {
                    return Err(LlmError::Network(
                        "the stream ended before the response was complete".into(),
                    ));
                }
            };
            let mut input = &chunk[..];
            if format.is_none() {
                const BOM: &[u8] = b"\xef\xbb\xbf";
                while bom < BOM.len() && input.first() == Some(&BOM[bom]) {
                    bom += 1;
                    input = &input[1..];
                }
                if input.is_empty() {
                    continue;
                }
                if bom != 0 && bom != BOM.len() {
                    return Err(LlmError::Protocol("invalid UTF-8 prefix".into()));
                }
                input = input.trim_ascii_start();
                let Some(&first) = input.first() else {
                    continue;
                };
                format = Some(match first {
                    b'{' => Format::Json,
                    b'<' => {
                        return Err(LlmError::Protocol(
                            "unexpected markup from model endpoint".into(),
                        ));
                    }
                    b':' | b'd' | b'e' | b'i' | b'r' => Format::Stream,
                    _ if declared_json => Format::Json,
                    _ => Format::Stream,
                });
            }
            if format == Some(Format::Json) {
                if input.len() > MAX_EVENT_BYTES - document.len() {
                    return Err(LlmError::Protocol("JSON response too large".into()));
                }
                document.extend_from_slice(input);
                if !input.trim_ascii_start().is_empty() {
                    timer.as_mut().reset(Instant::now() + self.timeout);
                }
                continue;
            }
            while let Some(event) = decoder.next(&mut input)? {
                if cancel.is_cancelled() {
                    return Err(LlmError::Cancelled);
                }
                if let Some(session) = session
                    && session.needs_drain()
                {
                    session.commit().await.map_err(LlmError::Protocol)?;
                    if cancel.is_cancelled() {
                        return Err(LlmError::Cancelled);
                    }
                }
                let data = event.data.trim();
                if event.error {
                    return Err(super::event_error(data));
                }
                if data.is_empty() {
                    continue;
                }
                if data == "[DONE]" {
                    if reply.tools && !reply.finished {
                        return Err(LlmError::Protocol(
                            "tool stream ended without finish_reason".into(),
                        ));
                    }
                    return Ok(());
                }
                if reply.accept(data, false, sink)? {
                    timer.as_mut().reset(
                        Instant::now()
                            + if reply.finished {
                                FINISH_GRACE
                            } else {
                                self.timeout
                            },
                    );
                }
            }
        }
    }

    async fn send(
        &self,
        body: bytes::Bytes,
        cancel: &CancellationToken,
    ) -> Result<reqwest::Response, LlmError> {
        let request = self
            .http
            .post(self.endpoint.as_str())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(reqwest::header::ACCEPT, "text/event-stream")
            .body(body);
        let request = if self.api_key.is_empty() {
            request
        } else {
            request.bearer_auth(&self.api_key)
        };
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(LlmError::Cancelled),
            result = tokio::time::timeout(self.timeout, request.send()) => match result {
                Ok(Ok(response)) => Ok(response),
                Ok(Err(e)) if e.is_builder() || e.is_redirect() => Err(LlmError::Protocol(e.to_string())),
                Ok(Err(e)) => Err(LlmError::Network(e.to_string())),
                Err(_) => Err(LlmError::Network("timed out waiting for response headers".into())),
            },
        }
    }
}

fn retry_floor(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let seconds = headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|h| h.to_str().ok())
        .and_then(|s| retry_after(s, std::time::SystemTime::now()));
    let millis = headers
        .get("retry-after-ms")
        .and_then(|h| h.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        .map(|s| Duration::from_millis(s.parse().unwrap_or(u64::MAX)));
    seconds.max(millis)
}

fn retry_after(value: &str, now: std::time::SystemTime) -> Option<Duration> {
    let value = value.trim();
    if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
        return Some(Duration::from_secs(value.parse().unwrap_or(u64::MAX)));
    }
    httpdate::parse_http_date(value)
        .ok()
        .map(|t| t.duration_since(now).unwrap_or_default())
}

fn retry_delay(error: &LlmError, attempt: u32, minimum: Option<Duration>) -> Option<Duration> {
    let backoff_ms = match error {
        LlmError::Status { code: 429, .. } if minimum.is_none() => 2_000 * 5u64.pow(attempt - 1),
        LlmError::Status {
            code: 408 | 409 | 429 | 500 | 502 | 503 | 504,
            ..
        }
        | LlmError::Network(_) => 500 << (attempt - 1),
        _ => return None,
    };
    let minimum = minimum.unwrap_or_default();
    if minimum > MAX_RETRY_WAIT {
        return None;
    }
    let backoff = Duration::from_millis(backoff_ms);
    let jitter = Duration::from_millis(u64::from(uuid::Uuid::new_v4().as_bytes()[0]));
    Some((backoff.max(minimum) + jitter).min(MAX_RETRY_WAIT))
}

async fn sleep_or_cancel(d: Duration, cancel: &CancellationToken) -> Result<(), LlmError> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(LlmError::Cancelled),
        () = tokio::time::sleep(d) => Ok(()),
    }
}

async fn error_body(response: reqwest::Response) -> Vec<u8> {
    let mut out = Vec::new();
    let mut stream = response.bytes_stream();
    let deadline = Instant::now() + ERROR_BODY_WAIT;
    while out.len() < ERROR_BODY_BYTES {
        let next = tokio::select! {
            biased;
            ()=tokio::time::sleep_until(deadline)=>break,
            next=stream.next()=>next,
        };
        let Some(Ok(chunk)) = next else {
            break;
        };
        let room = ERROR_BODY_BYTES - out.len();
        out.extend_from_slice(&chunk[..chunk.len().min(room)]);
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Format {
    Stream,
    Json,
}

struct Reply {
    remaining: usize,
    finished: bool,
    tools: bool,
}

impl Default for Reply {
    fn default() -> Self {
        Self {
            remaining: REPLY_BYTES,
            finished: false,
            tools: false,
        }
    }
}

impl Reply {
    fn accept(
        &mut self,
        data: &str,
        document: bool,
        sink: &mut dyn FnMut(StreamEvent),
    ) -> Result<bool, LlmError> {
        let mut progress = false;
        let mut failure = None;
        handle_payload(data, document, &mut |event| {
            if failure.is_some() {
                return;
            }
            if self.finished && !matches!(event, StreamEvent::Usage(_)) {
                failure = Some("response continued after finish_reason");
                return;
            }
            if !charge_reply(&mut self.remaining, &event) {
                failure =
                    Some("reply or tool batch exceeds the in-memory limit. No tools were run");
                return;
            }
            progress |= match &event {
                StreamEvent::Usage(_) => false,
                StreamEvent::ToolDelta { id, name, args, .. } => {
                    self.tools = true;
                    id.as_ref().is_some_and(|s| !s.is_empty())
                        || name.as_ref().is_some_and(|s| !s.is_empty())
                        || !args.is_empty()
                }
                StreamEvent::Finish(_) => {
                    self.finished = true;
                    true
                }
                _ => true,
            };
            sink(event);
        })?;
        match failure {
            Some(msg) => Err(LlmError::Protocol(msg.into())),
            None => Ok(progress),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn retry_after_is_a_floor_and_excessive_waits_are_not_shortened() {
        let now = std::time::UNIX_EPOCH + Duration::from_secs(10);
        assert_eq!(retry_after(" 15 ", now), Some(Duration::from_secs(15)));
        assert_eq!(
            retry_after("Thu, 01 Jan 1970 00:01:00 GMT", now),
            Some(Duration::from_secs(50))
        );
        assert_eq!(retry_after("bad", now), None);
        let err = LlmError::Status {
            code: 429,
            body: String::new(),
        };
        assert!(retry_delay(&err, 3, None).unwrap() >= Duration::from_secs(50));
        let delay = retry_delay(&err, 1, Some(Duration::from_secs(30))).unwrap();
        assert!((Duration::from_secs(30)..Duration::from_secs(31)).contains(&delay));
        assert!(retry_delay(&err, 1, retry_after("301", now)).is_none());
        assert!(retry_delay(&err, 1, retry_after("99999999999999999999999999", now)).is_none());
        assert!(retry_delay(&LlmError::Cancelled, 1, None).is_none());
        assert!(
            retry_delay(
                &LlmError::Status {
                    code: 400,
                    body: String::new()
                },
                1,
                None
            )
            .is_none()
        );
    }
    #[test]
    fn both_retry_headers_are_floors() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("retry-after-ms", "1500".parse().unwrap());
        assert_eq!(retry_floor(&headers), Some(Duration::from_millis(1500)));
        headers.insert("retry-after", "2".parse().unwrap());
        assert_eq!(retry_floor(&headers), Some(Duration::from_secs(2)));
        headers.insert("retry-after-ms", "bad".parse().unwrap());
        assert_eq!(retry_floor(&headers), Some(Duration::from_secs(2)));
    }
}
