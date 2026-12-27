use crate::locale::russian;
use forge_protocol::{
    AccessPolicy, CommandFailure, CommandReport, CommandResult, ContextReport, StatusReport,
};

fn label(en: &'static str, ru: &'static str) -> &'static str {
    if russian() { ru } else { en }
}

macro_rules! localized {
    ($en:literal, $ru:literal $(, $value:expr)* $(,)?) => {
        if russian() {
            format!($ru $(, $value)*)
        } else {
            format!($en $(, $value)*)
        }
    };
}

pub fn display(result: CommandResult) -> String {
    let Some(report) = result.report else {
        return result.output;
    };
    match *report {
        CommandReport::Failure { reason } if russian() => match reason {
            CommandFailure::NoSession => "Нет активной сессии".into(),
            CommandFailure::Busy => "Запрос уже выполняется".into(),
            CommandFailure::MissingProject => "Каталог проекта не найден".into(),
            CommandFailure::Storage => "Ошибка хранилища сессии".into(),
            CommandFailure::SettingsBusy => "Настройки можно менять только между запросами".into(),
            CommandFailure::ReadOnly => "YOLO недоступен при доступе Read-only".into(),
            CommandFailure::InvalidCommand => "Неверный формат команды".into(),
            CommandFailure::Unknown(name) => format!("Неизвестная команда /{name}"),
            CommandFailure::UnexpectedArguments(name) => format!("/{name} не принимает аргументов"),
            CommandFailure::Preference(e) => format!("Не удалось сохранить настройку. {e}"),
        },
        CommandReport::Failure { .. } => result.output,
        CommandReport::Model { value, configured } => localized!(
            "Model for all sessions — {value}\n/model ID — select a model\n/model reset — restore {configured} from configuration",
            "Модель для всех сессий — {value}\n/model ID — выбрать модель\n/model reset — вернуть {configured} из конфигурации"
        ),
        CommandReport::Reasoning { value, configured } => localized!(
            "Reasoning effort for all sessions — {value}\n/reasoning <level> — {}\nauto — omit reasoning_effort\n/reasoning reset — restore {configured} from configuration",
            "Reasoning effort для всех сессий — {value}\n/reasoning <уровень> — {}\nauto — пропустить reasoning_effort\n/reasoning reset — вернуть {configured} из конфигурации",
            forge_protocol::REASONING_EFFORTS.join(", ")
        ),
        CommandReport::Selection { model, effort } => localized!(
            "New requests in all sessions\nModel — {model}\nReasoning effort — {effort}\nActive turns keep their current settings.",
            "Новые запросы во всех сессиях\nМодель — {model}\nReasoning effort — {effort}\nТекущие задания продолжат работу с прежними настройками."
        ),
        CommandReport::Access { read_only: true } => label(
            "Read-only access. Bash runs offline with temporary storage. Previous approvals cleared.",
            "Доступ Read-only. Bash работает без сети с временным хранилищем. Прежние разрешения сброшены."
        ).into(),
        CommandReport::Access { read_only: false } => label(
            "Read-only disabled. Bash and file changes require approval.",
            "Read-only выключен. Для Bash и изменений файлов требуется подтверждение."
        ).into(),
        CommandReport::Yolo { enabled: true } => label(
            "YOLO enabled for this session. Bash and file changes are approved automatically until you run /yolo, enable Read-only or restart the server.",
            "YOLO включён для этой сессии. Bash и изменения файлов разрешены автоматически до /yolo, включения Read-only или перезапуска сервера."
        ).into(),
        CommandReport::Yolo { enabled: false } => label(
            "YOLO disabled. Bash and file changes require approval again.",
            "YOLO выключен. Для Bash и изменений файлов снова требуется разрешение."
        ).into(),
        CommandReport::NoChanges => label("No changes", "Изменений нет").into(),
        CommandReport::Context(report) => context(&report),
        CommandReport::Status(report) => status(&report),
    }
}

fn status(s: &StatusReport) -> String {
    let mut out = localized!(
        "Forge {} up {}s\ndata: {}\nsessions: {} live, {} running, {} waiting for approval\nstorage write failures: {}\ndefaults: {} · reasoning_effort {}\n{}\nshell slots: {} / {} available · up to {} per agent\n",
        "Forge {} работает {} с\nданные: {}\nсессии: {} загружено, {} активно, {} ждут разрешения\nошибки записи: {}\nпо умолчанию: {} · reasoning_effort {}\n{}\nсвободно слотов Bash: {} / {} · до {} на агента\n",
        s.version,
        s.uptime_secs,
        s.data_dir,
        s.live,
        s.running,
        s.waiting,
        s.failures,
        s.model,
        s.effort,
        s.storage,
        s.free_slots,
        s.shell_slots,
        s.shells_per_agent
    );
    if let Some(path) = &s.toolchains {
        out.push_str(&format!("toolchains: {path} "));
        if let Some((free, total)) = s.disk_bytes {
            out.push_str(&localized!(
                "{:.1} GiB free of {:.1} GiB\n",
                "свободно {:.1} GiB из {:.1} GiB\n",
                free as f64 / 1_073_741_824.0,
                total as f64 / 1_073_741_824.0
            ));
        } else {
            out.push_str(label("(unavailable)\n", "(недоступно)\n"));
        }
    } else {
        out.push_str(label(
            "toolchains: not configured\n",
            "toolchains: не настроено\n",
        ));
    }
    if let Some(t) = &s.session {
        out.push_str(&localized!(
            "session: {} ({:?}) project {}\n",
            "сессия: {} ({:?}) проект {}\n",
            t.id,
            t.phase,
            t.project
        ));
        if let Some(n) = t.remaining {
            out.push_str(&localized!(
                "shared steps remaining: {n}\n",
                "осталось общих шагов: {n}\n"
            ));
        }
        if let Some((model, effort)) = &t.active {
            out.push_str(&localized!(
                "active: {model} · reasoning_effort {effort}\n",
                "сейчас: {model} · reasoning_effort {effort}\n"
            ));
        }
        out.push_str(&localized!(
 "access: {}\nturn limits: {} shared steps, {} s active, {} s waiting\nBash: {} s default, {} s max\n",
 "доступ: {}\nлимиты запроса: {} общих шагов, {} с работы, {} с ожидания\nBash: {} с по умолчанию, {} с максимум\n",
 match t.access { AccessPolicy::Ask => label("manual approval", "ручное подтверждение"), AccessPolicy::ReadOnly => "Read-only", AccessPolicy::Auto => "YOLO" },t.max_steps,t.active_secs,t.wait_secs,t.bash_secs,t.bash_max_secs));
        if let Some(git) = &t.git {
            out.push_str("git status --short:\n");
            out.push_str(if git.trim().is_empty() {
                label("(clean)\n", "(нет изменений)\n")
            } else {
                git
            });
        }
    }
    out
}

fn context(policy: &ContextReport) -> String {
    let limit = policy.limit;
    let usage = policy.usage;
    let budget = policy.input;
    let output = policy.output_limit.map_or_else(
        || label("provider default", "определяет провайдер").to_owned(),
        |n| localized!("{n} tokens", "{n} токенов"),
    );
    let trigger = policy.trigger;
    let rate = |hits: u64, input: u64| {
        if input == 0 {
            return label("no data", "нет данных").to_owned();
        }
        format!(
            "{:.2}% ({hits}/{input})",
            100.0 * hits as f64 / input as f64
        )
    };
    let latest = match (usage.last_main_cached, usage.last_main_input) {
        (Some(hits), Some(n)) => rate(hits.into(), n.into()),
        _ => label("no data", "нет данных").to_owned(),
    };
    let main = rate(usage.main_cache_hits, usage.main_cache_input);
    let unchanged = rate(usage.prefix_matches, usage.prefix_comparisons);
    let summaries = rate(usage.summary_cache_hits, usage.summary_cache_input);
    let children = rate(
        usage
            .cache_hits
            .saturating_sub(usage.main_cache_hits)
            .saturating_sub(usage.summary_cache_hits),
        usage
            .cache_input
            .saturating_sub(usage.main_cache_input)
            .saturating_sub(usage.summary_cache_input),
    );
    let estimate = if usage.last_estimate == 0 {
        label("no data", "нет данных").to_owned()
    } else {
        localized!(
            "{} tokens, including ≈ {} for system prompt and tools",
            "{} токенов, из них системный промпт и инструменты ≈ {}",
            usage.last_estimate,
            usage.last_fixed_estimate
        )
    };
    let mut compaction = usage.compactions.to_string();
    if let (Some(a), Some(b)) = (usage.last_before_compaction, usage.last_after_compaction) {
        compaction.push_str(&localized!(
            " · latest ≈ {a} → {b} tokens",
            " · последнее ≈ {a} → {b} токенов"
        ));
    }
    let previous = if usage.last_window != 0 {
        usage.last_window
    } else {
        limit
    };
    let changed = policy.changed;
    let last = match usage.last_main_input {
        Some(n) if previous > 0 => format!(
            "{n} / {previous} ({:.1}%)",
            100.0 * f64::from(n) / previous as f64
        ),
        _ => label("no data", "нет данных").to_owned(),
    };
    let origin = if changed {
        label(" (previous settings)", " (прежние настройки)")
    } else {
        ""
    };
    let cache = if usage.cache_input == 0 {
        label("no data", "нет данных").to_owned()
    } else {
        localized!(
            "{:.2}% · hits {} · misses {} · {} input tokens covered",
            "{:.2}% · cache hit {} · cache miss {} · учтено {} входных токенов",
            100.0 * usage.cache_hits as f64 / usage.cache_input as f64,
            usage.cache_hits,
            usage.cache_input.saturating_sub(usage.cache_hits),
            usage.cache_input,
        )
    };
    let coverage = rate(usage.cache_input, usage.input);
    let totals = if usage.requests == usage.missing && usage.output == 0 {
        label("Tokens: no data", "Токены: нет данных").to_owned()
    } else {
        localized!(
            "Input {} · output {} tokens reported by the provider",
            "Вход: {} · выход: {} токенов по данным провайдера",
            usage.input,
            usage.output
        )
    };
    localized!(
        "Model — {} · reasoning_effort {}\n\
         Current window: {limit} tokens\n\
         Last completed main request{origin}: {last}\n\
         Estimate before that request: {estimate}\n\
         Input budget: {budget} · compaction threshold: {trigger} · output reserve: {} · estimate margin: {}\n\
         Output limit including reasoning: {output}\n\
         Last input cache hit rate: {latest}\n\
         Main requests with an unchanged prefix observed by Forge: {unchanged}\n\
         Session totals including subagents and compaction\n\
         Requests: {} · subagents: {} · compaction: {} · missing input counts: {} · failed or cancelled: {}\n\
         {totals}\n\
         Input cache hit rate: {cache}\n\
         Share of measured input with cache metrics: {coverage}\n\
         Main: {main} · subagents: {children} · compaction: {summaries}\n\
         Input without cache metrics: {} tokens\n\
         Main context compactions: {compaction} · with a model summary: {}",
        "Модель — {} · reasoning_effort {}\n\
         Текущее окно: {limit} токенов\n\
         Последний завершённый запрос основного агента{origin}: {last}\n\
         Оценка перед этим запросом: {estimate}\n\
         Бюджет входа: {budget} · порог сжатия: {trigger} · резерв на ответ: {} · запас оценки: {}\n\
         Лимит ответа с размышлениями: {output}\n\
         Cache hit последнего запроса: {latest}\n\
         Запросы основного агента с неизменным префиксом: {unchanged}\n\
         За сессию, включая subagents и сжатие\n\
         Запросы: {} · subagents: {} · сжатие: {} · без данных о входе: {} · ошибки и отмены: {}\n\
         {totals}\n\
         Cache hit: {cache}\n\
         Доля входных токенов со статистикой кэша: {coverage}\n\
         Основной агент: {main} · subagents: {children} · сжатие: {summaries}\n\
         Вход без статистики кэша: {} токенов\n\
         Сжатия основного контекста: {compaction} · со сводкой модели: {}",
        policy.model,
        policy.effort,
        policy.reserve,
        policy.margin,
        usage.requests,
        usage.child_requests,
        usage.summary_requests,
        usage.missing,
        usage.failed_requests,
        usage.input.saturating_sub(usage.cache_input),
        usage.summaries_used,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn context_uses_weighted_cache_hits_and_the_original_window() {
        let report = ContextReport {
            model: "demo".into(),
            effort: "high".into(),
            limit: 8000,
            input: 7200,
            trigger: 7200,
            reserve: 640,
            margin: 160,
            output_limit: None,
            changed: true,
            usage: forge_protocol::UsageTotals {
                last_main_input: Some(20),
                last_window: 500000,
                cache_hits: 300,
                cache_input: 400,
                input: 420,
                requests: 3,
                ..Default::default()
            },
        };
        for (ru, previous) in [(false, "previous settings"), (true, "прежние настройки")]
        {
            crate::locale::init(ru);
            let text = context(&report);
            assert!(text.contains(previous));
            assert!(text.contains("20 / 500000"));
            assert!(text.contains("75.00%"));
            assert!(text.contains("420 ·"));
            assert!(!text.contains("20 / 8000"));
        }
        crate::locale::init(false);
    }
}
