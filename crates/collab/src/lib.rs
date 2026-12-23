//! WordCraft's side of real-time co-editing: a Loro CRDT document kept beside the
//! [`wordcraft_doc`] model and synced with it by comparing snapshots.
//!
//! A [`Replica`] holds the room's CRDT document and the model as it was at the last sync. On
//! [`Replica::sync`] it writes what changed in the model since then (a text diff of each story
//! that changed, and the map entries that changed), imports what other people sent, and rebuilds
//! the paragraphs and entries those changes touched. The schema is in [`schema`].
//!
//! WordCraft's offsets (`Pos::off`) are UTF-8 bytes. Loro's text methods count Unicode scalar
//! values unless their name says otherwise, and so does everything here: a story's text holds one
//! scalar per character, one per paragraph break and one per table or inline object. Loro's `wasm`
//! feature, which makes event deltas count UTF-16 units, belongs to its JavaScript build and is
//! off here, so the web build counts the same as the desktop one.

mod changes;
mod diff;
mod entries;
mod flat;
mod presence;
mod replica;
mod revs;
pub mod schema;
mod story;
mod table;

use std::fmt;

pub use loro;
pub use presence::Caret;
pub use replica::{Anchor, Link, Notice, Replica, Synced};

/// Why a replica could not do what was asked.
#[derive(Debug, Clone, PartialEq)]
pub enum Error {
    /// Loro refused an operation or the bytes given to it.
    Loro(String),
    /// The room was written by a newer WordCraft whose schema this one can't read.
    Schema(i64),
    /// The room was written by an older WordCraft whose layout this one does not read.
    OlderSchema(i64),
    /// Seeding a room that already holds a document.
    NotEmpty,
    /// Something panicked while reading or writing; the model was left as it was.
    Panic,
    /// The document nests tables or objects deeper than a room can hold.
    TooDeep,
    /// A story in the room is longer than this replica reads.
    TooBig,
}

impl Error {
    pub(crate) fn loro(e: impl fmt::Display) -> Error {
        Error::Loro(e.to_string())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Loro(e) => write!(f, "the co-editing document refused a change: {e}"),
            Error::Schema(v) => write!(f, "the room was written by a newer WordCraft (schema {v})"),
            Error::OlderSchema(v) => write!(f, "the room was written by an older WordCraft (schema {v})"),
            Error::NotEmpty => write!(f, "the room already holds a document"),
            Error::Panic => write!(f, "co-editing hit an internal error"),
            Error::TooDeep => write!(f, "the document nests tables or objects deeper than co-editing can hold"),
            Error::TooBig => write!(f, "a part of the document is longer than co-editing can hold"),
        }
    }
}

impl std::error::Error for Error {}
