//! WordCraft's side of real-time co-editing: a Loro CRDT document kept beside the
//! [`wordcraft_doc`] model and synced with it by comparing snapshots. For now this crate only
//! links Loro, re-exported as [`loro`] so every crate takes it at the one pinned version; the
//! document schema comes later.
//!
//! WordCraft's offsets (`Pos::off`) are UTF-8 bytes. Loro's text methods count Unicode scalar
//! values unless their name says otherwise. `insert_utf8`, `delete_utf8`, `mark_utf8`, `len_utf8`
//! and `slice_delta` with `PosType::Bytes` take bytes directly. `unmark`, `slice`, `splice`,
//! `get_cursor`, cursor positions (`get_cursor_pos`) and the text deltas of change events count
//! scalar values, so convert with `LoroText::convert_pos` (`PosType::Bytes`). Loro's `wasm`
//! feature, which makes event deltas count UTF-16 units, belongs to its JavaScript build and is
//! off here, so the web build counts the same as the desktop one.

pub use loro;
