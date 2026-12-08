// SPDX-License-Identifier: AGPL-3.0-only

use std::cell::RefCell;
use std::rc::{Rc, Weak};

use wasm_bindgen::closure::Closure;
use wasm_bindgen::{JsCast, JsValue};
use web_sys::Window;

pub struct BrowserTimer {
    window: Window,
    callback: Closure<dyn FnMut()>,
    pending_id: Option<i32>,
}

impl BrowserTimer {
    pub fn new<T: 'static>(
        window: &Window,
        owner: &Weak<RefCell<T>>,
        slot: fn(&mut T) -> Option<&mut Self>,
        on_fire: impl Fn(&Rc<RefCell<T>>) + 'static,
    ) -> Self {
        let owner = owner.clone();
        let callback = Closure::<dyn FnMut()>::new(move || {
            let Some(owner) = owner.upgrade() else {
                return;
            };
            let fired = slot(&mut owner.borrow_mut())
                .and_then(|timer| timer.pending_id.take())
                .is_some();
            if fired {
                on_fire(&owner);
            }
        });
        Self {
            window: window.clone(),
            callback,
            pending_id: None,
        }
    }

    pub const fn is_pending(&self) -> bool {
        self.pending_id.is_some()
    }

    pub const fn window(&self) -> &Window {
        &self.window
    }

    pub fn arm(&mut self, delay_ms: i32) -> Result<(), JsValue> {
        self.cancel();
        let id = self
            .window
            .set_timeout_with_callback_and_timeout_and_arguments_0(
                self.callback.as_ref().unchecked_ref(),
                delay_ms,
            )?;
        self.pending_id = Some(id);
        Ok(())
    }

    pub fn cancel(&mut self) {
        if let Some(id) = self.pending_id.take() {
            self.window.clear_timeout_with_handle(id);
        }
    }
}

impl Drop for BrowserTimer {
    fn drop(&mut self) {
        self.cancel();
    }
}
