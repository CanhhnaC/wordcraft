//! Tables through the room: shapes the model can take after any table operation are written
//! and read back unchanged, and people editing one table at once keep what each did.

use std::sync::Arc;

use wordcraft_collab::{Notice, loro::LoroValue};
use wordcraft_doc::{Block, CharProps, Document, Path, Pos, StoryRef, Table};

use super::sync::{Peer, exchange};

pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    pub fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

pub fn table_at(doc: &mut Document, at: usize) -> &mut Table {
    let Block::Table(t) = Arc::make_mut(&mut doc.body[at]) else { panic!("a table") };
    t
}

fn seeded(rows: usize, cols: usize) -> Peer {
    let mut doc = Document::from_text("before\nafter");
    doc.insert_block(StoryRef::Body, &Path::top(1), Block::Table(Table::new(rows, cols, 400.0))).unwrap();
    Peer::seed(doc)
}

pub fn type_in(d: &mut Document, r: usize, c: usize, text: &str) {
    let Block::Table(t) = &*d.body[1] else { return };
    if r >= t.rows.len() || c >= t.rows[r].cells.len() {
        return;
    }
    let pos = Pos::new(StoryRef::Body, Path(vec![1, r as u32, c as u32, 0]), 0);
    let _ = d.insert_text(&pos, text, &CharProps::default());
}

/// One random change of the model, as a command would make it.
pub fn change(d: &mut Document, rng: &mut Rng, n: &mut usize) {
    let (rows, cells) = {
        let Block::Table(t) = &*d.body[1] else { return };
        (t.rows.len(), t.rows.iter().map(|r| r.cells.len()).max().unwrap_or(0))
    };
    let (r, c) = (rng.below(rows), rng.below(cells));
    match rng.below(12) {
        0..=3 => {
            *n += 1;
            type_in(d, r, c, &format!("{}", char::from_u32(0x4e00 + *n as u32).unwrap_or('x')));
        }
        4 => table_at(d, 1).insert_row(r + rng.below(2), r),
        5 if rows > 1 => table_at(d, 1).delete_row(r),
        6 => {
            let t = table_at(d, 1);
            let g = rng.below(t.cols() + 1);
            t.insert_col(g);
        }
        7 if cells > 1 => {
            let t = table_at(d, 1);
            let g = rng.below(t.cols());
            t.delete_col(g);
        }
        8 => {
            let t = table_at(d, 1);
            let (r1, g0) = (rng.below(t.rows.len()), rng.below(t.cols()));
            t.merge(r1, r1 + rng.below(2), g0, g0 + rng.below(2));
        }
        9 => {
            let t = table_at(d, 1);
            let r1 = rng.below(t.rows.len());
            let ci = rng.below(t.rows[r1].cells.len().max(1));
            if ci < t.rows[r1].cells.len() {
                t.split_cell_grid(r1, ci, 2, 1);
            }
        }
        10 => {
            let t = table_at(d, 1);
            if t.rows.len() > 1 {
                let from = rng.below(t.rows.len());
                let row = t.rows.remove(from);
                let to = rng.below(t.rows.len() + 1);
                t.rows.insert(to, row);
            }
        }
        _ => {
            let t = table_at(d, 1);
            if let Some(cell) = t.rows.get_mut(r).and_then(|row| row.cells.get_mut(c)) {
                cell.props.shading = Some(wordcraft_doc::Rgb(rng.below(255) as u8, 0, 0));
            }
        }
    }
}

#[test]
fn whatever_one_person_does_to_a_table_the_room_reads_back_as_the_model() {
    let seeds: u64 = std::env::var("WORDCRAFT_COLLAB_TABLE_SEEDS").ok().and_then(|s| s.parse().ok()).unwrap_or(300);
    for seed in 0..seeds {
        let mut rng = Rng(seed);
        let mut a = seeded(2 + rng.below(3), 2 + rng.below(3));
        let mut n = 0;
        for step in 0..25 {
            let before = a.doc.clone();
            a.step += 1;
            let r = &mut rng;
            let doc = &mut a.doc;
            change(doc, r, &mut n);
            let flushed = a.r.flush(&a.doc, a.step).map_err(|e| e.to_string());
            let checked = flushed.and_then(|_| a.r.check(&a.doc));
            if let Err(e) = checked {
                let _ = before;
                panic!("seed {seed} step {step}: {e}");
            }
        }
        let mut b = Peer::join(&a);
        assert!(a.doc.same_content(&b.doc), "seed {seed}: a joiner reads the same table");
        let _ = exchange;
        let _ = &mut b;
    }
}

fn grid(d: &Document) -> Vec<String> {
    let Block::Table(t) = &*d.body[1] else { panic!("a table") };
    t.rows
        .iter()
        .flat_map(|r| r.cells.iter())
        .map(|c| {
            c.blocks
                .iter()
                .map(|b| match &**b {
                    Block::Para(p) => p.text.clone(),
                    Block::Table(_) => "<t>".into(),
                })
                .collect::<Vec<_>>()
                .join("/")
        })
        .collect()
}

#[test]
fn typing_in_a_row_another_person_moves_stays_in_that_row() {
    let mut a = seeded(3, 2);
    for r in 0..3 {
        a.edit(|d| type_in(d, r, 0, &format!("row{r}")));
    }
    let mut b = Peer::join(&a);
    a.edit(|d| {
        let t = table_at(d, 1);
        let row = t.rows.remove(0);
        t.rows.push(row);
    });
    b.edit(|d| type_in(d, 0, 1, "TYPED"));
    exchange(&mut a, &mut b);
    exchange(&mut a, &mut b);
    assert!(a.doc.same_content(&b.doc));
    assert_eq!(grid(&a.doc), ["row1", "", "row2", "", "row0", "TYPED"]);
}

fn additive(d: &mut Document, rng: &mut Rng, n: &mut usize, typed: &mut Vec<String>, who: usize) {
    let (rows, cells) = {
        let Block::Table(t) = &*d.body[1] else { return };
        (t.rows.len(), t.rows.iter().map(|r| r.cells.len()).max().unwrap_or(0))
    };
    let (r, c) = (rng.below(rows), rng.below(cells));
    let pick = rng.below(7);
    match pick {
        0..=2 => {
            *n += 1;
            let word: String = [0x4e00u32, 0x5e00].iter().map(|b| char::from_u32(b + (who * 1000 + *n) as u32).unwrap()).collect();
            let Block::Table(t) = &*d.body[1] else { return };
            if r < t.rows.len() && c < t.rows[r].cells.len() {
                type_in(d, r, c, &word);
                typed.push(word);
            }
        }
        3 => table_at(d, 1).insert_row(r + rng.below(2), r),
        4 => {
            let t = table_at(d, 1);
            let g = rng.below(t.cols() + 1);
            t.insert_col(g);
        }
        5 => {
            let t = table_at(d, 1);
            if t.rows.len() > 1 {
                let from = rng.below(t.rows.len());
                let row = t.rows.remove(from);
                let to = rng.below(t.rows.len() + 1);
                t.rows.insert(to, row);
            }
        }
        _ => {
            let t = table_at(d, 1);
            if let Some(cell) = t.rows.get_mut(r).and_then(|row| row.cells.get_mut(c)) {
                cell.props.shading = Some(wordcraft_doc::Rgb(rng.below(255) as u8, 0, 0));
            }
        }
    }
}

#[test]
fn typing_survives_rows_columns_and_moves_made_at_once() {
    let seeds: u64 = std::env::var("WORDCRAFT_COLLAB_TABLE_SEEDS").ok().and_then(|s| s.parse().ok()).unwrap_or(300);
    for seed in 0..seeds {
        let mut rng = Rng(seed);
        let first = seeded(2 + rng.below(2), 2 + rng.below(2));
        let mut peers = vec![Peer::join(&first), Peer::join(&first), first];
        let (mut n, mut typed) = (0usize, Vec::new());
        let mut mail: Vec<Vec<Vec<u8>>> = vec![Vec::new(); 3];
        let mut seen: Vec<Vec<String>> = vec![Vec::new(); 3];
        let mut last: Vec<Vec<String>> = vec![Vec::new(); 3];
        let rows_of = |p: &Peer| -> String {
            let d = p.r.link().doc();
            let LoroValue::Map(all) = d.get_value() else { return String::new() };
            let mut out = String::new();
            for n in all.keys().filter(|n| n.starts_with("rows:") || n.starts_with("cols:")) {
                let l = d.get_movable_list(n.as_str());
                out.push_str(&format!(" {n}={:?}", l.get_value()));
            }
            out
        };
        let watch = |peers: &Vec<Peer>, seen: &mut Vec<Vec<String>>, last: &mut Vec<Vec<String>>, what: &str, typed: &Vec<String>| {
            for (i, peer) in peers.iter().enumerate() {
                let g = grid(&peer.doc).join("|");
                for w in seen[i].iter() {
                    assert!(
                        g.contains(w.as_str()),
                        "seed {seed}: peer {i} lost {w} at {what}\n before: {:?}\n after:  {g}\n hidden: {:?}\n lists: {}",
                        last[i],
                        peer.r.hidden_cell_text(),
                        rows_of(peer)
                    );
                }
                for w in typed {
                    if g.contains(w.as_str()) && !seen[i].contains(w) {
                        seen[i].push(w.clone());
                    }
                }
                last[i] = grid(&peer.doc);
            }
        };
        for step in 0..30 {
            let p = rng.below(3);
            peers[p].step += 1;
            let st = peers[p].step;
            assert!(peers[p].doc.same_content(peers[p].r.synced()), "seed {seed} step {step}: peer {p} doc is not the synced model before its op");
            let mut op_rng = Rng(rng.0);
            additive(&mut peers[p].doc, &mut rng, &mut n, &mut typed, p);
            let _ = &mut op_rng;
            let peer = &mut peers[p];
            peer.r.flush(&peer.doc, st).unwrap_or_else(|e| panic!("seed {seed} step {step}: {e}"));
            if let Err(e) = peer.r.check(&peer.doc) {
                panic!("seed {seed} step {step}: flush check {e}");
            }
            watch(&peers, &mut seen, &mut last, &format!("step {step} local on peer {p}"), &typed);
            if rng.below(2) == 0 {
                let bytes = peers[p].take();
                for (q, inbox) in mail.iter_mut().enumerate() {
                    if q != p {
                        inbox.push(bytes.clone());
                    }
                }
            }
            let q = rng.below(3);
            if !mail[q].is_empty() {
                let k = rng.below(mail[q].len());
                let bytes = mail[q].swap_remove(k);
                peers[q].receive(&bytes);
                watch(&peers, &mut seen, &mut last, &format!("step {step} receive on peer {q}"), &typed);
            }
        }
        for (p, peer) in peers.iter_mut().enumerate() {
            let bytes = peer.take();
            for (q, inbox) in mail.iter_mut().enumerate() {
                if q != p {
                    inbox.push(bytes.clone());
                }
            }
        }
        for (q, peer) in peers.iter_mut().enumerate() {
            while let Some(bytes) = mail[q].pop() {
                peer.receive(&bytes);
            }
        }
        for p in 1..3 {
            assert!(peers[0].doc.same_content(&peers[p].doc), "seed {seed}: converge");
        }
        let all = grid(&peers[0].doc).join("|");
        for w in &typed {
            assert!(all.contains(w.as_str()), "seed {seed}: {w} typed and gone: {all}\nhidden: {:?}", peers[0].r.hidden_cell_text());
        }
    }
}

fn lost(p: &Peer) -> bool {
    p.notices.iter().any(|n| matches!(n, Notice::TableLoss))
}

#[test]
fn a_row_deleted_while_someone_types_in_it_goes_and_the_typist_is_told() {
    for deleter_first in [false, true] {
        let mut a = seeded(3, 2);
        for r in 0..3 {
            a.edit(|d| type_in(d, r, 1, &format!("row{r}")));
        }
        let mut b = Peer::join(&a);
        a.edit(|d| {
            table_at(d, 1).rows.remove(1);
        });
        b.edit(|d| type_in(d, 1, 0, "TYPED"));
        if deleter_first {
            let bytes = a.take();
            b.receive(&bytes);
            let bytes = b.take();
            a.receive(&bytes);
        } else {
            let bytes = b.take();
            a.receive(&bytes);
            let bytes = a.take();
            b.receive(&bytes);
        }
        assert!(a.doc.same_content(&b.doc), "deleter_first={deleter_first}: converge");
        assert_eq!(grid(&a.doc).len(), 4, "the row is gone");
        assert!(!grid(&a.doc).join("|").contains("TYPED"));
        assert!(lost(&b), "deleter_first={deleter_first}: the typist is told");
        assert!(!lost(&a), "deleter_first={deleter_first}: the one who deleted knew");
    }
}

#[test]
fn a_table_deleted_while_someone_types_in_it_goes_and_the_typist_is_told() {
    for deleter_first in [false, true] {
        let mut a = seeded(2, 2);
        let mut b = Peer::join(&a);
        a.edit(|d| {
            d.body.remove(1);
        });
        b.edit(|d| type_in(d, 0, 1, "TYPED"));
        let (x, y) = if deleter_first { (a.take(), b.take()) } else { (b.take(), a.take()) };
        if deleter_first {
            b.receive(&x);
            a.receive(&y);
        } else {
            a.receive(&x);
            b.receive(&y);
        }
        assert!(a.doc.same_content(&b.doc), "deleter_first={deleter_first}: converge");
        assert!(!a.doc.body.iter().any(|b| matches!(&**b, Block::Table(_))));
        assert!(lost(&b), "deleter_first={deleter_first}: the typist is told");
    }
}

#[test]
fn undoing_a_row_someone_typed_in_takes_the_row_and_tells_the_typist() {
    let mut a = seeded(2, 2);
    for r in 0..2 {
        a.edit(|d| type_in(d, r, 1, &format!("row{r}")));
    }
    let mut b = Peer::join(&a);
    a.edit(|d| table_at(d, 1).insert_row(2, 1));
    let bytes = a.take();
    b.receive(&bytes);
    b.edit(|d| type_in(d, 2, 0, "TYPED"));
    let bytes = b.take();
    a.receive(&bytes);
    assert!(grid(&a.doc).join("|").contains("TYPED"));
    let step = a.step;
    a.r.undo(&mut a.doc, step, &mut []).unwrap();
    a.r.check(&a.doc).unwrap();
    let bytes = a.take();
    b.receive(&bytes);
    assert!(a.doc.same_content(&b.doc), "converge");
    assert_eq!(grid(&b.doc).len(), 4);
    assert!(lost(&b), "the typist is told");
}

#[test]
fn a_cell_with_no_block_at_all_is_read_back_as_it_was_written() {
    let mut a = seeded(2, 2);
    let shapes: [fn() -> Vec<Arc<Block>>; 4] =
        [Vec::new, || wordcraft_doc::Cell::with_text("back").blocks, || wordcraft_doc::Cell::empty().blocks, Vec::new];
    for (i, blocks) in shapes.iter().enumerate() {
        a.edit(|d| table_at(d, 1).rows[1].cells[0].blocks = blocks());
        a.step += 1;
        a.r.flush(&a.doc, a.step).unwrap();
        a.r.check(&a.doc).unwrap();
        let b = Peer::join(&a);
        assert!(a.doc.same_content(&b.doc), "step {i}: a joiner reads the cell as it is");
    }
}

#[test]
fn a_table_too_big_for_the_room_stops_the_write_instead_of_being_cut() {
    let mut doc = Document::from_text("before\nafter");
    let mut wide = Table::new(1, 2, 400.0);
    wide.grid = vec![1.0; 300];
    wide.rows[0].cells = (0..300).map(|_| wordcraft_doc::Cell::empty()).collect();
    doc.insert_block(StoryRef::Body, &Path::top(1), Block::Table(wide)).unwrap();
    let mut r = wordcraft_collab::Replica::new(wordcraft_collab::Link::new());
    assert!(matches!(r.seed(&doc), Err(wordcraft_collab::Error::TooBig)));
}
