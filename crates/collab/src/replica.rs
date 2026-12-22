//! A document's replica in a room: the Loro document, and the model as it was when the two last
//! matched. A sync writes what the model changed since then, imports what arrived, and rebuilds
//! what that touched.

use std::cell::{Cell as StdCell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::Range;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use loro::cursor::{Cursor, Side};
use loro::event::{Diff, DiffEvent};
use loro::{
    ContainerID, EventTriggerKind, ExpandType, ExportMode, ImportBlobOutcome, LoroDoc, LoroMap, LoroValue, StyleConfig, StyleConfigMap, Subscription,
    TextDelta, UndoItemMeta, UndoManager,
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use wordcraft_doc::{Block, Blocks, Comment, Document, InlineObject, Paragraph, Part, PartKind, Path, Pos, Revision, StoryRef, Table, TextBody};

use crate::Error;
use crate::changes::Changes;
use crate::entries::{self, Entry, Known, split, write_split};
use crate::flat::Ids;
use crate::flat::Lookup;
use crate::revs;
use crate::schema::{
    ASIDE_ORIGIN, BODY, COMMENTS, FILES, K_OBJECT, K_TABLE, LOCAL_ORIGIN, MEDIA, META, NUMBERING, OBJECTS, P_CHAR, PARTS, REST, REVISIONS, SCHEMA,
    SCHEMA_KEY, SETTINGS, STYLES, SYSTEM_ORIGIN, TBL, part_root,
};
use crate::story::{Story, Writer};
use crate::table::{self, TableShape};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The byte side of a replica: the document, what arrived and waits for the next sync, and how
/// much of this replica's own history it has handed out. Clones share all three, so a host can
/// pass bytes in and out without holding the model.
#[derive(Clone)]
pub struct Link {
    doc: LoroDoc,
    taken: Arc<AtomicI32>,
    queue: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl Default for Link {
    fn default() -> Self {
        Link::new()
    }
}

impl Link {
    /// A new empty document. Loro gives it a random peer id, so no two sessions share one.
    pub fn new() -> Link {
        let doc = LoroDoc::new();
        let mut styles = StyleConfigMap::new();
        styles.insert(P_CHAR.into(), StyleConfig { expand: ExpandType::After });
        doc.config_text_style(styles);
        doc.config_default_text_style(Some(StyleConfig { expand: ExpandType::None }));
        Link { doc, taken: Arc::new(AtomicI32::new(0)), queue: Arc::new(Mutex::new(Vec::new())) }
    }

    pub fn peer(&self) -> u64 {
        self.doc.peer_id()
    }

    /// The encoded version vector; empty for a document with no history.
    pub fn version(&self) -> Vec<u8> {
        let vv = self.doc.oplog_vv();
        if vv.is_empty() { Vec::new() } else { vv.encode() }
    }

    /// Queues an update or snapshot from another replica for the next sync.
    pub fn receive(&self, bytes: &[u8]) {
        lock(&self.queue).push(bytes.to_vec());
    }

    pub fn has_pending(&self) -> bool {
        !lock(&self.queue).is_empty()
    }

    fn own_end(&self) -> i32 {
        self.doc.oplog_vv().get(&self.doc.peer_id()).copied().unwrap_or(0)
    }

    /// Whether [`Link::take_local`] would return something.
    pub fn has_local(&self) -> bool {
        self.own_end() > self.taken.load(Ordering::Relaxed)
    }

    /// This replica's changes not taken yet, as one update.
    pub fn take_local(&self) -> Option<Vec<u8>> {
        let peer = self.doc.peer_id();
        let mut from = self.doc.oplog_vv();
        let end = from.get(&peer).copied().unwrap_or(0);
        let taken = self.taken.load(Ordering::Relaxed);
        if end <= taken {
            return None;
        }
        if taken == 0 {
            from.remove(&peer);
        } else {
            from.insert(peer, taken);
        }
        let bytes = self.doc.export(ExportMode::updates(&from)).ok()?;
        self.taken.store(end, Ordering::Relaxed);
        Some(bytes)
    }

    /// The whole document as a snapshot.
    pub fn snapshot(&self) -> Result<Vec<u8>, Error> {
        self.doc.export(ExportMode::Snapshot).map_err(Error::loro)
    }

    pub fn doc(&self) -> &LoroDoc {
        &self.doc
    }

    /// Imports what was queued, in one batch (one set of changes for the reader to turn into
    /// model edits) whatever number of updates arrived. A batch is not all-or-nothing: an update
    /// that fails leaves the others imported, and its error is returned. When the batch cannot
    /// be tried or panics, the updates are imported one by one in the order they came, so a bad
    /// one never keeps the rest out.
    fn import_queued(&self) -> Result<(), Error> {
        let queued = std::mem::take(&mut *lock(&self.queue));
        if queued.len() > 1
            && let Ok(Ok(detail)) = catch_unwind(AssertUnwindSafe(|| self.doc.import_batch_detailed(&queued)))
            && detail.rollback_error.is_none()
        {
            return match detail.blobs.into_iter().find_map(|b| if let ImportBlobOutcome::Failed(e) = b { Some(e) } else { None }) {
                Some(e) => Err(Error::loro(e)),
                None => Ok(()),
            };
        }
        let mut failed = None;
        for bytes in queued {
            match catch_unwind(AssertUnwindSafe(|| self.doc.import(&bytes))) {
                Ok(Ok(_)) => {}
                Ok(Err(e)) => {
                    failed.get_or_insert(Error::loro(e));
                }
                Err(_) => return Err(Error::Panic),
            }
        }
        failed.map_or(Ok(()), Err)
    }
}

/// What changed since the last sync, as Loro reported it.
#[derive(Default)]
struct Inbox {
    texts: BTreeMap<String, Changes>,
    maps: BTreeMap<String, BTreeSet<String>>,
    /// Tables whose maps or lists changed, with the entries of their map that did.
    tables: BTreeMap<String, BTreeSet<String>>,
    meta: bool,
}

impl Inbox {
    fn take(&mut self, e: &DiffEvent<'_>) {
        for c in &e.events {
            let ContainerID::Root { name, .. } = c.target else { continue };
            match &c.diff {
                Diff::Text(d) => self.texts.entry(name.to_string()).or_default().add(d),
                Diff::Map(_) if name.as_str() == META => self.meta = true,
                Diff::Map(m) if name.starts_with("tbl:") => {
                    if let Some(t) = table::table_of_root(name.as_str()) {
                        self.tables.entry(t.to_string()).or_default().extend(m.updated.keys().map(|k| k.to_string()));
                    }
                }
                Diff::List(_) if name.starts_with("rows:") || name.starts_with("cols:") => {
                    if let Some(t) = table::table_of_root(name.as_str()) {
                        self.tables.entry(t.to_string()).or_default();
                    }
                }
                Diff::Map(m) => self.maps.entry(name.to_string()).or_default().extend(m.updated.keys().map(|k| k.to_string())),
                _ => {}
            }
        }
    }

    fn is_empty(&self) -> bool {
        self.texts.is_empty() && self.maps.is_empty() && self.tables.is_empty() && !self.meta
    }
}

/// Something a person should be told after a sync.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Notice {
    /// Two people changed the same property of a table, row or cell at once and only one change was kept.
    Table,
    /// The same for a picture, chart or other inline object.
    Object,
    /// The same for a header, footer, note or text box: two were made with one number.
    Part,
    /// The same for styles, numbering, settings, comments or other document-wide parts.
    Document,
    /// The same for a picture or embedded file's content.
    Media,
    /// Someone removed a row, column, cell or table this copy had typed in; the removal was kept
    /// and the text stays in the room, hidden, until the remover takes it back with Undo.
    TableLoss,
}

impl Notice {
    pub fn message(self) -> &'static str {
        match self {
            Notice::Table => "Someone else changed the same setting of this table, a row or a cell at the same time; only one change was kept.",
            Notice::TableLoss => {
                "Someone removed a row, column, cell or table you had typed in; their removal was kept. Their Undo brings your text back."
            }
            Notice::Object => "Someone else changed the same picture or object at the same time; only one change was kept.",
            Notice::Part => "Someone else added a header, footer, note or text box at the same time; only one was kept.",
            Notice::Document => "Someone else changed the same document setting, style or comment at the same time; only one change was kept.",
            Notice::Media => "Someone else replaced the same picture or file at the same time; only one was kept.",
        }
    }
}

/// What a sync did to the model.
#[derive(Debug, Default)]
pub struct Synced {
    /// The model changed from elsewhere.
    pub changed: bool,
    /// Changes from elsewhere came into the room's history, whether or not the model shows them
    /// (text typed into a row removed here does not).
    pub arrived: bool,
    /// Wrote this replica's own changes.
    pub wrote: bool,
    pub notices: Vec<Notice>,
    /// Where each revision of the model before this sync is in the model now (or that it is gone),
    /// when the list of revisions changed its order or lost some.
    pub revisions: Option<Vec<Option<u32>>>,
}

/// A position held across a sync: where in a story's text it was, and inside a table the rest of
/// its path.
#[derive(Clone, Debug)]
pub struct Anchor {
    story: StoryRef,
    cursor: Option<Cursor>,
    inner: Vec<u32>,
    off: usize,
    was: Pos,
    cell: Option<(Cursor, Vec<u32>)>,
}

/// An [`Anchor`] as presence carries it: encoded cursors in the story and in the table cell.
pub(crate) struct Spot {
    pub cursor: Vec<u8>,
    pub inner: Vec<u32>,
    pub off: usize,
    pub cell: Option<Vec<u8>>,
}

#[derive(Default)]
struct Blobs {
    by_hash: HashMap<String, Arc<Vec<u8>>>,
    by_ptr: HashMap<usize, String>,
    uploads: Vec<String>,
    wanted: BTreeSet<String>,
}

impl Blobs {
    fn hash_of(&mut self, bytes: &Arc<Vec<u8>>) -> String {
        let ptr = Arc::as_ptr(bytes) as usize;
        if let Some(h) = self.by_ptr.get(&ptr)
            && self.by_hash.get(h).is_some_and(|b| Arc::ptr_eq(b, bytes))
        {
            return h.clone();
        }
        let h = hex(&Sha256::digest(bytes.as_slice()));
        if !self.by_hash.contains_key(&h) {
            self.by_hash.insert(h.clone(), bytes.clone());
            self.uploads.push(h.clone());
        }
        self.by_ptr.insert(ptr, h.clone());
        h
    }
}

fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

struct Maps<'a> {
    doc: &'a LoroDoc,
    depth: StdCell<usize>,
    /// Tables read while this was in use. Each is read once: a later placeholder of the same
    /// table, in it or anywhere else, reads as an empty paragraph.
    fresh: RefCell<HashSet<String>>,
    repeated: StdCell<bool>,
    /// Cell texts of tables taken out of the model while this was in use.
    gone: RefCell<Vec<String>>,
}

impl<'a> Maps<'a> {
    fn new(doc: &'a LoroDoc) -> Maps<'a> {
        Maps { doc, depth: StdCell::new(0), fresh: RefCell::new(HashSet::new()), repeated: StdCell::new(false), gone: RefCell::new(Vec::new()) }
    }
}

impl Lookup for Maps<'_> {
    fn gone(&self, roots: Vec<String>) {
        self.gone.borrow_mut().extend(roots);
    }

    fn table(&self, id: &str) -> Option<(Table, TableShape)> {
        let depth = self.depth.get();
        if depth >= table::MAX_DEPTH {
            return None;
        }
        if !self.fresh.borrow_mut().insert(id.to_string()) {
            self.repeated.set(true);
            return None;
        }
        self.depth.set(depth + 1);
        let read = table::read(self.doc, self, id);
        self.depth.set(depth);
        read
    }

    fn object(&self, id: &str) -> Option<InlineObject> {
        let e = entries::read(&self.doc.get_map(OBJECTS).get(id)?)?;
        entries::parse(&e.json)
    }
}

/// The fields of [`Document`] kept whole in the `rest` map, by their JSON names.
/// How many of a person's changes the room can take back: Loro's own bound on the undo stack.
pub const MAX_UNDO_STEPS: usize = 20_000;

/// The most characters one story (the body, a note, a text box) may hold when read from the room.
pub const MAX_STORY_CHARS: usize = 20_000_000;

const REST_FIELDS: [&str; 7] = ["lastSection", "core", "sources", "customProps", "footnoteSeparators", "endnoteSeparators", "glossary"];

fn rest_value(doc: &Document) -> Value {
    let v = |x: Result<Value, serde_json::Error>| x.unwrap_or(Value::Null);
    let mut m = serde_json::Map::new();
    m.insert("lastSection".into(), v(serde_json::to_value(&doc.last_section)));
    m.insert("core".into(), v(serde_json::to_value(&doc.core)));
    m.insert("sources".into(), v(serde_json::to_value(&doc.sources)));
    m.insert("customProps".into(), v(serde_json::to_value(&doc.custom_props)));
    m.insert("footnoteSeparators".into(), v(serde_json::to_value(&doc.footnote_separators)));
    m.insert("endnoteSeparators".into(), v(serde_json::to_value(&doc.endnote_separators)));
    m.insert("glossary".into(), v(serde_json::to_value(&doc.glossary)));
    Value::Object(m)
}

fn rest_differs(a: &Document, b: &Document) -> bool {
    a.last_section != b.last_section
        || a.core != b.core
        || a.sources != b.sources
        || a.custom_props != b.custom_props
        || a.footnote_separators != b.footnote_separators
        || a.endnote_separators != b.endnote_separators
        || a.glossary != b.glossary
}

fn set_rest_field(doc: &mut Document, name: &str, value: Option<Value>) {
    let mut wrap = serde_json::Map::new();
    if let Some(v) = value {
        wrap.insert(name.to_string(), v);
    }
    let d: Document = serde_json::from_value(Value::Object(wrap)).unwrap_or_default();
    match name {
        "lastSection" => doc.last_section = d.last_section,
        "core" => doc.core = d.core,
        "sources" => doc.sources = d.sources,
        "customProps" => doc.custom_props = d.custom_props,
        "footnoteSeparators" => doc.footnote_separators = d.footnote_separators,
        "endnoteSeparators" => doc.endnote_separators = d.endnote_separators,
        "glossary" => doc.glossary = d.glossary,
        _ => {}
    }
}

fn split_of<T: serde::Serialize>(v: &T) -> BTreeMap<String, (String, Option<i64>)> {
    serde_json::to_value(v).map(|v| split(&v)).unwrap_or_default()
}

fn parse_of<T: serde::de::DeserializeOwned + Default>(map: &LoroMap) -> T {
    serde_json::from_value(entries::join(&entries::all(map))).unwrap_or_default()
}

fn part_json(part: &Part, root: &str) -> String {
    serde_json::json!({"kind": part.kind, "body": part.body, "root": root}).to_string()
}

fn read_part(e: &Entry) -> Option<(PartKind, TextBody, String)> {
    let v: Value = serde_json::from_str(&e.json).ok()?;
    if !entries::sane(&v) {
        return None;
    }
    let kind = serde_json::from_value(v.get("kind")?.clone()).ok()?;
    let body = v.get("body").and_then(|b| serde_json::from_value(b.clone()).ok()).unwrap_or_default();
    let root = v.get("root")?.as_str()?.to_string();
    if !root.starts_with("part:") {
        return None;
    }
    Some((kind, body, root))
}

use table::same_blocks;

fn empty_story() -> Blocks {
    vec![Arc::new(Block::Para(Paragraph::new()))]
}

/// Whether `new` refers to a revision outside what it shares with `old`, which refers to none.
/// While the room holds no revision, this is all a read or a write has to look at.
fn refers_anew(old: &Document, new: &Document) -> bool {
    let mut found = false;
    wordcraft_doc::rev_refs::collect_new_revisions(old, new, &mut |_| {
        found = true;
        false
    });
    found
}

/// Reads every story into `doc`: the body, then the parts by number.
fn read_stories(d: &LoroDoc, look: &Maps<'_>, doc: &mut Document) -> BTreeMap<StoryRef, Story> {
    let mut parts: Vec<(u32, (PartKind, TextBody, String))> =
        entries::all(&d.get_map(PARTS)).iter().filter_map(|(key, e)| Some((key.parse().ok()?, read_part(e)?))).collect();
    parts.sort_by_key(|p| p.0);
    let mut body = Story::new(BODY.to_string());
    doc.body = body.read_all(&d.get_text(BODY), look);
    let mut stories = BTreeMap::from([(StoryRef::Body, body)]);
    doc.parts.clear();
    for (id, (kind, body, root)) in parts {
        let mut story = Story::new(root.clone());
        let blocks = story.read_all(&d.get_text(root.as_str()), look);
        doc.parts.insert(id, Part { kind, blocks, body });
        stories.insert(StoryRef::Part(id), story);
    }
    stories
}

/// A document's replica in a room.
pub struct Replica {
    link: Link,
    synced: Document,
    stories: BTreeMap<StoryRef, Story>,
    known: Known,
    inbox: Arc<Mutex<Inbox>>,
    capture: Arc<AtomicBool>,
    step: Arc<AtomicI64>,
    popped: Arc<Mutex<Vec<i64>>>,
    undo: UndoManager,
    /// How many of the room's redo items, from the bottom, are no step's any more: the session
    /// dropped its Redo after a step that changed nothing (a change would have dropped them).
    redo_dead: usize,
    /// The synced model with references to revisions as the room has them (see `revs`).
    view: Option<Document>,
    /// The room's number of each revision of the synced model, rising.
    nums: Vec<u32>,
    /// The highest revision number seen.
    top_num: Option<u32>,
    /// Some text read refers to a revision the room does not hold, so the model leaves it out:
    /// a revision that arrives afterwards may be that one.
    dangling: bool,
    /// Some table has more than one placeholder. Which one shows it depends on all of them, so
    /// the room is read whole while this holds.
    repeats: bool,
    /// This copy wrote while `repeats` held, and has not read the room again since.
    stale: bool,
    /// Where new list ids come from, set on the numbering read from the room.
    lane: wordcraft_doc::IdLane,
    story_limit: usize,
    caret: Option<Pos>,
    blobs: Blobs,
    next_id: u64,
    /// Roots of the cells this copy typed in: what it is told about if a table is removed from under it.
    typed: BTreeSet<String>,
    _sub: Subscription,
}

impl Replica {
    /// A replica of `link`'s document, read as it stands (empty for a new room). What `link`
    /// has queued is read at the first sync.
    pub fn new(link: Link) -> Replica {
        let inbox = Arc::new(Mutex::new(Inbox::default()));
        let capture = Arc::new(AtomicBool::new(false));
        let sub = {
            let inbox = inbox.clone();
            let capture = capture.clone();
            link.doc.subscribe_root(Arc::new(move |e: DiffEvent<'_>| {
                let take = match e.triggered_by {
                    EventTriggerKind::Import | EventTriggerKind::Checkout => true,
                    EventTriggerKind::Local => capture.load(Ordering::Relaxed),
                };
                if take {
                    lock(&inbox).take(&e);
                }
            }))
        };
        let step = Arc::new(AtomicI64::new(0));
        let popped = Arc::new(Mutex::new(Vec::new()));
        let mut undo = UndoManager::new(&link.doc);
        undo.set_merge_interval(0);
        undo.set_max_undo_steps(MAX_UNDO_STEPS);
        undo.add_exclude_origin_prefix("sys:");
        {
            let step = step.clone();
            undo.set_on_push(Some(Box::new(move |_, _, _| UndoItemMeta {
                value: LoroValue::I64(step.load(Ordering::Relaxed)),
                cursors: Vec::new(),
            })));
        }
        {
            let popped = popped.clone();
            let step = step.clone();
            undo.set_on_pop(Some(Box::new(move |_, _, meta| {
                if let LoroValue::I64(v) = meta.value {
                    lock(&popped).push(v);
                    step.store(v, Ordering::Relaxed);
                }
            })));
        }
        let mut r = Replica {
            link,
            synced: Document::default(),
            stories: BTreeMap::new(),
            known: Known::default(),
            inbox,
            capture,
            step,
            popped,
            undo,
            redo_dead: 0,
            view: None,
            nums: Vec::new(),
            top_num: None,
            dangling: false,
            repeats: false,
            stale: false,
            lane: wordcraft_doc::IdLane::default(),
            story_limit: MAX_STORY_CHARS,
            caret: None,
            blobs: Blobs::default(),
            next_id: 0,
            typed: BTreeSet::new(),
            _sub: sub,
        };
        let view = r.read_everything();
        (r.synced, r.dangling) = revs::to_model(&view, &r.nums);
        r.view = if r.nums.is_empty() { None } else { Some(revs::to_room(&r.synced, &r.nums).0) };
        r
    }

    /// A replica that joins a room with what `link` holds or has queued: the model is read from
    /// the room.
    pub fn join(link: Link) -> Result<(Replica, Document), Error> {
        let mut r = Replica::new(link);
        let mut doc = r.synced.clone();
        r.apply(&mut doc, &mut [])?;
        Ok((r, doc))
    }

    pub fn link(&self) -> &Link {
        &self.link
    }

    /// Whether [`Replica::apply`] has anything to bring into the model: bytes the link received,
    /// or content handed over with [`Replica::add_blob`].
    pub fn has_pending(&self) -> bool {
        self.link.has_pending() || self.stale || !lock(&self.inbox).is_empty()
    }

    pub fn peer(&self) -> u64 {
        self.link.peer()
    }

    /// Whether the room holds a document yet.
    pub fn is_empty(&self) -> bool {
        self.link.doc.oplog_vv().is_empty()
    }

    /// Writes `doc` into an empty room. Not an undo step for anyone.
    pub fn seed(&mut self, doc: &Document) -> Result<(), Error> {
        self.link.import_queued()?;
        if !self.is_empty() {
            return Err(Error::NotEmpty);
        }
        self.link.doc.get_map(META).insert(SCHEMA_KEY, SCHEMA).map_err(Error::loro)?;
        self.write(doc, SYSTEM_ORIGIN)?;
        Ok(())
    }

    /// Makes the lists this replica's person adds take their ids from `lane`.
    pub fn set_lane(&mut self, lane: wordcraft_doc::IdLane) {
        self.lane = lane;
        let mut n = (*self.synced.numbering).clone();
        n.lane = lane;
        self.synced.numbering = Arc::new(n.clone());
        if let Some(v) = self.view.as_mut() {
            v.numbering = Arc::new(n);
        }
    }

    /// The model as of the last sync.
    pub fn synced(&self) -> &Document {
        &self.synced
    }

    /// Tells the next write where the caret is: an edit that could sit in several places among
    /// equal characters is written where the caret is, so it never takes another person's
    /// characters for its own.
    pub fn aim(&mut self, caret: &Pos) {
        self.caret = Some(caret.clone());
    }

    /// Writes what `doc` changed since the last sync, as one commit tagged with undo step `step`.
    pub fn flush(&mut self, doc: &Document, step: i64) -> Result<bool, Error> {
        self.step.store(step, Ordering::Relaxed);
        self.write(doc, LOCAL_ORIGIN)
    }

    /// Writes what `doc` changed since the last sync as no undo step: Undo never takes it back,
    /// and what Undo and Redo hold stays as it was (a save's stamps while Redo is on offer).
    pub fn flush_aside(&mut self, doc: &Document) -> Result<bool, Error> {
        self.write(doc, ASIDE_ORIGIN)
    }

    fn write(&mut self, doc: &Document, origin: &str) -> Result<bool, Error> {
        let tracked = !self.nums.is_empty() || !doc.revisions.is_empty() || refers_anew(&self.synced, doc);
        let plan = tracked.then(|| revs::plan(&self.synced.revisions, &self.nums, &doc.revisions, revs::lane_of(self.link.peer()), self.top_num));
        let (view, dropped) = match &plan {
            Some(p) => {
                let (view, dropped) = revs::to_room(doc, &p.nums);
                (Some(view), dropped)
            }
            None => (None, false),
        };
        let (old, took_synced) = match self.view.take() {
            Some(v) => (v, false),
            None => (std::mem::take(&mut self.synced), true),
        };
        let result = catch_unwind(AssertUnwindSafe(|| self.write_changes(&old, view.as_ref().unwrap_or(doc), plan.as_ref())));
        let wrote = match result {
            Ok(Ok(w)) => w,
            Ok(Err(e)) => {
                self.restore(old, took_synced);
                return Err(e);
            }
            Err(_) => {
                self.restore(old, took_synced);
                return Err(Error::Panic);
            }
        };
        if wrote {
            self.link.doc.set_next_commit_origin(origin);
        }
        self.link.doc.commit();
        self.stale |= wrote && self.repeats;
        self.redo_dead = self.redo_dead.min(self.undo.redo_count());
        self.synced = doc.clone();
        // What was left out of the room has to leave the model too.
        self.stale |= dropped;
        self.view = None;
        if let Some(p) = plan {
            self.view = view.filter(|_| !p.nums.is_empty());
            self.top_num = self.top_num.into_iter().chain(p.nums.iter().copied()).max();
            self.nums = p.nums;
        }
        Ok(wrote)
    }

    fn restore(&mut self, old: Document, was_synced: bool) {
        if was_synced {
            self.synced = old;
        } else {
            self.view = Some(old);
        }
    }

    fn write_changes(&mut self, old: &Document, new: &Document, revisions: Option<&revs::Plan>) -> Result<bool, Error> {
        let caret = self.caret.take();
        let caret = caret.as_ref();
        let d = &self.link.doc;
        let objects = d.get_map(OBJECTS);
        let peer = d.peer_id();
        let mut wrote = false;

        let body = self.stories.entry(StoryRef::Body).or_insert_with(|| Story::new(BODY.to_string()));
        let mut w = Writer {
            doc: d,
            objects: &objects,
            known: &mut self.known,
            peer,
            next_id: &mut self.next_id,
            typed: &mut self.typed,
            stale: &mut self.stale,
            depth: 0,
        };
        wrote |= body.write(&d.get_text(BODY), &old.body, &new.body, caret.filter(|p| p.story == StoryRef::Body), &mut w)?;

        let parts = d.get_map(PARTS);
        for (id, part) in &new.parts {
            let key = StoryRef::Part(*id);
            let was = old.parts.get(id);
            if was.is_some_and(|p| p.kind == part.kind && p.body == part.body && same_blocks(&p.blocks, &part.blocks)) {
                continue;
            }
            let story = self.stories.entry(key).or_insert_with(|| Story::new(part_root(*id, peer)));
            let fresh = was.is_none();
            let root = story.root.clone();
            if fresh || was.is_some_and(|p| p.kind != part.kind || p.body != part.body) {
                self.known.put(PARTS, &parts, &id.to_string(), &part_json(part, &root), None)?;
                wrote = true;
            }
            let none: Blocks = Vec::new();
            let old_blocks = was.map(|p| &p.blocks).unwrap_or(&none);
            let mut w = Writer {
                doc: d,
                objects: &objects,
                known: &mut self.known,
                peer,
                next_id: &mut self.next_id,
                typed: &mut self.typed,
                stale: &mut self.stale,
                depth: 0,
            };
            wrote |= story.write(&d.get_text(root.as_str()), old_blocks, &part.blocks, caret.filter(|p| p.story == key), &mut w)?;
        }
        for id in old.parts.keys() {
            if !new.parts.contains_key(id) {
                self.known.delete(PARTS, &parts, &id.to_string())?;
                self.stories.remove(&StoryRef::Part(*id));
                wrote = true;
            }
        }

        if !Arc::ptr_eq(&old.styles, &new.styles) && old.styles != new.styles {
            wrote |= write_split(&mut self.known, STYLES, &d.get_map(STYLES), &split_of(&*new.styles))?;
        }
        if !Arc::ptr_eq(&old.numbering, &new.numbering) && old.numbering != new.numbering {
            wrote |= write_split(&mut self.known, NUMBERING, &d.get_map(NUMBERING), &split_of(&*new.numbering))?;
        }
        if old.settings != new.settings {
            wrote |= write_split(&mut self.known, SETTINGS, &d.get_map(SETTINGS), &split_of(&new.settings))?;
        }
        if rest_differs(old, new) {
            wrote |= write_split(&mut self.known, REST, &d.get_map(REST), &split(&rest_value(new)))?;
        }
        if let Some(plan) = revisions {
            let map = d.get_map(REVISIONS);
            for &j in &plan.put {
                if let Ok(json) = serde_json::to_string(&new.revisions[j]) {
                    self.known.put(REVISIONS, &map, &plan.nums[j].to_string(), &json, None)?;
                    wrote = true;
                }
            }
            for n in &plan.gone {
                self.known.delete(REVISIONS, &map, &n.to_string())?;
                wrote = true;
            }
        }
        if old.comments != new.comments {
            let map = d.get_map(COMMENTS);
            for (id, c) in &new.comments {
                if old.comments.get(id) != Some(c)
                    && let Ok(json) = serde_json::to_string(c)
                {
                    self.known.put(COMMENTS, &map, &id.to_string(), &json, None)?;
                    wrote = true;
                }
            }
            for id in old.comments.keys() {
                if !new.comments.contains_key(id) {
                    self.known.delete(COMMENTS, &map, &id.to_string())?;
                    wrote = true;
                }
            }
        }
        for (name, old_files, new_files) in [(MEDIA, &old.media, &new.media), (FILES, &old.passthrough, &new.passthrough)] {
            if old_files == new_files {
                continue;
            }
            let map = d.get_map(name);
            for (key, bytes) in new_files {
                if old_files.get(key).is_some_and(|b| Arc::ptr_eq(b, bytes) || b == bytes) {
                    continue;
                }
                let h = self.blobs.hash_of(bytes);
                self.known.put(name, &map, key, &Value::String(h).to_string(), None)?;
                wrote = true;
            }
            for key in old_files.keys() {
                if !new_files.contains_key(key) {
                    self.known.delete(name, &map, key)?;
                    wrote = true;
                }
            }
        }
        Ok(wrote)
    }

    /// Imports what arrived and rebuilds what it touched in `doc` (the model as of the last
    /// sync), moving `positions` with the text around them.
    pub fn apply(&mut self, doc: &mut Document, positions: &mut [Pos]) -> Result<Synced, Error> {
        let anchors: Vec<Anchor> = if self.has_pending() { positions.iter().map(|p| self.anchor(p)).collect() } else { Vec::new() };
        let held = self.link.doc.oplog_vv();
        self.link.import_queued()?;
        let mut out = Synced { arrived: self.link.doc.oplog_vv() != held, ..Synced::default() };
        let inbox = std::mem::take(&mut *lock(&self.inbox));
        if inbox.is_empty() && !self.stale {
            return Ok(out);
        }
        let before = doc.clone();
        out.revisions = self.read_model(doc, inbox, &mut out.notices)?;
        out.changed = !doc.same_content(&before);
        self.synced = doc.clone();
        for (p, a) in positions.iter_mut().zip(&anchors) {
            *p = self.resolve(a, doc);
        }
        Ok(out)
    }

    /// Flushes `doc`'s changes, then imports and applies what arrived.
    pub fn sync(&mut self, doc: &mut Document, step: i64, positions: &mut [Pos]) -> Result<Synced, Error> {
        let wrote = self.flush(doc, step)?;
        let mut s = self.apply(doc, positions)?;
        s.wrote = wrote;
        Ok(s)
    }

    /// Brings what arrived into `doc` (the model as of the last sync), reading in the room's
    /// numbers for revisions and handing the model its own. A failure leaves `doc` as it was.
    fn read_model(&mut self, doc: &mut Document, inbox: Inbox, notices: &mut Vec<Notice>) -> Result<Option<Vec<Option<u32>>>, Error> {
        let nums_before = self.nums.clone();
        let mut view = if nums_before.is_empty() && doc.revisions.is_empty() { doc.clone() } else { revs::to_room(doc, &nums_before).0 };
        let read = catch_unwind(AssertUnwindSafe(|| {
            self.read_inbox(&mut view, inbox, notices)?;
            // With no revision before or now, `view` started as a clone of `doc`, so only what the
            // read replaced can refer to one.
            if nums_before.is_empty() && doc.revisions.is_empty() && self.nums.is_empty() && !refers_anew(doc, &view) {
                return Ok((None, self.dangling));
            }
            let (model, mut dangling) = revs::to_model(&view, &self.nums);
            dangling |= self.dangling;
            if !dangling || self.nums.iter().all(|n| nums_before.binary_search(n).is_ok()) {
                return Ok((Some(model), dangling));
            }
            // A new revision may be one that text read earlier refers to.
            self.reread(&mut view, notices)?;
            let (model, dangling) = revs::to_model(&view, &self.nums);
            Ok((Some(model), dangling))
        }));
        let model = match read {
            Ok(Ok((model, dangling))) => {
                self.dangling = dangling;
                model
            }
            Ok(Err(e)) => {
                self.nums = nums_before;
                return Err(e);
            }
            Err(_) => {
                self.nums = nums_before;
                return Err(Error::Panic);
            }
        };
        self.top_num = self.top_num.into_iter().chain(self.nums.iter().copied()).max();
        self.view = if self.nums.is_empty() { None } else { Some(revs::to_room(model.as_ref().unwrap_or(&view), &self.nums).0) };
        *doc = model.unwrap_or(view);
        Ok((self.nums != nums_before).then(|| revs::shift(&nums_before, &self.nums)))
    }

    fn read_inbox(&mut self, doc: &mut Document, mut inbox: Inbox, notices: &mut Vec<Notice>) -> Result<(), Error> {
        let d = self.link.doc.clone();
        if inbox.meta
            && let Some(v) = d.get_map(META).get(SCHEMA_KEY)
            && let Some(LoroValue::I64(s)) = v.as_value()
            && *s != SCHEMA
        {
            return Err(if *s > SCHEMA { Error::Schema(*s) } else { Error::OlderSchema(*s) });
        }
        let look = Maps::new(&d);
        let reloaded = match inbox.maps.remove(PARTS) {
            Some(keys) => self.read_parts(&d, &look, doc, keys, notices),
            None => BTreeSet::new(),
        };
        let mut texts = inbox.texts;
        let cells: BTreeMap<String, Changes> = texts.extract_if(.., |root, _| table::is_cell_root(root)).collect();
        self.read_texts(&d, &look, doc, &texts, &reloaded)?;
        self.read_tables(&d, &look, doc, &inbox.tables, &cells, notices)?;
        let gone = look.gone.take();
        if !notices.contains(&Notice::TableLoss) && gone.iter().any(|r| self.typed.contains(r) && d.get_text(r.as_str()).len_unicode() > 0) {
            notices.push(Notice::TableLoss);
        }
        if let Some(keys) = inbox.maps.remove(OBJECTS) {
            self.read_held(&d, &look, doc, keys, notices)?;
        }
        for (name, keys) in inbox.maps {
            self.read_map(&d, doc, &name, keys, notices);
        }
        // A read of part of the room cannot tell which placeholder of a table comes first.
        if self.stale || self.repeats || look.repeated.get() || (!look.fresh.borrow().is_empty() && table::repeated(&self.stories)) {
            self.reread(doc, notices)?;
        }
        Ok(())
    }

    /// Rebuilds the tables whose structure changed whole, and the cells whose text changed alone.
    fn read_tables(
        &mut self,
        d: &LoroDoc,
        look: &Maps<'_>,
        doc: &mut Document,
        dirty: &BTreeMap<String, BTreeSet<String>>,
        cells: &BTreeMap<String, Changes>,
        notices: &mut Vec<Notice>,
    ) -> Result<(), Error> {
        if dirty.is_empty() && cells.is_empty() {
            return Ok(());
        }
        for (t, keys) in dirty {
            let map = d.get_map(table::tbl_root(t).as_str());
            for key in keys {
                let entry = map.get(key).as_ref().and_then(entries::read);
                if self.known.arrived(TBL, &format!("{t}|{key}"), entry.as_ref()) {
                    notices.push(Notice::Table);
                }
            }
        }
        let mut lost = false;
        let tables = dirty.keys().map(String::as_str).chain(cells.keys().filter_map(|root| table::table_of_root(root))).collect();
        let places = table::Places::of(&self.stories, tables, cells.keys().map(String::as_str).collect());
        // Outer tables first: reading one reads what is nested in it.
        let mut order: Vec<&String> = dirty.keys().collect();
        order.sort_by_key(|t| places.at_table.get(t.as_str()).map_or(usize::MAX, |p| p.hops.len()));
        for t in order {
            if look.fresh.borrow().contains(t.as_str()) {
                continue;
            }
            let Some(path) = places.at_table.get(t.as_str()) else { continue };
            let Some((story, blocks)) = table::descend(&mut self.stories, doc, path) else { continue };
            let b = path.block;
            if !story.ids.get(b).is_some_and(|i| i.holds(t)) {
                continue;
            }
            let (block, shape) = match look.table(t) {
                Some((table, shape)) => (Block::Table(table), shape),
                None => (Block::Para(Paragraph::new()), TableShape::unshown(t)),
            };
            let mut gone = Vec::new();
            if let Ids::Table(old) = &story.ids[b] {
                old.roots(&mut gone);
            }
            let mut now = Vec::new();
            shape.roots(&mut now);
            let now: HashSet<String> = now.into_iter().collect();
            lost |= gone.iter().any(|r| !now.contains(r) && self.typed.contains(r) && d.get_text(r.as_str()).len_unicode() > 0);
            if *blocks[b] != block {
                blocks[b] = Arc::new(block);
            }
            story.ids[b] = Ids::Table(Box::new(shape));
        }
        // Innermost cells first: a change in a cell moves the blocks under it, not those above.
        let mut order: Vec<(&String, &Changes)> = cells.iter().collect();
        order.sort_by_key(|(root, _)| std::cmp::Reverse(places.at_cell.get(root.as_str()).map_or(0, |(_, hops)| hops.len())));
        for (root, changes) in order {
            let Some(t) = table::table_of_root(root) else { continue };
            if look.fresh.borrow().contains(t) {
                continue;
            }
            let Some((top, hops)) = places.at_cell.get(root.as_str()) else { continue };
            let Some((story, blocks)) = table::descend_hops(&mut self.stories, doc, *top, hops) else { continue };
            if story.root != *root {
                continue;
            }
            let text = d.get_text(root.as_str());
            if text.len_unicode() > self.story_limit {
                return Err(Error::TooBig);
            }
            story.read_changes(&text, blocks, changes, look)?;
        }
        if lost {
            notices.push(Notice::TableLoss);
        }
        Ok(())
    }

    fn read_parts(
        &mut self,
        d: &LoroDoc,
        look: &Maps<'_>,
        doc: &mut Document,
        keys: BTreeSet<String>,
        notices: &mut Vec<Notice>,
    ) -> BTreeSet<StoryRef> {
        let mut reloaded = BTreeSet::new();
        let parts = d.get_map(PARTS);
        for key in keys {
            let Ok(id) = key.parse::<u32>() else { continue };
            let entry = parts.get(&key).as_ref().and_then(entries::read);
            if self.known.arrived(PARTS, &key, entry.as_ref()) {
                notices.push(Notice::Part);
            }
            let story_key = StoryRef::Part(id);
            let Some((kind, body, root)) = entry.as_ref().and_then(read_part) else {
                doc.parts.remove(&id);
                self.stories.remove(&story_key);
                continue;
            };
            let story = self.stories.entry(story_key).or_insert_with(|| Story::new(root.clone()));
            let blocks = if story.root != root || !doc.parts.contains_key(&id) {
                *story = Story::new(root.clone());
                reloaded.insert(story_key);
                story.read_all(&d.get_text(root.as_str()), look)
            } else {
                doc.parts.get(&id).map(|p| p.blocks.clone()).unwrap_or_else(empty_story)
            };
            doc.parts.insert(id, Part { kind, blocks, body });
        }
        reloaded
    }

    fn read_texts(
        &mut self,
        d: &LoroDoc,
        look: &Maps<'_>,
        doc: &mut Document,
        texts: &BTreeMap<String, Changes>,
        reloaded: &BTreeSet<StoryRef>,
    ) -> Result<(), Error> {
        let roots: HashMap<String, StoryRef> = self.stories.iter().map(|(k, s)| (s.root.clone(), *k)).collect();
        for (root, changes) in texts {
            let story_key = match roots.get(root) {
                Some(k) => *k,
                None if root == BODY => StoryRef::Body,
                None => continue,
            };
            if reloaded.contains(&story_key) {
                continue;
            }
            let story = self.stories.entry(story_key).or_insert_with(|| Story::new(root.clone()));
            let text = d.get_text(root.as_str());
            if text.len_unicode() > self.story_limit {
                return Err(Error::TooBig);
            }
            let blocks = match story_key {
                StoryRef::Body => &mut doc.body,
                StoryRef::Part(id) => match doc.parts.get_mut(&id) {
                    Some(p) => &mut p.blocks,
                    None => continue,
                },
            };
            story.read_changes(&text, blocks, changes, look)?;
        }
        Ok(())
    }

    /// Entries of inline objects changed: rebuilds the blocks that hold them.
    fn read_held(
        &mut self,
        d: &LoroDoc,
        look: &Maps<'_>,
        doc: &mut Document,
        keys: BTreeSet<String>,
        notices: &mut Vec<Notice>,
    ) -> Result<(), Error> {
        let map = d.get_map(OBJECTS);
        for key in &keys {
            let entry = map.get(key).as_ref().and_then(entries::read);
            if self.known.arrived(OBJECTS, key, entry.as_ref()) {
                notices.push(Notice::Object);
            }
        }
        let keys: Vec<String> = keys.into_iter().collect();
        for (story_key, story) in self.stories.iter_mut() {
            let blocks = match story_key {
                StoryRef::Body => &mut doc.body,
                StoryRef::Part(id) => match doc.parts.get_mut(id) {
                    Some(p) => &mut p.blocks,
                    None => continue,
                },
            };
            story.read_ids(d, blocks, &keys, look)?;
        }
        Ok(())
    }

    fn read_map(&mut self, d: &LoroDoc, doc: &mut Document, name: &str, keys: BTreeSet<String>, notices: &mut Vec<Notice>) {
        let name: &'static str = match name {
            STYLES => STYLES,
            NUMBERING => NUMBERING,
            SETTINGS => SETTINGS,
            COMMENTS => COMMENTS,
            REVISIONS => REVISIONS,
            REST => REST,
            MEDIA => MEDIA,
            FILES => FILES,
            _ => return,
        };
        let map = d.get_map(name);
        let mut clash = false;
        for key in &keys {
            let entry = map.get(key).as_ref().and_then(entries::read);
            clash |= self.known.arrived(name, key, entry.as_ref());
        }
        if clash {
            notices.push(if matches!(name, MEDIA | FILES) { Notice::Media } else { Notice::Document });
        }
        match name {
            STYLES => doc.styles = Arc::new(parse_of(&map)),
            NUMBERING => {
                let mut n: wordcraft_doc::numbering::Numbering = parse_of(&map);
                n.lane = self.lane;
                doc.numbering = Arc::new(n);
            }
            SETTINGS => doc.settings = parse_of(&map),
            REST => self.read_rest(doc),
            REVISIONS => self.read_revisions(doc),
            COMMENTS => {
                for key in &keys {
                    let Ok(id) = key.parse::<u32>() else { continue };
                    match map.get(key).as_ref().and_then(entries::read).and_then(|e| entries::parse::<Comment>(&e.json)) {
                        Some(c) => doc.comments.insert(id, c),
                        None => doc.comments.remove(&id),
                    };
                }
            }
            _ => {
                let files = if name == MEDIA { &mut doc.media } else { &mut doc.passthrough };
                for key in &keys {
                    let hash = map.get(key).as_ref().and_then(entries::read).and_then(|e| serde_json::from_str::<String>(&e.json).ok());
                    let Some(h) = hash else {
                        files.remove(key);
                        continue;
                    };
                    match self.blobs.by_hash.get(&h) {
                        Some(b) => files.insert(key.clone(), b.clone()),
                        None => {
                            self.blobs.wanted.insert(h);
                            files.remove(key)
                        }
                    };
                }
            }
        }
    }

    fn revision_entries(&self) -> (Vec<Revision>, Vec<u32>) {
        let mut all: Vec<(u32, Revision)> = entries::all(&self.link.doc.get_map(REVISIONS))
            .into_iter()
            .filter_map(|(k, e)| Some((k.parse::<u32>().ok().filter(|n| *n <= revs::MAX_NUMBER)?, entries::parse::<Revision>(&e.json)?)))
            .collect();
        all.sort_by_key(|(n, _)| *n);
        all.into_iter().map(|(n, r)| (r, n)).unzip()
    }

    fn read_revisions(&mut self, doc: &mut Document) {
        let (revisions, nums) = self.revision_entries();
        doc.revisions = revisions;
        self.nums = nums;
    }

    fn read_rest(&self, doc: &mut Document) {
        let rest = entries::join(&entries::all(&self.link.doc.get_map(REST)));
        for name in REST_FIELDS {
            set_rest_field(doc, name, rest.get(name).cloned());
        }
    }

    fn read_files(&mut self, name: &str) -> BTreeMap<String, Arc<Vec<u8>>> {
        let mut out = BTreeMap::new();
        for (key, e) in entries::all(&self.link.doc.get_map(name)) {
            let Ok(h) = serde_json::from_str::<String>(&e.json) else { continue };
            match self.blobs.by_hash.get(&h) {
                Some(b) => {
                    out.insert(key, b.clone());
                }
                None => {
                    self.blobs.wanted.insert(h);
                }
            }
        }
        out
    }

    /// Reads every story again, as a joining copy would.
    fn reread(&mut self, doc: &mut Document, notices: &mut Vec<Notice>) -> Result<(), Error> {
        let d = self.link.doc.clone();
        if self.stories.values().any(|s| d.get_text(s.root.as_str()).len_unicode() > self.story_limit) {
            return Err(Error::TooBig);
        }
        let mut was = Vec::new();
        self.stories.values().for_each(|s| s.collect_roots(&mut was));
        let look = Maps::new(&d);
        self.stories = read_stories(&d, &look, doc);
        self.repeats = look.repeated.get();
        self.stale = false;
        let mut now = Vec::new();
        self.stories.values().for_each(|s| s.collect_roots(&mut now));
        let now: HashSet<String> = now.into_iter().collect();
        let lost = was.iter().any(|r| !now.contains(r) && self.typed.contains(r) && d.get_text(r.as_str()).len_unicode() > 0);
        if lost && !notices.contains(&Notice::TableLoss) {
            notices.push(Notice::TableLoss);
        }
        Ok(())
    }

    /// Reads the whole model from the room, setting up every story.
    fn read_everything(&mut self) -> Document {
        let d = self.link.doc.clone();
        let mut doc = Document::default();
        let look = Maps::new(&d);
        self.stories = read_stories(&d, &look, &mut doc);
        self.repeats = look.repeated.get();
        doc.styles = Arc::new(parse_of(&d.get_map(STYLES)));
        doc.numbering = Arc::new(parse_of(&d.get_map(NUMBERING)));
        doc.settings = parse_of(&d.get_map(SETTINGS));
        for (key, e) in entries::all(&d.get_map(COMMENTS)) {
            if let (Ok(id), Ok(c)) = (key.parse::<u32>(), entries::parse::<Comment>(&e.json).ok_or(())) {
                doc.comments.insert(id, c);
            }
        }
        self.read_rest(&mut doc);
        self.read_revisions(&mut doc);
        doc.media = self.read_files(MEDIA);
        doc.passthrough = self.read_files(FILES);
        for name in [PARTS, OBJECTS, STYLES, NUMBERING, SETTINGS, COMMENTS, REVISIONS, REST, MEDIA, FILES] {
            for (key, e) in entries::all(&d.get_map(name)) {
                self.known.seen(name, &key, &e.json);
            }
        }
        doc
    }

    /// The model read afresh from the room, for checking that it matches the synced one.
    pub fn materialize(&self) -> Document {
        let d = self.link.doc.clone();
        let mut doc = Document::default();
        read_stories(&d, &Maps::new(&d), &mut doc);
        doc.styles = Arc::new(parse_of(&d.get_map(STYLES)));
        doc.numbering = Arc::new(parse_of(&d.get_map(NUMBERING)));
        doc.settings = parse_of(&d.get_map(SETTINGS));
        for (key, e) in entries::all(&d.get_map(COMMENTS)) {
            if let (Ok(id), Ok(c)) = (key.parse::<u32>(), entries::parse::<Comment>(&e.json).ok_or(())) {
                doc.comments.insert(id, c);
            }
        }
        self.read_rest(&mut doc);
        let (revisions, nums) = self.revision_entries();
        doc.revisions = revisions;
        doc = revs::to_model(&doc, &nums).0;
        for (name, files) in [(MEDIA, &mut doc.media), (FILES, &mut doc.passthrough)] {
            for (key, e) in entries::all(&d.get_map(name)) {
                if let Ok(h) = serde_json::from_str::<String>(&e.json)
                    && let Some(b) = self.blobs.by_hash.get(&h)
                {
                    files.insert(key, b.clone());
                }
            }
        }
        doc
    }

    /// The main check: the synced model equals the model read afresh from the room, and each
    /// story's spans add up to its text. Returns what differs.
    pub fn check(&self, doc: &Document) -> Result<(), String> {
        // The next apply reads the room again; until then the model is behind it.
        if self.stale {
            return Ok(());
        }
        for story in self.stories.values() {
            let len = self.link.doc.get_text(story.root.as_str()).len_unicode();
            if story.len() != len {
                return Err(format!("story {} spans {} scalars, its text {len}", story.root, story.len()));
            }
            table::check_story(&self.link.doc, story)?;
        }
        let fresh = self.materialize();
        if fresh.same_content(doc) {
            return Ok(());
        }
        Err(describe_difference(&fresh, doc))
    }

    /// Hands the content of a picture or file the room refers to.
    pub fn add_blob(&mut self, bytes: Vec<u8>) -> String {
        let bytes = Arc::new(bytes);
        let h = self.blobs.hash_of(&bytes);
        self.blobs.uploads.retain(|u| *u != h);
        if self.blobs.wanted.remove(&h) {
            let mut inbox = lock(&self.inbox);
            for name in [MEDIA, FILES] {
                let keys: Vec<String> = entries::all(&self.link.doc.get_map(name))
                    .into_iter()
                    .filter(|(_, e)| serde_json::from_str::<String>(&e.json).is_ok_and(|x| x == h))
                    .map(|(k, _)| k)
                    .collect();
                if !keys.is_empty() {
                    inbox.maps.entry(name.to_string()).or_default().extend(keys);
                }
            }
        }
        h
    }

    /// Content this replica holds that others may not have yet, to upload by hash.
    pub fn take_uploads(&mut self) -> Vec<(String, Arc<Vec<u8>>)> {
        let hashes = std::mem::take(&mut self.blobs.uploads);
        hashes.into_iter().filter_map(|h| self.blobs.by_hash.get(&h).map(|b| (h, b.clone()))).collect()
    }

    /// Content the room refers to that this replica lacks, by hash.
    pub fn wanted(&self) -> Vec<String> {
        self.blobs.wanted.iter().cloned().collect()
    }

    /// Deletes the table and object entries no text of the room refers to any more, which
    /// otherwise stay for good. Returns how many. An entry is the only copy of what its
    /// placeholder stood for, so an Undo or Redo that brings a placeholder back needs it: this
    /// does nothing while this replica holds an Undo or Redo step, and the host must call it
    /// only when nobody else could still undo what removed one (alone in the room, after a
    /// save).
    pub fn collect_orphans(&mut self) -> Result<usize, Error> {
        if self.undo.can_undo() || self.undo.can_redo() {
            return Ok(0);
        }
        let d = self.link.doc.clone();
        let mut todo = vec![BODY.to_string()];
        todo.extend(entries::all(&d.get_map(PARTS)).values().filter_map(read_part).map(|(_, _, root)| root));
        let (mut tables, mut objects) = (BTreeSet::new(), BTreeSet::new());
        while let Some(root) = todo.pop() {
            for seg in d.get_text(root.as_str()).to_delta() {
                let TextDelta::Insert { attributes: Some(a), .. } = seg else { continue };
                if let Some(LoroValue::String(id)) = a.get(K_TABLE)
                    && table::valid_id(id)
                    && tables.insert(id.to_string())
                {
                    todo.extend(table::roots_of(&d, id));
                }
                if let Some(LoroValue::String(id)) = a.get(K_OBJECT) {
                    objects.insert(id.to_string());
                }
            }
        }
        let mut removed = 0;
        let map = d.get_map(OBJECTS);
        for key in entries::all(&map).into_keys().filter(|k| !objects.contains(k)) {
            self.known.delete(OBJECTS, &map, &key)?;
            removed += 1;
        }
        let names: Vec<String> = match d.get_value() {
            LoroValue::Map(m) => m.keys().cloned().collect(),
            _ => Vec::new(),
        };
        let stale: BTreeSet<String> = names
            .iter()
            .filter(|n| n.starts_with("tbl:"))
            .filter_map(|n| table::table_of_root(n))
            .filter(|t| !tables.contains(*t))
            .map(str::to_string)
            .collect();
        for t in stale {
            let mut cleared = false;
            for root in table::roots_of(&d, &t) {
                let text = d.get_text(root.as_str());
                let len = text.len_unicode();
                if len > 0 {
                    text.delete(0, len).map_err(Error::loro)?;
                    cleared = true;
                }
            }
            let map = d.get_map(table::tbl_root(&t).as_str());
            for key in entries::all(&map).into_keys() {
                map.delete(&key).map_err(Error::loro)?;
                cleared = true;
            }
            for name in [table::rows_root(&t), table::cols_root(&t)] {
                let l = d.get_movable_list(name.as_str());
                let n = l.len();
                if n > 0 {
                    l.delete(0, n).map_err(Error::loro)?;
                    cleared = true;
                }
            }
            removed += usize::from(cleared);
        }
        if removed > 0 {
            d.set_next_commit_origin(ASIDE_ORIGIN);
            d.commit();
        }
        Ok(removed)
    }

    /// The cells of the room that hold text no table of the model shows (removed from under
    /// whoever typed there): their roots and text. For tests and for support.
    pub fn hidden_cell_text(&self) -> Vec<(String, String)> {
        let mut live = Vec::new();
        for story in self.stories.values() {
            story.collect_roots(&mut live);
        }
        let live: BTreeSet<String> = live.into_iter().collect();
        let LoroValue::Map(all) = self.link.doc.get_value() else { return Vec::new() };
        let mut out = Vec::new();
        for name in all.keys().filter(|n| table::is_cell_root(n)) {
            let text = self.link.doc.get_text(name.as_str());
            if text.len_unicode() > 0 && !live.contains(name.as_str()) {
                out.push((name.to_string(), text.to_string().replace('\u{2029}', "/")));
            }
        }
        out
    }

    /// Keeps only the newest `steps` of this replica's changes undoable (a room keeps
    /// [`MAX_UNDO_STEPS`]). For hosts with less memory, and for tests of the cap.
    pub fn set_undo_limit(&mut self, steps: usize) {
        self.undo.set_max_undo_steps(steps.min(MAX_UNDO_STEPS));
    }

    /// Refuses (stopping co-editing) stories longer than `chars` read from the room.
    pub fn set_story_limit(&mut self, chars: usize) {
        self.story_limit = chars.min(MAX_STORY_CHARS);
    }

    /// Whether the room has anything this replica could undo.
    pub fn can_undo(&self) -> bool {
        self.undo.can_undo()
    }

    /// Undoes this replica's changes made as undo step `step` or later (steps count up), then
    /// rebuilds `doc`. Returns the earliest step whose changes were undone: an earlier one than
    /// `step` when the later ones had nothing left to undo (others had changed or removed all of
    /// it).
    pub fn undo(&mut self, doc: &mut Document, step: i64, positions: &mut [Pos]) -> Result<Option<i64>, Error> {
        self.flush(doc, step)?;
        self.travel(doc, step..i64::MAX, positions, true)
    }

    /// Redoes the changes undone of the steps in `steps`, after writing what `doc` changed as
    /// part of step `step`, then rebuilds `doc`. Returns the latest step redone.
    pub fn redo(&mut self, doc: &mut Document, step: i64, steps: Range<i64>, positions: &mut [Pos]) -> Result<Option<i64>, Error> {
        self.flush(doc, step)?;
        self.travel(doc, steps, positions, false)
    }

    /// Leaves everything the room could redo now out of every later redo: the session dropped
    /// its Redo.
    pub fn forget_redo(&mut self) {
        self.redo_dead = self.undo.redo_count();
    }

    fn travel(&mut self, doc: &mut Document, steps: Range<i64>, positions: &mut [Pos], back: bool) -> Result<Option<i64>, Error> {
        let anchors: Vec<Anchor> = positions.iter().map(|p| self.anchor(p)).collect();
        lock(&self.popped).clear();
        self.capture.store(true, Ordering::Relaxed);
        let result = (|| -> Result<(), Error> {
            loop {
                let top = if back { self.undo.top_undo_value() } else { self.undo.top_redo_value() };
                let Some(LoroValue::I64(v)) = top else { return Ok(()) };
                if !steps.contains(&v) || (!back && self.undo.redo_count() <= self.redo_dead) {
                    return Ok(());
                }
                let did = if back { self.undo.undo() } else { self.undo.redo() }.map_err(Error::loro)?;
                let left = if back { self.undo.can_undo() } else { self.undo.can_redo() };
                if !did && !left {
                    return Ok(());
                }
            }
        })();
        self.capture.store(false, Ordering::Relaxed);
        result?;
        let popped = std::mem::take(&mut *lock(&self.popped));
        let inbox = std::mem::take(&mut *lock(&self.inbox));
        if !inbox.is_empty() {
            let mut notices = Vec::new();
            self.read_model(doc, inbox, &mut notices)?;
            self.synced = doc.clone();
            for (p, a) in positions.iter_mut().zip(&anchors) {
                *p = self.resolve(a, doc);
            }
        }
        Ok(if back { popped.iter().copied().min() } else { popped.iter().copied().max() })
    }

    /// Holds `p` (a position in the synced model) so [`Replica::resolve`] finds it after changes.
    pub fn anchor(&self, p: &Pos) -> Anchor {
        let mut a = Anchor { story: p.story, cursor: None, inner: Vec::new(), off: p.off, was: p.clone(), cell: None };
        let Some(story) = self.stories.get(&p.story) else { return a };
        let Some(&top) = p.path.0.first() else { return a };
        let top = top as usize;
        let blocks = match p.story {
            StoryRef::Body => &self.synced.body,
            StoryRef::Part(id) => match self.synced.parts.get(&id) {
                Some(part) => &part.blocks,
                None => return a,
            },
        };
        let Some(block) = blocks.get(top) else { return a };
        let start = story.block_start(top);
        let text = self.link.doc.get_text(story.root.as_str());
        let at = match (&**block, p.path.0.len()) {
            (Block::Para(para), 1) => {
                let off = para.clamp(p.off);
                start + para.text[..off].chars().count()
            }
            _ => {
                a.inner = p.path.0[1..].to_vec();
                if let [_, r, c, rest @ ..] = p.path.0.as_slice()
                    && let Some(Ids::Table(shape)) = story.ids.get(top)
                    && let Some(cell) = shape.rows.get(*r as usize).and_then(|row| row.cells.get(*c as usize))
                {
                    a.cell = self.link.doc.get_text(cell.story.root.as_str()).get_cursor(0, Side::Left).map(|cur| (cur, rest.to_vec()));
                }
                start
            }
        };
        a.cursor = text.get_cursor(at, Side::Left);
        a
    }

    /// Where an anchored position is now in `doc` (the synced model).
    pub fn resolve(&self, a: &Anchor, doc: &Document) -> Pos {
        let fallback = || doc.clamp(&a.was);
        let Some(cursor) = &a.cursor else { return fallback() };
        let Some(story) = self.stories.get(&a.story) else { return fallback() };
        let Ok(q) = self.link.doc.get_cursor_pos(cursor) else { return fallback() };
        let (b, start) = story.block_at(q.current.pos);
        let blocks = match a.story {
            StoryRef::Body => &doc.body,
            StoryRef::Part(id) => match doc.parts.get(&id) {
                Some(part) => &part.blocks,
                None => return fallback(),
            },
        };
        let pos = match blocks.get(b).map(|x| &**x) {
            Some(Block::Para(para)) => {
                let k = q.current.pos.saturating_sub(start);
                let off = para.text.char_indices().nth(k).map(|(i, _)| i).unwrap_or(para.text.len());
                Pos { story: a.story, path: Path::top(b), off }
            }
            Some(Block::Table(_)) if !a.inner.is_empty() => {
                let mut path = vec![b as u32];
                let moved = a.cell.as_ref().and_then(|(cur, rest)| {
                    let ContainerID::Root { name, .. } = &cur.container else { return None };
                    let Some(Ids::Table(shape)) = story.ids.get(b) else { return None };
                    shape.rows.iter().enumerate().find_map(|(r, row)| {
                        row.cells.iter().position(|c| c.story.root == name.as_str()).map(|c| {
                            let mut tail = vec![r as u32, c as u32];
                            tail.extend_from_slice(rest);
                            tail
                        })
                    })
                });
                match moved {
                    Some(tail) => path.extend(tail),
                    None => path.extend_from_slice(&a.inner),
                }
                Pos { story: a.story, path: Path(path), off: a.off }
            }
            _ => Pos { story: a.story, path: Path::top(b), off: 0 },
        };
        doc.clamp(&pos)
    }

    /// The stable form of a position, for presence.
    pub(crate) fn spot(&self, p: &Pos) -> Option<Spot> {
        let a = self.anchor(p);
        Some(Spot { cursor: a.cursor?.encode(), inner: a.inner, off: a.off, cell: a.cell.map(|(cursor, _)| cursor.encode()) })
    }

    /// The position a [`Replica::spot`] stands for now.
    pub(crate) fn spot_pos(&self, spot: Spot) -> Option<Pos> {
        let Spot { cursor, inner, off, cell } = spot;
        let cursor = Cursor::decode(&cursor).ok()?;
        let ContainerID::Root { name, .. } = &cursor.container else { return None };
        let story = *self.stories.iter().find(|(_, s)| s.root == name.as_str())?.0;
        let cell = match cell {
            Some(bytes) => Some((Cursor::decode(&bytes).ok()?, inner.get(2..)?.to_vec())),
            None => None,
        };
        let a = Anchor { story, cursor: Some(cursor), inner, off, was: Pos { story, path: Path::top(0), off: 0 }, cell };
        Some(self.resolve(&a, &self.synced))
    }
}

/// A table as rows of `span/text` per cell, for a message that fits on a screen.
fn summary(b: &Block) -> String {
    let Block::Table(t) = b else { return format!("{b:?}") };
    let cell = |c: &wordcraft_doc::Cell| {
        let text: Vec<String> = c
            .blocks
            .iter()
            .map(|b| match &**b {
                Block::Para(p) => p.text.clone(),
                Block::Table(_) => "<table>".into(),
            })
            .collect();
        format!("{}{:?}:{}", c.props.span, c.props.vmerge, text.join("/"))
    };
    let rows: Vec<String> = t
        .rows
        .iter()
        .map(|r| format!("[{}|gb{} ga{}]", r.cells.iter().map(cell).collect::<Vec<_>>().join(" "), r.props.grid_before, r.props.grid_after))
        .collect();
    format!("grid {:?} rows {}", t.grid, rows.join(" "))
}

fn describe_difference(fresh: &Document, doc: &Document) -> String {
    if fresh.body.len() != doc.body.len() {
        return format!("body has {} blocks in the room, {} in the model", fresh.body.len(), doc.body.len());
    }
    for (i, (a, b)) in fresh.body.iter().zip(&doc.body).enumerate() {
        if a != b {
            if let (Block::Table(x), Block::Table(y)) = (&**a, &**b) {
                let (sa, sb) = (summary(a), summary(b));
                if sa != sb || x.props != y.props {
                    return format!("body table {i} differs:\n room:  {sa}\n model: {sb}");
                }
            }
            return format!("body block {i} differs:\n room:  {a:?}\n model: {b:?}");
        }
    }
    if fresh.parts.len() != doc.parts.len() {
        return format!("{} parts in the room, {} in the model", fresh.parts.len(), doc.parts.len());
    }
    for (id, p) in &fresh.parts {
        match doc.parts.get(id) {
            Some(q) if q.kind == p.kind && q.body == p.body && q.blocks == p.blocks => {}
            Some(q) => {
                for (i, (a, b)) in p.blocks.iter().zip(&q.blocks).enumerate() {
                    if a != b {
                        return format!("part {id} block {i} differs:\n room:  {a:?}\n model: {b:?}");
                    }
                }
                return format!("part {id} differs ({} blocks in the room, {} in the model)", p.blocks.len(), q.blocks.len());
            }
            None => return format!("part {id} is only in the room"),
        }
    }
    let fields: [(&str, bool); 12] = [
        ("styles", fresh.styles != doc.styles),
        ("numbering", fresh.numbering != doc.numbering),
        ("settings", fresh.settings != doc.settings),
        ("comments", fresh.comments != doc.comments),
        ("revisions", fresh.revisions != doc.revisions),
        ("lastSection", fresh.last_section != doc.last_section),
        ("core", fresh.core != doc.core),
        ("sources", fresh.sources != doc.sources),
        ("customProps", fresh.custom_props != doc.custom_props),
        ("separators", fresh.footnote_separators != doc.footnote_separators || fresh.endnote_separators != doc.endnote_separators),
        ("glossary", fresh.glossary != doc.glossary),
        ("media", fresh.media != doc.media || fresh.passthrough != doc.passthrough),
    ];
    let differing: Vec<&str> = fields.iter().filter(|(_, d)| *d).map(|(n, _)| *n).collect();
    format!("the room and the model differ in: {}", differing.join(", "))
}
