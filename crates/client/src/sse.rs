use std::borrow::Cow;

use forge_protocol::{EventEnvelope, EventKind};

const MAX_PENDING_BYTES: usize = 8 * 1024 * 1024;
const MAX_RETAINED_BYTES: usize = 256 * 1024;

#[derive(Default)]
pub(crate) struct Sse {
    buf: Vec<u8>,
    start: usize,
    off: usize,
}

impl Sse {
    pub(crate) fn receive(
        &mut self,
        bytes: &js_sys::Uint8Array,
        mut last: u64,
        mut apply: impl FnMut(EventEnvelope, u64) -> Result<(), ()>,
    ) -> Result<(), ()> {
        const BLOCK: u32 = 512 * 1024;
        let len = bytes.length();
        if len <= BLOCK {
            self.feed(bytes, len as usize);
            return self.drain(last, &mut apply).map(|_| ());
        }
        let mut offset = 0;
        while offset < len {
            let end = offset.saturating_add(BLOCK).min(len);
            self.feed(&bytes.subarray(offset, end), (end - offset) as usize);
            last = self.drain(last, &mut apply)?;
            offset = end;
        }
        Ok(())
    }

    fn feed(&mut self, u8a: &js_sys::Uint8Array, n: usize) {
        let start = self.buf.len();
        self.buf.resize(start + n, 0);
        u8a.copy_to(&mut self.buf[start..]);
    }

    fn compact(&mut self) {
        if self.start == 0 {
            return;
        }
        self.buf.drain(..self.start);
        self.off -= self.start;
        self.start = 0;
        if self.buf.capacity() > MAX_RETAINED_BYTES && self.buf.len() < MAX_RETAINED_BYTES / 2 {
            self.buf.shrink_to_fit();
        }
    }

    #[cfg(test)]
    #[inline]
    fn feed_slice(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
    }

    #[inline]
    fn next(&mut self) -> Option<&[u8]> {
        loop {
            let Some(p) = memchr::memchr(b'\n', &self.buf[self.off..]) else {
                self.off = self.buf.len();
                return None;
            };
            let i = self.off + p;
            let end = match self.buf.get(i + 1).copied() {
                Some(b'\n') => Some(i + 2),
                Some(b'\r') => match self.buf.get(i + 2).copied() {
                    Some(b'\n') => Some(i + 3),
                    None => return None,
                    _ => None,
                },
                None => return None,
                _ => None,
            };
            if let Some(e) = end {
                let start = self.start;
                self.start = e;
                self.off = e;
                return Some(&self.buf[start..e]);
            }
            self.off = i + 1;
        }
    }
}

fn should_apply(last: u64, id: Option<u64>, seq: u64) -> Result<bool, ()> {
    if seq == 0 || id != Some(seq) {
        return Err(());
    }
    if seq <= last {
        return Ok(false);
    }
    if seq != last + 1 {
        return Err(());
    }
    Ok(true)
}

#[inline]
fn fields(ev: &[u8]) -> (Option<u64>, Option<Cow<'_, [u8]>>) {
    let mut id = None;
    let mut data: Option<Cow<'_, [u8]>> = None;
    let mut pos = 0;
    for end in memchr::memchr_iter(b'\n', ev) {
        let line = &ev[pos..end];
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if let Some(rest) = line.strip_prefix(b"id:") {
            id = std::str::from_utf8(rest.trim_ascii())
                .ok()
                .and_then(|s| s.parse().ok());
        } else if let Some(rest) = line.strip_prefix(b"data:") {
            let rest = rest.strip_prefix(b" ").unwrap_or(rest);
            if let Some(previous) = &mut data {
                let buf = previous.to_mut();
                buf.push(b'\n');
                buf.extend_from_slice(rest);
            } else {
                data = Some(Cow::Borrowed(rest));
            }
        }
        pos = end + 1;
    }
    (id, data)
}

impl Sse {
    fn drain(
        &mut self,
        mut last: u64,
        mut apply: impl FnMut(EventEnvelope, u64) -> Result<(), ()>,
    ) -> Result<u64, ()> {
        let mut pending: Option<EventEnvelope> = None;
        while let Some(ev) = self.next() {
            if ev.len() > MAX_PENDING_BYTES {
                return Err(());
            }
            let (id, data) = fields(ev);
            let Some(data) = data else { continue };
            let env: EventEnvelope = serde_json::from_slice(&data).map_err(|_| ())?;
            if !should_apply(last, id, env.seq)? {
                continue;
            }
            if let Some(prev) = pending.as_mut() {
                match (&mut prev.kind, &env.kind) {
                    (EventKind::MessageDelta { text }, EventKind::MessageDelta { text: more })
                    | (EventKind::ThoughtDelta { text }, EventKind::ThoughtDelta { text: more })
                        if text.len() + more.len() <= 32 * 1024 =>
                    {
                        text.push_str(more);
                        last = env.seq;
                        continue;
                    }
                    _ => {}
                }
            }
            if let Some(prev) = pending.take() {
                apply(prev, last)?;
            }
            last = env.seq;
            if matches!(
                env.kind,
                EventKind::MessageDelta { .. } | EventKind::ThoughtDelta { .. }
            ) {
                pending = Some(env);
            } else {
                apply(env, last)?;
            }
        }
        if let Some(prev) = pending {
            apply(prev, last)?;
        }
        self.compact();
        if self.buf.len() > MAX_PENDING_BYTES {
            return Err(());
        }
        Ok(last)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn events(feeds: &[&[u8]]) -> Vec<Vec<u8>> {
        let mut s = Sse::default();
        let mut out = Vec::new();
        for f in feeds {
            s.feed_slice(f);
            while let Some(ev) = s.next() {
                out.push(ev.to_vec());
            }
            s.compact();
        }
        let tail = s.buf;
        if !tail.is_empty() {
            out.push(tail);
        }
        out
    }

    #[test]
    fn consumed_frames_never_count_towards_the_pending_limit() {
        let mut s = Sse::default();
        for _ in 0..4096 {
            s.feed_slice(b": ping\n\n");
        }
        s.feed_slice(b": ");
        let capacity = s.buf.capacity();
        s.drain(0, |_, _| unreachable!()).unwrap();
        assert_eq!(s.buf, b": ");
        assert_eq!(s.buf.capacity(), capacity);
        s.buf.resize(MAX_PENDING_BYTES - 2, b'x');
        s.feed_slice(b"\n\n: partial\r\n\r");
        s.drain(0, |_, _| unreachable!()).unwrap();
        assert!(s.buf.capacity() <= MAX_RETAINED_BYTES);
        s.feed_slice(b"\n");
        s.drain(0, |_, _| unreachable!()).unwrap();
        assert!(s.buf.is_empty());
        s.buf.resize(MAX_PENDING_BYTES + 1, b'x');
        assert!(s.drain(0, |_, _| unreachable!()).is_err());
    }

    #[test]
    fn lf_and_crlf_events() {
        let evs = events(&[b"data: a\ndata: b\n\n", b"data: c\r\n\r\ndata: d\n\n"]);
        assert_eq!(evs.len(), 3);
        assert_eq!(evs[0], &b"data: a\ndata: b\n\n"[..]);
        assert_eq!(evs[1], &b"data: c\r\n\r\n"[..]);
        assert_eq!(evs[2], &b"data: d\n\n"[..]);
    }

    #[test]
    fn crlf_split_across_chunks() {
        let evs = events(&[b"data: x\r\n\r", b"\ndata: y\r\n\r\n"]);
        assert_eq!(evs.len(), 2);
        assert_eq!(evs[0], &b"data: x\r\n\r\n"[..]);
    }

    #[test]
    fn payload_extraction() {
        assert_eq!(
            fields(b"id: 1\ndata: hello\n\n").1.as_deref(),
            Some(&b"hello"[..])
        );
        assert_eq!(
            fields(b"data: a\ndata: b\n\n").1.as_deref(),
            Some(&b"a\nb"[..])
        );
        assert_eq!(fields(b"event: ping\n\n").1, None);
        assert_eq!(
            fields(b"data:\ndata: b\ndata:\n\n").1.as_deref(),
            Some(&b"\nb\n"[..])
        );
        assert!(matches!(
            fields(b"data: single\n\n").1,
            Some(Cow::Borrowed(_))
        ));
        assert_eq!(fields(b"data:crlf\r\n\n").1.as_deref(), Some(&b"crlf"[..]));
    }

    #[test]
    fn id_parsing_and_tracking() {
        assert_eq!(fields(b"id: 42\ndata: {}\n\n").0, Some(42));
        assert_eq!(fields(b"data: {}\n\n").0, None);
        assert_eq!(fields(b"id: nope\ndata: {}\n\n").0, None);
        assert_eq!(fields(b"id: 1\nid: 7\ndata: {}\n\n").0, Some(7));
        let ev = b": keepalive\n\n".as_slice();
        assert!(fields(ev).1.is_none());
    }
    #[test]
    fn cursor_requires_contiguous_ids_and_ignores_duplicates() {
        assert_eq!(should_apply(9, Some(10), 10), Ok(true));
        assert_eq!(should_apply(9, Some(9), 9), Ok(false));
        for (id, seq) in [(None, 10), (Some(9), 10), (Some(11), 11), (Some(0), 0)] {
            assert!(should_apply(9, id, seq).is_err());
        }
    }
    #[test]
    fn blank_lines_between_frames_do_not_swallow_the_next_id() {
        let frame =
            b"\r\nid: 1\r\ndata: {\"seq\":1,\"ts\":0,\"kind\":{\"type\":\"message_done\"}}\r\n\r\n";
        for at in 0..=frame.len() {
            let mut s = Sse::default();
            let mut last = 0;
            for chunk in [&frame[..at], &frame[at..]] {
                s.feed_slice(chunk);
                s.drain(last, |_, end| {
                    last = end;
                    Ok(())
                })
                .unwrap();
            }
            assert_eq!(last, 1, "split at {at}");
        }
    }

    #[test]
    fn fragmented_unicode_and_crlf_keep_exact_event_boundaries() {
        let bytes = "id: 4\r\ndata: É🦀\r\n\r\n".as_bytes();
        for at in 0..=bytes.len() {
            assert_eq!(events(&[&bytes[..at], &bytes[at..]]), vec![bytes.to_vec()]);
        }
    }

    #[test]
    fn replay_groups_only_adjacent_deltas_and_keeps_both_cursors() {
        let mut parser = Sse::default();
        for (seq, kind) in [
            (1, "thought_delta"),
            (2, "thought_delta"),
            (2, "thought_delta"),
            (3, "thought_done"),
            (4, "message_delta"),
            (5, "message_delta"),
            (6, "message_done"),
        ] {
            parser.feed_slice(format!("id: {seq}\ndata: {{\"seq\":{seq},\"ts\":1,\"kind\":{{\"type\":\"{kind}\",\"text\":\"{seq}🦀\"}}}}\n\n").as_bytes());
        }
        let mut seen = Vec::new();
        parser
            .drain(0, |event, end| {
                let text = match event.kind {
                    EventKind::ThoughtDelta { text } | EventKind::MessageDelta { text } => text,
                    _ => String::new(),
                };
                seen.push((event.seq, end, text));
                Ok(())
            })
            .unwrap();
        assert_eq!(
            seen,
            [
                (1, 2, "1🦀2🦀".into()),
                (3, 3, String::new()),
                (4, 5, "4🦀5🦀".into()),
                (6, 6, String::new())
            ]
        );
        parser.feed_slice(
            b"id: 8\ndata: {\"seq\":8,\"ts\":0,\"kind\":{\"type\":\"message_done\"}}\n\n",
        );
        assert!(parser.drain(6, |_, _| panic!("gap delivered")).is_err());
    }
}
