const FRAME: f64 = 1000.0 / 60.0;
const MAX_SPAN: f64 = 280.0;
const MIN_BYTES_PER_FRAME: f64 = 4.0;
const INITIAL_BYTES_PER_MS: f64 = 0.4;
const JITTER_MARGIN: f64 = 1.12;
const CATCH_UP_BYTES: usize = 8192;

#[derive(Default)]
pub(crate) struct Pacer {
    seen: usize,
    cursor: f64,
    last_frame: f64,
    arrival: f64,
    interval: f64,
    deadline: f64,
}

impl Pacer {
    pub(crate) fn caught_up(&self, rendered: usize) -> bool {
        self.seen <= rendered
    }

    pub(crate) fn advance(&mut self, text: &str, rendered: usize, now: f64) -> usize {
        let end = text.len();
        let pending = end - rendered;
        if pending == 0 || pending >= CATCH_UP_BYTES {
            *self = Self::default();
            return end;
        }

        self.cursor = self.cursor.max(rendered as f64);
        let idle = self.caught_up(rendered);
        let elapsed = if idle {
            FRAME
        } else {
            (now - self.last_frame).max(0.0)
        };
        let start = now - elapsed;
        if self.seen != end {
            let gap = now - self.arrival;
            let remaining = end as f64 - self.cursor;
            let previous = self.seen as f64 - self.cursor;
            let initial = remaining / INITIAL_BYTES_PER_MS;
            self.interval = if self.seen == 0 || gap > 2.0 * MAX_SPAN {
                initial.clamp(FRAME, 200.0)
            } else if self.seen < 12 {
                gap.max(initial).min(MAX_SPAN)
            } else if previous > 0.0 && remaining >= 1.5 * previous && gap < self.interval / 3.0 {
                self.interval
            } else {
                gap.max(self.interval * 0.75 + gap * 0.25).min(MAX_SPAN)
            };
            let mut span = (self.interval * JITTER_MARGIN)
                .min(MAX_SPAN)
                .min(remaining * FRAME / MIN_BYTES_PER_FRAME)
                .max(FRAME);
            if previous > 0.0 {
                span = span.min((self.deadline - start).max(FRAME) * remaining / previous);
            }
            self.deadline = start + span;
            self.arrival = now;
            self.seen = end;
        }
        self.last_frame = now;
        if now >= self.deadline || (idle && pending <= 12 && self.interval < 22.0) {
            self.cursor = end as f64;
            return end;
        }
        self.cursor += (end as f64 - self.cursor) * elapsed / (self.deadline - start);
        boundary(text, self.cursor.round() as usize)
    }
}

fn boundary(text: &str, at: usize) -> usize {
    let mut at = text.ceil_char_boundary(at);
    if at > 0 && text.as_bytes().get(at) == Some(&b'\n') && text.as_bytes()[at - 1] == b'\r' {
        at += 1;
    }
    at
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paced_frames_preserve_utf8_and_line_endings() {
        let text = "é🙂\r\nαβ".repeat(75);
        for i in 0..=text.len() {
            let at = boundary(&text, i);
            assert!(text.is_char_boundary(at) && at >= i);
            assert!(!text[..at].ends_with('\r') || !text[at..].starts_with('\n'));
        }
    }

    #[test]
    fn a_burst_starts_immediately_and_drains_on_time_at_any_refresh_rate() {
        for hz in [30, 60, 90, 120, 144] {
            let mut pacer = Pacer::default();
            let text = "x".repeat(240);
            let mut at = 0;
            let mut updates = 0;
            for frame in 0..=hz {
                let now = 1000.0 * frame as f64 / hz as f64;
                let next = pacer.advance(&text, at, now);
                assert!(next >= at && next <= text.len());
                if frame == 0 {
                    assert!((1..=24).contains(&next));
                }
                updates += usize::from(next > at);
                at = next;
                if at == text.len() {
                    assert!((150.0..=MAX_SPAN + 1000.0 / hz as f64).contains(&now));
                    break;
                }
            }
            assert!(updates >= 6);
            assert_eq!(at, text.len());
        }
    }

    #[test]
    fn regular_and_batched_streams_keep_moving_without_building_up_latency() {
        for period in [1, 2, 6, 12, 15] {
            let mut pacer = Pacer::default();
            let mut text = String::new();
            let mut at = 0;
            let mut paints = 0;
            for i in 0..600 {
                if i % period == 0 {
                    text.push_str(&"abcd ef ".repeat(period));
                }
                let next = pacer.advance(&text, at, i as f64 * FRAME);
                assert!(next >= at);
                paints += usize::from(next > at);
                at = next;
                assert!(text.len() - at <= 16 * 8);
            }
            assert!(paints >= 560, "{period}: {paints}");
        }
    }

    #[test]
    fn adjacent_packets_after_a_long_gap_share_the_playout_window() {
        let mut pacer = Pacer::default();
        let mut text = String::from("1");
        let mut at = pacer.advance(&text, 0, 0.0);
        assert_eq!(at, 1);
        for i in 1..=8 {
            let now = f64::from(i * 400);
            text.push_str(&"x".repeat(200));
            let first = pacer.advance(&text, at, now);
            assert!(first > at && first < at + 50);
            text.push_str(&"y".repeat(200));
            let second = pacer.advance(&text, first, now + FRAME);
            assert!(second > first && second < first + 50);
            let mid = pacer.advance(&text, second, now + 200.0);
            assert!(mid > second && mid < text.len());
            at = pacer.advance(&text, mid, now + MAX_SPAN + FRAME);
            assert_eq!(at, text.len());
        }
    }

    #[test]
    fn new_arrivals_cannot_keep_postponing_older_text() {
        let mut pacer = Pacer::default();
        let mut text = "x".repeat(400);
        let mut at = pacer.advance(&text, 0, 0.0);
        for i in 1..=32 {
            text.push('y');
            at = pacer.advance(&text, at, i as f64 * 8.0);
        }
        assert!(at >= 400);
        assert_eq!(pacer.advance(&text, at, 2000.0), text.len());
    }

    #[test]
    fn snapshots_resume_at_the_visible_offset_and_suspended_frames_catch_up() {
        let mut pacer = Pacer::default();
        let mut text = "a".repeat(22000);
        let at = pacer.advance(&text, 21800, 50.0);
        assert!((21801..22000).contains(&at));
        assert_eq!(pacer.advance(&text, at, 5000.0), text.len());
        text.push_str(&"b".repeat(CATCH_UP_BYTES));
        assert_eq!(pacer.advance(&text, 22000, 5001.0), text.len());
    }
}
