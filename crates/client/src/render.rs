use crate::pacing::Pacer;
use crate::{locale, win};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

use pulldown_cmark::{CodeBlockKind, Event, LinkType, Options, Parser, Tag, TagEnd, html};
use pulldown_latex::config::DisplayMode;
use pulldown_latex::{Parser as LatexParser, RenderConfig, Storage, mathml::write_mathml_strict};
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::{JsFuture, spawn_local};
use web_sys::{Document, Element, HtmlTextAreaElement};

pub(crate) fn clear_copy_ok() {
    if let Some(id) = COPY_OK_TIMER.take() {
        win().clear_timeout_with_handle(id);
    }
    let tracked = COPY_OK.with(|c| c.borrow_mut().take());
    if let Some(b) = tracked {
        let _ = b.class_list().remove_1("ok");
    }
}

pub(crate) fn copy_code(btn: &Element, messages: &Element, ok_cb: &Closure<dyn FnMut()>) {
    let Some(code) = (|| btn.parent_element()?.query_selector("code").ok()?)() else {
        return;
    };
    let Some(mut text) = code.text_content() else {
        return;
    };
    if text.ends_with('\n') {
        text.pop();
    }
    let nav = win().navigator();
    let clip =
        js_sys::Reflect::get(nav.as_ref(), &JsValue::from_str("clipboard")).unwrap_or_default();
    let written = if !clip.is_null_or_undefined()
        && let Ok(f) = js_sys::Reflect::get(&clip, &JsValue::from_str("writeText"))
            .and_then(JsCast::dyn_into::<js_sys::Function>)
        && let Ok(v) = f.call1(&clip, &JsValue::from_str(&text))
    {
        Some(v)
    } else {
        None
    };
    let mut ok = written.is_some();
    if !ok && let Some(doc) = messages.owner_document() {
        let previous = doc.active_element();
        let ta = doc
            .create_element("textarea")
            .unwrap()
            .unchecked_into::<HtmlTextAreaElement>();
        let _ = ta.set_attribute(
            "style",
            "position:fixed;top:0;left:0;width:1px;height:1px;opacity:0",
        );
        ta.set_value(&text);
        let _ = messages.append_child(&ta);
        ta.select();
        if let Ok(f) = js_sys::Reflect::get(doc.as_ref(), &JsValue::from_str("execCommand"))
            .and_then(JsCast::dyn_into::<js_sys::Function>)
        {
            ok = f
                .call1(doc.as_ref(), &JsValue::from_str("copy"))
                .ok()
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
        }
        ta.remove();
        if let Some(el) = previous
            && let Some(el) = el.dyn_ref::<web_sys::HtmlElement>()
        {
            restore_focus_in_place(el);
        }
    }
    if ok {
        clear_copy_ok();
        let Ok(id) = win().set_timeout_with_callback_and_timeout_and_arguments_0(
            ok_cb.as_js_value().unchecked_ref(),
            700,
        ) else {
            return;
        };
        COPY_OK_TIMER.set(Some(id));
        let _ = btn.class_list().add_1("ok");
        COPY_OK.with(|c| *c.borrow_mut() = Some(btn.clone()));
        if let Some(p) = written.filter(|v| v.has_type::<js_sys::Promise>()) {
            let promise: js_sys::Promise = p.unchecked_into();
            spawn_local(async move {
                if JsFuture::from(promise).await.is_err() && COPY_OK_TIMER.get() == Some(id) {
                    clear_copy_ok();
                }
            });
        }
    }
}

thread_local! {
    static COPY_OK: RefCell<Option<Element>> = const { RefCell::new(None) };
    static COPY_OK_TIMER: Cell<Option<i32>> = const { Cell::new(None) };
}

thread_local! {
    static STORAGE: RefCell<Storage> = RefCell::new(Storage::new());
}

const MD_OPTS: Options = Options::ENABLE_MATH
    .union(Options::ENABLE_TABLES)
    .union(Options::ENABLE_STRIKETHROUGH)
    .union(Options::ENABLE_TASKLISTS)
    .union(Options::ENABLE_FOOTNOTES)
    .union(Options::ENABLE_GFM);

const TAIL_RESCAN_BYTES: usize = 512;

#[inline]
pub(crate) fn esc_attr(s: &str, out: &mut String) {
    let b = s.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < b.len() {
        let esc = match b[i] {
            b'&' => "&amp;",
            b'"' => "&quot;",
            b'<' => "&lt;",
            b'>' => "&gt;",
            _ => {
                i += 1;
                continue;
            }
        };
        out.push_str(&s[start..i]);
        out.push_str(esc);
        i += 1;
        start = i;
    }
    out.push_str(&s[start..]);
}

fn link_open(url: &str, image: bool) -> String {
    let mut s = String::with_capacity(url.len() + if image { 68 } else { 44 });
    s.push_str(if image { "<a class=\"img-link\"" } else { "<a" });

    let same_origin_path =
        url.starts_with('/') && !url.starts_with("//") && !url.starts_with("/\\");
    if url.starts_with("https://")
        || url.starts_with("http://")
        || url.starts_with("mailto:")
        || same_origin_path
        || url.starts_with('#')
    {
        s.push_str(" href=\"");
        esc_attr(url, &mut s);
        s.push('"');
    }
    s.push_str(" target=\"_blank\" rel=\"noopener\">");
    if image {
        s.push('\u{1f5bc}');
    }
    s
}

fn esc_code(s: &str, out: &mut String) {
    let b = s.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;
    while let Some(p) = memchr::memchr3(b'&', b'<', b'>', &b[i..]) {
        i += p;
        out.push_str(&s[start..i]);
        out.push_str(match b[i] {
            b'&' => "&amp;",
            b'<' => "&lt;",
            _ => "&gt;",
        });
        i += 1;
        start = i;
    }
    out.push_str(&s[start..]);
}

fn push_usize(s: &mut String, mut v: usize) {
    let mut buf = [0u8; 20];
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (v % 10) as u8;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    s.push_str(std::str::from_utf8(&buf[i..]).unwrap());
}

const CODE_CLAMP_LINES: usize = 50;

fn code_block(kind: &CodeBlockKind<'_>, text: &str, expanded: bool, idx: usize) -> (String, bool) {
    let nl = memchr::memchr_iter(b'\n', text.as_bytes())
        .take(CODE_CLAMP_LINES + 1)
        .count();
    let clamped = nl > CODE_CLAMP_LINES || (nl == CODE_CLAMP_LINES && !text.ends_with('\n'));
    let mut s = String::with_capacity(text.len() + 128);
    s.push_str("<div class=\"pw\"><button class=\"cb\" type=\"button\" aria-label=\"");
    s.push_str(locale::copy());
    s.push_str("\"></button><pre");
    if clamped {
        s.push_str(" class=\"clamped");
        if expanded {
            s.push_str(" expanded");
        }
        s.push_str("\" data-i=\"");
        push_usize(&mut s, idx);
        s.push_str("\" tabindex=\"0\" role=\"button\" aria-expanded=\"");
        s.push_str(if expanded { "true" } else { "false" });
        s.push('"');
    }
    s.push_str("><code");
    if let CodeBlockKind::Fenced(lang) = kind
        && let Some(lang) = lang.split_whitespace().next()
    {
        s.push_str(" class=\"language-");
        esc_attr(lang, &mut s);
        s.push('"');
    }
    s.push('>');
    esc_code(text, &mut s);
    s.push_str("</code></pre></div>");
    (s, clamped)
}

#[cold]
fn math_fallback(src: &str) -> String {
    let mut s = String::with_capacity(src.len() + 28);
    s.push_str("<code class=\"math-err\">");
    esc_code(src, &mut s);
    s.push_str("</code>");
    s
}

const MATH_CACHE_MAX: usize = 512;
const MATH_SRC_MAX: usize = 4096;

fn looks_like_markup(src: &str) -> bool {
    src.split('<').skip(1).any(|rest| {
        rest.starts_with(['/', '!', '?'])
            || rest.split_once('>').is_some_and(|(tag, _)| {
                tag.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
                    && (tag.ends_with('/')
                        || tag.contains("=\"")
                        || tag.split_whitespace().skip(1).any(|s| s.contains('=')))
            })
    })
}

const MATH_OUTPUT_MAX: usize = 256 * 1024;
struct MathOutput(Vec<u8>);

impl std::io::Write for MathOutput {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > MATH_OUTPUT_MAX.saturating_sub(self.0.len()) {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[derive(Default)]
struct MathCache {
    entries: std::collections::HashMap<Box<str>, Box<str>>,
    bytes: usize,
}
const MATH_CACHE_BYTES: usize = 512 * 1024;
fn math_html(src: &str, mode: DisplayMode, cache: &mut MathCache) -> String {
    if src.len() > MATH_SRC_MAX || looks_like_markup(src) {
        return math_fallback(src);
    }
    if let Some(hit) = cache.entries.get(src) {
        return hit.to_string();
    }
    let block = matches!(mode, DisplayMode::Block);
    let out = STORAGE.with(|s| {
        let mut store = s.borrow_mut();
        let mut output = MathOutput(Vec::with_capacity(src.len() * 12 + 64));
        output.0.extend_from_slice(if block {
            b"<span class=\"mw\">"
        } else {
            b"<span class=\"mwi\">"
        });
        let result = write_mathml_strict(
            &mut output,
            LatexParser::new(src, &store),
            RenderConfig {
                display_mode: mode,
                compatibility: pulldown_latex::compat::Compatibility::WEB,
                ..RenderConfig::default()
            },
        );
        store.reset();
        if result.is_err() {
            return math_fallback(src);
        }
        output.0.extend_from_slice(b"</span>");
        String::from_utf8(output.0).unwrap_or_else(|_| math_fallback(src))
    });
    let cost = src.len() + out.len();
    if cache.entries.len() < MATH_CACHE_MAX && cache.bytes + cost <= MATH_CACHE_BYTES {
        cache.bytes += cost;
        cache.entries.insert(src.into(), out.as_str().into());
    }
    out
}

#[derive(Default)]
struct RenderInfo {
    clamped: usize,
    table: Option<usize>,
}

fn math_delimiters(src: &str) -> std::borrow::Cow<'_, str> {
    use std::borrow::Cow;
    if !memchr::memchr_iter(b'\\', src.as_bytes())
        .any(|i| matches!(src.as_bytes().get(i + 1), Some(b'(' | b'[')))
    {
        return Cow::Borrowed(src);
    }
    let mut output = String::new();
    let mut copied = 0;
    let mut opening = None;
    let mut in_code = false;
    for (ev, range) in Parser::new_ext(src, MD_OPTS).into_offset_iter() {
        match ev {
            Event::Start(Tag::CodeBlock(_)) => in_code = true,
            Event::End(TagEnd::CodeBlock) => in_code = false,
            Event::Text(_)
                if !in_code
                    && !range.is_empty()
                    && range.start > 0
                    && src.as_bytes()[range.start - 1] == b'\\' =>
            {
                let at = range.start - 1;
                let ch = src.as_bytes()[range.start];
                if !matches!(ch, b'(' | b')' | b'[' | b']')
                    || src.as_bytes()[..at]
                        .iter()
                        .rev()
                        .take_while(|&&b| b == b'\\')
                        .count()
                        % 2
                        != 0
                {
                    continue;
                }
                if matches!(ch, b'(' | b'[') {
                    opening = Some((at, ch));
                } else if let Some((from, marker)) = opening
                    && matches!((marker, ch), (b'(', b')') | (b'[', b']'))
                {
                    opening = None;
                    let Some(body) = src.get(from + 2..at) else {
                        continue;
                    };
                    if from < copied || body.trim().is_empty() || body.contains('$') {
                        continue;
                    }
                    if copied == 0 {
                        output.reserve(src.len());
                    }
                    output.push_str(&src[copied..from]);
                    let (left, right) = if marker == b'(' {
                        ("${", "}$")
                    } else {
                        ("$$", "$$")
                    };
                    output.push_str(left);
                    output.push_str(body);
                    output.push_str(right);
                    copied = at + 2;
                }
                continue;
            }
            Event::Text(_)
            | Event::SoftBreak
            | Event::HardBreak
            | Event::InlineHtml(_)
            | Event::Start(Tag::Emphasis | Tag::Strong | Tag::Strikethrough)
            | Event::End(TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough) => continue,
            _ => {}
        }
        opening = None;
    }
    if copied == 0 {
        Cow::Borrowed(src)
    } else {
        output.push_str(&src[copied..]);
        Cow::Owned(output)
    }
}

fn render_md(
    src: &str,
    out: &mut String,
    mci: &mut MathCache,
    mcb: &mut MathCache,
    code_buf: &mut String,
    expanded: &[usize],
    base: usize,
) -> RenderInfo {
    out.clear();
    out.reserve(src.len() + src.len() / 2);
    let mut table = None;
    let mut cb_cnt = 0usize;
    let mut code: Option<CodeBlockKind<'_>> = None;
    let mut link_depth = 0usize;
    let normalized = math_delimiters(src);
    let input = Parser::new_ext(&normalized, MD_OPTS)
        .into_offset_iter()
        .map(|(ev, range)| {
            if matches!(ev, Event::Start(Tag::Table(_))) && range.end == src.len() {
                table = Some(range.start);
            }
            ev
        });
    let events = first_footnotes(input).map(|ev| match ev {
        Event::InlineMath(s) => Event::Html(math_html(&s, DisplayMode::Inline, mci).into()),
        Event::DisplayMath(s) => Event::Html(math_html(&s, DisplayMode::Block, mcb).into()),
        Event::Html(s) | Event::InlineHtml(s) => Event::Text(s),

        Event::Start(Tag::CodeBlock(kind)) => {
            code = Some(kind);
            code_buf.clear();
            Event::Text("".into())
        }
        Event::Text(t) if code.is_some() => {
            code_buf.push_str(&t);
            Event::Text("".into())
        }
        Event::End(TagEnd::CodeBlock) if code.is_some() => {
            let kind = code.take().unwrap();
            let g = cb_cnt + base;
            let (html, clamped) =
                code_block(&kind, code_buf, expanded.binary_search(&g).is_ok(), g);
            cb_cnt += clamped as usize;
            Event::Html(html.into())
        }
        Event::Start(Tag::Link {
            link_type,
            dest_url,
            ..
        }) => {
            link_depth += 1;
            if link_depth > 1 {
                Event::Html("<span>".into())
            } else if link_type == LinkType::Email {
                Event::Html(link_open(&format!("mailto:{dest_url}"), false).into())
            } else {
                Event::Html(link_open(&dest_url, false).into())
            }
        }
        Event::Start(Tag::Image { dest_url, .. }) => {
            link_depth += 1;
            if link_depth > 1 {
                Event::Html("<span class=\"img-link\">\u{1f5bc}".into())
            } else {
                Event::Html(link_open(&dest_url, true).into())
            }
        }
        Event::End(TagEnd::Link | TagEnd::Image) => {
            link_depth -= 1;
            Event::Html(if link_depth == 0 { "</a>" } else { "</span>" }.into())
        }
        e => e,
    });
    html::push_html(out, wrap_tables(events));
    RenderInfo {
        clamped: cb_cnt,
        table,
    }
}

struct FirstFootnotes<I> {
    inner: I,
    seen: std::collections::HashSet<String>,
    skipping: bool,
}

fn first_footnotes<'a, I: Iterator<Item = Event<'a>>>(inner: I) -> FirstFootnotes<I> {
    FirstFootnotes {
        inner,
        seen: std::collections::HashSet::new(),
        skipping: false,
    }
}

impl<'a, I: Iterator<Item = Event<'a>>> Iterator for FirstFootnotes<I> {
    type Item = Event<'a>;

    fn next(&mut self) -> Option<Event<'a>> {
        loop {
            let ev = self.inner.next()?;
            if self.skipping {
                if matches!(ev, Event::End(TagEnd::FootnoteDefinition)) {
                    self.skipping = false;
                }
                continue;
            }
            if let Event::Start(Tag::FootnoteDefinition(label)) = &ev
                && !self.seen.insert(label.to_string())
            {
                self.skipping = true;
                continue;
            }
            return Some(ev);
        }
    }
}

struct WrapTables<I> {
    inner: I,
    pending: Option<Event<'static>>,
}

impl<'a, I: Iterator<Item = Event<'a>>> Iterator for WrapTables<I> {
    type Item = Event<'a>;

    fn next(&mut self) -> Option<Event<'a>> {
        if let Some(ev) = self.pending.take() {
            return Some(ev);
        }
        match self.inner.next()? {
            Event::Start(Tag::Table(alignments)) => {
                self.pending = Some(Event::Start(Tag::Table(alignments)));
                Some(Event::Html("<div class=\"tw\">".into()))
            }
            Event::End(TagEnd::Table) => {
                self.pending = Some(Event::Html("</div>".into()));
                Some(Event::End(TagEnd::Table))
            }
            ev @ Event::Start(Tag::TableCell) => {
                self.pending = Some(Event::Html("<div class=\"tdx\">".into()));
                Some(ev)
            }
            Event::End(end @ TagEnd::TableCell) => {
                self.pending = Some(Event::End(end));
                Some(Event::Html("</div>".into()))
            }
            other => Some(other),
        }
    }
}

fn wrap_tables<'a, I: Iterator<Item = Event<'a>>>(inner: I) -> WrapTables<I> {
    WrapTables {
        inner,
        pending: None,
    }
}

fn tail_start(src: &str, stack: &mut Vec<usize>) -> usize {
    stack.clear();
    let mut tail = src.len();
    let normalized = math_delimiters(src);
    for (ev, range) in Parser::new_ext(&normalized, MD_OPTS).into_offset_iter() {
        match ev {
            Event::Start(_) => stack.push(range.start),
            Event::End(_) => {
                if let Some(s) = stack.pop()
                    && stack.is_empty()
                    && range.end == src.len()
                {
                    let line = src[..s].rfind('\n').map_or(0, |p| p + 1);
                    tail = if src[line..s].bytes().all(|b| b == b' ' || b == b'\t') {
                        line
                    } else {
                        s
                    };
                }
            }
            _ => {}
        }
    }
    if !src.ends_with('\n') {
        let line = src.rfind('\n').map_or(0, |p| p + 1);
        if src[line..].trim_start().starts_with('[') {
            tail = tail.min(line);
        }
    }
    tail
}

#[cfg(test)]
fn open_ancestors(html: &str) -> usize {
    let b = html.as_bytes();
    let mut i = b.len();
    let mut closed = 0usize;
    let mut depth = 0usize;
    while i > 0 {
        i -= 1;
        if b[i] == b'>' {
            let gt = i;
            while i > 0 && b[i] != b'<' {
                i -= 1;
            }
            if b[i] != b'<' {
                break;
            }
            if b.get(i + 1) == Some(&b'/') {
                closed += 1;
            } else if !(gt > 0 && b[gt - 1] == b'/') {
                if closed == 0 {
                    depth += 1;
                } else {
                    closed -= 1;
                }
            }
        }
    }
    depth
}

pub(crate) fn extend_text(host: &Element, doc: &Document, text: &str) -> bool {
    if let Some(last) = host
        .last_child()
        .and_then(|n| n.dyn_into::<web_sys::Text>().ok())
        && last.length() < 4096
    {
        return last.append_data(text).is_ok();
    }
    host.append_child(&doc.create_text_node(text)).is_ok()
}

const PLAIN_HOSTS: [&str; 4] = ["p", "li", "td", "th"];

#[inline]
fn is_plain_byte(c: u8) -> bool {
    !matches!(
        c,
        b'&' | b'<'
            | b'>'
            | b'*'
            | b'_'
            | b'`'
            | b'~'
            | b'['
            | b']'
            | b'!'
            | b'|'
            | b'\\'
            | b'\r'
            | b'\n'
            | b'$'
    )
}

fn plain_sep(src: &str) -> Option<&str> {
    let b = src.as_bytes();
    let mut i = b.len();
    let mut nl = 0usize;
    while i > 0 {
        match b[i - 1] {
            b' ' | b'\t' => i -= 1,
            b'\n' => {
                nl += 1;
                i -= 1;
                if i > 0 && b[i - 1] == b'\r' {
                    i -= 1;
                }
            }
            b'\r' => {
                nl += 1;
                i -= 1;
            }
            _ => break,
        }
    }
    match nl {
        0 => Some(&src[i..]),
        1 => Some("\n"),
        _ => None,
    }
}

fn append_plain(t: &mut Turn, end: usize) -> Option<u32> {
    if t.fence.open.is_some() {
        return None;
    }
    let delta = &t.reply[t.rendered..end];
    if !delta.as_bytes().iter().copied().all(is_plain_byte) {
        return None;
    }
    let mut start = t.rendered;
    if t.plain.is_none() {
        let host = t.tail.last_element_child()?;
        if !PLAIN_HOSTS.contains(&host.local_name().as_str()) {
            return None;
        }
        let last = host.last_child()?.dyn_into::<web_sys::Text>().ok()?;
        let sep = plain_sep(&t.reply[..start])?;
        if sep == "\n" {
            if !delta.starts_with(char::is_alphabetic) {
                return None;
            }
            let offset = last.length();
            last.append_data(&format!("\n{delta}")).ok()?;
            t.plain = Some(last);
            return Some(offset);
        }
        start -= sep.len();
        t.plain = Some(last);
    }
    let last = t.plain.as_mut().unwrap();
    let text = &t.reply[start..end];
    let offset = last.length();
    if offset < 4096 {
        last.append_data(text).ok()?;
        return Some(offset);
    }
    let next = t.doc.create_text_node(text);
    last.parent_node()?.append_child(&next).ok()?;
    *last = next;
    Some(0)
}

struct FenceScan {
    open: Option<(u8, usize)>,
    indented: bool,
    pos: usize,
    scanned: usize,
}

impl FenceScan {
    #[inline]
    fn new() -> Self {
        Self {
            open: None,
            indented: false,
            pos: 0,
            scanned: 0,
        }
    }

    fn can_append(&self, src: &str) -> bool {
        let Some((marker, len)) = self.open else {
            return false;
        };
        if self.indented {
            return false;
        }
        let line = src.as_bytes()[self.pos..]
            .strip_suffix(b"\r")
            .unwrap_or(&src.as_bytes()[self.pos..]);
        let indent = line.iter().take(4).take_while(|&&b| b == b' ').count();
        let rest = &line[indent..];
        indent == 4 || rest.len() < len || !rest[..len].iter().all(|&b| b == marker)
    }

    fn feed(&mut self, src: &str) -> bool {
        let b = src.as_bytes();
        let mut closed = false;
        while self.scanned < b.len() {
            let Some(next) = memchr::memchr(b'\n', &b[self.scanned..]) else {
                self.scanned = b.len();
                break;
            };
            let nl = self.scanned + next;
            self.scanned = nl + 1;
            let mut line = &b[self.pos..nl];
            if line.last() == Some(&b'\r') {
                line = &line[..line.len() - 1];
            }
            self.pos = nl + 1;
            let mut j = 0usize;
            while j < 3 && j < line.len() && line[j] == b' ' {
                j += 1;
            }
            let rest = &line[j..];
            let ch = match rest.first().copied() {
                Some(c @ (b'`' | b'~')) => c,
                _ => continue,
            };
            let run = rest.iter().take_while(|&&c| c == ch).count();
            if run < 3 {
                continue;
            }
            let info = &rest[run..];
            match self.open {
                Some((och, olen)) => {
                    if ch == och && run >= olen && info.iter().all(|&c| c == b' ' || c == b'\t') {
                        self.open = None;
                        closed = true;
                    }
                }
                None => {
                    if ch == b'~' || !info.contains(&b'`') {
                        self.open = Some((ch, run));
                        self.indented = j != 0;
                    }
                }
            }
        }
        closed
    }
}

const REPLY_MAX: usize = 2 * 1024 * 1024;

fn parse_interval(bytes: usize) -> f64 {
    match bytes {
        0..=8192 => 0.0,
        8193..=65536 => 30.0,
        _ => 60.0,
    }
}

struct LiveTable {
    body: Element,
    header: std::ops::Range<usize>,
    row: usize,
    source: String,
}

fn table_header(src: &str, start: usize) -> Option<std::ops::Range<usize>> {
    let mut breaks = memchr::memchr_iter(b'\n', &src.as_bytes()[start..]);
    let end = start + breaks.nth(1)? + 1;
    let header = &src[start..end];
    if header.len() > 4096 || header.contains(['[', '\r']) {
        return None;
    }
    Some(start..end)
}

fn table_rows(html: &str) -> Option<&str> {
    let html = html.strip_prefix("<div class=\"tw\"><table>")?;
    let (_, rows) = html.split_once("<tbody>")?;
    let rows = rows.trim_end().strip_suffix("</tbody></table>\n</div>")?;
    (!rows.contains("</tbody>") && rows.contains("<tr>")).then_some(rows.trim())
}

fn extend_table(t: &mut Turn, end: usize) -> bool {
    let Some(table) = &mut t.table else {
        return false;
    };
    let change = &t.reply[table.row..end];
    if change.len() > 32 * 1024
        || change.contains(['[', '\r'])
        || !change.lines().all(|line| line.starts_with('|'))
    {
        return false;
    }
    table.source.clear();
    table.source.push_str(&t.reply[table.header.clone()]);
    table.source.push_str(change);
    let info = render_md(
        &table.source,
        &mut t.buf,
        &mut t.mcache_i,
        &mut t.mcache_b,
        &mut t.code_buf,
        &[],
        0,
    );
    if info.table != Some(0) {
        return false;
    }
    let Some(rows) = table_rows(&t.buf) else {
        return false;
    };
    let replace = table.row < t.rendered;
    if replace {
        let Some(old) = table.body.last_element_child() else {
            return false;
        };
        if old.insert_adjacent_html("beforebegin", rows).is_err() {
            return false;
        }
        old.remove();
    } else if table.body.insert_adjacent_html("beforeend", rows).is_err() {
        return false;
    }
    if let Some(last) = change.rfind('\n') {
        table.row += last + 1;
    }
    if replace && !t.scroll.is_empty() {
        restore_scroll(t);
    }
    true
}

fn table_end(text: &str, from: usize, target: usize, elapsed: f64) -> Option<usize> {
    if elapsed < 30.0 {
        return None;
    }
    let bytes = text.as_bytes();
    if let Some(i) = memchr::memrchr(b'\n', &bytes[from..target]) {
        return Some(from + i + 1);
    }
    let lookahead = &bytes[target..text.len().min(target + 256)];
    if let Some(i) = memchr::memchr(b'\n', lookahead) {
        return Some(target + i + 1);
    }
    (elapsed >= 90.0).then_some(target)
}

fn render_turn(t: &mut Turn, end: usize, now: f64) -> Option<u32> {
    if end <= t.rendered {
        return None;
    }
    if !t.attached {
        let _ = t.div.append_child(&t.stable);
        let _ = t.div.append_child(&t.tail);
        t.attached = true;
    }
    let end = if t.table.is_some() && now.is_finite() {
        table_end(&t.reply, t.rendered, end, now - t.last_parse)?
    } else {
        end
    };
    let closed = t.fence.feed(&t.reply[..end]);
    t.canonical = false;
    if !closed && t.fence.open.is_none() && extend_table(t, end) {
        t.last_parse = now;
        t.rendered = end;
        return None;
    }
    if !closed && let Some(offset) = append_plain(t, end) {
        t.rendered = end;
        return Some(offset);
    }
    let delta = &t.reply[t.rendered..end];
    if !closed
        && let Some(code) = &t.code
        && t.fence.can_append(&t.reply[..end])
    {
        let lines = t.tail_lines + memchr::memchr_iter(b'\n', delta.as_bytes()).count();
        if (t.tail_lines > CODE_CLAMP_LINES || lines < CODE_CLAMP_LINES)
            && !t.reply[..t.rendered].ends_with('\r')
            && !delta.contains('\r')
            && extend_text(code, &t.doc, delta)
        {
            t.tail_lines = lines;
            t.rendered = end;
            return None;
        }
    }
    if !closed && t.rendered != 0 && now - t.last_parse < parse_interval(end - t.done) {
        return None;
    }
    t.last_parse = now;
    let region = end - t.done;
    if t.fence.open.is_none() && region >= t.next_scan && delta.contains('\n') {
        let ts = t.done + tail_start(&t.reply[t.done..end], &mut t.stack);
        if ts > t.done {
            let info = render_md(
                &t.reply[t.done..ts],
                &mut t.buf,
                &mut t.mcache_i,
                &mut t.mcache_b,
                &mut t.code_buf,
                &t.expanded,
                t.clamped_base,
            );
            if t.stable.insert_adjacent_html("beforeend", &t.buf).is_ok() {
                t.clamped_base += info.clamped;
                t.done = ts;
            }
        }
        let remaining = end - t.done;
        t.next_scan = remaining + (remaining / 2).clamp(TAIL_RESCAN_BYTES, 64 * 1024);
    }
    let info = render_md(
        &t.reply[t.done..end],
        &mut t.buf,
        &mut t.mcache_i,
        &mut t.mcache_b,
        &mut t.code_buf,
        &t.expanded,
        t.clamped_base,
    );
    let focus = focus_of(t, &t.tail);
    t.plain = None;
    t.tail.set_inner_html(&t.buf);
    t.canonical = t.done == 0;
    restore_focus(&t.tail, focus);
    restore_scroll(t);
    t.table = info.table.and_then(|start| {
        let header = table_header(&t.reply[..end], t.done + start)?;
        let body = t
            .tail
            .query_selector(":scope > .tw:last-child > table > tbody")
            .ok()??;
        let row = t.reply[..end].rfind('\n')? + 1;
        Some(LiveTable {
            body,
            header,
            row,
            source: String::new(),
        })
    });
    t.code = if t.fence.can_append(&t.reply[..end]) {
        t.tail
            .query_selector(":scope > .pw:last-child > pre > code")
            .ok()
            .flatten()
    } else {
        None
    };
    if t.code.is_some() {
        t.tail_lines = memchr::memchr_iter(b'\n', t.code_buf.as_bytes()).count();
    }
    t.rendered = end;
    None
}

struct ScrollOffset {
    node: Element,
    selector: &'static str,
    index: u32,
    left: i32,
}

pub(crate) fn track_scroll(turn: &Rc<RefCell<Turn>>, node: &Element) {
    let mut t = turn.borrow_mut();
    if !t.div.contains(Some(node)) {
        return;
    }
    let left = node.scroll_left();
    if let Some(i) = t.scroll.iter().position(|s| s.node == *node) {
        if left == 0 {
            t.scroll.swap_remove(i);
        } else {
            t.scroll[i].left = left;
        }
        return;
    }
    if left == 0 {
        return;
    }
    let Some(selector) = [".tw", "pre", ".mw", ".mwi", ".tdx"]
        .into_iter()
        .find(|sel| node.matches(sel).unwrap_or(false))
    else {
        return;
    };
    let Ok(all) = t.div.query_selector_all(selector) else {
        return;
    };
    if let Some(index) =
        (0..all.length()).find(|&i| all.item(i).is_some_and(|n| n.is_same_node(Some(node))))
    {
        t.scroll.push(ScrollOffset {
            node: node.clone(),
            selector,
            index,
            left,
        });
    }
}

fn restore_scroll(t: &mut Turn) {
    t.scroll.retain_mut(|s| {
        if t.div.contains(Some(&s.node)) {
            return true;
        }
        let Some(node) = t
            .div
            .query_selector_all(s.selector)
            .ok()
            .and_then(|list| list.item(s.index))
            .and_then(|node| node.dyn_into::<Element>().ok())
        else {
            return false;
        };
        node.set_scroll_left(s.left);
        s.node = node;
        true
    });
}

enum Focus {
    Sel(String),
    Copy(u32),
}

fn focus_of(t: &Turn, root: &Element) -> Option<Focus> {
    let el = t.doc.active_element()?;
    if !root.contains(Some(&el)) {
        return None;
    }
    if let Some(i) = el.get_attribute("data-i") {
        return Some(Focus::Sel(format!("[data-i=\"{i}\"]")));
    }
    if !el.class_list().contains("cb") {
        return None;
    }
    let all = root.query_selector_all(".cb").ok()?;
    (0..all.length())
        .find(|&k| all.item(k).is_some_and(|node| el.is_same_node(Some(&node))))
        .map(Focus::Copy)
}

fn restore_focus_in_place(element: &web_sys::HtmlElement) {
    let options = web_sys::FocusOptions::new();
    options.set_prevent_scroll(true);
    let _ = element.focus_with_options(&options);
}

fn restore_focus(root: &Element, focus: Option<Focus>) {
    let el = match focus {
        Some(Focus::Sel(sel)) => root.query_selector(&sel).ok().flatten(),
        Some(Focus::Copy(k)) => root
            .query_selector_all(".cb")
            .ok()
            .and_then(|all| all.item(k))
            .and_then(|node| node.dyn_into::<Element>().ok()),
        None => None,
    };
    if let Some(el) = el
        && let Some(h) = el.dyn_ref::<web_sys::HtmlElement>()
    {
        restore_focus_in_place(h);
    }
}

pub(crate) fn take_children(
    doc: &Document,
    element: &Element,
) -> Result<web_sys::DocumentFragment, JsValue> {
    let range = doc.create_range()?;
    range.select_node_contents(element)?;
    range.extract_contents()
}

fn unwrap_tail(t: &Turn) -> Result<(), JsValue> {
    let content = take_children(&t.doc, &t.tail)?;
    t.div.replace_child(&content, &t.tail)?;
    t.stable.remove();
    Ok(())
}

fn render_final(t: &mut Turn) {
    let focus = if t.attached {
        focus_of(t, &t.div)
    } else {
        None
    };
    if t.canonical && t.rendered == t.reply.len() && unwrap_tail(t).is_ok() {
        restore_focus(&t.div, focus);
        for offset in &t.scroll {
            offset.node.set_scroll_left(offset.left);
        }
        return;
    }
    render_md(
        &t.reply,
        &mut t.buf,
        &mut t.mcache_i,
        &mut t.mcache_b,
        &mut t.code_buf,
        &t.expanded,
        0,
    );
    t.div.set_inner_html(&t.buf);
    restore_focus(&t.div, focus);
    restore_scroll(t);
    t.rendered = t.reply.len();
}

#[derive(Default)]
pub(crate) struct Animation {
    id: Option<i32>,
    callback: Option<Closure<dyn FnMut(f64)>>,
}

impl Animation {
    pub(crate) fn request<T: 'static>(
        &mut self,
        owner: &Rc<RefCell<T>>,
        tick: fn(&Rc<RefCell<T>>, f64),
    ) -> bool {
        if self.id.is_some() {
            return true;
        }
        let cb = self.callback.get_or_insert_with(|| {
            let weak = Rc::downgrade(owner);
            Closure::wrap(Box::new(move |ts: f64| {
                if let Some(owner) = weak.upgrade() {
                    tick(&owner, ts);
                }
            }) as Box<dyn FnMut(f64)>)
        });
        self.id = win()
            .request_animation_frame(cb.as_js_value().unchecked_ref())
            .ok();
        self.id.is_some()
    }

    pub(crate) fn fired(&mut self) {
        self.id = None;
    }

    fn cancel(&mut self) {
        if let Some(id) = self.id.take() {
            let _ = win().cancel_animation_frame(id);
        }
    }
}

impl Drop for Animation {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[wasm_bindgen]
extern "C" {
    type TextFade;
    #[wasm_bindgen(js_name = forgeTextFade)]
    fn new_text_fade() -> TextFade;
    #[wasm_bindgen(method)]
    fn frame(this: &TextFade, now: f64, text: &JsValue, offset: u32) -> bool;
    #[wasm_bindgen(method)]
    fn clear(this: &TextFade);
}

pub(crate) struct Turn {
    div: Element,
    stable: Element,
    tail: Element,
    doc: Document,
    reply: String,
    buf: String,
    stack: Vec<usize>,
    mcache_i: MathCache,
    mcache_b: MathCache,
    code_buf: String,
    rendered: usize,
    done: usize,
    clamped_base: usize,
    fence: FenceScan,
    tail_lines: usize,
    attached: bool,
    canonical: bool,
    plain: Option<web_sys::Text>,
    fade: Option<TextFade>,
    fading: bool,
    pacer: Pacer,
    last_parse: f64,
    next_scan: usize,
    code: Option<Element>,
    table: Option<LiveTable>,
    scroll: Vec<ScrollOffset>,
    raf: Animation,
    finished: bool,
    expanded: Vec<usize>,

    truncated: bool,
}

pub(crate) fn new_turn(doc: &Document, div: Element) -> Rc<RefCell<Turn>> {
    let _ = div.class_list().add_1("streaming");
    let stable = doc.create_element("div").unwrap();
    stable.set_class_name("md-stable");
    let tail = doc.create_element("div").unwrap();
    tail.set_class_name("md-tail");
    Rc::new(RefCell::new(Turn {
        div,
        stable,
        tail,
        doc: doc.clone(),
        reply: String::new(),
        buf: String::new(),
        stack: Vec::new(),
        mcache_i: MathCache::default(),
        mcache_b: MathCache::default(),
        code_buf: String::new(),
        rendered: 0,
        done: 0,
        clamped_base: 0,
        fence: FenceScan::new(),
        attached: false,
        canonical: false,
        plain: None,
        fade: None,
        fading: false,
        pacer: Pacer::default(),
        last_parse: 0.0,
        next_scan: TAIL_RESCAN_BYTES,
        code: None,
        table: None,
        scroll: Vec::new(),
        raf: Animation::default(),
        finished: false,
        expanded: Vec::new(),
        truncated: false,
        tail_lines: 0,
    }))
}

fn ensure_reveal(t: &mut Turn, turn: &Rc<RefCell<Turn>>) {
    if !t.finished && (t.rendered < t.reply.len() || t.fading) && !t.raf.request(turn, reveal_tick)
    {
        t.clear_fade();
        render_turn(t, t.reply.len(), f64::INFINITY);
    }
}

impl Turn {
    fn update_fade(&mut self, now: f64, first: bool, offset: Option<u32>) {
        let initial = if first && (1..=512).contains(&self.rendered) {
            self.tail
                .first_element_child()
                .and_then(|el| el.first_child())
                .and_then(|node| node.dyn_into::<web_sys::Text>().ok())
        } else {
            None
        };
        let text = offset.and(self.plain.as_ref()).or(initial.as_ref());
        if text.is_some() || self.fading {
            let fade = self.fade.get_or_insert_with(new_text_fade);
            self.fading = fade.frame(
                now,
                text.map_or(&JsValue::NULL, AsRef::as_ref),
                offset.unwrap_or(0),
            );
        }
    }

    pub(crate) fn clear_fade(&mut self) {
        if let Some(fade) = self.fade.take() {
            fade.clear();
        }
        self.fading = false;
    }
}

fn release(t: &mut Turn) {
    t.finished = true;
    t.raf.cancel();
    t.clear_fade();
}

fn settle_final(t: &mut Turn) {
    release(t);
    render_final(t);
    let _ = t.div.class_list().remove_1("streaming");
}

fn markup_end(tail: &str, target: usize, idle: bool) -> usize {
    let remaining = tail.len() - target;
    if remaining == 0 || (remaining > 12 && !(idle && tail.len() <= 48)) {
        return target;
    }
    let start = if idle { 0 } else { target.saturating_sub(12) };
    if tail.as_bytes()[start..].iter().any(|&b| !is_plain_byte(b)) {
        tail.len()
    } else {
        target
    }
}

fn reveal_tick(turn: &Rc<RefCell<Turn>>, now: f64) {
    let mut t = turn.borrow_mut();
    t.raf.fired();
    if t.finished {
        return;
    }
    let first = t.rendered == 0;
    let offset = if t.rendered < t.reply.len() {
        render_frame(&mut t, now)
    } else {
        None
    };
    t.update_fade(now, first, offset);
    ensure_reveal(&mut t, turn);
}

fn render_frame(t: &mut Turn, now: f64) -> Option<u32> {
    let Turn {
        reply,
        rendered,
        pacer,
        ..
    } = t;
    let idle = pacer.caught_up(*rendered);
    let target = pacer.advance(reply, *rendered, now);
    let end = *rendered + markup_end(&reply[*rendered..], target - *rendered, idle);
    render_turn(t, end, now)
}

fn cap_push(reply: &mut String, truncated: &mut bool, text: &str) {
    if reply.len() < REPLY_MAX {
        let room = REPLY_MAX - reply.len();
        if text.len() <= room {
            reply.push_str(text);
            return;
        }

        let mut cut = room;
        while cut > 0 && !text.is_char_boundary(cut) {
            cut -= 1;
        }
        reply.push_str(&text[..cut]);
    }
    if !*truncated {
        *truncated = true;
        reply.push_str(locale::reply_cut());
    }
}

pub(crate) fn push_delta(turn: &Rc<RefCell<Turn>>, text: &str, live: bool) {
    if text.is_empty() {
        return;
    }
    let mut t = turn.borrow_mut();
    let Turn {
        reply, truncated, ..
    } = &mut *t;
    cap_push(reply, truncated, text);
    if live {
        ensure_reveal(&mut t, turn);
    }
}

pub(crate) fn show_snapshot(turn: &Rc<RefCell<Turn>>) {
    let mut t = turn.borrow_mut();
    let end = t.reply.len();
    if end > 0 {
        render_turn(&mut t, end, 0.0);
    }
}

pub(crate) fn finish(turn: &Rc<RefCell<Turn>>) {
    let mut t = turn.borrow_mut();
    if t.finished {
        return;
    }
    settle_final(&mut t);
}

pub(crate) fn discard(turn: &Rc<RefCell<Turn>>) {
    let mut t = turn.borrow_mut();
    release(&mut t);
    let _ = t.div.class_list().remove_1("streaming");
}

pub(crate) fn owns(turn: &Rc<RefCell<Turn>>, el: &Element) -> bool {
    turn.borrow().div.contains(Some(el))
}

pub(crate) fn toggle_clamp(turn: &Rc<RefCell<Turn>>, idx: usize) {
    let mut t = turn.borrow_mut();
    match t.expanded.binary_search(&idx) {
        Ok(i) => {
            t.expanded.remove(i);
        }
        Err(i) => t.expanded.insert(i, idx),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tex_delimiters_preserve_offsets_and_literal_code() {
        let src = r"before \(a_1 + x^2\) and \[\sqrt{y}\] end";
        assert_eq!(math_delimiters(src).len(), src.len());
        let html = md(src);
        assert!(
            html.contains("<msup>") && html.contains("<msqrt>"),
            "{html}"
        );
        assert!(
            html.contains("class=\"mw\"") && html.contains("class=\"mwi\""),
            "{html}"
        );
        for literal in [
            r"\\(a\\)",
            r"\\[a\\]",
            r"unpaired \(x",
            r"empty \(\)",
            "    \\(x\\)\n",
            "~~~\n\\[x\\]\n~~~",
            r"`\(a\)`",
            r"$\text{\(literal\)}$",
            r"[a](https://example.com/\(abc\))",
            "\\(a\n\nb\\)",
            "\\(a\n~~~\ntext\n~~~\nb\\)",
        ] {
            assert_eq!(math_delimiters(literal), literal, "{literal:?}");
        }
        let html = md("\\[\n\\begin{aligned}x&=y\\\\z&=w\\end{aligned}\n\\]");
        assert!(html.contains("<mtable"), "{html}");
    }

    #[test]
    fn inequalities_and_escaped_text_render_in_one_pass() {
        for formula in ["x<y", "x<y<z", "a<b>c", "a < b", "0<t<1"] {
            let html = md(&format!("$${formula}$$"));
            assert!(
                html.contains("<mo>&lt;</mo>") && !html.contains("math-err"),
                "{html}"
            );
        }
        let html = md(r"$$\text{given: a<b & b>c}$$");
        assert!(html.contains("a&lt;b &amp; b&gt;c"), "{html}");
    }

    #[test]
    fn interrupted_tex_always_returns_complete_math_or_escaped_source() {
        let mut cache = MathCache::default();
        for src in [
            r"\sqrt{\frac{1+\sqrt{x^2+y^2}}{1-\alpha}}",
            r"\left(\sum_{i=0}^{n} x_i^2\right)^{1/2}",
            r"\begin{array}{|l|r|}x&y\\1&2\end{array}",
            r"\begin{aligned}f(x)&=x^2\\g(x)&=\sqrt{x}\end{aligned}",
            r"\begin{cases}0&x<0\\1&x\ge0\end{cases}",
            r"\begin{pmatrix}a&b\\c&d\end{pmatrix}",
            r"\text{Length in meters}+\operatorname{mod}(a,b)",
            r"\def\pair#1{#1+#1}\pair{x}",
            r"\def\A{\alpha}\frac\A\A",
            r"\text{cost \$5 \& 10\%}",
            r"\newcommand{\f}[1]{\alpha#1}\f x",
            r"\sqrt[3]{x}",
            r"\xrightarrow[below]{above}",
        ] {
            for (end, _) in src.char_indices().skip(1) {
                let part = &src[..end];
                let out = math_html(part, DisplayMode::Block, &mut cache);
                assert!(
                    out.ends_with("</math></span>") || out == math_fallback(part),
                    "{part}: {out}"
                );
                assert!(!out.contains("<merror"), "{part}: {out}");
            }
            let out = math_html(src, DisplayMode::Block, &mut cache);
            assert!(out.ends_with("</math></span>"), "{src}: {out}");
        }
    }

    #[test]
    fn extra_array_alignment_fails_cleanly_in_the_writer() {
        use pulldown_latex::event::{
            ArrayColumn, ColumnAlignment, EnvironmentFlow, Event, Grouping,
        };
        let cols = Box::new([ArrayColumn::Column(ColumnAlignment::Center)]);
        let events = [
            Event::Begin(Grouping::Array(cols)),
            Event::EnvironmentFlow(EnvironmentFlow::Alignment),
            Event::End,
        ];
        let result = write_mathml_strict(
            Vec::new(),
            events.into_iter().map(Ok::<_, std::io::Error>),
            RenderConfig::default(),
        );
        assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn failed_formulas_cannot_leave_partial_mathml_or_affect_the_next_formula() {
        let mut cache = MathCache::default();
        for bad in [
            r"x + \unknowncmd",
            r"\frac{1}",
            r"{x",
            r"\begin{pmatrix}a&b",
            r"\def\a{\sqrt\a}\a",
            r"\hspace{em}",
            r"\Space{1em extra}{2em}{3em}",
            r"\sqrt[3",
            r"\xrightarrow[below",
            r"\begin{matrix}a\\[1pt junk]b\end{matrix}",
        ] {
            let out = math_html(bad, DisplayMode::Inline, &mut cache);
            assert!(out.starts_with("<code class=\"math-err\">"), "{bad}: {out}");
            assert!(!out.contains("<math"), "{bad}: {out}");
        }
        assert!(math_html("y^2", DisplayMode::Inline, &mut cache).contains("<msup>"));
        let mut limited = MathOutput(vec![0; MATH_OUTPUT_MAX - 1]);
        assert!(std::io::Write::write_all(&mut limited, b"abc").is_err());
        assert_eq!(limited.0.len(), MATH_OUTPUT_MAX - 1);
    }

    #[test]
    fn table_frames_prefer_complete_rows_but_partial_rows_cannot_stall() {
        let text = "| 1 | α |\n| 2 | β |\n| 3 |";
        let first = text.find('\n').unwrap() + 1;
        let second = text.rfind('\n').unwrap() + 1;
        assert_eq!(table_end(text, 0, first, 16.0), None);
        assert_eq!(table_end(text, 0, 3, 32.0), Some(first));
        assert_eq!(table_end(text, 0, second + 1, 32.0), Some(second));
        assert_eq!(table_end(text, second, text.len(), 60.0), None);
        assert_eq!(table_end(text, second, text.len(), 96.0), Some(text.len()));
        let wide = format!("| {} |\n", "x".repeat(512));
        assert_eq!(table_end(&wide, 0, 3, 40.0), None);
    }

    #[test]
    fn table_increment_uses_markdown_alignment_and_only_rows() {
        let table = "| a | b |\n|:--|--:|\n| **left** | $x^2$ |\n";
        assert_eq!(
            &table[table_header(table, 0).unwrap()],
            "| a | b |\n|:--|--:|\n"
        );
        let html = md(table);
        let rows = table_rows(&html).unwrap();
        assert!(rows.starts_with("<tr>") && rows.ends_with("</tr>"));
        assert!(rows.contains("<msup>") && rows.contains("text-align: right"));
        assert!(table_rows(&md(&format!("{table}\nnext paragraph"))).is_none());
        assert!(table_rows(&md(&format!("{table}\n{table}"))).is_none());
    }

    #[test]
    fn provisional_fences_wait_for_the_whole_line() {
        let mut scan = FenceScan::new();
        let mut text = String::from("~~~rust\nlet a = 1;\n~~");
        assert!(!scan.feed(&text));
        assert!(scan.can_append(&text));
        text.push('~');
        assert!(!scan.feed(&text));
        assert!(!scan.can_append(&text));
        text.push('\n');
        assert!(scan.feed(&text));
        let indented = "  ~~~rust\n  line\n";
        let mut scan = FenceScan::new();
        scan.feed(indented);
        assert!(!scan.can_append(indented));
    }

    #[test]
    fn fence_scan_open_close() {
        let mut f = FenceScan::new();
        let mut s = String::new();
        s.push_str("para\n");
        assert!(!f.feed(&s));
        assert!(f.open.is_none());
        s.push_str("```rust\n");
        assert!(!f.feed(&s));
        assert!(f.open.is_some());
        s.push_str("code\n```\n");
        assert!(f.feed(&s));
        assert!(f.open.is_none());
        s.push_str("``");
        assert!(!f.feed(&s));
        s.push_str("`\n");
        assert!(!f.feed(&s));
        assert!(f.open.is_some());
        s.push_str("x\n```\n");
        assert!(f.feed(&s));
        assert!(f.open.is_none());
    }

    #[test]
    fn escaping() {
        let mut o = String::new();
        esc_attr("<a>& \"", &mut o);
        assert_eq!(o, "&lt;a&gt;&amp; &quot;");
        let mut c = String::new();
        esc_code("<a>& \"", &mut c);
        assert_eq!(c, "&lt;a&gt;&amp; \"");
    }

    #[test]
    fn block_math_and_images_keep_valid_html_nesting() {
        let out = md("$$x^2$$");
        assert!(
            !out.contains("<div"),
            "a div would close the paragraph: {out}"
        );
        assert!(out.contains("<span class=\"mw\">"), "{out}");
        assert_eq!(open_ancestors(out.trim_end()), 0, "{out}");

        let out = md("[![b](https://e.co/i.png)](https://e.co)");
        assert_eq!(
            out.matches("<a ").count(),
            1,
            "an image inside a link must not nest anchors: {out}"
        );
        assert!(out.contains("<span class=\"img-link\">"), "{out}");
    }

    #[test]
    fn footnotes_render_as_notes() {
        let out = md("Text with a note[^1].\n\n[^1]: The note text.\n");
        assert!(out.contains("footnote"), "{out}");
        assert!(out.contains("The note text"), "{out}");
        assert!(
            !out.contains("[^1]: The note text."),
            "the definition must not be printed literally: {out}"
        );
    }

    #[test]
    fn link_scheme_filter() {
        assert!(
            link_open("https://e.co/a?q=1&z=2", false)
                .contains("href=\"https://e.co/a?q=1&amp;z=2\"")
        );
        assert!(link_open("/rel", false).contains("href=\"/rel\""));
        for denied in [
            "javascript:alert(1)",
            "data:text/html,x",
            "vbscript:x",
            "javascript:location='https://e.co'",
            "//evil.example/x",
            "/\\evil.example/x",
        ] {
            assert!(!link_open(denied, false).contains("href="), "{denied}");
        }
    }

    #[test]
    fn render_md_neutralizes_raw_html() {
        let mut out = String::new();
        render_md(
            "<script>alert(1)</script>",
            &mut out,
            &mut MathCache::default(),
            &mut MathCache::default(),
            &mut String::new(),
            &[],
            0,
        );
        assert!(!out.contains("<script>"));
        assert!(out.contains("&lt;script&gt;"));
    }

    #[test]
    fn render_md_table_and_code() {
        let mut out = String::new();
        render_md(
            "| a | b |\n|---|---|\n| 1 | 2 |",
            &mut out,
            &mut MathCache::default(),
            &mut MathCache::default(),
            &mut String::new(),
            &[],
            0,
        );
        assert!(out.contains("<div class=\"tw\"><table>"));
        let mut code = String::new();
        render_md(
            "```rust\nfn main(){}\n```",
            &mut code,
            &mut MathCache::default(),
            &mut MathCache::default(),
            &mut String::new(),
            &[],
            0,
        );
        assert!(code.contains("<div class=\"pw\">"));
        assert!(code.contains("<code class=\"language-rust\">"));
    }

    #[test]
    fn table_cells_wrap_their_values() {
        let out = md("| a | b |\n|---|---|\n| 1 | $x+y$ |\n| `c` | **d** |");
        assert!(out.contains("<th><div class=\"tdx\">a</div></th>"), "{out}");
        assert!(out.contains("<td><div class=\"tdx\">1</div></td>"), "{out}");
        assert!(
            out.contains("<td><div class=\"tdx\"><code>c</code></div></td>"),
            "{out}"
        );
        assert!(
            out.contains("<td><div class=\"tdx\"><span class=\"mwi\">"),
            "inline maths keeps its span inside the wrapper: {out}"
        );
        assert_eq!(
            out.matches("<div class=\"tdx\">").count(),
            out.matches("<td").count() + out.matches("<th>").count(),
            "every cell gets exactly one wrapper: {out}"
        );
        assert_eq!(
            out.matches("</div></td>").count() + out.matches("</div></th>").count(),
            6,
            "every wrapper closes before its cell: {out}"
        );
        assert_eq!(open_ancestors(out.trim_end()), 0, "{out}");
    }

    fn md(src: &str) -> String {
        let mut out = String::new();
        render_md(
            src,
            &mut out,
            &mut MathCache::default(),
            &mut MathCache::default(),
            &mut String::new(),
            &[],
            0,
        );
        out
    }

    #[test]
    fn table_alignments_survive_the_scroll_wrapper() {
        let out = md("| a | b | c |\n|:--|:-:|--:|\n| 1 | 2 | 3 |");
        assert!(out.starts_with("<div class=\"tw\"><table>"), "{out}");
        assert!(out.contains("text-align: right"), "{out}");
        assert!(out.contains("text-align: center"), "{out}");
        let table = out.find("</tbody></table>").expect("a closed table");
        let div = out.rfind("</div>").expect("the wrapper closes");
        assert!(table < div, "{out}");
        assert_eq!(open_ancestors(out.trim_end()), 0, "{out}");
    }

    #[test]
    fn a_commit_never_lands_inside_a_block() {
        for src in [
            "a\n\n    code",
            "# head\n\npara",
            "- one\n- two\n\npara",
            "> quote\n\npara",
            "```\nfence\n```\n\npara",
            "| a | b |\n|---|---|\n| 1 | 2 |",
            "setext\n======\n\npara",
        ] {
            let mut stack = Vec::new();
            let ts = tail_start(src, &mut stack);
            assert!(
                ts == 0 || src.as_bytes().get(ts - 1) == Some(&b'\n'),
                "{src:?}: commit at {ts} is not a line start"
            );
        }
        let mut stack = Vec::new();
        let src = "a\n\n    code";
        assert_eq!(tail_start(src, &mut stack), 3);
        let out = md("    code");
        assert!(out.contains("<pre><code>"), "{out}");
    }

    #[test]
    fn table_fragment_closes_tbody() {
        let out = md("| a | b |\n|---|---|\n| 1 | 2 |");
        assert!(out.contains("<tbody>"), "{out}");
        assert_eq!(
            out.matches("<tbody>").count(),
            out.matches("</tbody>").count(),
            "unbalanced tbody: {out}"
        );
        let table = out.find("</tbody></table>").expect("a closed table");
        let div = out.rfind("</div>").expect("the wrapper closes");
        assert!(table < div, "{out}");
        assert_eq!(
            open_ancestors(&out),
            0,
            "a complete table leaves no open tag"
        );
    }

    #[test]
    fn images_become_allowlisted_links() {
        let out = md("![cat](https://evil.example/x.png)");
        assert!(!out.contains("<img"), "{out}");
        assert!(out.contains("href=\"https://evil.example/x.png\""), "{out}");
        assert!(out.contains("rel=\"noopener\""), "{out}");
        assert!(out.contains("cat"), "alt text is kept as the label: {out}");

        let js = md("![x](javascript:alert(1))");
        assert!(!js.contains("<img"), "{js}");
        assert!(!js.contains("javascript:"), "{js}");

        let proto = md("![x](//evil.example/x.png)");
        assert!(!proto.contains("href="), "{proto}");
        assert!(!proto.contains("<img"), "{proto}");
    }

    #[test]
    fn unclosed_fence_renders_balanced_within_a_bound() {
        let src = format!("```\n{}", "x".repeat(200 * 1024));
        let started = std::time::Instant::now();
        let out = md(&src);
        let elapsed = started.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(10),
            "a 200 KiB unclosed fence took {elapsed:?}"
        );
        assert!(out.contains("</code></pre></div>"), "{out:.80}");
        assert_eq!(
            open_ancestors(&out),
            0,
            "a complete render leaves no open tag"
        );
    }

    #[test]
    fn render_md_allocation_stays_within_four_times_the_input() {
        let src = format!("```\n{}", "x".repeat(1024 * 1024));
        let mut out = String::new();
        render_md(
            &src,
            &mut out,
            &mut MathCache::default(),
            &mut MathCache::default(),
            &mut String::new(),
            &[],
            0,
        );
        assert!(
            out.capacity() <= 4 * src.len(),
            "capacity {} for {} input bytes",
            out.capacity(),
            src.len()
        );
        assert_eq!(open_ancestors(&out), 0);
    }

    #[test]
    fn math_edge_cases_never_emit_raw_markup() {
        let assert_escaped = |out: &str| {
            assert!(!out.contains("a & b"), "raw ampersand: {out}");
            assert!(!out.contains("a < b"), "raw less-than: {out}");
        };

        let unclosed = md(r"$$\text{a & b < c}");
        assert_escaped(&unclosed);
        assert!(unclosed.contains("&amp;"), "{unclosed}");
        assert!(unclosed.contains("&lt;"), "{unclosed}");

        for (src, want) in [
            (r"$\text{a & b < c}$", "<mtext>a &amp; b &lt; c</mtext>"),
            (r"$$\text{a & b < c}$$", "<mtext>a &amp; b &lt; c</mtext>"),
        ] {
            let out = md(src);
            assert_escaped(&out);
            assert!(out.contains(want), "{src}: {out}");
            assert!(!out.contains("<mtext>a & b"), "{src}: {out}");
        }

        for src in ["$", "$$"] {
            let out = md(src);
            assert_eq!(out.trim_end(), format!("<p>{src}</p>"));
        }
    }

    #[test]
    fn image_in_a_table_cell_and_image_with_title() {
        let table = md("| a | b |\n|---|---|\n| ![x](https://e.co/x.png) | 2 |");
        assert!(!table.contains("<img"), "{table}");
        assert!(
            table.contains(r#"<a class="img-link" href="https://e.co/x.png""#),
            "{table}"
        );
        assert!(table.contains("🖼x"), "{table}");
        assert_eq!(
            table.matches("<tbody>").count(),
            table.matches("</tbody>").count(),
            "{table}"
        );
        assert_eq!(open_ancestors(&table), 0, "{table}");

        let titled = md(r#"![cat](https://e.co/x.png "a&b <c>")"#);
        assert!(!titled.contains("<img"), "{titled}");
        assert!(
            !titled.contains("title="),
            "no tooltip may survive: {titled}"
        );
        assert!(titled.contains("cat"), "{titled}");
    }

    #[test]
    fn the_math_cache_is_bounded() {
        let mut cache = MathCache::default();
        for i in 0..(MATH_CACHE_MAX + 40) {
            let src = format!("x^{i}");
            let html = math_html(&src, DisplayMode::Inline, &mut cache);
            assert!(html.contains("<math"), "formula {i} must render");
        }
        assert_eq!(
            cache.entries.len(),
            MATH_CACHE_MAX,
            "the cache stops growing"
        );

        let hit = math_html("x^0", DisplayMode::Inline, &mut cache);
        assert!(hit.contains("<math"));
    }

    #[test]
    fn a_plain_run_only_continues_an_open_paragraph() {
        assert_eq!(plain_sep("hello "), Some(" "));
        assert_eq!(plain_sep("hello \t "), Some(" \t "));
        assert_eq!(plain_sep("hello\n  "), Some("\n"));
        assert_eq!(plain_sep("hello\n\n  "), None);
        assert_eq!(plain_sep("abzats tek"), Some(""));
        assert_eq!(plain_sep("abzats\n"), Some("\n"));
        assert_eq!(plain_sep("abzats\n\n"), None);
        assert_eq!(plain_sep("abzats\n \n"), None);
        assert_eq!(plain_sep("abzats  "), Some("  "));
        assert_eq!(plain_sep("abzats\r\n\r\n"), None);

        assert!(is_plain_byte(b'x') && is_plain_byte(b'0') && is_plain_byte(0xd0));
        for &c in b"&<>*_`~[]!".iter().chain(b"|\\\r\n$".iter()) {
            assert!(!is_plain_byte(c), "{c} is markup");
        }
    }

    #[test]
    fn a_crossing_delta_marks_the_truncation_itself() {
        let mut reply = "x".repeat(REPLY_MAX - 1);
        let mut truncated = false;
        cap_push(&mut reply, &mut truncated, &"é".repeat(1024));
        assert!(truncated, "the crossing delta must mark the truncation");
        assert!(
            reply.ends_with(locale::reply_cut()),
            "marker is the last line"
        );
        assert!(reply.len() <= REPLY_MAX + locale::reply_cut().len());

        let mut reply = "x".repeat(REPLY_MAX);
        let mut truncated = false;
        cap_push(&mut reply, &mut truncated, "ééé");
        assert!(truncated);
        assert_eq!(reply.matches("truncated").count(), 1);
        cap_push(&mut reply, &mut truncated, "ééé");
        assert_eq!(reply.matches("truncated").count(), 1, "never twice");
    }

    #[test]
    fn reply_is_capped_and_marked_once() {
        let mut reply = String::new();
        let mut truncated = false;
        let chunk = "é".repeat(2048);
        for _ in 0..600 {
            cap_push(&mut reply, &mut truncated, &chunk);
        }
        assert!(truncated, "the cap must engage");
        assert!(
            reply.len() <= REPLY_MAX + locale::reply_cut().len(),
            "{}",
            reply.len()
        );
        assert_eq!(reply.matches("truncated").count(), 1, "one marker only");

        assert!(
            reply.ends_with(locale::reply_cut()),
            "{:?}",
            &reply[reply.len() - 40..]
        );
    }

    #[test]
    fn code_block_clamp_boundaries() {
        let kind = CodeBlockKind::Fenced("rust".into());
        let t50 = "x\n".repeat(50);
        let (_, c50) = code_block(&kind, &t50, false, 0);
        assert!(!c50);
        let (s, c) = code_block(&kind, &format!("{}y", "x\n".repeat(50)), true, 7);
        assert!(c && s.contains("data-i=\"7\"") && s.contains("expanded"));
        let (_, c51) = code_block(&kind, &"x\n".repeat(51), false, 0);
        assert!(c51);
    }

    #[test]
    fn email_autolinks_get_a_mailto_scheme() {
        let out = md("<mail@e.co>");
        assert!(out.contains("href=\"mailto:mail@e.co\""), "{out}");
    }

    #[test]
    fn nested_links_never_nest_anchors() {
        for src in [
            "![![i](https://e.co/i.png)](https://e.co/o.png)",
            "![a [b](https://e.co/b)](https://e.co/o)",
        ] {
            let out = md(src);
            assert_eq!(
                out.matches("<a ").count(),
                out.matches("</a>").count(),
                "unbalanced anchors: {out}"
            );
            assert!(!out.contains("</a></a>"), "{out}");
        }
    }

    #[test]
    fn a_partial_definition_line_stays_in_the_tail() {
        let mut stack = Vec::new();
        for src in [
            "See [foo].\n\n[foo]: https://ex",
            "See [foo].\n\n[foo]: https://example.com/a/b",
            "Text[^1].\n\n[^1]: note",
        ] {
            assert_eq!(
                tail_start(src, &mut stack),
                "See [foo].\n\n"
                    .len()
                    .min(src.rfind('\n').map_or(0, |p| p + 1)),
                "a definition line must be re-parsed: {src}"
            );
        }
    }

    #[test]
    fn only_the_first_definition_of_a_footnote_is_kept() {
        let out = md("a[^1]\n\n[^1]: first\n[^1]: second\n");
        assert_eq!(
            out.matches("class=\"footnote-definition\"").count(),
            1,
            "duplicate ids are not valid HTML: {out}"
        );
        assert!(out.contains("first"), "{out}");
        assert!(!out.contains("second"), "{out}");
    }

    #[test]
    fn task_lists_keep_their_checked_state() {
        let out = md("- [x] done\n- [ ] todo\n");
        assert!(out.contains("type=\"checkbox\""), "{out}");
        assert!(
            out.contains("checked"),
            "the done item stays checked: {out}"
        );
    }

    #[test]
    fn math_parse_errors_are_escaped() {
        let mut cache = MathCache::default();
        let html = math_html(
            "\\bad<svg/onload=alert(1)>",
            DisplayMode::Inline,
            &mut cache,
        );
        assert!(!html.contains("<svg"), "{html}");
        assert!(!html.contains("<img"), "{html}");
        assert!(html.contains("class=\"math-err\""), "{html}");
        assert!(html.contains("&lt;"), "{html}");
        let ok = math_html("x^2", DisplayMode::Inline, &mut cache);
        assert!(ok.contains("<math"), "{ok}");
    }

    #[test]
    fn math_render_and_cache() {
        let mut cache = MathCache::default();
        let s1 = math_html("{x", DisplayMode::Inline, &mut cache);
        assert!(s1.contains("math-err"), "{s1}");
        assert!(!s1.contains("<merror"), "{s1}");
        let s2 = math_html("{x", DisplayMode::Block, &mut cache);
        assert_eq!(s1, s2);
        assert_eq!(cache.entries.len(), 1);
        let ok = math_html("x^2", DisplayMode::Block, &mut cache);
        assert!(ok.contains("<span class=\"mw\">"), "{ok}");
        assert_eq!(
            open_ancestors(ok.trim_end()),
            0,
            "the block wrapper must close what it opened: {ok}"
        );
        let inl = math_html("x^2", DisplayMode::Inline, &mut cache);
        assert_eq!(open_ancestors(inl.trim_end()), 0, "{inl}");
    }

    #[test]
    fn raw_markup_never_survives_a_formula() {
        let mut cache = MathCache::default();
        for src in [
            r"\operatorname{</mi></math><img src=x onerror=alert(1)>}",
            r"\mathop{<img src=x onerror=alert(1)>}",
        ] {
            let out = md(&format!("${src}$"));
            assert!(!out.contains("<img"), "{out}");
            assert!(out.contains("math-err"), "{out}");
            assert!(math_html(src, DisplayMode::Inline, &mut cache).contains("math-err"));
        }
    }

    #[test]
    fn an_oversized_formula_falls_back_without_parsing() {
        let mut cache = MathCache::default();
        let huge = "x+".repeat(MATH_SRC_MAX);
        let out = math_html(&huge, DisplayMode::Block, &mut cache);
        assert!(out.contains("math-err"), "{}", &out[..80.min(out.len())]);
        assert!(!out.contains("<span class=\"mw\">"));
        assert!(
            cache.entries.is_empty(),
            "a rejected formula must not be cached"
        );
        let small = "x+1";
        assert!(math_html(small, DisplayMode::Inline, &mut cache).contains("math"));
    }

    #[test]
    fn math_tags_are_balanced_in_a_paragraph() {
        let out = md("$$\\frac{a}{b}$$, where $a>0$");
        assert_eq!(
            open_ancestors(out.trim_end()),
            0,
            "a display formula must not leave an open wrapper: {out}"
        );
        assert!(
            !out.contains("</div>"),
            "the block wrapper is a span now: {out}"
        );
    }

    #[test]
    fn tail_and_ancestors() {
        let mut stack = Vec::new();
        assert_eq!(tail_start("para1\n\npara2", &mut stack), 7);
        assert_eq!(tail_start("abc", &mut stack), 0);
        assert_eq!(open_ancestors("<div><p>"), 2);
        assert_eq!(open_ancestors("<div></div>"), 0);
        assert_eq!(open_ancestors("<hr />"), 0);
    }

    #[test]
    fn short_suffix_after_markup_stays_in_the_same_parse() {
        for text in ["$x^2$ end", "**test** now", "`code` done"] {
            for cut in 1..text.len() {
                assert_eq!(markup_end(text, cut, false), text.len());
            }
        }
        assert_eq!(markup_end("a few more words", 8, false), 8);
        assert_eq!(markup_end("a *long* paragraph continues", 4, false), 4);
    }

    #[test]
    fn markdown_reparse_cost_is_bounded_for_long_tails() {
        assert_eq!(parse_interval(512), 0.0);
        assert_eq!(parse_interval(8193), 30.0);
        assert_eq!(parse_interval(100000), 60.0);
    }

    #[test]
    fn pacing_lands_the_same_reply_and_the_same_final_render_as_an_unpaced_one() {
        let deltas = [
            "First paragraph with an equation $a^2+b^2=c^2$ and text.\n\n",
            "```rust\nfn main() { println!(\"hello\"); }\n```\n\n",
            "$$\\frac{a}{b}$$\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\n",
            "tail without a newline",
        ];
        let whole: String = deltas.concat();
        let mut reply = String::new();
        let mut cursor = 0usize;
        let mut seen = String::new();
        let mut pacer = Pacer::default();
        let mut now = 0.0;
        for d in deltas {
            reply.push_str(d);
            let before = cursor;
            now += 16.0;
            cursor = pacer.advance(&reply, cursor, now);
            seen.push_str(&reply[before..cursor]);
            assert!(reply.is_char_boundary(cursor));
            assert!(cursor > before);
        }
        while cursor < reply.len() {
            let before = cursor;
            now += 16.0;
            cursor = pacer.advance(&reply, cursor, now);
            assert!(cursor > before, "a tick with a backlog advances");
            seen.push_str(&reply[before..cursor]);
        }
        assert_eq!(seen, whole, "every byte is revealed exactly once");
        assert_eq!(reply, whole, "the paced reply is byte-identical");
        assert_eq!(cursor, whole.len(), "the drain ends where finish lands");

        let final_html = md(&reply);
        assert_eq!(final_html, md(&whole), "the final DOM is the unpaced one");
        assert!(final_html.contains("<math"), "{final_html}");
        assert!(final_html.contains("<pre"), "{final_html}");
        assert_eq!(open_ancestors(final_html.trim_end()), 0, "{final_html}");
    }
}
