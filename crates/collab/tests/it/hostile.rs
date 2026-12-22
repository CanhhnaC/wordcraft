//! A peer that writes whatever it likes into the room, through Loro or as raw bytes: the apply
//! path never panics, the model stays equal to the room, and the replica keeps working.

use wordcraft_collab::loro::{ExpandType, ExportMode, LoroDoc, LoroMap, LoroValue, StyleConfig};
use wordcraft_collab::{Error, Link, Replica};
use wordcraft_doc::{CharProps, Document, Pos, Revision};

use crate::converge::Rng;
use crate::sync::Peer;

const KEYS: [&str; 12] = ["b", "t", "o", "s", "c:bold", "c:size", "p:align", "m:italic", "zzz", "c:", "p:numbering", "t:x"];
const CHARS: [&str; 8] = ["\u{2029}", "\u{fffc}", "\n", "a", "😀", "\u{2029}\u{2029}", "\u{fffc}x\u{2029}", ""];
const MAPS: [&str; 10] = ["tables", "objects", "parts", "styles", "numbering", "settings", "comments", "media", "rest", "files"];

fn value(rng: &mut Rng) -> LoroValue {
    match rng.below(8) {
        0 => LoroValue::Bool(true),
        1 => LoroValue::Null,
        2 => LoroValue::I64(rng.next() as i64),
        3 => LoroValue::from("not json"),
        4 => LoroValue::from("\"center\""),
        5 => LoroValue::from("{\"rows\":[]}"),
        6 => LoroValue::from("1e999"),
        _ => LoroValue::Double(f64::NAN),
    }
}

fn entry(rng: &mut Rng) -> LoroValue {
    match rng.below(5) {
        0 => value(rng),
        1 => LoroValue::Map(vec![("j".to_string(), value(rng))].into()),
        2 => {
            LoroValue::Map(vec![("j".to_string(), LoroValue::from("{\"root\":\"body\",\"kind\":\"header\"}")), ("b".to_string(), value(rng))].into())
        }
        3 => LoroValue::Map(vec![("j".to_string(), LoroValue::from("\"0000\""))].into()),
        _ => LoroValue::Map(vec![("j".to_string(), LoroValue::from("{\"kind\":\"footnote\",\"root\":\"part:7-1\"}"))].into()),
    }
}

fn scribble(doc: &LoroDoc, rng: &mut Rng) {
    let text = doc.get_text(if rng.chance(80) { "body" } else { "part:7-1" });
    for _ in 0..1 + rng.below(6) {
        let len = text.len_unicode();
        match rng.below(4) {
            0 => {
                let _ = text.insert(rng.below(len + 1), CHARS[rng.below(CHARS.len())]);
            }
            1 if len > 0 => {
                let at = rng.below(len);
                let _ = text.delete(at, 1 + rng.below((len - at).min(3)));
            }
            2 if len > 0 => {
                let a = rng.below(len);
                let b = a + 1 + rng.below((len - a).min(5));
                let _ = text.mark(a..b, KEYS[rng.below(KEYS.len())], value(rng));
            }
            _ => {
                let map: LoroMap = doc.get_map(MAPS[rng.below(MAPS.len())]);
                let key = ["1", "7", "x.1", "styles#Normal", "lastSection", ""][rng.below(6)];
                if rng.chance(20) {
                    let _ = map.insert_container(key, LoroMap::new());
                } else {
                    let _ = map.insert(key, entry(rng));
                }
            }
        }
    }
    doc.commit();
}

#[test]
fn whatever_a_peer_writes_the_apply_path_holds() {
    for seed in 0..40u64 {
        let mut rng = Rng(seed);
        let mut honest = Peer::seed(Document::from_text("Hello world\nSecond paragraph\nThird"));
        let mut victim = Peer::join(&honest);
        let evil = LoroDoc::new();
        evil.config_default_text_style(Some(StyleConfig { expand: if rng.chance(50) { ExpandType::Both } else { ExpandType::None } }));
        evil.import(&honest.r.link().snapshot().unwrap()).unwrap();
        for _ in 0..12 {
            let seen = evil.oplog_vv();
            scribble(&evil, &mut rng);
            let bytes = evil.export(ExportMode::updates(&seen)).unwrap();
            for peer in [&mut victim, &mut honest] {
                peer.r.link().receive(&bytes);
                if let Err(e) = peer.r.apply(&mut peer.doc, &mut []) {
                    panic!("seed {seed}: {e}");
                }
                peer.r.check(&peer.doc).unwrap_or_else(|e| panic!("seed {seed}: {e}"));
            }
            let pos = victim.doc.clamp(&Pos::body(rng.below(victim.doc.body.len()), 0));
            if victim.doc.para_at(&pos).is_some() {
                victim.edit(|d| {
                    d.insert_text(&pos, "ok", &CharProps::default()).unwrap();
                });
                let bytes = victim.take();
                honest.receive(&bytes);
                evil.import(&bytes).unwrap();
            }
        }
        assert!(victim.doc.same_content(&honest.doc), "seed {seed}");
    }
}

#[test]
fn bytes_that_are_not_an_update_are_refused() {
    let honest = Peer::seed(Document::from_text("Hello"));
    let mut victim = Peer::join(&honest);
    let mut rng = Rng(7);
    for n in [0usize, 1, 7, 64, 4096] {
        let bytes: Vec<u8> = (0..n).map(|_| rng.next() as u8).collect();
        victim.r.link().receive(&bytes);
        assert!(victim.r.apply(&mut victim.doc, &mut []).is_err() || n == 0);
        victim.r.check(&victim.doc).unwrap();
    }
    let mut snapshot = honest.r.link().snapshot().unwrap();
    let mid = snapshot.len() / 2;
    snapshot[mid] ^= 0xff;
    let fresh = Link::new();
    fresh.receive(&snapshot);
    let _ = Replica::join(fresh);
}

#[test]
fn a_room_from_a_newer_schema_is_refused() {
    let honest = Peer::seed(Document::from_text("Hello"));
    let mut victim = Peer::join(&honest);
    let newer = LoroDoc::new();
    newer.import(&honest.r.link().snapshot().unwrap()).unwrap();
    let seen = newer.oplog_vv();
    newer.get_map("meta").insert("schema", 99).unwrap();
    newer.commit();
    let bytes = newer.export(ExportMode::updates(&seen)).unwrap();
    victim.r.link().receive(&bytes);
    assert_eq!(victim.r.apply(&mut victim.doc, &mut []).unwrap_err(), Error::Schema(99));
    let fresh = Link::new();
    fresh.receive(&newer.export(ExportMode::Snapshot).unwrap());
    assert!(matches!(Replica::join(fresh), Err(Error::Schema(99))));
}

#[test]
fn a_bad_update_among_several_queued_keeps_the_good_ones_in_order() {
    let mut a = Peer::seed(Document::from_text("Hello"));
    let mut victim = Peer::join(&a);
    let mut sent = Vec::new();
    for word in ["one ", "two ", "three "] {
        a.edit(|d| {
            let _ = d.insert_text(&Pos::body(0, 0), word, &CharProps::default());
        });
        sent.push(a.take());
    }
    let link = victim.r.link();
    link.receive(&sent[0]);
    link.receive(b"this is not an update");
    link.receive(&sent[1]);
    link.receive(&sent[2]);
    assert!(victim.r.apply(&mut victim.doc, &mut []).is_err(), "the bad update is reported");
    victim.r.apply(&mut victim.doc, &mut []).unwrap();
    assert!(victim.doc.same_content(&a.doc), "the good updates all arrived");
    victim.r.check(&victim.doc).unwrap();
}

/// A hostile peer's copy of `honest`'s room, to write anything into.
fn peer_of(honest: &Peer) -> LoroDoc {
    let evil = LoroDoc::new();
    evil.config_default_text_style(Some(StyleConfig { expand: ExpandType::None }));
    evil.import(&honest.r.link().snapshot().unwrap()).unwrap();
    evil
}

fn entry_of(json: String) -> LoroValue {
    LoroValue::Map(vec![("j".to_string(), LoroValue::from(json)), ("b".to_string(), LoroValue::I64(0))].into())
}

#[test]
fn a_revision_numbered_anywhere_costs_only_its_entry() {
    for number in [200_000_000u32, u32::MAX - 1, u32::MAX] {
        let mut honest = Peer::seed(Document::from_text("Hello"));
        let evil = peer_of(&honest);
        let seen = evil.oplog_vv();
        let json = serde_json::to_string(&Revision { author: "them".into(), ..Revision::default() }).unwrap();
        evil.get_map("revisions").insert(&number.to_string(), entry_of(json)).unwrap();
        evil.commit();
        honest.receive(&evil.export(ExportMode::updates(&seen)).unwrap());
        let newcomer = Peer::join(&honest);
        assert!(honest.doc.same_content(&newcomer.doc), "{number}");
        honest.edit(|d| {
            d.revisions.push(Revision { author: "me".into(), ..Revision::default() });
            let ins = Some(d.revisions.len() as u32 - 1);
            d.insert_text(&Pos::body(0, 0), "tracked ", &CharProps { ins, ..CharProps::default() }).unwrap();
        });
        let newcomer = Peer::join(&honest);
        assert!(honest.doc.same_content(&newcomer.doc), "{number}: a tracked change made after it");
    }
}
