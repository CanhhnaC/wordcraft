//! Real-time co-editing for a page that hosts WordCraft (D4). The page runs the collab client
//! and its engine binding passes the room's bytes to WordCraft and back over app-owned
//! `wordcraft:collab-*` `CustomEvent`s on the canvas; WordCraft opens no connection itself.
//!
//! From the page, each answered before its `dispatchEvent` returns, a reply written to
//! `detail.reply`:
//! - `wordcraft:collab-start` `{ seed }`: co-edit the open document. With `seed: true` it is
//!   written into the empty room (one person seeds a room); otherwise the room's document opens
//!   in its place once its bytes arrive.
//! - `wordcraft:collab-schema`: replies with the room schema this WordCraft writes.
//! - `wordcraft:collab-version`: replies with the version of the room's document held here
//!   (`Uint8Array`).
//! - `wordcraft:collab-import` `{ bytes }`: a snapshot or update from the room.
//! - `wordcraft:collab-take`: replies with this person's changes the page has not taken yet, or
//!   `null`.
//! - `wordcraft:collab-presence`: replies with this person's caret as presence bytes.
//! - `wordcraft:collab-peer` `{ peer, name, color, bytes }`: another person's presence (`color`
//!   as `#rrggbb`); empty bytes when they left.
//! - `wordcraft:collab-read-only` `{ on }`: the room lets this person only read.
//! - `wordcraft:collab-saved` `{ saved }`: whether the room has every change made here; the
//!   unsaved-changes mark follows it while the document is in a room.
//! - `wordcraft:collab-uploads`: replies with the pictures and files added here that others may
//!   lack, each `{ hash, bytes }`, once; the page stores them where the others can fetch them.
//! - `wordcraft:collab-wanted`: replies with the content hashes the document refers to that are
//!   not here yet.
//! - `wordcraft:collab-blob` `{ bytes }`: one of them, fetched by the page.
//! - `wordcraft:collab-compact`: the page says this person is alone in the room, so the table and
//!   object entries nothing refers to any more can go (nothing is deleted while this person can
//!   still undo or redo).
//!
//! To the page: `wordcraft:collab-local` when changes wait to be taken,
//! `wordcraft:collab-presence-changed` when the caret moved, and `wordcraft:collab-media` when
//! uploads wait or the wanted hashes changed. The room carries pictures and files by hash only.

use std::cell::RefCell;
use std::rc::Rc;

use craft::web_host::web::copy_bytes;
use wasm_bindgen::JsCast as _;
use wasm_bindgen::JsValue;
use wasm_bindgen::closure::Closure;
use wordcraft_engine::CollabLink;
use wordcraft_engine::collab::schema::SCHEMA;
use wordcraft_ui_egui::WordApp;

const START: &str = "wordcraft:collab-start";
const SCHEMA_ASKED: &str = "wordcraft:collab-schema";
const VERSION: &str = "wordcraft:collab-version";
const IMPORT: &str = "wordcraft:collab-import";
const TAKE: &str = "wordcraft:collab-take";
const PRESENCE: &str = "wordcraft:collab-presence";
const PEER: &str = "wordcraft:collab-peer";
const READ_ONLY: &str = "wordcraft:collab-read-only";
const SAVED: &str = "wordcraft:collab-saved";
const UPLOADS: &str = "wordcraft:collab-uploads";
const WANTED: &str = "wordcraft:collab-wanted";
const BLOB: &str = "wordcraft:collab-blob";
const COMPACT: &str = "wordcraft:collab-compact";
const LOCAL: &str = "wordcraft:collab-local";
const PRESENCE_CHANGED: &str = "wordcraft:collab-presence-changed";
const MEDIA: &str = "wordcraft:collab-media";

/// The largest snapshot or update taken from the page, refused before it is copied.
const MAX_UPDATE_BYTES: usize = 256 << 20;
/// The largest presence taken from the page.
const MAX_PRESENCE_BYTES: usize = 4 << 10;

/// Another person's presence, waiting for the next frame.
struct Peer {
    id: String,
    name: String,
    color: [u8; 3],
    bytes: Vec<u8>,
}

#[derive(Default)]
struct State {
    link: Option<CollabLink>,
    /// A start the page asked for and the app has not made yet: seed or join.
    start: Option<bool>,
    peers: Vec<Peer>,
    read_only: Option<bool>,
    saved: Option<bool>,
    /// This person's presence as last told to the page.
    presence: Vec<u8>,
    uploads: Vec<(String, std::sync::Arc<Vec<u8>>)>,
    wanted: Vec<String>,
    /// Content the page fetched, for the next frame.
    blobs: Vec<Vec<u8>>,
    compact: bool,
}

impl State {
    fn link(&mut self) -> CollabLink {
        self.link.get_or_insert_with(CollabLink::new).clone()
    }
}

/// The page's side of co-editing, shared by the event listeners and the app's frames.
#[derive(Clone)]
pub struct Collab {
    state: Rc<RefCell<State>>,
    target: web_sys::EventTarget,
}

impl Collab {
    /// Listens for the page's co-editing events on `canvas` for the life of the page; `wake`
    /// asks for a frame.
    pub fn listen(canvas: &web_sys::HtmlCanvasElement, wake: impl Fn() + 'static) -> Collab {
        let target: web_sys::EventTarget = canvas.clone().into();
        let collab = Collab { state: Rc::default(), target: target.clone() };
        let me = collab.clone();
        let on_event = Closure::<dyn Fn(web_sys::CustomEvent)>::new(move |event: web_sys::CustomEvent| {
            let kind = event.type_();
            match me.answer(&kind, &event.detail()) {
                Ok(()) => wake(),
                Err(e) => log::warn!("{kind}: {e}"),
            }
        });
        for kind in [START, SCHEMA_ASKED, VERSION, IMPORT, TAKE, PRESENCE, PEER, READ_ONLY, SAVED, UPLOADS, WANTED, BLOB, COMPACT] {
            if let Err(e) = target.add_event_listener_with_callback(kind, on_event.as_ref().unchecked_ref()) {
                log::warn!("{kind}: {e:?}");
            }
        }
        on_event.forget();
        collab
    }

    fn answer(&self, kind: &str, detail: &JsValue) -> Result<(), String> {
        let mut state = self.state.borrow_mut();
        match kind {
            START => state.start = Some(field(detail, "seed")?.as_bool().unwrap_or(false)),
            SCHEMA_ASKED => reply(detail, &JsValue::from_f64(SCHEMA as f64))?,
            VERSION => reply(detail, &js_sys::Uint8Array::from(state.link().version().as_slice()))?,
            IMPORT => state.link().receive(&bytes(detail, MAX_UPDATE_BYTES)?),
            TAKE => match state.link().take_local() {
                Some(b) => reply(detail, &js_sys::Uint8Array::from(b.as_slice()))?,
                None => reply(detail, &JsValue::NULL)?,
            },
            PRESENCE => reply(detail, &js_sys::Uint8Array::from(state.presence.as_slice()))?,
            PEER => {
                let id = field(detail, "peer")?.as_f64().map(|p| p.to_string()).ok_or("detail.peer is not a number")?;
                let name = field(detail, "name")?.as_string().unwrap_or_default();
                let color = field(detail, "color")?.as_string().and_then(|c| hex_color(&c)).unwrap_or([0x60, 0x60, 0x60]);
                state.peers.push(Peer { id, name, color, bytes: bytes(detail, MAX_PRESENCE_BYTES)? });
            }
            READ_ONLY => state.read_only = Some(field(detail, "on")?.as_bool().unwrap_or(true)),
            SAVED => state.saved = Some(field(detail, "saved")?.as_bool().unwrap_or(false)),
            UPLOADS => {
                let list = js_sys::Array::new();
                for (hash, b) in std::mem::take(&mut state.uploads) {
                    let item = js_sys::Object::new();
                    put(&item, "hash", &JsValue::from_str(&hash))?;
                    put(&item, "bytes", &js_sys::Uint8Array::from(b.as_slice()))?;
                    list.push(&item);
                }
                reply(detail, &list)?;
            }
            WANTED => reply(detail, &state.wanted.iter().map(|h| JsValue::from_str(h)).collect::<js_sys::Array>())?,
            BLOB => state.blobs.push(bytes(detail, MAX_UPDATE_BYTES)?),
            COMPACT => state.compact = true,
            _ => {}
        }
        Ok(())
    }

    /// Before the app's frame: starts co-editing when the page asked and it can, and hands over
    /// what arrived about other people and this person's permission.
    pub fn before(&self, app: &mut WordApp) {
        let mut state = self.state.borrow_mut();
        if let Some(seed) = state.start {
            let link = state.link();
            let started = if seed {
                Some(app.collab_seed(link))
            } else if link.has_pending() || !link.doc().oplog_vv().is_empty() {
                Some(app.collab_join(link))
            } else {
                None
            };
            if let Some(result) = started {
                state.start = None;
                if let Err(e) = result {
                    log::warn!("co-editing did not start: {e}");
                    app.status(e);
                }
            }
        }
        for p in std::mem::take(&mut state.peers) {
            if p.bytes.is_empty() {
                app.session.collab_remove_participant(&p.id);
            } else {
                app.session.collab_set_participant(&p.id, &p.name, p.color, &p.bytes);
            }
        }
        if let Some(on) = state.read_only.take() {
            app.session.collab_set_read_only(on);
        }
        for b in std::mem::take(&mut state.blobs) {
            app.session.collab_add_blob(b);
        }
        if std::mem::take(&mut state.compact) {
            let removed = app.session.collab_collect_orphans();
            log::debug!("collab: {removed} unused entries removed");
        }
    }

    /// After the app's frame: lets the room's saved state drive the unsaved-changes mark, and
    /// tells the page about changes waiting, a caret that moved and pictures or files to pass
    /// on. The page may answer while it is told, so the state is let go first.
    pub fn after(&self, app: &mut WordApp) {
        let (waiting, moved, media) = {
            let mut state = self.state.borrow_mut();
            let Some(link) = state.link.clone() else { return };
            if !app.session.collab_active() {
                return;
            }
            let waiting = link.has_local();
            if let Some(saved) = state.saved.take() {
                app.session.dirty = !saved || waiting;
            }
            let moved = match app.session.collab_presence() {
                Some(p) if p != state.presence => {
                    state.presence = p;
                    true
                }
                _ => false,
            };
            let uploads = app.session.collab_uploads();
            let wanted = app.session.collab_wanted();
            let media = !uploads.is_empty() || wanted != state.wanted;
            state.uploads.extend(uploads);
            state.wanted = wanted;
            (waiting, moved, media)
        };
        if waiting {
            self.tell(LOCAL);
        }
        if moved {
            self.tell(PRESENCE_CHANGED);
        }
        if media {
            self.tell(MEDIA);
        }
    }

    fn tell(&self, kind: &str) {
        let sent = web_sys::CustomEvent::new(kind).and_then(|e| self.target.dispatch_event(&e));
        if let Err(e) = sent {
            log::warn!("{kind}: {e:?}");
        }
    }
}

fn field(detail: &JsValue, name: &str) -> Result<JsValue, String> {
    js_sys::Reflect::get(detail, &JsValue::from_str(name)).map_err(|e| format!("{e:?}"))
}

fn reply(detail: &JsValue, value: &JsValue) -> Result<(), String> {
    put(detail, "reply", value)
}

fn put(target: &JsValue, name: &str, value: &JsValue) -> Result<(), String> {
    js_sys::Reflect::set(target, &JsValue::from_str(name), value).map(|_| ()).map_err(|e| format!("{e:?}"))
}

/// `detail.bytes`, a `Uint8Array` from the page or from the page framing WordCraft.
fn bytes(detail: &JsValue, limit: usize) -> Result<Vec<u8>, String> {
    let v = field(detail, "bytes")?;
    copy_bytes(v.unchecked_ref(), limit).map_err(|e| format!("detail.bytes: {e:?}"))
}

fn hex_color(s: &str) -> Option<[u8; 3]> {
    let h = s.strip_prefix('#')?;
    if h.len() != 6 || !h.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let n = u32::from_str_radix(h, 16).ok()?;
    Some([(n >> 16) as u8, (n >> 8) as u8, n as u8])
}
