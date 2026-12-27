mod api;
mod direct;
mod page;
mod providers;
mod render;

use serde::Deserialize;
use serde_json::Value;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

pub use api::{Error, Output, Tool, definitions};
use api::{FetchRequest, SearchRequest};
pub use providers::WebConfig;
use providers::{Providers, SearchResult};

const MAX_ACTIVE: usize = 8;
const CALL_TIMEOUT: Duration = Duration::from_secs(60);
const SEARCH_OUTPUT_CHARS: usize = 14_000;
const SEARCH_CLIP_MARKER: &str = "\n\n[results clipped to fit the response budget]";
const FILTERS_DROPPED: &str = "filters were rejected by the provider, retried without them\n\n";

pub struct WebTools {
    providers: Providers,
    slots: tokio::sync::Semaphore,
    pages: Mutex<page::Cache>,
    ids: AtomicU64,
}

impl WebTools {
    pub fn new(cfg: &WebConfig) -> Result<Self, String> {
        Ok(Self::with_providers(Providers::new(cfg)?))
    }

    fn with_providers(providers: Providers) -> Self {
        Self {
            providers,
            slots: tokio::sync::Semaphore::new(MAX_ACTIVE),
            pages: Mutex::default(),
            ids: AtomicU64::new(0),
        }
    }

    pub fn session(self: &Arc<Self>) -> Arc<Session> {
        Arc::new(Session {
            web: self.clone(),
            scope: self.ids.fetch_add(1, Ordering::Relaxed),
        })
    }
}

pub struct Session {
    web: Arc<WebTools>,
    scope: u64,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.web.pages.lock().unwrap().forget(self.scope);
    }
}

impl Session {
    pub async fn run(
        &self,
        tool: Tool,
        args: &Value,
        limit: usize,
        cancel: &CancellationToken,
    ) -> Result<Output, Error> {
        tokio::select! {
            biased;
            ()=cancel.cancelled()=>Err(Error::Cancelled),
            ()=tokio::time::sleep(CALL_TIMEOUT)=>Err(Error::Failed("web tool timed out after 60 seconds".into())),
            result=self.dispatch(tool,args,limit)=>result.map_err(Error::Failed),
        }
    }

    async fn dispatch(&self, tool: Tool, args: &Value, limit: usize) -> Result<Output, String> {
        let invalid = |e: serde_json::Error| format!("invalid {} arguments: {e}", tool.kind());
        match tool {
            Tool::Search => {
                let mut req = SearchRequest::deserialize(args).map_err(invalid)?;
                req.query = req.query.trim().to_owned();
                req.validate()?;
                let _slot = self
                    .web
                    .slots
                    .acquire()
                    .await
                    .map_err(|_| "web service closed")?;
                let outcome = self.web.providers.search.search(&req).await?;
                let query = clip_chars(&req.query, 256);
                let mut text = format!("source: {}\n", outcome.source);
                if outcome.filters_dropped {
                    text.push_str(FILTERS_DROPPED);
                }
                let summary = if outcome.results.is_empty() {
                    let message = format!("no results for {query:?}");
                    text.push_str(&message);
                    message
                } else {
                    text.push_str(&format_results(&outcome.results));
                    format!("results for {query:?}")
                };
                Ok(Output {
                    summary,
                    content: clip_search_output(&text, limit),
                })
            }
            Tool::Fetch => {
                let mut req = FetchRequest::deserialize(args).map_err(invalid)?;
                req.url = req.url.trim().to_owned();
                req.options.validate()?;
                if req.url.is_empty() || req.url.len() > 8192 {
                    return Err("url must contain 1 to 8192 bytes".into());
                }
                if req
                    .options
                    .highlights_for
                    .as_ref()
                    .is_some_and(|q| q.is_empty() || q.len() > 8192)
                {
                    return Err("highlights_for must contain 1 to 8192 bytes".into());
                }
                if req.options.start_char > 1 {
                    let cached = self.web.pages.lock().unwrap().lookup(self.scope, &req);
                    if let Some(doc) = cached {
                        return doc.output(&req, limit);
                    }
                }
                let _slot = self
                    .web
                    .slots
                    .acquire()
                    .await
                    .map_err(|_| "web service closed")?;
                let document = Arc::new(self.web.providers.fetch.fetch(&req).await?);
                let result = document.output(&req, limit)?;
                self.web
                    .pages
                    .lock()
                    .unwrap()
                    .remember(self.scope, &req, document);
                Ok(result)
            }
        }
    }
}

fn format_results(results: &[SearchResult]) -> String {
    let mut out = String::new();
    for (index, result) in results.iter().enumerate() {
        if !out.is_empty() {
            out.push('\n');
        }
        if result.title.is_empty() {
            out.push_str(&format!("{}. {}\n", index + 1, result.url));
        } else {
            out.push_str(&format!(
                "{}. {}\n{}\n",
                index + 1,
                result.title,
                result.url
            ));
        }
        if !result.snippet.is_empty() {
            out.push_str(&result.snippet);
            out.push('\n');
        }
    }
    out.trim_end().to_owned()
}

fn char_boundary(text: &str, max_chars: usize) -> usize {
    text.char_indices()
        .nth(max_chars)
        .map_or(text.len(), |(offset, _)| offset)
}

fn take_chars(text: &str, max_chars: usize) -> &str {
    &text[..char_boundary(text, max_chars)]
}

fn clip_chars(text: &str, max: usize) -> String {
    let head = take_chars(text, max);
    if head.len() == text.len() {
        head.to_owned()
    } else {
        format!("{head}…")
    }
}

fn clip_search_output(text: &str, limit: usize) -> String {
    if text.len() <= limit && text.chars().count() <= SEARCH_OUTPUT_CHARS {
        return text.to_owned();
    }
    let marker = SEARCH_CLIP_MARKER;
    if limit < marker.len() {
        return marker[..marker.floor_char_boundary(limit)].into();
    }
    let bytes = text.floor_char_boundary((limit - marker.len()).min(text.len()));
    let head = take_chars(&text[..bytes], SEARCH_OUTPUT_CHARS - marker.chars().count());
    format!("{head}{marker}")
}

#[cfg(test)]
mod tests;
