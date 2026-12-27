use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use futures_util::StreamExt;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

use crate::store::App;

pub const FAILURE_DELAY: Duration = Duration::from_millis(250);
pub const LIFETIME: Duration = Duration::from_secs(30 * 86400);
const MAX_BROWSERS: usize = 16;
const HTTP1_STREAMS_PER_BROWSER: usize = 4;

#[derive(Clone)]
pub(crate) struct StreamSlots(pub Arc<tokio::sync::Semaphore>);

#[derive(Clone)]
pub(crate) struct Lease {
    digest: [u8; 32],
    expires: Instant,
    revoked: CancellationToken,
    streams: StreamSlots,
}

impl Lease {
    pub(crate) fn active(&self) -> bool {
        !self.revoked.is_cancelled() && Instant::now() < self.expires
    }

    pub(crate) async fn ended(self) {
        tokio::select! {
            _ = self.revoked.cancelled() => {},
            _ = tokio::time::sleep_until(self.expires) => {},
        }
    }
}

pub(crate) struct Browsers {
    leases: Mutex<VecDeque<Lease>>,
    pub login_slots: tokio::sync::Semaphore,
    failed_requests: tokio::sync::Semaphore,
}

impl Default for Browsers {
    fn default() -> Self {
        Self {
            leases: Mutex::default(),
            login_slots: tokio::sync::Semaphore::new(4),
            failed_requests: tokio::sync::Semaphore::new(16),
        }
    }
}

impl Browsers {
    pub fn issue(&self, replace: Option<&str>) -> Result<String, getrandom::Error> {
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes)?;
        let key = URL_SAFE_NO_PAD.encode(bytes);
        let mut leases = self.leases.lock().unwrap();
        let now = Instant::now();
        let old = replace.map(|key| Sha256::digest(key.as_bytes()));
        leases.retain(|entry| {
            if entry.expires <= now || old.as_ref().is_some_and(|id| id.as_slice() == entry.digest)
            {
                entry.revoked.cancel();
                false
            } else {
                true
            }
        });
        if leases.len() >= MAX_BROWSERS
            && let Some(oldest) = leases.pop_front()
        {
            oldest.revoked.cancel();
        }
        leases.push_back(Lease {
            digest: Sha256::digest(key.as_bytes()).into(),
            expires: now + LIFETIME,
            revoked: CancellationToken::new(),
            streams: StreamSlots(Arc::new(tokio::sync::Semaphore::new(
                HTTP1_STREAMS_PER_BROWSER,
            ))),
        });
        Ok(key)
    }

    fn lookup(&self, key: &str) -> Option<Lease> {
        if key.len() != 43 {
            return None;
        }
        let digest: [u8; 32] = Sha256::digest(key.as_bytes()).into();
        self.leases
            .lock()
            .unwrap()
            .iter()
            .find(|entry| entry.digest == digest && entry.expires > Instant::now())
            .cloned()
    }

    pub fn revoke(&self, key: &str) {
        let digest: [u8; 32] = Sha256::digest(key.as_bytes()).into();
        let mut leases = self.leases.lock().unwrap();
        if let Some(i) = leases.iter().position(|entry| entry.digest == digest)
            && let Some(entry) = leases.remove(i)
        {
            entry.revoked.cancel();
        }
    }
}

pub(crate) fn same_origin(headers: &HeaderMap, secure: bool) -> bool {
    if headers
        .get("sec-fetch-site")
        .is_some_and(|site| site != "same-origin" && site != "none")
    {
        return false;
    }
    let mut origins = headers.get_all(header::ORIGIN).iter();
    let Some(origin) = origins.next() else {
        return true;
    };
    let Some(host) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let scheme = if secure { "https://" } else { "http://" };
    origins.next().is_none()
        && origin
            .to_str()
            .ok()
            .and_then(|v| v.strip_prefix(scheme))
            .is_some_and(|v| v.eq_ignore_ascii_case(host))
}

#[must_use]
pub fn valid_token(token: &str) -> bool {
    (16..=512).contains(&token.len())
        && token
            .bytes()
            .all(|b| (0x21..=0x7e).contains(&b) && !matches!(b, b'"' | b';' | b'\\' | b','))
}

#[must_use]
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.ct_eq(b).into()
}

#[must_use]
pub fn bearer(headers: &HeaderMap) -> Option<&str> {
    let raw = headers.get(header::AUTHORIZATION)?.to_str().ok()?;

    let (scheme, token) = raw.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    Some(token.trim())
}

#[must_use]
pub fn cookie_token(headers: &HeaderMap) -> Option<&str> {
    let mut found = None;
    for value in headers.get_all(header::COOKIE) {
        for part in value.to_str().ok()?.split(';') {
            if let Some(v) = part.trim().strip_prefix("forge_token=") {
                if found.is_some() {
                    return None;
                }
                found = Some(v);
            }
        }
    }
    found
}

#[must_use]
pub fn set_cookie(token: &str, max_age_s: u64, secure: bool) -> String {
    if secure {
        format!(
            "forge_token={token}; HttpOnly; SameSite=Strict; Path=/; Max-Age={max_age_s}; Secure"
        )
    } else {
        format!("forge_token={token}; HttpOnly; SameSite=Strict; Path=/; Max-Age={max_age_s}")
    }
}

pub async fn require_auth(State(app): State<Arc<App>>, mut req: Request, next: Next) -> Response {
    let headers = req.headers();
    if let Some(key) = bearer(headers)
        && ct_eq(key.as_bytes(), app.cfg.token.as_bytes())
    {
        return next.run(req).await;
    }
    if let Some(lease) = cookie_token(headers).and_then(|key| app.browsers.lookup(key)) {
        if !req.method().is_safe()
            && (!same_origin(headers, app.cfg.cookie_secure)
                || !(headers.contains_key(header::ORIGIN)
                    || headers
                        .get("sec-fetch-site")
                        .is_some_and(|v| v == "same-origin")))
        {
            return StatusCode::FORBIDDEN.into_response();
        }
        if req.method() == axum::http::Method::POST {
            req.extensions_mut().insert(lease.clone());
        } else if req.uri().path().ends_with("/events") {
            req.extensions_mut().insert(lease.streams.clone());
        }
        let response = next.run(req).await;
        if response.headers().contains_key(header::CONTENT_DISPOSITION) {
            return response.map(|body| {
                let state = (body.into_data_stream(), Box::pin(lease.ended()));
                axum::body::Body::from_stream(futures_util::stream::try_unfold(
                    state,
                    |(mut stream, mut ended)| async move {
                        tokio::select! {
                            biased;
                            () = &mut ended => Err(axum::Error::new(std::io::Error::from(std::io::ErrorKind::ConnectionAborted))),
                            item = stream.next() => item.transpose().map(|chunk| {
                                chunk.map(|bytes| (bytes, (stream, ended)))
                            }),
                        }
                    },
                ))
            });
        }
        if response
            .headers()
            .get(header::CONTENT_TYPE)
            .is_some_and(|ty| ty == "text/event-stream" || ty == "application/x-ndjson")
        {
            return response.map(|body| {
                axum::body::Body::from_stream(body.into_data_stream().take_until(lease.ended()))
            });
        }
        response
    } else {
        let Ok(_slot) = app.browsers.failed_requests.try_acquire() else {
            return StatusCode::TOO_MANY_REQUESTS.into_response();
        };
        drop(req);
        tokio::time::sleep(FAILURE_DELAY).await;
        let mut resp = (
            StatusCode::UNAUTHORIZED,
            axum::Json(forge_protocol::ApiError::new("unauthorized")),
        )
            .into_response();
        resp.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            axum::http::HeaderValue::from_static("Bearer realm=\"forge\""),
        );
        resp
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn browser_rotation_expiration_and_eviction_revoke_only_the_affected_lease() {
        let sessions = Browsers::default();
        let a = sessions.issue(None).unwrap();
        let old = sessions.lookup(&a).unwrap();
        let b = sessions.issue(Some(&a)).unwrap();
        assert_ne!(a, b);
        assert!(old.revoked.is_cancelled());
        assert!(sessions.lookup(&a).is_none());
        let expired = sessions.lookup(&b).unwrap();
        sessions.leases.lock().unwrap()[0].expires = Instant::now();
        assert!(sessions.lookup(&b).is_none());
        let first = sessions.issue(None).unwrap();
        assert!(expired.revoked.is_cancelled());
        let oldest = sessions.lookup(&first).unwrap();
        for _ in 1..MAX_BROWSERS {
            sessions.issue(None).unwrap();
        }
        assert!(!oldest.revoked.is_cancelled());
        let fresh = sessions.issue(None).unwrap();
        assert!(oldest.revoked.is_cancelled());
        assert!(sessions.lookup(&first).is_none());
        assert!(sessions.lookup(&fresh).is_some());
        assert!(Browsers::default().lookup(&fresh).is_none());
    }

    #[test]
    fn proxy_origin_must_match_external_scheme_host_and_port() {
        let mut h = HeaderMap::new();
        h.insert(header::HOST, HeaderValue::from_static("forge.example:9443"));
        h.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://forge.example:9443"),
        );
        assert!(same_origin(&h, true));
        assert!(!same_origin(&h, false));
        h.insert("sec-fetch-site", HeaderValue::from_static("same-site"));
        assert!(!same_origin(&h, true));
        h.remove("sec-fetch-site");
        h.append(
            header::ORIGIN,
            HeaderValue::from_static("https://forge.example:9443"),
        );
        assert!(!same_origin(&h, true));
        for origin in [
            "null",
            "https://forge.example",
            "https://other.example:9443",
        ] {
            h.insert(header::ORIGIN, HeaderValue::from_static(origin));
            assert!(!same_origin(&h, true));
        }
    }

    #[test]
    fn login_key_format() {
        for ok in [
            "0123456789abcdef",
            "Aa-_.~+/=0123456",
            &format!("{}~", "x".repeat(511)),
            &"x".repeat(512),
        ] {
            assert!(valid_token(ok), "{ok:?} must be accepted");
        }

        for bad in [
            "",
            "a",
            "0123456789abcde",
            "héllo",
            "ab;cd",
            "a b",
            "a\u{7f}b",
            "a\u{1f}b",
            "a\nb",
            "a\rb",
            "q\"uote",
            "back\\slash",
            "com,ma",
            &"x".repeat(513),
        ] {
            assert!(!valid_token(bad), "{bad:?} must be refused");
        }
    }

    #[test]
    fn ct_eq_matches_equality() {
        assert!(ct_eq(b"secret", b"secret"));
        assert!(!ct_eq(b"secret", b"secreT"));
        assert!(!ct_eq(b"secret", b"secret "));
        assert!(!ct_eq(b"", b"x"));
        assert!(ct_eq(b"", b""));

        let long = vec![b'x'; 512];
        let short = vec![b'x'; 256];
        assert!(!ct_eq(&long, &short));
        assert!(!ct_eq(&short, &long));
    }

    #[test]
    fn bearer_and_cookie_parsing() {
        let mut h = HeaderMap::new();
        h.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer abc"),
        );
        assert_eq!(bearer(&h), Some("abc"));
        assert!(ct_eq(bearer(&h).unwrap().as_bytes(), b"abc"));

        let mut h = HeaderMap::new();
        h.insert(
            header::COOKIE,
            HeaderValue::from_static("a=1; forge_token=xyz; b=2"),
        );
        assert_eq!(cookie_token(&h), Some("xyz"));
        h.append(
            header::COOKIE,
            HeaderValue::from_static("forge_token=duplicate"),
        );
        assert_eq!(cookie_token(&h), None);
    }

    #[test]
    fn cookie_attributes() {
        let plain = set_cookie("t", 1, false);
        assert!(!plain.contains("Secure"), "{plain}");
        let secure = set_cookie("t", 1, true);
        assert!(secure.contains("Secure"), "{secure}");
        assert!(secure.contains("HttpOnly") && secure.contains("SameSite=Strict"));
        let c = set_cookie("t", 2_592_000, true);
        for part in ["HttpOnly", "SameSite=Strict", "Path=/", "Max-Age=2592000"] {
            assert!(c.contains(part), "{c}");
        }
    }

    #[test]
    fn rejects_garbage_headers() {
        let mut h = HeaderMap::new();
        h.insert(header::AUTHORIZATION, HeaderValue::from_static("Basic zzz"));
        assert_eq!(cookie_token(&h), None);
        assert_eq!(bearer(&h), None);
    }
}
