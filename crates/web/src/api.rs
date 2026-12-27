use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tool {
    Search,
    Fetch,
}

const SEARCH: &str = "web_search";
const FETCH: &str = "web_fetch";

impl Tool {
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            SEARCH => Some(Self::Search),
            FETCH => Some(Self::Fetch),
            _ => None,
        }
    }

    pub fn kind(self) -> &'static str {
        match self {
            Self::Search => "search",
            Self::Fetch => "fetch",
        }
    }

    pub fn preview(self, args: &Value) -> String {
        let field = match self {
            Self::Search => "query",
            Self::Fetch => "url",
        };
        let arg = args.get(field).and_then(Value::as_str).unwrap_or_default();
        format!("{} {}", self.kind(), crate::clip_chars(arg, 512))
    }
}

pub fn definitions() -> [Value; 2] {
    [
        json!({"type":"function","function":{
            "name":SEARCH,
            "description":"Find public web pages by query. Returns ranked URLs and snippets. Use web_fetch to read a URL.",
            "parameters":{"type":"object","properties":{
                "query":{"type":"string","minLength":1},
                "limit":{"type":"integer","minimum":1,"maximum":15,"default":7},
                "site":{"type":"string","description":"Host only, e.g. docs.rs. Omit site: operators from query when using this filter."},
                "exclude_domains":{"type":"array","maxItems":10,"items":{"type":"string"},"description":"Hosts to exclude"},
                "published_after":{"type":"string","description":"only pages published after this date, YYYY-MM-DD"},
                "snippet_max_length":{"type":"integer","minimum":180,"maximum":4500,"default":1800}
            },"required":["query"],"additionalProperties":false}}}),
        json!({"type":"function","function":{
            "name":FETCH,
            "description":"Read a public HTTP(S) URL. To continue, reuse the URL and options with the returned start_char.",
            "parameters":{"type":"object","properties":{
                "url":{"type":"string","minLength":1},
                "max_chars":{"type":"integer","minimum":4000,"maximum":75000,"default":48000},
                "start_char":{"type":"integer","minimum":1,"maximum":200000,"default":1,"description":"First character, counted from 1"},
                "highlights_for":{"type":"string","description":"Optional question to fetch only relevant passages when supported"}
            },"required":["url"],"additionalProperties":false}}}),
    ]
}

#[derive(Debug)]
pub struct Output {
    pub summary: String,
    pub content: String,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Cancelled,
    Failed(String),
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct SearchOptions {
    pub site: Option<String>,
    pub exclude_domains: Vec<String>,
    pub published_after: Option<String>,
    #[serde(deserialize_with = "optional_number")]
    pub snippet_max_length: Option<usize>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SearchRequest {
    pub query: String,
    #[serde(default, deserialize_with = "optional_number")]
    pub limit: Option<usize>,
    #[serde(flatten)]
    pub options: SearchOptions,
}

pub(crate) fn valid_host(host: &str) -> bool {
    let host = host.trim();
    host.len() <= 253
        && host.contains('.')
        && host.split('.').all(|label| {
            let bytes = label.as_bytes();
            label.len() <= 63
                && bytes.first().is_some_and(u8::is_ascii_alphanumeric)
                && bytes.last().is_some_and(u8::is_ascii_alphanumeric)
                && bytes
                    .iter()
                    .all(|b| b.is_ascii_alphanumeric() || *b == b'-')
        })
}

fn valid_date(value: &str) -> bool {
    let value = value.trim();
    if value.len() != 10
        || !value.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 4 | 7) {
                b == b'-'
            } else {
                b.is_ascii_digit()
            }
        })
    {
        return false;
    }
    let Ok(year) = value[..4].parse::<u32>() else {
        return false;
    };
    let days = match &value[5..7] {
        "01" | "03" | "05" | "07" | "08" | "10" | "12" => 31,
        "04" | "06" | "09" | "11" => 30,
        "02" if year.is_multiple_of(400)
            || (year.is_multiple_of(4) && !year.is_multiple_of(100)) =>
        {
            29
        }
        "02" => 28,
        _ => return false,
    };
    year > 0
        && value[8..]
            .parse::<u32>()
            .is_ok_and(|day| (1..=days).contains(&day))
}

impl SearchRequest {
    pub fn validate(&self) -> Result<(), String> {
        if self.query.is_empty() || self.query.len() > 8192 {
            return Err("query must contain 1 to 8192 bytes".into());
        }
        let opts = &self.options;
        if self.limit.is_some_and(|n| !(1..=15).contains(&n)) {
            return Err("limit must be 1 to 15".into());
        }
        if opts
            .snippet_max_length
            .is_some_and(|n| !(180..=4500).contains(&n))
        {
            return Err("snippet_max_length must be 180 to 4500".into());
        }
        if opts.site.as_deref().is_some_and(|v| !valid_host(v)) {
            return Err("site must be a host such as docs.rs".into());
        }
        if opts.exclude_domains.len() > 10 || opts.exclude_domains.iter().any(|d| !valid_host(d)) {
            return Err("exclude_domains accepts up to 10 hosts without schemes or paths".into());
        }
        if opts
            .published_after
            .as_deref()
            .is_some_and(|v| !valid_date(v))
        {
            return Err("published_after must be a valid YYYY-MM-DD date".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub(crate) struct FetchOptions {
    #[serde(deserialize_with = "number")]
    pub max_chars: usize,
    #[serde(deserialize_with = "number")]
    pub start_char: usize,
    pub highlights_for: Option<String>,
}

impl Default for FetchOptions {
    fn default() -> Self {
        Self {
            max_chars: 48_000,
            start_char: 1,
            highlights_for: None,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FetchRequest {
    pub url: String,
    #[serde(flatten)]
    pub options: FetchOptions,
}

fn number<'de, D: serde::Deserializer<'de>>(d: D) -> Result<usize, D::Error> {
    optional_number(d)?.ok_or_else(|| serde::de::Error::custom("expected an unsigned integer"))
}

fn optional_number<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<usize>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Number {
        Integer(usize),
        Text(String),
    }
    match Option::<Number>::deserialize(d)? {
        None => Ok(None),
        Some(Number::Integer(n)) => Ok(Some(n)),
        Some(Number::Text(s)) => s.parse().map(Some).map_err(serde::de::Error::custom),
    }
}
