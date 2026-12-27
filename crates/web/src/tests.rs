use super::*;
#[test]
fn results_are_clipped_at_fourteen_thousand_chars_on_a_char_boundary() {
    let text = "é".repeat(20_000);
    let out = clip_search_output(&text, usize::MAX);
    assert!(out.ends_with(SEARCH_CLIP_MARKER));
    assert!(
        out.chars().count() <= SEARCH_OUTPUT_CHARS,
        "{} chars",
        out.chars().count()
    );
    let payload = &out[..out.len() - SEARCH_CLIP_MARKER.len()];
    assert!(text.starts_with(payload));
    assert_eq!(
        payload.chars().count(),
        SEARCH_OUTPUT_CHARS - SEARCH_CLIP_MARKER.chars().count()
    );
    assert!(payload.len() > payload.chars().count());
    assert_eq!(clip_search_output("short", usize::MAX), "short");
    let exact = "é".repeat(SEARCH_OUTPUT_CHARS - SEARCH_CLIP_MARKER.chars().count());
    assert_eq!(clip_search_output(&exact, usize::MAX), exact);
}

use api::{FetchRequest, SearchRequest};
use futures_util::future::BoxFuture;
use providers::{FetchProvider, SearchOutcome, SearchProvider};
use serde_json::json;

struct Fake(Arc<AtomicU64>);

impl SearchProvider for Fake {
    fn search<'a>(
        &'a self,
        req: &'a SearchRequest,
    ) -> BoxFuture<'a, Result<SearchOutcome, String>> {
        Box::pin(async move {
            self.0.fetch_add(1, Ordering::Relaxed);
            if req.query == "wait" {
                std::future::pending::<()>().await;
            }
            Ok(SearchOutcome {
                results: vec![SearchResult {
                    title: req.query.clone(),
                    url: "https://example.com/doc".into(),
                    snippet: "🦀".repeat(16000),
                }],
                source: "mock",
                filters_dropped: false,
            })
        })
    }
}

impl FetchProvider for Fake {
    fn fetch<'a>(
        &'a self,
        _req: &'a FetchRequest,
    ) -> BoxFuture<'a, Result<page::Document, String>> {
        Box::pin(async move {
            let index = self.0.fetch_add(1, Ordering::Relaxed);
            Ok(page::Document::new(
                format!("{index}{}", "ø🚀".repeat(10000)),
                false,
            ))
        })
    }
}

fn mock() -> (Arc<WebTools>, Arc<AtomicU64>) {
    let calls = Arc::<AtomicU64>::default();
    let service = WebTools::with_providers(Providers {
        search: Box::new(Fake(calls.clone())),
        fetch: Box::new(Fake(calls.clone())),
    });
    (Arc::new(service), calls)
}

#[test]
fn definitions_match_dispatch_and_do_not_mention_the_provider() {
    let defs = definitions();
    for (definition, expected) in defs.iter().zip([Tool::Search, Tool::Fetch]) {
        let name = definition["function"]["name"].as_str().unwrap();
        assert_eq!(Tool::from_name(name), Some(expected));
        assert_eq!(
            definition["function"]["parameters"]["additionalProperties"],
            false
        );
        assert!(!definition.to_string().to_lowercase().contains("keenable"));
    }
    assert!(Tool::from_name("bash").is_none());
}

#[tokio::test]
async fn validation_precedes_dispatch_and_search_honors_both_output_limits() {
    let (tools, calls) = mock();
    let session = tools.session();
    let token = CancellationToken::new();
    for (tool, args) in [
        (Tool::Search, json!({"query":"  "})),
        (Tool::Search, json!({"query":"q","limit":-1})),
        (Tool::Search, json!({"query":"q","limit":16})),
        (Tool::Search, json!({"query":"q","site":"https://docs.rs/"})),
        (Tool::Search, json!({"query":"q","site":"a..org"})),
        (
            Tool::Search,
            json!({"query":"q","exclude_domains":["invalid domain"]}),
        ),
        (
            Tool::Search,
            json!({"query":"q","published_after":"2025-02-29"}),
        ),
        (
            Tool::Search,
            json!({"query":"q","published_after":"2024-02-3"}),
        ),
        (Tool::Search, json!({"query":"q","snippet_max_length":4501})),
        (
            Tool::Fetch,
            json!({"url":"https://example.org","start_char":0}),
        ),
        (
            Tool::Fetch,
            json!({"url":"https://example.org","max_chars":100}),
        ),
        (Tool::Fetch, json!({"url":"x","highlights_for":"  "})),
        (Tool::Fetch, json!({"url":"x","query":"q"})),
        (Tool::Search, json!({"query":"q","pattern":"wrong"})),
        (Tool::Fetch, json!({"url":"x","start_char":"invalid"})),
    ] {
        assert!(
            session.run(tool, &args, 4096, &token).await.is_err(),
            "{tool:?} accepted {args}"
        );
    }
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    let out = session
        .run(
            Tool::Search,
            &json!({"query":"rust","limit":"4","site":"example.org","published_after":"2024-02-29"}),
            48 * 1024,
            &token,
        )
        .await
        .unwrap();
    assert!(out.content.ends_with(SEARCH_CLIP_MARKER));
    assert!(out.content.len() <= 48 * 1024);
    assert!(out.content.chars().count() <= SEARCH_OUTPUT_CHARS);
    assert_eq!(calls.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn continuation_reuses_the_same_unicode_document_and_respects_session_boundaries() {
    let (tools, calls) = mock();
    let one = tools.session();
    let two = tools.session();
    let token = CancellationToken::new();
    let mut args = json!({"url":"https://example.org/doc"});
    let first = one
        .run(Tool::Fetch, &args, 1024, &token)
        .await
        .unwrap()
        .content;
    assert!(first.len() <= 1024);
    let body = first.split("\n\n").nth(1).unwrap();
    let cursor = body.chars().count() + 1;
    assert!(first.contains(&format!("start_char={cursor}")));
    args["start_char"] = json!(cursor);
    let next = one
        .run(Tool::Fetch, &args, 1024, &token)
        .await
        .unwrap()
        .content;
    let combined = format!("{body}{}", next.split("\n\n").nth(1).unwrap());
    assert!(format!("0{}", "ø🚀".repeat(10000)).starts_with(&combined));
    assert_eq!(calls.load(Ordering::Relaxed), 1);

    two.run(Tool::Fetch, &args, 1024, &token).await.unwrap();
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    args["highlights_for"] = json!("different focus");
    one.run(Tool::Fetch, &args, 1024, &token).await.unwrap();
    assert_eq!(calls.load(Ordering::Relaxed), 3);
    one.run(Tool::Fetch, &args, 1024, &token).await.unwrap();
    assert_eq!(calls.load(Ordering::Relaxed), 3);
    args["start_char"] = json!(1);
    one.run(Tool::Fetch, &args, 1024, &token).await.unwrap();
    assert_eq!(calls.load(Ordering::Relaxed), 4);
}

#[tokio::test]
async fn cancellation_interrupts_the_provider_and_queue_without_leaking_capacity() {
    let (tools, calls) = mock();
    let session = tools.session();
    let token = CancellationToken::new();
    let args = json!({"query":"wait"});
    let run = session.run(Tool::Search, &args, 4096, &token);
    let cancel = async {
        tokio::task::yield_now().await;
        assert_eq!(tools.slots.available_permits(), MAX_ACTIVE - 1);
        token.cancel();
    };
    let (result, ()) = tokio::join!(run, cancel);
    assert_eq!(result.unwrap_err(), Error::Cancelled);
    assert_eq!(tools.slots.available_permits(), MAX_ACTIVE);
    let _all = tools.slots.acquire_many(MAX_ACTIVE as u32).await.unwrap();
    let token = CancellationToken::new();
    let (result, ()) = tokio::join!(session.run(Tool::Search, &args, 4096, &token), async {
        tokio::task::yield_now().await;
        token.cancel();
    });
    assert_eq!(result.unwrap_err(), Error::Cancelled);
    assert_eq!(calls.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn html_conversion_reports_input_clipping_and_preserves_a_title() {
    let source = format!(
        "<title>Example</title><article>body</article>{}",
        " ".repeat(140_000)
    );
    let (markdown, short) = render::convert(source, "text/html".into()).await.unwrap();
    assert!(short);
    assert!(markdown.contains("Example") && markdown.contains("body"));
}
