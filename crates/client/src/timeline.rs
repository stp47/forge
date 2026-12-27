use super::{App, DOUBLE_TAP_MS, armed, show, win};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use wasm_bindgen::prelude::*;
use web_sys::{Element, ResizeObserver};

#[derive(Clone)]
pub(super) struct Timeline {
    pub view: Element,
    jump: Element,
    moved: Rc<Cell<bool>>,
}

impl Timeline {
    pub fn new(view: Element, jump: Element) -> Self {
        Self {
            view,
            jump,
            moved: Rc::new(Cell::new(true)),
        }
    }

    fn bottom(&self) -> i32 {
        (self.view.scroll_height() - self.view.client_height()).max(0)
    }

    pub fn take_movement(&self) -> bool {
        self.moved.replace(false)
    }

    fn update_jump(&self) {
        let near_end = self.bottom() - self.view.scroll_top().max(0) <= 3;
        if self.jump.has_attribute("hidden") != near_end {
            show(&self.jump, !near_end);
        }
    }

    pub fn jump_to_end(&self) {
        self.moved.set(true);
        self.view.set_scroll_top(self.bottom());
        show(&self.jump, false);
    }

    pub fn restore(&self, top: i32) {
        self.moved.set(true);
        self.view.set_scroll_top(top.max(0));
        self.update_jump();
    }

    pub fn restore_anchor(&self, anchor: &Element, previous_y: f64) {
        self.moved.set(true);
        let delta = anchor.get_bounding_client_rect().top() - previous_y;
        self.view.scroll_by_with_x_and_y(0.0, delta);
        self.update_jump();
    }
}

pub(super) fn install(app: &Rc<RefCell<App>>) -> Result<(), JsValue> {
    let a = app.borrow();
    let timeline = &a.timeline;
    let port = timeline.clone();
    let scroll = Closure::<dyn FnMut()>::new(move || {
        port.moved.set(true);
        port.update_jump();
    });
    timeline
        .view
        .add_event_listener_with_callback("scroll", scroll.as_ref().unchecked_ref())?;
    scroll.forget();

    let port = timeline.clone();
    let arm = Cell::new(0.0);
    let jump = Closure::<dyn FnMut()>::new(move || {
        if armed(&arm, js_sys::Date::now(), DOUBLE_TAP_MS) {
            port.jump_to_end();
        }
    });
    timeline
        .jump
        .add_event_listener_with_callback("click", jump.as_ref().unchecked_ref())?;
    jump.forget();

    let composer = a
        .doc
        .get_element_by_id("input-wrap")
        .ok_or("missing composer")?;
    let conversation = timeline
        .view
        .parent_element()
        .ok_or("missing conversation")?
        .dyn_into::<web_sys::HtmlElement>()?;
    let bar = composer.clone();
    let height = Cell::new(-1);
    let port = timeline.clone();
    let resize = Closure::<dyn FnMut()>::new(move || {
        let next = bar.client_height();
        if height.replace(next) != next {
            let _ = conversation
                .style()
                .set_property("--composer-height", &format!("{next}px"));
        }
        port.update_jump();
    });
    let observer = ResizeObserver::new(resize.as_ref().unchecked_ref())?;
    observer.observe(&composer);
    observer.observe(&timeline.view);
    observer.observe(&a.messages);
    resize.forget();

    if let Some(viewport) = win().visual_viewport()
        && let Some(root) = a
            .doc
            .document_element()
            .and_then(|e| e.dyn_into::<web_sys::HtmlElement>().ok())
    {
        let shell = a.app_root.clone().dyn_into::<web_sys::HtmlElement>()?;
        let current = viewport.clone();
        let background = Cell::new((0, 0));
        let fit = move || {
            let width = current.width().round() as i32;
            let height = current.height().round() as i32;
            if (current.scale() - 1.0).abs() >= 0.01 || height <= 0 || width <= 0 {
                return;
            }
            let px = format!("{height}px");
            let _ = root.style().set_property("--visual-height", &px);
            let (last_width, last_height) = background.get();
            if width != last_width || height >= last_height || !shell.has_attribute("inert") {
                background.set((width, height));
                let _ = shell.style().set_property("--background-height", &px);
            }
        };
        fit();
        let cb = Closure::<dyn FnMut()>::new(fit);
        viewport.add_event_listener_with_callback("resize", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }
    Ok(())
}
