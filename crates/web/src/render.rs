use serde_json::Value;
const MAX_HTML_DEPTH: usize = 256;
const MAX_PRETTY_JSON: usize = 64 * 1024;
const MAX_HTML_BYTES: usize = 128 * 1024;
const MAX_HTML_STACK: usize = 64 * 1024 * 1024;

static CONVERSIONS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

pub(crate) async fn convert(body: String, content_type: String) -> Result<(String, bool), String> {
    let base = content_type.split(';').next().unwrap_or("").trim();
    if !matches!(base, "text/html" | "application/xhtml+xml") {
        return Ok(render_body_checked(&body, &content_type));
    }
    let slot = CONVERSIONS.acquire().await.map_err(|_| "renderer closed")?;
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("forge-html".into())
        .stack_size(MAX_HTML_STACK)
        .spawn(move || {
            let _slot = slot;
            if !tx.is_closed() {
                let _ = tx.send(render_body_checked(&body, &content_type));
            }
        })
        .map_err(|e| format!("cannot start HTML renderer: {e}"))?;
    rx.await.map_err(|_| "HTML renderer stopped".into())
}

fn extract_title(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let Some(start) = lower.find("<title") else {
        return String::new();
    };
    let Some(open) = lower[start..].find('>') else {
        return String::new();
    };
    let from = start + open + 1;
    let Some(end) = lower[from..].find("</title>") else {
        return String::new();
    };
    let raw = &html[from..from + end];
    let decoded = html_escape(raw);
    decoded.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn html_escape(text: &str) -> String {
    text.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ")
}

#[cfg(test)]
fn render_body(body: &str, content_type: &str) -> String {
    render_body_checked(body, content_type).0
}

fn render_body_checked(body: &str, content_type: &str) -> (String, bool) {
    let base = content_type.split(';').next().unwrap_or("").trim();
    if base.contains("json") {
        if body.len() > MAX_PRETTY_JSON {
            return (body.to_owned(), false);
        }
        return match serde_json::from_str::<Value>(body) {
            Ok(value) => (
                serde_json::to_string_pretty(&value).unwrap_or_else(|_| body.to_owned()),
                false,
            ),
            Err(_) => (body.to_owned(), false),
        };
    }
    if !matches!(base, "text/html" | "application/xhtml+xml") {
        return (body.to_owned(), false);
    }
    let clipped = body.len() > MAX_HTML_BYTES;
    let body = clip_html(body);
    if html_depth(body) > MAX_HTML_DEPTH {
        return (body.to_owned(), clipped);
    }
    match htmd::convert(body) {
        Ok(markdown) => {
            let mut text = collapse_blank_lines(&markdown);
            let title = extract_title(body);
            if !title.is_empty() && !text.trim_start_matches(['#', ' ']).starts_with(&title) {
                text.insert_str(0, &format!("# {}\n\n", crate::clip_chars(&title, 512)));
            }
            (text, clipped)
        }
        Err(_) => (body.to_owned(), clipped),
    }
}
fn clip_html(body: &str) -> &str {
    if body.len() <= MAX_HTML_BYTES {
        return body;
    }
    let mut end = MAX_HTML_BYTES;
    while end > 0 && !body.is_char_boundary(end) {
        end -= 1;
    }
    &body[..end]
}

fn html_depth(body: &str) -> usize {
    const VOID: [&str; 14] = [
        "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param",
        "source", "track", "wbr",
    ];
    const IMPLIED: [&str; 12] = [
        "p", "li", "td", "th", "tr", "dt", "dd", "option", "thead", "tbody", "tfoot", "caption",
    ];
    const RAW: [&str; 4] = ["script", "style", "textarea", "title"];
    const SHAPES: [&str; 12] = [
        "path", "rect", "circle", "ellipse", "line", "polyline", "polygon", "stop", "use", "image",
        "animate", "pattern",
    ];
    let lower = body.to_ascii_lowercase();
    let mut stack: Vec<&str> = Vec::new();
    let mut max = 0usize;
    let mut rest = lower.as_str();
    while let Some(start) = rest.find('<') {
        rest = &rest[start + 1..];
        if !rest.starts_with(|c: char| c.is_ascii_alphabetic() || c == '/' || c == '!' || c == '?')
        {
            continue;
        }
        let Some(end) = rest.find('>') else {
            break;
        };
        let raw_tag = &rest[..end];
        rest = &rest[end + 1..];
        let raw_tag = raw_tag.trim_start();
        if raw_tag.starts_with('!') || raw_tag.starts_with('?') {
            continue;
        }
        let closing = raw_tag.starts_with('/');
        let name: &str = raw_tag
            .trim_start_matches('/')
            .split(|c: char| !c.is_ascii_alphanumeric())
            .next()
            .unwrap_or("");
        if name.is_empty() {
            continue;
        }
        if closing {
            if let Some(position) = stack.iter().rposition(|open| *open == name) {
                stack.truncate(position);
            }
            continue;
        }
        if RAW.contains(&name) {
            let close = format!("</{name}");
            if let Some(position) = rest.find(&close) {
                rest = &rest[position + close.len()..];
                if let Some(end) = rest.find('>') {
                    rest = &rest[end + 1..];
                } else {
                    rest = "";
                }
            } else {
                rest = "";
            }
            continue;
        }
        if VOID.contains(&name) || IMPLIED.contains(&name) || SHAPES.contains(&name) {
            continue;
        }
        stack.push(name);
        max = max.max(stack.len());
        if max > MAX_HTML_DEPTH {
            return max;
        }
    }
    max
}

fn collapse_blank_lines(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut blank = 0;
    for line in text.lines() {
        if line.trim().is_empty() {
            blank += 1;
            if blank > 1 {
                continue;
            }
            out.push('\n');
        } else {
            blank = 0;
            out.push_str(line.trim_end());
            out.push('\n');
        }
    }
    out.trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_stray_angle_bracket_does_not_swallow_the_next_tag() {
        assert_eq!(html_depth("a < b <div><div>"), 2);
        assert_eq!(html_depth("1 < 2 and 3 < 4"), 0);
    }

    #[test]
    fn a_large_json_body_is_not_pretty_printed() {
        let body = format!("{{\"a\":[{}]}}", "0,".repeat(50_000));
        let out = render_body(&body, "application/json");
        assert!(out.len() < body.len() * 2, "{}", out.len());
    }

    #[test]
    fn html_depth_ignores_bogus_closers_and_self_closing_shapes() {
        assert_eq!(html_depth("<div></p><div></p><div></p>"), 3);
        assert!(html_depth(&"<div></p>".repeat(1_000)) > MAX_HTML_DEPTH);
        assert_eq!(
            html_depth("<svg><rect/><rect/><rect/></svg>"),
            1,
            "known svg shapes must not stack"
        );
        assert_eq!(html_depth("<script>var x = '</div>';</script><div>"), 1);
        assert_eq!(html_depth("<style>a{}</style><div><span>"), 2);
    }

    #[test]
    fn html_depth_stops_at_the_cap_not_at_the_walker() {
        let deep = "<div>".repeat(10_000);
        assert!(html_depth(&deep) > MAX_HTML_DEPTH);
        assert!(html_depth("<p>a<p>b<p>c") <= 1);
        assert_eq!(html_depth("<div><span>x</span></div>"), 2);
        assert_eq!(html_depth("plain text"), 0);
        assert_eq!(html_depth("<br><img src=x><hr/>"), 0);
        assert_eq!(html_depth("<!-- <div> -->"), 0);
    }

    #[test]
    fn html_becomes_markdown_with_a_title() {
        let html = "<html><head><title> Hi &amp; bye </title></head><body><h1>T</h1><p>x</p></body></html>";
        assert_eq!(extract_title(html), "Hi & bye");
        let md = render_body(html, "text/html; charset=utf-8");
        assert!(md.contains("x"), "{md}");
    }

    #[test]
    fn plain_text_is_passed_through() {
        assert_eq!(render_body("a\nb", "text/plain"), "a\nb");
        assert!(render_body("{\"a\":1}", "application/json").contains("\"a\": 1"));
    }
}
