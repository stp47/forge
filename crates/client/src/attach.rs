use crate::{js_str, locale, render::esc_attr};
use forge_protocol::{PromptLimits, text_tokens};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::wasm_bindgen;
use web_sys::{Document, Element, File, HtmlInputElement};

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_name=forgeCardIndex)]
    pub(crate) fn card_index(row: &Element, card: &Element) -> i32;

    #[wasm_bindgen(catch, js_name=forgeReadFile)]
    async fn read_file(
        file: &File,
        signal: &web_sys::AbortSignal,
    ) -> Result<js_sys::Uint8Array, wasm_bindgen::JsValue>;

    #[wasm_bindgen(catch,js_name=forgeExtractDocument)]
    async fn extract_document(
        file: &File,
        kind: &str,
        signal: &web_sys::AbortSignal,
        limit: usize,
        exclusive: bool,
    ) -> Result<wasm_bindgen::JsValue, wasm_bindgen::JsValue>;
}

pub(crate) type Uploads = Rc<RefCell<Vec<Attach>>>;

pub(crate) const ATTACH_INPUT_ID: &str = "attach-input";
const MAX_RAW: usize = 256 * 1024 * 1024;
const PARALLEL_MAX: usize = 8 * 1024 * 1024;
const DOC_CLOSE: &str = "[/document]";
const GAP: &str = "\n\n";
pub(super) const DOC_OPEN: &str = "[document: ";
const BODY: &str = "]\n";
const END: &str = "\n[/document]";
const FRAMING: usize = GAP.len() + DOC_OPEN.len() + BODY.len() + END.len();

#[derive(Clone)]
pub(crate) struct Attach {
    name: String,
    md: Rc<str>,
    raw: usize,
}

impl Attach {
    pub(crate) fn new(name: String, md: String, raw: usize) -> Self {
        Self {
            name,
            md: md.into(),
            raw,
        }
    }

    fn len(&self) -> usize {
        FRAMING + self.name.len() + self.md.len()
    }
}

#[derive(Clone, Copy, Default)]
struct Usage {
    raw: usize,
    text: usize,
}

impl Usage {
    fn total(docs: &[Attach]) -> Self {
        docs.iter().fold(Self::default(), |mut used, d| {
            used.raw += d.raw;
            used.text += d.len();
            used
        })
    }

    fn check(
        &self,
        name: &str,
        raw: usize,
        text: usize,
        limits: PromptLimits,
    ) -> Result<(), String> {
        if raw > MAX_RAW.saturating_sub(self.raw) {
            return Err(locale::file_limit(name, MAX_RAW >> 20));
        }
        let free = limits.attachment_bytes().saturating_sub(self.text);
        if text > free {
            return Err(locale::file_budget(
                name,
                free / forge_protocol::TEXT_BYTES_PER_TOKEN,
                limits.attachment_tokens,
            ));
        }
        Ok(())
    }

    fn add(&mut self, d: &Attach, limits: PromptLimits) -> Result<(), String> {
        self.check(&d.name, d.raw, d.len(), limits)?;
        self.raw += d.raw;
        self.text += d.len();
        Ok(())
    }
}

pub(crate) fn fits_prompt(text: &str, docs: &[Attach], limits: PromptLimits) -> bool {
    let used = Usage::total(docs);
    used.raw <= MAX_RAW
        && used.text <= limits.attachment_bytes()
        && text_tokens(text.len()) <= limits.input_tokens
        && forge_protocol::prompt_fits_wire(text)
}

const TEXT_NAMES: &[&str] = &[
    "makefile",
    "gnumakefile",
    "dockerfile",
    "rakefile",
    "gemfile",
    "justfile",
    "procfile",
    "jenkinsfile",
    "vagrantfile",
    "brewfile",
    "containerfile",
    "caddyfile",
    "build",
    "workspace",
    "meson.build",
    "meson.options",
    "go.mod",
    "go.sum",
    "go.work",
    "readme",
    "license",
    "licence",
    "copying",
    "notice",
    "authors",
    "changelog",
    "contributing",
    "codeowners",
    "security",
    ".tool-versions",
    ".python-version",
    ".node-version",
    ".ruby-version",
    ".clang-format",
    ".clang-tidy",
];

const TEXT_DOTS: &[&str] = &[
    ".gitignore",
    ".gitattributes",
    ".gitmodules",
    ".editorconfig",
    ".npmrc",
    ".yarnrc",
    ".nvmrc",
    ".env",
    ".bashrc",
    ".zshrc",
    ".profile",
    ".prettierrc",
    ".eslintrc",
    ".babelrc",
    ".gitconfig",
    ".htaccess",
    ".dockerignore",
    ".ignore",
    ".prettierignore",
    ".eslintignore",
    ".stylelintrc",
    ".npmignore",
    ".gitlab-ci",
    ".bash_profile",
    ".zprofile",
];

enum SrcKind {
    Document(&'static str),
    Text,
}

fn classify(name: &str) -> Result<SrcKind, &'static str> {
    if TEXT_NAMES.iter().any(|n| name.eq_ignore_ascii_case(n)) {
        return Ok(SrcKind::Text);
    }
    let ext = name.rsplit_once('.').map_or("", |(_, e)| e);
    match ext.to_ascii_lowercase().as_str() {
        "rs" | "py" | "pyi" | "js" | "mjs" | "cjs" | "jsx" | "ts" | "mts" | "cts" | "tsx"
        | "java" | "kt" | "kts" | "swift" | "go" | "c" | "h" | "cpp" | "cc" | "cxx" | "c++"
        | "hpp" | "hh" | "hxx" | "m" | "mm" | "cs" | "csx" | "vb" | "fs" | "fsi" | "fsx" | "rb"
        | "rake" | "gemspec" | "php" | "phtml" | "pl" | "pm" | "lua" | "r" | "jl" | "dart"
        | "ex" | "exs" | "erl" | "hrl" | "hx" | "scala" | "sc" | "sbt" | "groovy" | "gradle"
        | "clj" | "cljs" | "cljc" | "edn" | "lisp" | "lsp" | "scm" | "ml" | "mli" | "hs"
        | "lhs" | "elm" | "zig" | "nim" | "v" | "cr" | "d" | "pas" | "pp" | "asm" | "s"
        | "nasm" | "wat" | "sol" | "f90" | "f95" | "ino" | "ipynb" | "proto" | "gql"
        | "graphql" | "thrift" | "sql" | "prisma" | "tf" | "tfvars" | "hcl" | "bzl" | "awk"
        | "sed" | "ps1" | "psm1" | "psd1" | "bat" | "cmd" | "sh" | "bash" | "zsh" | "fish"
        | "ksh" | "css" | "scss" | "sass" | "less" | "styl" | "vue" | "svelte" | "astro"
        | "ejs" | "hbs" | "haml" | "slim" | "pug" | "twig" | "liquid" | "mustache" | "erb"
        | "njk" | "jinja" | "jinja2" | "j2" | "md" | "markdown" | "mdown" | "html" | "htm"
        | "xhtml" | "xml" | "xsl" | "xslt" | "xsd" | "dtd" | "svg" | "rss" | "atom" | "plist"
        | "adoc" | "rst" | "org" | "tex" | "cls" | "sty" | "bib" | "txt" | "json" | "jsonc"
        | "json5" | "ndjson" | "jsonl" | "yaml" | "yml" | "toml" | "ini" | "cfg" | "conf"
        | "config" | "properties" | "env" | "csv" | "tsv" | "log" | "out" | "lock" | "diff"
        | "patch" | "mdx" | "qmd" | "rmd" | "typ" | "typst" | "ltx" | "texi" | "srt" | "vtt"
        | "http" | "rest" | "jsonld" | "jsonnet" | "libsonnet" | "geojson" | "hjson" | "ron"
        | "zon" | "avsc" | "graphqls" | "capnp" | "fbs" | "ddl" | "psql" | "dbml" | "csproj"
        | "fsproj" | "vbproj" | "vcxproj" | "props" | "targets" | "sln" | "slnx" | "resx"
        | "xaml" | "razor" | "cshtml" | "cmake" | "mk" | "mak" | "ninja" | "bazel" | "nix"
        | "dockerfile" | "containerfile" | "service" | "socket" | "timer" | "target" | "mount"
        | "desktop" | "rules" | "wgsl" | "glsl" | "vert" | "frag" | "comp" | "hlsl" | "metal"
        | "cu" | "cuh" | "sv" | "svh" | "vhd" | "vhdl" | "f" | "for" | "f03" | "ixx" | "cppm"
        | "inl" | "tcl" | "vim" | "el" | "gd" | "gdshader" | "gleam" | "purs" | "pyx" | "pxd"
        | "pyw" | "mermaid" | "mmd" | "puml" => Ok(SrcKind::Text),
        "pdf" => Ok(SrcKind::Document("pdf")),
        "docx" | "docm" | "dotx" | "dotm" => Ok(SrcKind::Document("docx")),
        "xlsx" | "xlsm" | "xltx" | "xltm" => Ok(SrcKind::Document("xlsx")),
        "pptx" | "pptm" | "potx" | "potm" | "ppsx" | "ppsm" => Ok(SrcKind::Document("pptx")),
        "doc" => Ok(SrcKind::Document("doc")),
        "xls" => Ok(SrcKind::Document("xls")),
        "ppt" => Ok(SrcKind::Document("ppt")),
        _ if TEXT_DOTS.iter().any(|d| {
            name.as_bytes()
                .get(..d.len())
                .is_some_and(|p| p.eq_ignore_ascii_case(d.as_bytes()))
        }) =>
        {
            Ok(SrcKind::Text)
        }
        "" => Err(locale::no_extension()),
        _ => Err(locale::unsupported()),
    }
}

fn sanitize_name(name: &mut String) {
    name.retain(|c| !c.is_control() && !matches!(c, '[' | ']' | '\\' | '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'));
    if name.len() > 120 {
        *name = name.chars().take(60).collect();
    }
}

fn neutralize_close(md: &mut String) {
    if !md.as_bytes().contains(&b'[') {
        return;
    }
    if md.contains(DOC_CLOSE) {
        *md = md.replace(DOC_CLOSE, "[/\u{200b}document]");
    }
}

pub(crate) fn compose(text: &str, docs: &[Attach], out: &mut String) {
    out.clear();
    out.reserve(text.len() + docs.iter().map(Attach::len).sum::<usize>());
    out.push_str(text);
    for d in docs {
        out.push_str(GAP);
        out.push_str(DOC_OPEN);
        out.push_str(&d.name);
        out.push_str(BODY);
        out.push_str(&d.md);
        out.push_str(END);
    }
}

pub(super) fn split_documents(text: &str) -> (&str, Vec<(&str, bool)>) {
    if !text.ends_with(DOC_CLOSE) {
        return (text, Vec::new());
    }
    let mut docs = Vec::new();
    let mut end = 0;
    let mut prompt = text;
    for (at, _) in text.match_indices(DOC_OPEN) {
        if at < end || (at != 0 && !text[..at].ends_with(GAP)) {
            continue;
        }
        let Some((header, body)) = text[at + DOC_OPEN.len()..].split_once('\n') else {
            break;
        };
        let Some(name) = header.strip_suffix(']') else {
            continue;
        };
        let Some((content, rest)) = body.split_once(END) else {
            break;
        };
        if docs.is_empty() || at != end + GAP.len() {
            docs.clear();
            prompt = &text[..at.saturating_sub(GAP.len())];
        }
        docs.push((name, !content.trim().is_empty()));
        if rest.is_empty() {
            return (prompt, docs);
        }
        end = text.len() - rest.len();
    }
    (text, Vec::new())
}

fn extract_text(buf: Vec<u8>) -> Result<String, String> {
    if let Some(enc) = utf16_bom(&buf) {
        let (pairs, extra) = buf[2..].as_chunks::<2>();
        if !extra.is_empty() {
            return Err(locale::utf16().into());
        }
        let units = pairs.iter().map(|pair| match enc {
            Utf16::Le => u16::from_le_bytes(*pair),
            Utf16::Be => u16::from_be_bytes(*pair),
        });
        let mut text = String::with_capacity(pairs.len());
        for ch in char::decode_utf16(units) {
            let ch = ch.map_err(|_| locale::utf16().to_string())?;
            if ch == '\0' {
                return Err(locale::binary().into());
            }
            text.push(ch);
        }
        return Ok(text);
    }
    if memchr::memchr(0, &buf).is_some() {
        return Err(locale::binary().into());
    }
    let mut s = String::from_utf8(buf).map_err(|_| locale::utf8().to_string())?;
    if s.starts_with('\u{feff}') {
        s.drain(..3);
    }
    Ok(s)
}

enum Utf16 {
    Le,
    Be,
}

fn utf16_bom(buf: &[u8]) -> Option<Utf16> {
    match buf {
        [0xff, 0xfe, ..] => Some(Utf16::Le),
        [0xfe, 0xff, ..] => Some(Utf16::Be),
        _ => None,
    }
}

pub(crate) fn attach_error(msgs: &Element, msg: &str) {
    let Some(doc) = msgs.owner_document() else {
        return;
    };
    if let Ok(d) = doc.create_element("div") {
        d.set_class_name("msg assistant error");
        d.set_text_content(Some(msg));
        let _ = msgs.append_child(&d);
    }
}

pub(crate) fn render_attach_row(row: &Element, pending: &[Attach]) {
    if pending.is_empty() {
        row.set_inner_html("");
        return;
    }
    row.set_inner_html(&attach_row_html(pending));
}

pub(crate) fn attach_row_html(pending: &[Attach]) -> String {
    let mut s = String::with_capacity(pending.len() * 96);
    for d in pending {
        s.push_str("<div class=\"af\"><b>");
        esc_attr(&d.name, &mut s);
        s.push_str("</b><button class=\"af-x\" type=\"button\" aria-label=\"");
        s.push_str(locale::remove_file());
        s.push_str("\">×</button></div>");
    }
    s
}

pub(crate) fn enqueue(doc: &Document, queue: &mut VecDeque<File>) {
    let Some(inp) = doc.get_element_by_id(ATTACH_INPUT_ID) else {
        return;
    };
    let inp = inp.unchecked_into::<HtmlInputElement>();
    if let Some(files) = inp.files() {
        queue.extend((0..files.length()).filter_map(|i| files.item(i)));
    }
    inp.set_value("");
}

pub(crate) async fn ingest_files(
    mut files: VecDeque<File>,
    uploads: &Uploads,
    signal: &web_sys::AbortSignal,
    limits: PromptLimits,
) -> (Vec<Attach>, Vec<String>) {
    const ERROR_PREVIEWS: usize = 8;
    let mut errors = Vec::new();
    let mut omitted = 0usize;
    let mut staged = Vec::new();
    let mut existing = uploads.borrow().len();
    let mut base = Usage::total(&uploads.borrow());
    let mut used = base;
    while let Some(file) = files.pop_front() {
        let pair = file.size() <= PARALLEL_MAX as f64
            && files.front().is_some_and(|next| {
                next.size() <= PARALLEL_MAX as f64
                    && file.size() + next.size() <= MAX_RAW.saturating_sub(used.raw) as f64
            });
        let staged_bytes = used.text - base.text;
        let first = ingest_one(file, signal, used, staged_bytes, limits);
        let results = if pair {
            let second = ingest_one(
                files.pop_front().unwrap(),
                signal,
                used,
                staged_bytes,
                limits,
            );
            let (a, b) = futures_util::future::join(first, second).await;
            [Some(a), Some(b)]
        } else {
            [Some(first.await), None]
        };
        if signal.aborted() {
            return (Vec::new(), Vec::new());
        }
        if existing != uploads.borrow().len() {
            let docs = uploads.borrow();
            existing = docs.len();
            let staged_raw = used.raw - base.raw;
            base = Usage::total(&docs);
            used = Usage {
                raw: base.raw + staged_raw,
                text: base.text + staged_bytes,
            };
        }
        for result in results.into_iter().flatten() {
            match result.and_then(|d| used.add(&d, limits).map(|_| d)) {
                Ok(doc) => staged.push(doc),
                Err(error) if errors.len() < ERROR_PREVIEWS => errors.push(error),
                Err(_) => omitted += 1,
            }
        }
    }
    if omitted != 0 {
        errors.push(locale::omitted_files(omitted));
    }
    (staged, errors)
}

async fn ingest_one(
    f: File,
    signal: &web_sys::AbortSignal,
    used: Usage,
    staged_bytes: usize,
    limits: PromptLimits,
) -> Result<Attach, String> {
    let mut name = f.name();
    let raw = f.size() as usize;
    let kind = classify(&name);
    sanitize_name(&mut name);
    let kind = kind.map_err(|e| locale::file_error(&name, e))?;
    if raw == 0 {
        return Err(locale::empty_file(&name));
    }
    let framing = FRAMING + name.len();
    used.check(&name, raw, framing + 1, limits)?;
    let free = limits.attachment_bytes() - staged_bytes - framing;
    let mut md = match kind {
        SrcKind::Text => {
            if raw > free * 2 + 2 {
                return Err(locale::file_budget(
                    &name,
                    free / forge_protocol::TEXT_BYTES_PER_TOKEN,
                    limits.attachment_tokens,
                ));
            }
            let bytes = read_file(&f, signal)
                .await
                .map_err(|e| locale::read_failed(&name, js_str(e)))?;
            extract_text(bytes.to_vec())
        }
        SrcKind::Document(format) => extract_document(&f, format, signal, free, raw > PARALLEL_MAX)
            .await
            .map_err(js_str)
            .and_then(|v| {
                v.as_string()
                    .ok_or_else(|| locale::invalid_document().to_owned())
            }),
    }
    .map_err(|e| locale::extract_failed(&name, &e))?;
    if md
        .trim_start_matches(|c: char| c.is_whitespace() || c.is_control())
        .is_empty()
    {
        return Err(locale::empty_file(&name));
    }
    neutralize_close(&mut md);
    Ok(Attach::new(name, md, raw))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_office_and_text() {
        assert!(matches!(classify("a.docx"), Ok(SrcKind::Document("docx"))));
        assert!(matches!(classify("B.XLSX"), Ok(SrcKind::Document("xlsx"))));
        assert!(matches!(classify("c.Ppt"), Ok(SrcKind::Document("ppt"))));
        assert_eq!(classify("z.exe").err(), Some("Unsupported file format"));
        for n in [
            "main.rs",
            "app.PY",
            "x.ts",
            "style.css",
            "doc.md",
            "data.json",
            "Makefile",
            ".gitignore",
            "CMakeLists.txt",
            ".GITIGNORE.bak",
            ".env.local",
            "LICENSE",
            "go.mod",
            "Containerfile",
            "summary.TYP",
            "notebook.qmd",
            "crate.nix",
            "build.cmake",
            "shader.wgsl",
            "worker.service",
            "project.csproj",
            "flow.mmd",
        ] {
            assert!(matches!(classify(n), Ok(SrcKind::Text)), "{n}");
        }
        for n in [
            "photo.jpg",
            "archive.zip",
            "lib.rs.bak",
            "template.xlsb",
            "movie.mov",
            "音楽",
        ] {
            assert!(classify(n).is_err(), "{n}");
        }
    }

    #[test]
    fn document_extensions_take_priority_over_dotfile_prefixes() {
        for (kind, extensions) in [
            ("pdf", "PDF"),
            ("docx", "docx DoCM dotx dotm"),
            ("xlsx", "xlsx xlsm xltx xltm"),
            ("pptx", "pptx pptm potx potm ppsx ppsm"),
        ] {
            for ext in extensions.split_whitespace() {
                let name = format!(".env.report.{ext}");
                assert!(
                    matches!(classify(&name), Ok(SrcKind::Document(k)) if k == kind),
                    "{name}"
                );
            }
        }
    }

    #[test]
    fn utf16_text_is_decoded_not_called_binary() {
        let mut le = vec![0xff, 0xfe];
        for u in "résumé x1".encode_utf16() {
            le.extend_from_slice(&u.to_le_bytes());
        }
        let out = extract_text(le).expect("utf-16le text");
        assert_eq!(out, "résumé x1");

        let mut be = vec![0xfe, 0xff];
        for u in "abc 12".encode_utf16() {
            be.extend_from_slice(&u.to_be_bytes());
        }
        assert_eq!(extract_text(be).expect("utf-16be text"), "abc 12");

        let nul = b"a\0b".to_vec();
        assert!(
            extract_text(nul).is_err(),
            "a NUL without a UTF-16 BOM stays binary"
        );
    }

    #[test]
    fn utf16_rejects_truncation_unpaired_surrogates_and_nul() {
        assert!(extract_text(vec![0xff, 0xfe, 65]).is_err());
        assert!(extract_text(vec![0xff, 0xfe, 0, 0xd8]).is_err());
        assert!(extract_text(vec![0xfe, 0xff, 0, 0]).is_err());
        assert_eq!(
            extract_text(vec![0xfe, 0xff, 0xd8, 0x3e, 0xdd, 0x80]).unwrap(),
            "🦀"
        );
    }

    #[test]
    fn strict_utf8_and_bom() {
        assert_eq!(
            extract_text(b"hello\nworld".to_vec()).unwrap(),
            "hello\nworld"
        );
        assert_eq!(
            extract_text("\u{feff}data".as_bytes().to_vec()).unwrap(),
            "data"
        );
        assert!(extract_text(b"a\0b".to_vec()).is_err());
        assert!(extract_text(vec![0xCF, 0xF0, 0xE8]).is_err());
    }

    #[test]
    fn budgets_count_wrappers_names_and_raw_files_independently() {
        let limits = PromptLimits {
            input_tokens: 100,
            attachment_tokens: 40,
        };
        let mut used = Usage::default();
        let mut docs = vec![Attach::new("a.md".into(), "body".into(), MAX_RAW - 2)];
        used.add(&docs[0], limits).unwrap();
        let mut out = String::new();
        compose("hello", &docs, &mut out);
        assert_eq!(out, "hello\n\n[document: a.md]\nbody\n[/document]");
        assert_eq!(used.text, out.len() - 5);
        let mut last = Attach::new("🦀".into(), String::new(), 3);
        assert!(used.add(&last, limits).unwrap_err().contains("256"));
        last.raw = 2;
        let free = limits.attachment_bytes() - used.text - last.len();
        last.md = "x".repeat(free + 1).into();
        assert!(used.add(&last, limits).unwrap_err().contains("40"));
        last.md = "\\".repeat(free).into();
        used.add(&last, limits).unwrap();
        docs.push(last);
        compose("hello", &docs, &mut out);
        assert_eq!(used.raw, MAX_RAW);
        assert_eq!(used.text, limits.attachment_bytes());
        assert_eq!(out.len(), used.text + 5);
        assert!(fits_prompt(&out, &docs, limits));
        assert!(!fits_prompt(
            &out,
            &docs,
            PromptLimits {
                attachment_tokens: 39,
                ..limits
            }
        ));
        assert!(!fits_prompt(&"x".repeat(301), &docs, limits));
    }

    #[test]
    fn fake_close_is_neutralized() {
        let mut md = "x [/document] y".to_owned();
        neutralize_close(&mut md);
        assert!(!md.contains("[/document]"));
    }

    #[test]
    fn name_sanitizing() {
        let mut n = "a[b]c\nd\\e".to_owned();
        sanitize_name(&mut n);
        assert_eq!(n, "abcde");
        let mut hidden = "\u{202e}re\u{2066}port\0.md".to_string();
        sanitize_name(&mut hidden);
        assert_eq!(hidden, "report.md");
        let mut long = "x".repeat(200);
        sanitize_name(&mut long);
        assert_eq!(long.len(), 60);
    }

    #[test]
    fn attach_row_html_escapes_hostile_names() {
        let docs = vec![Attach::new(
            "<img src=x onerror=alert(1)>.md".into(),
            "x".into(),
            0,
        )];
        let html = attach_row_html(&docs);
        assert!(!html.contains("<img"), "{html}");

        assert!(
            html.contains("&lt;img src=x onerror=alert(1)&gt;.md"),
            "{html}"
        );

        assert_eq!(
            html.matches('<').count(),
            6,
            "only the wrapper and the remove control: {html}"
        );
        assert!(html.starts_with("<div class=\"af\"><b>"), "{html}");
        assert!(
            html.ends_with(
                "</b><button class=\"af-x\" type=\"button\" \
                 aria-label=\"Remove file\">×</button></div>"
            ),
            "{html}"
        );

        let docs = vec![Attach::new(
            "a\" onmouseover=\"x\" b'c`; ] > .md".into(),
            "x".into(),
            0,
        )];
        let html = attach_row_html(&docs);
        assert!(!html.contains("onmouseover=\"x\""), "{html}");
        assert!(html.contains("&quot;"), "{html}");
    }
}
