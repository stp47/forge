use std::fmt;

use crate::config::ModelConfig;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
mod sse;
mod transport;
pub use transport::LlmClient;

pub const MAX_EVENT_BYTES: usize = 4 * 1024 * 1024;
pub const IMAGE_WEIGHT: usize = 4_800;
const REPLY_BYTES: usize = crate::store::MAX_STAGED_BYTES / 2;
const MAX_BATCH_CALLS: u32 = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImagePart {
    pub mime: String,
    pub base64: String,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Origin {
    #[default]
    Conversation,
    Nudge,
    Images,
    Project,
    Environment,
    Digest,
}

impl Origin {
    fn ordinary(&self) -> bool {
        *self == Self::Conversation
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    #[serde(default, skip_serializing_if = "Origin::ordinary")]
    pub origin: Origin,
    pub role: Role,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImagePart>,
}

impl Message {
    #[must_use]
    pub fn system(text: impl Into<String>) -> Self {
        Self::plain(Role::System, text)
    }

    #[must_use]
    pub fn user(text: impl Into<String>) -> Self {
        Self::plain(Role::User, text)
    }

    #[must_use]
    pub fn assistant(text: impl Into<String>) -> Self {
        Self::plain(Role::Assistant, text)
    }

    #[must_use]
    pub fn plain(role: Role, text: impl Into<String>) -> Self {
        Self {
            role,
            content: Some(text.into()),
            tool_calls: Vec::new(),
            tool_call_id: None,
            origin: Default::default(),
            images: Vec::new(),
        }
    }

    #[must_use]
    pub fn tool_result(id: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            role: Role::Tool,
            content: Some(text.into()),
            tool_calls: Vec::new(),
            tool_call_id: Some(id.into()),
            origin: Default::default(),
            images: Vec::new(),
        }
    }

    #[must_use]
    pub fn marked(mut self, origin: Origin) -> Self {
        self.origin = origin;
        self
    }

    #[must_use]
    pub fn with_images(mut self, images: Vec<ImagePart>) -> Self {
        self.images = images;
        self
    }

    pub(crate) fn wire(&self) -> impl Serialize + '_ {
        #[derive(Serialize)]
        struct Wire<'a> {
            content: Content<'a>,
            role: Role,
            #[serde(skip_serializing_if = "Option::is_none")]
            tool_call_id: Option<&'a str>,
            #[serde(skip_serializing_if = "Vec::is_empty")]
            tool_calls: Vec<Call<'a>>,
        }

        #[derive(Serialize)]
        struct Call<'a> {
            function: Function<'a>,
            id: &'a str,
            r#type: &'static str,
        }

        #[derive(Serialize)]
        struct Function<'a> {
            arguments: &'a str,
            name: &'a str,
        }

        #[derive(Serialize)]
        #[serde(untagged)]
        enum Content<'a> {
            Text(Option<&'a str>),
            Parts(Vec<Part<'a>>),
        }

        #[derive(Serialize)]
        #[serde(untagged)]
        enum Part<'a> {
            Text {
                text: &'a str,
                r#type: &'static str,
            },
            Image {
                image_url: ImageUrl<'a>,
                r#type: &'static str,
            },
        }

        #[derive(Serialize)]
        struct ImageUrl<'a> {
            #[serde(serialize_with = "data_url")]
            url: &'a ImagePart,
        }

        fn data_url<S: serde::Serializer>(part: &ImagePart, s: S) -> Result<S::Ok, S::Error> {
            s.collect_str(&format_args!("data:{};base64,{}", part.mime, part.base64))
        }

        let content = if self.role == Role::User && !self.images.is_empty() {
            let mut parts = Vec::with_capacity(self.images.len() + 1);
            if let Some(text) = self.content.as_deref().filter(|s| !s.is_empty()) {
                parts.push(Part::Text {
                    text,
                    r#type: "text",
                });
            }
            parts.extend(self.images.iter().map(|url| Part::Image {
                image_url: ImageUrl { url },
                r#type: "image_url",
            }));
            Content::Parts(parts)
        } else {
            Content::Text(self.content.as_deref())
        };
        Wire {
            content,
            role: self.role,
            tool_call_id: self.tool_call_id.as_deref(),
            tool_calls: self
                .tool_calls
                .iter()
                .map(|c| Call {
                    function: Function {
                        arguments: &c.arguments,
                        name: &c.name,
                    },
                    id: &c.id,
                    r#type: "function",
                })
                .collect(),
        }
    }

    #[cfg(test)]
    fn to_wire(&self) -> Value {
        serde_json::to_value(self.wire()).expect("wire messages contain only JSON data")
    }

    #[must_use]
    pub fn text_len(&self) -> usize {
        self.content.as_ref().map_or(0, String::len)
            + self
                .tool_calls
                .iter()
                .map(|c| c.arguments.len() + c.name.len())
                .sum::<usize>()
            + self.images.len() * IMAGE_WEIGHT
    }
}

#[derive(Debug, Clone, Default, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    #[serde(default)]
    pub cached_tokens: Option<u32>,
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
}

impl Usage {
    pub(crate) fn update(slot: &mut Option<Self>, mut next: Self) {
        if let Some(old) = *slot {
            if next.prompt_tokens == 0 {
                next.prompt_tokens = old.prompt_tokens;
            }
            if next.prompt_tokens == old.prompt_tokens && next.cached_tokens.is_none() {
                next.cached_tokens = old.cached_tokens;
            }
            if next.completion_tokens == 0 {
                next.completion_tokens = old.completion_tokens;
            }
        }
        *slot = Some(next);
    }
}

#[derive(Debug)]
pub enum StreamEvent {
    Text(String),
    Thinking(String),
    ToolDelta {
        index: u32,
        id: Option<String>,
        name: Option<String>,
        args: String,
    },
    Usage(Usage),
    Refusal,
    Finish(String),
}

#[derive(Debug)]
pub enum LlmError {
    Status {
        code: u16,
        body: String,
    },
    Network(String),
    Interrupted {
        reason: String,
        delay: std::time::Duration,
    },
    Provider(String),
    Protocol(String),
    Cancelled,
}

fn charge_reply(remaining: &mut usize, event: &StreamEvent) -> bool {
    let size = match event {
        StreamEvent::ToolDelta {
            index,
            id,
            name,
            args,
        } => {
            if *index >= MAX_BATCH_CALLS
                || id.as_ref().is_some_and(|s| s.len() > 1024)
                || name.as_ref().is_some_and(|s| s.len() > 256)
            {
                return false;
            }
            id.as_ref().map_or(0, String::len) + name.as_ref().map_or(0, String::len) + args.len()
        }
        StreamEvent::Text(text) => text.len(),
        _ => return true,
    };
    if size > *remaining {
        return false;
    }
    *remaining -= size;
    true
}

impl fmt::Display for LlmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Status { code, body } => write!(f, "model endpoint returned {code}: {body}"),
            Self::Provider(m) => write!(f, "model endpoint error: {m}"),
            Self::Network(m) => write!(f, "model endpoint unavailable: {m}"),
            Self::Interrupted { reason, .. } => write!(f, "model stream interrupted: {reason}"),
            Self::Protocol(m) => write!(f, "unexpected model stream: {m}"),
            Self::Cancelled => write!(f, "cancelled"),
        }
    }
}

impl std::error::Error for LlmError {}

struct Boundary {
    offset: usize,
    estimate: usize,
}

pub(crate) struct Prompt {
    bytes: Vec<u8>,
    start: usize,
    ends: Vec<Boundary>,
    window: u32,
    selection: u64,
    hash: u64,
    header_hash: u64,
    prefix_match: Option<bool>,
    fixed: usize,
    images: usize,
    estimate: usize,
    prior: Option<forge_protocol::UsageTotals>,
}

fn fingerprint(seed: u64, bytes: &[u8]) -> u64 {
    bytes
        .iter()
        .fold(seed, |h, b| (h ^ u64::from(*b)).wrapping_mul(0x100000001b3))
}

impl Prompt {
    pub fn new(
        cfg: &ModelConfig,
        system: String,
        tools: Vec<Value>,
        key: &str,
        prior: Option<forge_protocol::UsageTotals>,
    ) -> Result<Self, String> {
        let mut header = json!({
            "model": cfg.model,
            "stream": true,
            "stream_options": {"include_usage": true},
            "temperature": cfg.temperature,
        });
        if let Some(limit) = cfg.budget().output_limit {
            header["max_tokens"] = Value::from(limit);
        }
        if let Some(effort) = &cfg.reasoning_effort {
            header["reasoning_effort"] = Value::String(effort.clone());
        }
        if !tools.is_empty() {
            header["tools"] = Value::Array(tools);
            header["tool_choice"] = Value::String("auto".to_owned());
        }
        if cfg.supports_prompt_cache_key() {
            header["prompt_cache_key"] = Value::String(key.to_owned());
        }
        let mut bytes = serde_json::to_vec(&header).map_err(|e| e.to_string())?;
        bytes.pop();
        bytes.extend_from_slice(b",\"messages\":[");
        serde_json::to_writer(&mut bytes, &Message::system(system).wire())
            .map_err(|e| e.to_string())?;
        let fixed = forge_protocol::text_tokens(bytes.len()) + 32;
        let start = bytes.len();
        let endpoint = cfg.endpoint();
        let hash = fingerprint(fingerprint(0xcbf29ce484222325, endpoint.as_bytes()), &bytes);
        let prefix_match = prior.filter(|p| p.prefix_messages > 0).map(|_| false);
        Ok(Self {
            bytes,
            start,
            ends: Vec::new(),
            hash,
            header_hash: hash,
            prefix_match,
            fixed,
            images: 0,
            estimate: fixed,
            prior,
            window: cfg.context_limit,
            selection: cfg.selection_id(),
        })
    }

    pub fn reset(&mut self) {
        self.bytes.truncate(self.start);
        if self.bytes.capacity() > 4 * 1024 * 1024 {
            self.bytes.shrink_to(1024 * 1024);
        }
        self.hash = self.header_hash;
        self.prefix_match = self.prefix_match.map(|_| false);
        self.ends.clear();
        self.images = 0;
        self.estimate = self.fixed;
        self.prior = None;
    }

    pub fn extend_fitting(&mut self, history: &[Message], limit: usize) -> Result<bool, String> {
        let start = self.ends.len();
        let mut room = limit.saturating_sub(self.images);
        for (i, message) in history.iter().enumerate().skip(start) {
            let bytes = super::memory::image_bytes(message);
            if bytes > room {
                let end = super::memory::group_start(history, i + 1);
                self.extend(&history[..end])?;
                return Ok(false);
            }
            room -= bytes;
        }
        self.extend(history)?;
        Ok(true)
    }

    pub fn extend(&mut self, history: &[Message]) -> Result<(), String> {
        for message in history
            .get(self.ends.len()..)
            .ok_or("model window changed without reset")?
        {
            let from = self.bytes.len();
            self.bytes.push(b',');
            serde_json::to_writer(&mut self.bytes, &message.wire()).map_err(|e| e.to_string())?;
            self.hash = fingerprint(self.hash, &self.bytes[from..]);
            self.estimate += super::memory::tokens(message);
            self.ends.push(Boundary {
                offset: self.bytes.len(),
                estimate: self.estimate,
            });
            self.images += super::memory::image_bytes(message);
            if let Some(prior) = self.prior
                && prior.prefix_messages == self.ends.len() as u64
            {
                if prior.prefix_hash == self.hash {
                    self.prefix_match = Some(true);
                    self.calibrate(
                        prior
                            .last_main_input
                            .or_else(|| u32::try_from(prior.last_estimate).ok()),
                    );
                }
                self.prior = None;
            }
        }
        Ok(())
    }

    pub fn observe(&mut self, measured: Option<u32>) {
        self.calibrate(measured);
        self.prefix_match = Some(true);
        self.prior = None;
    }

    fn calibrate(&mut self, measured: Option<u32>) {
        if let Some(n) = measured.filter(|&n| n > 0) {
            self.estimate = n as usize;
            if let Some(last) = self.ends.last_mut() {
                last.estimate = self.estimate;
            }
        }
    }

    pub fn estimated_with_tail(&self, history: &[Message]) -> usize {
        self.estimate
            + history[self.ends.len()..]
                .iter()
                .map(super::memory::tokens)
                .sum::<usize>()
    }

    pub fn estimate(&self) -> usize {
        self.estimate
    }
    pub fn fixed(&self) -> usize {
        self.fixed
    }

    pub fn record(&self, stats: &mut forge_protocol::UsageTotals) {
        if let Some(same) = self.prefix_match {
            stats.prefix_comparisons = stats.prefix_comparisons.saturating_add(1);
            if same {
                stats.prefix_matches = stats.prefix_matches.saturating_add(1);
            }
        }
        stats.last_window = self.window;
        stats.last_selection = self.selection;
        stats.prefix_messages = self.ends.len() as u64;
        stats.prefix_hash = self.hash;
        stats.last_fixed_estimate = self.fixed as u64;
        stats.last_estimate = self.estimate as u64;
    }

    pub fn handoff(
        &self,
        history: &[Message],
        end: usize,
        room: usize,
    ) -> Result<bytes::Bytes, String> {
        let cost = |n: usize| {
            if n == 0 {
                0
            } else {
                self.ends[n - 1].estimate.saturating_sub(self.fixed)
            }
        };
        if end <= self.ends.len() && cost(end) <= room {
            return self.summary_body(end, None);
        }
        let target = room.saturating_sub((room / 8).clamp(256, 8_192));
        let mut exact = end;
        while exact > self.ends.len() || cost(exact) > target {
            exact = super::memory::group_start(history, exact);
        }
        let left = room.saturating_sub(cost(exact));
        let excerpts = super::memory::summary_excerpts(&history[exact..end], left.min(64_000) * 2);
        self.summary_body(exact, Some(&excerpts))
    }

    fn summary_body(&self, end: usize, excerpts: Option<&str>) -> Result<bytes::Bytes, String> {
        let until = if end == 0 {
            self.start
        } else {
            self.ends
                .get(end - 1)
                .ok_or("missing summary prefix")?
                .offset
        };
        let mut buf = Vec::with_capacity(until + excerpts.map_or(0, str::len) + 1536);
        buf.extend_from_slice(&self.bytes[..until]);
        for text in excerpts
            .into_iter()
            .chain(std::iter::once(super::prompt::COMPACT))
        {
            buf.push(b',');
            serde_json::to_writer(&mut buf, &json!({"role":"user", "content":text}))
                .map_err(|e| e.to_string())?;
        }
        buf.extend_from_slice(b"]}");
        Ok(buf.into())
    }

    pub fn has_comparison(&self) -> bool {
        self.prefix_match.is_some()
    }

    pub fn invalidate_comparison(&mut self) {
        self.prefix_match = Some(false);
        self.prior = None;
    }

    #[cfg(test)]
    pub fn body(&self) -> bytes::Bytes {
        let mut buf = Vec::with_capacity(self.bytes.len() + 2);
        buf.extend_from_slice(&self.bytes);
        buf.extend_from_slice(b"]}");
        buf.into()
    }
}

#[allow(deprecated)]
pub fn install_crypto_provider() {
    use std::sync::OnceLock;
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

fn provider_error(error: &Value) -> LlmError {
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .or_else(|| error.as_str())
        .or_else(|| error.get("code").and_then(Value::as_str))
        .unwrap_or("unknown provider error");
    LlmError::Provider(clip(message, 2000))
}

fn event_error(data: &str) -> LlmError {
    match serde_json::from_str::<Value>(data) {
        Ok(value) => provider_error(value.get("error").unwrap_or(&value)),
        Err(_) if !data.is_empty() => LlmError::Provider(clip(data, 2000)),
        Err(_) => LlmError::Provider("empty error event".into()),
    }
}

fn handle_payload(
    data: &str,
    document: bool,
    sink: &mut dyn FnMut(StreamEvent),
) -> Result<(), LlmError> {
    let mut value: Value = serde_json::from_str(data)
        .map_err(|e| LlmError::Protocol(format!("bad JSON from model: {e}")))?;
    if let Some(err) = value.get("error").filter(|v| !v.is_null()) {
        return Err(provider_error(err));
    }
    if value.get("type").and_then(Value::as_str) == Some("error") {
        return Err(provider_error(&value));
    }
    if !value.is_object() {
        return Err(LlmError::Protocol(
            "expected a Chat Completions object".into(),
        ));
    }
    if let Some(usage) = value.get("usage").filter(|u| !u.is_null()) {
        if !usage.is_object() {
            return Err(LlmError::Protocol("invalid usage".into()));
        }
        sink(StreamEvent::Usage(parse_usage(usage)));
    }
    let usage_only = !document && value.get("usage").is_some();
    let choices = match value.get_mut("choices") {
        Some(Value::Array(choices)) => choices,
        None if usage_only => return Ok(()),
        _ => {
            return Err(LlmError::Protocol(
                "expected Chat Completions choices".into(),
            ));
        }
    };
    let single = choices.len() == 1;
    let Some(choice) = choices.first_mut() else {
        return if document {
            Err(LlmError::Protocol("empty JSON response choices".into()))
        } else {
            Ok(())
        };
    };
    if !choice.is_object() {
        return Err(LlmError::Protocol("expected choice object".into()));
    }
    if !single || choice.get("index").is_some_and(|v| v.as_u64() != Some(0)) {
        return Err(LlmError::Protocol(
            "expected one response choice at index zero".into(),
        ));
    }
    let finish = match choice.get_mut("finish_reason") {
        None | Some(Value::Null) if !document => None,
        Some(Value::String(reason)) if !reason.is_empty() && reason.len() <= 128 => {
            Some(std::mem::take(reason))
        }
        _ => {
            return Err(LlmError::Protocol(
                "invalid or missing finish_reason".into(),
            ));
        }
    };
    if choice
        .get(if document { "delta" } else { "message" })
        .is_some_and(|v| !v.is_null())
    {
        return Err(LlmError::Protocol(
            "mixed streaming and non-streaming response fields".into(),
        ));
    }
    let field = if document { "message" } else { "delta" };
    if let Some(delta) = choice.get_mut(field).filter(|v| !v.is_null()) {
        if delta
            .get("role")
            .is_some_and(|v| !v.is_null() && v.as_str() != Some("assistant"))
        {
            return Err(LlmError::Protocol("unexpected response role".into()));
        }
        if !delta.is_object() {
            return Err(LlmError::Protocol("invalid message or content".into()));
        }
        let content = match delta.get_mut("content") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(std::mem::take(s)),
            _ => return Err(LlmError::Protocol("invalid message or content".into())),
        };
        if let Some(refusal) = delta
            .get_mut("refusal")
            .filter(|v| !v.is_null() && v.as_str() != Some(""))
        {
            sink(StreamEvent::Refusal);
            if let Value::String(text) = refusal {
                sink(StreamEvent::Text(std::mem::take(text)));
            }
        }
        if delta.get("function_call").is_some_and(|v| !v.is_null()) {
            return Err(LlmError::Protocol(
                "legacy function_call deltas are unsupported".into(),
            ));
        }
        if let Some(text) = content.filter(|s| !s.is_empty()) {
            sink(StreamEvent::Text(text));
        }
        let thinking = ["reasoning_content", "reasoning"]
            .into_iter()
            .find_map(|k| match delta.get_mut(k)? {
                Value::String(text) if !text.is_empty() => Some(std::mem::take(text)),
                _ => None,
            });
        if let Some(text) = thinking {
            sink(StreamEvent::Thinking(text));
        }
        if let Some(calls) = delta.get_mut("tool_calls").filter(|v| !v.is_null()) {
            let calls = calls
                .as_array_mut()
                .ok_or_else(|| LlmError::Protocol("expected a tool array".into()))?;
            if calls.len() > MAX_BATCH_CALLS as usize {
                return Err(LlmError::Protocol("too many tool calls".into()));
            }
            for (position, call) in calls.iter_mut().enumerate() {
                let index = match call.get("index") {
                    None if document => position as u32,
                    Some(index) => index
                        .as_u64()
                        .and_then(|n| u32::try_from(n).ok())
                        .ok_or_else(|| LlmError::Protocol("invalid tool index".into()))?,
                    None => return Err(LlmError::Protocol("missing tool index".into())),
                };
                if document && index as usize != position {
                    return Err(LlmError::Protocol("invalid JSON tool order".into()));
                }
                if call
                    .get("type")
                    .is_some_and(|v| !v.is_null() && v.as_str() != Some("function"))
                {
                    return Err(LlmError::Protocol("unsupported tool call type".into()));
                }
                let field = |v: Option<&mut Value>| match v {
                    None | Some(Value::Null) => Ok(None),
                    Some(Value::String(s)) => Ok(Some(std::mem::take(s))),
                    _ => Err(LlmError::Protocol("invalid tool delta field".into())),
                };
                let id = field(call.get_mut("id"))?.filter(|s| !s.is_empty());
                let (name, args) = match call.get_mut("function") {
                    None | Some(Value::Null) => (None, String::new()),
                    Some(Value::Object(function)) => (
                        field(function.get_mut("name"))?.filter(|s| !s.is_empty()),
                        field(function.get_mut("arguments"))?.unwrap_or_default(),
                    ),
                    _ => return Err(LlmError::Protocol("invalid tool function".into())),
                };
                sink(StreamEvent::ToolDelta {
                    index,
                    id,
                    name,
                    args,
                });
            }
        }
    } else if document || finish.is_none() {
        return Err(LlmError::Protocol(format!(
            "missing {field} in response choice"
        )));
    }
    if let Some(reason) = finish {
        sink(StreamEvent::Finish(reason));
    }
    Ok(())
}

fn parse_usage(usage: &Value) -> Usage {
    fn pick(v: &Value, keys: &[&str]) -> u32 {
        keys.iter()
            .find_map(|k| v.get(*k).and_then(Value::as_u64))
            .and_then(|n| u32::try_from(n).ok())
            .unwrap_or(0)
    }
    Usage {
        cached_tokens: [
            "/prompt_tokens_details/cached_tokens",
            "/input_tokens_details/cached_tokens",
            "/prompt_cache_hit_tokens",
            "/cached_tokens",
        ]
        .iter()
        .find_map(|path| {
            usage
                .pointer(path)?
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
        }),
        prompt_tokens: pick(usage, &["prompt_tokens", "input_tokens"]),
        completion_tokens: pick(usage, &["completion_tokens", "output_tokens"]),
    }
}

#[must_use]
pub fn clip(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let mut cut = max;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    let mut out = String::with_capacity(cut + 4);
    out.push_str(&text[..cut]);
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn handle_data(data: &str, sink: &mut dyn FnMut(StreamEvent)) -> Result<(), LlmError> {
        handle_payload(data, false, sink)
    }

    fn test_model() -> ModelConfig {
        ModelConfig {
            base_url: "https://model.example/v1".into(),
            api_key: String::new(),
            key_source: "test".into(),
            model: "test".into(),
            reasoning_effort: None,
            context_limit: 128_000,
            compact_at: None,
            allow_net: false,
            max_tokens: Some(1024),
            temperature: 0.0,
            timeout: Duration::from_secs(2),
        }
    }

    #[test]
    fn encoded_prefix_and_measured_size_survive_restart_only_on_an_exact_match() {
        let cfg = test_model();
        let build = |system: &str, prior| {
            Prompt::new(&cfg, system.into(), vec![json!({"a":"b"})], "key", prior).unwrap()
        };
        let mut history = vec![Message::user("task")];
        let mut p = build("system", None);
        p.extend(&history).unwrap();
        let mut stats = forge_protocol::UsageTotals {
            last_main_input: Some(4000),
            ..Default::default()
        };
        p.record(&mut stats);
        let first = p.body();
        let sent: Value = serde_json::from_slice(&first).unwrap();
        assert!(sent.get("prompt_cache_key").is_none());
        p.observe(Some(4000));
        history.push(Message::assistant("done"));
        p.extend(&history).unwrap();
        assert!(p.body().starts_with(&first[..first.len() - 2]));
        assert_eq!(
            p.estimate(),
            4000 + super::super::memory::tokens(&history[1])
        );
        let mut restored = build("system", Some(stats));
        restored.extend(&history).unwrap();
        assert_eq!(p.body(), restored.body());
        assert_eq!(restored.prefix_match, Some(true));
        assert_eq!(p.estimate(), restored.estimate());
        let mut changed = build("new system", Some(stats));
        changed.extend(&history).unwrap();
        assert!(changed.estimate() < 4000);
        assert_eq!(changed.prefix_match, Some(false));
        restored.reset();
        assert_eq!(restored.prefix_match, Some(false));
        let mut thinking = cfg.clone();
        thinking.reasoning_effort = Some("max".into());
        let mut updated = Prompt::new(
            &thinking,
            "system".into(),
            vec![json!({"a":"b"})],
            "key",
            Some(stats),
        )
        .unwrap();
        updated.extend(&history).unwrap();
        assert_eq!(updated.prefix_match, Some(false));
        assert!(updated.estimate() < 4000);

        let mut cached = cfg.clone();
        cached.base_url = "https://api.openai.com/v1".into();
        let prompt = Prompt::new(&cached, "system".into(), vec![], "key", None).unwrap();
        let sent: Value = serde_json::from_slice(&prompt.body()).unwrap();
        assert_eq!(sent["prompt_cache_key"], "key");
    }

    #[test]
    fn encoder_emits_chat_completions_messages() {
        let m = Message::user("hi");
        let wire = m.to_wire();
        assert_eq!(wire["role"], "user");
        assert_eq!(wire["content"], "hi");
        assert!(wire.get("tool_calls").is_none());

        let call = Message {
            role: Role::Assistant,
            content: None,
            tool_calls: vec![ToolCall {
                id: "c1".to_owned(),
                name: "read".to_owned(),
                arguments: "{\"path\":\"a\"}".to_owned(),
            }],
            tool_call_id: None,
            origin: Default::default(),
            images: Vec::new(),
        };
        let wire = call.to_wire();
        assert_eq!(wire["tool_calls"][0]["function"]["name"], "read");
        assert_eq!(wire["content"], Value::Null);

        let tool = Message::tool_result("c1", "ok").to_wire();
        assert_eq!(tool["role"], "tool");
        assert_eq!(tool["tool_call_id"], "c1");
    }

    #[test]
    fn borrowed_wire_preserves_canonical_json_and_escapes_payloads() {
        let mut call = Message::assistant("a\n\"b\"");
        call.tool_calls.push(ToolCall {
            id: "c".into(),
            name: "search".into(),
            arguments: r#"{"pattern":"λ"}"#.into(),
        });
        let image = Message::user("see").with_images(vec![ImagePart {
            mime: "image/png".into(),
            base64: "AQID".into(),
        }]);
        for (msg, expected) in [
            (
                call,
                json!({"role":"assistant","content":"a\n\"b\"","tool_calls":[{
                    "id":"c","type":"function","function":{"name":"search","arguments":r#"{"pattern":"λ"}"#}
                }]}),
            ),
            (
                image,
                json!({"role":"user","content":[{"type":"text","text":"see"},
                {"type":"image_url","image_url":{"url":"data:image/png;base64,AQID"}}]}),
            ),
            (
                Message::tool_result("c", "done"),
                json!({"role":"tool","content":"done","tool_call_id":"c"}),
            ),
        ] {
            assert_eq!(
                serde_json::to_vec(&msg.wire()).unwrap(),
                serde_json::to_vec(&expected).unwrap()
            );
        }
    }

    #[test]
    fn images_become_content_parts() {
        let m = Message::user("look").with_images(vec![ImagePart {
            mime: "image/png".to_owned(),
            base64: "AAAA".to_owned(),
        }]);
        let wire = m.to_wire();
        let parts = wire["content"].as_array().unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[1]["image_url"]["url"], "data:image/png;base64,AAAA");
    }

    #[test]
    fn retained_reply_budget_spans_events_without_charging_reasoning() {
        let mut left = 5;
        assert!(charge_reply(
            &mut left,
            &StreamEvent::Thinking("x".repeat(100))
        ));
        assert!(charge_reply(&mut left, &StreamEvent::Text("abc".into())));
        let delta = |index| StreamEvent::ToolDelta {
            index,
            id: None,
            name: None,
            args: "{}".into(),
        };
        assert!(!charge_reply(&mut left, &delta(MAX_BATCH_CALLS)));
        assert!(charge_reply(&mut left, &delta(0)));
        assert!(!charge_reply(&mut left, &delta(1)));
    }

    #[test]
    fn invalid_indices_and_non_string_arguments_are_protocol_errors() {
        for call in [
            json!({"index": -1}),
            json!({"index": 4294967296u64}),
            json!({"function":{"name":"search"}}),
            json!({"index":0,"function":{"arguments":{}}}),
        ] {
            let data = json!({"choices":[{"delta":{"tool_calls":[call]}}]});
            assert!(handle_data(&data.to_string(), &mut |_| {}).is_err());
        }
    }

    #[test]
    fn deltas_map_to_stream_events() {
        let mut events = Vec::new();
        let mut sink = |e| events.push(e);
        let data = r#"{"choices":[{"delta":{"content":"he","reasoning_content":"think","tool_calls":[{"index":0,"id":"c1","function":{"name":"f","arguments":"{}"}}]},"finish_reason":null}]}"#;
        handle_data(data, &mut sink).unwrap();
        assert!(matches!(events.as_slice(), [
            StreamEvent::Text(text),
            StreamEvent::Thinking(thinking),
            StreamEvent::ToolDelta { index: 0, id: Some(id), name: Some(name), args }
        ] if text == "he" && thinking == "think" && id == "c1" && name == "f" && args == "{}"));
    }

    #[test]
    fn document_preserves_optional_fields_and_finishes_after_the_payload() {
        let mut events = Vec::new();
        let data = r#"{"choices":[{"message":{"content":null,"reasoning_content":"","reasoning":"a\nb","tool_calls":[{"id":"first"},{"function":{"arguments":"{\"k\":1}"}}]},"finish_reason":"tool_calls"}]}"#;
        handle_payload(data, true, &mut |event| events.push(event)).unwrap();
        assert!(matches!(events.as_slice(), [
            StreamEvent::Thinking(reasoning),
            StreamEvent::ToolDelta { index: 0, id: Some(id), name: None, args: empty },
            StreamEvent::ToolDelta { index: 1, id: None, name: None, args },
            StreamEvent::Finish(reason)
        ] if reasoning == "a\nb" && id == "first" && empty.is_empty() && args == r#"{"k":1}"# && reason == "tool_calls"));
    }

    #[test]
    fn usage_is_parsed_from_stream_payloads() {
        let data = r#"{"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":5}}"#;
        let mut usage = Usage::default();
        let mut sink = |e| {
            if let StreamEvent::Usage(u) = e {
                usage = u;
            }
        };
        handle_data(data, &mut sink).unwrap();
        assert_eq!(usage.prompt_tokens, 10);
        assert_eq!(usage.completion_tokens, 5);
        assert_eq!(usage.cached_tokens, None);
        for (fields, expected) in [
            (json!({"prompt_tokens_details":{"cached_tokens":0}}), 0),
            (json!({"input_tokens_details":{"cached_tokens":4}}), 4),
            (json!({"prompt_cache_hit_tokens":7}), 7),
        ] {
            assert_eq!(parse_usage(&fields).cached_tokens, Some(expected));
        }
    }

    #[test]
    fn usage_merges_partial_snapshots_and_honors_explicit_zero_hits() {
        let mut usage = None;
        Usage::update(
            &mut usage,
            parse_usage(&json!({"prompt_tokens": 400, "cached_tokens": 300})),
        );
        for _ in 0..2 {
            Usage::update(&mut usage, parse_usage(&json!({"completion_tokens": 20})));
        }
        assert_eq!(
            usage.unwrap(),
            Usage {
                prompt_tokens: 400,
                completion_tokens: 20,
                cached_tokens: Some(300),
            }
        );
        Usage::update(
            &mut usage,
            parse_usage(&json!({"prompt_tokens": 400, "cached_tokens": 0})),
        );
        assert_eq!(usage.unwrap().cached_tokens, Some(0));
        Usage::update(&mut usage, parse_usage(&json!({"prompt_tokens": 450})));
        assert_eq!(usage.unwrap().cached_tokens, None);
    }

    #[test]
    fn errors_in_the_stream_are_surfaced() {
        let mut sink = |_| {};
        let err = handle_data(r#"{"error":{"message":"quota"}}"#, &mut sink).unwrap_err();
        assert!(err.to_string().contains("quota"));
    }

    #[test]
    fn handoff_reuses_the_encoded_prefix_without_mutating_the_live_request() {
        let cfg = ModelConfig {
            max_tokens: None,
            reasoning_effort: Some("max".into()),
            ..test_model()
        };
        let mut wire = Prompt::new(
            &cfg,
            "system".into(),
            vec![json!({"tool":"a"})],
            "key",
            None,
        )
        .unwrap();
        let mut history = vec![Message::user("task"), Message::assistant("evidence")];
        wire.extend(&history).unwrap();
        let prefix = wire.body();
        history.push(Message::user("exact tail"));
        wire.extend(&history).unwrap();
        let before = wire.body();
        let summary = wire.summary_body(2, None).unwrap();
        assert!(summary.starts_with(&prefix[..prefix.len() - 2]));
        let parsed: Value = serde_json::from_slice(&summary).unwrap();
        assert_eq!(parsed["reasoning_effort"], "max");
        assert!(parsed.get("max_tokens").is_none());
        assert_eq!(
            parsed["messages"][3]["content"],
            super::super::prompt::COMPACT
        );
        assert_eq!(before, wire.body());
        wire.reset();
        assert!(wire.summary_body(2, None).is_err());
    }

    #[test]
    fn cold_image_overflow_keeps_the_calibrated_prefix_before_the_whole_batch() {
        let cfg = test_model();
        let mut wire = Prompt::new(&cfg, "system".into(), vec![], "key", None).unwrap();
        let mut history = vec![Message::user("first"), Message::assistant("early evidence")];
        wire.extend(&history).unwrap();
        let prefix = wire.body();
        let mut stats = forge_protocol::UsageTotals::default();
        wire.record(&mut stats);
        stats.last_main_input = Some(789);
        let mut assistant = Message::assistant("review this");
        assistant.tool_calls.push(ToolCall {
            id: "c1".into(),
            name: "view_image".into(),
            arguments: "{}".into(),
        });
        history.push(assistant);
        history.push(Message::tool_result("c1", "done"));
        history.push(
            super::super::history::image_message(1).with_images(vec![ImagePart {
                mime: "image/png".into(),
                base64: "AQID".into(),
            }]),
        );
        let mut cold = Prompt::new(&cfg, "system".into(), vec![], "key", Some(stats)).unwrap();
        assert!(!cold.extend_fitting(&history, 3).unwrap());
        assert_eq!(cold.estimate(), 789);
        assert_eq!(cold.body(), prefix);
        let summary = cold.handoff(&history, history.len(), 2000).unwrap();
        assert!(summary.starts_with(&prefix[..prefix.len() - 2]));
        assert!(cold.extend_fitting(&history, 4).unwrap());
        assert_eq!(cold.ends.len(), history.len());
    }

    #[test]
    fn oversize_handoff_keeps_an_exact_prefix_and_never_splits_a_call() {
        let cfg = test_model();
        let mut wire = Prompt::new(&cfg, "system".into(), vec![], "key", None).unwrap();
        let mut history = vec![Message::user("first"), Message::assistant("early evidence")];
        wire.extend(&history).unwrap();
        let prefix = wire.body();
        let mut assistant = Message::assistant("review this");
        assistant.tool_calls.push(ToolCall {
            id: "c1".into(),
            name: "read".into(),
            arguments: "{}".into(),
        });
        history.push(assistant);
        history.push(Message::tool_result("c1", "late evidence".repeat(4000)));
        wire.extend(&history).unwrap();
        let before = wire.body();
        let summary = wire.handoff(&history, history.len(), 2000).unwrap();
        assert!(summary.starts_with(&prefix[..prefix.len() - 2]));
        let parsed: Value = serde_json::from_slice(&summary).unwrap();
        let rows = parsed["messages"].as_array().unwrap();
        assert!(
            rows.iter()
                .all(|row| row.get("tool_calls").is_none() && row["role"] != "tool")
        );
        assert!(
            rows[3]["content"]
                .as_str()
                .unwrap()
                .contains("late evidence")
        );
        assert_eq!(before, wire.body());
    }

    #[test]
    fn missing_usage_preserves_calibration_on_the_same_prefix_after_reload() {
        let cfg = test_model();
        let mut history = vec![Message::user("same")];
        let mut wire = Prompt::new(&cfg, "system".into(), vec![], "key", None).unwrap();
        wire.extend(&history).unwrap();
        wire.observe(Some(5012));
        history.push(Message::assistant("ok"));
        wire.extend(&history).unwrap();
        let mut stats = forge_protocol::UsageTotals::default();
        wire.record(&mut stats);
        wire.observe(None);
        let mut restored = Prompt::new(&cfg, "system".into(), vec![], "key", Some(stats)).unwrap();
        restored.extend(&history).unwrap();
        assert_eq!(wire.estimate(), restored.estimate());
        history[0] = Message::user("different");
        let mut changed = Prompt::new(&cfg, "system".into(), vec![], "key", Some(stats)).unwrap();
        changed.extend(&history).unwrap();
        assert!(changed.estimate() < 5012);
    }

    #[test]
    fn provider_default_has_a_reserve_but_no_wire_cap() {
        let model = ModelConfig {
            max_tokens: None,
            context_limit: 1_000_000,
            ..test_model()
        };
        assert_eq!(model.budget().input, 918_080);
        let wire = Prompt::new(&model, "test".into(), vec![], "k", None).unwrap();
        let body: Value = serde_json::from_slice(&wire.body()).unwrap();
        assert!(body.get("max_tokens").is_none());
        assert!(body.get("max_completion_tokens").is_none());
    }

    #[test]
    fn model_selection_does_not_change_configured_window_or_cap() {
        let mut cfg = ModelConfig {
            context_limit: 500_000,
            max_tokens: Some(100_000),
            ..test_model()
        };
        let budget = cfg.budget();
        cfg.select_model("custom").unwrap();
        assert_eq!(cfg.context_limit, 500_000);
        assert_eq!(cfg.budget(), budget);
        cfg.base_url = "https://other.example/v1".into();
        assert_eq!(cfg.budget(), budget);
    }

    #[test]
    fn endpoint_join_is_idempotent() {
        let cfg = ModelConfig {
            base_url: "https://x/v1".to_owned(),
            ..test_model()
        };
        assert_eq!(cfg.endpoint(), "https://x/v1/chat/completions");
        let cfg = ModelConfig {
            base_url: "https://x/v1/chat/completions".to_owned(),
            ..cfg
        };
        assert_eq!(cfg.endpoint(), "https://x/v1/chat/completions");
    }

    #[test]
    fn clipping_is_char_safe() {
        let s = "é".repeat(10);
        let clipped = clip(&s, 5);
        assert_eq!(clipped.chars().count(), 3);
        assert_eq!(clip("abc", 10), "abc");
    }
}
