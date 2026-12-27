use std::borrow::Cow;
use std::sync::Arc;

use super::{Result, batch};
use crate::engine::llm::{ImagePart, Message, Origin, Role};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use forge_protocol::{EventEnvelope, EventKind, HistoryPage, SessionMeta, ToolStatus, TurnPhase};
use rusqlite::{Connection, params};
use serde::ser::{SerializeSeq, Serializer};

pub(crate) enum Entry {
    Event(Arc<EventEnvelope>),
    Message(Message),
    Request(String),
    Repair,
    Tool {
        index: usize,
        message: Message,
        last: bool,
    },
    Window {
        source_len: usize,
        note: Message,
        keep: Vec<usize>,
    },
}

impl Entry {
    pub fn buffered_bytes(&self) -> usize {
        fn message_bytes(m: &Message) -> usize {
            m.text_len()
                + m.tool_call_id.as_ref().map_or(0, String::len)
                + m.tool_calls
                    .iter()
                    .map(|c| c.id.len() + size_of_val(c))
                    .sum::<usize>()
                + m.images
                    .iter()
                    .map(|i| i.base64.len() + i.mime.len())
                    .sum::<usize>()
        }
        size_of::<Self>()
            + match self {
                Self::Message(msg) | Self::Tool { message: msg, .. } => message_bytes(msg),
                Self::Window { note, keep, .. } => {
                    message_bytes(note) + size_of_val(keep.as_slice())
                }
                Self::Request(body) => body.len(),
                Self::Event(_) | Self::Repair => 0,
            }
    }
}

pub(super) fn create(db: &Connection, mut meta: SessionMeta) -> Result<()> {
    meta.access = meta.access.persistent();
    db.execute(
        "INSERT INTO sessions(id,meta) VALUES(?1,?2)",
        params![meta.id, serde_json::to_vec(&meta)?],
    )?;
    Ok(())
}

pub(super) fn context(db: &Connection, id: &str) -> Result<Vec<Message>> {
    let mut stmt = db.prepare_cached(
        "SELECT id,body,turn,EXISTS(SELECT 1 FROM images WHERE message=m.id)
         FROM messages m WHERE session=? AND position IS NOT NULL ORDER BY position",
    )?;
    let mut images =
        db.prepare_cached("SELECT slot,mime,data FROM images WHERE message=? ORDER BY slot")?;
    let mut sources = db.prepare_cached(
        "SELECT ordinal,source FROM image_groups WHERE target=? ORDER BY ordinal",
    )?;
    let mut result = Vec::new();
    let mut pending = Vec::new();
    let mut rows = stmt.query([id])?;
    while let Some(row) = rows.next()? {
        let mid: i64 = row.get(0)?;
        let mut message: Message = serde_json::from_slice(row.get_ref(1)?.as_blob()?)?;
        let turn: u64 = row.get(2)?;
        let attached: bool = row.get(3)?;
        if !message.images.is_empty() {
            return Err("unexpected inline image in stored message".into());
        }
        if message.origin == Origin::Images {
            if message.role != Role::User || attached || pending.is_empty() {
                return Err("invalid image group".into());
            }
            let mut ids = sources.query([mid])?;
            for (ordinal, (source, owner)) in pending.drain(..).enumerate() {
                let link = ids.next()?.ok_or("missing image source")?;
                if owner != turn
                    || link.get::<_, usize>(0)? != ordinal
                    || link.get::<_, i64>(1)? != source
                {
                    return Err("image source does not match the preceding tool batch".into());
                }
                load_images(&mut images, source, &mut message)?;
            }
            if ids.next()?.is_some() {
                return Err("unexpected image source".into());
            }
        } else if message.role == Role::Tool {
            if attached {
                pending.push((mid, turn));
            }
        } else if !pending.is_empty() {
            return Err("missing image group after tool results".into());
        } else if attached {
            if message.role != Role::User || message.origin != Origin::Conversation {
                return Err("unexpected image attachment".into());
            }
            load_images(&mut images, mid, &mut message)?;
        }
        result.push(message);
    }
    if !pending.is_empty() {
        return Err("incomplete image group".into());
    }
    Ok(result)
}

fn load_images(
    stmt: &mut rusqlite::Statement<'_>,
    source: i64,
    message: &mut Message,
) -> Result<()> {
    let mut parts = stmt.query([source])?;
    let start = message.images.len();
    while let Some(part) = parts.next()? {
        if part.get::<_, usize>(0)? != message.images.len() - start {
            return Err("missing image slot".into());
        }
        message.images.push(ImagePart {
            mime: part.get(1)?,
            base64: STANDARD.encode(part.get_ref(2)?.as_blob()?),
        });
    }
    Ok(())
}

pub(super) fn append(
    db: &Connection,
    session: &str,
    turn: u64,
    mut msg: Message,
    position: Option<i64>,
) -> Result<i64> {
    let images = std::mem::take(&mut msg.images);
    db.prepare_cached(
        "INSERT INTO messages(session,turn,position,body)
        VALUES(?,?,?,?)",
    )?
    .execute(params![session, turn, position, serde_json::to_vec(&msg)?])?;
    let mid = db.last_insert_rowid();
    for (slot, image) in images.into_iter().enumerate() {
        db.prepare_cached("INSERT INTO images VALUES(?,?,?,?)")?
            .execute(params![
                mid,
                slot as i64,
                image.mime,
                STANDARD.decode(image.base64)?
            ])?;
    }
    Ok(mid)
}

fn next_position(db: &Connection, id: &str) -> Result<i64> {
    Ok(db
        .prepare_cached(
            "SELECT coalesce(max(position),0)+1 FROM messages
        WHERE session=? AND position IS NOT NULL",
        )?
        .query_row([id], |r| r.get(0))?)
}

fn rebase(
    db: &Connection,
    id: &str,
    turn: u64,
    source_len: usize,
    note: Message,
    keep: &[usize],
) -> Result<()> {
    let positions = db
        .prepare_cached(
            "SELECT position FROM messages
        WHERE session=? AND position IS NOT NULL ORDER BY position",
        )?
        .query_map([id], |r| r.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if positions.len() != source_len
        || keep.is_empty()
        || has_staged(db, id)?
        || keep.last().is_some_and(|&i| i >= source_len)
        || keep.windows(2).any(|pair| pair[0] >= pair[1])
    {
        return Err("invalid or stale context compaction cursor".into());
    }
    let mut archive = db.prepare_cached(
        "UPDATE messages SET position=NULL WHERE session=? AND position BETWEEN ? AND ?",
    )?;
    let mut start = 0;
    for end in keep.iter().copied().chain(std::iter::once(source_len)) {
        if start < end {
            let count = archive.execute(params![id, positions[start], positions[end - 1]])?;
            if count != end - start {
                return Err("context changed during compaction".into());
            }
        }
        start = end + 1;
    }
    append(db, id, turn, note, Some(0))?;
    Ok(())
}

pub(crate) fn apply(
    db: &mut Connection,
    mut meta: SessionMeta,
    entries: Vec<Entry>,
) -> Result<u64> {
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let mut writer = Write::new(&tx, &meta.id)?;
    writer.push(entries)?;
    let seq = writer.seq;
    if seq != meta.last_seq {
        return Err("attempted to commit an inconsistent session cursor".into());
    }
    writer.finish(&mut meta)?;
    tx.commit()?;
    Ok(seq)
}

pub(super) struct Write<'a> {
    db: &'a Connection,
    id: String,
    pub seq: u64,
    turn: u64,
    open: i64,
}

impl<'a> Write<'a> {
    pub fn new(db: &'a Connection, id: &str) -> Result<Self> {
        let (seq, turn, open) = db
            .prepare_cached(
                "SELECT seq,turn,(SELECT count(*) FROM pending WHERE session=?1)
             FROM sessions WHERE id=?1",
            )?
            .query_row([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        Ok(Self {
            db,
            id: id.into(),
            seq,
            turn,
            open,
        })
    }

    fn pending(&mut self, kind: &str, name: &str, start: bool) -> Result<()> {
        if start {
            self.open += self
                .db
                .prepare_cached("INSERT OR IGNORE INTO pending VALUES(?,?,?,?)")?
                .execute(params![self.id, kind, name, self.seq])? as i64;
        } else {
            self.open -= self
                .db
                .prepare_cached("DELETE FROM pending WHERE session=? AND kind=? AND name=?")?
                .execute(params![self.id, kind, name])? as i64;
        }
        Ok(())
    }

    fn track(&mut self, event: &EventKind) -> Result<()> {
        match event {
            EventKind::UserMessage { .. } => {
                self.turn = self.seq;
            }
            EventKind::TurnState {
                state: TurnPhase::Idle,
            } => {
                if self.open != 0 {
                    return Err("idle turn with pending operations".into());
                }
                if has_staged(self.db, &self.id)? {
                    batch::finish(self.db, &self.id, self.turn, true)?;
                }
            }
            EventKind::ToolCall { id, status, .. } => self.pending(
                "tool",
                id,
                matches!(*status, ToolStatus::Pending | ToolStatus::Running),
            )?,
            EventKind::ToolCallUpdate {
                id,
                status: Some(status),
                ..
            } => self.pending(
                "tool",
                id,
                matches!(*status, ToolStatus::Pending | ToolStatus::Running),
            )?,
            EventKind::PermissionRequest { req_id, .. } => {
                self.pending("permission", req_id, true)?
            }
            EventKind::PermissionResolved { req_id, .. } => {
                self.pending("permission", req_id, false)?
            }
            EventKind::MessageDelta { .. } => self.pending("text", "", true)?,
            EventKind::MessageDone => self.pending("text", "", false)?,
            EventKind::ThoughtDelta { .. } => self.pending("thought", "", true)?,
            EventKind::ThoughtDone => self.pending("thought", "", false)?,
            _ => {}
        }
        Ok(())
    }

    pub fn push(&mut self, entries: Vec<Entry>) -> Result<()> {
        let mut entries = entries.into_iter().peekable();
        while let Some(entry) = entries.next() {
            match entry {
                Entry::Message(msg) => {
                    let pos = next_position(self.db, &self.id)?;
                    append(self.db, &self.id, self.turn, msg, Some(pos))?;
                }
                Entry::Repair => batch::finish(self.db, &self.id, self.turn, true)?,
                Entry::Request(request_id) => {
                    if self.turn == 0 || self.turn != self.seq {
                        return Err("request without a turn".into());
                    }
                    self.db
                        .prepare_cached(
                            "INSERT INTO receipts(session,request_id,start) VALUES(?,?,?)",
                        )?
                        .execute(params![self.id, request_id, self.turn])?;
                }
                Entry::Tool {
                    index,
                    message,
                    last,
                } => {
                    batch::stage(self.db, &self.id, self.turn, index, message)?;
                    if last {
                        batch::finish(self.db, &self.id, self.turn, false)?;
                    }
                }
                Entry::Window {
                    source_len,
                    note,
                    keep,
                } => rebase(self.db, &self.id, self.turn, source_len, note, &keep)?,
                Entry::Event(env) => {
                    if env.seq != self.seq + 1 {
                        return Err(
                            format!("non-monotonic event in {} at {}", self.id, env.seq).into()
                        );
                    }
                    let boundary = self.seq == 0
                        || (self.open == 0
                            && matches!(
                                env.kind,
                                EventKind::UserMessage { .. }
                                    | EventKind::MessageDelta { .. }
                                    | EventKind::ThoughtDelta { .. }
                                    | EventKind::ToolCall { .. }
                                    | EventKind::SystemNotice { .. }
                                    | EventKind::Error { .. }
                            ));
                    let first = env.seq;
                    self.seq = first;
                    self.track(&env.kind)?;
                    let (kind, payload) = if let Some((code, text)) = delta(&env.kind) {
                        let mut payload = Vec::with_capacity(text.len() + 32);
                        let mut encoder = serde_json::Serializer::new(&mut payload);
                        let mut parts = encoder.serialize_seq(None)?;
                        parts.serialize_element(&(env.ts, text))?;
                        let mut bytes = text.len();
                        while bytes < 32 * 1024 && self.seq - first < 255 {
                            let Some(Entry::Event(next)) = entries.peek() else {
                                break;
                            };
                            let Some((next_code, text)) = delta(&next.kind) else {
                                break;
                            };
                            if code != next_code || next.seq != self.seq + 1 {
                                break;
                            }
                            bytes += text.len();
                            self.seq = next.seq;
                            parts.serialize_element(&(next.ts, text))?;
                            entries.next();
                        }
                        parts.end()?;
                        (code, payload)
                    } else {
                        (0, serde_json::to_vec(&*env)?)
                    };
                    self.db
                        .prepare_cached("INSERT INTO events VALUES(?,?,?,?,?,?)")?
                        .execute(params![self.id, self.seq, first, kind, payload, boundary])?;
                }
            }
        }
        Ok(())
    }

    pub fn finish(self, meta: &mut SessionMeta) -> Result<()> {
        meta.last_seq = self.seq;
        meta.access = meta.access.persistent();
        self.db
            .prepare_cached("UPDATE sessions SET seq=?,turn=?,meta=? WHERE id=?")?
            .execute(params![
                self.seq,
                self.turn,
                serde_json::to_vec(meta)?,
                self.id
            ])?;
        Ok(())
    }
}

fn delta(kind: &EventKind) -> Option<(i64, &str)> {
    match kind {
        EventKind::MessageDelta { text } => Some((1, text)),
        EventKind::ThoughtDelta { text } => Some((2, text)),
        _ => None,
    }
}

#[derive(serde::Deserialize)]
struct Delta<'a>(u64, #[serde(borrow)] Cow<'a, str>);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Read {
    Replay,
    Page,
}

pub(super) fn events(
    db: &Connection,
    id: &str,
    after: u64,
    through: u64,
    mode: Read,
) -> Result<Vec<EventEnvelope>> {
    if after >= through {
        return Ok(Vec::new());
    }
    let mut query = db.prepare_cached(
        "SELECT seq,first,kind,payload FROM events
        WHERE session=? AND seq>? ORDER BY seq",
    )?;
    let mut rows = query.query(params![id, after])?;
    let mut out: Vec<EventEnvelope> = Vec::new();
    let mut expected = after + 1;
    let mut bytes = 0;
    while let Some(row) = rows.next()? {
        let last: u64 = row.get(0)?;
        let first: u64 = row.get(1)?;
        if first == 0 || last < first {
            return Err("invalid event range".into());
        }
        if first > through {
            break;
        }
        if first > expected || (!out.is_empty() && first != expected) {
            return Err("history sequence gap or overlap".into());
        }
        expected = last + 1;
        let code: i64 = row.get(2)?;
        let data = row.get_ref(3)?.as_blob()?;
        bytes += data.len();
        if code == 0 {
            let env: EventEnvelope = serde_json::from_slice(data)?;
            if first != last || env.seq != last {
                return Err("inconsistent event cursor".into());
            }
            out.push(env);
        } else {
            let parts: Vec<Delta<'_>> = serde_json::from_slice(data)?;
            if parts.len() as u64 != last - first + 1 {
                return Err("damaged delta block".into());
            }
            for (offset, Delta(ts, text)) in parts.into_iter().enumerate() {
                let seq = first + offset as u64;
                if seq <= after {
                    continue;
                }
                if seq > through {
                    break;
                }
                if mode == Read::Page
                    && let Some(prev) = out.last_mut()
                {
                    match (code, &mut prev.kind) {
                        (1, EventKind::MessageDelta { text: target })
                        | (2, EventKind::ThoughtDelta { text: target }) => {
                            target.push_str(&text);
                            prev.seq = seq;
                            prev.ts = ts;
                            continue;
                        }
                        _ => {}
                    }
                }
                let text = text.into_owned();
                let kind = match code {
                    1 => EventKind::MessageDelta { text },
                    2 => EventKind::ThoughtDelta { text },
                    _ => return Err("unknown delta type".into()),
                };
                out.push(EventEnvelope::new(seq, ts, kind));
            }
        }
        if last >= through || (mode == Read::Replay && (out.len() >= 256 || bytes >= 512 * 1024)) {
            break;
        }
    }
    if mode == Read::Page && out.last().map(|e| e.seq) != Some(through) {
        return Err("missing history records".into());
    }
    Ok(out)
}

fn partial_text(db: &Connection, id: &str, mut after: u64, through: u64) -> Result<String> {
    let mut partial = String::new();
    while after < through {
        let batch = events(db, id, after, through, Read::Replay)?;
        if batch.is_empty() {
            return Err("missing history records".into());
        }
        for event in batch {
            if event.seq != after + 1 {
                return Err("history sequence gap".into());
            }
            after = event.seq;
            if let EventKind::MessageDelta { text } = event.kind {
                partial.push_str(&text);
            }
        }
    }
    Ok(partial)
}

pub(super) fn page(
    db: &Connection,
    id: &str,
    before: Option<u64>,
    instance: String,
) -> Result<HistoryPage> {
    let (phase, end): (TurnPhase, u64) = db
        .prepare_cached("SELECT meta,seq FROM sessions WHERE id=?")?
        .query_row([id], |r| {
            let end = r.get(1)?;
            let phase = r
                .get_ref(0)?
                .as_blob()
                .ok()
                .and_then(|bytes| serde_json::from_slice::<SessionMeta>(bytes).ok())
                .filter(|m| m.id == id && m.last_seq == end)
                .map_or(TurnPhase::Idle, |m| m.status);
            Ok((phase, end))
        })?;
    let through = before.map_or(end, |b| b.saturating_sub(1).min(end));
    let starts = db
        .prepare_cached(
            "SELECT first FROM events WHERE session=? AND boundary=1
        AND first<=? ORDER BY first DESC LIMIT 51",
        )?
        .query_map(params![id, through], |row| row.get::<_, u64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut first = starts.iter().take(50).next_back().copied().unwrap_or(1);
    if starts.len() > 1 {
        let mut sizes = db.prepare_cached(
            "SELECT first, boundary, length(payload) FROM events
            WHERE session=? AND seq>=? AND seq<=? ORDER BY seq DESC",
        )?;
        let mut rows = sizes.query(params![id, first, through])?;
        let mut bytes = 0u64;
        let mut newer = None;
        while let Some(row) = rows.next()? {
            bytes += row.get::<_, u64>(2)?;
            if row.get::<_, bool>(1)? {
                if bytes > 1024 * 1024
                    && let Some(boundary) = newer
                {
                    first = boundary;
                    break;
                }
                newer = Some(row.get::<_, u64>(0)?);
            }
        }
    }
    let mut result = events(
        db,
        id,
        first.checked_sub(1).ok_or("invalid page cursor")?,
        through,
        Read::Page,
    )?;
    let mut resolved = std::collections::HashSet::new();
    for event in &result {
        if let EventKind::PermissionResolved { req_id, .. } = &event.kind {
            resolved.insert(req_id.clone());
        }
    }
    result.retain(|e| match &e.kind {
        EventKind::PermissionRequest { req_id, .. } => !resolved.contains(req_id),
        EventKind::PermissionResolved { .. } => false,
        _ => true,
    });
    Ok(HistoryPage {
        events: result,
        through,
        before: (first > 1).then_some(first),
        instance,
        phase,
    })
}

fn has_staged(db: &Connection, id: &str) -> Result<bool> {
    Ok(db
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM staged_results WHERE session=?)")?
        .query_row([id], |r| r.get(0))?)
}

fn restore_one(db: &mut Connection, meta: &mut SessionMeta) -> Result<()> {
    let pending = db
        .prepare_cached("SELECT kind,name,first FROM pending WHERE session=? ORDER BY first")?
        .query_map([&meta.id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, u64>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let interrupted = meta.status != TurnPhase::Idle;
    if pending.is_empty() && !interrupted {
        if has_staged(db, &meta.id)? {
            return Err("idle session with uncommitted tool results".into());
        }
        return Ok(());
    }
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let mut writer = Write::new(&tx, &meta.id)?;
    let mut changes = Vec::new();
    let mut seq = writer.seq;
    let mut emit = |kind| {
        seq += 1;
        Entry::Event(Arc::new(EventEnvelope::new(
            seq,
            crate::config::now_ms(),
            kind,
        )))
    };
    batch::finish(&tx, &meta.id, writer.turn, true)?;
    for (kind, name, start) in pending {
        match kind.as_str() {
            "text" => {
                let partial = partial_text(
                    &tx,
                    &meta.id,
                    start.checked_sub(1).ok_or("invalid pending cursor")?,
                    writer.seq,
                )?;
                if interrupted && !partial.trim().is_empty() {
                    changes.push(Entry::Message(Message::assistant(partial)));
                }
                changes.push(emit(EventKind::MessageDone));
            }
            "thought" => changes.push(emit(EventKind::ThoughtDone)),
            "permission" => changes.push(emit(EventKind::PermissionResolved {
                req_id: name,
                option_id: None,
            })),
            "tool" => changes.push(emit(EventKind::ToolCallUpdate {
                id: name,
                status: Some(ToolStatus::Cancelled),
                title: None,
                content: Some("Server restarted. Outcome unknown, verify before retrying.".into()),
            })),
            _ => return Err("unknown pending operation".into()),
        }
    }
    if interrupted {
        changes.push(emit(EventKind::SystemNotice {
            text: "Server restarted before this turn finished. Verify the last operation before continuing.".into(),
        }));
        changes.push(emit(EventKind::TurnState {
            state: TurnPhase::Idle,
        }));
    }
    meta.status = TurnPhase::Idle;
    writer.push(changes)?;
    writer.finish(meta)?;
    tx.commit()?;
    Ok(())
}

pub(super) fn restore(db: &mut Connection) -> Result<Vec<(SessionMeta, bool)>> {
    let mut sessions = Vec::new();
    let mut recovery = Vec::new();
    {
        let mut stmt = db.prepare(
            "SELECT id,meta,seq,
             turn BETWEEN 0 AND seq AND seq=coalesce((SELECT max(e.seq) FROM events e WHERE e.session=s.id),0),
             EXISTS(SELECT 1 FROM pending WHERE session=s.id) OR
             EXISTS(SELECT 1 FROM staged_results WHERE session=s.id)
             FROM sessions s")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let Ok(key) = row.get_ref(0)?.as_str() else {
                tracing::error!("unreadable session key, record retained");
                continue;
            };
            let id = key.to_owned();
            if !crate::config::valid_session_id(&id) {
                tracing::error!("unaddressable session header, record retained");
                continue;
            }
            let seq = row.get::<_, u64>(2).ok();
            let header = row
                .get_ref(1)?
                .as_blob()
                .ok()
                .and_then(|b| serde_json::from_slice::<SessionMeta>(b).ok());
            match header {
                Some(meta)
                    if meta.id == id
                        && Some(meta.last_seq) == seq
                        && crate::config::valid_project_name(&meta.project)
                        && meta.access != forge_protocol::AccessPolicy::Auto =>
                {
                    let mut meta = meta;
                    let isolated = !row.get::<_, bool>(3)?;
                    if isolated {
                        tracing::error!(session = %id, "invalid event cursor, session isolated");
                        meta.status = TurnPhase::Idle;
                        meta.access = forge_protocol::AccessPolicy::ReadOnly;
                    } else if meta.status != TurnPhase::Idle || row.get::<_, bool>(4)? {
                        recovery.push(sessions.len());
                    }
                    sessions.push((meta, isolated))
                }
                _ => {
                    tracing::error!(session = %id, "invalid header, session isolated");
                    sessions.push((
                        SessionMeta {
                            id,
                            project: "recovery".into(),
                            title: "Damaged session".into(),
                            status: TurnPhase::Idle,
                            access: forge_protocol::AccessPolicy::ReadOnly,
                            last_seq: seq.unwrap_or_default(),
                            usage: Default::default(),
                            created_at: 0,
                            updated_at: 0,
                            turns: 0,
                        },
                        true,
                    ));
                }
            }
        }
    }
    for index in recovery {
        let (meta, isolated) = &mut sessions[index];
        let mut candidate = meta.clone();
        match restore_one(db, &mut candidate) {
            Ok(()) => *meta = candidate,
            Err(e) if super::failure_kind(e.as_ref()) == "record" => {
                tracing::error!(session = %meta.id, "isolating invalid transcript: {e}");
                *isolated = true;
                meta.status = TurnPhase::Idle;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(sessions)
}
