//! Real-time co-editing: GridCraft's engine binding (collab `spec/protocol.md` section 9) for a
//! hosting page that runs the collab SDK. The page implements the SDK's binding by dispatching
//! these `CustomEvent`s on the canvas, and GridCraft answers in the same `detail` object before
//! `dispatchEvent` returns (`detail.error` holds why a request failed). Bytes are `Uint8Array`s.
//!
//! | Event (page to GridCraft) | `detail` in | `detail` out |
//! | --- | --- | --- |
//! | `gridcraft:collab-schema` | | `schema`, the CRDT schema |
//! | `gridcraft:collab-version` | | `bytes`, the document's version vector (empty before any) |
//! | `gridcraft:collab-seed` | | starts the room from the open workbook (one page per room) |
//! | `gridcraft:collab-load` | `bytes`, `title`? | a `joined` payload; the first opens the room's workbook |
//! | `gridcraft:collab-import` | `bytes` | a remote update (opens the room's workbook the first time too) |
//! | `gridcraft:collab-take` | | `bytes`, this page's changes not taken yet, or `null` |
//! | `gridcraft:collab-presence` | | `bytes`, where this person is |
//! | `gridcraft:collab-peer` | `peer`, `name`, `color`, `bytes` | another person's presence; empty `bytes` clears it |
//! | `gridcraft:collab-read-only` | `on` | read permission, a schema mismatch or a closed room |
//! | `gridcraft:collab-media-take` | | `items`, `{sha256, bytes}` for each picture to upload |
//! | `gridcraft:collab-media-missing` | | `hashes`, the pictures the workbook shows without their bytes |
//! | `gridcraft:collab-media-put` | `sha256`, `bytes` | a picture's bytes, refused when they don't hash to `sha256` |
//!
//! Pictures never travel in the document, only their SHA-256 (the binding's `attachMedia`: the
//! page uploads and downloads them through the room's media API).
//!
//! GridCraft dispatches `gridcraft:collab-local` when `take` would return something,
//! `gridcraft:collab-media` when there are pictures to upload or to download,
//! `gridcraft:collab-presence-change` when this person moved, and `gridcraft:collab-stopped`
//! (`detail.reason`) when the room could not be started or opened, or co-editing stopped (an
//! update it could not take, or another schema). Seeding, opening and
//! applying run at GridCraft's next frame; the bytes calls read the document directly. Other
//! people's active cells are drawn in their colour with their name. A cell being edited moves
//! with the rows and columns others insert or delete before it, as the selection does.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use craft_web_host::web::copy_bytes;
use gridcraft_engine::collab::{Link, Presence, SCHEMA};
use gridcraft_ui_egui::{PeerCursor, SheetApp};
use wasm_bindgen::JsCast as _;
use wasm_bindgen::JsValue;
use wasm_bindgen::closure::Closure;

/// The largest update or snapshot taken from the page, refused before it is copied.
const MAX_BYTES: usize = 512 << 20;

const MAX_PRESENCE_BYTES: usize = 4096;

const ROOM_TITLE: &str = "Shared workbook";

type Handler = fn(&mut State, &JsValue) -> Result<(), String>;

const REQUESTS: [(&str, Handler); 12] = [
    ("gridcraft:collab-schema", schema),
    ("gridcraft:collab-version", version),
    ("gridcraft:collab-seed", seed),
    ("gridcraft:collab-load", import),
    ("gridcraft:collab-import", import),
    ("gridcraft:collab-take", take),
    ("gridcraft:collab-presence", presence),
    ("gridcraft:collab-peer", peer),
    ("gridcraft:collab-read-only", read_only),
    ("gridcraft:collab-media-take", media_take),
    ("gridcraft:collab-media-missing", media_missing),
    ("gridcraft:collab-media-put", media_put),
];

const LOCAL: &str = "gridcraft:collab-local";
const PRESENCE_CHANGE: &str = "gridcraft:collab-presence-change";
const STOPPED: &str = "gridcraft:collab-stopped";
const MEDIA: &str = "gridcraft:collab-media";

/// The largest picture taken from the page, refused before it is copied.
const MAX_MEDIA_BYTES: usize = 64 << 20;

#[derive(Default)]
struct State {
    link: Option<Link>,
    open: Option<Open>,
    doc: Option<u64>,
    read_only: bool,
    read_only_shown: Option<bool>,
    presence: Vec<u8>,
    peers: BTreeMap<u64, Peer>,
    told_local: bool,
    told_stopped: bool,
    /// Pictures' bytes taken from the document's link for the page to upload.
    uploads: Vec<(String, std::sync::Arc<Vec<u8>>)>,
    /// The pictures without bytes the page was last told of.
    missing: Vec<String>,
}

enum Open {
    Seed,
    Join(String),
}

struct Peer {
    name: String,
    color: Option<egui::Color32>,
    at: Presence,
}

/// The page's room, as GridCraft takes part in it.
pub struct Room {
    state: Rc<RefCell<State>>,
    target: web_sys::EventTarget,
}

impl Room {
    /// Answers the page's binding calls on `canvas` for the life of the page.
    pub fn listen(canvas: &web_sys::HtmlCanvasElement, ctx: &egui::Context) -> Room {
        let state = Rc::new(RefCell::new(State::default()));
        let target: web_sys::EventTarget = canvas.clone().into();
        for (name, handler) in REQUESTS {
            let state = state.clone();
            let ctx = ctx.clone();
            let on = Closure::<dyn Fn(web_sys::CustomEvent)>::new(move |event: web_sys::CustomEvent| {
                let detail = event.detail();
                let answer = match state.try_borrow_mut() {
                    Ok(mut s) => handler(&mut s, &detail),
                    Err(_) => Err("GridCraft is busy; try again".to_string()),
                };
                match answer {
                    Ok(()) => ctx.request_repaint(),
                    Err(e) => {
                        log::warn!("{name}: {e}");
                        let _ = put(&detail, "error", &JsValue::from_str(&e));
                    }
                }
            });
            if target.add_event_listener_with_callback(name, on.as_ref().unchecked_ref()).is_ok() {
                on.forget();
            }
        }
        Room { state, target }
    }

    /// Opens what the page asked for, takes in what arrived, and tells the page what changed.
    /// Runs every frame, after the app's own: a command flushes its edit into the document as it
    /// runs, so the page hears of it in the same frame.
    pub fn frame(&self, app: &mut SheetApp) {
        let tell = match self.state.try_borrow_mut() {
            Ok(mut s) => s.frame(app),
            Err(_) => return,
        };
        for (name, detail) in tell {
            if let Err(e) = dispatch(&self.target, name, &detail) {
                log::warn!("{name}: {e}");
            }
        }
    }
}

impl State {
    fn frame(&mut self, app: &mut SheetApp) -> Vec<(&'static str, JsValue)> {
        let mut tell = Vec::new();
        if let (Some(open), Some(link)) = (self.open.take(), self.link.clone()) {
            let session = &mut app.session;
            let opened = match open {
                Open::Seed => session.collab_seed(link).map(|_| session.doc().map(|d| d.uid).ok()),
                Open::Join(title) => session.collab_join(link, &title).map(|i| session.documents().get(i).map(|d| d.uid)),
            };
            match opened {
                Ok(doc) => self.doc = doc,
                Err(e) => tell.push((STOPPED, reason(&e.to_string()))),
            }
            app.after_engine();
        }
        let Some(doc) = self.doc else { return tell };
        let session = &mut app.session;
        if self.read_only_shown != Some(self.read_only) {
            session.collab_set_read_only(doc, self.read_only);
            self.read_only_shown = Some(self.read_only);
        }
        session.collab_sync();
        app.follow_open_draft();
        let session = &mut app.session;
        if let Some(why) = session.collab_stopped(doc)
            && !self.told_stopped
        {
            self.told_stopped = true;
            tell.push((STOPPED, reason(why)));
        }
        if !self.told_local && self.link.as_ref().is_some_and(Link::has_local) {
            self.told_local = true;
            tell.push((LOCAL, JsValue::NULL));
        }
        if let Some(link) = &self.link {
            let taken = link.take_media();
            let missing = link.missing_media();
            if !taken.is_empty() || (missing != self.missing && !missing.is_empty()) {
                tell.push((MEDIA, JsValue::NULL));
            }
            self.uploads.extend(taken);
            self.missing = missing;
        }
        let here = session.collab_presence(doc).map(|p| p.to_bytes()).unwrap_or_default();
        if here != self.presence {
            self.presence = here;
            tell.push((PRESENCE_CHANGE, JsValue::NULL));
        }
        app.peer_cursors = self
            .peers
            .values()
            .filter_map(|p| {
                let sheet = session.collab_sheet_index(doc, &p.at.sheet)?;
                Some(PeerCursor { doc, sheet, cell: p.at.cell, name: p.name.clone(), color: p.color })
            })
            .collect();
        tell
    }
}

fn schema(_: &mut State, detail: &JsValue) -> Result<(), String> {
    put(detail, "schema", &JsValue::from(SCHEMA))
}

fn version(s: &mut State, detail: &JsValue) -> Result<(), String> {
    let version = s.link.as_ref().map(Link::version).unwrap_or_default();
    put(detail, "bytes", &js_sys::Uint8Array::from(version.as_slice()))
}

fn seed(s: &mut State, _: &JsValue) -> Result<(), String> {
    if s.link.is_some() {
        return Err("GridCraft is already in a room".into());
    }
    s.link = Some(Link::new());
    s.open = Some(Open::Seed);
    Ok(())
}

fn import(s: &mut State, detail: &JsValue) -> Result<(), String> {
    let bytes = bytes(detail, MAX_BYTES)?;
    if let Some(link) = &s.link {
        return link.import(&bytes).map_err(|e| e.to_string());
    }
    let link = Link::new();
    link.import(&bytes).map_err(|e| e.to_string())?;
    let title = get(detail, "title").as_string().filter(|t| !t.trim().is_empty()).unwrap_or_else(|| ROOM_TITLE.into());
    s.link = Some(link);
    s.open = Some(Open::Join(title));
    Ok(())
}

fn take(s: &mut State, detail: &JsValue) -> Result<(), String> {
    s.told_local = false;
    let taken = s.link.as_ref().and_then(Link::take_local);
    put(detail, "bytes", &taken.map_or(JsValue::NULL, |b| js_sys::Uint8Array::from(b.as_slice()).into()))
}

fn presence(s: &mut State, detail: &JsValue) -> Result<(), String> {
    put(detail, "bytes", &js_sys::Uint8Array::from(s.presence.as_slice()))
}

fn peer(s: &mut State, detail: &JsValue) -> Result<(), String> {
    let id = get(detail, "peer").as_f64().filter(|p| p.is_finite() && *p >= 0.0).ok_or("detail.peer is not a peer number")? as u64;
    let data = bytes(detail, MAX_PRESENCE_BYTES)?;
    if data.is_empty() {
        s.peers.remove(&id);
        return Ok(());
    }
    let at = Presence::from_bytes(&data).ok_or("detail.bytes is not GridCraft presence")?;
    let name = get(detail, "name").as_string().unwrap_or_default().chars().take(64).collect();
    let color = get(detail, "color").as_string().and_then(|c| colour(&c));
    s.peers.insert(id, Peer { name, color, at });
    Ok(())
}

fn read_only(s: &mut State, detail: &JsValue) -> Result<(), String> {
    s.read_only = get(detail, "on").as_bool().ok_or("detail.on is not true or false")?;
    Ok(())
}

fn media_take(s: &mut State, detail: &JsValue) -> Result<(), String> {
    let items = js_sys::Array::new();
    for (hash, bytes) in std::mem::take(&mut s.uploads) {
        let item = js_sys::Object::new();
        put(&item, "sha256", &JsValue::from_str(&hash))?;
        put(&item, "bytes", &js_sys::Uint8Array::from(bytes.as_slice()))?;
        items.push(&item);
    }
    put(detail, "items", &items)
}

fn media_missing(s: &mut State, detail: &JsValue) -> Result<(), String> {
    let hashes: js_sys::Array = s.missing.iter().map(|h| JsValue::from_str(h)).collect();
    put(detail, "hashes", &hashes)
}

fn media_put(s: &mut State, detail: &JsValue) -> Result<(), String> {
    let hash = get(detail, "sha256").as_string().ok_or("detail.sha256 is not a string")?;
    let bytes = bytes(detail, MAX_MEDIA_BYTES)?;
    let link = s.link.as_ref().ok_or("GridCraft is not in a room")?;
    if !link.put_media(&hash, bytes) {
        return Err(format!("the bytes don't hash to {hash}"));
    }
    Ok(())
}

fn colour(text: &str) -> Option<egui::Color32> {
    let hex = text.strip_prefix('#').filter(|h| h.len() == 6 && h.is_ascii())?;
    let channel = |i: usize| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok();
    Some(egui::Color32::from_rgb(channel(0)?, channel(2)?, channel(4)?))
}

fn reason(why: &str) -> JsValue {
    let detail = js_sys::Object::new();
    let _ = js_sys::Reflect::set(&detail, &JsValue::from_str("reason"), &JsValue::from_str(why));
    detail.into()
}

fn get(detail: &JsValue, key: &str) -> JsValue {
    if detail.is_object() { js_sys::Reflect::get(detail, &JsValue::from_str(key)).unwrap_or(JsValue::UNDEFINED) } else { JsValue::UNDEFINED }
}

fn put(detail: &JsValue, key: &str, value: &JsValue) -> Result<(), String> {
    if !detail.is_object() {
        return Err("the event has no detail object to answer in".into());
    }
    js_sys::Reflect::set(detail, &JsValue::from_str(key), value).map(drop).map_err(|e| format!("{e:?}"))
}

fn bytes(detail: &JsValue, limit: usize) -> Result<Vec<u8>, String> {
    let bytes = get(detail, "bytes").dyn_into::<js_sys::Uint8Array>().map_err(|_| "detail.bytes is not a Uint8Array".to_string())?;
    copy_bytes(&bytes, limit).map_err(|e| format!("{e:?}"))
}

fn dispatch(target: &web_sys::EventTarget, name: &str, detail: &JsValue) -> Result<(), String> {
    let js = |e: JsValue| format!("{e:?}");
    let init = web_sys::CustomEventInit::new();
    init.set_detail(detail);
    let event = web_sys::CustomEvent::new_with_event_init_dict(name, &init).map_err(js)?;
    target.dispatch_event(&event).map(drop).map_err(js)
}
