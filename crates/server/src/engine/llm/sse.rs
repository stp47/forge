use super::{LlmError, MAX_EVENT_BYTES};

#[derive(Default)]
pub(super) struct Decoder {
    fragment: Vec<u8>,
    data: String,
    bytes: usize,
    seen_line: bool,
    skip_lf: bool,
    error: bool,
    dispatched: bool,
}

pub(super) struct Event<'a> {
    pub data: &'a str,
    pub error: bool,
}

impl Decoder {
    pub fn next<'a>(&'a mut self, chunk: &mut &[u8]) -> Result<Option<Event<'a>>, LlmError> {
        if self.dispatched {
            self.dispatched = false;
            self.data.clear();
            self.error = false;
        }
        while !chunk.is_empty() {
            if self.skip_lf {
                self.skip_lf = false;
                if chunk[0] == b'\n' {
                    *chunk = &chunk[1..];
                    continue;
                }
            }
            let n = memchr::memchr2(b'\r', b'\n', chunk).unwrap_or(chunk.len());
            if n > MAX_EVENT_BYTES.saturating_sub(self.bytes) {
                return Err(LlmError::Protocol("single SSE event too large".into()));
            }
            self.bytes += n;
            let (part, rest) = chunk.split_at(n);
            let Some((&delimiter, rest)) = rest.split_first() else {
                self.fragment.extend_from_slice(part);
                *chunk = &[];
                return Ok(None);
            };
            *chunk = rest;
            self.skip_lf = delimiter == b'\r';
            let raw = if self.fragment.is_empty() {
                part
            } else {
                self.fragment.extend_from_slice(part);
                self.fragment.as_slice()
            };
            let mut line = std::str::from_utf8(raw)
                .map_err(|_| LlmError::Protocol("invalid UTF-8 in stream".into()))?;
            if !self.seen_line {
                self.seen_line = true;
                line = line.strip_prefix('\u{feff}').unwrap_or(line);
            }
            if line.is_empty() {
                self.bytes = 0;
                self.fragment.clear();
                if self.data.pop().is_some() || self.error {
                    self.dispatched = true;
                    return Ok(Some(Event {
                        data: &self.data,
                        error: self.error,
                    }));
                }
                continue;
            }
            self.bytes += 1;
            let (name, value) = line.split_once(':').unwrap_or((line, ""));
            let value = value.strip_prefix(' ').unwrap_or(value);
            match name {
                "data" => {
                    self.data.push_str(value);
                    self.data.push('\n');
                }
                "event" => self.error = value == "error",
                _ => {}
            }
            self.fragment.clear();
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(parts: &[&[u8]]) -> Result<Vec<(bool, String)>, LlmError> {
        let mut decoder = Decoder::default();
        let mut received = Vec::new();
        for &mut_chunk in parts {
            let mut chunk = mut_chunk;
            while let Some(event) = decoder.next(&mut chunk)? {
                received.push((event.error, event.data.to_owned()));
            }
        }
        Ok(received)
    }

    #[test]
    fn all_chunk_splits_preserve_bom_utf8_mixed_line_endings_and_comments() {
        let input = "\u{feff}data: ø🚀\r\n\r\n: keep-alive\n\nevent: error\rdata: a\rdata:  b\r\rdata: [DONE]\n\r\n";
        let expected = vec![
            (false, "ø🚀".into()),
            (true, "a\n b".into()),
            (false, "[DONE]".into()),
        ];
        let bytes = input.as_bytes();
        for i in 0..=bytes.len() {
            assert_eq!(
                decode(&[&bytes[..i], &bytes[i..]]).unwrap(),
                expected,
                "split {i}"
            );
        }
        assert_eq!(
            decode(&bytes.chunks(1).collect::<Vec<_>>()).unwrap(),
            expected
        );
    }

    #[test]
    fn incomplete_payloads_are_never_dispatched() {
        let input = b"data:\ndata:  a\ndata\n\ndata: b\n";
        assert_eq!(decode(&[input]).unwrap(), [(false, "\n a\n".to_owned())]);
        assert!(decode(&[b"data: \xff\n\n"]).is_err());
    }

    #[test]
    fn the_limit_applies_per_event_even_across_chunks() {
        let mut full = b"data: ".to_vec();
        full.resize(MAX_EVENT_BYTES, b'x');
        assert!(decode(&[&full, b"x"]).is_err());
        assert!(decode(&[&full, b"\ndata:x\n\n"]).is_err());
        assert_eq!(
            decode(&[&full, b"\r", b"\n\r\n", &full, b"\n\n"])
                .unwrap()
                .len(),
            2
        );
    }
}
