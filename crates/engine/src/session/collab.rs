//! Real-time co-editing of an open document (plan 4.4). A document in a room keeps a
//! [`Replica`] beside its model, found by the document's id so that switching documents never
//! writes one document into another's room.
//!
//! [`Session::collab_sync`] runs where nothing is half done: after each top-level command, after
//! a restore, when a document is replaced, and whenever the host passes bytes in or ticks. It
//! writes what the model changed (tagged with the undo step it belongs to), then imports and
//! applies what arrived, unless a command is running or an [`EditSnapshot`](super::EditSnapshot)
//! is alive: restoring it would also take back what arrived, and what it takes back need never
//! reach the room (nor clear the room's Redo). An apply makes no undo step, moves
//! every held position with the text around it, and a failure in it leaves the model as it was
//! and stops co-editing that document.
//!
//! While a document is in a room, Undo and Redo take back this person's own changes through the
//! room ([`Replica::undo`]): the snapshot history keeps labels, selections and the bookkeeping a
//! failed command is rolled back with. Its documents come back only where they are what the room
//! gave back, or where nothing arrived since the step, so Undo alone in a room is snapshot Undo.

use std::collections::BTreeMap;
use std::sync::Arc;

use wordcraft_collab::{Error, Notice, Replica};
use wordcraft_doc::{Document, Pos, StoryRef};

use super::Session;

pub use wordcraft_collab::{Caret, Link};

/// Why an edit is refused in a room this person may only read.
pub const COLLAB_READ_ONLY: &str = "You can view this document but not edit it in this room.";

/// How many undo steps remember whether anything arrived since their snapshot.
const MAX_STAMPS: usize = 4096;

/// Told once when the room refers to pictures or files this copy has not been handed yet.
const MEDIA_MISSING: &str = "Some pictures or files in this document have not arrived yet; they appear once they do.";

/// Why a room stopped, as a person is told.
#[derive(Clone, Debug, PartialEq)]
pub enum StopReason {
    /// The room was written by a newer WordCraft whose schema this one can't read.
    NewerSchema(i64),
    /// The room was written by an older WordCraft whose layout this one no longer reads.
    OlderSchema(i64),
    /// The room refused a change or something inside co-editing failed; the text is for support.
    Internal(String),
}

/// Something to tell the person co-editing. The interface renders each kind in the person's
/// language; [`RoomMessage::english`] is the same text for hosts with no catalog.
#[derive(Clone, Debug, PartialEq)]
pub enum RoomMessage {
    /// Two people changed the same thing at once and one change was dropped.
    Dropped(Notice),
    /// Pictures or files the document refers to have not arrived.
    MediaMissing,
    /// Co-editing stopped; this copy is kept as it was.
    Stopped(StopReason),
}

impl RoomMessage {
    pub fn english(&self) -> String {
        match self {
            RoomMessage::Dropped(n) => n.message().to_string(),
            RoomMessage::MediaMissing => MEDIA_MISSING.to_string(),
            RoomMessage::Stopped(StopReason::NewerSchema(v)) => {
                format!("Co-editing stopped: the room was written by a newer WordCraft (schema {v}). Your copy is kept as it was.")
            }
            RoomMessage::Stopped(StopReason::OlderSchema(v)) => {
                format!("Co-editing stopped: the room was written by an older WordCraft (schema {v}). Your copy is kept as it was.")
            }
            RoomMessage::Stopped(StopReason::Internal(why)) => format!("Co-editing stopped: {why}. Your copy is kept as it was."),
        }
    }
}

/// Another person in the room: who they are, and where their caret was when they last said.
#[derive(Clone, Debug, PartialEq)]
pub struct Participant {
    pub id: String,
    pub name: String,
    pub color: [u8; 3],
    presence: Vec<u8>,
}

/// Another person's caret and selection in the open document, for drawing.
#[derive(Clone, Debug, PartialEq)]
pub struct RemoteCaret {
    pub name: String,
    pub color: [u8; 3],
    pub head: Pos,
    pub anchor: Pos,
}

/// Longest participant name kept: a peer's own claim, shown and announced as is.
const MAX_NAME_CHARS: usize = 64;

/// Someone coming or going in the open document's room, for a screen reader (what the canvas
/// draws for sighted people, carets with names, has no text of its own).
#[derive(Clone, Debug, PartialEq)]
pub enum PresenceEvent {
    /// Another person joined; `paragraph` is the 1-based body paragraph their caret is in, when
    /// it is known.
    Joined {
        name: String,
        paragraph: Option<usize>,
    },
    Left {
        name: String,
    },
}

pub(crate) struct CoEdit {
    doc: u64,
    replica: Replica,
    stopped: Option<String>,
    read_only: bool,
    participants: Vec<Participant>,
    /// The room refers to content this replica lacks, and people were told.
    missing: bool,
}

/// The session's rooms, and the main check's switch.
#[derive(Default)]
pub(crate) struct Collab {
    rooms: Vec<CoEdit>,
    /// The number the next undo step's changes are tagged with in a room.
    next_step: i64,
    /// How many times changes from elsewhere arrived, shown in the model or not.
    remote: u64,
    /// For each undo step, `remote` when its undo or redo snapshot was taken: while nothing has
    /// arrived since, that snapshot is exactly what Undo or Redo must give back.
    stamps: BTreeMap<i64, u64>,
    /// Cloned into every edit snapshot: while one is alive, nothing from the room is applied.
    hold: Arc<()>,
    /// Run the main check after every flush and apply, collecting what it finds.
    pub(crate) verify: bool,
    pub(crate) violations: Vec<String>,
    /// What people should be told: changes dropped where two met, co-editing stopping.
    messages: Vec<RoomMessage>,
    presence_events: Vec<PresenceEvent>,
    new_people: Vec<String>,
    #[cfg(test)]
    panic_on_violation: bool,
}

impl Collab {
    pub(crate) fn hold(&self) -> Arc<()> {
        self.hold.clone()
    }

    fn held(&self) -> bool {
        Arc::strong_count(&self.hold) > 1
    }

    pub(crate) fn next_step(&mut self) -> i64 {
        self.next_step += 1;
        self.stamp(self.next_step);
        self.next_step
    }

    /// Notes that step `step`'s snapshot was taken now. Only the newest steps are kept: an older
    /// one's Undo takes the room's result, as when something arrived since.
    fn stamp(&mut self, step: i64) {
        if self.rooms.is_empty() {
            return;
        }
        self.stamps.insert(step, self.remote);
        while self.stamps.len() > MAX_STAMPS {
            self.stamps.pop_first();
        }
    }
}

impl Session {
    fn room(&self) -> Option<&CoEdit> {
        self.collab.rooms.iter().find(|c| c.doc == self.document_id)
    }

    fn room_index(&self) -> Option<usize> {
        self.collab.rooms.iter().position(|c| c.doc == self.document_id)
    }

    /// Whether the open document is in a room.
    pub fn collab_active(&self) -> bool {
        self.room().is_some_and(|c| c.stopped.is_none())
    }

    /// Why co-editing of the open document stopped, when it has.
    pub fn collab_stopped(&self) -> Option<&str> {
        self.room().and_then(|c| c.stopped.as_deref())
    }

    /// Starts a room from the open document: writes all of it into `link`'s empty document. Only
    /// one person seeds a room (D6); the others join it. Markup kept from the file as it was read
    /// is dropped, so every copy of the room writes the same file, and Undo starts afresh.
    pub fn collab_seed(&mut self, link: Link) -> Result<(), String> {
        if self.room().is_some() {
            return Err("This document is already co-edited.".into());
        }
        let mut replica = Replica::new(link);
        replica.seed(&self.doc).map_err(|e| e.to_string())?;
        self.doc.kept = Default::default();
        self.doc.id_lane = lane_of(replica.peer());
        Arc::make_mut(&mut self.doc.numbering).lane = self.doc.id_lane;
        replica.set_lane(self.doc.id_lane);
        self.reset_history();
        self.collab.rooms.push(CoEdit { doc: self.document_id, replica, stopped: None, read_only: false, participants: Vec::new(), missing: false });
        self.verify_room("seed");
        Ok(())
    }

    /// Opens the document a room holds in place of the open one, as Open does. What `link` has
    /// received is read now; what it receives later arrives at the next sync.
    pub fn collab_join(&mut self, link: Link) -> Result<(), String> {
        if self.room().is_some() {
            return Err("This document is already co-edited.".into());
        }
        let (mut replica, mut doc) = Replica::join(link).map_err(|e| e.to_string())?;
        doc.id_lane = lane_of(replica.peer());
        Arc::make_mut(&mut doc.numbering).lane = doc.id_lane;
        replica.set_lane(doc.id_lane);
        self.set_document(doc);
        self.dirty = false;
        self.collab.rooms.push(CoEdit { doc: self.document_id, replica, stopped: None, read_only: false, participants: Vec::new(), missing: false });
        self.note_missing();
        self.verify_room("join");
        Ok(())
    }

    /// The byte side of the open document's replica, for a host to pass bytes in and out.
    pub fn collab_link(&self) -> Option<Link> {
        self.room().map(|c| c.replica.link().clone())
    }

    /// Passes an update or snapshot from the room to the open document's replica and syncs.
    pub fn collab_receive(&mut self, bytes: &[u8]) {
        if let Some(c) = self.room() {
            c.replica.link().receive(bytes);
        }
        self.collab_sync();
    }

    /// This person's changes that the room has not been given yet.
    pub fn collab_take_local(&mut self) -> Option<Vec<u8>> {
        self.collab_sync();
        self.room().and_then(|c| c.replica.link().take_local())
    }

    /// Pictures and files this replica holds that others may lack, to upload by content hash.
    pub fn collab_uploads(&mut self) -> Vec<(String, Arc<Vec<u8>>)> {
        let Some(i) = self.room_index() else { return Vec::new() };
        self.collab.rooms[i].replica.take_uploads()
    }

    /// Content hashes the room refers to that this replica lacks, to download.
    pub fn collab_wanted(&self) -> Vec<String> {
        self.room().map(|c| c.replica.wanted()).unwrap_or_default()
    }

    /// Removes the table and object entries of the room that no text refers to, when this person
    /// has nothing to undo or redo. The host calls it only when this person is alone in the room:
    /// someone else's Undo could still bring such an entry's placeholder back. Returns how many
    /// went.
    pub fn collab_collect_orphans(&mut self) -> usize {
        let Some(i) = self.room_index() else { return 0 };
        self.collab.rooms[i].replica.collect_orphans().unwrap_or(0)
    }

    /// Hands a downloaded picture or file to the replica, and syncs so it reaches the model.
    pub fn collab_add_blob(&mut self, bytes: Vec<u8>) {
        if let Some(i) = self.room_index() {
            self.collab.rooms[i].replica.add_blob(bytes);
        }
        self.collab_sync();
    }

    /// Changes from the room still arrive; this person can't change the document.
    pub fn collab_set_read_only(&mut self, on: bool) {
        if let Some(i) = self.room_index() {
            self.collab.rooms[i].read_only = on;
        }
    }

    pub fn collab_read_only(&self) -> bool {
        self.room().is_some_and(|c| c.read_only)
    }

    /// Takes the open document out of its room. It stays open with what it holds, and Undo works
    /// on snapshots again from here on.
    pub fn collab_leave(&mut self) {
        let id = self.document_id;
        self.collab.rooms.retain(|c| c.doc != id);
        self.reset_history();
    }

    /// This person's caret and selection, as presence bytes for the room.
    pub fn collab_presence(&self) -> Option<Vec<u8>> {
        let c = self.room()?;
        Some(c.replica.presence(&self.sel.focus, &self.sel.anchor))
    }

    /// Notes another person's details and presence bytes.
    pub fn collab_set_participant(&mut self, id: &str, name: &str, color: [u8; 3], presence: &[u8]) {
        let Some(i) = self.room_index() else { return };
        let list = &mut self.collab.rooms[i].participants;
        let p = Participant { id: id.to_string(), name: name.chars().take(MAX_NAME_CHARS).collect(), color, presence: presence.to_vec() };
        match list.iter_mut().find(|q| q.id == id) {
            Some(q) => *q = p,
            None => {
                list.push(p);
                self.collab.new_people.push(id.to_string());
            }
        }
    }

    pub fn collab_remove_participant(&mut self, id: &str) {
        if let Some(i) = self.room_index() {
            let list = &mut self.collab.rooms[i].participants;
            if let Some(at) = list.iter().position(|p| p.id == id) {
                let gone = list.remove(at);
                self.collab.new_people.retain(|n| n != id);
                self.collab.presence_events.push(PresenceEvent::Left { name: gone.name });
            }
        }
    }

    /// Who joined or left since the last call, with where a newcomer's caret is. A person is
    /// announced once their caret has arrived, so the place is known.
    pub fn collab_take_presence_events(&mut self) -> Vec<PresenceEvent> {
        let waiting = std::mem::take(&mut self.collab.new_people);
        let mut still = Vec::new();
        for id in waiting {
            let Some(c) = self.room() else { break };
            let Some(p) = c.participants.iter().find(|p| p.id == id) else { continue };
            match c.replica.caret(&p.presence) {
                Some(caret) => {
                    let paragraph =
                        (caret.head.story == wordcraft_doc::StoryRef::Body).then_some(caret.head.path.0.first().map(|b| *b as usize + 1)).flatten();
                    let event = PresenceEvent::Joined { name: p.name.clone(), paragraph };
                    self.collab.presence_events.push(event);
                }
                None => still.push(id),
            }
        }
        self.collab.new_people = still;
        std::mem::take(&mut self.collab.presence_events)
    }

    /// The other people's carets in the open document, where they are now.
    pub fn collab_carets(&self) -> Vec<RemoteCaret> {
        let Some(c) = self.room() else { return Vec::new() };
        c.participants
            .iter()
            .filter_map(|p| {
                let caret = c.replica.caret(&p.presence)?;
                Some(RemoteCaret { name: p.name.clone(), color: p.color, head: caret.head, anchor: caret.anchor })
            })
            .collect()
    }

    /// The undo step the model's changes belong to now: none (0) before the first.
    fn collab_step(&self) -> i64 {
        self.history.last().map_or(0, |u| u.step)
    }

    /// Writes the model's changes so far as part of the newest undo step, before a new step
    /// starts: so each step's changes stay its own in the room's history. While Redo is on
    /// offer, changes are no step's (a save's stamps): the room's Redo stays on offer too.
    pub(super) fn collab_boundary(&mut self, doc: Option<&Document>) {
        let step = self.collab_step();
        let Some(i) = self.room_index() else { return };
        if self.collab.held() {
            return;
        }
        let c = &mut self.collab.rooms[i];
        if c.stopped.is_some() || c.read_only {
            return;
        }
        let doc = doc.unwrap_or(&self.doc);
        c.replica.aim(&self.sel.focus);
        let done = if self.redo.is_empty() { c.replica.flush(doc, step) } else { c.replica.flush_aside(doc) };
        if let Err(e) = done {
            self.stop_room(i, &e);
        }
    }

    /// Flushes the open document's changes and applies what arrived, where that is safe now.
    pub fn collab_sync(&mut self) {
        if self.run_depth > 0 {
            return;
        }
        let ids: Vec<u64> = std::iter::once(self.document_id).chain(self.others.iter().map(|d| d.document_id)).collect();
        self.collab.rooms.retain(|c| ids.contains(&c.doc));
        let Some(i) = self.room_index() else { return };
        if self.collab.rooms[i].stopped.is_some() || self.collab.held() {
            return;
        }
        let step = self.collab_step();
        if !self.collab.rooms[i].read_only {
            let replica = &mut self.collab.rooms[i].replica;
            replica.aim(&self.sel.focus);
            let done = if self.redo.is_empty() { replica.flush(&self.doc, step) } else { replica.flush_aside(&self.doc) };
            match done {
                Ok(true) => self.verify_room("flush"),
                Ok(false) => {}
                Err(e) => return self.stop_room(i, &e),
            }
        }
        if !self.collab.rooms[i].replica.has_pending() {
            return;
        }
        let mut positions = self.held_positions();
        let mut doc = self.doc.clone();
        match self.collab.rooms[i].replica.apply(&mut doc, &mut positions) {
            Ok(s) => {
                if s.arrived || s.changed {
                    self.collab.remote += 1;
                }
                if s.changed {
                    self.take_remote(doc, positions);
                }
                if let Some(moved) = &s.revisions
                    && let Some(m) = self.pending_move.as_mut()
                {
                    match moved.get(m.rev as usize).copied().flatten() {
                        Some(now) => m.rev = now,
                        None => self.pending_move = None,
                    }
                }
                self.collab.messages.extend(s.notices.into_iter().map(|n: Notice| RoomMessage::Dropped(n)));
                self.note_missing();
                self.verify_room("apply");
            }
            Err(e) => self.stop_room(i, &e),
        }
    }

    /// Makes `doc`, the model with changes from elsewhere, the open document's: no undo step,
    /// and the positions the session holds where the text around them went.
    fn take_remote(&mut self, doc: Document, positions: Vec<Pos>) {
        self.doc = doc;
        self.put_positions(positions);
        self.column = None;
        self.widened = None;
        self.member = None;
        self.clamp_selection();
        self.rev = self.rev.wrapping_add(1);
    }

    /// Tells people once when the open document refers to content that has not arrived.
    fn note_missing(&mut self) {
        let Some(i) = self.room_index() else { return };
        let c = &mut self.collab.rooms[i];
        let missing = !c.replica.wanted().is_empty();
        if missing && !c.missing {
            self.collab.messages.push(RoomMessage::MediaMissing);
        }
        c.missing = missing;
    }

    fn stop_room(&mut self, i: usize, e: &Error) {
        let why = e.to_string();
        if let Some(c) = self.collab.rooms.get_mut(i) {
            c.stopped = Some(why.clone());
            if matches!(e, Error::Schema(_) | Error::OlderSchema(_)) {
                c.read_only = true;
            }
        }
        let reason = match e {
            Error::Schema(v) => StopReason::NewerSchema(*v),
            Error::OlderSchema(v) => StopReason::OlderSchema(*v),
            _ => StopReason::Internal(why),
        };
        self.collab.messages.push(RoomMessage::Stopped(reason));
    }

    /// Undoes the newest undo step through the room: this person's changes in it, not what
    /// others did since. The snapshot history keeps its labels and selections.
    pub(super) fn collab_undo(&mut self) -> Option<bool> {
        let i = self.room_index()?;
        if self.collab.rooms[i].stopped.is_some() {
            return None;
        }
        Some(self.collab_travel(i, true))
    }

    pub(super) fn collab_redo(&mut self) -> Option<bool> {
        let i = self.room_index()?;
        if self.collab.rooms[i].stopped.is_some() {
            return None;
        }
        Some(self.collab_travel(i, false))
    }

    /// When the room put the document back to what the step's snapshot holds (nobody else
    /// changed it meanwhile), the session goes back exactly as snapshot Undo does, to the
    /// snapshot itself; otherwise every position it holds follows the text instead.
    fn collab_travel(&mut self, i: usize, back: bool) -> bool {
        let list = if back { &self.history } else { &self.redo };
        let Some(first) = list.last().map(|u| u.step) else { return false };
        if self.collab.rooms[i].read_only {
            return false;
        }
        let below: Vec<i64> = list.iter().rev().skip(1).map(|u| u.step).collect();
        let until = if back { i64::MAX } else { below.first().copied().unwrap_or(i64::MAX) };
        let now = self.collab_step();
        let mut positions = self.held_positions();
        let mut doc = self.doc.clone();
        let replica = &mut self.collab.rooms[i].replica;
        replica.aim(&self.sel.focus);
        if back && self.redo.is_empty() {
            // Nothing is left to redo here, so nothing the room could redo is anyone's step: a
            // step that changed nothing dropped Redo without dropping the room's.
            replica.forget_redo();
        }
        let done = if back { replica.undo(&mut doc, first, &mut positions) } else { replica.redo(&mut doc, now, first..until, &mut positions) };
        let reached = match done {
            Ok(r) => r,
            Err(e) => {
                self.stop_room(i, &e);
                return false;
            }
        };
        let before = std::mem::replace(&mut self.doc, doc);
        if back
            && keep_used_styles(&before, &mut self.doc)
            && let Err(e) = self.collab.rooms[i].replica.flush_aside(&self.doc)
        {
            self.stop_room(i, &e);
        }
        let steps = 1 + match reached {
            Some(r) if back && r < first => below.iter().position(|s| *s <= r).map_or(0, |k| k + 1),
            Some(r) if !back && r >= until => below.iter().take_while(|s| **s <= r).count(),
            _ => 0,
        };
        let list = if back { &self.history } else { &self.redo };
        let target = list.len().checked_sub(steps).and_then(|n| list.get(n)).map(|u| u.doc.clone());
        let moved: Vec<i64> = list.iter().rev().take(steps).map(|u| u.step).collect();
        let alone = steps == 1 && self.collab.stamps.get(&first) == Some(&self.collab.remote);
        let untouched = match target {
            Some(d) if d.same_content(&self.doc) => {
                self.doc = d;
                true
            }
            // Nothing arrived since the snapshot: where the room's undo put formatting at the edge
            // of restored text differently, the snapshot is right, and the room is told so.
            Some(d) if alone => {
                self.doc = d;
                if let Err(e) = self.collab.rooms[i].replica.flush_aside(&self.doc) {
                    self.stop_room(i, &e);
                }
                true
            }
            _ => false,
        };
        for _ in 0..steps {
            let kept = Some(before.clone());
            if back {
                self.swap_undo(kept);
            } else {
                self.swap_redo(kept);
            }
        }
        for s in moved {
            self.collab.stamp(s);
        }
        if !untouched {
            self.put_positions(positions);
        }
        self.clamp_selection();
        self.verify_room(if back { "undo" } else { "redo" });
        true
    }

    /// Every position the session holds in the open document, in the order
    /// [`Session::put_positions`] takes them back.
    fn held_positions(&mut self) -> Vec<Pos> {
        let mut out = Vec::new();
        self.each_held_position(&mut |p| out.push(p.clone()));
        out
    }

    fn put_positions(&mut self, positions: Vec<Pos>) {
        let mut it = positions.into_iter();
        self.each_held_position(&mut |p| {
            if let Some(q) = it.next() {
                *p = q;
            }
        });
    }

    fn each_held_position(&mut self, f: &mut dyn FnMut(&mut Pos)) {
        f(&mut self.sel.anchor);
        f(&mut self.sel.focus);
        if let Some(p) = &mut self.pending_at {
            f(p);
        }
        for (a, b) in &mut self.find.results {
            f(a);
            f(b);
        }
        if let Some((a, b)) = &mut self.find.results_selection {
            f(a);
            f(b);
        }
        if let Some((_, list)) = &mut self.find.highlights {
            for (a, b) in list {
                f(a);
                f(b);
            }
        }
        for p in &mut self.also_selected {
            f(p);
        }
        for p in &mut self.edit_marks {
            f(p);
        }
        if let Some(m) = &mut self.math {
            f(&mut m.at);
        }
        if let Some(s) = &mut self.hf_return {
            f(&mut s.anchor);
            f(&mut s.focus);
        }
        if let Some(t) = &mut self.review_target {
            let s = t.sel_mut();
            f(&mut s.anchor);
            f(&mut s.focus);
        }
    }

    /// Runs the main check on the open document's room when it is switched on.
    fn verify_room(&mut self, after: &str) {
        if !self.collab.verify {
            return;
        }
        if let Some(why) = self.collab_check() {
            let peer = self.room().map(|c| c.replica.peer()).unwrap_or_default();
            #[cfg(test)]
            assert!(!self.collab.panic_on_violation, "main check after {after}: {why}");
            self.collab.violations.push(format!("after {after} on peer {peer:x}: {why}"));
        }
    }

    /// The main check: the open document's model equals the model read afresh from its room.
    /// `None` when they are equal (or the document isn't co-edited).
    pub fn collab_check(&self) -> Option<String> {
        let c = self.room()?;
        if c.stopped.is_some() {
            return None;
        }
        c.replica.check(&self.doc).err()
    }

    /// What people should be told since the last call: a change dropped where two met, or
    /// co-editing stopping.
    pub fn collab_take_messages(&mut self) -> Vec<String> {
        self.collab_take_room_messages().iter().map(RoomMessage::english).collect()
    }

    /// [`Session::collab_take_messages`] as values, for an interface to render in its language.
    pub fn collab_take_room_messages(&mut self) -> Vec<RoomMessage> {
        std::mem::take(&mut self.collab.messages)
    }

    /// Switches the main check on for every flush and apply from now on.
    pub fn collab_set_verify(&mut self, on: bool) {
        self.collab.verify = on;
    }

    /// What the main check found since it was switched on, and clears it.
    pub fn collab_take_violations(&mut self) -> Vec<String> {
        std::mem::take(&mut self.collab.violations)
    }

    /// Re-keys the room of the document `old` to the open document after it was replaced, and
    /// writes the new content into it.
    pub(super) fn collab_replaced(&mut self, old: u64) {
        let new = self.document_id;
        if let Some(c) = self.collab.rooms.iter_mut().find(|c| c.doc == old) {
            c.doc = new;
            self.collab_sync();
        }
    }

    /// The typing tests' second run (`WORDCRAFT_COLLAB_TEST=1`): every new session co-edits
    /// its document in a room of its own, with the main check after every flush and apply
    /// panicking on a difference, and Undo going through the room. A document nested deeper than
    /// a room holds stays out of one.
    #[cfg(test)]
    pub(super) fn with_test_room(mut self) -> Session {
        if std::env::var_os("WORDCRAFT_COLLAB_TEST").is_some() {
            match self.collab_seed(Link::new()) {
                Ok(()) => {
                    self.collab.verify = true;
                    self.collab.panic_on_violation = true;
                }
                Err(e) => assert_eq!(e, Error::TooDeep.to_string(), "a test room"),
            }
        }
        self
    }
}

/// The lane a copy hands ids out of. The lib's own tests run every document in a room and compare
/// documents built apart, so they keep ids in step with no lanes; the lanes have their own tests.
fn lane_of(peer: u64) -> wordcraft_doc::IdLane {
    if cfg!(test) {
        return wordcraft_doc::IdLane::default();
    }
    wordcraft_doc::IdLane::of_peer(peer)
}

/// Puts back the paragraph styles an undo took out of `doc` that its text still names: one person's
/// first comment adds the comment style, and others' comments use it from then on. Returns whether
/// any went back.
fn keep_used_styles(before: &Document, doc: &mut Document) -> bool {
    let gone: Vec<_> = before.styles.styles.iter().filter(|st| doc.styles.get(&st.id).is_none()).collect();
    if gone.is_empty() {
        return false;
    }
    let mut used = std::collections::BTreeSet::new();
    for story in std::iter::once(StoryRef::Body).chain(doc.parts.keys().map(|k| StoryRef::Part(*k))) {
        for path in doc.para_paths(story) {
            if let Some(id) = doc.para(story, &path).and_then(|p| p.props.style.as_ref()) {
                used.insert(id.clone());
            }
        }
    }
    let mut any = false;
    for st in gone.into_iter().filter(|st| used.contains(&st.id)) {
        Arc::make_mut(&mut doc.styles).upsert(st.clone());
        any = true;
    }
    any
}
