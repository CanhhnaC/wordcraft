//! Co-editing cost on a long document: a synthetic 200-page body (1,485 paragraphs of about 400
//! characters, a bold word in each, a table every 50 paragraphs). Prints the time to seed a room
//! and to join it, the room's size, the time one keystroke's flush takes, the time the other
//! replica takes to apply it, and the main check's time.
//!
//! `cargo run --release -p wordcraft-collab --example collab_bench -- [keys]`

use std::sync::Arc;
use std::time::Instant;

use wordcraft_collab::{Link, Replica};
use wordcraft_doc::{Block, CharProps, Document, Paragraph, Pos, Run, Table};

const PARAGRAPHS: usize = 1485;

fn long_document() -> Document {
    let mut doc = Document::new();
    doc.body.clear();
    let words = ["co-editing", "paragraph", "replica", "the", "of", "document", "keystroke", "a", "measured", "budget"];
    for i in 0..PARAGRAPHS {
        let mut text = String::new();
        let mut k = i;
        while text.len() < 400 {
            text.push_str(words[k % words.len()]);
            text.push(' ');
            k = k.wrapping_mul(31).wrapping_add(7);
        }
        let mut p = Paragraph::new();
        let bold = CharProps { bold: Some(true), ..CharProps::default() };
        let split = text.find(' ').unwrap_or(0);
        p.runs = vec![Run { len: split, props: bold }, Run { len: text.len() - split, props: CharProps::default() }];
        p.text = text;
        doc.body.push(Arc::new(Block::Para(p)));
        if i % 50 == 25 {
            doc.body.push(Arc::new(Block::Table(Table::new(3, 3, 400.0))));
        }
    }
    doc
}

fn resident_kib() -> Option<u64> {
    let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
    let pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
    Some(pages * 4)
}

fn summary(mut v: Vec<f64>) -> String {
    v.sort_by(f64::total_cmp);
    let med = v.get(v.len() / 2).copied().unwrap_or(0.0);
    format!("median {med:.3} ms, min {:.3} ms, max {:.3} ms (n={})", v.first().copied().unwrap_or(0.0), v.last().copied().unwrap_or(0.0), v.len())
}

fn main() {
    let keys: usize = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(400);
    let mut doc = long_document();
    let chars: usize = doc.body.iter().filter_map(|b| b.as_para()).map(|p| p.text.chars().count()).sum();

    let before = resident_kib();
    let t = Instant::now();
    let mut a = Replica::new(Link::new());
    a.seed(&doc).expect("seed");
    let seed_ms = t.elapsed().as_secs_f64() * 1e3;
    let after = resident_kib();
    let snapshot = a.link().snapshot().expect("snapshot");
    let _ = a.link().take_local();

    let t = Instant::now();
    let link = Link::new();
    link.receive(&snapshot);
    let (mut b, mut doc_b) = Replica::join(link).expect("join");
    let join_ms = t.elapsed().as_secs_f64() * 1e3;

    let t = Instant::now();
    a.check(&doc).expect("main check after seeding");
    let check_ms = t.elapsed().as_secs_f64() * 1e3;
    assert!(doc_b.same_content(&doc), "the joined model differs");

    let target = doc.body.len() / 2;
    let target = (target..doc.body.len()).find(|&i| doc.body[i].as_para().is_some()).unwrap_or(target);
    let mut off = 0usize;
    let mut flush = Vec::with_capacity(keys);
    let mut apply = Vec::with_capacity(keys);
    let mut sizes = Vec::with_capacity(keys);
    for step in 0..keys {
        doc.insert_text(&Pos::body(target, off), "a", &CharProps::default()).expect("type");
        off += 1;
        let t = Instant::now();
        let wrote = a.flush(&doc, step as i64).expect("flush");
        flush.push(t.elapsed().as_secs_f64() * 1e3);
        assert!(wrote, "a keystroke wrote nothing");
        let update = a.link().take_local().expect("an update");
        sizes.push(update.len() as f64);
        let t = Instant::now();
        b.link().receive(&update);
        let s = b.apply(&mut doc_b, &mut []).expect("apply");
        apply.push(t.elapsed().as_secs_f64() * 1e3);
        assert!(s.changed, "the update changed nothing");
    }
    a.check(&doc).expect("main check after typing");
    b.check(&doc_b).expect("main check on the other replica");
    assert!(doc_b.same_content(&doc), "the replicas differ after typing");
    sizes.sort_by(f64::total_cmp);

    println!("body: {} blocks, {chars} characters", doc.body.len());
    println!("seed: {seed_ms:.1} ms; join (import + read): {join_ms:.1} ms; main check: {check_ms:.1} ms");
    println!(
        "room snapshot: {} KiB; resident growth while seeding: {} KiB",
        snapshot.len() / 1024,
        after.zip(before).map_or("n/a".to_string(), |(a, b)| a.saturating_sub(b).to_string())
    );
    println!("flush per keystroke: {}", summary(flush));
    println!("apply per keystroke on the other replica: {}", summary(apply));
    println!("update per keystroke: median {} bytes", sizes.get(sizes.len() / 2).copied().unwrap_or(0.0));
}
