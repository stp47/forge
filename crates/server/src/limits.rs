use std::time::Duration;

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub max_steps: usize,
    pub active_secs: u64,
    pub wait_secs: u64,
    pub shell_slots: usize,
    pub shells_per_agent: usize,
    pub bash_secs: u64,
    pub bash_max_secs: u64,
    pub subagent_steps: usize,
    pub subagent_secs: u64,
    pub subagent_slots: usize,
}

impl Limits {
    #[must_use]
    pub fn shell_width(self) -> usize {
        self.shells_per_agent.min(self.shell_slots)
    }

    pub fn load(lookup: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let read = |key: &str, fallback: u64, max: u64| -> Result<u64, String> {
            let Some(raw) = lookup(key) else {
                return Ok(fallback);
            };
            raw.trim()
                .parse::<u64>()
                .ok()
                .filter(|value| (1..=max).contains(value))
                .ok_or_else(|| format!("{key} must be an integer in 1..={max}"))
        };
        let limits = Self {
            max_steps: read("FORGE_MAX_STEPS", 6_000, 1_000_000)? as usize,
            active_secs: read("FORGE_TURN_TIMEOUT_SECS", 86_400, 30 * 86_400)?,
            wait_secs: read("FORGE_PERMISSION_TIMEOUT_SECS", 7 * 86_400, 90 * 86_400)?,
            shell_slots: read("FORGE_MAX_SHELLS", 15, 64)? as usize,
            shells_per_agent: read("FORGE_MAX_SHELLS_PER_AGENT", 6, 64)? as usize,
            bash_secs: read("FORGE_BASH_TIMEOUT_SECS", 120, 86_400)?,
            bash_max_secs: read("FORGE_BASH_MAX_TIMEOUT_SECS", 3_600, 86_400)?,
            subagent_steps: read("FORGE_SUBAGENT_MAX_STEPS", 128, 1_000_000)? as usize,
            subagent_secs: read("FORGE_SUBAGENT_TIMEOUT_SECS", 1_800, 86_400)?,
            subagent_slots: read("FORGE_MAX_SUBAGENTS", 5, 8)? as usize,
        };
        if limits.bash_secs > limits.bash_max_secs {
            return Err("FORGE_BASH_TIMEOUT_SECS exceeds FORGE_BASH_MAX_TIMEOUT_SECS".into());
        }
        Ok(limits)
    }
}

impl Default for Limits {
    fn default() -> Self {
        Self::load(|_| None).expect("valid built-in limits")
    }
}

#[derive(Clone, Copy)]
pub(crate) struct TurnClock {
    since: tokio::time::Instant,
    waiting: bool,
    active: Duration,
    wait: Duration,
}

impl TurnClock {
    pub fn new(limits: Limits) -> Self {
        Self {
            since: tokio::time::Instant::now(),
            waiting: false,
            active: Duration::from_secs(limits.active_secs),
            wait: Duration::from_secs(limits.wait_secs),
        }
    }

    pub fn set_waiting(&mut self, waiting: bool) {
        let now = tokio::time::Instant::now();
        let balance = if self.waiting {
            &mut self.wait
        } else {
            &mut self.active
        };
        *balance = balance.saturating_sub(now - self.since);
        self.since = now;
        self.waiting = waiting;
    }

    pub async fn expired(mut rx: tokio::sync::watch::Receiver<Self>) -> &'static str {
        loop {
            let clock = *rx.borrow_and_update();
            let elapsed = clock.since.elapsed();
            if clock.active.is_zero() || (!clock.waiting && elapsed >= clock.active) {
                return "turn active time limit reached";
            }
            if clock.wait.is_zero() || (clock.waiting && elapsed >= clock.wait) {
                return "turn user response time limit reached";
            }
            let remaining = if clock.waiting {
                clock.wait
            } else {
                clock.active
            };
            tokio::select! {
                _ = tokio::time::sleep_until(clock.since + remaining) => {}
                changed = rx.changed() => {
                    if changed.is_err() {
                        return "turn clock stopped";
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overrides_are_checked() {
        let limits = Limits::load(|k| (k == "FORGE_MAX_STEPS").then(|| " 20 ".into())).unwrap();
        assert_eq!(limits.max_steps, 20);
        assert_eq!(limits.subagent_slots, 5);
        assert_eq!(limits.shell_slots, 15);
        assert_eq!(limits.shell_width(), 6);
        for value in ["0", "65", "invalid"] {
            assert!(
                Limits::load(|k| (k == "FORGE_MAX_SHELLS_PER_AGENT").then(|| value.into()))
                    .is_err()
            );
        }
        let small = Limits::load(|k| (k == "FORGE_MAX_SHELLS").then(|| "2".into())).unwrap();
        assert_eq!(small.shell_width(), 2);
        let serial =
            Limits::load(|k| (k == "FORGE_MAX_SHELLS_PER_AGENT").then(|| "1".into())).unwrap();
        assert_eq!(serial.shell_width(), 1);
        assert!(Limits::load(|k| (k == "FORGE_MAX_SHELLS").then(|| "65".into())).is_err());
        assert!(Limits::load(|_| Some("0".into())).is_err());
        assert!(
            Limits::load(|k| (k == "FORGE_BASH_MAX_TIMEOUT_SECS").then(|| "5".into())).is_err()
        );
    }

    #[tokio::test]
    async fn both_deadlines_survive_a_rapid_phase_change() {
        for waiting in [false, true] {
            let limits = Limits {
                active_secs: 1,
                wait_secs: 1,
                ..Default::default()
            };
            let mut clock = TurnClock::new(limits);
            clock.set_waiting(waiting);
            clock.since -= Duration::from_secs(2);
            clock.set_waiting(!waiting);
            let (_tx, rx) = tokio::sync::watch::channel(clock);
            let reason = TurnClock::expired(rx).await;
            assert_eq!(reason.contains("user response"), waiting);
        }
    }

    #[test]
    fn time_is_charged_to_the_current_balance_only() {
        let mut clock = TurnClock::new(Limits::default());
        clock.since -= Duration::from_secs(60);
        clock.set_waiting(true);
        let active = clock.active;
        assert!(active <= Duration::from_secs(86_340));
        assert_eq!(clock.wait, Duration::from_secs(604_800));
        clock.since -= Duration::from_secs(90);
        clock.set_waiting(false);
        assert_eq!(clock.active, active);
        assert!(clock.wait <= Duration::from_secs(604_710));
    }
}
