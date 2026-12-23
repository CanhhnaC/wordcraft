//! WordCraft with no window, for a server that seeds rooms from files and exports them.
//!
//! [`import`] reads a `.docx` or `.odt` file and writes it into an empty room exactly as a
//! person's seed does (`Session::collab_seed`): kept markup is dropped and the room's
//! `meta.schema` is [`SCHEMA`]. [`export`] reads a room's snapshot and writes a `.docx`.
//!
//! Each call is bounded: the input size is capped before anything is read, the readers' own
//! archive limits bound what a file expands to, the model's size is capped before it is written
//! into a room, and the whole call runs under a deadline. The caller is still expected to run a
//! call in a process of its own with a memory limit (collab-server does), since a deadline can
//! only abandon a call that does not return, not stop it.
//!
//! Pictures and embedded files are content hashes in a room; their bytes live outside it, in the
//! server's media store. [`import`] hands back the bytes it took out of the file, by hash, for the
//! server to store before the room opens. [`media_refs`] lists the hashes a snapshot refers to,
//! and [`export`] needs the bytes of every one of them: a missing one is an error, never a
//! picture left out.

use std::sync::{Arc, mpsc};
use std::time::Duration;

use wordcraft_collab::{Link, Replica};
use wordcraft_doc::Document;

pub const SCHEMA: u32 = wordcraft_collab::schema::SCHEMA as u32;

/// What one call may use.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// The most bytes of file or snapshot a call accepts.
    pub max_input: usize,
    /// The most characters (paragraph breaks and objects included) a document may hold.
    pub max_chars: usize,
    /// The most blocks (paragraphs and tables, counting those in parts) a document may hold.
    pub max_blocks: usize,
    pub deadline: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Limits { max_input: 64 << 20, max_chars: 20_000_000, max_blocks: 500_000, deadline: Duration::from_secs(60) }
    }
}

/// Why a call failed.
#[derive(Debug, Clone, PartialEq)]
pub enum Error {
    UnknownFormat,
    Read(String),
    TooBig(String),
    Timeout(Duration),
    Room(String),
    MissingMedia(Vec<String>),
    Write(String),
    Panic,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::UnknownFormat => write!(f, "not a .docx or .odt file"),
            Error::Read(e) => write!(f, "could not read the file: {e}"),
            Error::TooBig(e) => write!(f, "the document is too large: {e}"),
            Error::Timeout(d) => write!(f, "gave up after {d:?}"),
            Error::Room(e) => write!(f, "{e}"),
            Error::MissingMedia(h) => write!(f, "the store lacks {} picture or file(s) the room refers to: {}", h.len(), h.join(", ")),
            Error::Write(e) => write!(f, "could not write the file: {e}"),
            Error::Panic => write!(f, "internal error"),
        }
    }
}

impl std::error::Error for Error {}

/// A file written into a room.
pub struct Imported {
    pub snapshot: Vec<u8>,
    pub schema: u32,
    /// The bytes of every picture and kept package part the room refers to, by SHA-256.
    pub media: Vec<(String, Arc<Vec<u8>>)>,
}

/// The kind of package a file is, from its first bytes and its `mimetype` entry.
fn is_odt(bytes: &[u8]) -> bool {
    // An ODF package stores `mimetype` first, uncompressed, so its name and content sit at fixed
    // offsets in the first local header.
    bytes.len() > 100 && &bytes[30..38] == b"mimetype" && bytes[38..].starts_with(b"application/vnd.oasis.opendocument.text")
}

fn read_model(file: &[u8]) -> Result<Document, Error> {
    if file.len() < 4 || &file[..2] != b"PK" {
        return Err(Error::UnknownFormat);
    }
    if is_odt(file) {
        wordcraft_formats::odt::import(file).map_err(Error::Read)
    } else {
        wordcraft_docx::read(file).map_err(|e| Error::Read(e.to_string()))
    }
}

fn check_size(doc: &Document, limits: &Limits) -> Result<(), Error> {
    let (mut chars, mut blocks) = (0usize, 0usize);
    let mut count = |bs: &[Arc<wordcraft_doc::Block>]| {
        for b in bs {
            blocks += 1;
            if let wordcraft_doc::Block::Para(p) = b.as_ref() {
                chars += p.text.len();
            }
        }
    };
    count(&doc.body);
    for part in doc.parts.values() {
        count(&part.blocks);
    }
    if blocks > limits.max_blocks {
        return Err(Error::TooBig(format!("{blocks} blocks, more than {}", limits.max_blocks)));
    }
    if chars > limits.max_chars {
        return Err(Error::TooBig(format!("{chars} bytes of text, more than {}", limits.max_chars)));
    }
    Ok(())
}

fn bounded<T: Send + 'static>(limits: &Limits, work: impl FnOnce() -> Result<T, Error> + Send + 'static) -> Result<T, Error> {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("wordcraft-headless".into())
        .stack_size(64 << 20)
        .spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)).unwrap_or(Err(Error::Panic));
            let _ = tx.send(result);
        })
        .map_err(|e| Error::Room(format!("starting a worker: {e}")))?;
    rx.recv_timeout(limits.deadline).unwrap_or(Err(Error::Timeout(limits.deadline)))
}

/// Writes a `.docx` or `.odt` file into a new room.
pub fn import(file: &[u8], limits: &Limits) -> Result<Imported, Error> {
    if file.len() > limits.max_input {
        return Err(Error::TooBig(format!("{} bytes, more than {}", file.len(), limits.max_input)));
    }
    let file = file.to_vec();
    let limits = *limits;
    bounded(&limits, move || {
        let mut doc = read_model(&file)?;
        drop(file);
        check_size(&doc, &limits)?;
        doc.kept = Default::default();
        let mut replica = Replica::new(Link::new());
        replica.seed(&doc).map_err(|e| Error::Room(e.to_string()))?;
        let snapshot = replica.link().snapshot().map_err(|e| Error::Room(e.to_string()))?;
        let media = replica.take_uploads();
        Ok(Imported { snapshot, schema: SCHEMA, media })
    })
}

fn join(snapshot: &[u8]) -> Result<(Replica, Document), Error> {
    let link = Link::new();
    link.receive(snapshot);
    Replica::join(link).map_err(|e| Error::Room(e.to_string()))
}

/// The hashes of the pictures and files a snapshot refers to.
pub fn media_refs(snapshot: &[u8]) -> Result<Vec<String>, Error> {
    Ok(join(snapshot)?.0.wanted())
}

/// Reads a room's snapshot into a model, given the bytes of what it refers to by hash.
pub fn open(snapshot: &[u8], media: &[(String, Arc<Vec<u8>>)]) -> Result<Document, Error> {
    let (mut replica, mut doc) = join(snapshot)?;
    for (_, bytes) in media {
        replica.add_blob(bytes.as_ref().clone());
    }
    replica.apply(&mut doc, &mut []).map_err(|e| Error::Room(e.to_string()))?;
    let missing = replica.wanted();
    if !missing.is_empty() {
        return Err(Error::MissingMedia(missing));
    }
    Ok(doc)
}

/// Writes a room's snapshot as a `.docx`. Every hash the room refers to must be in `media`.
pub fn export(snapshot: &[u8], media: &[(String, Arc<Vec<u8>>)], limits: &Limits) -> Result<Vec<u8>, Error> {
    if snapshot.len() > limits.max_input {
        return Err(Error::TooBig(format!("{} bytes, more than {}", snapshot.len(), limits.max_input)));
    }
    let snapshot = snapshot.to_vec();
    let media = media.to_vec();
    let limits = *limits;
    bounded(&limits, move || {
        let doc = open(&snapshot, &media)?;
        check_size(&doc, &limits)?;
        wordcraft_docx::write(&doc).map_err(|e| Error::Write(e.to_string()))
    })
}
