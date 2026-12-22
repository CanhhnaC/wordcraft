//! The headless engine writes a file into a room the way a person's seed does, and writes a room
//! back as a file that holds what the room holds.

use std::path::PathBuf;
use std::time::Duration;

use wordcraft_collab::{Link, Replica};
use wordcraft_doc::Document;
use wordcraft_headless::{Error, Limits, SCHEMA, export, import, open};

fn text(doc: &Document) -> Vec<String> {
    doc.body.iter().filter_map(|b| b.as_para().map(|p| p.text.clone())).collect()
}

fn sample() -> Document {
    Document::from_text("Title\nFirst paragraph\nSecond paragraph")
}

#[test]
fn a_docx_seeds_a_room_at_the_current_schema() {
    let file = wordcraft_docx::write(&sample()).unwrap();
    let got = import(&file, &Limits::default()).unwrap();
    assert_eq!(got.schema, 3);
    assert_eq!(SCHEMA, 3);
    let doc = open(&got.snapshot, &got.media).unwrap();
    assert_eq!(text(&doc), ["Title", "First paragraph", "Second paragraph"]);
}

#[test]
fn an_odt_seeds_a_room() {
    let file = wordcraft_formats::odt::export(&sample()).unwrap();
    let got = import(&file, &Limits::default()).unwrap();
    let doc = open(&got.snapshot, &got.media).unwrap();
    assert_eq!(text(&doc), ["Title", "First paragraph", "Second paragraph"]);
}

#[test]
fn the_snapshot_is_what_a_persons_seed_writes() {
    let file = wordcraft_docx::write(&sample()).unwrap();
    let mut by_hand = wordcraft_docx::read(&file).unwrap();
    by_hand.kept = Default::default();
    let theirs = {
        let mut r2 = Replica::new(Link::new());
        r2.seed(&by_hand).unwrap();
        let media = r2.take_uploads();
        open(&r2.link().snapshot().unwrap(), &media).unwrap()
    };
    let ours = import(&file, &Limits::default()).unwrap();
    assert!(open(&ours.snapshot, &ours.media).unwrap().same_content(&theirs));
}

#[test]
fn export_gives_back_a_docx_with_the_rooms_text() {
    let file = wordcraft_docx::write(&sample()).unwrap();
    let got = import(&file, &Limits::default()).unwrap();

    let link = Link::new();
    link.receive(&got.snapshot);
    let (mut replica, mut doc) = Replica::join(link).unwrap();
    let mut edited = doc.clone();
    let wordcraft_doc::Block::Para(p) = std::sync::Arc::make_mut(&mut edited.body[1]) else { panic!("paragraph") };
    p.text.push_str(" and more");
    replica.flush(&edited, 1).unwrap();
    doc = edited;
    let _ = doc;
    let snapshot = replica.link().snapshot().unwrap();

    let out = export(&snapshot, &got.media, &Limits::default()).unwrap();
    let back = wordcraft_docx::read(&out).unwrap();
    assert_eq!(text(&back), ["Title", "First paragraph and more", "Second paragraph"]);
}

#[test]
fn the_calibration_corpus_goes_in_and_comes_out() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../validate/corpus/calibration");
    let (mut ran, mut with_files) = (0, 0);
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|x| x != "docx") {
            continue;
        }
        let bytes = std::fs::read(&path).unwrap();
        let Ok(read) = wordcraft_docx::read(&bytes) else { continue };
        let got = import(&bytes, &Limits::default()).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        assert!(open(&got.snapshot, &got.media).unwrap().same_content(&read), "{}: the room differs from the file", path.display());
        with_files += usize::from(!read.media.is_empty() || !read.passthrough.is_empty());
        export(&got.snapshot, &got.media, &Limits::default()).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        ran += 1;
    }
    assert!(ran > 5, "only {ran} files ran");
    assert!(with_files > 0, "no file carried a picture or kept part");
}

#[test]
fn something_that_is_not_a_package_is_refused() {
    assert_eq!(import(b"hello world, not a zip", &Limits::default()).err(), Some(Error::UnknownFormat));
    assert!(matches!(import(b"PK\x03\x04garbage garbage", &Limits::default()), Err(Error::Read(_))));
    assert!(matches!(export(b"not loro", &[], &Limits::default()), Err(Error::Room(_))));
}

#[test]
fn input_over_the_cap_is_refused_before_it_is_read() {
    let file = wordcraft_docx::write(&sample()).unwrap();
    let limits = Limits { max_input: file.len() - 1, ..Limits::default() };
    assert!(matches!(import(&file, &limits), Err(Error::TooBig(_))));
}

#[test]
fn a_document_over_the_size_cap_is_refused() {
    let file = wordcraft_docx::write(&sample()).unwrap();
    let limits = Limits { max_blocks: 2, ..Limits::default() };
    assert!(matches!(import(&file, &limits), Err(Error::TooBig(_))));
    let limits = Limits { max_chars: 10, ..Limits::default() };
    assert!(matches!(import(&file, &limits), Err(Error::TooBig(_))));
}

#[test]
fn a_call_that_does_not_finish_gives_up() {
    let big = Document::from_text(&"a line of text\n".repeat(200_000));
    let file = wordcraft_docx::write(&big).unwrap();
    let limits = Limits { deadline: Duration::from_millis(1), ..Limits::default() };
    assert!(matches!(import(&file, &limits), Err(Error::Timeout(_))));
}

#[test]
fn a_zip_bomb_is_refused_by_the_readers_limits() {
    let mut zip = craft_zip_bomb();
    zip.truncate(zip.len());
    let r = import(&zip, &Limits::default());
    assert!(r.is_err());
}

fn craft_zip_bomb() -> Vec<u8> {
    // word/document.xml holding 3 GiB of one repeated element, deflated to a few MiB.
    use std::io::Write;
    let mut out = Vec::new();
    {
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(&mut out));
        let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        zip.start_file("[Content_Types].xml", opts).unwrap();
        zip.write_all(b"<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\"/>").unwrap();
        zip.start_file("word/document.xml", opts).unwrap();
        let chunk = vec![b' '; 1 << 20];
        for _ in 0..3072 {
            zip.write_all(&chunk).unwrap();
        }
        zip.finish().unwrap();
    }
    out
}

#[test]
fn export_names_a_picture_the_store_lacks_instead_of_dropping_it() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../validate/corpus/calibration");
    let mut checked = 0;
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|x| x != "docx") {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else { continue };
        let Ok(got) = import(&bytes, &Limits::default()) else { continue };
        if got.media.is_empty() {
            continue;
        }
        let mut refs = wordcraft_headless::media_refs(&got.snapshot).unwrap();
        refs.sort();
        let mut held: Vec<String> = got.media.iter().map(|(h, _)| h.clone()).collect();
        held.sort();
        held.dedup();
        assert_eq!(refs, held, "{}: the room refers to what the file held", path.display());
        let err = export(&got.snapshot, &[], &Limits::default()).unwrap_err();
        assert!(matches!(err, Error::MissingMedia(ref m) if m.len() == held.len()), "{err}");
        checked += 1;
    }
    assert!(checked > 0, "no corpus file carried media");
}
