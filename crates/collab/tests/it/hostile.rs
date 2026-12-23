//! A peer that writes whatever it likes into the room, through Loro or as raw bytes: the apply
//! path never panics, the model stays equal to the room, and the replica keeps working.

use wordcraft_collab::loro::{ExpandType, ExportMode, LoroDoc, LoroMap, LoroValue, StyleConfig, TextDelta};
use wordcraft_collab::{Error, Link, Replica};
use wordcraft_doc::{Block, CharProps, Document, Path, Pos, Revision, StoryRef, Table};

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

/// A room holding one table of one cell: the table's id and the text root of the cell.
fn one_cell_room() -> (Peer, LoroDoc, String, String) {
    let mut doc = Document::from_text("before\nafter");
    doc.insert_block(StoryRef::Body, &Path::top(1), Block::Table(Table::new(1, 1, 400.0))).unwrap();
    let honest = Peer::seed(doc);
    let evil = peer_of(&honest);
    let table = evil
        .get_text("body")
        .to_delta()
        .iter()
        .find_map(|d| match d {
            TextDelta::Insert { attributes: Some(a), .. } => match a.get("t") {
                Some(LoroValue::String(s)) => Some(s.to_string()),
                _ => None,
            },
            _ => None,
        })
        .unwrap();
    let LoroValue::Map(all) = evil.get_value() else { panic!() };
    let cell = all.keys().find(|k| k.starts_with(&format!("cell:{table}:"))).unwrap().to_string();
    (honest, evil, table, cell)
}

/// Puts `times` placeholders of table `table` at the start of `text`.
fn place(evil: &LoroDoc, text: &str, table: &str, times: usize) {
    let text = evil.get_text(text);
    text.insert(0, &"\u{fffc}".repeat(times)).unwrap();
    text.mark(0..times, "t", table).unwrap();
}

/// Gives the room's changes to the copy already there and to one joining now; returns the tables
/// each shows.
fn tables_shown(honest: &mut Peer, evil: &LoroDoc) -> usize {
    fn count(blocks: &[std::sync::Arc<Block>]) -> usize {
        blocks
            .iter()
            .map(|b| match &**b {
                Block::Table(t) => 1 + t.rows.iter().flat_map(|r| &r.cells).map(|c| count(&c.blocks)).sum::<usize>(),
                Block::Para(_) => 0,
            })
            .sum()
    }
    evil.commit();
    honest.r.link().receive(&evil.export(ExportMode::updates(&honest.r.link().doc().oplog_vv())).unwrap());
    honest.r.apply(&mut honest.doc, &mut []).unwrap();
    honest.r.check(&honest.doc).unwrap();
    let newcomer = Peer::join(honest);
    assert!(newcomer.doc.same_content(&honest.doc), "a newcomer reads the same");
    count(&honest.doc.body)
}

#[test]
fn a_table_is_read_once_however_often_its_placeholder_is_repeated() {
    // In a cell of itself, twice.
    let (mut honest, evil, table, cell) = one_cell_room();
    place(&evil, &cell, &table, 2);
    assert_eq!(tables_shown(&mut honest, &evil), 1);

    // Many times in the body.
    let (mut honest, evil, table, _) = one_cell_room();
    place(&evil, "body", &table, 2000);
    assert_eq!(tables_shown(&mut honest, &evil), 1);

    // A chain of tables, each holding the next twice.
    let (mut honest, evil, table, cell) = one_cell_room();
    let mut holder = cell;
    for i in 1..40 {
        let next = format!("{i:x}.1");
        for list in ["rows", "cols"] {
            evil.get_movable_list(format!("{list}:{next}").as_str()).insert(0, "a.1").unwrap();
        }
        evil.get_map(format!("tbl:{next}").as_str()).insert("c:a.1:a.1|~end", entry_of("\"a.1\"".into())).unwrap();
        place(&evil, &holder, &next, 2);
        holder = format!("cell:{next}:a.1:a.1");
        evil.get_text(holder.as_str()).insert(0, "\u{2029}").unwrap();
    }
    assert_ne!(table, "1.1");
    assert_eq!(tables_shown(&mut honest, &evil), 40);
}

#[test]
fn a_table_over_the_cell_limit_is_cut_on_read_and_what_it_hides_survives_a_write() {
    let (mut honest, evil, table, _) = one_cell_room();
    let cols = evil.get_movable_list(format!("cols:{table}").as_str());
    for i in 1..256 {
        cols.insert(i, format!("a.{i}")).unwrap();
    }
    // Each row holds one cell, at the far column: reading fills in the 255 before it.
    let rows = evil.get_movable_list(format!("rows:{table}").as_str());
    let map = evil.get_map(format!("tbl:{table}").as_str());
    for r in 1..400 {
        rows.insert(r, format!("b.{r}")).unwrap();
        map.insert(&format!("c:b.{r}:a.255|~end"), entry_of("\"a.255\"".into())).unwrap();
        evil.get_text(format!("cell:{table}:b.{r}:a.255").as_str()).insert(0, &format!("row{r}\u{2029}")).unwrap();
    }
    assert_eq!(tables_shown(&mut honest, &evil), 1);
    let cells = |d: &Document| match &*d.body[1] {
        Block::Table(t) => t.rows.iter().map(|r| r.cells.len()).sum::<usize>(),
        Block::Para(_) => 0,
    };
    assert!(cells(&honest.doc) <= 30_000, "{} cells", cells(&honest.doc));

    honest.edit(|d| {
        let Block::Table(t) = std::sync::Arc::make_mut(&mut d.body[1]) else { panic!() };
        t.rows.remove(1);
    });
    let room = honest.r.link().doc();
    let ids: Vec<String> = (0..room.get_movable_list(format!("rows:{table}").as_str()).len())
        .filter_map(|i| room.get_movable_list(format!("rows:{table}").as_str()).get(i))
        .filter_map(|v| v.into_value().ok()?.into_string().ok().map(|s| s.to_string()))
        .collect();
    assert_eq!(ids.len(), 399, "only the removed row left the room");
    assert!(!ids.contains(&"b.1".to_string()) && ids.contains(&"b.399".to_string()));
    assert_eq!(room.get_text(format!("cell:{table}:b.399:a.255").as_str()).to_string(), "row399\u{2029}");
    honest.r.apply(&mut honest.doc, &mut []).unwrap();
    honest.r.check(&honest.doc).unwrap();
}

#[test]
fn a_table_of_row_and_column_ids_alone_shows_few_of_the_cells_they_name() {
    let (mut honest, evil, table, _) = one_cell_room();
    for (name, count) in [("cols", 200), ("rows", 140)] {
        let list = evil.get_movable_list(format!("{name}:{table}").as_str());
        for i in 1..count {
            list.insert(i, format!("a.{i}")).unwrap();
        }
    }
    assert_eq!(tables_shown(&mut honest, &evil), 1);
    let Block::Table(t) = &*honest.doc.body[1] else { panic!() };
    let cells = t.rows.iter().map(|r| r.cells.len()).sum::<usize>();
    assert!((800..=1200).contains(&cells), "{cells} cells");
    assert_eq!(evil.get_movable_list(format!("rows:{table}").as_str()).len(), 140, "the rest stays in the room");
}

#[test]
fn ids_the_room_never_makes_are_not_read_into_root_names() {
    for bad in ["a/b", "a\0b", "a:b", "A.1", "1.", ""] {
        for which in ["row", "column", "table"] {
            let (mut honest, evil, table, _) = one_cell_room();
            let list = |name: &str| evil.get_movable_list(format!("{name}:{table}").as_str());
            let first = |name: &str| list(name).get(0).unwrap().into_value().unwrap().into_string().unwrap().to_string();
            let cell_entry = |t: &str, r: &str, c: &str| {
                evil.get_map(format!("tbl:{t}").as_str()).insert(&format!("c:{r}:{c}|~end"), entry_of(serde_json::to_string(c).unwrap())).unwrap();
            };
            match which {
                "row" => {
                    cell_entry(&table, bad, &first("cols"));
                    list("rows").insert(0, bad).unwrap();
                }
                "column" => {
                    cell_entry(&table, &first("rows"), bad);
                    list("cols").insert(0, bad).unwrap();
                }
                _ => {
                    // A table under an id no root can be named with cannot be given content at all.
                    if !bad.contains(['/', '\0']) {
                        for name in ["rows", "cols"] {
                            evil.get_movable_list(format!("{name}:{bad}").as_str()).insert(0, "a.1").unwrap();
                        }
                        cell_entry(bad, "a.1", "a.1");
                    }
                    place(&evil, "body", bad, 1);
                }
            }
            assert_eq!(tables_shown(&mut honest, &evil), 1, "{which} {bad:?}");
            // Type in every paragraph of every cell: each write names that cell's root.
            honest.edit(|d| {
                for b in 0..d.body.len() {
                    let cells: Vec<(u32, u32)> = match &*d.body[b] {
                        Block::Table(t) => {
                            t.rows.iter().enumerate().flat_map(|(r, row)| (0..row.cells.len()).map(move |c| (r as u32, c as u32))).collect()
                        }
                        Block::Para(_) => Vec::new(),
                    };
                    for (r, c) in cells {
                        let pos = Pos::new(StoryRef::Body, Path(vec![b as u32, r, c, 0]), 0);
                        d.insert_text(&pos, "typed", &CharProps::default()).unwrap();
                    }
                }
            });
            evil.import(&honest.take()).unwrap_or_else(|e| panic!("{which} {bad:?}: another copy refuses the change: {e}"));
            let newcomer = Peer::join(&honest);
            assert!(newcomer.doc.same_content(&honest.doc), "{which} {bad:?}");
        }
    }
}
