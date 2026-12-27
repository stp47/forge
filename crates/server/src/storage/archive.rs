use grep_matcher::Matcher;
use grep_regex::{RegexMatcher, RegexMatcherBuilder};
use std::fmt::Write as _;

use super::{Database, Result};
use crate::engine::llm::{Message, Origin, Role, clip};

const PAGE_SIZE: usize = 12;
const SCAN_ROWS: usize = 256;
const SCAN_BYTES: usize = 4 * 1024 * 1024;
const RECORD_BYTES: usize = 12_288;

#[derive(Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ArchiveQuery {
    pub id: Option<i64>,
    pub offset: Option<usize>,
    pub before: Option<i64>,
    pub query: Option<String>,
    pub user_only: Option<bool>,
}

impl ArchiveQuery {
    fn validate(&self) -> Result<()> {
        if self.id.is_some_and(|n| n <= 0)
            || self.before.is_some_and(|n| n <= 0)
            || (self.id.is_some()
                && (self.before.is_some() || self.query.is_some() || self.user_only.is_some()))
            || (self.offset.is_some() && self.id.is_none())
        {
            return Err("use query, user_only and before for excerpts, or id with optional offset for a record".into());
        }
        if self
            .query
            .as_ref()
            .is_some_and(|q| q.trim().is_empty() || q.chars().count() > 128)
        {
            return Err("query must contain 1 to 128 characters and cannot be blank".into());
        }
        Ok(())
    }
}

fn record(msg: &Message, offset: usize) -> Result<String> {
    let body = serde_json::to_string(&msg.wire())?;
    if !body.is_char_boundary(offset) {
        return Err("invalid offset, use the next_offset returned by recall".into());
    }
    let end = body.floor_char_boundary(offset.saturating_add(RECORD_BYTES).min(body.len()));
    let mut out = body[offset..end].to_owned();
    if end < body.len() {
        write!(out, "\n[next_offset={end}]")?;
    }
    Ok(out)
}

fn snippet(msg: &Message, matcher: Option<&RegexMatcher>) -> Result<Option<String>> {
    let content = msg.content.as_deref().unwrap_or("");
    let Some(matcher) = matcher else {
        return Ok(Some(clip(content, 420)));
    };
    for text in std::iter::once(content).chain(
        msg.tool_calls
            .iter()
            .flat_map(|c| [c.name.as_str(), c.arguments.as_str()]),
    ) {
        if let Some(hit) = matcher.find(text.as_bytes())? {
            let start = text.ceil_char_boundary(hit.start().saturating_sub(120));
            let mut part = clip(&text[start..], 420.max(hit.end() - start));
            if start != 0 {
                part.insert(0, '…');
            }
            return Ok(Some(part));
        }
    }
    Ok(None)
}

impl Database {
    pub async fn recall(&self, session: String, request: ArchiveQuery) -> Result<String> {
        request.validate()?;
        self.memory
            .read(move |db| {
                let matcher = request
                    .query
                    .as_deref()
                    .map(|q| {
                        RegexMatcherBuilder::new()
                            .fixed_strings(true)
                            .case_insensitive(true)
                            .build(q)
                    })
                    .transpose()?;
                let mut query = db.prepare_cached(
                    "SELECT m.id,m.body,m.turn FROM messages m
                 WHERE m.session=? AND m.position IS NULL AND m.id BETWEEN ? AND ?
                   AND NOT EXISTS (SELECT 1 FROM staged_results s WHERE s.message=m.id)
                 ORDER BY m.id DESC",
                )?;
                let mut rows = query.query(rusqlite::params![
                    session,
                    request.id.unwrap_or(1),
                    request
                        .id
                        .or_else(|| request.before.map(|n| n - 1))
                        .unwrap_or(i64::MAX)
                ])?;
                let mut out = String::new();
                let mut last = None;
                let mut matches = 0;
                let mut bytes = 0;
                let mut scanned = 0;
                while let Some(row) = rows.next()? {
                    if let Some(key) = last
                        && (matches == PAGE_SIZE || bytes >= SCAN_BYTES || scanned >= SCAN_ROWS)
                    {
                        if matches == 0 {
                            out.push_str("No matches in this page.\n");
                        }
                        write!(out, "[older: before={key}]")?;
                        break;
                    }
                    let key: i64 = row.get(0)?;
                    let body = row.get_ref(1)?.as_blob()?;
                    let msg: Message = serde_json::from_slice(body)?;
                    if request.id.is_some() {
                        return record(&msg, request.offset.unwrap_or_default());
                    }
                    last = Some(key);
                    bytes += body.len();
                    scanned += 1;
                    if request.user_only.unwrap_or(false)
                        && !(msg.role == Role::User && msg.origin == Origin::Conversation)
                    {
                        continue;
                    }
                    let Some(brief) = snippet(&msg, matcher.as_ref())? else {
                        continue;
                    };
                    matches += 1;
                    let turn: u64 = row.get(2)?;
                    let reference = if let Some(call) = msg.tool_call_id.as_deref() {
                        format!("result={}", clip(call, 80))
                    } else {
                        msg.tool_calls
                            .iter()
                            .take(4)
                            .map(|c| format!("{}={}", clip(&c.name, 50), clip(&c.id, 80)))
                            .collect::<Vec<_>>()
                            .join(" ")
                    };
                    writeln!(
                        out,
                        "#{key} turn={turn} {:?}/{:?} {} {}",
                        msg.role,
                        msg.origin,
                        reference.replace(['\r', '\n'], " "),
                        brief.replace(['\r', '\n'], " ")
                    )?;
                }
                if out.is_empty() {
                    out.push_str("No matching archived messages.");
                }
                Ok(out)
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::llm::ToolCall;
    use serde_json::json;

    #[test]
    fn archive_requests_are_unambiguous() {
        for args in [
            json!({"offset":0}),
            json!({"id":0}),
            json!({"before":-1}),
            json!({"id":7,"before":3}),
            json!({"query":"abc","id":1}),
            json!({"user_only":true,"id":1}),
            json!({"query":"  "}),
            json!({"query":"é".repeat(129)}),
            json!({"action":"prune"}),
        ] {
            if let Ok(query) = serde_json::from_value::<ArchiveQuery>(args.clone()) {
                assert!(query.validate().is_err(), "{args}");
            }
        }
        for args in [
            json!({}),
            json!({"query":"λ".repeat(128),"user_only":true,"before":3}),
            json!({"id":1,"offset":20}),
        ] {
            serde_json::from_value::<ArchiveQuery>(args)
                .unwrap()
                .validate()
                .unwrap();
        }
    }

    #[test]
    fn literal_matches_cover_arguments_unicode_and_distant_text() {
        let mut msg = Message::assistant(format!("{}Ä[b].* λ", "ø".repeat(600)));
        let matcher = RegexMatcherBuilder::new()
            .fixed_strings(true)
            .case_insensitive(true)
            .build("ä[b].*")
            .unwrap();
        let found = snippet(&msg, Some(&matcher)).unwrap().unwrap();
        assert!(found.contains("Ä[b].* λ") && found.len() < 500);
        msg.content = Some("äb".into());
        assert!(snippet(&msg, Some(&matcher)).unwrap().is_none());
        msg.tool_calls.push(ToolCall {
            id: "test".into(),
            name: "read".into(),
            arguments: r#"{"path":"ä[b].*"}"#.into(),
        });
        assert!(
            snippet(&msg, Some(&matcher))
                .unwrap()
                .unwrap()
                .contains("path")
        );
    }

    #[test]
    fn archive_offsets_are_utf8_byte_boundaries() {
        let msg = Message::assistant("λ".repeat(8000));
        let body = serde_json::to_string(&msg.wire()).unwrap();
        let next = body.floor_char_boundary(RECORD_BYTES);
        assert!(
            record(&msg, 0)
                .unwrap()
                .ends_with(&format!("[next_offset={next}]"))
        );
        assert_eq!(record(&msg, next).unwrap(), body[next..]);
        assert!(record(&msg, next + 1).is_err());
        assert!(record(&msg, usize::MAX).is_err());
    }
}
