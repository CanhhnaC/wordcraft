//! The names a room's Loro document uses (schema 1, D11).
//!
//! ```text
//! meta (Map)        schema
//! body (Text)       the body story, flat: every paragraph's text then one BREAK character
//! part:<id>-<peer>  (Text) a header, footer, note, comment or text box story, the same way
//! parts (Map)       part id -> its kind and text box settings, and the root that holds its text
//! tables (Map)      table id -> the whole table (phase 5: a table is one block)
//! objects (Map)     object id -> an inline object (picture, field, bookmark...)
//! styles, numbering, settings, comments (Map)   one entry per style, list, setting, comment
//! media, files (Map)   media key or kept part name -> SHA-256 of bytes held outside the document
//! rest (Map)        every other field of the document, whole
//! blobs (Map)       content hash -> bytes, only in a room a server seeded from a file
//! ```
//!
//! In a story, a paragraph break is the character [`BREAK`] with the mark [`K_BREAK`]; it carries
//! the paragraph's properties (`p:<field>`), its mark's formatting (`m:<field>`) and the section it
//! ends ([`K_SECTION`]). A table is one [`PLACEHOLDER`] with [`K_TABLE`], an inline object one with
//! [`K_OBJECT`]. Character formatting is one mark per property (`c:<field>`), so two people setting
//! different properties on the same text both keep theirs. Mark values are the property's JSON.

pub const SCHEMA: i64 = 1;

pub(crate) const META: &str = "meta";
pub(crate) const SCHEMA_KEY: &str = "schema";
pub(crate) const BODY: &str = "body";
pub(crate) const PARTS: &str = "parts";
pub(crate) const TABLES: &str = "tables";
pub(crate) const OBJECTS: &str = "objects";
pub(crate) const STYLES: &str = "styles";
pub(crate) const NUMBERING: &str = "numbering";
pub(crate) const SETTINGS: &str = "settings";
pub(crate) const COMMENTS: &str = "comments";
pub(crate) const MEDIA: &str = "media";
pub(crate) const FILES: &str = "files";
pub(crate) const REST: &str = "rest";
/// Content hash to bytes, for a room a server made from a file. Optional: a room without it
/// carries content by hash alone, outside the document.
pub(crate) const EMBEDDED: &str = "blobs";

/// The maps whose entries are whole JSON values, last writer wins per entry.
/// Ends a paragraph in a story's text.
pub const BREAK: char = '\u{2029}';
/// Stands for a table or an inline object in a story's text (the model's own `OBJ`).
pub const PLACEHOLDER: char = wordcraft_doc::para::OBJ;

pub(crate) const K_BREAK: &str = "b";
pub(crate) const K_TABLE: &str = "t";
pub(crate) const K_OBJECT: &str = "o";
pub(crate) const K_SECTION: &str = "s";
pub(crate) const P_CHAR: &str = "c";
pub(crate) const P_PARA: &str = "p";
pub(crate) const P_MARK: &str = "m";

/// The text root of a part story, named for the part and the replica that made it, so two people
/// who add a part with the same id at once write two texts, not one mixed text.
pub(crate) fn part_root(id: u32, peer: u64) -> String {
    format!("part:{id}-{peer:x}")
}

/// The origin of commits a flush makes; undo records them.
pub const LOCAL_ORIGIN: &str = "local";
/// The origin of commits nobody should undo (seeding a room).
pub(crate) const SYSTEM_ORIGIN: &str = "sys:seed";
/// The origin of commits written outside any undo step, which leave Undo and Redo as they were.
pub(crate) const ASIDE_ORIGIN: &str = "sys:aside";
