use crate::{
    Output,
    api::{FetchOptions, FetchRequest},
    char_boundary, take_chars,
};
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const FETCH_TEXT_CHARS: usize = 200_000;
const FETCH_MAX_MIN: usize = 4_000;
const FETCH_MAX_CEIL: usize = 75_000;
const FETCH_START_CEIL: usize = 200_000;
const SNAPSHOTS: usize = 8;
const TTL: Duration = Duration::from_secs(300);

pub(crate) struct Document {
    text: String,
    source: &'static str,
    truncated: bool,
    capped: bool,
}

impl Document {
    pub fn new(mut text: String, capped: bool) -> Self {
        let end = char_boundary(&text, FETCH_TEXT_CHARS);
        let truncated = end < text.len();
        text.truncate(end);
        text.shrink_to_fit();
        Self {
            text,
            truncated,
            capped,
            source: "page",
        }
    }

    pub fn with_source(mut self, source: &'static str) -> Self {
        self.source = source;
        self
    }

    pub fn output(&self, req: &FetchRequest, limit: usize) -> Result<Output, String> {
        let head = format!("url: {}\nsource: {}\n\n", req.url, self.source);
        let budget = limit.saturating_sub(head.len() + 256);
        let mut page = paginate(&self.text, &req.options, self.truncated, self.capped);
        if page.text.len() > budget {
            let at = page.text.floor_char_boundary(budget);
            if at == 0 {
                return Err("web page header exceeds the output budget".into());
            }
            page.text.truncate(at);
            page.has_more = true;
        }
        let count = page.text.chars().count();
        let end = page.start_char - 1 + count;
        let qualifier = if page.truncated || page.capped {
            "at least "
        } else {
            ""
        };
        let footer = if count == 0 {
            format!(
                "start_char {} is past the available {} characters",
                page.start_char, page.total_chars
            )
        } else if page.has_more {
            format!(
                "showing characters {}-{end} of {qualifier}{}. Continue with web_fetch start_char={}",
                page.start_char,
                page.total_chars,
                end + 1
            )
        } else if page.truncated || page.capped {
            format!(
                "showing characters {}-{end}. Capture limit reached. The document may continue",
                page.start_char
            )
        } else {
            format!(
                "showing characters {}-{end} of {}. End of document",
                page.start_char, page.total_chars
            )
        };
        let content = format!("{head}{}\n\n[{footer}]", page.text);
        if content.len() > limit {
            return Err("web response exceeds the output budget".into());
        }
        Ok(Output {
            summary: format!(
                "fetched {} ({count} of {qualifier}{} chars)",
                crate::clip_chars(&req.url, 256),
                page.total_chars
            ),
            content,
        })
    }
}

struct Snapshot {
    scope: u64,
    url: String,
    highlights_for: Option<String>,
    created: Instant,
    document: Arc<Document>,
}

impl Snapshot {
    fn matches(&self, scope: u64, req: &FetchRequest) -> bool {
        self.scope == scope
            && self.url == req.url
            && self.highlights_for == req.options.highlights_for
    }
}

#[derive(Default)]
pub(crate) struct Cache(VecDeque<Snapshot>);

impl Cache {
    pub fn lookup(&mut self, scope: u64, req: &FetchRequest) -> Option<Arc<Document>> {
        self.0.retain(|entry| entry.created.elapsed() < TTL);
        self.0
            .iter()
            .find(|entry| entry.matches(scope, req))
            .map(|entry| entry.document.clone())
    }
    pub fn remember(&mut self, scope: u64, req: &FetchRequest, document: Arc<Document>) {
        self.0.retain(|entry| !entry.matches(scope, req));
        if self.0.len() >= SNAPSHOTS {
            self.0.pop_front();
        }
        self.0.push_back(Snapshot {
            scope,
            url: req.url.clone(),
            highlights_for: req.options.highlights_for.clone(),
            created: Instant::now(),
            document,
        });
    }
    pub fn forget(&mut self, scope: u64) {
        self.0.retain(|entry| entry.scope != scope);
    }
}

#[derive(Debug, Clone)]
struct Fetched {
    pub text: String,
    pub total_chars: usize,
    pub start_char: usize,
    pub has_more: bool,
    pub truncated: bool,
    pub capped: bool,
}
impl FetchOptions {
    pub(crate) fn validate(&mut self) -> Result<(), String> {
        if !(FETCH_MAX_MIN..=FETCH_MAX_CEIL).contains(&self.max_chars) {
            return Err(format!(
                "max_chars must be {FETCH_MAX_MIN} to {FETCH_MAX_CEIL}"
            ));
        }
        if !(1..=FETCH_START_CEIL).contains(&self.start_char) {
            return Err(format!("start_char must be 1 to {FETCH_START_CEIL}"));
        }
        if let Some(q) = &mut self.highlights_for {
            *q = q.trim().to_owned();
        }
        Ok(())
    }
}

fn paginate(text: &str, opts: &FetchOptions, truncated: bool, capped: bool) -> Fetched {
    let total_chars = text.chars().count();
    let start_char = opts.start_char.max(1);
    let from = start_char - 1;
    let page = if from >= total_chars {
        String::new()
    } else {
        let offset = char_boundary(text, from);
        take_chars(&text[offset..], opts.max_chars).to_owned()
    };
    Fetched {
        text: page,
        total_chars,
        start_char,
        has_more: from.saturating_add(opts.max_chars) < total_chars,
        truncated,
        capped,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_page_that_stops_short_is_not_called_truncated() {
        let exact = "y".repeat(FETCH_TEXT_CHARS);
        let page = paginate(&exact, &FetchOptions::default(), false, false);
        assert!(!page.truncated && !page.capped);
        let page = paginate(&exact, &FetchOptions::default(), true, false);
        assert!(page.truncated && !page.capped);
        let page = paginate(&exact, &FetchOptions::default(), false, true);
        assert!(!page.truncated && page.capped);
    }

    #[test]
    fn fetch_slices_from_start_char_and_reports_has_more() {
        let page = paginate(
            "abcdefghij",
            &FetchOptions {
                max_chars: 4,
                start_char: 1,
                ..FetchOptions::default()
            },
            false,
            false,
        );
        assert_eq!(page.text, "abcd");
        assert_eq!(page.total_chars, 10);
        assert_eq!(page.start_char, 1);
        assert!(page.has_more);

        let page = paginate(
            "abcdefghij",
            &FetchOptions {
                max_chars: 4,
                start_char: 3,
                ..FetchOptions::default()
            },
            false,
            false,
        );
        assert_eq!(page.text, "cdef");
        assert_eq!(page.start_char, 3);
        assert!(page.has_more);

        let page = paginate(
            "abcdefghij",
            &FetchOptions {
                max_chars: 5,
                start_char: 8,
                ..FetchOptions::default()
            },
            false,
            false,
        );
        assert_eq!(page.text, "hij");
        assert!(!page.has_more);

        let page = paginate(
            "résumé",
            &FetchOptions {
                max_chars: 2,
                start_char: 3,
                ..FetchOptions::default()
            },
            false,
            false,
        );
        assert_eq!(page.text, "su");
        assert_eq!(page.total_chars, 6);
        assert!(page.has_more);
    }

    #[test]
    fn a_start_beyond_the_end_yields_an_empty_page() {
        let page = paginate(
            "abcdefghij",
            &FetchOptions {
                max_chars: 4,
                start_char: 50,
                ..FetchOptions::default()
            },
            false,
            false,
        );
        assert!(page.text.is_empty());
        assert_eq!(page.total_chars, 10);
        assert_eq!(page.start_char, 50);
        assert!(!page.has_more);

        let page = paginate(
            "abcdefghij",
            &FetchOptions {
                max_chars: 4_000,
                start_char: 11,
                ..FetchOptions::default()
            },
            false,
            false,
        );
        assert!(page.text.is_empty());
        assert!(!page.has_more);
    }

    #[test]
    fn fetch_options_reject_wrong_cursors_instead_of_reading_a_different_page() {
        let defaults = FetchOptions::default();
        assert_eq!(defaults.max_chars, 48_000);
        assert_eq!(defaults.start_char, 1);
        for (start_char, max_chars) in [(0, 4000), (200001, 4000), (1, 3999), (1, 75001)] {
            let mut opts = FetchOptions {
                start_char,
                max_chars,
                ..Default::default()
            };
            assert!(opts.validate().is_err());
        }
        let mut opts = FetchOptions {
            highlights_for: Some("  test ".to_owned()),
            ..defaults
        };
        opts.validate().unwrap();
        assert_eq!(opts.highlights_for.as_deref(), Some("test"));
    }
}
