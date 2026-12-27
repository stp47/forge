use std::cell::Cell;
use std::fmt::Display;

use forge_protocol::PermissionChoice;

thread_local! {
    static RU: Cell<bool> = const { Cell::new(false) };
}

pub fn init(russian: bool) {
    RU.set(russian);
}

pub fn russian() -> bool {
    RU.get()
}

pub fn commands(
    mut list: Vec<forge_protocol::SlashCommandInfo>,
) -> Vec<forge_protocol::SlashCommandInfo> {
    if russian() {
        for item in &mut list {
            item.description = match item.name.as_str() {
                "yolo" => "включить или выключить автоподтверждение действий",
                "readonly" => "включить или выключить Read-only с офлайн-проверками Bash",
                "context" => "контекст, токены и cache hit",
                "diff" => "изменения файлов вне индекса Git",
                "status" => "состояние сервера, сессии и Git",
                "model" => "модель для всех сессий",
                "reasoning" => "reasoning effort для всех сессий",
                _ => continue,
            }
            .into();
            if item.name == "reasoning" {
                item.args = "[уровень]".into();
            }
        }
    }
    list
}

pub fn permission(choice: &PermissionChoice) -> String {
    match (choice.kind.as_str(), choice.id.as_str()) {
        ("allow_once", _) => allow().into(),
        ("reject_once", _) => reject().into(),
        ("answer", "other") => other().into(),
        ("allow_always", _) if RU.get() => {
            if let Some(tool) = choice
                .name
                .strip_prefix("Always allow ")
                .and_then(|s| s.strip_suffix(" in this session"))
            {
                let tool = match tool {
                    "targeted edits" => "точечные правки",
                    "file creation and full overwrites" => "создание и полную перезапись файлов",
                    other => other,
                };
                return format!("Всегда разрешать {tool} в этой сессии");
            }
            choice.name.clone()
        }
        _ => choice.name.clone(),
    }
}

macro_rules! labels {
    ($($name:ident: $en:literal, $ru:literal;)*) => {$(
        pub fn $name() -> &'static str {
            if RU.get() { $ru } else { $en }
        }
    )*};
}

labels! {
    offline: "Network unavailable", "сеть недоступна";
    too_large: "Message too large", "слишком большое сообщение";
    truncated: "\n…[output truncated]", "\n…[вывод обрезан]";
    no_session: "No session selected", "Сессия не выбрана";
    stop: "Stop response", "Отменить ответ";
    send: "Send", "Отправить";
    saving: "Saving settings", "Сохранение настроек";
    save_failed: "Could not save", "Ошибка сохранения";
    reconnecting: "Reconnecting…", "Восстанавливаем соединение…";
    waiting: "Response required", "Требуется ответ";
    sending: "Sending…", "Отправка…";
    working: "Agent is working", "Агент работает";
    connecting: "Connecting to the server…", "подключение к серверу…";
    invalid_token: "Invalid token", "неверный токен";
    cookie: "The browser rejected the session cookie. Check HTTPS and the server cookie settings.", "Браузер не принял cookie сессии. Проверьте HTTPS и настройки cookie на сервере.";
    done: "done", "готово";
    active: "running", "работает";
    needs_approval: "awaiting permission", "ждёт разрешения";
    busy: "A response is in progress. Press ■ first.", "идёт ответ — сначала нажмите ■";
    earlier: "Show earlier messages", "Показать предыдущие сообщения";
    folder_empty: "This folder is empty", "Папка пуста";
    folder_failed: "Could not load this folder. Try refreshing.", "Не удалось открыть папку. Попробуйте обновить список.";
    folder_partial: "Some entries cannot be displayed.", "Часть элементов недоступна.";
    loading: "Loading…", "Загрузка…";
    storage_failed: "Session recording stopped. Recent changes may be missing. Check server storage.", "Запись сессии остановлена. Последние изменения могли не сохраниться. Проверьте хранилище сервера.";
    thinking: "thinking", "размышления";
    pending: "pending", "ожидает";
    running: "running", "выполняется";
    error: "error", "ошибка";
    cancelled: "cancelled", "отменено";
    cancel: "Cancel", "Отмена";
    expired: "This request is no longer active.", "запрос уже неактуален";
    start_session: "Start a new session to reply.", "нет активной сессии: ответить некуда — начните новую";
    unconfirmed: "The server did not confirm cancellation. Check the session status.", "Сервер не подтвердил отмену этого запроса. Проверьте состояние сессии.";
    cannot_cancel: "The server declined the cancellation request.", "не удалось отменить: сервер не принял отмену";
    menu_read_only: "Projects and sessions. Read-only access", "Проекты и сессии. Доступ Read-only";
    menu_ask: "Projects and sessions. Manual approval", "Проекты и сессии. Ручное подтверждение";
    menu_auto: "Projects and sessions. YOLO enabled", "Проекты и сессии. YOLO включён";
    available: "Available while running: /context, /status, /diff, /model and /reasoning", "во время работы доступны /context, /status, /diff, /model и /reasoning";
    remove_files: "Commands cannot include attachments. Remove the slash or the files.", "вложения не отправляются с командой: уберите / или отложите файлы";
    request_id: "Could not create a request ID.", "Не удалось создать идентификатор запроса.";
    timeout: "Server response timed out", "истекло время ожидания ответа сервера";
    reset: "restore the configured value", "вернуть значение из конфигурации";
    automatic: "provider default", "выбор провайдера";
    global: "for all sessions", "для всех сессий";
    project_name: "Use a–z, 0–9, - or _. Start with a letter or digit.", "Используйте a–z, 0–9, «-» и «_». Начните с буквы или цифры.";
    sign_in_again: "Session expired. Sign in again.", "сессия истекла — войдите заново";
    upload_busy: "File not added. A turn is in progress.", "файл не добавлен: идёт ход";
    no_extension: "Missing file extension", "файл без расширения";
    unsupported: "Unsupported file format", "формат пока не поддерживается";
    binary: "Binary content (NUL byte)", "бинарное содержимое (NUL-байт)";
    utf16: "Invalid UTF-16 text", "некорректный текст UTF-16";
    utf8: "File is not UTF-8", "файл не в UTF-8";
    prompt_too_large: "The prompt exceeds the current limit. Shorten it or remove attachments.", "Запрос превышает лимит. Сократите текст или уберите часть вложений.";
    invalid_document: "Invalid document worker response", "неверный ответ обработчика";
    reply_cut: "\n\n> …[response truncated at 2 MiB]\n", "\n\n> …[ответ обрезан: 2 MiB]\n";
    remove_file: "Remove file", "Убрать файл";
    document_text: "Document text included", "Текст документа добавлен";
    document_empty: "No document text", "Нет текста документа";
    copy: "Copy code", "Копировать код";
    allow: "Allow once", "Разрешить один раз";
    reject: "Reject", "Отклонить";
    other: "Other: I will answer in the next message", "Другое: отвечу следующим сообщением";

    input: "in", "вход";
    output: "out", "выход";
}

macro_rules! messages {
    ($($name:ident($($arg:ident),*): $en:literal, $ru:literal;)*) => {$(
        pub fn $name($($arg: impl Display),*) -> String {
            if RU.get() { format!($ru, $($arg=$arg),*) } else { format!($en, $($arg=$arg),*) }
        }
    )*};
}

messages! {
    unreachable(e): "Server unavailable: {e}", "сервер недоступен: {e}";
    login_failed(e): "Sign-in failed: {e}", "ошибка входа: {e}";
    new_session(value): "New session in {value}", "Новая сессия в проекте {value}";
    session_failed(e): "Could not create session: {e}", "не удалось создать сессию: {e}";
    delete_session(value): "Delete session “{value}”", "Удалить сессию «{value}»";
    refresh_failed(e): "Could not refresh the list: {e}", "не удалось обновить список: {e}";
    delete_failed(e): "Could not delete session: {e}", "не удалось удалить сессию: {e}";
    cannot_delete(hint): "Cannot delete: {hint}", "нельзя удалить: {hint}";
    stream_failed(status): "Event stream unavailable: HTTP {status}", "поток событий недоступен: HTTP {status}";
    reply_failed(value): "Could not reply: {value}", "не удалось ответить на запрос: {value}";
    cancel_failed(e): "Could not cancel: {e}", "не удалось отменить: {e}";
    send_failed(reason): "Could not send: {reason}", "не удалось отправить: {reason}";
    invalid_response(e): "Invalid response: {e}", "некорректный ответ: {e}";
    project_failed(e): "Could not create project: {e}", "не удалось создать проект: {e}";
    logout_http(status): "Sign-out failed: HTTP {status}", "не удалось выйти: HTTP {status}";
    logout_failed(e): "Sign-out failed: {e}", "не удалось выйти: {e}";
    file_budget(name, free, limit): "“{name}”: attachment limit reached (about {free} of {limit} tokens available)", "«{name}»: достигнут лимит вложений (свободно примерно {free} токенов из {limit})";
    file_error(name, error): "“{name}”: {error}", "«{name}»: {error}";
    omitted_files(count): "Additional files skipped: {count}.", "Пропущено других файлов: {count}.";
    file_limit(name, value): "“{name}”: combined files exceed {value} MiB", "«{name}»: суммарный размер файлов превышает {value} МиБ";
    empty_file(name): "“{name}”: file is empty", "«{name}»: файл пуст";
    read_failed(name, e): "“{name}”: could not read file: {e}", "«{name}»: чтение не удалось: {e}";
    extract_failed(name, e): "“{name}”: could not extract text: {e}", "«{name}»: извлечение не удалось: {e}";
}
