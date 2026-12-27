use crate::{page::Document, render};
use futures_util::StreamExt;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs};
use std::time::Duration;

const MAX_BYTES: usize = 2 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;

pub(crate) async fn fetch(mut current: Url, mut pinned: SocketAddr) -> Result<Document, String> {
    for hop in 0..=MAX_REDIRECTS {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .resolve(&current.host, pinned)
            .user_agent(concat!("forge/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| format!("cannot build the fetch client: {e}"))?;
        let request = client.get(current.as_string()).header(
            reqwest::header::ACCEPT,
            "text/markdown, text/html;q=0.9, */*;q=0.1",
        );
        let response = request
            .send()
            .await
            .map_err(|e| format!("fetch failed: {}", e.without_url()))?;
        let status = response.status();
        if status.is_redirection() {
            let Some(location) = response.headers().get(reqwest::header::LOCATION) else {
                return Err(format!("redirect {status} without a Location header"));
            };
            let location = location
                .to_str()
                .map_err(|_| "redirect Location is not valid ASCII".to_owned())?;
            let next = current.join(location)?;
            if next.scheme != "http" && next.scheme != "https" {
                return Err("redirect to a non-http scheme".to_owned());
            }
            if hop == MAX_REDIRECTS {
                break;
            }
            pinned = resolve_guarded(&next).await?;
            current = next;
            continue;
        }
        if !status.is_success() {
            return Err(format!("fetch returned {status}"));
        }
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("text/html")
            .to_ascii_lowercase();
        if !is_textual(&content_type) {
            return Err(format!(
                "unsupported content type {content_type}: not a page"
            ));
        }
        let mut collected: Vec<u8> = Vec::new();
        let mut stream = response.bytes_stream();
        let mut clipped = false;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| format!("fetch stream failed: {}", e.without_url()))?;
            let room = MAX_BYTES - collected.len();
            collected.extend_from_slice(&chunk[..chunk.len().min(room)]);
            if chunk.len() > room {
                clipped = true;
                break;
            }
        }
        let body = String::from_utf8(collected)
            .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
        let (text, short) = render::convert(body, content_type).await?;
        return Ok(Document::new(text, clipped || short));
    }
    Err(format!("too many redirects (limit {MAX_REDIRECTS})"))
}

fn is_textual(content_type: &str) -> bool {
    let base = content_type.split(';').next().unwrap_or("").trim();
    base.starts_with("text/")
        || base == "application/xhtml+xml"
        || base == "application/json"
        || base == "application/xml"
}
#[derive(Debug, Clone)]
pub struct Url {
    pub scheme: String,
    pub host: String,
    pub port: u16,
    pub path: String,
}

impl Url {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let raw = raw.trim();
        let (scheme, rest) = raw
            .split_once("://")
            .ok_or_else(|| format!("{raw:?} is not an absolute http(s) URL"))?;
        let scheme = scheme.to_ascii_lowercase();
        if scheme != "http" && scheme != "https" {
            return Err(format!("unsupported scheme {scheme:?}"));
        }
        let (authority, path) = match rest.find(['/', '?', '#']) {
            Some(i) => {
                let mut p = &rest[i..];
                if let Some(hash) = p.find('#') {
                    p = &p[..hash];
                }
                if p.is_empty() {
                    p = "/";
                }
                (&rest[..i], p.to_owned())
            }
            None => (rest, "/".to_owned()),
        };
        if authority.contains('@') {
            return Err("URLs with user info are not supported".to_owned());
        }
        let (host, port) = if authority.starts_with('[') {
            let end = authority
                .find(']')
                .ok_or_else(|| "malformed IPv6 host".to_owned())?;
            let host = authority[1..end].to_owned();
            let port = authority[end + 1..]
                .strip_prefix(':')
                .map(parse_port)
                .transpose()?;
            (host, port)
        } else {
            match authority.rsplit_once(':') {
                Some((h, p)) => (h.to_owned(), Some(parse_port(p)?)),
                None => (authority.to_owned(), None),
            }
        };
        if host.is_empty() {
            return Err("URL has no host".to_owned());
        }
        let host = host.to_ascii_lowercase();
        if !host.is_ascii() {
            return Err(format!(
                "refusing {host:?}: non-ASCII hosts are not supported, use the punycode form"
            ));
        }
        let port = port.unwrap_or(if scheme == "https" { 443 } else { 80 });
        Ok(Self {
            scheme,
            host,
            port,
            path,
        })
    }

    #[must_use]
    pub fn as_string(&self) -> String {
        format!(
            "{}://{}:{}{}",
            self.scheme,
            self.host_for_url(),
            self.port,
            self.path
        )
    }

    #[must_use]
    pub fn origin(&self) -> String {
        format!("{}://{}:{}", self.scheme, self.host_for_url(), self.port)
    }

    fn host_for_url(&self) -> String {
        if self.host.contains(':') && !self.host.starts_with('[') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        }
    }

    pub fn join(&self, location: &str) -> Result<Self, String> {
        if let Some(query) = location.strip_prefix('?') {
            let path = self.path.split('?').next().unwrap_or("/");
            return Self::parse(&format!("{}{path}?{query}", self.origin()));
        }
        if location.is_empty() {
            return Ok(self.clone());
        }
        let head = location.get(..8).unwrap_or(location).to_ascii_lowercase();
        if head.starts_with("http://") || head.starts_with("https://") {
            return Self::parse(location);
        }
        if location.starts_with("//") {
            return Self::parse(&format!("{}:{location}", self.scheme));
        }
        if location.starts_with('/') {
            return Self::parse(&format!("{}{}", self.origin(), location));
        }
        let path_only = self.path.split('?').next().unwrap_or("/");
        let dir = match path_only.rfind('/') {
            Some(i) => &path_only[..=i],
            None => "/",
        };
        Self::parse(&format!("{}{}{}", self.origin(), dir, location))
    }
}

fn parse_port(raw: &str) -> Result<u16, String> {
    raw.parse::<u16>()
        .map_err(|_| format!("invalid port {raw:?}"))
}

fn ip_is_forbidden(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let octets = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_unspecified()
                || v4.is_multicast()
                || octets[0] == 0
                || octets[0] == 100 && (64..128).contains(&octets[1])
                || octets[0] == 198 && (octets[1] == 18 || octets[1] == 19)
                || octets[0] == 192 && octets[1] == 0 && octets[2] == 0
                || octets[0] >= 240 && octets != [255, 255, 255, 255]
        }
        IpAddr::V6(v6) => {
            let segments = v6.segments();
            let embedded = match segments[0] {
                0x2002 => Some(Ipv4Addr::new(
                    (segments[1] >> 8) as u8,
                    segments[1] as u8,
                    (segments[2] >> 8) as u8,
                    segments[2] as u8,
                )),
                0x0064 if segments[1] == 0xff9b => Some(Ipv4Addr::new(
                    (segments[6] >> 8) as u8,
                    segments[6] as u8,
                    (segments[7] >> 8) as u8,
                    segments[7] as u8,
                )),
                _ => None,
            };
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || v6.is_unique_local()
                || v6.is_unicast_link_local()
                || segments[0] == 0x2001 && segments[1] == 0
                || embedded.is_some_and(|v4| ip_is_forbidden(IpAddr::V4(v4)))
                || v6
                    .to_ipv4_mapped()
                    .is_some_and(|v4| ip_is_forbidden(IpAddr::V4(v4)))
        }
    }
}

fn host_is_local(host: &str) -> bool {
    let lower = host.to_ascii_lowercase();
    lower == "localhost"
        || lower.ends_with(".localhost")
        || lower.ends_with(".local")
        || lower.ends_with(".internal")
        || lower == "metadata.google.internal"
        || lower == "metadata"
        || host.parse::<IpAddr>().is_ok_and(ip_is_forbidden)
}

pub(crate) async fn resolve_guarded(url: &Url) -> Result<SocketAddr, String> {
    if host_is_local(&url.host) {
        return Err(format!(
            "refusing to fetch {:?}: private and loopback hosts are blocked",
            url.host
        ));
    }
    let host = url.host.clone();
    let port = url.port;
    let lookup = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        tokio::task::spawn_blocking(move || {
            (host.as_str(), port)
                .to_socket_addrs()
                .map(|it| it.collect::<Vec<_>>())
        }),
    )
    .await
    .map_err(|_| format!("refusing to fetch {:?}: the DNS lookup timed out", url.host))?;
    let addrs = lookup
        .map_err(|e| format!("dns lookup failed: {e}"))?
        .map_err(|e| format!("dns lookup failed: {e}"))?;
    if addrs.is_empty() {
        return Err("host did not resolve to any address".to_owned());
    }
    for addr in &addrs {
        if ip_is_forbidden(addr.ip()) {
            return Err(format!(
                "refusing to fetch {:?}: it resolves to the blocked address {}",
                url.host,
                addr.ip()
            ));
        }
    }
    Ok(addrs[0])
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn hosts_are_normalised_to_lowercase_for_pinning() {
        let u = Url::parse("http://EvIl.ATTACKER.tld:8080/X").unwrap();
        assert_eq!(u.host, "evil.attacker.tld");
        assert_eq!(u.as_string(), "http://evil.attacker.tld:8080/X");
        assert!(u.join("HTTP://Other.TLD/y").is_ok());
    }

    #[test]
    fn redirects_keep_the_path_when_only_the_query_changes() {
        let u = Url::parse("https://example.com/a/b?old=1").unwrap();
        assert_eq!(
            u.join("?new=2").unwrap().as_string(),
            "https://example.com:443/a/b?new=2"
        );
        assert_eq!(u.join("").unwrap().as_string(), u.as_string());
    }

    #[test]
    fn ipv6_literals_survive_the_round_trip() {
        let u = Url::parse("http://[2606:2800:220:1::1]/x").unwrap();
        assert_eq!(u.as_string(), "http://[2606:2800:220:1::1]:80/x");
        assert_eq!(u.origin(), "http://[2606:2800:220:1::1]:80");
    }

    #[test]
    fn carrier_grade_and_reserved_ranges_are_blocked() {
        for text in [
            "100.64.0.1",
            "100.100.100.200",
            "198.18.0.1",
            "192.0.0.1",
            "240.0.0.1",
            "64:ff9b::a9fe:a9fe",
            "2002:7f00:1::1",
        ] {
            let ip: IpAddr = text.parse().unwrap();
            assert!(ip_is_forbidden(ip), "{text}");
        }
        assert!(!ip_is_forbidden("93.184.216.34".parse().unwrap()));
        assert!(!ip_is_forbidden("2606:2800:220:1::1".parse().unwrap()));
    }

    #[test]
    fn url_parsing_splits_authority_and_path() {
        let u = Url::parse("https://example.com/a/b?c=1#frag").unwrap();
        assert_eq!(u.scheme, "https");
        assert_eq!(u.host, "example.com");
        assert_eq!(u.port, 443);
        assert_eq!(u.path, "/a/b?c=1");
        assert_eq!(u.as_string(), "https://example.com:443/a/b?c=1");
        let u = Url::parse("http://127.0.0.1:8080").unwrap();
        assert_eq!(u.port, 8080);
        assert_eq!(u.path, "/");
        let u = Url::parse("https://[::1]:9000/x").unwrap();
        assert_eq!(u.host, "::1");
        assert_eq!(u.port, 9000);
        assert!(Url::parse("ftp://x").is_err());
        assert!(Url::parse("nonsense").is_err());
    }

    #[test]
    fn relative_redirects_resolve_against_the_current_url() {
        let u = Url::parse("https://a.test/x/y").unwrap();
        assert_eq!(u.join("/z").unwrap().as_string(), "https://a.test:443/z");
        assert_eq!(u.join("w").unwrap().as_string(), "https://a.test:443/x/w");
        assert_eq!(
            u.join("//b.test/q").unwrap().as_string(),
            "https://b.test:443/q"
        );
    }

    #[test]
    fn private_addresses_are_blocked() {
        for ip in [
            "127.0.0.1",
            "10.0.0.1",
            "192.168.1.1",
            "172.16.0.1",
            "169.254.169.254",
            "0.0.0.0",
            "::1",
            "fd00::1",
            "::ffff:127.0.0.1",
        ] {
            assert!(ip_is_forbidden(ip.parse().unwrap()), "{ip}");
        }
        assert!(!ip_is_forbidden("93.184.216.34".parse().unwrap()));
        assert!(!ip_is_forbidden("2606:2800:220:1::1".parse().unwrap()));
    }

    #[test]
    fn local_hostnames_are_blocked() {
        assert!(host_is_local("localhost"));
        assert!(host_is_local("a.localhost"));
        assert!(host_is_local("svc.internal"));
        assert!(host_is_local("metadata.google.internal"));
        assert!(!host_is_local("example.com"));
    }

    #[test]
    fn non_textual_content_is_rejected() {
        assert!(!is_textual("image/png"));
        assert!(!is_textual("application/octet-stream"));
        assert!(!is_textual("application/ld+json"));
        assert!(is_textual("text/html; charset=utf-8"));
        assert!(is_textual("application/json"));
    }
}
