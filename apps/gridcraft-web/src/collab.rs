//! A probe of the byte path real-time co-editing needs between a host page and GridCraft, until
//! the engine binding replaces it. A page that hosts GridCraft dispatches `gridcraft:collab-probe`
//! on the canvas with `detail.bytes`, a Loro update as a `Uint8Array`. GridCraft imports it into a
//! Loro document, appends its own text to the `t` text, and answers with `gridcraft:collab-local`
//! on the canvas, its edit as one Loro update in `detail.bytes`. The answer is dispatched before
//! the page's `dispatchEvent` returns.

use craft_web_host::web::copy_bytes;
use gridcraft_collab::loro::{ExportMode, LoroDoc};
use wasm_bindgen::JsCast as _;
use wasm_bindgen::JsValue;
use wasm_bindgen::closure::Closure;

const PROBE: &str = "gridcraft:collab-probe";
const LOCAL: &str = "gridcraft:collab-local";

/// The largest update taken from the page, refused before it is copied.
const MAX_UPDATE_BYTES: usize = 64 << 20;

/// Answer the page's probes on `canvas` for the life of the page.
pub fn listen(canvas: &web_sys::HtmlCanvasElement) {
    let target: web_sys::EventTarget = canvas.clone().into();
    let reply_to = target.clone();
    let on_probe = Closure::<dyn Fn(web_sys::CustomEvent)>::new(move |event: web_sys::CustomEvent| {
        if let Err(e) = answer(&reply_to, &event.detail()) {
            log::warn!("{PROBE}: {e}");
        }
    });
    if target.add_event_listener_with_callback(PROBE, on_probe.as_ref().unchecked_ref()).is_ok() {
        on_probe.forget();
    }
}

fn answer(target: &web_sys::EventTarget, detail: &JsValue) -> Result<(), String> {
    let js = |e: JsValue| format!("{e:?}");
    let bytes = js_sys::Reflect::get(detail, &JsValue::from_str("bytes")).map_err(js)?;
    let bytes = bytes.dyn_into::<js_sys::Uint8Array>().map_err(|_| "detail.bytes is not a Uint8Array".to_string())?;
    let bytes = copy_bytes(&bytes, MAX_UPDATE_BYTES).map_err(|e| format!("{e:?}"))?;

    let doc = LoroDoc::new();
    doc.import(&bytes).map_err(|e| e.to_string())?;
    let before = doc.oplog_vv();
    let text = doc.get_text("t");
    text.insert_utf8(text.len_utf8(), " + gridcraft").map_err(|e| e.to_string())?;
    doc.commit();
    let update = doc.export(ExportMode::updates(&before)).map_err(|e| e.to_string())?;

    let reply = js_sys::Object::new();
    js_sys::Reflect::set(&reply, &JsValue::from_str("bytes"), &js_sys::Uint8Array::from(update.as_slice())).map_err(js)?;
    let init = web_sys::CustomEventInit::new();
    init.set_detail(&reply);
    let event = web_sys::CustomEvent::new_with_event_init_dict(LOCAL, &init).map_err(js)?;
    target.dispatch_event(&event).map(|_| ()).map_err(js)
}
