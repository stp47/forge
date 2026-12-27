mod exa;
mod http;
mod keenable;

use crate::{
    api::{FetchRequest, SearchRequest},
    direct,
    page::Document,
};
use futures_util::future::BoxFuture;
use std::time::Duration;

#[derive(Debug, Clone, Default)]
pub(crate) struct SearchResult {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

pub(crate) struct SearchOutcome {
    pub source: &'static str,
    pub results: Vec<SearchResult>,
    pub filters_dropped: bool,
}

pub(crate) trait SearchProvider: Send + Sync {
    fn search<'a>(&'a self, req: &'a SearchRequest)
    -> BoxFuture<'a, Result<SearchOutcome, String>>;
}

pub(crate) trait FetchProvider: Send + Sync {
    fn fetch<'a>(&'a self, req: &'a FetchRequest) -> BoxFuture<'a, Result<Document, String>>;
}

#[derive(Default)]
pub struct WebConfig {
    search: Option<keenable::Config>,
    exa: Option<String>,
}

impl std::fmt::Debug for WebConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebConfig")
            .field("search", &self.search.is_some())
            .field("exa", &self.exa.is_some())
            .finish()
    }
}

impl WebConfig {
    pub fn load(lookup: impl Fn(&str) -> Option<String>) -> Self {
        let get = |key: &str| {
            lookup(key)
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        };
        Self {
            search: keenable::Config::load(&get),
            exa: get("EXA_API_KEY"),
        }
    }
}

pub(crate) struct Providers {
    pub search: Box<dyn SearchProvider>,
    pub fetch: Box<dyn FetchProvider>,
}

impl Providers {
    #[allow(deprecated)]
    pub fn new(cfg: &WebConfig) -> Result<Self, String> {
        if rustls::crypto::CryptoProvider::get_default().is_none() {
            let _ = rustls::crypto::ring::default_provider().install_default();
        }
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(40))
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .pool_idle_timeout(Duration::from_secs(60))
            .pool_max_idle_per_host(4)
            .user_agent(concat!("forge/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| format!("cannot build web client: {e}"))?;
        Ok(Self {
            search: Box::new(keenable::Search::new(http.clone(), cfg.search.clone())),
            fetch: Box::new(Contents {
                remote: cfg.exa.as_ref().map(|key| exa::Exa::new(http, key.clone())),
            }),
        })
    }
}

struct Contents {
    remote: Option<exa::Exa>,
}

impl FetchProvider for Contents {
    fn fetch<'a>(&'a self, req: &'a FetchRequest) -> BoxFuture<'a, Result<Document, String>> {
        Box::pin(async move {
            if req.options.highlights_for.is_some() && self.remote.is_none() {
                return Err(
                    "Highlights unavailable. Omit highlights_for to read the full page".into(),
                );
            }
            let url = direct::Url::parse(&req.url)?;
            let address = direct::resolve_guarded(&url).await?;
            if let Some(remote) = &self.remote {
                match remote.contents(req).await {
                    Ok(text) => {
                        return Ok(Document::new(text, false).with_source(
                            if req.options.highlights_for.is_some() {
                                "Exa highlights"
                            } else {
                                "Exa contents"
                            },
                        ));
                    }
                    Err(err) if req.options.highlights_for.is_some() => return Err(err),
                    Err(_) => {}
                }
            }
            let document = direct::fetch(url, address).await?;
            Ok(document.with_source(if self.remote.is_some() {
                "direct HTTP (contents provider unavailable)"
            } else {
                "direct HTTP"
            }))
        })
    }
}
