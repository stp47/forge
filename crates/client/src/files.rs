use super::*;
use forge_protocol::ProjectFiles;
use std::fmt::Write;

#[derive(Default)]
pub(super) struct Browser {
    pub active: bool,
    path: String,
    hidden: bool,
    next: Option<String>,
    partial: bool,
    pending: Option<AbortController>,
}

impl Browser {
    fn cancel(&mut self) {
        if let Some(ctrl) = self.pending.take() {
            ctrl.abort();
        }
    }
}

fn node(a: &App, id: &str) -> Element {
    a.doc.get_element_by_id(id).unwrap()
}

fn options(a: &App, open: bool) {
    show(&node(a, "zip-options"), open);
    node(a, "files-zip")
        .set_attribute("aria-expanded", if open { "true" } else { "false" })
        .ok();
}

pub(super) fn dismiss_options(a: &App) -> bool {
    if node(a, "zip-options").has_attribute("hidden") {
        return false;
    }
    options(a, false);
    focus(&node(a, "files-zip"));
    true
}

pub(super) fn clear(a: &App) {
    *a.files.borrow_mut() = Browser::default();
    for id in ["files-list", "files-path", "files-status"] {
        node(a, id).set_text_content(None);
    }
    for id in ["zip-source", "zip-full"] {
        node(a, id).remove_attribute("href").ok();
    }
}

pub(super) fn close(a: &App) {
    let mut state = a.files.borrow_mut();
    state.cancel();
    state.active = false;
    state.next = None;
    let list = node(a, "files-list");
    if let Some(first) = list.first_element_child() {
        spawn_local(async move {
            sleep_ms(260).await;
            if list.first_element_child().as_ref() == Some(&first) {
                list.set_text_content(None);
            }
        });
    }
}

pub(super) fn start(a: &App) {
    a.files.borrow_mut().active = true;
    load(a, false);
}

fn encode_into(s: &str, out: &mut String) {
    const HEX: &[u8] = b"0123456789ABCDEF";
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(b));
        } else {
            out.push('%');
            out.push(char::from(HEX[usize::from(b >> 4)]));
            out.push(char::from(HEX[usize::from(b & 15)]));
        }
    }
}

fn encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    encode_into(s, &mut out);
    out
}

fn size(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = "B";
    for next in ["KiB", "MiB", "GiB", "TiB", "PiB", "EiB"] {
        value /= 1024.0;
        unit = next;
        if value < 1024.0 {
            break;
        }
    }
    if value >= 10.0 {
        format!("{value:.0} {unit}")
    } else {
        format!("{value:.1} {unit}")
    }
}

fn icon(out: &mut String, path: &str) {
    let _ = write!(
        out,
        r#"<svg viewBox="0 0 24 24" aria-hidden="true"><path d="{path}"/></svg>"#
    );
}

fn rows(project: &str, path: &str, page: &ProjectFiles) -> String {
    let mut html = String::with_capacity(page.entries.len() * 360);
    let prefix = if path.is_empty() {
        String::new()
    } else {
        format!("{}%2F", encode(path))
    };
    for batch in page.entries.chunks(16) {
        let grouped = batch.len() == 16;
        if grouped {
            html.push_str(r#"<div class="file-group">"#);
        }
        for entry in batch {
            if entry.size.is_some() {
                let _ = write!(
                    html,
                    r#"<a class="row" href="/api/projects/{project}/download?path={prefix}"#
                );
                encode_into(&entry.name, &mut html);
                html.push_str(r#"" download target="_blank" rel="noopener">"#);
                icon(
                    &mut html,
                    "M14 3H6Q4 3 4 5V19Q4 21 6 21H18Q20 21 20 19V9L14 3V9H20",
                );
            } else {
                html.push_str(r#"<button type="button" class="row" data-dir=""#);
                render::esc_attr(&entry.name, &mut html);
                html.push_str(r#"">"#);
                icon(
                    &mut html,
                    "M3 7Q3 5 5 5H10L12 7H19Q21 7 21 9V17Q21 19 19 19H5Q3 19 3 17Z",
                );
            }
            html.push_str(r#"<bdi class="row-name">"#);
            render::esc_attr(&entry.name, &mut html);
            html.push_str("</bdi>");
            if let Some(bytes) = entry.size {
                let _ = write!(html, r#"<span class="row-meta">{}</span>"#, size(bytes));
                icon(&mut html, "M12 3V15M7 10L12 15L17 10M4 16V20H20V16");
                html.push_str("</a>");
            } else {
                html.push_str("</button>");
            }
        }
        if grouped {
            html.push_str("</div>");
        }
    }
    html
}

fn location(a: &App, project: &str, state: &Browser) {
    let path = &state.path;
    let mut html = String::new();
    if let Some((parent, current)) = path.rsplit_once('/') {
        render::esc_attr(project, &mut html);
        html.push_str(" / ");
        render::esc_attr(parent, &mut html);
        html.push_str(" / <b>");
        render::esc_attr(current, &mut html);
    } else {
        if !path.is_empty() {
            render::esc_attr(project, &mut html);
            html.push_str(" / ");
        }
        html.push_str("<b>");
        render::esc_attr(if path.is_empty() { project } else { path }, &mut html);
    }
    html.push_str("</b>");
    let label = node(a, "files-path");
    label.set_inner_html(&html);
    show(&node(a, "files-up"), !path.is_empty());
    node(a, "files-hidden")
        .set_attribute("aria-pressed", if state.hidden { "true" } else { "false" })
        .ok();
    for mode in ["source", "full"] {
        let link = node(a, &format!("zip-{mode}"));
        let url = format!(
            "/api/projects/{project}/download?path={}&zip={mode}",
            encode(path)
        );
        link.set_attribute("href", &url).ok();
    }
}

fn load(a: &App, append: bool) {
    let Some(session) = &a.current else { return };
    let project = encode(&session.project);
    let mut state = a.files.borrow_mut();
    state.cancel();
    options(a, false);
    if !append {
        state.partial = false;
        state.next = None;
        location(a, &session.project, &state);
        node(a, "files-scroll").set_scroll_top(0);
        node(a, "files-list").set_text_content(None);
        node(a, "files-zip").set_attribute("disabled", "").ok();
    }
    show(&node(a, "files-more"), false);
    let status = node(a, "files-status");
    status.set_text_content(Some(locale::loading()));
    let Ok(timer) = abort_after(15_000) else {
        status.set_text_content(Some(locale::folder_failed()));
        return;
    };
    state.pending = Some(timer.ctrl.clone());
    let mut url = format!(
        "/api/projects/{project}/files?path={}&hidden={}",
        encode(&state.path),
        state.hidden
    );
    if let Some(after) = &state.next {
        let _ = write!(url, "&after={}", encode(after));
    }
    let app = app_rc();
    spawn_local(async move {
        let result = match fetch("GET", &url, None, &timer.ctrl).await {
            Ok(resp) if resp.status() == 401 => {
                if app.borrow().files.borrow().pending.as_ref() == Some(&timer.ctrl) {
                    show_login(&app);
                }
                return;
            }
            Ok(resp) if resp.ok() => json::<ProjectFiles>(resp).await.ok(),
            _ => None,
        };
        let a = app.borrow();
        let mut state = a.files.borrow_mut();
        if state.pending.as_ref() != Some(&timer.ctrl) {
            return;
        }
        state.pending = None;
        let Some(page) = result else {
            status.set_text_content(Some(locale::folder_failed()));
            show(&node(&a, "files-more"), append);
            return;
        };
        if !append {
            node(&a, "files-path").set_scroll_left(i32::MAX);
        }
        show(&node(&a, "zip-source"), page.source_available);
        let list = node(&a, "files-list");
        let html = rows(&project, &state.path, &page);
        if list.insert_adjacent_html("beforeend", &html).is_err() {
            show(&node(&a, "files-more"), append);
            status.set_text_content(Some(locale::folder_failed()));
            return;
        }
        state.next = page.next;
        state.partial |= page.partial;
        show(&node(&a, "files-more"), state.next.is_some());
        node(&a, "files-zip").remove_attribute("disabled").ok();
        status.set_text_content(if state.partial {
            Some(locale::folder_partial())
        } else if list.first_element_child().is_none() {
            Some(locale::folder_empty())
        } else {
            None
        });
    });
}

fn click(app: &Rc<RefCell<App>>, event: web_sys::Event) {
    let Some(target) = event
        .target()
        .and_then(|n| n.dyn_into::<Element>().ok())
        .and_then(|e| e.closest("button").ok().flatten())
    else {
        return;
    };
    let a = app.borrow();
    let mut state = a.files.borrow_mut();
    if !state.active {
        event.prevent_default();
        return;
    }
    let id = target.id();
    let mut append = false;
    match id.as_str() {
        "files-close" => {
            drop(state);
            change_drawer(&a, false, false);
            return;
        }
        "files-up" => {
            state.path = state
                .path
                .rsplit_once('/')
                .map_or_else(String::new, |(p, _)| p.to_owned());
        }
        "files-refresh" => {}
        "files-hidden" => state.hidden = !state.hidden,
        "files-more" => append = true,
        "files-zip" => {
            options(&a, node(&a, "zip-options").has_attribute("hidden"));
            return;
        }
        _ => {
            let Some(name) = target.get_attribute("data-dir") else {
                return;
            };
            if !state.path.is_empty() {
                state.path.push('/');
            }
            state.path.push_str(&name);
        }
    }
    drop(state);
    load(&a, append);
}

pub(super) fn install(app: &Rc<RefCell<App>>) -> Result<(), JsValue> {
    let a = app.borrow();
    let arm = Cell::new(0.0);
    let open = Closure::<dyn FnMut()>::new(move || {
        if armed(&arm, js_sys::Date::now(), DOUBLE_TAP_MS) {
            let app = app_rc();
            let a = app.borrow();
            if a.current.is_some() {
                change_drawer(&a, true, true);
            }
        }
    });
    node(&a, "files-btn")
        .add_event_listener_with_callback("click", open.as_ref().unchecked_ref())?;
    open.forget();
    let cb = Closure::<dyn FnMut(web_sys::Event)>::new(move |ev| click(&app_rc(), ev));
    node(&a, "files-panel")
        .add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
    cb.forget();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use forge_protocol::ProjectEntry;

    #[test]
    fn names_stay_literal_and_urls_round_trip() {
        let name = r#"a "Ω" & <tag> %2F+#"#;
        let page = ProjectFiles {
            entries: vec![
                ProjectEntry {
                    name: name.into(),
                    size: None,
                },
                ProjectEntry {
                    name: name.into(),
                    size: Some(0),
                },
            ],
            next: None,
            partial: false,
            source_available: true,
        };
        let html = rows("demo", "a/b", &page);
        assert!(html.contains(r#"data-dir="a &quot;Ω&quot; &amp; &lt;tag&gt; %2F+#""#));
        assert!(html.contains("path=a%2Fb%2Fa%20%22%CE%A9%22%20%26%20%3Ctag%3E%20%252F%2B%23"));
        assert!(!html.contains("<tag>"));
        assert!(html.contains(">0 B<"));
    }
}
