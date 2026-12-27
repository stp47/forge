use super::{SearchOutcome, SearchProvider, SearchResult, http};
use crate::{
    api::{SearchOptions, SearchRequest, valid_host},
    clip_chars,
};
use futures_util::future::BoxFuture;
use serde_json::{Value, json};

const SNIPPET_MIN: usize = 180;
const SNIPPET_MAX: usize = 1800;
const SNIPPET_CEIL: usize = 4500;
const DEFAULT_RESULTS: usize = 7;
const MAX_RESULTS: usize = 15;
const MAX_EXCLUDE_DOMAINS: usize = 10;
const SEARCH_PRO_ONLY: &str = "web_search needs KEENABLE_API_KEY and FORGE_SEARCH_BASE: the search provider is Keenable Pro only";

#[derive(Clone)]
pub(super) struct Config {
    base: String,
    key: String,
}

impl Config {
    pub fn load(get: &impl Fn(&str) -> Option<String>) -> Option<Self> {
        let key = get("KEENABLE_API_KEY")?;
        let base = get("FORGE_SEARCH_BASE")?;
        let valid = reqwest::Url::parse(&base).is_ok_and(|url| {
            url.scheme() == "https"
                && url.has_host()
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none()
        });
        if !valid {
            eprintln!(
                "forge: FORGE_SEARCH_BASE must be an HTTPS base URL without user info, query or fragment"
            );
            return None;
        }
        let base = base.trim_end_matches('/');
        Some(Self {
            base: base.strip_suffix("/search").unwrap_or(base).to_owned(),
            key,
        })
    }
}

pub(super) struct Search {
    http: reqwest::Client,
    config: Option<Config>,
}

impl Search {
    pub fn new(http: reqwest::Client, config: Option<Config>) -> Self {
        Self { http, config }
    }

    async fn run(&self, req: &SearchRequest) -> Result<SearchOutcome, String> {
        if req.options.site.is_some() && query_has_site_operator(&req.query) {
            return Err("use either site or site: operators in query, not both".into());
        }
        let cfg = self.config.as_ref().ok_or(SEARCH_PRO_ONLY)?;
        let max = max_results(req.limit.unwrap_or(DEFAULT_RESULTS));
        let opts = &req.options;
        let snippet_cap = opts
            .snippet_max_length
            .unwrap_or(SNIPPET_MAX)
            .clamp(SNIPPET_MIN, SNIPPET_CEIL);
        let mut body = search_body(&req.query, max, opts, true);
        let mut dropped = false;
        let mut public = false;
        loop {
            let url = if public {
                public_url(&cfg.base)
            } else {
                search_url(&cfg.base)
            };
            let (status, response) =
                http::post(self.http.post(url).bearer_auth(&cfg.key), &body).await?;
            match status {
                401 | 402 if !public => {
                    public = true;
                    continue;
                }
                400 if !dropped
                    && String::from_utf8_lossy(&response)
                        .to_ascii_lowercase()
                        .contains("invalid_filter") =>
                {
                    let bare = search_body(&req.query, max, &without_filters(opts), true);
                    if bare != body {
                        dropped = true;
                        body = bare;
                        continue;
                    }
                }
                200..=299 => {
                    let value: Value = serde_json::from_slice(&response)
                        .map_err(|e| format!("invalid search JSON: {e}"))?;
                    if value.get("error").is_some_and(|e| !e.is_null()) {
                        return Err("search provider returned an error instead of results".into());
                    }
                    let list = items(&value).ok_or("search response has no results array")?;
                    let results = parse_results_capped(&value, max, snippet_cap);
                    if !list.is_empty() && results.is_empty() {
                        return Err("search returned no usable result URLs".into());
                    }
                    return Ok(SearchOutcome {
                        source: if public {
                            "Keenable public"
                        } else {
                            "Keenable Pro"
                        },
                        results,
                        filters_dropped: dropped,
                    });
                }
                _ => {}
            }
            return Err(post_error(status, &String::from_utf8_lossy(&response)));
        }
    }
}

impl SearchProvider for Search {
    fn search<'a>(
        &'a self,
        req: &'a SearchRequest,
    ) -> BoxFuture<'a, Result<SearchOutcome, String>> {
        Box::pin(self.run(req))
    }
}

fn post_error(status: u16, text: &str) -> String {
    format!(
        "search endpoint returned {status}: {}",
        clip_chars(text, 400)
    )
}

fn max_results(max: usize) -> usize {
    if max == 0 {
        DEFAULT_RESULTS
    } else {
        max.clamp(1, MAX_RESULTS)
    }
}

fn search_url(base: &str) -> String {
    format!("{}/search", base.trim_end_matches('/'))
}

fn public_url(base: &str) -> String {
    let base = base.trim_end_matches('/');
    match base.strip_suffix("/search") {
        Some(head) => format!("{head}/search/public"),
        None => format!("{base}/search/public"),
    }
}

fn bare_operator_token(token: &str) -> &str {
    token
        .trim_start_matches(['(', '"', '\''])
        .trim_end_matches([')', '"', '\'', ',', ';'])
}

fn query_has_site_operator(query: &str) -> bool {
    query.split_whitespace().any(|token| {
        let token = bare_operator_token(token);
        let token = token.strip_prefix('-').unwrap_or(token);
        token
            .get(..5)
            .is_some_and(|head| head.eq_ignore_ascii_case("site:"))
    })
}

fn query_excludes_host(query: &str, host: &str) -> bool {
    query.split_whitespace().any(|token| {
        let token = bare_operator_token(token);
        token
            .get(..6)
            .is_some_and(|head| head.eq_ignore_ascii_case("-site:"))
            && token
                .get(6..)
                .is_some_and(|named| named.eq_ignore_ascii_case(host))
    })
}

fn without_filters(opts: &SearchOptions) -> SearchOptions {
    SearchOptions {
        site: None,
        exclude_domains: Vec::new(),
        published_after: None,
        snippet_max_length: opts.snippet_max_length,
    }
}

fn search_body(query: &str, max: usize, opts: &SearchOptions, pro: bool) -> Value {
    let snippet = opts
        .snippet_max_length
        .unwrap_or(SNIPPET_MAX)
        .clamp(SNIPPET_MIN, SNIPPET_CEIL);
    let mut body = serde_json::Map::new();
    body.insert("query".to_owned(), Value::String(query.to_owned()));
    body.insert("max_results".to_owned(), json!(max_results(max)));
    body.insert("snippet_max_length".to_owned(), json!(snippet));
    if pro {
        body.insert("mode".to_owned(), json!("pro"));
    }
    let site = opts
        .site
        .as_deref()
        .map(str::trim)
        .filter(|site| valid_host(site) && !query_has_site_operator(query));
    if let Some(site) = site {
        body.insert("site".to_owned(), json!(site));
    }
    let mut excluded: Vec<String> = Vec::new();
    for domain in &opts.exclude_domains {
        let domain = domain.trim().to_ascii_lowercase();
        if !valid_host(&domain) || query_excludes_host(query, &domain) {
            continue;
        }
        if !excluded.contains(&domain) {
            excluded.push(domain);
        }
        if excluded.len() == MAX_EXCLUDE_DOMAINS {
            break;
        }
    }
    if !excluded.is_empty() {
        body.insert("exclude_domains".to_owned(), json!(excluded));
    }
    let after = opts
        .published_after
        .as_deref()
        .map(str::trim)
        .filter(|after| !after.is_empty());
    if let Some(after) = after {
        body.insert("published_after".to_owned(), json!(after));
    }
    Value::Object(body)
}

fn items(value: &Value) -> Option<&Vec<Value>> {
    ["results", "data", "web"].into_iter().find_map(|key| {
        let item = value.get(key)?;
        item.as_array().or_else(|| item.get("results")?.as_array())
    })
}

#[cfg(test)]
pub fn parse_results(value: &Value, max: usize) -> Vec<SearchResult> {
    parse_results_capped(value, max, SNIPPET_MAX)
}

pub fn parse_results_capped(value: &Value, max: usize, snippet_cap: usize) -> Vec<SearchResult> {
    let Some(list) = items(value) else {
        return Vec::new();
    };
    list.iter()
        .filter_map(|item| {
            let url = item
                .get("url")
                .or_else(|| item.get("link"))?
                .as_str()?
                .trim();
            if url.is_empty() || url.len() > 8192 {
                return None;
            }
            let title = item
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim();
            let snippet = ["snippet", "text", "description", "content"]
                .into_iter()
                .find_map(|k| item.get(k)?.as_str())
                .unwrap_or_default();
            let mut text = String::new();
            let mut space = false;
            for ch in snippet.chars() {
                if ch.is_whitespace() {
                    space = !text.is_empty();
                    continue;
                }
                if space {
                    text.push(' ');
                    space = false;
                }
                text.push(ch);
                if text.len() > snippet_cap * 4 {
                    break;
                }
            }
            Some(SearchResult {
                title: clip_chars(title, 512),
                url: url.to_owned(),
                snippet: clip_chars(&text, snippet_cap),
            })
        })
        .take(max)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn search_results_parse_common_provider_shapes() {
        let value: Value = serde_json::from_str(
            r#"{"results":[{"title":"t","url":"https://a","snippet":"s  s"},{"title":"x"}]}"#,
        )
        .unwrap();
        let out = parse_results(&value, 5);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].url, "https://a");
        assert_eq!(out[0].snippet, "s s");

        let value: Value =
            serde_json::from_str(r#"{"data":[{"title":"t","link":"https://b","text":"body"}]}"#)
                .unwrap();
        assert_eq!(parse_results(&value, 5)[0].url, "https://b");
    }

    #[test]
    fn search_body_is_always_pro() {
        assert_eq!(
            search_body("rust news", 5, &SearchOptions::default(), true)["mode"],
            "pro"
        );
        let opts = SearchOptions {
            site: Some("example.com".to_owned()),
            exclude_domains: vec!["spam.example".to_owned()],
            published_after: Some("2026-01-01".to_owned()),
            snippet_max_length: Some(700),
        };
        let retried = search_body("rust news", 5, &without_filters(&opts), true);
        assert_eq!(retried["mode"], "pro");
        assert_eq!(retried["query"], "rust news");
        assert_eq!(retried["snippet_max_length"], 700);
        assert!(retried.get("site").is_none());
        assert!(retried.get("exclude_domains").is_none());
        assert!(retried.get("published_after").is_none());
    }

    #[test]
    fn max_results_is_clamped_to_fifteen() {
        for (asked, expected) in [(0, 7), (1, 1), (7, 7), (15, 15), (99, 15)] {
            let body = search_body("q", asked, &SearchOptions::default(), true);
            assert_eq!(body["max_results"], expected, "asked {asked}");
        }
    }

    #[test]
    fn snippet_length_is_clamped_to_the_supported_range() {
        let with = |value: Option<usize>| {
            search_body(
                "q",
                3,
                &SearchOptions {
                    snippet_max_length: value,
                    ..SearchOptions::default()
                },
                true,
            )["snippet_max_length"]
                .clone()
        };
        assert_eq!(with(None), json!(1800));
        assert_eq!(with(Some(0)), json!(180));
        assert_eq!(with(Some(179)), json!(180));
        assert_eq!(with(Some(900)), json!(900));
        assert_eq!(with(Some(4501)), json!(4500));
    }

    #[test]
    fn invalid_site_is_dropped_but_a_valid_one_is_kept() {
        let body = |site: &str| {
            search_body(
                "q",
                3,
                &SearchOptions {
                    site: Some(site.to_owned()),
                    ..SearchOptions::default()
                },
                true,
            )
        };
        for bad in [
            "exa mple.com",
            "no-dot",
            ".lead.com",
            "-lead.com",
            "trail.com.",
            "trail.com-",
            "exa!mple.com",
            "",
        ] {
            assert!(body(bad).get("site").is_none(), "{bad:?} must be dropped");
        }
        assert_eq!(body("example.com")["site"], "example.com");
        assert_eq!(body(" docs.example.com ")["site"], "docs.example.com");
    }

    #[test]
    fn a_site_already_in_the_query_suppresses_the_field() {
        let opts = SearchOptions {
            site: Some("example.com".to_owned()),
            ..SearchOptions::default()
        };
        assert!(
            search_body("rust -site:example.com", 3, &opts, true)
                .get("site")
                .is_none()
        );
        assert!(
            search_body("rust site:example.com", 3, &opts, true)
                .get("site")
                .is_none()
        );
        assert!(
            search_body("rust (-site:other.example)", 3, &opts, true)
                .get("site")
                .is_none()
        );
        assert_eq!(search_body("rust", 3, &opts, true)["site"], "example.com");
    }

    #[test]
    fn exclude_domains_are_deduplicated_and_capped() {
        let mut exclude_domains = vec![
            "a.example".to_owned(),
            "A.EXAMPLE".to_owned(),
            " b.example ".to_owned(),
            "not a host".to_owned(),
        ];
        for index in 0..20 {
            exclude_domains.push(format!("h{index}.example"));
        }
        let opts = SearchOptions {
            exclude_domains,
            ..SearchOptions::default()
        };
        let body = search_body("rust -site:a.example", 3, &opts, true);
        let list: Vec<&str> = body["exclude_domains"]
            .as_array()
            .expect("exclude_domains must be present")
            .iter()
            .map(|item| item.as_str().expect("domains are strings"))
            .collect();
        assert_eq!(list.len(), MAX_EXCLUDE_DOMAINS);
        assert!(
            !list.contains(&"a.example"),
            "already excluded in the query"
        );
        assert!(list.contains(&"b.example"));
        assert!(
            list.iter()
                .all(|item| item.chars().all(|c| !c.is_ascii_uppercase()))
        );
        let unique: std::collections::HashSet<&str> = list.iter().copied().collect();
        assert_eq!(unique.len(), list.len());
        let empty = search_body("q", 3, &SearchOptions::default(), true);
        assert!(empty.get("exclude_domains").is_none());
    }

    #[test]
    fn the_public_endpoint_is_derived_from_the_base() {
        assert_eq!(
            public_url("https://api.keenable.ai/v1"),
            "https://api.keenable.ai/v1/search/public"
        );
        assert_eq!(
            public_url("https://api.keenable.ai/v1/"),
            "https://api.keenable.ai/v1/search/public"
        );
        assert_eq!(
            public_url("https://api.keenable.ai/v1/search"),
            "https://api.keenable.ai/v1/search/public"
        );
        assert_eq!(
            public_url("https://api.keenable.ai/v1/search/"),
            "https://api.keenable.ai/v1/search/public"
        );
        assert_eq!(
            search_url("https://api.keenable.ai/v1/"),
            "https://api.keenable.ai/v1/search"
        );
    }

    #[test]
    fn a_requested_snippet_length_is_honoured() {
        let long = "x".repeat(3000);
        let value = json!({"results":[{"url":"https://a","title":"t","snippet": long}]});
        assert!(parse_results(&value, 5)[0].snippet.chars().count() <= SNIPPET_MAX + 1);
        assert!(
            parse_results_capped(&value, 5, 3000)[0]
                .snippet
                .chars()
                .count()
                > SNIPPET_MAX
        );
        assert!(
            search_body(
                "q",
                3,
                &SearchOptions {
                    snippet_max_length: Some(99_999),
                    ..SearchOptions::default()
                },
                true
            )["snippet_max_length"]
                .as_u64()
                .is_some_and(|n| n == SNIPPET_CEIL as u64)
        );
    }

    #[tokio::test]
    async fn local_gateway_records_bounded_fallbacks_and_preserves_query_options() {
        use axum::{
            Json, Router,
            extract::State,
            http::{StatusCode, Uri},
            routing::post,
        };
        use std::sync::{Arc, Mutex};

        type Calls = Arc<Mutex<Vec<(String, Value)>>>;
        async fn respond(
            State(calls): State<Calls>,
            uri: Uri,
            Json(body): Json<Value>,
        ) -> (StatusCode, Json<Value>) {
            let mut log = calls.lock().unwrap();
            log.push((uri.path().to_owned(), body));
            match log.len() {
                1 => (StatusCode::PAYMENT_REQUIRED, Json(json!({}))),
                2 => (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error":"invalid_filter"})),
                ),
                3 => (
                    StatusCode::OK,
                    Json(
                        json!({"results":[{"title":"Test","url":"https://example.org/doc","snippet":"hello"}]}),
                    ),
                ),
                4 => (StatusCode::OK, Json(json!({"error":"unexpected shape"}))),
                _ => (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error":"invalid_filter"})),
                ),
            }
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let calls = Calls::default();
        let router = Router::new()
            .route("/search", post(respond))
            .route("/search/public", post(respond))
            .with_state(calls.clone());
        let handle = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let _init = super::super::Providers::new(&Default::default()).unwrap();
        let search = Search::new(
            reqwest::Client::new(),
            Some(Config {
                base,
                key: "fixture".into(),
            }),
        );
        let mut req: SearchRequest = serde_json::from_value(
            json!({"query":"rust","site":"docs.rs","snippet_max_length":450}),
        )
        .unwrap();
        let result = search.search(&req).await.unwrap();
        assert_eq!(result.results[0].snippet, "hello");
        assert!(result.filters_dropped);
        req.options.site = None;
        assert!(search.search(&req).await.is_err());
        assert!(search.search(&req).await.is_err());
        handle.abort();
        let log = calls.lock().unwrap();
        assert_eq!(log.len(), 5);
        assert_eq!(log[0].0, "/search");
        assert_eq!(log[1].0, "/search/public");
        assert_eq!(log[2].0, "/search/public");
        assert_eq!(log[0].1, log[1].1);
        assert_eq!(log[0].1["site"], "docs.rs");
        assert!(log[2].1.get("site").is_none());
        assert_eq!(log[2].1["snippet_max_length"], 450);
        assert_eq!(log[2].1["query"], "rust");
        assert_eq!(log[2].1["mode"], "pro");
    }
}
