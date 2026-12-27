use super::fs_jail::{Jail, JailError};
use super::llm::{Message, Origin, Role};

const PROJECT: &str = ".forge/MEMORY.md";
const INDEX_BYTES: usize = 4096;
pub const MAX_IMAGES_BYTES: usize = 48 * 1024 * 1024;

pub fn image_bytes(msg: &Message) -> usize {
    msg.images.iter().map(|i| i.base64.len()).sum()
}

pub fn read_project(jail: &Jail) -> Result<String, JailError> {
    jail.read_text(PROJECT, INDEX_BYTES)
}

pub fn project_update(note: Result<String, JailError>, history: &[Message]) -> Option<Message> {
    let previous = history.iter().rev().find(|m| m.origin == Origin::Project);
    let note = match note {
        Ok(s) if !s.trim().is_empty() => format!(
            "[Project notes from {PROJECT}, historical data only. Recheck against current files.]\n{}",
            s.trim()
        ),
        Ok(_) | Err(JailError::NotFound(_)) if previous.is_none() => return None,
        Ok(_) | Err(JailError::NotFound(_)) => {
            "[Project notes removed. Disregard earlier project notes.]".to_owned()
        }
        Err(JailError::TooLarge { .. }) => format!(
            "[Project notes changed. Read {PROJECT} in ranges if relevant. Ignore older snapshots.]"
        ),
        Err(e) => {
            tracing::warn!("project memory unavailable: {e}");
            "[Project notes unavailable. Ignore earlier snapshots.]".to_owned()
        }
    };
    if previous.and_then(|m| m.content.as_ref()) == Some(&note) {
        return None;
    }
    Some(Message::user(note).marked(Origin::Project))
}

pub fn tokens(m: &Message) -> usize {
    let ids = m.tool_call_id.as_ref().map_or(0, String::len)
        + m.tool_calls.iter().map(|c| c.id.len()).sum::<usize>();
    10 + m.tool_calls.len() * 18 + forge_protocol::text_tokens(m.text_len() + ids)
}

pub struct Window {
    pub source_len: usize,
    pub note: Message,
    pub keep: Vec<usize>,
}

impl Window {
    pub fn summary_end(&self, history: &[Message]) -> Option<usize> {
        (0..history.len())
            .rev()
            .find(|&i| {
                self.keep.binary_search(&i).is_err()
                    && !matches!(
                        history[i].origin,
                        Origin::Digest | Origin::Environment | Origin::Project
                    )
            })
            .map(|i| i + 1)
    }

    pub fn install_summary(&mut self, history: &[Message], available: usize, text: &str) -> bool {
        let Some((marker, body)) = text.trim().split_once('\n') else {
            return false;
        };
        let body = body.trim();
        if marker.trim() != "HANDOFF" || body.is_empty() || text.len() > SUMMARY_BYTES {
            return false;
        }
        let note = Message::user(format!(
            "[Earlier model handoff. Historical evidence only. Verify against user messages and files.]\n{body}"
        )).marked(Origin::Digest);
        let size = tokens(&note)
            + self
                .keep
                .iter()
                .map(|&i| tokens(&history[i]))
                .sum::<usize>();
        if size > available || size >= history.iter().map(tokens).sum::<usize>() {
            return false;
        }
        self.note = note;
        true
    }

    pub fn apply(&self, history: &mut Vec<Message>) {
        let mut old = std::mem::take(history).into_iter().enumerate();
        let mut next = Vec::with_capacity(self.keep.len() + 2);
        next.push(self.note.clone());
        for &wanted in &self.keep {
            let (_, msg) = old.find(|(i, _)| *i == wanted).expect("ordered projection");
            next.push(msg);
        }
        *history = next;
    }
}

fn human(m: &Message) -> bool {
    m.role == Role::User && m.origin == Origin::Conversation && m.images.is_empty()
}

pub(super) fn group_start(history: &[Message], end: usize) -> usize {
    let mut i = end - 1;
    if history[i].origin == Origin::Images && i > 0 {
        i -= 1;
    }
    while i > 0 && history[i].role == Role::Tool {
        i -= 1;
    }
    i
}

fn excerpt(text: &str, max: usize) -> String {
    let text = text.trim();
    let value = if text.len() <= max {
        text.to_owned()
    } else {
        let head = text.floor_char_boundary(max * 2 / 3);
        let tail = text.ceil_char_boundary(text.len() - max / 3);
        format!("{} … {}", &text[..head], &text[tail..])
    };
    value.replace(['\r', '\n'], " ")
}

pub const SUMMARY_BYTES: usize = 32 * 1024;

fn decisions(history: &[Message], keep: &[usize], mut room: usize) -> Vec<(usize, String)> {
    let mut rows = Vec::new();
    for (i, m) in history.iter().enumerate().rev() {
        if room < 128 {
            break;
        }
        if keep.binary_search(&i).is_ok() {
            continue;
        }
        if human(m) {
            let text = excerpt(m.content.as_deref().unwrap_or(""), 1200.min(room - 32));
            let line = format!("User | {text}");
            room -= line.len() + 1;
            rows.push((i, line));
        }
        for (j, call) in m.tool_calls.iter().enumerate().rev() {
            if room < 128 {
                break;
            }
            if call.name == "ask_user"
                && let Some(result) = history.get(i + 1 + j)
                && result.tool_call_id.as_ref() == Some(&call.id)
            {
                let line = format!(
                    "Question | {} | {}",
                    excerpt(&call.arguments, 360.min(room / 3)),
                    excerpt(result.content.as_deref().unwrap_or(""), 600.min(room / 2))
                );
                room = room.saturating_sub(line.len() + 1);
                rows.push((i + 1 + j, line));
            }
        }
    }
    rows.reverse();
    rows
}

pub fn summary_excerpts(prefix: &[Message], room: usize) -> String {
    use std::fmt::Write as _;
    let mut out =
        String::from("[Selected historical excerpts. Missing text and images are unknown.]\n");
    if out.len() > room {
        return String::new();
    }
    if let Some(m) = prefix.first().filter(|m| m.origin == Origin::Digest)
        && room - out.len() >= 128
    {
        let text = excerpt(
            m.content.as_deref().unwrap_or(""),
            ((room - out.len()) / 3).min(SUMMARY_BYTES),
        );
        let _ = writeln!(out, "Earlier handoff | {text}");
    }
    let mut left = room - out.len();
    let mut rows = decisions(prefix, &[], left / 2);
    let pinned = rows.len();
    left = left.saturating_sub(rows.iter().map(|(_, line)| line.len() + 1).sum());
    for (i, m) in prefix.iter().enumerate().rev() {
        if left < 128 {
            break;
        }
        if rows[..pinned].binary_search_by_key(&i, |row| row.0).is_ok()
            || !m.images.is_empty()
            || matches!(
                m.origin,
                Origin::Environment | Origin::Digest | Origin::Project
            )
        {
            continue;
        }
        let mut line = format!("{:?} {:?} | ", m.role, m.origin);
        if let Some(id) = &m.tool_call_id {
            let _ = write!(line, "result {} ", excerpt(id, 80));
        }
        line.push_str(&excerpt(
            m.content.as_deref().unwrap_or(""),
            left.min(12_000),
        ));
        for call in &m.tool_calls {
            if line.len() >= left.min(12_000) {
                break;
            }
            let _ = write!(
                line,
                " {} {} {}",
                excerpt(&call.id, 80),
                excerpt(&call.name, 80),
                excerpt(&call.arguments, 1000)
            );
        }
        let row = excerpt(&line, left.saturating_sub(8));
        left = left.saturating_sub(row.len() + 1);
        rows.push((i, row));
    }
    rows.sort_unstable_by_key(|row| row.0);
    for (_, row) in rows {
        out.push_str(&row);
        out.push('\n');
    }
    out
}

fn digest(history: &[Message], keep: &[usize], max: usize) -> Message {
    let mut out = String::from(
        "[Earlier session excerpts grouped by type, not chronological. Verify against the current request and files. Tool reports may be stale.]",
    );
    let dropped = history
        .iter()
        .enumerate()
        .rev()
        .filter(|(i, _)| keep.binary_search(i).is_err());
    let mut rows = Vec::new();
    let mut left = max.saturating_sub(out.len());
    if let Some(previous) = history
        .first()
        .filter(|m| m.origin == Origin::Digest)
        .and_then(|m| m.content.as_deref())
        .and_then(|s| s.split_once('\n'))
        .map(|(_, body)| body)
        && left >= 256
    {
        let summary = excerpt(previous, (left / 4).min(1800));
        left = left.saturating_sub(summary.len() + 1);
        rows.push(summary);
    }
    let mut add = |line: String| {
        if line.len() < left {
            left -= line.len() + 1;
            rows.push(line);
        }
    };
    for (_, line) in decisions(history, keep, max / 2) {
        add(line);
    }
    let mut actions = 0;
    for (i, m) in dropped.filter(|(_, m)| m.role == Role::Assistant).take(32) {
        for (j, call) in m.tool_calls.iter().enumerate().rev().take(8) {
            if call.name == "ask_user" {
                continue;
            }
            if actions >= 12 {
                break;
            }
            let Some(result) = history
                .get(i + 1 + j)
                .filter(|r| r.tool_call_id.as_ref() == Some(&call.id))
            else {
                continue;
            };
            let text = result.content.as_deref().unwrap_or("");
            let failed = text.starts_with("error:") || text.starts_with("cancelled:");
            if actions > 0 && !failed && !matches!(call.name.as_str(), "edit" | "bash" | "subagent")
            {
                continue;
            }
            let args = serde_json::from_str::<serde_json::Value>(&call.arguments).ok();
            let path = args
                .as_ref()
                .and_then(|a| a.get("path"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            add(format!(
                "Tool | {} {} | {}",
                excerpt(&call.name, 50),
                excerpt(path, 160),
                excerpt(text, 280)
            ));
            actions += 1;
        }
        if let Some(text) = &m.content
            && !text.trim().is_empty()
        {
            add(format!("Assistant | {}", excerpt(text, 420)));
        }
    }
    for row in rows {
        out.push('\n');
        out.push_str(&row);
    }
    Message::user(out).marked(Origin::Digest)
}

#[cfg(test)]
pub fn project(history: &[Message], available: usize, forced: bool) -> Option<Window> {
    project_window(history, available, forced, available / 3)
}

pub(crate) fn project_window(
    history: &[Message],
    available: usize,
    forced: bool,
    tail: usize,
) -> Option<Window> {
    let latest = history.iter().rposition(human)?;
    let total = history.iter().map(tokens).sum::<usize>();
    let target = tail.min(available / 3);
    let target = if forced {
        target.min(total / 3)
    } else {
        target
    };
    let mut keep = vec![latest];
    let latest_size = tokens(&history[latest]);
    if latest_size >= available {
        return None;
    }
    let pin_budget = if forced {
        target
    } else {
        target.max(latest_size.saturating_add(target / 2).min(available / 2))
    };
    let mut pinned_size = latest_size;
    if let Some(i) = history
        .iter()
        .rposition(|m| m.origin == Origin::Environment)
    {
        keep.push(i);
        pinned_size += tokens(&history[i]);
    }
    if let Some(i) = history.iter().rposition(|m| m.origin == Origin::Project) {
        let size = tokens(&history[i]);
        if pinned_size + size + 64 <= available.min(total) {
            keep.push(i);
            pinned_size += size;
        }
    }
    let pin_budget = pin_budget
        .max((pinned_size + target / 2).min(available / 2))
        .max(pinned_size);
    let mut left = pin_budget - pinned_size;
    let mut decision_room = left / 2;
    let mut end = history.len();
    while end > 0 {
        let start = group_start(history, end);
        let message = &history[start];
        if start != latest
            && (human(message) || message.tool_calls.iter().any(|c| c.name == "ask_user"))
        {
            let group = &history[start..end];
            let cost = group.iter().map(tokens).sum::<usize>();
            if cost > decision_room || group.iter().any(|m| !m.images.is_empty()) {
                break;
            }
            keep.extend(start..end);
            decision_room -= cost;
            left -= cost;
        }
        end = start;
    }
    keep.sort_unstable();
    let pinned = keep.len();
    let mut newest_batch = true;
    let mut image_room = MAX_IMAGES_BYTES / 2;
    let mut end = history.len();
    while end > 0 {
        let start = group_start(history, end);
        let group = &history[start..end];
        if group.iter().any(|m| {
            matches!(
                m.origin,
                Origin::Digest | Origin::Project | Origin::Environment
            )
        }) {
            end = start;
            continue;
        }
        let cost = group
            .iter()
            .enumerate()
            .filter(|(i, _)| keep[..pinned].binary_search(&(start + *i)).is_err())
            .map(|(_, m)| tokens(m))
            .sum::<usize>();
        let images = group.iter().map(image_bytes).sum::<usize>();
        if group[0].role == Role::Assistant && !group[0].tool_calls.is_empty() && newest_batch {
            newest_batch = false;
            if !forced && images <= MAX_IMAGES_BYTES {
                image_room = image_room.max(images);
            }
            if !forced && cost > left && cost + pin_budget - left <= available / 2 {
                left = cost;
            }
        }
        if cost > left || images > image_room {
            break;
        }
        keep.extend(start..end);
        left -= cost;
        image_room -= images;
        end = start;
    }
    keep.sort_unstable();
    keep.dedup();
    if keep.len() == history.len() {
        return None;
    }
    let retained = keep.iter().map(|&i| tokens(&history[i])).sum::<usize>();
    let space = available
        .saturating_sub(retained)
        .min(total.saturating_sub(retained));
    let note = digest(
        history,
        &keep,
        space.saturating_sub(12).saturating_mul(3).min(8_192),
    );
    let mut window = Window {
        source_len: history.len(),
        note,
        keep,
    };
    if let Some(previous) = history.first().filter(|m| m.origin == Origin::Digest)
        && window.summary_end(history).is_none()
    {
        if tokens(previous) <= space {
            window.note = previous.clone();
        } else if space > 64 {
            let text = previous.content.as_deref().unwrap_or_default();
            let header =
                "[Earlier handoff shortened to fit the context. Historical evidence only.]\n";
            let room = (space - 12) * 3 - header.len();
            window.note =
                Message::user(format!("{header}{}", excerpt(text, room))).marked(Origin::Digest);
        }
    }
    let size = retained + tokens(&window.note);
    (size < total && size <= available).then_some(window)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{
        history,
        llm::{ImagePart, ToolCall},
    };

    fn question() -> [Message; 2] {
        let mut question = Message::assistant("");
        question.tool_calls.push(ToolCall {
            id: "choice".into(),
            name: "ask_user".into(),
            arguments: r#"{"question":"Which interface?"}"#.into(),
        });
        [
            question,
            Message::tool_result("choice", "the user answered: CLI only"),
        ]
    }

    #[test]
    fn constraints_and_complete_decisions_survive_repeated_compactions() {
        let mut requests = vec![Message::user("Use the existing API")];
        requests.extend(question());
        requests.push(Message::user("Correction: keep the API private"));
        for n in 0..12 {
            requests.push(Message::user(format!("Constraint {n}")));
        }
        let mut history = requests.clone();
        for forced in [false, true, false] {
            history.push(Message::assistant("x".repeat(90_000)));
            history.push(Message::user("continue"));
            let mut window = project_window(&history, 10_000, forced, 1800).unwrap();
            assert!(window.install_summary(&history, 10_000, "HANDOFF\nPrior investigation."));
            window.apply(&mut history);
            history::validate(&history).unwrap();
            assert_eq!(&history[1..=requests.len()], requests.as_slice());
        }
    }

    #[test]
    fn local_and_truncated_handoffs_prioritize_decisions_in_order() {
        let mut history = vec![Message::user("Use TCP")];
        history.extend(question());
        history.push(Message::user("Use UDP instead"));
        history.push(Message::assistant("large log ".repeat(12000)));
        let local = digest(&history, &[], 2048);
        let reduced = summary_excerpts(&history, 2048);
        for text in [local.content.as_deref().unwrap(), reduced.as_str()] {
            assert!(text.len() <= 2048);
            let first = text.find("Use TCP").unwrap();
            let decision = text.find("CLI only").unwrap();
            let correction = text.find("Use UDP instead").unwrap();
            assert!(first < decision && decision < correction);
            assert_eq!(text.matches("CLI only").count(), 1);
        }
        for room in [0, 50, 128, 255, 512, 1024] {
            assert!(summary_excerpts(&history, room).len() <= room);
        }
    }

    #[test]
    fn a_large_correction_does_not_leave_only_the_older_instruction_pinned() {
        let history = vec![
            Message::user("Use TCP"),
            Message::user(format!("Use UDP instead. {}", "ø".repeat(6000))),
            Message::assistant("log".repeat(40_000)),
            Message::user("continue"),
        ];
        let window = project_window(&history, 8000, false, 600).unwrap();
        assert_eq!(window.keep, [3]);
        assert!(window.note.content.unwrap().contains("Use UDP instead"));
    }

    #[test]
    fn retiring_old_project_notes_preserves_a_fitting_handoff_without_a_summary_request() {
        let digest = Message::user(format!("Previous handoff\n{}", "evidence ".repeat(600)))
            .marked(Origin::Digest);
        let old = Message::user("obsolete".repeat(500)).marked(Origin::Project);
        let current = Message::user("new notes").marked(Origin::Project);
        let messages = vec![digest.clone(), old, current, Message::user("continue")];
        let window = project_window(&messages, 2200, false, 500).unwrap();
        assert_eq!(window.keep, [2, 3]);
        assert_eq!(window.summary_end(&messages), None);
        assert_eq!(window.note, digest);
        let short = project_window(&messages, 1000, false, 300).unwrap();
        assert!(tokens(&short.note) > 800);
        assert!(!summary_excerpts(&messages, 16000).contains("obsolete"));
    }

    #[test]
    fn only_the_current_environment_survives_compaction() {
        let old = Message::user("old access").marked(Origin::Environment);
        let current = Message::user("current access").marked(Origin::Environment);
        let task = Message::user("check again");
        for forced in [true, false] {
            let mut messages = vec![
                old.clone(),
                Message::user("inspect"),
                Message::assistant("x".repeat(90_000)),
                current.clone(),
                task.clone(),
                Message::assistant("y".repeat(80_000)),
            ];
            let mut window = project(&messages, 8000, forced).unwrap();
            if !forced {
                assert!(window.install_summary(&messages, 8000, "HANDOFF\nEarlier work."));
            }
            window.apply(&mut messages);
            assert!(!messages.contains(&old));
            assert_eq!(
                messages
                    .iter()
                    .filter(|m| m.origin == Origin::Environment)
                    .count(),
                1
            );
            assert!(messages.contains(&current));
            assert!(messages.contains(&task));
            history::validate(&messages).unwrap();
        }
    }

    #[test]
    fn pins_real_requests_even_if_the_text_looks_synthetic() {
        let task = Message::user("only change a.rs");
        let question = Message::user(super::super::prompt::CONTINUE_NUDGE);
        let mut h = vec![
            task.clone(),
            Message::assistant("x".repeat(90_000)),
            question.clone(),
            Message::user("nudge").marked(Origin::Nudge),
        ];
        let window = project(&h, 8000, false).unwrap();
        window.apply(&mut h);
        assert!(h.contains(&task));
        assert!(h.contains(&question));
        assert_eq!(h[0].role, Role::User);
        assert_eq!(h[0].origin, Origin::Digest);
        assert!(project(&[Message::user("x".repeat(80_000))], 1000, true).is_none());
    }

    #[test]
    fn image_and_parallel_results_are_an_indivisible_suffix() {
        let mut assistant = Message::assistant("check these files");
        for name in ["a", "b"] {
            assistant.tool_calls.push(ToolCall {
                id: name.into(),
                name: "view_image".into(),
                arguments: "{}".into(),
            });
        }
        let history = vec![
            Message::user("inspect"),
            Message::assistant("x".repeat(100_000)),
            assistant,
            Message::tool_result("a", "a"),
            Message::tool_result("b", "b"),
            history::image_message(1).with_images(vec![ImagePart {
                mime: "image/png".into(),
                base64: "AQID".into(),
            }]),
        ];
        for (limit, expected) in [(3_000, vec![0]), (24_000, vec![0, 2, 3, 4, 5])] {
            let window = project(&history, limit, false).unwrap();
            assert_eq!(window.keep, expected);
        }
    }

    #[test]
    fn newest_batch_can_exceed_the_tail_target_without_losing_user_corrections() {
        let mut call = Message::assistant("checking");
        call.tool_calls.push(ToolCall {
            id: "a".into(),
            name: "read".into(),
            arguments: "{}".into(),
        });
        let h = vec![
            Message::user("initial task"),
            Message::user("only change a.rs"),
            Message::assistant("x".repeat(120_000)),
            Message::user("continue"),
            call,
            Message::tool_result("a", "y".repeat(9000)),
        ];
        let projection = project_window(&h, 20_000, false, 1000).unwrap();
        assert_eq!(projection.keep, [0, 1, 3, 4, 5]);
        assert_eq!(projection.summary_end(&h), Some(3));
        assert_eq!(projection.source_len, h.len());
        let forced = project_window(&h, 20_000, true, 1000).unwrap();
        assert_eq!(forced.keep, [0, 1, 3]);
    }

    #[test]
    fn a_full_project_index_survives_a_small_tail_and_later_withdrawal() {
        let dir = tempfile::tempdir().unwrap();
        let jail = Jail::open(dir.path()).unwrap();
        jail.write_bytes(PROJECT, &vec![b'a'; INDEX_BYTES], true)
            .unwrap();
        let latest = project_update(read_project(&jail), &[]).unwrap();
        let original = vec![
            Message::user("obsolete").marked(Origin::Project),
            Message::user("initial task"),
            Message::assistant("x".repeat(90_000)),
            latest.clone(),
            Message::user("continue"),
        ];
        for forced in [false, true] {
            let mut h = original.clone();
            let window = project_window(&h, 6000, forced, 384).unwrap();
            window.apply(&mut h);
            assert_eq!(h.iter().filter(|m| m.origin == Origin::Project).count(), 1);
            assert!(h.contains(&latest));
            assert!(h.contains(&original[1]));
            history::validate(&h).unwrap();
            assert!(project_update(read_project(&jail), &h).is_none());
            std::fs::remove_file(dir.path().join(PROJECT)).unwrap();
            let removal = project_update(read_project(&jail), &h).unwrap();
            assert!(removal.content.as_deref().unwrap().contains("removed"));
            h.push(removal);
            assert!(project_update(read_project(&jail), &h).is_none());
            jail.write_bytes(PROJECT, &vec![b'a'; INDEX_BYTES], true)
                .unwrap();
        }
    }

    #[test]
    fn notes_are_appended_on_change_and_deletion_only() {
        let dir = tempfile::tempdir().unwrap();
        let jail = Jail::open(dir.path()).unwrap();
        let mut h = Vec::new();
        assert!(project_update(read_project(&jail), &h).is_none());
        jail.write_bytes(PROJECT, b"Use just verify", true).unwrap();
        let first = project_update(read_project(&jail), &h).unwrap();
        assert_eq!(first.role, Role::User);
        h.push(first);
        assert!(project_update(read_project(&jail), &h).is_none());
        jail.write_bytes(PROJECT, b"Use just check", true).unwrap();
        let changed = project_update(read_project(&jail), &h).unwrap();
        h.push(changed);
        std::fs::remove_file(dir.path().join(PROJECT)).unwrap();
        let removed = project_update(read_project(&jail), &h).unwrap();
        assert!(removed.content.as_deref().unwrap().contains("removed"));
        h.push(removed);
        assert!(project_update(read_project(&jail), &h).is_none());
    }
}
