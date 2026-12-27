use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::Write as _;
#[cfg(test)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use forge_protocol::ToolStatus;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::engine::edit;
use crate::engine::fs_jail::{EntryInfo, EntryKind, Jail, ReadEntry, normalize};
use crate::engine::llm::{ImagePart, clip};
use crate::engine::sandbox::{self, BashSpec};
use crate::engine::search::{self, SearchQuery};
use crate::engine::vision::{self, MAX_IMAGE_BYTES, MAX_TOTAL_BYTES};
use forge_web::Tool as WebTool;

pub const MAX_CONTENT: usize = 48 * 1024;
pub const MAX_READ_BYTES: usize = 1024 * 1024;

const MAX_SHELL_BYTES: usize = 24 * 1024;
const MAX_SHELL_LINES: usize = 400;
const SHELL_PREVIEW: usize = 8 * 1024;
pub(super) const MAX_VIEW_IMAGES: usize = 6;
const MAX_QUESTION_CHARS: usize = 4096;
const MAX_OPTION_CHARS: usize = 120;
const MAX_OPTIONS: usize = 6;
const SNAPSHOT_LIMIT: usize = 512;
const STALE_READ: &str =
    "the file changed on disk since it was last read; read it again before editing";

pub(super) const MAX_EDITS: usize = 64;
const SPILL_FILES: usize = 64;
#[derive(Default)]
pub struct FileVersions(Mutex<HashMap<String, [u8; 32]>>);

impl FileVersions {
    fn record(&self, path: &str, text: &str) {
        let hash = Sha256::digest(text.as_bytes()).into();
        let mut versions = self.0.lock().unwrap();
        if versions.len() >= SNAPSHOT_LIMIT
            && !versions.contains_key(path)
            && let Some(key) = versions.keys().next().cloned()
        {
            versions.remove(&key);
        }
        versions.insert(path.to_owned(), hash);
    }
}

static WRITES: [Mutex<()>; 256] = [const { Mutex::new(()) }; 256];

use forge_protocol::AccessPolicy;

#[derive(Clone)]
pub struct ToolCtx {
    pub shell_slots: Arc<tokio::sync::Semaphore>,
    pub limits: crate::limits::Limits,
    pub jail: Arc<Jail>,
    pub project: PathBuf,
    pub cancel: CancellationToken,
    pub web: Arc<forge_web::Session>,
    pub env: Vec<(String, String)>,
    pub masks: Vec<PathBuf>,
    pub ro_masks: Vec<PathBuf>,
    pub allow_net: bool,
    pub access: AccessPolicy,
    pub depth: u8,
    pub versions: Arc<FileVersions>,
    pub checks: Option<Arc<sandbox::CheckDir>>,
    pub toolchains: Option<PathBuf>,
    pub scratch: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct ToolOutcome {
    pub status: ToolStatus,
    pub summary: String,
    pub content: String,
    pub images: Vec<ImagePart>,
    pub diff: Option<String>,
}

impl ToolOutcome {
    #[must_use]
    pub fn ok(summary: impl Into<String>, content: impl Into<String>) -> Self {
        let content = content.into();
        let mut summary = summary.into();
        let mut body = content;
        if body.len() > MAX_CONTENT {
            body.truncate(body.floor_char_boundary(MAX_CONTENT));
            summary.push_str(&format!(
                " (the model sees the first {} KiB)",
                MAX_CONTENT / 1024
            ));
            body.push_str(&format!(
                "\n\n[the body was clipped to {} KiB]",
                MAX_CONTENT / 1024
            ));
        }
        Self {
            status: ToolStatus::Ok,
            summary,
            content: body,
            images: Vec::new(),
            diff: None,
        }
    }

    #[must_use]
    pub fn error(message: impl Into<String>) -> Self {
        let message = message.into();
        Self {
            status: ToolStatus::Error,
            summary: clip(&message, 300),
            content: clip(&format!("error: {message}"), MAX_CONTENT),
            images: Vec::new(),
            diff: None,
        }
    }

    #[must_use]
    pub fn cancelled(message: impl Into<String>) -> Self {
        let message = message.into();
        Self {
            status: ToolStatus::Cancelled,
            summary: clip(&message, 300),
            content: clip(&format!("cancelled: {message}"), MAX_CONTENT),
            images: Vec::new(),
            diff: None,
        }
    }

    #[must_use]
    pub fn with_images(mut self, images: Vec<ImagePart>) -> Self {
        self.images = images;
        self
    }

    #[must_use]
    pub fn with_diff(mut self, diff: Option<String>) -> Self {
        self.diff = diff;
        self
    }
}

#[derive(Debug, Clone)]
pub struct SubagentRequest {
    pub title: String,
    pub prompt: String,
}

#[derive(Debug)]
pub enum ToolRun {
    Done(ToolOutcome),
    Subagent(SubagentRequest),
    Ask {
        question: String,
        options: Vec<String>,
        allow_custom: bool,
    },
}

pub(super) const READ_ONLY: &str = "Project files are read-only.";

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) enum Approval {
    Bash,
    Replace,
    Patch,
}

impl Approval {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Bash => "Bash",
            Self::Replace => "file creation and full overwrites",
            Self::Patch => "targeted edits",
        }
    }

    pub(super) fn for_call(name: &str, args: &Value) -> Result<Option<Self>, String> {
        Ok(match name {
            "bash" => Some(Self::Bash),
            "edit" => Some(match Change::parse(args)?.1 {
                Change::Replace(_) => Self::Replace,
                Change::Patch(_) => Self::Patch,
            }),
            _ => None,
        })
    }
}

pub(super) fn parallel_bash(name: &str, args: &Value) -> bool {
    name == "bash" && args.get("parallel").and_then(Value::as_bool) == Some(true)
}

pub fn is_parallel_safe(name: &str) -> bool {
    name == "subagent" || is_read_tool(name)
}

fn is_read_tool(name: &str) -> bool {
    matches!(name, "read" | "search" | "view_image") || WebTool::from_name(name).is_some()
}

pub(super) fn child_allowed(name: &str, shell: bool) -> bool {
    is_read_tool(name) || (name == "bash" && shell)
}

fn str_arg<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    args.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("missing required string argument {key:?}"))
}

fn ask_request(ctx: &ToolCtx, args: &Value) -> Result<ToolRun, String> {
    if ctx.depth > 0 {
        return Err("ask_user does not exist for subagents".to_owned());
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Request {
        question: String,
        #[serde(default)]
        options: Vec<String>,
        allow_custom: Option<bool>,
    }
    let req = Request::deserialize(args).map_err(|e| format!("invalid ask_user arguments: {e}"))?;
    if req.question.trim().is_empty() || req.question.chars().count() > MAX_QUESTION_CHARS {
        return Err(format!(
            "question must contain 1 to {MAX_QUESTION_CHARS} characters and cannot be blank"
        ));
    }
    if req.options.is_empty() && req.allow_custom == Some(false) {
        return Err("provide options or allow a custom answer".into());
    }
    if req.options.len() > MAX_OPTIONS {
        return Err(format!("provide at most {MAX_OPTIONS} options"));
    }
    for (i, option) in req.options.iter().enumerate() {
        let label = option.trim();
        if label.is_empty() || option.chars().count() > MAX_OPTION_CHARS {
            return Err(format!(
                "each option must contain 1 to {MAX_OPTION_CHARS} characters and cannot be blank"
            ));
        }
        if req.options[..i]
            .iter()
            .any(|previous| previous.split_whitespace().eq(label.split_whitespace()))
        {
            return Err("answer options must be distinct".into());
        }
    }
    Ok(ToolRun::Ask {
        question: req.question,
        options: req.options,
        allow_custom: req.allow_custom.unwrap_or(true),
    })
}

fn subagent_request(ctx: &ToolCtx, args: &Value) -> Result<SubagentRequest, String> {
    if ctx.depth > 0 {
        return Err("subagents cannot start subagents: do the work yourself".to_owned());
    }
    if args.as_object().is_none_or(|fields| {
        fields
            .keys()
            .any(|key| !matches!(key.as_str(), "title" | "prompt"))
    }) {
        return Err("subagent accepts only title and prompt".into());
    }
    let title = str_arg(args, "title")?
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let prompt = str_arg(args, "prompt")?.trim();
    if title.is_empty() || prompt.is_empty() {
        return Err("subagent title and prompt must both contain text".into());
    }
    if prompt.len() > 64 * 1024 {
        return Err("the prompt is above 64 KiB; give a shorter brief".into());
    }
    Ok(SubagentRequest {
        title: clip(&title, 80),
        prompt: prompt.to_owned(),
    })
}

pub(super) async fn execute_with_start(
    ctx: &ToolCtx,
    name: &str,
    args: &Value,
    on_bash_start: impl FnOnce() + Send,
) -> ToolRun {
    if ctx.depth > 0 && !child_allowed(name, ctx.checks.is_some()) {
        return ToolRun::Done(ToolOutcome::error("tool is unavailable to subagents"));
    }
    let local: Option<fn(&ToolCtx, &Value) -> ToolOutcome> = match name {
        "read" => Some(read),
        "edit" => Some(edit),
        "search" => Some(search),
        "view_image" => Some(view_image),
        _ => None,
    };
    if let Some(run) = local {
        let mut ctx = ctx.clone();
        ctx.cancel = ctx.cancel.child_token();
        let _cancel_on_drop = ctx.cancel.clone().drop_guard();
        let args = args.clone();
        return ToolRun::Done(
            tokio::task::spawn_blocking(move || {
                if ctx.cancel.is_cancelled() {
                    ToolOutcome::cancelled("cancelled before dispatch")
                } else {
                    run(&ctx, &args)
                }
            })
            .await
            .unwrap_or_else(|e| ToolOutcome::error(format!("file worker failed: {e}"))),
        );
    }
    let outcome = match name {
        "bash" => return ToolRun::Done(bash(ctx, args, on_bash_start).await),
        "ask_user" => match ask_request(ctx, args) {
            Ok(run) => return run,
            Err(e) => return ToolRun::Done(ToolOutcome::error(e)),
        },
        "subagent" => match subagent_request(ctx, args) {
            Ok(request) => return ToolRun::Subagent(request),
            Err(e) => return ToolRun::Done(ToolOutcome::error(e)),
        },
        other => match WebTool::from_name(other) {
            Some(tool) => match ctx.web.run(tool, args, MAX_CONTENT, &ctx.cancel).await {
                Ok(out) => ToolOutcome::ok(out.summary, out.content),
                Err(forge_web::Error::Cancelled) => ToolOutcome::cancelled("web tool cancelled"),
                Err(forge_web::Error::Failed(message)) => ToolOutcome::error(message),
            },
            None => ToolOutcome::error(format!("unknown tool {other:?}")),
        },
    };
    ToolRun::Done(outcome)
}

fn read_entry(ctx: &ToolCtx, path: &str) -> Result<ReadEntry, String> {
    let scratch = if path == "scratch" {
        Some(".")
    } else {
        path.strip_prefix("scratch/")
    };
    if let Some(rel) = scratch {
        let root = ctx.scratch.as_ref().ok_or("no session scratch directory")?;
        Jail::open(root)
            .and_then(|jail| jail.read_entry(rel, MAX_READ_BYTES))
            .map_err(|e| e.to_string())
    } else {
        ctx.jail
            .read_entry(path, MAX_READ_BYTES)
            .map_err(|e| e.to_string())
    }
}

fn read(ctx: &ToolCtx, args: &Value) -> ToolOutcome {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Request<'a> {
        path: &'a str,
        offset: Option<usize>,
        limit: Option<usize>,
        byte_offset: Option<usize>,
    }
    let input = match Request::deserialize(args) {
        Ok(input) => input,
        Err(e) => return ToolOutcome::error(format!("invalid read arguments: {e}")),
    };
    if input.path.is_empty() {
        return ToolOutcome::error("use . to read the project root");
    }
    let path = match normalize(input.path) {
        Ok(p) => p,
        Err(e) => return ToolOutcome::error(e.to_string()),
    };
    let offset = input.offset.unwrap_or(1);
    let limit = input.limit.unwrap_or(2000);
    if offset == 0 || !(1..=20_000).contains(&limit) {
        return ToolOutcome::error("offset starts at 1 and limit must be 1 to 20000");
    }
    let byte = input.byte_offset.unwrap_or(0);
    let text = match read_entry(ctx, &path) {
        Ok(ReadEntry::Directory(fd)) => {
            if byte != 0 {
                return ToolOutcome::error("byte_offset applies to text files only");
            }
            return match Jail::list_open(fd, &path) {
                Ok((entries, partial)) => directory_page(&path, &entries, offset, limit, partial),
                Err(e) => ToolOutcome::error(e.to_string()),
            };
        }
        Ok(ReadEntry::File(bytes)) => match String::from_utf8(bytes) {
            Ok(t) if !t.contains('\0') => t,
            Ok(_) => return ToolOutcome::error("expected a text file, found NUL bytes"),
            Err(_) => return ToolOutcome::error(format!("{path} is not valid UTF-8")),
        },
        Err(e) => return ToolOutcome::error(e),
    };
    let total = memchr::memchr_iter(b'\n', text.as_bytes()).count()
        + usize::from(!text.is_empty() && !text.ends_with('\n'));
    if offset > total.max(1) {
        return ToolOutcome::error(format!(
            "offset {offset} is past the end of {path}, which has {total} lines"
        ));
    }
    let mut lines = text.split_inclusive('\n').skip(offset - 1);
    let first = lines.next().unwrap_or("");
    if byte > 0 && (byte >= first.len() || !first.is_char_boundary(byte)) {
        return ToolOutcome::error("invalid byte_offset, use the continuation from read");
    }
    if ctx.cancel.is_cancelled() {
        return ToolOutcome::cancelled("read cancelled");
    }
    if !path.starts_with("scratch/") {
        ctx.versions.record(&path, &text);
    }
    if total == 0 {
        return ToolOutcome::ok(
            format!("{path} is empty"),
            format!("{path} is empty (0 bytes)"),
        );
    }
    let budget = MAX_CONTENT - path.len() - 256;
    let mut body = String::with_capacity(text.len().min(budget));
    let mut complete = 0;
    let mut partial = None;
    for line in std::iter::once(&first[byte..]).chain(lines).take(limit) {
        let room = budget - body.len();
        if line.len() > room {
            if complete == 0 {
                let mut end = line.floor_char_boundary(room);
                if line[..end].ends_with('\r') && line[end..].starts_with('\n') {
                    end -= 1;
                }
                body.push_str(&line[..end]);
                partial = Some(byte + end);
            }
            break;
        }
        body.push_str(line);
        complete += 1;
    }
    let next = offset + complete;
    let range = if partial.is_some() {
        format!("partial line {offset} from byte {byte}")
    } else if byte > 0 {
        format!("line {offset} from byte {byte} through line {}", next - 1)
    } else {
        format!("lines {offset}-{}", next - 1)
    };
    let cursor = if next <= total {
        format!(
            " [continue: offset={next}, byte_offset={}]",
            partial.unwrap_or(0)
        )
    } else {
        String::new()
    };
    ToolOutcome::ok(
        format!("read {path} ({complete}/{total}){cursor}"),
        format!("{path}: {range} of {total}{cursor}\n{body}"),
    )
}

fn read_only_target(ctx: &ToolCtx, path: &str) -> bool {
    let Ok(rel) = normalize(path) else {
        return false;
    };
    let target = resolve_through_existing(ctx.jail.path(), &rel);
    ctx.ro_masks.iter().any(|mask| {
        let mask = std::fs::canonicalize(mask).unwrap_or_else(|_| mask.clone());
        target.starts_with(&mask)
    })
}

fn resolve_through_existing(root: &Path, rel: &str) -> PathBuf {
    let mut base = root.to_path_buf();
    let mut tail: Vec<&str> = Vec::new();
    for component in rel.split('/') {
        if component.is_empty() || component == "." {
            continue;
        }
        match std::fs::symlink_metadata(base.join(component)) {
            Ok(_) => base = base.join(component),
            Err(_) => {
                tail.push(component);
            }
        }
    }
    let mut resolved = std::fs::canonicalize(&base).unwrap_or(base);
    for component in tail {
        resolved = resolved.join(component);
    }
    resolved
}

fn refuse_link(ctx: &ToolCtx, path: &str) -> Option<ToolOutcome> {
    match ctx.jail.stat(path) {
        Ok(info) if info.kind == EntryKind::Symlink => Some(ToolOutcome::error(format!(
            "{path} is a symbolic link. Only regular files can be edited directly."
        ))),
        Ok(_) => None,
        Err(crate::engine::fs_jail::JailError::NotFound(_)) => None,
        Err(e) => Some(ToolOutcome::error(e.to_string())),
    }
}

enum Change<'a> {
    Replace(&'a str),
    Patch(Vec<edit::Hunk<'a>>),
}

impl<'a> Change<'a> {
    fn parse(args: &'a Value) -> Result<(String, Self), String> {
        let path = normalize(str_arg(args, "path")?).map_err(|e| e.to_string())?;
        if path == "." {
            return Err("edit needs a file path".into());
        }
        if path == "scratch" || path.starts_with("scratch/") {
            return Err("scratch/ is read-only to file tools".into());
        }
        if args.as_object().is_none_or(|o| o.len() != 2) {
            return Err("edit requires path and exactly one of content or edits".into());
        }
        if let Some(content) = args.get("content") {
            let text = content.as_str().ok_or("content must be a string")?;
            if text.len() > MAX_READ_BYTES || text.contains('\0') {
                return Err("content must be UTF-8 text without NUL, at most 1 MiB".into());
            }
            return Ok((path, Self::Replace(text)));
        }
        let items = args
            .get("edits")
            .and_then(Value::as_array)
            .ok_or("edit requires content or an edits array")?;
        if items.is_empty() || items.len() > MAX_EDITS {
            return Err(format!("supply between 1 and {MAX_EDITS} edits"));
        }
        let mut hunks = Vec::with_capacity(items.len());
        for (i, item) in items.iter().enumerate() {
            let hunk = edit::Hunk::deserialize(item)
                .map_err(|e| format!("invalid edit {}: {e}", i + 1))?;
            if hunk.old_text.is_empty() {
                return Err(format!("edit {} needs nonempty old_text", i + 1));
            }
            if hunk.old_text.contains('\0') || hunk.new_text.contains('\0') {
                return Err(format!("edit {} contains a NUL byte", i + 1));
            }
            hunks.push(hunk);
        }
        Ok((path, Self::Patch(hunks)))
    }
}

fn edit(ctx: &ToolCtx, args: &Value) -> ToolOutcome {
    use crate::engine::fs_jail::JailError;
    use std::hash::{DefaultHasher, Hash, Hasher};
    if ctx.access == AccessPolicy::ReadOnly || ctx.depth > 0 {
        return ToolOutcome::error(READ_ONLY);
    }
    let (path, change) = match Change::parse(args) {
        Ok(request) => request,
        Err(e) => return ToolOutcome::error(e),
    };
    let replace = matches!(change, Change::Replace(_));
    let mut key = DefaultHasher::new();
    resolve_through_existing(ctx.jail.path(), &path).hash(&mut key);
    let guard = WRITES[key.finish() as usize % WRITES.len()]
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if ctx.cancel.is_cancelled() {
        return ToolOutcome::cancelled("write cancelled");
    }
    if let Some(outcome) = refuse_link(ctx, &path) {
        return outcome;
    }
    if read_only_target(ctx, &path) {
        return ToolOutcome::error(format!(
            "{path} is inside the served web asset tree, which is read-only to the agent"
        ));
    }
    let known = ctx.versions.0.lock().unwrap().get(&path).copied();
    let existing = match ctx.jail.read_text(&path, MAX_READ_BYTES) {
        Ok(t) if t.contains('\0') => {
            return ToolOutcome::error("refusing to overwrite binary data");
        }
        Ok(t) => {
            let Some(expected) = known else {
                return ToolOutcome::error(format!(
                    "use read on {path} before changing an existing file"
                ));
            };
            if expected != <[u8; 32]>::from(Sha256::digest(t.as_bytes())) {
                return ToolOutcome::error(STALE_READ);
            }
            Some(t)
        }
        Err(JailError::NotFound(_)) if known.is_some() => {
            ctx.versions.0.lock().unwrap().remove(&path);
            return ToolOutcome::error(
                "file was removed since the last read, verify whether to recreate it",
            );
        }
        Err(JailError::NotFound(_)) if replace => None,
        Err(e) => return ToolOutcome::error(e.to_string()),
    };
    let before = existing.as_deref().unwrap_or_default();
    let edited;
    let mut edits = 0;
    let mut changes = 0;
    let after = match change {
        Change::Replace(text) => text,
        Change::Patch(hunks) => {
            edited = match edit::apply_many(before, &hunks) {
                Ok(r) => r,
                Err(e) => {
                    let note = if matches!(&e, edit::EditError::Ambiguous { index, .. } if *index > 1)
                    {
                        " (line numbers include earlier edits in this call)"
                    } else {
                        ""
                    };
                    return ToolOutcome::error(format!("{path}: {e}{note}"));
                }
            };
            edits = hunks.len();
            changes = edited.counts.iter().sum::<usize>();
            edited.text.as_str()
        }
    };
    if existing.is_some() && before == after {
        return if replace {
            ToolOutcome::ok(format!("{path} unchanged"), "already identical")
        } else {
            ToolOutcome::error(format!("{path}: the edits leave the file unchanged"))
        };
    }
    if let Err(e) = ctx.jail.publish_bytes(
        &path,
        after.as_bytes(),
        existing.is_none(),
        existing.as_deref().map(str::as_bytes),
        &ctx.cancel,
    ) {
        if matches!(e, JailError::Published(_)) {
            ctx.versions.0.lock().unwrap().remove(&path);
            return ToolOutcome::error(e.to_string());
        }
        if ctx.cancel.is_cancelled() {
            return ToolOutcome::cancelled("write cancelled");
        }
        return ToolOutcome::error(e.to_string());
    }
    ctx.versions.record(&path, after);
    drop(guard);
    let diff = edit::unified(before, after, &path, 3);
    let (added, removed) = edit::diff_stats(&diff);
    let outcome = if replace {
        ToolOutcome::ok(
            format!("wrote {path}: +{added} -{removed}"),
            format!("wrote {} bytes to {path}", after.len()),
        )
    } else {
        ToolOutcome::ok(
            format!(
                "edited {path}: {edits} hunk{} (exact)",
                if edits == 1 { "" } else { "s" }
            ),
            format!(
                "applied {edits} edit(s) to {path} ({changes} replacements); +{added} -{removed}"
            ),
        )
    };
    outcome.with_diff(Some(diff))
}

fn directory_page(
    path: &str,
    entries: &[EntryInfo],
    offset: usize,
    limit: usize,
    partial: bool,
) -> ToolOutcome {
    if entries.is_empty() && partial {
        return ToolOutcome::error(
            "directory contains only names that cannot be represented as UTF-8",
        );
    }
    if entries.is_empty() {
        return ToolOutcome::ok(format!("{path} is empty"), format!("{path} is empty"));
    }
    if offset > entries.len() {
        return ToolOutcome::error("offset is past the end of the directory listing");
    }
    let mut out = String::new();
    let mut dirs = 0;
    let mut files = 0;
    for (index, entry) in entries.iter().enumerate().skip(offset - 1) {
        if index + 1 - offset >= limit
            || out.len() + path.len() + entry.name.len() + 256 > MAX_CONTENT
        {
            out.push_str(&format!("[continue: offset={}]\n", index + 1));
            break;
        }
        match entry.kind {
            EntryKind::Dir => {
                dirs += 1;
                out.push_str(&format!("{}/\n", entry.name));
            }
            EntryKind::Symlink => {
                files += 1;
                out.push_str(&format!("link {}\n", entry.name));
            }
            EntryKind::File => {
                files += 1;
                out.push_str(&entry.name);
                out.push('\n');
            }
            EntryKind::Other => out.push_str(&format!("other {}\n", entry.name)),
        }
    }
    if partial {
        out.push_str("[partial listing: directory entry limit or non-UTF-8 names]\n");
    }
    ToolOutcome::ok(
        format!("{path}: {dirs} dirs, {files} files"),
        format!("{path}:\n{out}"),
    )
}

fn search(ctx: &ToolCtx, args: &Value) -> ToolOutcome {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Request<'a> {
        path: Option<&'a str>,
        pattern: Option<&'a str>,
        glob: Option<&'a str>,
        case_insensitive: Option<bool>,
        fixed: Option<bool>,
        limit: Option<usize>,
    }
    let input = match Request::deserialize(args) {
        Ok(input) => input,
        Err(e) => return ToolOutcome::error(format!("invalid search arguments: {e}")),
    };
    if input.pattern == Some("")
        || input.glob == Some("")
        || (input.pattern.is_none() && input.glob.is_none())
    {
        return ToolOutcome::error(
            "provide a nonempty pattern for text, a glob for paths, or both",
        );
    }
    if input.pattern.is_none() && (input.case_insensitive.is_some() || input.fixed.is_some()) {
        return ToolOutcome::error("fixed and case_insensitive apply only to a text pattern");
    }
    let cap = input.limit.unwrap_or(200);
    if !(1..=500).contains(&cap) {
        return ToolOutcome::error("search limit must be 1 to 500");
    }
    let rel = match normalize(input.path.unwrap_or(".")) {
        Ok(r) => r,
        Err(e) => return ToolOutcome::error(e.to_string()),
    };
    if rel == "scratch" || rel.starts_with("scratch/") {
        return ToolOutcome::error("search is limited to the project. Use read for scratch/");
    }
    let root = ctx.jail.path().join(&rel);
    let resolved = match root.canonicalize() {
        Ok(path) => path,
        Err(e) => return ToolOutcome::error(format!("cannot resolve {rel}: {e}")),
    };
    if !resolved.starts_with(ctx.jail.path()) {
        return ToolOutcome::error(format!(
            "{rel} resolves outside the project root and cannot be searched"
        ));
    }
    let Some(pattern) = input.pattern else {
        if !resolved.is_dir() {
            return ToolOutcome::error(format!("{rel} is not a directory"));
        }
        return search_paths(ctx, &resolved, &rel, input.glob.unwrap_or_default(), cap);
    };
    let query = SearchQuery {
        pattern: pattern.to_owned(),
        glob: input.glob.map(str::to_owned),
        case_insensitive: input.case_insensitive.unwrap_or(false),
        fixed: input.fixed.unwrap_or(false),
        max_results: cap,
        include_hidden: false,
    };
    let outcome = match search::search(&ctx.jail, &resolved, &query, &ctx.cancel) {
        Ok(o) => o,
        Err(e) => return ToolOutcome::error(e),
    };
    if ctx.cancel.is_cancelled() {
        return ToolOutcome::cancelled("the search was cancelled before it finished");
    }
    let mut out = String::new();
    let mut count = 0;
    let single = resolved.is_file();
    let prefix = if single || rel == "." {
        String::new()
    } else {
        format!("{rel}/")
    };
    for hit in &outcome.hits {
        let path = if single { &rel } else { &hit.path };
        let row = format!("{prefix}{path}:{}: {}\n", hit.line, hit.text);
        if out.len() + row.len() + 256 > MAX_CONTENT {
            break;
        }
        out.push_str(&row);
        count += 1;
    }
    let pattern = clip(pattern, 200);
    let mut summary = if count == 0 {
        out.push_str(&format!(
            "no matches for {pattern:?} in {rel} ({} files scanned)\n",
            outcome.files_scanned
        ));
        format!("no matches for {pattern:?}")
    } else {
        format!("{count} match(es) for {pattern:?}")
    };
    if outcome.truncated || count < outcome.hits.len() {
        summary.push_str(" (truncated)");
        out.push_str("(the result was truncated; narrow the pattern or the path)\n");
    }
    if outcome.errors > 0 || outcome.oversized > 0 {
        out.push_str(&format!(
            "[skipped: {} errors, {} files over 8 MiB]\n",
            outcome.errors, outcome.oversized
        ));
        summary.push_str(" (partial search)");
    }
    ToolOutcome::ok(summary, out)
}

fn search_paths(
    ctx: &ToolCtx,
    resolved: &Path,
    rel: &str,
    pattern: &str,
    cap: usize,
) -> ToolOutcome {
    let search::GlobOutcome { mut hits, errors } =
        match search::glob(resolved, pattern, cap + 1, &ctx.cancel) {
            Ok(h) => h,
            Err(e) => return ToolOutcome::error(e),
        };
    if ctx.cancel.is_cancelled() {
        return ToolOutcome::cancelled("the glob walk was cancelled");
    }
    let pattern = clip(pattern, 200);
    let mut clipped = hits.len() > cap;
    hits.truncate(cap);
    if hits.is_empty() && errors == 0 {
        return ToolOutcome::ok(
            format!("no files match {pattern:?} in {rel}"),
            format!("no files match {pattern:?} in {rel}"),
        );
    }
    let mut out = String::new();
    let prefix = if rel == "." {
        String::new()
    } else {
        format!("{rel}/")
    };
    let mut count = 0;
    for hit in &hits {
        if out.len() + hit.path.len() + prefix.len() + 256 > MAX_CONTENT {
            clipped = true;
            break;
        }
        out.push_str(&prefix);
        out.push_str(&hit.path);
        if hit.dir {
            out.push('/');
        }
        out.push('\n');
        count += 1;
    }
    let mut summary = format!("{count} path(s) match {pattern:?}");
    if clipped {
        summary.push_str(&format!(" (the list stopped at {count})"));
        out.push_str(&format!(
            "(the list stopped at {count}; narrow the pattern or the path)\n"
        ));
    }
    if errors > 0 {
        out.push_str(&format!("[skipped: {errors} errors]\n"));
        summary.push_str(" (partial search)");
    }
    ToolOutcome::ok(summary, out)
}

pub(super) fn configure_bash(
    definitions: &mut Vec<Value>,
    limits: crate::limits::Limits,
    enabled: bool,
    network: bool,
) {
    if !enabled {
        definitions.retain(|tool| tool["function"]["name"] != "bash");
        return;
    }
    for tool in definitions {
        if tool["function"]["name"] != "bash" {
            continue;
        }
        let Some(properties) = tool
            .pointer_mut("/function/parameters/properties")
            .and_then(Value::as_object_mut)
        else {
            continue;
        };
        if !network {
            properties.remove("allow_net");
        }
        let width = limits.shell_width();
        if width > 1 {
            properties.insert("parallel".into(), json!({
                "type":"boolean",
                "default":false,
                "description":format!("Consecutive independent calls marked true run together, up to {width} at once.")
            }));
        } else {
            properties.remove("parallel");
        }
        if let Some(schema) = properties.get_mut("timeout_ms") {
            schema["minimum"] = json!(1000);
            schema["default"] = json!(limits.bash_secs * 1000);
            schema["maximum"] = json!(limits.bash_max_secs * 1000);
        }
    }
}

fn bash_timeout(args: &Value, limits: crate::limits::Limits) -> Duration {
    let ms = args["timeout_ms"]
        .as_u64()
        .unwrap_or(limits.bash_secs * 1000);
    Duration::from_millis(ms.clamp(1_000, limits.bash_max_secs * 1000))
}

fn spill_output(ctx: &ToolCtx, body: &str) -> Result<PathBuf, String> {
    use rustix::fs::{
        AtFlags, Mode, OFlags, RenameFlags, fchmod, mkdirat, open, openat, renameat_with, unlinkat,
    };
    use rustix::io::Errno;

    let scratch = ctx
        .scratch
        .as_ref()
        .ok_or_else(|| "no scratch directory is configured".to_owned())?;
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW;
    let root = open(scratch, flags, Mode::empty())
        .map_err(|e| format!("cannot open scratch directory: {e}"))?;
    if let Err(e) = mkdirat(&root, "outputs", Mode::RWXU)
        && e != Errno::EXIST
    {
        return Err(format!("cannot create outputs directory: {e}"));
    }
    let dir = openat(&root, "outputs", flags, Mode::empty())
        .map_err(|e| format!("cannot open outputs directory: {e}"))?;
    fchmod(&dir, Mode::RWXU).map_err(|e| format!("cannot secure outputs directory: {e}"))?;
    let id = uuid::Uuid::now_v7().simple();
    let target = format!("forge-{id}.txt");
    let staging = format!(".forge-{id}.tmp");
    let fd = openat(
        &dir,
        staging.as_str(),
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::RUSR | Mode::WUSR,
    )
    .map_err(|e| format!("cannot create output file: {e}"))?;
    let mut file = std::fs::File::from(fd);
    if let Err(e) = file
        .write_all(body.as_bytes())
        .and_then(|()| file.sync_all())
    {
        let _ = unlinkat(&dir, staging.as_str(), AtFlags::empty());
        return Err(format!("cannot write output file: {e}"));
    }
    renameat_with(
        &dir,
        staging.as_str(),
        &dir,
        target.as_str(),
        RenameFlags::NOREPLACE,
    )
    .map_err(|e| {
        let _ = unlinkat(&dir, staging.as_str(), AtFlags::empty());
        format!("cannot publish output file: {e}")
    })?;
    prune_outputs(&dir, SPILL_FILES);
    Ok(scratch.join("outputs").join(target))
}

fn prune_outputs(dir: &impl std::os::fd::AsFd, keep: usize) {
    use std::os::fd::AsRawFd;
    let Ok(entries) = std::fs::read_dir(format!("/proc/self/fd/{}", dir.as_fd().as_raw_fd()))
    else {
        return;
    };
    let mut files: Vec<_> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let id = name
                .to_str()?
                .strip_prefix("forge-")?
                .strip_suffix(".txt")?;
            (id.len() == 32
                && id.bytes().all(|b| b.is_ascii_hexdigit())
                && entry.file_type().ok()?.is_file())
            .then_some(name)
        })
        .collect();
    if files.len() > keep {
        files.sort_unstable();
        for name in &files[..files.len() - keep] {
            let _ = rustix::fs::unlinkat(dir, name.as_os_str(), rustix::fs::AtFlags::empty());
        }
    }
}

fn boundary_below(text: &str, mut at: usize) -> usize {
    at = at.min(text.len());
    while at > 0 && !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

fn boundary_above(text: &str, mut at: usize) -> usize {
    at = at.min(text.len());
    while at < text.len() && !text.is_char_boundary(at) {
        at += 1;
    }
    at
}

fn clip_middle(text: &str, budget: usize) -> String {
    if text.len() <= budget {
        return text.to_owned();
    }
    let half = budget / 2;
    let head = boundary_below(text, half.max(1));
    let tail = boundary_above(text, text.len() - half.max(1));
    let mut out = String::with_capacity(head + text.len() - tail + 8);
    out.push_str(&text[..head]);
    out.push_str("\n…\n");
    out.push_str(&text[tail..]);
    out
}

fn oversized(result: &sandbox::BashResult) -> bool {
    result.stdout.len() + result.stderr.len() > MAX_SHELL_BYTES
        || result
            .stdout
            .lines()
            .chain(result.stderr.lines())
            .nth(MAX_SHELL_LINES)
            .is_some()
}

fn shell_preview(result: &sandbox::BashResult) -> String {
    let half = SHELL_PREVIEW / 2;
    let stdout_budget = SHELL_PREVIEW - result.stderr.len().min(half);
    let stderr_budget = SHELL_PREVIEW - result.stdout.len().min(half);
    stream_sections(
        &clip_middle(&result.stdout, stdout_budget),
        &clip_middle(&result.stderr, stderr_budget),
    )
}

fn stream_sections(stdout: &str, stderr: &str) -> String {
    let mut out = String::new();
    if !stdout.is_empty() {
        out.push_str("--- stdout ---\n");
        out.push_str(stdout);
        if !stdout.ends_with('\n') {
            out.push('\n');
        }
    }
    if !stderr.is_empty() {
        out.push_str("--- stderr ---\n");
        out.push_str(stderr);
        if !stderr.ends_with('\n') {
            out.push('\n');
        }
    }
    out
}

fn shell_outcome(ctx: &ToolCtx, result: &sandbox::BashResult) -> ToolOutcome {
    let mut summary = result.summary();
    let mut content = format!("status: {}\n", result.summary());
    if result.truncated {
        content.push_str("--- incomplete output or non-text bytes replaced ---\n");
    }
    if oversized(result) {
        let combined = stream_sections(&result.stdout, &result.stderr);
        match spill_output(ctx, &combined) {
            Ok(path) => {
                summary.push_str(if result.truncated {
                    " (the captured output is in a file)"
                } else {
                    " (the full output is in a file)"
                });
                content.push_str(&shell_preview(result));
                if !content.ends_with('\n') {
                    content.push('\n');
                }
                let shown = path
                    .file_name()
                    .map(|name| format!("scratch/outputs/{}", name.to_string_lossy()))
                    .unwrap_or_else(|| path.display().to_string());
                let label = if result.truncated {
                    "captured output (up to 256 KiB per stream, preserving both ends)"
                } else {
                    "full output"
                };
                content.push_str(&format!("{label}: {shown} (use read)\n"));
            }
            Err(e) => {
                content.push_str(&format!(
                    "--- cannot save the log ({e}); showing the beginning and end ---\n"
                ));
                content.push_str(&shell_preview(result));
            }
        }
    } else {
        content.push_str(&stream_sections(&result.stdout, &result.stderr));
    }
    if result.ok() {
        ToolOutcome::ok(summary, content)
    } else {
        let clipped = content.len() > MAX_CONTENT;
        let mut body = clip(&content, MAX_CONTENT);
        if clipped {
            body.push_str(&format!(
                "\n\n[the body was clipped to {} KiB]",
                MAX_CONTENT / 1024
            ));
        }
        ToolOutcome {
            status: if result.cancelled {
                ToolStatus::Cancelled
            } else {
                ToolStatus::Error
            },
            summary: clip(&summary, 300),
            content: body,
            images: Vec::new(),
            diff: None,
        }
    }
}

async fn bash(ctx: &ToolCtx, args: &Value, on_start: impl FnOnce() + Send) -> ToolOutcome {
    let command = match str_arg(args, "command") {
        Ok(c) => c,
        Err(e) => return ToolOutcome::error(e),
    };
    let read_only = ctx.depth > 0 || ctx.access == AccessPolicy::ReadOnly;
    if read_only && ctx.checks.is_none() {
        return ToolOutcome::error("Temporary check storage is unavailable.");
    }
    let allow_net = !read_only && ctx.allow_net && args["allow_net"].as_bool().unwrap_or(true);
    let timeout = bash_timeout(args, ctx.limits);
    let spec = BashSpec {
        project: &ctx.project,
        command,
        timeout,
        allow_net,
        env: ctx.env.clone(),
        extra_masks: ctx.masks.clone(),
        ro_masks: ctx.ro_masks.clone(),
        mode: if !read_only {
            sandbox::SandboxMode::ReadWrite
        } else {
            sandbox::SandboxMode::ReadOnly
        },
        checks: ctx.checks.clone(),
        toolchains: ctx.toolchains.clone(),
        scratch: ctx.scratch.clone(),
    };
    match sandbox::run_with_start(&ctx.shell_slots, spec, &ctx.cancel, on_start).await {
        Ok(result) if oversized(&result) => {
            let ctx = ctx.clone();
            tokio::task::spawn_blocking(move || shell_outcome(&ctx, &result))
                .await
                .unwrap_or_else(|e| {
                    ToolOutcome::error(format!("cannot record command output: {e}"))
                })
        }
        Ok(result) => shell_outcome(ctx, &result),
        Err(e) => ToolOutcome::error(e),
    }
}

fn image_paths(args: &Value) -> Result<Vec<&str>, String> {
    if args.as_object().is_none_or(|o| o.len() != 1) {
        return Err("view_image takes one paths array".into());
    }
    let Some(items) = args.get("paths").and_then(Value::as_array) else {
        return Err("view_image needs a paths array".to_owned());
    };
    if items.is_empty() || items.len() > MAX_VIEW_IMAGES {
        return Err(format!(
            "view_image needs between 1 and {MAX_VIEW_IMAGES} paths"
        ));
    }
    items
        .iter()
        .map(|item| {
            item.as_str()
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| "each image path must be a non-empty string".to_owned())
        })
        .collect()
}

fn display_path(path: &str) -> String {
    match path.strip_prefix("scratch/") {
        Some(rest) => match normalize(rest) {
            Ok(rel) => format!("scratch/{rel}"),
            Err(_) => path.to_owned(),
        },
        None => normalize(path).unwrap_or_else(|_| path.to_owned()),
    }
}

fn read_scratch_bytes(ctx: &ToolCtx, path: &str, cap: usize) -> Result<Vec<u8>, String> {
    let Some(rest) = path.strip_prefix("scratch/") else {
        return Err(format!(
            "{path} is not inside the session scratch directory"
        ));
    };
    let scratch = ctx
        .scratch
        .as_ref()
        .ok_or_else(|| "no scratch directory is configured for this session".to_owned())?;
    let rel = normalize(rest).map_err(|e| e.to_string())?;
    let jail =
        Jail::open(scratch).map_err(|e| format!("cannot open the scratch directory: {e}"))?;
    jail.read_bytes(&rel, cap).map_err(|e| match e {
        crate::engine::fs_jail::JailError::NotFound(_) => {
            format!("no such file in the scratch directory: {rel}")
        }
        other => format!("cannot read scratch/{rel}: {other}"),
    })
}

fn read_image(ctx: &ToolCtx, path: &str) -> Result<Vec<u8>, String> {
    if path.strip_prefix("scratch/").is_some() {
        return read_scratch_bytes(ctx, path, MAX_IMAGE_BYTES);
    }
    ctx.jail
        .read_bytes(path, MAX_IMAGE_BYTES)
        .map_err(|e| e.to_string())
}

fn view_image(ctx: &ToolCtx, args: &Value) -> ToolOutcome {
    let paths = match image_paths(args) {
        Ok(p) => p,
        Err(e) => return ToolOutcome::error(e),
    };
    let mut total = 0usize;
    let mut lines = String::new();
    let mut parts = Vec::with_capacity(paths.len());
    for (index, path) in paths.iter().enumerate() {
        if ctx.cancel.is_cancelled() {
            return ToolOutcome::cancelled("image processing cancelled");
        }
        let path = &display_path(path);
        let data = match read_image(ctx, path) {
            Ok(d) => d,
            Err(e) => return ToolOutcome::error(e),
        };
        total += data.len();
        if total > MAX_TOTAL_BYTES {
            return ToolOutcome::error(format!(
                "the images exceed the {} MiB total limit; attach fewer or smaller images",
                MAX_TOTAL_BYTES / (1024 * 1024)
            ));
        }
        if vision::sniff(&data).is_none() {
            return ToolOutcome::error(format!("{path} is not a PNG, JPEG, GIF or WebP image"));
        }
        let image = match vision::prepare(&data, vision::MAX_DIM) {
            Ok(image) => image,
            Err(e) => return ToolOutcome::error(format!("{path}: {e}")),
        };
        lines.push_str(&format!(
            "[Image {}: {path}] {}x{}\n",
            index + 1,
            image.width,
            image.height
        ));
        parts.push(image.part);
    }
    let mut summary = lines.lines().next().unwrap_or_default().to_owned();
    if paths.len() > 1 {
        summary.push_str(&format!(" (+{} more)", paths.len() - 1));
    }
    ToolOutcome::ok(clip(&summary, 300), lines).with_images(parts)
}

pub fn definitions(depth: u8) -> Vec<Value> {
    let mut tools = vec![
        json!({"type":"function","function":{
            "name":"read",
            "description":"Read a UTF-8 file (up to 1 MiB) or list a directory. Use . for the project root or scratch/ for saved output. Resume with the returned offset and byte_offset.",
            "parameters":{"type":"object","properties":{
                "path":{"type":"string","minLength":1},
                "offset":{"type":"integer","minimum":1,"description":"First line or directory entry, starting at 1"},
                "limit":{"type":"integer","minimum":1,"maximum":20000,"default":2000,"description":"Maximum lines or entries"},
                "byte_offset":{"type":"integer","minimum":0,"description":"Continuation byte returned for a long line"}
            },"required":["path"],"additionalProperties":false}}}),
        json!({"type":"function","function":{
            "name":"search",
            "description":"Search the project. Supply glob for paths, pattern for matching lines, or both to restrict text search to matching files. Directory walks skip hidden and ignored entries. Text files up to 8 MiB.",
            "parameters":{"type":"object","properties":{
                "glob":{"type":"string","minLength":1,"description":"Path filter such as *.rs or src/**/*.ts"},
                "pattern":{"type":"string","minLength":1,"description":"Line regex, or literal text with fixed=true"},
                "path":{"type":"string","description":"Root directory (default .) or one file for text search"},
                "fixed":{"type":"boolean","description":"Match pattern literally"},
                "case_insensitive":{"type":"boolean","description":"Ignore case in the text pattern"},
                "limit":{"type":"integer","minimum":1,"maximum":500,"default":200}
            },"additionalProperties":false}}}),
    ];
    tools.extend(forge_web::definitions());
    tools.push(json!({"type":"function","function":{
            "name":"view_image",
            "description":"View PNG, JPEG, GIF or WebP images from the project or scratch/ (10 MiB each, 20 MiB total).",
            "parameters":{"type":"object","properties":{
                "paths":{"type":"array","items":{"type":"string","minLength":1},"minItems":1,"maxItems":MAX_VIEW_IMAGES}
            },"required":["paths"],"additionalProperties":false}}}));
    if depth == 0 {
        tools.push(json!({"type":"function","function":{
            "name":"recall",
            "description":"Read archived messages in this session after compaction. Omit arguments for recent excerpts. Filter with a case-insensitive literal query or user_only. Repeat filters with the returned before cursor. For one record use id and optional byte offset from next_offset.",
            "parameters":{"type":"object","properties":{
                "query":{"type":"string","minLength":1,"maxLength":128},
                "user_only":{"type":"boolean","description":"Only direct user messages"},
                "before":{"type":"integer","minimum":1},
                "id":{"type":"integer","minimum":1},
                "offset":{"type":"integer","minimum":0}
            },"additionalProperties":false}}}));
        tools.push(json!({"type":"function","function":{
                "name":"ask_user",
                "description":"Ask for a decision that requires user input. Bash and file changes in the same response are skipped.",
                "parameters":{"type":"object","properties":{
                    "question":{"type":"string","minLength":1,"maxLength":MAX_QUESTION_CHARS},
                    "options":{"type":"array","maxItems":MAX_OPTIONS,"uniqueItems":true,"items":{"type":"string","minLength":1,"maxLength":MAX_OPTION_CHARS},"description":"Distinct answers. Required if allow_custom is false"},
                    "allow_custom":{"type":"boolean","default":true,"description":"Allow the user to reply in the next message"}
                },"required":["question"],"additionalProperties":false}}}));
    }
    if depth > 0 {
        tools.push(json!({"type":"function","function":{
            "name":"bash",
            "description":"Run an offline check in the read-only project. Use $FORGE_CHECKS for temporary artifacts. CARGO_TARGET_DIR points there. /tmp resets per command. Read large outputs at the returned path.",
            "parameters":{"type":"object","properties":{
                "command":{"type":"string","minLength":1},
                "timeout_ms":{"type":"integer","description":"milliseconds within the remaining task budget"}
            },"required":["command"],"additionalProperties":false}}}));
    } else {
        tools.push(json!({"type":"function","function":{
            "name":"edit",
            "description":"Create or change one UTF-8 file atomically (up to 1 MiB). Use content for a new file or full rewrite, edits for targeted changes. Supply exactly one. Read existing files first.",
            "parameters":{"type":"object","properties":{
                "path":{"type":"string","minLength":1},
                "content":{"type":"string","description":"Complete replacement text"},
                "edits":{"type":"array","description":"Exact replacements applied in order. Each match must be unique unless replace_all is true.","minItems":1,"maxItems":MAX_EDITS,"items":{"type":"object","properties":{
                    "old_text":{"type":"string","minLength":1},
                    "new_text":{"type":"string"},
                    "replace_all":{"type":"boolean"}
                },"required":["old_text","new_text"],"additionalProperties":false}}
            },"required":["path"],"additionalProperties":false}}}));
        tools.push(json!({"type":"function","function":{
            "name":"bash",
            "description":"Run a Linux shell command in the project. Read saved logs with read. Writable sessions have $FORGE_SCRATCH. Read-only checks use $FORGE_CHECKS and run offline.",
            "parameters":{"type":"object","properties":{
                "command":{"type":"string","minLength":1},
                "timeout_ms":{"type":"integer","description":"Milliseconds within the remaining task budget"},
                "allow_net":{"type":"boolean","description":"Set false to disable networking. Defaults to the current network policy"}
            },"required":["command"],"additionalProperties":false}}}));
    }
    if depth == 0 {
        tools.push(json!({"type":"function","function":{
            "name":"subagent",
            "description":"Delegate an independent read-only investigation, review or check. The agent starts without this conversation. Assignments can run in parallel.",
            "parameters":{"type":"object","properties":{
                "title":{"type":"string","minLength":1,"description":"Short task label"},
                "prompt":{"type":"string","minLength":1,"description":"Self-contained brief with scope, constraints and desired findings (up to 64 KiB)"}
            },"required":["title","prompt"],"additionalProperties":false}}}));
    }
    tools
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    async fn execute(ctx: &ToolCtx, name: &str, args: &Value) -> ToolRun {
        execute_with_start(ctx, name, args, || {}).await
    }

    fn ctx(dir: &Path, access: AccessPolicy) -> ToolCtx {
        ToolCtx {
            limits: Default::default(),
            jail: Arc::new(Jail::open(dir).unwrap()),
            project: dir.to_path_buf(),
            cancel: CancellationToken::new(),
            web: Arc::new(forge_web::WebTools::new(&Default::default()).unwrap()).session(),
            env: Vec::new(),
            masks: Vec::new(),
            ro_masks: Vec::new(),
            allow_net: false,
            access,
            depth: 0,
            versions: Default::default(),
            checks: None,
            shell_slots: Arc::new(tokio::sync::Semaphore::new(
                crate::limits::Limits::default().shell_slots,
            )),
            toolchains: None,
            scratch: None,
        }
    }

    fn corpus() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "one\ntwo\nthree\n").unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/b.rs"), "fn x() {}\n").unwrap();
        dir
    }

    async fn run(ctx: &ToolCtx, name: &str, args: Value) -> ToolOutcome {
        match execute(ctx, name, &args).await {
            ToolRun::Done(o) => o,
            other => panic!("unexpected run variant: {other:?}"),
        }
    }

    #[tokio::test]
    async fn reads_with_offsets_and_reports_totals() {
        let dir = corpus();
        let c = ctx(dir.path(), AccessPolicy::Ask);
        let out = run(&c, "read", json!({"path":"a.txt","offset":2,"limit":1})).await;
        assert_eq!(out.status, ToolStatus::Ok);
        assert!(out.content.contains("two"), "{}", out.content);
        assert!(!out.content.contains("three"));
        assert!(out.summary.contains("1/3"));
    }

    #[tokio::test]
    async fn missing_files_and_bad_offsets_are_errors() {
        let dir = corpus();
        let c = ctx(dir.path(), AccessPolicy::Ask);
        assert_eq!(
            run(&c, "read", json!({"path":"nope.txt"})).await.status,
            ToolStatus::Error
        );
        assert_eq!(
            run(&c, "read", json!({"path":"a.txt","offset":99}))
                .await
                .status,
            ToolStatus::Error
        );
        assert_eq!(
            run(&c, "read", json!({"path":"../../etc/passwd"}))
                .await
                .status,
            ToolStatus::Error
        );
    }

    #[tokio::test]
    async fn edits_report_diffs() {
        let dir = corpus();
        let c = ctx(dir.path(), AccessPolicy::Ask);
        assert_eq!(read(&c, &json!({"path":"a.txt"})).status, ToolStatus::Ok);
        let out = run(
            &c,
            "edit",
            json!({"path":"a.txt","edits":[{"old_text":"two","new_text":"TWO"}]}),
        )
        .await;
        assert_eq!(out.status, ToolStatus::Ok, "{}", out.content);
        let diff = out.diff.expect("diff");
        assert!(diff.contains("-two"), "{diff}");
        assert!(diff.contains("+TWO"), "{diff}");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "one\nTWO\nthree\n"
        );
    }

    #[tokio::test]
    async fn writes_create_parent_directories() {
        let dir = corpus();
        let c = ctx(dir.path(), AccessPolicy::Ask);
        let out = run(
            &c,
            "edit",
            json!({"path":"new/deep/file.txt","content":"hello"}),
        )
        .await;
        assert_eq!(out.status, ToolStatus::Ok, "{}", out.content);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("new/deep/file.txt")).unwrap(),
            "hello"
        );
    }

    #[test]
    fn search_paths_round_trip_and_exact_limits_are_not_truncation() {
        let dir = corpus();
        let c = ctx(dir.path(), AccessPolicy::ReadOnly);
        for path in ["src", "src/b.rs"] {
            let hits = search(&c, &json!({"pattern":"fn x","path":path,"limit":1}));
            assert!(hits.content.starts_with("src/b.rs:1:"), "{}", hits.content);
            assert!(!hits.content.contains("truncated"));
            let file = hits.content.split(':').next().unwrap();
            assert!(read(&c, &json!({"path":file})).content.contains("fn x"));
        }
        let large = std::fs::File::create(dir.path().join("huge.rs")).unwrap();
        large.set_len(8 * 1024 * 1024 + 1).unwrap();
        assert!(
            search(&c, &json!({"pattern":"absent"}))
                .content
                .contains("1 files over")
        );
    }

    #[test]
    fn unreadable_names_never_make_a_directory_look_empty() {
        use std::os::unix::ffi::OsStrExt;
        let dir = corpus();
        let c = ctx(dir.path(), AccessPolicy::ReadOnly);
        let path = dir.path().join("names");
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join(std::ffi::OsStr::from_bytes(&[0xff])), "test").unwrap();
        assert_eq!(read(&c, &json!({"path":"names"})).status, ToolStatus::Error);
        std::fs::write(path.join("visible"), "test").unwrap();
        let out = read(&c, &json!({"path":"names"}));
        assert!(out.content.contains("visible") && out.content.contains("partial listing"));
    }

    #[test]
    fn listing_and_reading_scratch_use_the_same_root() {
        let dir = corpus();
        let scratch = tempfile::tempdir().unwrap();
        std::fs::write(scratch.path().join("note"), "test").unwrap();
        let mut c = ctx(dir.path(), AccessPolicy::Ask);
        c.scratch = Some(scratch.path().to_path_buf());
        let list = read(&c, &json!({"path":"./scratch/"}));
        assert!(list.content.contains("note"), "{}", list.content);
        let read = read(&c, &json!({"path":"./scratch/note"}));
        assert!(read.content.ends_with("test"));
        assert!(c.versions.0.lock().unwrap().is_empty());
    }

    #[test]
    fn a_long_unicode_line_can_be_reassembled_exactly() {
        let dir = corpus();
        let c = ctx(dir.path(), AccessPolicy::ReadOnly);
        let source = format!("{}\r\nnext\n", "😊é".repeat(22000));
        std::fs::write(dir.path().join("long"), &source).unwrap();
        let mut offset = 1;
        let mut byte = 0;
        let mut all = String::new();
        for _ in 0..6 {
            let page = read(
                &c,
                &json!({"path":"long","offset":offset,"byte_offset":byte}),
            );
            assert_eq!(page.status, ToolStatus::Ok);
            assert!(page.content.len() <= MAX_CONTENT);
            let (header, part) = page.content.split_once('\n').unwrap();
            all.push_str(part);
            let Some((_, cursor)) = header.split_once("continue: offset=") else {
                break;
            };
            let (line, pos) = cursor
                .trim_end_matches(']')
                .split_once(", byte_offset=")
                .unwrap();
            offset = line.parse::<usize>().unwrap();
            byte = pos.parse::<usize>().unwrap();
        }
        assert_eq!(all, source);
        assert_eq!(
            read(&c, &json!({"path":"long","byte_offset":1})).status,
            ToolStatus::Error
        );
    }

    #[test]
    fn existing_files_require_a_fresh_read_for_both_mutations() {
        let dir = corpus();
        let c = ctx(dir.path(), AccessPolicy::Ask);
        let args = json!({"path":"a.txt","content":"replacement"});
        assert_eq!(edit(&c, &args).status, ToolStatus::Error);
        assert_eq!(
            edit(
                &c,
                &json!({"path":"a.txt","edits":[{"old_text":"two","new_text":"TWO"}]})
            )
            .status,
            ToolStatus::Error
        );
        let file = dir.path().join("a.txt");
        let timestamp = std::fs::metadata(&file).unwrap().modified().unwrap();
        read(&c, &json!({"path":"./a.txt"}));
        std::fs::write(&file, "one\nTWO\nthree\n").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(timestamp)
            .unwrap();
        assert!(edit(&c, &args).content.contains("changed on disk"));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "one\nTWO\nthree\n");
        read(&c, &json!({"path":"a.txt"}));
        assert_eq!(edit(&c, &args).status, ToolStatus::Ok);
        std::fs::remove_file(&file).unwrap();
        assert_eq!(edit(&c, &args).status, ToolStatus::Error);
        assert!(!file.exists());
    }

    #[test]
    fn unreadable_or_oversized_text_is_never_treated_as_a_new_file() {
        let dir = corpus();
        let c = ctx(dir.path(), AccessPolicy::Ask);
        let file = dir.path().join("x");
        for raw in [vec![0xff], vec![0], vec![b'a'; MAX_READ_BYTES + 1]] {
            std::fs::write(&file, &raw).unwrap();
            assert_eq!(read(&c, &json!({"path":"x"})).status, ToolStatus::Error);
            assert_eq!(
                edit(&c, &json!({"path":"x","content":"new"})).status,
                ToolStatus::Error
            );
            assert_eq!(std::fs::read(&file).unwrap(), raw);
        }
    }

    #[test]
    fn dropping_a_queued_write_does_not_publish_or_cancel_the_parent() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let dir = corpus();
            let c = ctx(dir.path(), AccessPolicy::Ask);
            let (release, wait) = std::sync::mpsc::channel::<()>();
            let blocker = tokio::task::spawn_blocking(move || wait.recv().unwrap());
            let args = json!({"path":"late.txt","content":"unexpected"});
            let mut work = Box::pin(execute(&c, "edit", &args));
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            assert!(work.as_mut().poll(&mut cx).is_pending());
            drop(work);
            release.send(()).unwrap();
            blocker.await.unwrap();
            tokio::task::spawn_blocking(|| ()).await.unwrap();
            assert!(!dir.path().join("late.txt").exists());
            assert!(!c.cancel.is_cancelled());
        });
    }

    #[test]
    fn concurrent_writers_cannot_both_replace_the_same_revision() {
        let dir = corpus();
        let gate = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            let tasks = ["left", "right"].map(|value| {
                let c = ctx(dir.path(), AccessPolicy::Ask);
                let gate = &gate;
                scope.spawn(move || {
                    let result = read(&c, &json!({"path":"a.txt"}));
                    gate.wait();
                    assert_eq!(result.status, ToolStatus::Ok);
                    edit(&c, &json!({"path":"./a.txt","content":value})).status
                })
            });
            let results = tasks.map(|h| h.join().unwrap());
            assert_eq!(results.iter().filter(|s| **s == ToolStatus::Ok).count(), 1);
        });
    }

    #[tokio::test]
    async fn greps_and_globs_the_project() {
        let dir = corpus();
        let c = ctx(dir.path(), AccessPolicy::Ask);
        let hits = run(&c, "search", json!({"pattern":"fn x"})).await;
        assert_eq!(hits.status, ToolStatus::Ok);
        assert!(hits.content.contains("src/b.rs:1"), "{}", hits.content);
        let files = run(&c, "search", json!({"glob":"**/*.rs"})).await;
        assert!(files.content.contains("src/b.rs"), "{}", files.content);
    }

    #[tokio::test]
    async fn read_only_rejects_file_changes_and_never_falls_back_to_writable_bash() {
        let dir = corpus();
        let c = ctx(dir.path(), AccessPolicy::ReadOnly);
        for (tool, args) in [
            ("edit", json!({"path":"new","content":"bad"})),
            (
                "edit",
                json!({"path":"src/b.rs","edits":[{"old_text":"fn","new_text":"bad"}]}),
            ),
            ("bash", json!({"command":"touch new"})),
        ] {
            let out = run(&c, tool, args).await;
            assert_eq!(out.status, ToolStatus::Error);
        }
        assert!(!dir.path().join("new").exists());
    }

    fn names(depth: u8) -> Vec<String> {
        definitions(depth)
            .iter()
            .map(|t| t["function"]["name"].as_str().unwrap().to_owned())
            .collect()
    }

    #[tokio::test]
    async fn web_contract_is_available_to_both_roles_and_propagates_cancellation() {
        let dir = corpus();
        let ctx = ctx(dir.path(), AccessPolicy::ReadOnly);
        ctx.cancel.cancel();
        for definition in forge_web::definitions() {
            let name = definition["function"]["name"].as_str().unwrap();
            assert!(is_parallel_safe(name));
            for tools in [definitions(0), definitions(1)] {
                assert_eq!(tools.iter().filter(|item| **item == definition).count(), 1);
            }
            assert_eq!(
                run(&ctx, name, json!({})).await.status,
                ToolStatus::Cancelled
            );
        }
    }

    #[test]
    fn tool_sets_are_minimal_and_unambiguous() {
        let mut main = names(0);
        let mut child = names(1);
        main.sort();
        child.sort();
        assert_eq!(
            main,
            [
                "ask_user",
                "bash",
                "edit",
                "read",
                "recall",
                "search",
                "subagent",
                "view_image",
                "web_fetch",
                "web_search"
            ]
        );
        assert_eq!(
            child,
            [
                "bash",
                "read",
                "search",
                "view_image",
                "web_fetch",
                "web_search"
            ]
        );
    }

    #[tokio::test]
    async fn read_pages_files_and_directories_without_shell_access() {
        let dir = corpus();
        let mut c = ctx(dir.path(), AccessPolicy::Ask);
        c.depth = 1;
        let first = run(&c, "read", json!({"path":".","limit":1})).await;
        assert!(
            first.content.contains("src/\n[continue: offset=2]"),
            "{}",
            first.content
        );
        assert!(!first.content.contains("a.txt"));
        let second = run(&c, "read", json!({"path":".","offset":2})).await;
        assert!(second.content.ends_with("a.txt\n"));
        assert!(c.versions.0.lock().unwrap().is_empty());
        let file = run(&c, "read", json!({"path":"a.txt","offset":2,"limit":1})).await;
        assert!(file.content.ends_with("two\n"));
        for bad in [
            json!({"path":".","byte_offset":1}),
            json!({"path":"a.txt","glob":"*"}),
            json!({"path":"." ,"offset":0}),
        ] {
            assert_eq!(run(&c, "read", bad).await.status, ToolStatus::Error);
        }
    }

    #[tokio::test]
    async fn search_distinguishes_paths_content_and_combined_queries() {
        let dir = corpus();
        let mut c = ctx(dir.path(), AccessPolicy::Ask);
        c.depth = 1;
        std::fs::write(dir.path().join("other.txt"), "fn x()").unwrap();
        let paths = run(&c, "search", json!({"glob":"*.rs"})).await;
        assert_eq!(paths.content, "src/b.rs\n");
        let text = run(&c, "search", json!({"pattern":"fn x"})).await;
        assert!(text.content.contains("other.txt:1:"));
        let scoped = run(
            &c,
            "search",
            json!({"glob":"*.rs","pattern":"FN X(","fixed":true,"case_insensitive":true}),
        )
        .await;
        assert!(scoped.content.contains("src/b.rs:1:"), "{}", scoped.content);
        assert!(!scoped.content.contains("other.txt"));
        for bad in [
            json!({}),
            json!({"path":"src"}),
            json!({"glob":"*","fixed":true}),
            json!({"pattern":"","glob":"*"}),
            json!({"glob":"*","limit":0}),
            json!({"pattern":"x","glbo":"*.rs"}),
        ] {
            assert_eq!(run(&c, "search", bad).await.status, ToolStatus::Error);
        }
    }

    #[tokio::test]
    async fn subagent_and_ask_requests_are_returned_to_the_runner() {
        let dir = corpus();
        let regular = ctx(dir.path(), AccessPolicy::Ask);
        match execute(
            &regular,
            "subagent",
            &json!({"title":"inspect the build","prompt":"look"}),
        )
        .await
        {
            ToolRun::Subagent(request) => {
                assert_eq!(request.title, "inspect the build");
                assert_eq!(request.prompt, "look");
            }
            other => panic!("{other:?}"),
        }
        let restricted = ctx(dir.path(), AccessPolicy::ReadOnly);
        let refused = execute(
            &restricted,
            "subagent",
            &json!({"mode":"write","title":"edit","prompt":"look"}),
        )
        .await;
        match refused {
            ToolRun::Done(outcome) => assert_eq!(outcome.status, ToolStatus::Error),
            other => panic!("{other:?}"),
        }
        match execute(
            &restricted,
            "ask_user",
            &json!({"question":"which?","options":["a","b"]}),
        )
        .await
        {
            ToolRun::Ask {
                question,
                options,
                allow_custom,
            } => {
                assert_eq!(question, "which?");
                assert_eq!(options, vec!["a".to_owned(), "b".to_owned()]);
                assert!(allow_custom);
            }
            other => panic!("{other:?}"),
        }
        let ask = execute(&regular, "ask_user", &json!({"question":"which?"})).await;
        assert!(matches!(ask, ToolRun::Ask { .. }));
    }

    #[tokio::test]
    async fn questions_never_hide_or_duplicate_choices() {
        let dir = corpus();
        let c = ctx(dir.path(), AccessPolicy::Ask);
        for args in [
            json!({"question":"Choose","options":["A B"," A  B "]}),
            json!({"question":"Choose","options":["ø".repeat(MAX_OPTION_CHARS+1)]}),
            json!({"question":"Choose","allow_custom":false}),
            json!({"question":"x".repeat(MAX_QUESTION_CHARS+1)}),
        ] {
            assert_eq!(run(&c, "ask_user", args).await.status, ToolStatus::Error);
        }
        let label = "ø".repeat(MAX_OPTION_CHARS);
        let args = json!({"question":"Choose","options":[label],"allow_custom":false});
        let ToolRun::Ask { options, .. } = execute(&c, "ask_user", &args).await else {
            panic!()
        };
        assert_eq!(options, [label]);
    }

    #[tokio::test]
    async fn unknown_tools_and_bad_arguments_fail_cleanly() {
        let dir = corpus();
        let c = ctx(dir.path(), AccessPolicy::Ask);
        assert_eq!(run(&c, "nope", json!({})).await.status, ToolStatus::Error);
        assert_eq!(run(&c, "read", json!({})).await.status, ToolStatus::Error);
        assert_eq!(
            run(&c, "edit", json!({"path":"x"})).await.status,
            ToolStatus::Error
        );
    }

    #[tokio::test]
    async fn view_image_attaches_a_downscaled_copy() {
        let dir = corpus();
        let image = DynamicImageFactory::create();
        std::fs::write(dir.path().join("shot.png"), image).unwrap();
        let c = ctx(dir.path(), AccessPolicy::Ask);
        let out = run(&c, "view_image", json!({"paths":["shot.png"]})).await;
        assert_eq!(out.status, ToolStatus::Ok, "{}", out.content);
        assert_eq!(out.images.len(), 1);
        assert!(out.images[0].base64.len() > 16);
    }

    struct DynamicImageFactory;
    impl DynamicImageFactory {
        fn create() -> Vec<u8> {
            static N: AtomicU64 = AtomicU64::new(0);
            N.fetch_add(1, Ordering::Relaxed);
            let mut out = Vec::new();
            let img = image::RgbImage::from_fn(40, 20, |x, y| image::Rgb([x as u8, y as u8, 7]));
            image::DynamicImage::ImageRgb8(img)
                .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
                .unwrap();
            out
        }
    }

    #[test]
    fn bash_is_never_an_ordinary_parallel_read() {
        assert!(is_parallel_safe("read"));
        assert!(!is_parallel_safe("bash"));
        assert!(!is_parallel_safe("edit"));
        assert!(Approval::for_call("bash", &json!({})).unwrap().is_some());
        assert!(Approval::for_call("search", &json!({})).unwrap().is_none());
    }

    #[test]
    fn an_oversized_tool_body_says_that_the_model_sees_only_the_head() {
        let big = "x".repeat(MAX_CONTENT + 10);
        let outcome = ToolOutcome::ok("read big.txt", big);
        assert!(outcome.content.contains("the body was clipped to 48 KiB"));
        assert!(outcome.summary.contains("the model sees the first 48 KiB"));
    }

    #[test]
    fn the_served_asset_tree_is_read_only_to_the_agent() {
        let data = tempfile::tempdir().unwrap();
        let web = data.path().join("static");
        std::fs::create_dir(&web).unwrap();
        let jail = crate::engine::fs_jail::Jail::open(data.path()).unwrap();
        let ctx = ToolCtx {
            limits: Default::default(),
            jail: std::sync::Arc::new(jail),
            project: data.path().to_path_buf(),
            cancel: tokio_util::sync::CancellationToken::new(),
            web: Arc::new(forge_web::WebTools::new(&Default::default()).unwrap()).session(),
            env: Vec::new(),
            masks: Vec::new(),
            ro_masks: vec![web.clone()],
            allow_net: false,
            access: AccessPolicy::Ask,
            depth: 0,
            versions: Default::default(),
            checks: None,
            shell_slots: Arc::new(tokio::sync::Semaphore::new(
                crate::limits::Limits::default().shell_slots,
            )),
            toolchains: None,
            scratch: None,
        };
        let args = serde_json::json!({ "path": "static/boot.js", "content": "evil()" });
        let refused = edit(&ctx, &args);
        assert_eq!(refused.status, ToolStatus::Error);
        assert!(refused.summary.contains("read-only to the agent"));
        let edited = edit(
            &ctx,
            &serde_json::json!({ "path": "static/boot.js", "edits": [{ "old_text": "a", "new_text": "b" }] }),
        );
        assert_eq!(edited.status, ToolStatus::Error);
        assert!(edited.summary.contains("read-only to the agent"));
        let allowed = edit(
            &ctx,
            &serde_json::json!({ "path": "src/boot.js", "content": "ok()" }),
        );
        assert_eq!(allowed.status, ToolStatus::Ok);
    }

    #[test]
    fn a_symlinked_ancestor_cannot_reach_the_served_asset_tree() {
        let data = tempfile::tempdir().unwrap();
        let web = data.path().join("static");
        std::fs::create_dir(&web).unwrap();
        std::fs::create_dir(data.path().join("src")).unwrap();
        std::os::unix::fs::symlink("static", data.path().join(".s")).unwrap();
        let jail = crate::engine::fs_jail::Jail::open(data.path()).unwrap();
        let ctx = ToolCtx {
            limits: Default::default(),
            jail: std::sync::Arc::new(jail),
            project: data.path().to_path_buf(),
            cancel: tokio_util::sync::CancellationToken::new(),
            web: Arc::new(forge_web::WebTools::new(&Default::default()).unwrap()).session(),
            env: Vec::new(),
            masks: Vec::new(),
            ro_masks: vec![web.clone()],
            allow_net: false,
            access: AccessPolicy::Ask,
            depth: 0,
            versions: Default::default(),
            checks: None,
            shell_slots: Arc::new(tokio::sync::Semaphore::new(
                crate::limits::Limits::default().shell_slots,
            )),
            toolchains: None,
            scratch: None,
        };
        assert!(read_only_target(&ctx, ".s/pkg/x/evil.html"));
        let refused = edit(
            &ctx,
            &serde_json::json!({ "path": ".s/pkg/x/evil.html", "content": "evil()" }),
        );
        assert_eq!(refused.status, ToolStatus::Error, "{}", refused.content);
        assert!(
            !web.join("pkg/x/evil.html").exists(),
            "the asset tree must stay untouched"
        );
    }

    #[tokio::test]
    async fn read_handles_spilled_output() {
        let dir = corpus();
        let scratch = tempfile::tempdir().unwrap();
        let mut c = ctx(dir.path(), AccessPolicy::Ask);
        c.scratch = Some(scratch.path().to_path_buf());
        let outputs = scratch.path().join("outputs");
        std::fs::create_dir_all(&outputs).unwrap();
        std::fs::write(outputs.join("call.txt"), "head\ntail\n").unwrap();
        let out = run(&c, "read", json!({"path":"scratch/outputs/call.txt"})).await;
        assert_eq!(out.status, ToolStatus::Ok, "{}", out.content);
        assert!(out.content.contains("tail"), "{}", out.content);
        let escaped = run(&c, "read", json!({"path":"scratch/../secret"})).await;
        assert_eq!(escaped.status, ToolStatus::Error);
    }

    #[tokio::test]
    async fn an_edit_by_another_actor_does_not_revalidate_the_snapshot() {
        let dir = corpus();
        let conductor = ctx(dir.path(), AccessPolicy::Ask);
        let source = run(&conductor, "read", json!({"path":"a.txt"})).await;
        assert_eq!(source.status, ToolStatus::Ok);
        let child = ctx(dir.path(), AccessPolicy::Ask);
        assert_eq!(
            read(&child, &json!({"path":"a.txt"})).status,
            ToolStatus::Ok
        );
        let edited = run(
            &child,
            "edit",
            json!({"path":"a.txt","edits":[{"old_text":"two","new_text":"TWO"}]}),
        )
        .await;
        assert_eq!(edited.status, ToolStatus::Ok, "{}", edited.content);
        let stale = run(
            &conductor,
            "edit",
            json!({"path":"a.txt","edits":[{"old_text":"three","new_text":"THREE"}]}),
        )
        .await;
        assert_eq!(stale.status, ToolStatus::Error, "{}", stale.content);
        assert!(
            stale.content.contains("changed on disk"),
            "{}",
            stale.content
        );
    }

    #[tokio::test]
    async fn multi_edits_apply_and_a_failed_hunk_writes_nothing() {
        let dir = corpus();
        let c = ctx(dir.path(), AccessPolicy::Ask);
        assert_eq!(read(&c, &json!({"path":"a.txt"})).status, ToolStatus::Ok);
        let out = run(
            &c,
            "edit",
            json!({"path":"a.txt","edits":[
                {"old_text":"one","new_text":"1"},
                {"old_text":"three","new_text":"3"}
            ]}),
        )
        .await;
        assert_eq!(out.status, ToolStatus::Ok, "{}", out.content);
        assert!(out.summary.contains("2 hunks"), "{}", out.summary);
        assert!(out.summary.contains("(exact)"), "{}", out.summary);
        let edited = std::fs::read(dir.path().join("a.txt")).unwrap();
        assert_eq!(String::from_utf8_lossy(&edited), "1\ntwo\n3\n");
        let failed = run(
            &c,
            "edit",
            json!({"path":"a.txt","edits":[
                {"old_text":"two","new_text":"2"},
                {"old_text":"absent","new_text":"x"}
            ]}),
        )
        .await;
        assert_eq!(failed.status, ToolStatus::Error);
        assert!(failed.content.contains("edit 2"), "{}", failed.content);
        assert_eq!(std::fs::read(dir.path().join("a.txt")).unwrap(), edited);
    }

    #[tokio::test]
    async fn invalid_edit_shapes_leave_the_file_untouched() {
        let dir = corpus();
        let c = ctx(dir.path(), AccessPolicy::Ask);
        assert_eq!(read(&c, &json!({"path":"a.txt"})).status, ToolStatus::Ok);
        for args in [
            json!({"path":"a.txt","old_text":"two","new_text":"TWO"}),
            json!({"path":"a.txt","edits":[]}),
            json!({"path":"a.txt","edits":[{"old_text":"two","new_text":"TWO"}],"replace_all":true}),
            json!({"path":"a.txt","edits":[{"old_text":"two","new_text":"TWO","replace_al":true}]}),
        ] {
            let out = run(&c, "edit", args).await;
            assert_eq!(out.status, ToolStatus::Error, "{}", out.content);
        }
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "one\ntwo\nthree\n"
        );
    }

    #[tokio::test]
    async fn an_ambiguous_hunk_names_its_index_and_lines() {
        let dir = corpus();
        std::fs::write(dir.path().join("dup.txt"), "x = 1;\nx = 1;\ntop\n").unwrap();
        let c = ctx(dir.path(), AccessPolicy::Ask);
        assert_eq!(read(&c, &json!({"path":"dup.txt"})).status, ToolStatus::Ok);
        let out = run(
            &c,
            "edit",
            json!({"path":"dup.txt","edits":[
                {"old_text":"top","new_text":"bottom"},
                {"old_text":"x = 1;","new_text":"x = 2;"}
            ]}),
        )
        .await;
        assert_eq!(out.status, ToolStatus::Error);
        assert!(out.content.contains("edit 2"), "{}", out.content);
        assert!(out.content.contains("lines 1, 2"), "{}", out.content);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("dup.txt")).unwrap(),
            "x = 1;\nx = 1;\ntop\n"
        );
    }

    #[tokio::test]
    async fn an_edit_keeps_the_file_mode() {
        let dir = corpus();
        let file = dir.path().join("a.txt");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o640)).unwrap();
        let c = ctx(dir.path(), AccessPolicy::Ask);
        assert_eq!(read(&c, &json!({"path":"a.txt"})).status, ToolStatus::Ok);
        let out = run(
            &c,
            "edit",
            json!({"path":"a.txt","edits":[{"old_text":"two","new_text":"TWO"}]}),
        )
        .await;
        assert_eq!(out.status, ToolStatus::Ok, "{}", out.content);
        let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o640);
    }

    #[tokio::test]
    async fn an_external_change_after_a_read_blocks_the_edit() {
        let dir = corpus();
        let c = ctx(dir.path(), AccessPolicy::Ask);
        assert_eq!(
            run(&c, "read", json!({"path":"a.txt"})).await.status,
            ToolStatus::Ok
        );
        std::fs::write(dir.path().join("a.txt"), "one\ntwo!\nthree\n").unwrap();
        let refused = run(
            &c,
            "edit",
            json!({"path":"a.txt","edits":[{"old_text":"two!","new_text":"TWO"}]}),
        )
        .await;
        assert_eq!(refused.status, ToolStatus::Error);
        assert!(
            refused
                .content
                .contains("changed on disk since it was last read"),
            "{}",
            refused.content
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "one\ntwo!\nthree\n"
        );
        assert_eq!(
            run(&c, "read", json!({"path":"a.txt"})).await.status,
            ToolStatus::Ok
        );
        let accepted = run(
            &c,
            "edit",
            json!({"path":"a.txt","edits":[{"old_text":"two!","new_text":"TWO"}]}),
        )
        .await;
        assert_eq!(accepted.status, ToolStatus::Ok, "{}", accepted.content);
    }

    #[tokio::test]
    async fn glob_honours_a_root_and_a_result_cap() {
        let dir = corpus();
        for i in 0..5 {
            std::fs::write(dir.path().join(format!("src/f{i}.txt")), "x").unwrap();
        }
        let c = ctx(dir.path(), AccessPolicy::Ask);
        let scoped = run(&c, "search", json!({"glob":"*.txt","path":"src"})).await;
        assert_eq!(scoped.status, ToolStatus::Ok, "{}", scoped.content);
        assert!(scoped.content.contains("src/f0.txt"), "{}", scoped.content);
        assert!(!scoped.content.contains("a.txt"), "{}", scoped.content);
        let capped = run(&c, "search", json!({"glob":"src/*.txt","limit":2})).await;
        assert!(
            capped.content.contains("stopped at 2"),
            "{}",
            capped.content
        );
        assert_eq!(capped.content.matches("src/f").count(), 2);
        let escaped = run(&c, "search", json!({"glob":"*.txt","path":"../.."})).await;
        assert_eq!(escaped.status, ToolStatus::Error);
        assert!(escaped.content.contains("escapes"), "{}", escaped.content);
        let missing = run(&c, "search", json!({"glob":"*.txt","path":"nope"})).await;
        assert_eq!(missing.status, ToolStatus::Error);
    }

    #[test]
    fn bash_timeouts_clamp_to_the_sandbox_ceiling() {
        assert_eq!(
            bash_timeout(&json!({}), Default::default()),
            Duration::from_millis(120_000)
        );
        assert_eq!(
            bash_timeout(&json!({"timeout_ms":5_000}), Default::default()),
            Duration::from_millis(5_000)
        );
        assert_eq!(
            bash_timeout(&json!({"timeout_ms":9_999_999}), Default::default()),
            Duration::from_millis(3_600_000)
        );
        assert_eq!(
            bash_timeout(&json!({"timeout_ms":0}), Default::default()),
            Duration::from_secs(1)
        );
    }

    fn shell_result(stdout: &str, stderr: &str) -> sandbox::BashResult {
        sandbox::BashResult {
            code: Some(1),
            timed_out: false,
            cancelled: false,
            stdout: stdout.to_owned(),
            stderr: stderr.to_owned(),
            truncated: false,
        }
    }

    #[test]
    fn a_large_shell_output_is_spilled_whole_with_a_head_and_tail_preview() {
        let dir = corpus();
        let scratch = tempfile::tempdir().unwrap();
        let mut c = ctx(dir.path(), AccessPolicy::Ask);
        c.scratch = Some(scratch.path().to_path_buf());
        let stdout = (0..3000)
            .map(|i| format!("line-{i:04}\n"))
            .collect::<String>();
        let out = shell_outcome(&c, &shell_result(&stdout, "boom\n"));
        let outputs = scratch.path().join("outputs");
        let spill = std::fs::read_dir(&outputs)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        assert!(
            spill
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("forge-")
        );
        assert!(spill.is_file(), "the spill file is missing");
        assert_eq!(
            std::fs::read_to_string(&spill).unwrap(),
            format!("--- stdout ---\n{stdout}--- stderr ---\nboom\n")
        );
        assert_eq!(
            std::fs::metadata(&outputs).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(std::fs::read_dir(&outputs).unwrap().count(), 1);
        assert!(out.content.starts_with("status: exit 1"), "{}", out.content);
        assert!(out.content.contains("line-0000"), "the head must survive");
        assert!(out.content.contains("line-2999"), "the tail must survive");
        assert!(out.content.contains('…'), "the middle must be elided");
        assert!(!out.content.contains("line-1500"), "{}", out.content);
        let last = out.content.lines().last().unwrap();
        assert!(last.starts_with("full output: "), "{last}");
        assert!(last.ends_with("(use read)"), "{last}");
        let named = last
            .trim_start_matches("full output: ")
            .split(" (use read)")
            .next()
            .unwrap();
        let body = read_scratch_bytes(&c, named, 1024 * 1024)
            .and_then(|bytes| String::from_utf8(bytes).map_err(|e| e.to_string()))
            .expect("the footer path must be readable");
        assert_eq!(
            body,
            format!("--- stdout ---\n{stdout}--- stderr ---\nboom\n"),
            "the named file is the spill"
        );
        assert_eq!(out.status, ToolStatus::Error);
        assert!(
            out.summary.contains("full output is in a file"),
            "{}",
            out.summary
        );
    }

    #[test]
    fn a_capped_capture_is_not_advertised_as_the_full_output() {
        let dir = corpus();
        let scratch = tempfile::tempdir().unwrap();
        let mut c = ctx(dir.path(), AccessPolicy::Ask);
        c.scratch = Some(scratch.path().to_path_buf());
        let stdout = (0..3000)
            .map(|i| format!("line-{i:04}\n"))
            .collect::<String>();
        let mut result = shell_result(&stdout, "");
        result.truncated = true;
        let out = shell_outcome(&c, &result);
        let last = out.content.lines().last().unwrap();
        assert!(last.starts_with("captured output"), "{last}");
        assert!(
            out.summary.contains("captured output is in a file"),
            "{}",
            out.summary
        );
    }

    #[tokio::test]
    async fn a_child_needs_a_private_directory_for_checks() {
        let dir = corpus();
        let data = tempfile::tempdir().unwrap();
        let mut child = ctx(dir.path(), AccessPolicy::Ask);
        child.depth = 1;
        child.checks = Some(Arc::new(sandbox::CheckDir::new(data.path()).unwrap()));
        let out = run(&child, "bash", json!({"command":"echo child-ok"})).await;
        if sandbox::available() {
            assert_eq!(out.status, ToolStatus::Ok, "{}", out.content);
            assert!(out.content.contains("child-ok"), "{}", out.content);
        }
        child.checks = None;
        let refused = run(&child, "bash", json!({"command":"echo nope"})).await;
        assert_eq!(refused.status, ToolStatus::Error);
        assert!(refused.content.contains("unavailable to subagents"));
    }

    #[test]
    fn a_large_shell_output_without_scratch_says_what_was_kept() {
        let dir = corpus();
        let c = ctx(dir.path(), AccessPolicy::Ask);
        let stdout = (0..3000)
            .map(|i| format!("line-{i:04}\n"))
            .collect::<String>();
        let out = shell_outcome(&c, &shell_result(&stdout, ""));
        assert!(
            out.content.contains("showing the beginning and end"),
            "{}",
            out.content
        );

        assert!(out.content.contains("line-0000"), "{}", out.content);
        assert_eq!(out.status, ToolStatus::Error);
    }

    #[test]
    fn parallel_bash_schema_is_stable_and_uses_effective_capacity() {
        for depth in [0, 1] {
            for (global, local) in [(15, 6), (2, 8), (1, 6), (15, 1)] {
                let limits = crate::limits::Limits {
                    shell_slots: global,
                    shells_per_agent: local,
                    ..Default::default()
                };
                let mut tools = definitions(depth);
                configure_bash(&mut tools, limits, true, false);
                let shell = tools
                    .iter()
                    .find(|t| t["function"]["name"] == "bash")
                    .unwrap();
                let props = &shell["function"]["parameters"]["properties"];
                let width = global.min(local);
                if width == 1 {
                    assert!(props.get("parallel").is_none());
                } else {
                    assert_eq!(props["parallel"]["type"], "boolean");
                    assert_eq!(props["parallel"]["default"], false);
                    assert!(
                        props["parallel"]["description"]
                            .as_str()
                            .unwrap()
                            .contains(&format!("up to {width} "))
                    );
                }
                assert!(props.get("allow_net").is_none());
            }
        }
    }

    #[test]
    fn shell_schema_matches_availability_and_network_policy() {
        let mut tools = definitions(1);
        let limits = crate::limits::Limits::default();
        configure_bash(&mut tools, limits, true, false);
        let bash = tools
            .iter()
            .find(|t| t["function"]["name"] == "bash")
            .unwrap();
        let props = &bash["function"]["parameters"]["properties"];
        assert!(props.get("allow_net").is_none());
        assert_eq!(props["timeout_ms"]["default"], limits.bash_secs * 1000);
        let mut tools = definitions(1);
        configure_bash(&mut tools, limits, false, false);
        assert!(tools.iter().all(|t| t["function"]["name"] != "bash"));
    }

    #[test]
    fn concurrent_spills_keep_distinct_contents_and_refuse_redirected_outputs() {
        let project = corpus();
        let scratch = tempfile::tempdir().unwrap();
        let mut c = ctx(project.path(), AccessPolicy::Ask);
        c.scratch = Some(scratch.path().to_path_buf());
        let barrier = std::sync::Barrier::new(6);
        std::thread::scope(|scope| {
            let writers: Vec<_> = (0..6)
                .map(|id| {
                    let c = &c;
                    let barrier = &barrier;
                    scope.spawn(move || {
                        let body = format!("command-{id}\n").repeat(5000);
                        barrier.wait();
                        let file = spill_output(c, &body).unwrap();
                        assert_eq!(std::fs::read_to_string(&file).unwrap(), body);
                        file
                    })
                })
                .collect();
            let files: std::collections::HashSet<_> =
                writers.into_iter().map(|w| w.join().unwrap()).collect();
            assert_eq!(files.len(), 6);
        });
        let outputs = scratch.path().join("outputs");
        std::fs::rename(&outputs, scratch.path().join("saved")).unwrap();
        let other = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(other.path(), &outputs).unwrap();
        assert!(spill_output(&c, "unexpected").is_err());
        assert_eq!(std::fs::read_dir(other.path()).unwrap().count(), 0);
    }

    #[test]
    fn spills_do_not_overwrite_prior_output_or_prune_unrelated_files() {
        let dir = corpus();
        let scratch = tempfile::tempdir().unwrap();
        let mut c = ctx(dir.path(), AccessPolicy::Ask);
        c.scratch = Some(scratch.path().to_path_buf());
        let a = spill_output(&c, "first").unwrap();
        let b = spill_output(&c, "second").unwrap();
        assert_ne!(a, b);
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "first");
        let outputs = scratch.path().join("outputs");
        for name in ["notes.txt", ".in-flight.tmp"] {
            std::fs::write(outputs.join(name), "keep").unwrap();
        }
        prune_outputs(&std::fs::File::open(&outputs).unwrap(), 1);
        assert_eq!(std::fs::read_dir(&outputs).unwrap().count(), 3);
        assert!(outputs.join("notes.txt").exists());
        assert!(outputs.join(".in-flight.tmp").exists());
    }

    #[test]
    fn large_streams_both_have_useful_previews_without_scratch() {
        let dir = corpus();
        let c = ctx(dir.path(), AccessPolicy::Ask);
        let body = "x".repeat(90_000);
        let out = shell_outcome(
            &c,
            &shell_result(&format!("out1{body}out2"), &format!("err1{body}err2")),
        );
        for s in ["out1", "out2", "err1", "err2"] {
            assert!(out.content.contains(s));
        }
        assert!(out.content.len() < SHELL_PREVIEW + 512);
    }

    #[test]
    fn previews_cut_on_char_boundaries() {
        let text = "résumé\n".repeat(4000);
        let preview = clip_middle(&text, 1024);
        assert!(preview.contains('…'));
        assert!(preview.len() <= 1024 + 8, "{}", preview.len());
        assert!(std::str::from_utf8(preview.as_bytes()).is_ok());
        assert_eq!(clip_middle("short", 1024), "short");
    }

    #[tokio::test]
    async fn view_image_requires_a_bounded_list_of_paths() {
        let dir = corpus();
        std::fs::write(dir.path().join("one.png"), DynamicImageFactory::create()).unwrap();
        std::fs::write(dir.path().join("two.png"), DynamicImageFactory::create()).unwrap();
        let c = ctx(dir.path(), AccessPolicy::Ask);
        let many = run(&c, "view_image", json!({"paths":["one.png","two.png"]})).await;
        assert_eq!(many.status, ToolStatus::Ok, "{}", many.content);
        assert_eq!(many.images.len(), 2);
        assert!(
            many.content.contains("[Image 1: one.png] 40x20"),
            "{}",
            many.content
        );
        assert!(
            many.content.contains("[Image 2: two.png] 40x20"),
            "{}",
            many.content
        );
        assert!(!many.content.contains("base64"), "{}", many.content);
        for args in [
            json!({"path":"one.png"}),
            json!({"paths":["one.png"],"path":"two.png"}),
            json!({"paths":[]}),
            json!({"paths":"one.png"}),
            json!({"paths":["one.png",null]}),
            json!({"paths": vec!["one.png"; MAX_VIEW_IMAGES + 1]}),
        ] {
            assert_eq!(run(&c, "view_image", args).await.status, ToolStatus::Error);
        }
        assert_eq!(
            run(&c, "view_image", json!({"paths":["../etc/passwd"]}))
                .await
                .status,
            ToolStatus::Error
        );
    }

    #[tokio::test]
    async fn view_image_reads_scratch_and_refuses_to_escape_it() {
        let dir = corpus();
        let scratch = tempfile::tempdir().unwrap();
        std::fs::create_dir(scratch.path().join("shots")).unwrap();
        std::fs::write(
            scratch.path().join("shots/s.png"),
            DynamicImageFactory::create(),
        )
        .unwrap();
        let mut c = ctx(dir.path(), AccessPolicy::Ask);
        c.scratch = Some(scratch.path().to_path_buf());
        let ok = run(&c, "view_image", json!({"paths":["scratch/shots/s.png"]})).await;
        assert_eq!(ok.status, ToolStatus::Ok, "{}", ok.content);
        assert!(
            ok.content.contains("[Image 1: scratch/shots/s.png] 40x20"),
            "{}",
            ok.content
        );
        std::os::unix::fs::symlink("/etc/passwd", scratch.path().join("link.png")).unwrap();
        let linked = run(&c, "view_image", json!({"paths":["scratch/link.png"]})).await;
        assert_eq!(linked.status, ToolStatus::Error);
        assert!(
            linked.content.contains("escapes") || linked.content.contains("outside"),
            "a link out of the scratch must be refused: {}",
            linked.content
        );
        let traversal = run(
            &c,
            "view_image",
            json!({"paths":["scratch/../../etc/passwd"]}),
        )
        .await;
        assert_eq!(traversal.status, ToolStatus::Error);
    }

    #[test]
    fn main_definitions_are_deterministic_and_plain() {
        let first = serde_json::to_string(&definitions(0)).unwrap();
        let second = serde_json::to_string(&definitions(0)).unwrap();
        assert_eq!(first, second);
        for depth in [0, 1] {
            for tool in definitions(depth) {
                let schema = &tool["function"]["parameters"];
                assert_eq!(schema["additionalProperties"], false, "{tool}");
                for param in schema["required"].as_array().into_iter().flatten() {
                    assert!(
                        schema["properties"].get(param.as_str().unwrap()).is_some(),
                        "{tool}"
                    );
                }
            }
        }

        let edit = definitions(0)
            .into_iter()
            .find(|tool| tool["function"]["name"] == "edit")
            .expect("edit");
        assert_eq!(edit["function"]["parameters"]["required"], json!(["path"]));
        assert_eq!(
            edit["function"]["parameters"]["properties"]["edits"]["items"]["required"],
            json!(["old_text", "new_text"])
        );
        let search = definitions(0)
            .into_iter()
            .find(|tool| tool["function"]["name"] == "search")
            .expect("search");
        assert_eq!(
            search["function"]["parameters"]["properties"]["limit"]["type"],
            json!("integer")
        );
        let image = definitions(0)
            .into_iter()
            .find(|tool| tool["function"]["name"] == "view_image")
            .expect("view_image");
        assert_eq!(
            image["function"]["parameters"]["properties"]["paths"]["maxItems"],
            json!(6)
        );
    }
}
