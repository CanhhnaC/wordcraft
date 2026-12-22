//! A document crosses the room unchanged: seeding a room with it and reading the room back gives
//! the same model, and a peer that joins from the room's bytes gets the same model too.

use std::path::{Path, PathBuf};

use wordcraft_collab::{Link, Replica};
use wordcraft_doc::Document;

/// The openable `.docx` files of the validator's calibration set (synthetic, several deliberately
/// broken), and any in the folder `WORDCRAFT_COLLAB_CORPUS` names.
pub fn corpus() -> Vec<(String, Document)> {
    let mut dirs = vec![PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../validate/corpus/calibration")];
    if let Ok(extra) = std::env::var("WORDCRAFT_COLLAB_CORPUS") {
        dirs.push(PathBuf::from(extra));
    }
    let mut out = Vec::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        let mut files: Vec<PathBuf> =
            entries.filter_map(|e| e.ok().map(|e| e.path())).filter(|p| p.extension().is_some_and(|x| x == "docx")).collect();
        files.sort();
        for f in files {
            let Ok(bytes) = std::fs::read(&f) else { continue };
            if let Ok(doc) = wordcraft_docx::read(&bytes) {
                out.push((name(&f), doc));
            }
        }
    }
    out
}

fn name(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

#[test]
fn documents_cross_the_room_unchanged() {
    let docs = corpus();
    assert!(!docs.is_empty());
    let mut failures = Vec::new();
    for (name, doc) in &docs {
        let mut seeder = Replica::new(Link::new());
        seeder.seed(doc).unwrap();
        if let Err(e) = seeder.check(doc) {
            failures.push(format!("{name}: seeded room differs: {e}"));
            continue;
        }
        let link = Link::new();
        link.receive(&seeder.link().snapshot().unwrap());
        let (mut joiner, _) = Replica::join(link).unwrap();
        for (_, bytes) in seeder.take_uploads() {
            joiner.add_blob(bytes.to_vec());
        }
        let mut joined = joiner.synced().clone();
        joiner.apply(&mut joined, &mut []).unwrap();
        if !joined.same_content(doc) {
            failures.push(format!("{name}: joined model differs: {:?}", joiner.check(doc).err()));
            continue;
        }
        let a = wordcraft_docx::write(doc).unwrap();
        let b = wordcraft_docx::write(&joined).unwrap();
        if a != b {
            failures.push(format!("{name}: written files differ"));
        }
    }
    eprintln!("{} documents, {} failures", docs.len(), failures.len());
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
