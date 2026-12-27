use super::*;
use web_sys::PageTransitionEvent;

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_name = forgeBroadcastLogout)]
    fn broadcast_logout();
}

#[wasm_bindgen]
pub fn on_logout() {
    show_login(&app_rc());
}

pub(super) fn install() -> Result<(), JsValue> {
    let cb = Closure::<dyn FnMut(PageTransitionEvent)>::new(|event: PageTransitionEvent| {
        if event.persisted() {
            resume(&app_rc());
        }
    });
    win().add_event_listener_with_callback("pageshow", cb.as_ref().unchecked_ref())?;
    cb.forget();
    Ok(())
}

pub(super) fn logged_out(app: &Rc<RefCell<App>>) {
    show_login(app);
    broadcast_logout();
}

pub(super) fn resume(app: &Rc<RefCell<App>>) {
    let (active, epoch) = {
        let a = app.borrow();
        if a.app_root.has_attribute("hidden") || a.doc.hidden() {
            return;
        }
        (a.current.is_some(), a.auth_epoch)
    };
    if active {
        reconnect_now(app, None);
        return;
    }
    let app = app.clone();
    spawn_local(async move {
        if let Ok(timer) = abort_after(4000)
            && let Ok(resp) = fetch("HEAD", "/api/auth", None, &timer.ctrl).await
            && resp.status() == 401
            && app.borrow().auth_epoch == epoch
        {
            show_login(&app);
        }
    });
}
