use crate::git::{self, View};
use std::sync::Arc;

use forge_protocol::{
    AccessPolicy, CommandFailure, CommandReport, CommandResult, ContextReport, EventKind,
    SessionReport, SlashCommandInfo, StatusReport, TurnPhase,
};

use crate::config;
use crate::settings::Preference;
use crate::store::{App, Session};

const COMMANDS: &[(&str, &str, &str)] = &[
    ("yolo", "", "toggle automatic approvals for this session"),
    (
        "readonly",
        "",
        "toggle read-only project access and offline Bash",
    ),
    ("context", "", "last context, token usage and cache hits"),
    ("diff", "", "unstaged changes to tracked Git files"),
    ("status", "", "server, session and Git status"),
    ("model", "[ID]", "model for all sessions"),
    ("reasoning", "[level]", "reasoning effort for all sessions"),
];

pub fn catalog() -> Vec<SlashCommandInfo> {
    COMMANDS
        .iter()
        .map(|&(name, args, description)| SlashCommandInfo::new(name, args, description))
        .collect()
}

#[must_use]
pub fn parse(text: &str) -> Option<(String, &str)> {
    let (name, args) = forge_protocol::slash_parts(text)?;
    Some((name.to_ascii_lowercase(), args))
}

#[must_use]
pub fn is_visible(name: &str) -> bool {
    COMMANDS.iter().any(|&(command, ..)| command == name)
}

#[must_use]
pub fn is_hidden(name: &str) -> bool {
    name == "stresstest"
}

#[must_use]
pub fn stress_markdown() -> String {
    use std::fmt::Write as _;

    let mut doc = String::with_capacity(24 * 1024);
    doc.push_str("# stress\n\ncase 1: a 30-column table far wider than the chat column\n\n|");
    for col in 1..=30 {
        let _ = write!(doc, " c{col:02} |");
    }
    doc.push_str("\n|");
    for _ in 1..=30 {
        doc.push_str(" --- |");
    }
    doc.push('\n');
    for row in 1..=40 {
        doc.push('|');
        for col in 1..=30 {
            let _ = write!(doc, " r{row:02}c{col:02} |");
        }
        doc.push('\n');
    }

    doc.push_str("\ncase 2: four unbroken 240-letter runs inside cells\n\n");
    let run = "stress".repeat(40);
    doc.push_str("| a | b | c | d | e | f |\n| --- | --- | --- | --- | --- | --- |\n");
    for row in 1..=12 {
        doc.push('|');
        for col in 1..=6 {
            if row <= 4 && col == 1 {
                let _ = write!(doc, " {run} |");
            } else {
                let _ = write!(doc, " r{row:02}c{col:02} |");
            }
        }
        doc.push('\n');
    }

    doc.push_str("\ncase 3: a display formula of nested roots, wider than the column\n\n$$\\sqrt{");
    for i in 1..=40 {
        if i > 1 {
            doc.push('+');
        }
        let _ = write!(doc, "\\sqrt{{x_{{{i}}}^{{2}}+y_{{{i}}}^{{2}}}}");
    }
    doc.push_str("}$$\n");

    doc.push_str("\ncase 4: one inline run longer than the column\n\n");
    doc.push_str("the run $a_{1}");
    for i in 2..=120 {
        let _ = write!(doc, "+a_{{{i}}}");
    }
    doc.push_str("$ must scroll sideways\n");

    doc.push_str("\ncase 5: a rust fence clamped to 50 lines\n\n```rust\n");
    for i in 0..120 {
        let _ = writeln!(doc, "let v{i:03} = 0;");
    }
    doc.push_str("```\n");

    doc.push_str("\ncase 6: a text fence that scrolls sideways\n\n```text\n");
    let wide = "w".repeat(400);
    for _ in 0..8 {
        doc.push_str(&wide);
        doc.push('\n');
    }
    doc.push_str("```\n");
    doc
}

async fn model_preference(app: &App, field: Preference, args: &str) -> CommandResult {
    if args.is_empty() {
        let defaults = app.default_model();
        let value = field.value(&defaults).to_owned();
        let configured = field.value(&app.cfg.model).to_owned();
        return CommandResult::report(match field {
            Preference::Model => CommandReport::Model { value, configured },
            Preference::Reasoning => CommandReport::Reasoning { value, configured },
        });
    }
    match app.models.change(&app.db, field, args.to_owned()).await {
        Ok(model) => CommandResult::report(CommandReport::Selection {
            model: model.model.clone(),
            effort: model.effort().into(),
        }),
        Err(e) => CommandResult::failure(CommandFailure::Preference(e.to_string())),
    }
}

async fn toggle_access(session: &Arc<Session>, read_only_toggle: bool) -> CommandResult {
    let _init = session.agent_init.lock().await;
    if session.failed() {
        return CommandResult::failure(CommandFailure::Storage);
    }
    if session.is_closing() || session.phase() != TurnPhase::Idle || !session.turn_is_free() {
        return CommandResult::failure(CommandFailure::SettingsBusy);
    }
    let (access, report) = if read_only_toggle {
        let read_only = session.access() != AccessPolicy::ReadOnly;
        let access = if read_only {
            AccessPolicy::ReadOnly
        } else {
            AccessPolicy::Ask
        };
        (access, CommandReport::Access { read_only })
    } else {
        let access = match session.access() {
            AccessPolicy::ReadOnly => return CommandResult::failure(CommandFailure::ReadOnly),
            AccessPolicy::Ask => AccessPolicy::Auto,
            AccessPolicy::Auto => AccessPolicy::Ask,
        };
        (
            access,
            CommandReport::Yolo {
                enabled: access == AccessPolicy::Auto,
            },
        )
    };
    session.set_access(access);
    let result = CommandResult::report(report);
    match session.commit().await {
        Ok(_) => result,
        Err(e) => CommandResult::error(e),
    }
}

pub async fn handle(app: &Arc<App>, session: Option<Arc<Session>>, cmd: &str) -> CommandResult {
    let Some((name, args)) = parse(cmd) else {
        return CommandResult::failure(CommandFailure::InvalidCommand);
    };
    dispatch(app, session, name, args).await
}

pub(crate) async fn dispatch(
    app: &Arc<App>,
    session: Option<Arc<Session>>,
    name: String,
    args: &str,
) -> CommandResult {
    match name.as_str() {
        "model" => model_preference(app, Preference::Model, args).await,
        "reasoning" => model_preference(app, Preference::Reasoning, args).await,
        _ if !args.is_empty() => CommandResult::failure(CommandFailure::UnexpectedArguments(name)),
        "yolo" | "readonly" => {
            let Some(s) = session else {
                return CommandResult::failure(CommandFailure::NoSession);
            };
            toggle_access(&s, name == "readonly").await
        }
        "context" => {
            let Some(s) = session else {
                return CommandResult::failure(CommandFailure::NoSession);
            };
            CommandResult::report(CommandReport::Context(context_report(
                &s.model(),
                s.meta().usage,
            )))
        }
        "stresstest" => {
            let Some(s) = session else {
                return CommandResult::failure(CommandFailure::NoSession);
            };
            let _init = s.agent_init.lock().await;
            let Some(turn) = s.try_begin_turn() else {
                return CommandResult::failure(CommandFailure::Busy);
            };
            s.publish(EventKind::MessageDelta {
                text: stress_markdown(),
            });
            s.publish(EventKind::MessageDone);
            s.finish_turn(turn);
            if let Err(e) = s.commit().await {
                return CommandResult::error(e);
            }
            CommandResult::text("")
        }
        "status" => {
            let (live, running, waiting) = app.counts();
            let defaults = app.default_model();
            let limits = app.cfg.limits;
            let session = if let Some(s) = session {
                let (phase, agent) = s.phase_and_agent();
                let remaining = agent
                    .filter(|_| phase != TurnPhase::Idle)
                    .map(|agent| agent.steps_left());
                let active = (!s.turn_is_free()).then(|| {
                    let m = s.model();
                    (m.model.clone(), m.effort().into())
                });
                let git = match app.project_dir(&s.project) {
                    Some(dir) => Some(
                        git::inspect(app, &dir, View::Status)
                            .await
                            .unwrap_or_else(|e| format!("unavailable ({e})\n")),
                    ),
                    None => None,
                };
                Some(SessionReport {
                    id: s.id.chars().take(8).collect(),
                    phase,
                    project: s.project.clone(),
                    remaining,
                    active,
                    access: s.access(),
                    max_steps: limits.max_steps,
                    active_secs: limits.active_secs,
                    wait_secs: limits.wait_secs,
                    bash_secs: limits.bash_secs,
                    bash_max_secs: limits.bash_max_secs,
                    git,
                })
            } else {
                None
            };
            CommandResult::report(CommandReport::Status(StatusReport {
                version: config::VERSION.into(),
                uptime_secs: config::now_ms().saturating_sub(app.started) / 1000,
                data_dir: app.cfg.data_dir.display().to_string(),
                live,
                running,
                waiting,
                failures: app
                    .storage_write_failures
                    .load(std::sync::atomic::Ordering::Relaxed),
                model: defaults.model.clone(),
                effort: defaults.effort().into(),
                storage: app.db.diagnostics(&app.cfg.data_dir),
                free_slots: app.shell_slots.available_permits(),
                shell_slots: limits.shell_slots,
                shells_per_agent: limits.shell_width(),
                toolchains: app.cfg.toolchains.as_ref().map(|p| p.display().to_string()),
                disk_bytes: app
                    .cfg
                    .toolchains
                    .as_ref()
                    .and_then(|p| config::disk_usage(p))
                    .map(|d| (d.free_bytes, d.total_bytes)),
                session,
            }))
        }
        "diff" => {
            let Some(s) = session else {
                return CommandResult::failure(CommandFailure::NoSession);
            };
            let Some(dir) = app.project_dir(&s.project) else {
                return CommandResult::failure(CommandFailure::MissingProject);
            };
            let diff = match git::inspect(app, &dir, View::Patch).await {
                Ok(diff) => diff,
                Err(e) => return CommandResult::error(e),
            };
            if diff.trim().is_empty() {
                CommandResult::report(CommandReport::NoChanges)
            } else {
                CommandResult::text(crate::engine::llm::clip(&diff, 12_000))
            }
        }
        other => CommandResult::failure(CommandFailure::Unknown(other.into())),
    }
}

fn context_report(
    model: &config::ModelConfig,
    usage: forge_protocol::UsageTotals,
) -> ContextReport {
    let policy = model.budget();
    let changed = usage.last_window != 0
        && (usage.last_window != model.context_limit
            || usage.last_selection != model.selection_id());
    ContextReport {
        model: model.model.clone(),
        effort: model.effort().into(),
        limit: model.context_limit,
        input: policy.input,
        trigger: policy.trigger,
        output_limit: policy.output_limit,
        reserve: policy.reserve,
        margin: policy.margin,
        usage,
        changed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use forge_protocol::TurnPhase;

    #[test]
    fn parses_slash_commands() {
        assert_eq!(parse("/context").unwrap(), ("context".into(), ""));
        assert_eq!(parse("  /YoLo  extra  ").unwrap(), ("yolo".into(), "extra"));
        assert_eq!(parse("/status\n").unwrap().0, "status");
        assert!(parse("hello").is_none());
        assert!(parse("/").is_none());
        assert!(parse("/bad/name").is_none());
        assert!(parse("/../../etc").is_none());
    }

    #[test]
    fn catalog_has_unique_names() {
        let c = catalog();
        let mut names: Vec<_> = c.iter().map(|c| c.name.as_str()).collect();
        names.sort_unstable();
        assert_eq!(
            names,
            [
                "context",
                "diff",
                "model",
                "readonly",
                "reasoning",
                "status",
                "yolo"
            ]
        );
        assert!(!is_visible("help"));
        assert!(!is_visible("continue"));
    }

    fn test_app() -> (tempfile::TempDir, tempfile::TempDir, Arc<App>) {
        let data = tempfile::tempdir().unwrap();
        let projects = tempfile::tempdir().unwrap();
        std::fs::create_dir(projects.path().join("demo")).unwrap();
        let cfg = crate::Config::for_test(data.path(), projects.path());
        let app = App::load(Arc::new(cfg)).unwrap();
        (data, projects, app)
    }

    #[tokio::test]
    async fn git_reports_empty_matches_and_command_failures_separately() {
        if !crate::engine::sandbox::available() || !std::path::Path::new("/usr/bin/git").is_file() {
            return;
        }
        let (_data, projects, app) = test_app();
        let dir = projects.path().join("demo");
        assert!(git::inspect(&app, &dir, View::Patch).await.is_err());
        let git = dir.join(".git");
        std::fs::create_dir_all(git.join("refs")).unwrap();
        std::fs::create_dir(git.join("objects")).unwrap();
        std::fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        assert!(
            git::inspect(&app, &dir, View::Patch)
                .await
                .unwrap()
                .is_empty()
        );
        std::fs::write(git.join("config"), "[filter \"demo\"]\nrequired = true\n").unwrap();
        for view in [View::Patch, View::Status, View::Stat] {
            assert!(
                git::inspect(&app, &dir, view)
                    .await
                    .unwrap_err()
                    .contains("attribute filters")
            );
        }
        app.shell_slots.close();
        assert!(
            git::inspect(&app, &dir, View::Status)
                .await
                .unwrap_err()
                .contains("shell service closed")
        );
    }

    #[tokio::test]
    async fn model_defaults_are_global_durable_and_pinned_per_turn() {
        let (_data, _projects, app) = test_app();
        let a = app.create_session("demo", None).unwrap();
        let b = app.create_session("demo", None).unwrap();
        let turn = a.try_begin_turn().unwrap();
        let (model, effort) = tokio::join!(
            handle(&app, Some(a.clone()), "/model Org/Model:free"),
            handle(&app, Some(b.clone()), "/reasoning MAX"),
        );
        assert!(model.ok && effort.ok);
        assert_eq!(a.model().model, "test");
        assert_eq!(a.model().effort(), "auto");
        assert_eq!(b.model().model, "Org/Model:free");
        assert_eq!(b.model().effort(), "max");
        assert_eq!(b.model().context_limit, 8000);
        assert!(a.finish_turn(turn));
        assert_eq!(a.model().effort(), "max");
        assert_eq!(
            app.create_session("demo", None).unwrap().model().model,
            "Org/Model:free"
        );
        for bad in [
            "/model two args",
            "/model https://host",
            "/reasoning invalid",
        ] {
            assert!(!handle(&app, None, bad).await.ok);
        }
        let cfg = app.cfg.clone();
        drop((a, b, app));
        let app = App::load(cfg.clone()).unwrap();
        assert_eq!(app.default_model().model, "Org/Model:free");
        assert_eq!(app.default_model().effort(), "max");
        assert!(handle(&app, None, "/model reset").await.ok);
        assert_eq!(app.default_model().model, "test");
        assert_eq!(app.default_model().effort(), "max");
        assert!(handle(&app, None, "/reasoning reset").await.ok);
        drop(app);
        let app = App::load(cfg).unwrap();
        assert_eq!(app.default_model().model, "test");
        assert_eq!(app.default_model().effort(), "auto");
    }

    #[tokio::test]
    async fn changed_configuration_retires_only_the_affected_choices() {
        let (_data, _projects, app) = test_app();
        let mut cfg = app.cfg.clone();
        assert!(handle(&app, None, "/model override").await.ok);
        assert!(handle(&app, None, "/reasoning high").await.ok);
        drop(app);
        Arc::get_mut(&mut cfg).unwrap().model.model = "other".into();
        let app = App::load(cfg.clone()).unwrap();
        assert_eq!(app.default_model().model, "other");
        assert_eq!(app.default_model().effort(), "high");
        assert!(handle(&app, None, "/model override").await.ok);
        drop(app);
        Arc::get_mut(&mut cfg).unwrap().model.base_url = "https://different.example/v1".into();
        let app = App::load(cfg).unwrap();
        assert_eq!(app.default_model().model, "other");
        assert_eq!(app.default_model().effort(), "auto");
    }

    #[tokio::test]
    async fn failed_preference_write_does_not_change_live_defaults() {
        let (_data, _projects, app) = test_app();
        app.db
            .write(|db| {
                db.execute_batch(
                    "CREATE TEMP TRIGGER fail_pref BEFORE INSERT ON model_preferences
                              BEGIN SELECT RAISE(ABORT, 'write failed'); END;",
                )?;
                Ok(())
            })
            .await
            .unwrap();
        assert!(!handle(&app, None, "/model new").await.ok);
        assert_eq!(app.default_model().model, "test");
    }

    #[tokio::test]
    async fn yolo_is_local_and_changes_only_between_turns() {
        let (_data, _projects, app) = test_app();
        let s = app.create_session("demo", None).unwrap();
        assert!(!handle(&app, Some(s.clone()), "/yolo now").await.ok);
        assert!(!handle(&app, Some(s.clone()), "/readonly now").await.ok);
        assert!(handle(&app, Some(s.clone()), "/yolo").await.ok);
        assert_eq!(s.access(), forge_protocol::AccessPolicy::Auto);
        assert_eq!(
            app.create_session("demo", None).unwrap().access(),
            forge_protocol::AccessPolicy::Ask
        );
        let turn = s.try_begin_turn().unwrap();
        assert!(!handle(&app, Some(s.clone()), "/yolo").await.ok);
        assert!(!handle(&app, Some(s.clone()), "/readonly").await.ok);
        assert_eq!(s.access(), AccessPolicy::Auto);
        assert!(s.finish_turn(turn));
        assert!(handle(&app, Some(s.clone()), "/readonly").await.ok);
        assert_eq!(s.access(), forge_protocol::AccessPolicy::ReadOnly);
        assert!(!handle(&app, Some(s), "/yolo").await.ok);
    }

    #[test]
    fn context_uses_weighted_cache_hits_and_last_main_input() {
        use crate::engine::llm::Usage;
        let (_data, _projects, app) = test_app();
        let s = app.create_session("demo", None).unwrap();
        for (main, input, cached_tokens) in [
            (true, 300, Some(300)),
            (false, 100, Some(0)),
            (true, 20, None),
        ] {
            s.record_usage(
                main,
                Some(Usage {
                    prompt_tokens: input,
                    completion_tokens: 4,
                    cached_tokens,
                }),
            );
        }
        let report = context_report(&app.cfg.model, s.meta().usage);
        assert_eq!(report.limit, 8000);
        assert_eq!(report.usage.last_main_input, Some(20));
        assert_eq!(
            (report.usage.cache_hits, report.usage.cache_input),
            (300, 400)
        );
        assert_eq!(report.usage.input, 420);
        let mut usage = report.usage;
        usage.last_window = 500_000;
        usage.last_selection = app.cfg.model.selection_id();
        let report = context_report(&app.cfg.model, usage);
        assert!(report.changed);
        assert_eq!(report.usage.last_window, 500_000);
    }

    fn table_after<'a>(lines: &[&'a str], heading: &str) -> Vec<&'a str> {
        let start = lines
            .iter()
            .position(|line| line.contains(heading))
            .unwrap_or_else(|| panic!("no {heading}"));
        lines[start..]
            .iter()
            .skip_while(|line| !line.starts_with('|'))
            .take_while(|line| line.starts_with('|'))
            .copied()
            .collect()
    }

    fn math_sources(doc: &str) -> Vec<&str> {
        let mut out = Vec::new();
        let mut rest = doc;
        while let Some(open) = rest.find('$') {
            let delim = if rest[open..].starts_with("$$") { 2 } else { 1 };
            let body = &rest[open + delim..];
            let close = if delim == 2 { "$$" } else { "$" };
            let Some(end) = body.find(close) else { break };
            out.push(&body[..end]);
            rest = &body[end + delim..];
        }
        out
    }

    #[test]
    fn the_hidden_command_is_absent_from_the_palette() {
        assert!(catalog().iter().all(|c| c.name != "stresstest"));
        assert!(is_hidden("stresstest"));
        assert!(!is_hidden("help"));
        assert!(
            !is_visible("stresstest"),
            "the palette stays the only source"
        );
    }

    #[test]
    fn stress_markdown_covers_the_hard_rendering_cases() {
        let doc = stress_markdown();
        assert!(doc.is_ascii(), "the document must be pure ASCII");
        assert!(!doc.contains('\r'));
        assert!(doc.len() < 24 * 1024, "{} bytes", doc.len());
        assert!(doc.starts_with("# stress\n"));
        assert_eq!(doc, stress_markdown(), "the document is deterministic");

        let lines: Vec<&str> = doc.lines().collect();

        let wide = table_after(&lines, "case 1");
        assert_eq!(wide.len(), 42, "header, separator and 40 body rows");
        assert_eq!(wide[0].matches('|').count() - 1, 30);
        assert_eq!(wide[1].matches('|').count() - 1, 30);
        for (i, row) in wide[2..].iter().enumerate() {
            assert_eq!(row.matches('|').count() - 1, 30, "{row}");
            assert!(row.contains(&format!("r{:02}c01", i + 1)), "{row}");
            assert!(row.contains(&format!("r{:02}c30", i + 1)), "{row}");
        }

        let narrow = table_after(&lines, "case 2");
        assert_eq!(narrow.len(), 14, "header, separator and 12 body rows");
        for row in &narrow {
            assert_eq!(row.matches('|').count() - 1, 6, "{row}");
        }
        let runs: Vec<&str> = narrow[2..]
            .iter()
            .flat_map(|row| row.split('|').skip(1).take(6))
            .map(str::trim)
            .filter(|cell| cell.len() == 240)
            .collect();
        assert_eq!(runs.len(), 4, "four cells carry an unbroken 240-letter run");
        assert!(
            runs.iter()
                .all(|run| run.chars().all(|c| c.is_ascii_alphabetic()))
        );

        let maths = math_sources(&doc);
        assert_eq!(maths.len(), 2, "one display and one inline run");
        for src in &maths {
            assert!(src.len() < 3000, "{} chars", src.len());
            assert!(!src.contains('<'), "no tag opens inside maths: {src}");
        }
        for src in &maths {
            for banned in ["\\cdots", "\\dots", "\\vdots", "..."] {
                assert!(!src.contains(banned), "{banned} in {src}");
            }
        }
        let display_line = lines
            .iter()
            .find(|line| line.starts_with("$$") && line.ends_with("$$"))
            .expect("the display formula lives on one source line");
        assert!(display_line.starts_with("$$\\sqrt{"), "{display_line}");
        assert_eq!(
            display_line.matches("\\sqrt{").count(),
            41,
            "one outer root and 40 nested roots"
        );
        assert!(display_line.len() > 400, "{} chars", display_line.len());
        let inline_line = lines
            .iter()
            .find(|line| line.starts_with("the run $"))
            .expect("the inline run is on one line");
        assert!(inline_line.len() > 400, "it must overrun the column");
        assert_eq!(inline_line.matches("a_{").count(), 120);

        let rust_start = lines.iter().position(|line| *line == "```rust").unwrap();
        let rust: Vec<&str> = lines[rust_start + 1..]
            .iter()
            .take_while(|line| **line != "```")
            .copied()
            .collect();
        assert_eq!(rust.len(), 120);
        for (i, line) in rust.iter().enumerate() {
            assert_eq!(*line, format!("let v{i:03} = 0;"));
        }

        let text_start = lines.iter().position(|line| *line == "```text").unwrap();
        let block: Vec<&str> = lines[text_start + 1..]
            .iter()
            .take_while(|line| **line != "```")
            .copied()
            .collect();
        assert_eq!(block.len(), 8);
        assert!(block.iter().all(|line| *line == "w".repeat(400)));
        assert_eq!(
            lines.iter().filter(|line| line.starts_with("```")).count(),
            4
        );
    }

    #[test]
    fn stresstest_table_is_thirty_columns_and_the_formula_has_no_ellipsis() {
        let doc = stress_markdown();
        let lines: Vec<&str> = doc.lines().collect();

        let wide = table_after(&lines, "case 1");
        assert_eq!(wide.len(), 42, "header, separator and 40 body rows");
        let header: Vec<&str> = wide[0]
            .split('|')
            .map(str::trim)
            .filter(|cell| !cell.is_empty())
            .collect();
        assert_eq!(header.len(), 30, "{}", wide[0]);
        for (i, cell) in header.iter().enumerate() {
            assert_eq!(*cell, format!("c{:02}", i + 1));
        }
        for (i, row) in wide[2..].iter().enumerate() {
            let body: Vec<&str> = row
                .split('|')
                .map(str::trim)
                .filter(|cell| !cell.is_empty())
                .collect();
            assert_eq!(body.len(), 30, "{row}");
            assert_eq!(body[0], format!("r{:02}c01", i + 1));
            assert_eq!(body[29], format!("r{:02}c30", i + 1));
        }

        let display = lines
            .iter()
            .find(|line| line.starts_with("$$") && line.ends_with("$$"))
            .expect("the display formula lives on one source line");
        assert!(display.starts_with("$$\\sqrt{"), "{display}");
        assert_eq!(display.matches("\\sqrt{").count(), 41);
        assert!(display.len() > 400, "{} chars", display.len());
        for banned in ["\\cdots", "\\dots", "\\vdots", "..."] {
            assert!(!doc.contains(banned), "{banned} in the document");
        }
    }

    #[tokio::test]
    async fn stresstest_publishes_one_delta_and_one_done_without_an_agent() {
        let (_data, _projects, app) = test_app();
        let session = app.create_session("demo", None).unwrap();
        let res = handle(&app, Some(session.clone()), "/stresstest").await;
        assert!(res.ok);
        assert_eq!(res.output, "", "the client is silent on an empty output");
        assert!(res.session.is_none());
        assert_eq!(session.phase(), TurnPhase::Idle);
        assert!(session.agent().is_none());
        assert_eq!(session.meta().turns, 0, "no model turn happened");

        let events = session.events(0, session.max_seq()).await.unwrap();
        assert_eq!(events.len(), 3);
        assert!(
            matches!(&events[0].kind, EventKind::MessageDelta { text } if *text == stress_markdown())
        );
        assert!(matches!(&events[1].kind, EventKind::MessageDone));
        assert!(
            matches!(&events[2].kind, EventKind::TurnState { state } if *state == TurnPhase::Idle),
            "the claimed turn must be released so the next prompt can start"
        );
        assert!(session.context().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn stresstest_refuses_a_session_it_could_interleave_with() {
        let (_data, _projects, app) = test_app();

        let res = handle(&app, None, "/stresstest").await;
        assert!(!res.ok);
        assert_eq!(res.output, "no active session");

        let running = app.create_session("demo", None).unwrap();
        let turn = running.try_begin_turn().expect("turn");
        let before = running.max_seq();
        let res = handle(&app, Some(running.clone()), "/stresstest").await;
        assert!(!res.ok, "a live turn must not be interleaved");
        assert_eq!(res.output, "a turn is already running");
        assert_eq!(running.max_seq(), before, "nothing is published");
        assert!(running.finish_turn(turn));

        let waiting = app.create_session("demo", None).unwrap();
        let turn = waiting.try_begin_turn().expect("turn");
        let _answer = waiting.request_permission("a".into(), "call".into(), "check".into(), vec![]);
        let before = waiting.max_seq();
        let res = handle(&app, Some(waiting.clone()), "/stresstest").await;
        assert!(!res.ok, "a permission wait is still a live turn");
        assert_eq!(waiting.max_seq(), before);
        assert!(waiting.finish_turn(turn));
    }
}
