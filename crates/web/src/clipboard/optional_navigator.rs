// SPDX-License-Identifier: AGPL-3.0-only

use js_sys::Promise;
use wasm_bindgen::prelude::wasm_bindgen;
use wasm_bindgen::{JsCast, JsValue};
use web_sys::{Clipboard, Window};

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_name = Navigator)]
    pub(super) type NavigatorOptionalApis;

    #[wasm_bindgen(method, getter)]
    pub(super) fn clipboard(this: &NavigatorOptionalApis) -> Option<Clipboard>;

    #[wasm_bindgen(method, getter, js_name = userActivation)]
    pub(super) fn user_activation(this: &NavigatorOptionalApis) -> Option<UserActivation>;

    pub(super) type UserActivation;

    #[wasm_bindgen(method, getter, js_name = isActive)]
    pub(super) fn is_active(this: &UserActivation) -> bool;

    #[wasm_bindgen(js_name = Clipboard)]
    type ClipboardOptionalApis;

    #[wasm_bindgen(method, catch, js_class = "Clipboard", js_name = readText)]
    fn read_text(this: &ClipboardOptionalApis) -> Result<Promise, JsValue>;
}

pub(super) fn async_clipboard(window: &Window) -> Option<Clipboard> {
    window
        .navigator()
        .dyn_into::<NavigatorOptionalApis>()
        .ok()?
        .clipboard()
}

pub(super) fn try_read_text(clipboard: &Clipboard) -> Result<Promise, JsValue> {
    clipboard
        .unchecked_ref::<ClipboardOptionalApis>()
        .read_text()
}
