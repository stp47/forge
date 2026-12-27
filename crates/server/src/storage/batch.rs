use std::collections::BTreeMap;

use rusqlite::{Connection, params};

use super::{Result, records::append};
use crate::engine::{
    history,
    llm::{Message, Role},
};

#[derive(serde::Deserialize)]
struct ResultHeader {
    role: Role,
    tool_call_id: String,
}

pub(super) fn stage(
    db: &Connection,
    id: &str,
    turn: u64,
    index: usize,
    msg: Message,
) -> Result<()> {
    let mid = append(db, id, turn, msg, None)?;
    db.prepare_cached("INSERT INTO staged_results VALUES(?,?,?)")?
        .execute(params![id, index, mid])?;
    Ok(())
}

pub(super) fn finish(db: &Connection, id: &str, turn: u64, interrupted: bool) -> Result<()> {
    let mut staged = BTreeMap::new();
    let mut total = 0usize;
    {
        let mut stmt = db.prepare_cached(
            "SELECT s.ordinal,m.id,m.body,
            (SELECT count(*) FROM images WHERE message=m.id),m.session=s.session AND m.turn=? AND m.position IS NULL
            FROM staged_results s JOIN messages m ON m.id=s.message
            WHERE s.session=? ORDER BY s.ordinal",
        )?;
        let mut rows = stmt.query(params![turn, id])?;
        while let Some(row) = rows.next()? {
            let msg: ResultHeader = serde_json::from_slice(row.get_ref(2)?.as_blob()?)?;
            if !row.get::<_, bool>(4)?
                || msg.role != Role::Tool
                || msg.tool_call_id.trim().is_empty()
            {
                return Err("invalid staged tool result".into());
            }
            let count = row.get::<_, usize>(3)?;
            total += count;
            staged.insert(
                row.get::<_, usize>(0)?,
                (row.get::<_, i64>(1)?, msg.tool_call_id, count),
            );
        }
    }
    let (mut position, assistant) = {
        let mut stmt = db.prepare_cached(
            "SELECT position,body,turn FROM messages WHERE session=?
             AND position IS NOT NULL ORDER BY position DESC LIMIT 1",
        )?;
        let mut rows = stmt.query([id])?;
        let Some(row) = rows.next()? else {
            if staged.is_empty() && interrupted {
                return Ok(());
            }
            return Err("tool results without a request".into());
        };
        let assistant: Message = serde_json::from_slice(row.get_ref(1)?.as_blob()?)?;
        if assistant.tool_calls.is_empty() && staged.is_empty() && interrupted {
            return Ok(());
        }
        if assistant.role != Role::Assistant
            || assistant.tool_calls.is_empty()
            || row.get::<_, u64>(2)? != turn
        {
            return Err("missing tool request in the current turn".into());
        }
        (row.get::<_, i64>(0)?, assistant)
    };
    let mut images = Vec::new();
    for (index, call) in assistant.tool_calls.into_iter().enumerate() {
        position += 1;
        if let Some((mid, actual, count)) = staged.remove(&index) {
            if actual != call.id {
                return Err("tool result has the wrong call ID".into());
            }
            if db
                .prepare_cached("UPDATE messages SET position=? WHERE id=? AND position IS NULL")?
                .execute(params![position, mid])?
                != 1
            {
                return Err("invalid staged tool result".into());
            }
            if count > 0 {
                images.push(mid);
            }
        } else if interrupted {
            append(db, id, turn, history::synthetic(&call.id), Some(position))?;
        } else {
            return Err("missing result in completed tool batch".into());
        }
    }
    if !staged.is_empty() {
        return Err("unexpected tool result".into());
    }
    if total > 0 {
        let msg = history::image_message(total);
        let target = append(db, id, turn, msg, Some(position + 1))?;
        for (ordinal, source) in images.into_iter().enumerate() {
            db.prepare_cached("INSERT INTO image_groups VALUES(?,?,?)")?
                .execute(params![target, ordinal, source])?;
        }
    }
    db.prepare_cached("DELETE FROM staged_results WHERE session=?")?
        .execute([id])?;
    Ok(())
}
