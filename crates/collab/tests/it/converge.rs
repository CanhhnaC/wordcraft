//! Three replicas make random edits through the model's edit functions and receive each other's
//! updates in a random order, some twice; every flush and apply keeps the main check, and once
//! everything has arrived everywhere the three models are the same.
//!
//! `WORDCRAFT_COLLAB_SEEDS` sets how many seeds run (default 48); `WORDCRAFT_COLLAB_SEED` runs
//! one.

use std::sync::Arc;

use wordcraft_doc::props::Align;
use wordcraft_doc::{Block, CharProps, Document, Part, PartKind, Pos, StoryRef, Table};

use crate::sync::{Peer, text};

/// SplitMix64: small, seedable, the same everywhere.
pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    pub fn below(&mut self, n: usize) -> usize {
        if n == 0 { 0 } else { (self.next() % n as u64) as usize }
    }

    pub fn chance(&mut self, percent: u64) -> bool {
        self.next() % 100 < percent
    }
}

const WORDS: [&str; 8] = ["a", "bc", "dé", "😀", "x y", "\u{a0}", "word ", "\t"];

fn random_pos(doc: &Document, rng: &mut Rng, story: StoryRef) -> Option<Pos> {
    let paths = doc.para_paths(story);
    let path = paths.get(rng.below(paths.len()))?.clone();
    let p = doc.para(story, &path)?;
    let bounds: Vec<usize> = p.text.char_indices().map(|(i, _)| i).chain([p.text.len()]).collect();
    Some(Pos::new(story, path, bounds[rng.below(bounds.len())]))
}

fn random_edit(doc: &mut Document, rng: &mut Rng) {
    let story = match doc.parts.keys().next() {
        Some(&id) if rng.chance(15) => StoryRef::Part(id),
        _ => StoryRef::Body,
    };
    let Some(pos) = random_pos(doc, rng, story) else { return };
    let plain = CharProps::default();
    match rng.below(10) {
        0..=3 => {
            let _ = doc.insert_text(&pos, WORDS[rng.below(WORDS.len())], &plain);
        }
        4 => {
            let _ = doc.split_paragraph(&pos);
        }
        5 => {
            if let Some(other) = random_pos(doc, rng, story) {
                let (a, b) = if other < pos { (other, pos) } else { (pos, other) };
                let _ = doc.delete_range(&a, &b);
            }
        }
        6 => {
            if let Some(other) = random_pos(doc, rng, story) {
                let (a, b) = if other < pos { (other, pos) } else { (pos, other) };
                let bold = rng.chance(50);
                let _ = doc.format_range(&a, &b, &|c: &mut CharProps| c.bold = Some(bold));
            }
        }
        7 => {
            let align = if rng.chance(50) { Align::Center } else { Align::Right };
            let _ = doc.format_paragraphs(&pos, &pos, &|p| p.align = Some(align));
        }
        8 if story == StoryRef::Body && pos.path.0.len() == 1 => {
            if rng.chance(50) {
                let _ = doc.insert_block(StoryRef::Body, &pos.path, Block::Table(Table::new(1 + rng.below(2), 1 + rng.below(2), 300.0)));
            } else if doc.body.len() > 1 {
                let _ = doc.remove_block(StoryRef::Body, &pos.path);
            }
        }
        _ => {
            if doc.parts.is_empty() {
                let id = doc.parts.keys().next_back().map_or(1, |k| k + 1);
                doc.parts.insert(id, Part { kind: PartKind::Footnote, blocks: Document::from_text("note").body, ..Part::default() });
            } else {
                let _ = doc.insert_text(&pos, "z", &plain);
            }
        }
    }
    if doc.body.is_empty() || matches!(doc.body.last().map(|b| &**b), Some(Block::Table(_))) {
        doc.body.push(Arc::new(Block::Para(wordcraft_doc::Paragraph::new())));
    }
}

fn run(seed: u64) {
    let mut rng = Rng(seed);
    let mut first = Peer::seed(Document::from_text("The first paragraph\nThe second one\nA third"));
    let second = Peer::join(&first);
    let third = Peer::join(&first);
    let _ = first.take();
    let mut peers = [first, second, third];
    let mut sent: Vec<(usize, Vec<u8>)> = Vec::new();
    for _ in 0..40 {
        let who = rng.below(3);
        if rng.chance(65) {
            peers[who].edit(|d| random_edit(d, &mut rng));
            let bytes = peers[who].take();
            if !bytes.is_empty() {
                sent.push((who, bytes));
            }
        } else if !sent.is_empty() {
            let (from, bytes) = sent[rng.below(sent.len())].clone();
            if from != who {
                peers[who].receive(&bytes);
            }
        }
    }
    let mut order: Vec<usize> = (0..sent.len()).collect();
    for i in (1..order.len()).rev() {
        order.swap(i, rng.below(i + 1));
    }
    for (who, peer) in peers.iter_mut().enumerate() {
        for &k in &order {
            let (from, bytes) = &sent[k];
            if *from != who {
                peer.receive(bytes);
            }
        }
    }
    let [a, b, c] = &peers;
    assert!(a.doc.same_content(&b.doc), "seed {seed}: 0 and 1 differ:\n{:?}\n{:?}", text(&a.doc), text(&b.doc));
    assert!(a.doc.same_content(&c.doc), "seed {seed}: 0 and 2 differ:\n{:?}\n{:?}", text(&a.doc), text(&c.doc));
}

#[test]
fn three_replicas_converge_whatever_order_updates_arrive_in() {
    if let Ok(seed) = std::env::var("WORDCRAFT_COLLAB_SEED") {
        run(seed.parse().unwrap());
        return;
    }
    let seeds: u64 = std::env::var("WORDCRAFT_COLLAB_SEEDS").ok().and_then(|s| s.parse().ok()).unwrap_or(48);
    for seed in 0..seeds {
        run(seed);
    }
}
