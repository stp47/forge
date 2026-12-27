use std::collections::{HashSet, VecDeque};
use std::hash::{DefaultHasher, Hash, Hasher};

use forge_protocol::ToolStatus;
use serde_json::Value;

use super::llm::{ImagePart, ToolCall};
use super::{prompt, tools};

const MAX_PERIOD: usize = 4;
const MAX_FOLLOW_UPS: u8 = 2;

pub(super) enum Decision {
    Finish,
    Stop(&'static str, &'static str),
    Error(&'static str),
    FollowUp(&'static str, &'static str),
    Execute { args: Vec<Value>, signature: u64 },
}

#[derive(Default)]
pub(super) struct Cycle {
    follow_ups: u8,
    repaired: bool,
    redirected: bool,
    denied: HashSet<u64>,
    observations: VecDeque<(u64, u64)>,
}

struct Arguments(Value);

impl<'de> serde::Deserialize<'de> for Arguments {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Object;
        impl<'de> serde::de::Visitor<'de> for Object {
            type Value = Arguments;

            fn expecting(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                out.write_str("a tool argument object with unique fields")
            }

            fn visit_map<M: serde::de::MapAccess<'de>>(
                self,
                mut map: M,
            ) -> Result<Arguments, M::Error> {
                let mut fields = serde_json::Map::new();
                while let Some(key) = map.next_key::<String>()? {
                    if fields.contains_key(&key) {
                        return Err(serde::de::Error::custom("duplicate argument"));
                    }
                    let value = if key == "edits" {
                        let edits = map.next_value::<Vec<Arguments>>()?;
                        Value::Array(edits.into_iter().map(|item| item.0).collect())
                    } else {
                        map.next_value()?
                    };
                    fields.insert(key, value);
                }
                Ok(Arguments(Value::Object(fields)))
            }
        }
        deserializer.deserialize_map(Object)
    }
}

pub(super) fn parse_args(raw: &str) -> Result<Value, serde_json::Error> {
    serde_json::from_str::<Arguments>(raw).map(|args| args.0)
}

fn valid_bash_args(args: &Value) -> bool {
    args.as_object().is_some_and(|o| {
        o.keys().all(|key| {
            matches!(
                key.as_str(),
                "command" | "timeout_ms" | "parallel" | "allow_net"
            )
        })
    }) && args["command"]
        .as_str()
        .is_some_and(|s| !s.trim().is_empty() && !s.contains('\0'))
        && args.get("parallel").is_none_or(Value::is_boolean)
        && args.get("allow_net").is_none_or(Value::is_boolean)
        && args.get("timeout_ms").is_none_or(Value::is_u64)
}

fn hash_action(name: &str, args: &Value, state: &mut DefaultHasher) {
    name.hash(state);
    if name == "bash" {
        args["command"].hash(state);
        args["timeout_ms"].hash(state);
        args["allow_net"].hash(state);
    } else {
        args.hash(state);
    }
}

impl Cycle {
    pub fn decide(&mut self, finish: Option<&str>, text: &str, calls: &[ToolCall]) -> Decision {
        use Decision::*;
        let visible = !text.trim().is_empty();
        match finish {
            Some("refusal" | "content_filter") => {
                Stop("refusal", "the provider declined the response")
            }
            Some("length" | "max_tokens") if !calls.is_empty() => Stop(
                "max_tokens",
                "the model hit its output limit during a tool call. No tools from this batch were run",
            ),
            Some("length" | "max_tokens") if !visible => Stop(
                "max_tokens",
                "the model exhausted its output budget without a visible answer. Check the provider limit and reasoning effort",
            ),
            Some("length" | "max_tokens") => self.follow_up(
                prompt::CONTINUE_NUDGE,
                "the reply hit the token limit, continuing automatically",
                Stop("max_tokens", "automatic continuation limit reached"),
            ),
            Some("tool_calls" | "function_call") => self.batch(calls),
            Some("stop" | "end_turn") | None if calls.is_empty() => {
                if !visible {
                    return self.follow_up(
                        prompt::EMPTY_NUDGE,
                        "the model returned an empty reply, asking again",
                        Error("the model returned no visible answer after automatic follow-ups"),
                    );
                }
                Finish
            }
            _ => {
                Error("unexpected model finish reason or incomplete tool batch. No tools were run")
            }
        }
    }

    fn follow_up(
        &mut self,
        message: &'static str,
        notice: &'static str,
        exhausted: Decision,
    ) -> Decision {
        if self.follow_ups >= MAX_FOLLOW_UPS {
            return exhausted;
        }
        self.follow_ups += 1;
        Decision::FollowUp(message, notice)
    }

    fn batch(&mut self, calls: &[ToolCall]) -> Decision {
        use Decision::*;
        let mut ids = HashSet::with_capacity(calls.len());
        let mut args = Vec::with_capacity(calls.len());
        let mut signature = DefaultHasher::new();
        if calls.is_empty() {
            return Error("the model requested tools without sending any calls");
        }
        for call in calls {
            if call.id.trim().is_empty() || call.name.trim().is_empty() || !ids.insert(&call.id) {
                return Error(
                    "missing or duplicate tool identity. No tools from this batch were run",
                );
            }
            let Some(value) = parse_args(&call.arguments)
                .ok()
                .filter(|v| call.name != "bash" || valid_bash_args(v))
            else {
                let error = Error("invalid tool arguments. No tools from this batch were run");
                if self.repaired || !self.denied.is_empty() {
                    return error;
                }
                self.repaired = true;
                return self.follow_up(
                    prompt::ARGUMENT_NUDGE,
                    "requesting corrected tool arguments",
                    error,
                );
            };
            hash_action(&call.name, &value, &mut signature);
            args.push(value);
        }
        let signature = signature.finish();
        let cap_repeats = calls
            .iter()
            .any(|call| matches!(call.name.as_str(), "edit" | "bash" | "subagent"));
        if self.repeats(signature, cap_repeats) {
            let stop = Stop(
                "aborted",
                "stopped a repeated tool sequence before running it again",
            );
            let reads = calls
                .iter()
                .all(|c| tools::is_parallel_safe(&c.name) || c.name == "recall");
            if reads && !self.redirected && self.denied.is_empty() {
                self.redirected = true;
                return self.follow_up(
                    prompt::LOOP_NUDGE,
                    "repeated tool calls skipped, checking for a different approach",
                    stop,
                );
            }
            return stop;
        }
        Execute { args, signature }
    }

    fn repeats(&self, next: u64, cap_repeats: bool) -> bool {
        let recent = &self.observations;
        let n = recent.len();
        (1..=MAX_PERIOD.min(n / 2)).any(|p| {
            let start = n - 2 * p;
            recent[start].0 == next
                && (0..p).all(|offset| {
                    let a = recent[start + offset];
                    let b = recent[start + p + offset];
                    a == b || (p == 1 && cap_repeats && a.0 == b.0)
                })
        })
    }

    pub fn record(&mut self, signature: u64, results: &[u64]) {
        let mut output = DefaultHasher::new();
        results.hash(&mut output);
        if self.observations.len() == 2 * MAX_PERIOD {
            self.observations.pop_front();
        }
        self.observations.push_back((signature, output.finish()));
        self.follow_ups = 0;
        self.repaired = false;
    }

    fn denial_key(name: &str, args: &Value) -> u64 {
        let mut hash = DefaultHasher::new();
        name.hash(&mut hash);
        if name == "bash" {
            args["command"].hash(&mut hash);
        } else {
            args.hash(&mut hash);
        }
        hash.finish()
    }

    pub fn denied(&mut self, name: &str, args: &Value) {
        self.denied.insert(Self::denial_key(name, args));
    }

    pub fn was_denied(&self, name: &str, args: &Value) -> bool {
        !self.denied.is_empty() && self.denied.contains(&Self::denial_key(name, args))
    }
}

pub(super) fn observation(status: ToolStatus, content: &str, images: &[ImagePart]) -> u64 {
    let mut out = DefaultHasher::new();
    std::mem::discriminant(&status).hash(&mut out);
    content.hash(&mut out);
    for image in images {
        image.mime.hash(&mut out);
        image.base64.hash(&mut out);
    }
    out.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn call(name: &str, arguments: &str, id: &str) -> ToolCall {
        ToolCall {
            id: id.into(),
            name: name.into(),
            arguments: arguments.into(),
        }
    }

    fn execute(cycle: &mut Cycle, call: ToolCall, result: u64) {
        let Decision::Execute { signature, .. } = cycle.decide(Some("tool_calls"), "", &[call])
        else {
            panic!("expected execution");
        };
        cycle.record(signature, &[result]);
    }

    #[test]
    fn delegation_timings_do_not_hide_a_repeated_task() {
        let mut cycle = Cycle::default();
        let args = r#"{"title":"inspect","prompt":"look"}"#;
        for n in 1..=2 {
            execute(&mut cycle, call("subagent", args, "id"), n);
        }
        assert!(matches!(
            cycle.decide(Some("tool_calls"), "", &[call("subagent", args, "other")]),
            Decision::FollowUp(..)
        ));
    }

    #[test]
    fn short_periods_require_two_identical_sequences() {
        for period in 1..=MAX_PERIOD {
            let mut cycle = Cycle::default();
            for i in 0..2 * period {
                let args = json!({"path": i % period, "limit": 1});
                execute(&mut cycle, call("read", &args.to_string(), "a"), 7);
            }
            let next = call("read", r#"{ "path": 0, "limit" : 1 }"#, "new_id");
            assert!(matches!(
                cycle.decide(Some("tool_calls"), "", std::slice::from_ref(&next)),
                Decision::FollowUp(..)
            ));
            assert!(matches!(
                cycle.decide(Some("tool_calls"), "", &[next]),
                Decision::Stop("aborted", _)
            ));
        }
    }

    #[test]
    fn changing_read_results_are_progress_but_commands_keep_the_ceiling() {
        let mut cycle = Cycle::default();
        for n in 0..30 {
            execute(&mut cycle, call("read", "{}", "x"), n);
        }
        assert_eq!(cycle.observations.len(), 2 * MAX_PERIOD);
        for n in 1..=2 {
            execute(&mut cycle, call("bash", r#"{"command":"check"}"#, "b"), n);
        }
        assert!(matches!(
            cycle.decide(
                Some("tool_calls"),
                "",
                &[call("bash", r#"{"command":"check"}"#, "c")]
            ),
            Decision::Stop("aborted", _)
        ));
    }

    #[test]
    fn denials_are_scoped_to_the_command() {
        let mut cycle = Cycle::default();
        cycle.denied("bash", &json!({"command":"old"}));
        assert!(cycle.was_denied(
            "bash",
            &json!({"command":"old","parallel":true,"timeout_ms":1000})
        ));
        assert!(!cycle.was_denied("bash", &json!({"command":"new"})));
    }

    #[test]
    fn parallel_flags_cannot_hide_a_repeated_bash_action() {
        let mut cycle = Cycle::default();
        for (i, args) in [
            r#"{"command":"check","parallel":false}"#,
            r#"{"parallel":true,"command":"check"}"#,
        ]
        .into_iter()
        .enumerate()
        {
            execute(&mut cycle, call("bash", args, "id"), i as u64);
        }
        let call = call("bash", r#"{"command":"check"}"#, "again");
        assert!(matches!(
            cycle.decide(Some("tool_calls"), "", &[call]),
            Decision::Stop("aborted", _)
        ));
    }

    #[test]
    fn invalid_parallel_bash_arguments_reject_the_batch_before_any_action() {
        for args in [
            json!({"command":"other","parallel":"true"}),
            json!({"command":"other","parallel":1}),
            json!({"command":"other","timout_ms":3000}),
            json!({"command":"other","parallel":null}),
            json!({"command":"other","parallel":[]}),
            json!({"command":"other","allow_net":"false"}),
            json!({"command":"other","timeout_ms":-1}),
            json!({"command":"other","timeout_ms":"1000"}),
            json!({"command":" \n "}),
            json!({"command":"embedded\0null"}),
            json!({"parallel":true}),
        ] {
            let calls = [
                call("bash", r#"{"command":"check","parallel":true}"#, "a"),
                call("bash", &args.to_string(), "b"),
            ];
            let mut cycle = Cycle::default();
            assert!(matches!(
                cycle.decide(Some("tool_calls"), "", &calls),
                Decision::FollowUp(..)
            ));
            assert!(matches!(
                cycle.decide(Some("tool_calls"), "", &calls),
                Decision::Error(_)
            ));
        }
    }

    #[test]
    fn ambiguous_arguments_never_reach_approval_or_execution() {
        for raw in [
            r#"{"command":"one","command":"two"}"#,
            r#"{"path":"one","pa\u0074h":"two","content":"new"}"#,
            r#"{"path":"file","edits":[{"old_text":"x","new_text":"a","new_text":"b"}]}"#,
        ] {
            assert!(parse_args(raw).is_err());
        }
        assert!(parse_args(r#"{"path":"file","edits":[{"old_text":"x","new_text":"y"},{"old_text":"y","new_text":"z"}]}"#).is_ok());
    }

    #[test]
    fn a_completed_batch_allows_a_later_argument_repair_without_clearing_denials() {
        let mut cycle = Cycle::default();
        let broken = [call("read", "{", "a")];
        for i in 0..2 {
            assert!(matches!(
                cycle.decide(Some("tool_calls"), "", &broken),
                Decision::FollowUp(..)
            ));
            execute(&mut cycle, call("read", r#"{"path":"src"}"#, "b"), i);
        }
        cycle.denied("bash", &json!({"command":"old"}));
        execute(&mut cycle, call("read", r#"{"path":"."}"#, "c"), 1);
        assert!(cycle.was_denied("bash", &json!({"command":"old"})));
        assert!(matches!(
            cycle.decide(Some("tool_calls"), "", &broken),
            Decision::Error(_)
        ));
    }

    #[test]
    fn incomplete_or_ambiguous_batches_do_not_run() {
        let mut cycle = Cycle::default();
        let calls = [call("search", "{}", "x"), call("read", "{}", "x")];
        for finish in [None, Some("stop"), Some("unknown"), Some("tool_calls")] {
            assert!(matches!(
                cycle.decide(finish, "", &calls),
                Decision::Error(_)
            ));
        }
        assert!(matches!(
            cycle.decide(Some("tool_calls"), "", &[]),
            Decision::Error(_)
        ));
        let broken = [call("search", "[]", "x")];
        assert!(matches!(
            cycle.decide(Some("tool_calls"), "", &broken),
            Decision::FollowUp(..)
        ));
        assert!(matches!(
            cycle.decide(Some("tool_calls"), "", &broken),
            Decision::Error(_)
        ));
    }
}
