//! Co-editing an open document through a room (plan 4.4 and §8): sessions pass the room's bytes
//! to each other by hand, with the main check on after every flush and apply.

use serde_json::{Value, json};
use wordcraft_doc::{Document, Pos, StoryRef};
use wordcraft_engine::{COLLAB_READ_ONLY, CmdError, CollabLink, Session};

fn seed(text: &str) -> Session {
    let mut s = Session::new(Document::from_text(text));
    s.collab_set_verify(true);
    s.collab_seed(CollabLink::new()).unwrap();
    assert!(s.collab_take_local().is_some(), "the seed goes to the room");
    s
}

fn join(from: &Session) -> Session {
    let link = CollabLink::new();
    link.receive(&from.collab_link().unwrap().snapshot().unwrap());
    let mut s = Session::new(Document::default());
    s.collab_set_verify(true);
    s.collab_join(link).unwrap();
    s
}

fn run(s: &mut Session, id: &str, params: Value) {
    s.run(id, &params).unwrap_or_else(|e| panic!("{id}: {e}"));
}

fn pass(from: &mut Session, to: &mut Session) {
    if let Some(bytes) = from.collab_take_local() {
        to.collab_receive(&bytes);
    }
}

fn exchange(a: &mut Session, b: &mut Session) {
    pass(a, b);
    pass(b, a);
}

fn body(s: &Session) -> String {
    s.doc.plain_text(StoryRef::Body)
}

fn clean(s: &mut Session) {
    assert_eq!(s.collab_take_violations(), Vec::<String>::new());
    assert_eq!(s.collab_check(), None);
}

#[test]
fn typing_in_two_sessions_meets_in_one_room() {
    let mut a = seed("Hello world");
    let mut b = join(&a);
    assert_eq!(body(&b), "Hello world");
    assert!(!b.dirty);

    run(&mut a, "caret.docEnd", json!({}));
    run(&mut a, "text.insert", json!({"text": "!"}));
    run(&mut b, "caret.docStart", json!({}));
    run(&mut b, "text.insert", json!({"text": ">> "}));
    run(&mut b, "text.newParagraph", json!({}));
    exchange(&mut a, &mut b);

    assert_eq!(body(&a), body(&b));
    assert_eq!(body(&a), ">> \nHello world!");
    assert!(a.doc.same_content(&b.doc));
    clean(&mut a);
    clean(&mut b);
}

#[test]
fn undo_takes_back_only_this_persons_change_and_redo_puts_it_back() {
    let mut a = seed("one two");
    let mut b = join(&a);
    run(&mut a, "caret.docStart", json!({}));
    run(&mut a, "text.insert", json!({"text": "AAA "}));
    run(&mut b, "caret.docEnd", json!({}));
    run(&mut b, "text.insert", json!({"text": " BBB"}));
    exchange(&mut a, &mut b);
    assert_eq!(body(&a), "AAA one two BBB");
    let both = a.doc.clone();

    run(&mut a, "edit.undo", json!({}));
    assert_eq!(body(&a), "one two BBB", "A's Undo leaves B's typing");
    exchange(&mut a, &mut b);
    assert_eq!(body(&b), "one two BBB");

    run(&mut a, "edit.redo", json!({}));
    exchange(&mut a, &mut b);
    assert_eq!(body(&a), "AAA one two BBB");
    assert!(a.doc.same_content(&both), "Undo then Redo is where it started");
    assert!(b.doc.same_content(&both));

    run(&mut b, "edit.undo", json!({}));
    exchange(&mut a, &mut b);
    assert_eq!(body(&a), "AAA one two");
    assert_eq!(body(&b), "AAA one two");
    clean(&mut a);
    clean(&mut b);
}

#[test]
fn undo_with_nothing_of_ones_own_leaves_others_work() {
    let mut a = seed("base");
    let mut b = join(&a);
    run(&mut b, "caret.docEnd", json!({}));
    run(&mut b, "text.insert", json!({"text": " from b"}));
    exchange(&mut a, &mut b);
    let _ = a.run("edit.undo", &json!({}));
    assert_eq!(body(&a), "base from b");
    clean(&mut a);
}

#[test]
fn a_second_document_keeps_out_of_the_first_ones_room() {
    let mut a = seed("Shared");
    let mut b = join(&a);
    let shared = a.document_id();
    let private = a.add_document(Document::from_text("Private"));
    run(&mut a, "caret.docEnd", json!({}));
    run(&mut a, "text.insert", json!({"text": " notes"}));
    assert!(!a.collab_active(), "the new document has no room");
    assert_eq!(a.collab_take_local(), None);

    a.activate(shared).unwrap();
    assert_eq!(body(&a), "Shared");
    assert_eq!(a.collab_take_local(), None, "nothing of the other document went into the room");
    run(&mut a, "caret.docEnd", json!({}));
    run(&mut a, "text.insert", json!({"text": "!"}));
    exchange(&mut a, &mut b);
    assert_eq!(body(&b), "Shared!");

    run(&mut b, "caret.docStart", json!({}));
    run(&mut b, "text.insert", json!({"text": "> "}));
    let bytes = b.collab_take_local().unwrap();
    let link = a.collab_link().unwrap();
    a.activate(private).unwrap();
    link.receive(&bytes);
    a.collab_sync();
    assert_eq!(body(&a), "Private notes", "bytes for the room never reach another document");
    a.activate(shared).unwrap();
    assert_eq!(body(&a), "> Shared!", "they arrive when the document is active again");
    clean(&mut a);
}

#[test]
fn nothing_arrives_while_an_edit_snapshot_is_alive() {
    let mut a = seed("abc");
    let mut b = join(&a);
    run(&mut b, "caret.docEnd", json!({}));
    run(&mut b, "text.insert", json!({"text": "XYZ"}));
    let bytes = b.collab_take_local().unwrap();

    let snap = a.edit_snapshot();
    run(&mut a, "caret.docStart", json!({}));
    run(&mut a, "text.insert", json!({"text": "123"}));
    a.collab_receive(&bytes);
    assert_eq!(body(&a), "123abc", "held while the snapshot can still be restored");
    a.restore(snap);
    assert_eq!(body(&a), "abcXYZ", "the restore takes back only this person's change");
    exchange(&mut a, &mut b);
    assert_eq!(body(&b), "abcXYZ");
    clean(&mut a);
    clean(&mut b);
}

#[test]
fn a_failed_command_changes_nothing_in_the_room() {
    let mut a = seed("abc");
    let mut b = join(&a);
    let before = a.collab_link().unwrap().version();
    assert!(a.run("text.insert", &json!({"text": 42})).is_err());
    assert_eq!(a.collab_take_local(), None);
    assert_eq!(a.collab_link().unwrap().version(), before);
    exchange(&mut a, &mut b);
    assert_eq!(body(&b), "abc");
}

#[test]
fn a_reader_sees_changes_but_cannot_make_them() {
    let mut a = seed("abc");
    let mut b = join(&a);
    b.collab_set_read_only(true);
    let err = b.run("text.insert", &json!({"text": "x"})).unwrap_err();
    assert!(matches!(err, CmdError::Disabled(ref m) if m.contains(COLLAB_READ_ONLY)), "{err}");
    assert_eq!(body(&b), "abc");
    run(&mut a, "caret.docEnd", json!({}));
    run(&mut a, "text.insert", json!({"text": "d"}));
    exchange(&mut a, &mut b);
    assert_eq!(body(&b), "abcd");
    run(&mut b, "caret.docEnd", json!({}));
    clean(&mut b);
}

#[test]
fn the_caret_and_find_results_follow_text_typed_elsewhere() {
    let mut a = seed("alpha beta gamma");
    let mut b = join(&a);
    run(&mut b, "edit.find", json!({"text": "gamma"}));
    let found = b.find_results().to_vec();
    assert_eq!(found, vec![(Pos::body(0, 11), Pos::body(0, 16))]);
    run(&mut b, "caret.set", json!({"pos": Pos::body(0, 6)}));

    run(&mut a, "caret.docStart", json!({}));
    run(&mut a, "text.insert", json!({"text": "12345"}));
    exchange(&mut a, &mut b);
    assert_eq!(body(&b), "12345alpha beta gamma");
    assert_eq!(b.sel.focus, Pos::body(0, 11), "the caret stays before \"beta\"");
    assert_eq!(b.find.results, vec![(Pos::body(0, 16), Pos::body(0, 21))]);

    run(&mut b, "text.insert", json!({"text": "_"}));
    exchange(&mut a, &mut b);
    assert_eq!(body(&a), "12345alpha _beta gamma");
}

#[test]
fn other_peoples_carets_come_with_their_names_and_colours() {
    let mut a = seed("Hello world");
    let mut b = join(&a);
    run(&mut a, "caret.set", json!({"pos": Pos::body(0, 6)}));
    let presence = a.collab_presence().unwrap();
    b.collab_set_participant("a", "Ann", [200, 40, 40], &presence);
    let carets = b.collab_carets();
    assert_eq!(carets.len(), 1);
    assert_eq!((carets[0].name.as_str(), carets[0].color), ("Ann", [200, 40, 40]));
    assert_eq!(carets[0].head, Pos::body(0, 6));

    run(&mut b, "caret.docStart", json!({}));
    run(&mut b, "text.insert", json!({"text": "Oh, "}));
    assert_eq!(b.collab_carets()[0].head, Pos::body(0, 10), "the caret stays before \"world\"");
    b.collab_remove_participant("a");
    assert!(b.collab_carets().is_empty());
    let _ = &mut a;
}

#[test]
fn two_people_typing_in_different_cells_of_one_table_keep_both() {
    let mut a = seed("x");
    run(&mut a, "insert.table", json!({"rows": 1, "cols": 2}));
    let mut b = join(&a);
    assert_eq!(a.collab_take_messages(), Vec::<String>::new());
    run(&mut a, "text.insert", json!({"text": "from a"}));
    assert!(a.sel.focus.path.cell().is_some(), "A's caret is in the table");
    let t = b.doc.body.iter().position(|blk| matches!(**blk, wordcraft_doc::Block::Table(_))).unwrap();
    let cell = Pos::new(StoryRef::Body, wordcraft_doc::Path(vec![t as u32, 0, 1, 0]), 0);
    run(&mut b, "caret.set", json!({"pos": cell}));
    run(&mut b, "text.insert", json!({"text": "from b"}));
    exchange(&mut a, &mut b);
    pass(&mut a, &mut b);
    assert!(a.doc.same_content(&b.doc));
    assert_eq!(cell_texts(&a), ["from a", "from b"]);
    let told: Vec<String> = a.collab_take_messages().into_iter().chain(b.collab_take_messages()).collect();
    assert!(told.is_empty(), "nothing was dropped: {told:?}");
    clean(&mut a);
    clean(&mut b);
}

fn table_block(s: &Session) -> Option<usize> {
    s.doc.body.iter().position(|blk| matches!(**blk, wordcraft_doc::Block::Table(_)))
}

fn cell_texts(s: &Session) -> Vec<String> {
    let Some(t) = table_block(s) else { return Vec::new() };
    let wordcraft_doc::Block::Table(t) = &*s.doc.body[t] else { return Vec::new() };
    t.rows
        .iter()
        .flat_map(|r| r.cells.iter())
        .map(|c| {
            c.blocks
                .iter()
                .map(|b| match &**b {
                    wordcraft_doc::Block::Para(p) => p.text.clone(),
                    wordcraft_doc::Block::Table(_) => "<table>".into(),
                })
                .collect::<Vec<_>>()
                .join("/")
        })
        .collect()
}

fn in_cell(s: &mut Session, r: usize, c: usize) {
    let Some(t) = table_block(s) else { return };
    let pos = Pos::new(StoryRef::Body, wordcraft_doc::Path(vec![t as u32, r as u32, c as u32, 0]), 0);
    let _ = s.run("caret.set", &json!({"pos": pos}));
}

fn dims(s: &Session) -> (usize, usize) {
    let Some(t) = table_block(s) else { return (0, 0) };
    let wordcraft_doc::Block::Table(t) = &*s.doc.body[t] else { return (0, 0) };
    (t.rows.len(), t.rows.iter().map(|r| r.cells.len()).max().unwrap_or(0))
}

/// One random step in a table: put the caret in a random cell, then type, change the table's
/// shape, move rows, shade, undo or redo.
fn table_step(s: &mut Session, rng: &mut Rng, who: usize, count: &mut usize, destructive: bool, small: bool, typed: &mut Vec<String>) {
    let (rows, cols) = dims(s);
    if rows > 0 && cols > 0 {
        in_cell(s, rng.below(rows), rng.below(cols));
    }
    let pick = if destructive { rng.below(16) } else { [0, 1, 2, 3, 4, 6, 8, 12, 13][rng.below(9)] };
    match pick {
        0..=5 => {
            *count += 1;
            if small {
                let letter = ["a", "b"][rng.below(2)];
                let _ = s.run("text.insert", &json!({"text": letter}));
                return;
            }
            let word = ['\u{4e00}', '\u{5e00}']
                .iter()
                .enumerate()
                .map(|(i, base)| char::from_u32(*base as u32 + (who * 1000 + *count) as u32 + i as u32 * 0x2000).unwrap())
                .collect::<String>();
            if s.run("text.insert", &json!({"text": word})).is_ok() {
                typed.push(word);
            }
        }
        6 => {
            let _ = s.run(["table.insertRowAbove", "table.insertRowBelow"][rng.below(2)], &json!({}));
        }
        7 => {
            let _ = s.run("table.deleteRow", &json!({}));
        }
        8 => {
            let _ = s.run(["table.insertColumnLeft", "table.insertColumnRight"][rng.below(2)], &json!({}));
        }
        9 => {
            let _ = s.run("table.deleteColumn", &json!({}));
        }
        10 => {
            for _ in 0..1 + rng.below(2) {
                let _ = s.run("caret.right", &json!({"extend": true}));
            }
            let _ = s.run("table.merge", &json!({}));
        }
        11 => {
            let _ = s.run("table.split", &json!({"columns": 2, "rows": 1}));
        }
        12 => {
            let _ = s.run("table.sort", &json!({"column": rng.below(3), "descending": rng.below(2) == 0}));
        }
        13 => {
            let color = ["#ff0000", "#00ff00", "#0000ff"][rng.below(3)];
            let _ = s.run("table.shading", &json!({"color": color}));
        }
        14 => {
            let _ = s.run("edit.undo", &json!({}));
        }
        _ => {
            let _ = s.run("edit.redo", &json!({}));
        }
    }
}

/// Three people edit one table with typing, rows, columns, merges, sorts, shading and undo, with
/// bytes arriving late, repeated and out of order: they converge and the room never differs from
/// the model.
fn tables_converge(seed_value: u64, destructive: bool) {
    tables_converge_with(seed_value, destructive, false);
}

fn tables_converge_with(seed_value: u64, destructive: bool, small: bool) {
    let mut rng = Rng(seed_value);
    let ids = [seed_value.wrapping_mul(7919) + 11, seed_value.wrapping_mul(104_729) + 5000, seed_value.wrapping_mul(1_299_709) + 123_457];
    let mut first = seed_as("start", ids[0]);
    run(&mut first, "insert.table", json!({"rows": 2 + rng.below(2), "cols": 2 + rng.below(2)}));
    let mut peers = vec![join_as(&first, ids[1]), join_as(&first, ids[2]), first];
    peers.rotate_right(1);
    let mut mail: Vec<Vec<Vec<u8>>> = vec![Vec::new(); 3];
    let mut count = [0usize; 3];
    let mut typed: Vec<String> = Vec::new();
    for _ in 0..30 {
        let p = rng.below(3);
        table_step(&mut peers[p], &mut rng, p, &mut count[p], destructive, small, &mut typed);
        if rng.below(2) == 0
            && let Some(bytes) = peers[p].collab_take_local()
        {
            for (q, inbox) in mail.iter_mut().enumerate() {
                if q != p {
                    inbox.push(bytes.clone());
                }
            }
        }
        let q = rng.below(3);
        if !mail[q].is_empty() {
            let k = rng.below(mail[q].len());
            let bytes = if rng.below(4) == 0 { mail[q][k].clone() } else { mail[q].swap_remove(k) };
            peers[q].collab_receive(&bytes);
        }
    }
    for (p, peer) in peers.iter_mut().enumerate() {
        if let Some(bytes) = peer.collab_take_local() {
            for (q, inbox) in mail.iter_mut().enumerate() {
                if q != p {
                    inbox.push(bytes.clone());
                }
            }
        }
    }
    for (q, inbox) in mail.iter_mut().enumerate() {
        while !inbox.is_empty() {
            let k = rng.below(inbox.len());
            let bytes = inbox.swap_remove(k);
            peers[q].collab_receive(&bytes);
        }
    }
    for p in &mut peers {
        assert_eq!(p.collab_take_violations(), Vec::<String>::new(), "seed {seed_value}");
        assert!(p.collab_active(), "seed {seed_value}: {:?}", p.collab_stopped());
    }
    for p in 1..3 {
        assert_eq!(cell_texts(&peers[0]), cell_texts(&peers[p]), "seed {seed_value}");
        assert!(peers[0].doc.same_content(&peers[p].doc), "seed {seed_value}");
    }
    if !destructive {
        let all = cell_texts(&peers[0]).join("|");
        for word in &typed {
            assert!(all.contains(word.as_str()), "seed {seed_value}: {word} was typed and is gone: {all}");
        }
    }
}

#[test]
fn three_sessions_editing_one_table_converge_whatever_bytes_arrive() {
    if let Ok(one) = std::env::var("WORDCRAFT_COLLAB_SEED") {
        tables_converge(one.parse().unwrap(), std::env::var_os("WORDCRAFT_COLLAB_ADDITIVE").is_none());
        return;
    }
    let seeds: u64 = std::env::var("WORDCRAFT_COLLAB_TABLE_SEEDS").ok().and_then(|s| s.parse().ok()).unwrap_or(64);
    for seed_value in 0..seeds {
        tables_converge(seed_value, true);
    }
}

/// Two letters only, so rows and cells are often equal and the room cannot tell them apart by
/// their text: the people still converge and the room still equals the model.
#[test]
fn three_sessions_typing_two_letters_in_one_table_converge() {
    if let Ok(one) = std::env::var("WORDCRAFT_COLLAB_SEED") {
        tables_converge_with(one.parse().unwrap(), true, true);
        return;
    }
    let seeds: u64 = std::env::var("WORDCRAFT_COLLAB_TABLE_SEEDS").ok().and_then(|s| s.parse().ok()).unwrap_or(64);
    for seed_value in (0..seeds).chain([128]) {
        tables_converge_with(seed_value, true, true);
    }
}

#[test]
fn typing_in_a_table_nested_in_a_cell_meets_typing_in_the_cells_around_it() {
    for seed_value in 0..8u64 {
        let mut rng = Rng(seed_value);
        let mut first = seed("start");
        run(&mut first, "insert.table", json!({"rows": 2, "cols": 2}));
        in_cell(&mut first, 0, 0);
        run(&mut first, "insert.table", json!({"rows": 2, "cols": 2}));
        let mut a = join(&first);
        let mut b = join(&first);
        pass(&mut first, &mut a);
        pass(&mut first, &mut b);
        run(&mut a, "text.insert", json!({"text": "inner"}));
        in_cell(&mut b, rng.below(2), 1);
        run(&mut b, "text.insert", json!({"text": "outer"}));
        exchange(&mut a, &mut b);
        clean(&mut a);
        clean(&mut b);
        assert!(a.doc.same_content(&b.doc), "seed {seed_value}");
        let all = format!("{:?}", a.doc.body);
        assert!(all.contains("inner") && all.contains("outer"), "seed {seed_value}: both people's words are in the table");
        assert!(all.matches("Table(").count() >= 2, "seed {seed_value}: the table is nested");
    }
}

#[test]
fn a_caret_in_a_cell_stays_in_its_row_when_someone_adds_a_row_above() {
    let mut a = seed("start");
    run(&mut a, "insert.table", json!({"rows": 3, "cols": 2}));
    let mut b = join(&a);
    pass(&mut a, &mut b);
    in_cell(&mut a, 1, 1);
    run(&mut a, "text.insert", json!({"text": "mine"}));
    in_cell(&mut b, 1, 0);
    run(&mut b, "table.insertRowAbove", json!({}));
    exchange(&mut a, &mut b);
    clean(&mut a);
    let path = &a.sel.focus.path.0;
    assert_eq!((path[1], path[2]), (2, 1), "the caret follows its row down: {path:?}");
    run(&mut a, "text.insert", json!({"text": "!"}));
    exchange(&mut a, &mut b);
    assert!(a.doc.same_content(&b.doc));
    assert!(cell_texts(&b).iter().any(|t| t.to_lowercase().contains("mine!")), "{:?}", cell_texts(&b));
}

#[test]
fn two_people_adding_rows_at_once_each_keep_their_caret_in_their_own_row() {
    let mut a = seed("start");
    run(&mut a, "insert.table", json!({"rows": 3, "cols": 2}));
    let mut b = join(&a);
    pass(&mut a, &mut b);
    in_cell(&mut a, 0, 0);
    in_cell(&mut b, 0, 1);
    run(&mut a, "table.insertRowBelow", json!({}));
    run(&mut b, "table.insertRowBelow", json!({}));
    run(&mut a, "text.insert", json!({"text": "last words"}));
    exchange(&mut a, &mut b);
    clean(&mut a);
    clean(&mut b);
    let texts = cell_texts(&a);
    let row = texts.iter().position(|t| t == "Last words" || t == "last words").expect("her words") / 2;
    let path = &a.sel.focus.path.0;
    assert_eq!((path[1] as usize, a.sel.focus.off), (row, 10), "her caret is after her words: {path:?} {texts:?}");
}

#[test]
fn another_persons_caret_in_a_cell_stays_in_its_row_when_a_row_is_added_above() {
    let mut a = seed("start");
    run(&mut a, "insert.table", json!({"rows": 3, "cols": 2}));
    let mut b = join(&a);
    in_cell(&mut a, 1, 0);
    run(&mut a, "text.insert", json!({"text": "hers"}));
    pass(&mut a, &mut b);
    b.collab_set_participant("a", "Ann", [200, 40, 40], &a.collab_presence().unwrap());
    assert_eq!(b.collab_carets()[0].head, a.sel.focus);
    in_cell(&mut b, 0, 1);
    run(&mut b, "table.insertRowBelow", json!({}));
    let head = &b.collab_carets()[0].head;
    assert_eq!((&head.path.0[1..3], head.off), (&[2, 0][..], 4), "her caret is still after her word");
}

#[test]
fn typing_in_an_added_row_keeps_the_caret_when_someone_adds_a_row_above_it() {
    let mut host = seed("Report\nIntro");
    run(&mut host, "caret.docEnd", json!({}));
    run(&mut host, "insert.table", json!({"rows": 3, "cols": 2}));
    let (mut a, mut b) = (join(&host), join(&host));
    in_cell(&mut a, 0, 0);
    in_cell(&mut b, 0, 1);
    run(&mut a, "text.insert", json!({"text": "and Ann "}));
    run(&mut a, "table.insertRowBelow", json!({}));
    run(&mut b, "text.insert", json!({"text": "and Bob "}));
    exchange(&mut a, &mut b);
    let row = a.sel.focus.path.0[1];
    run(&mut b, "table.insertRowBelow", json!({}));
    run(&mut a, "text.insert", json!({"text": "last words "}));
    exchange(&mut a, &mut b);
    clean(&mut a);
    clean(&mut b);
    let path = &a.sel.focus.path.0;
    assert_eq!((path[1], a.sel.focus.off), (row + 1, 11), "{path:?} {:?}", cell_texts(&a));
}

#[test]
fn a_table_the_room_cannot_hold_stops_co_editing_and_stays_in_the_document() {
    let mut a = seed("start");
    run(&mut a, "insert.table", json!({"rows": 500, "cols": 63}));
    assert!(a.collab_stopped().is_some(), "co-editing stopped");
    assert!(!a.collab_active());
    let (rows, cols) = dims(&a);
    assert_eq!((rows, cols), (500, 63), "the table is still in the document");
    run(&mut a, "text.insert", json!({"text": "still typing"}));
}

/// With only typing, row and column inserts, sorts and shading, no one's typing is ever lost.
#[test]
fn typing_around_rows_columns_and_sorts_in_a_table_loses_nothing() {
    let seeds: u64 = std::env::var("WORDCRAFT_COLLAB_TABLE_SEEDS").ok().and_then(|s| s.parse().ok()).unwrap_or(64);
    for seed_value in 0..seeds {
        tables_converge(seed_value, false);
    }
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

const WORDS: [&str; 6] = ["a", "bc", "def ", "é", "\u{1f600}", "xyz "];

/// One random step of one person: a command, an undo group, a rollback or an input method's
/// replacement. Bytes from the others may arrive while an edit snapshot is alive.
#[test]
fn a_picture_shows_once_its_content_is_handed_over_and_people_are_told_until_then() {
    let mut doc = Document::from_text("body");
    doc.add_media(vec![1, 2, 3, 4], "png");
    let mut a = Session::new(doc);
    a.collab_set_verify(true);
    a.collab_seed(CollabLink::new()).unwrap();
    assert!(a.collab_take_local().is_some());
    let mut b = join(&a);
    assert!(b.doc.media.is_empty());
    let told = b.collab_take_messages();
    assert_eq!(told.len(), 1);
    assert!(told[0].contains("have not arrived"), "{told:?}");
    for (_, bytes) in a.collab_uploads() {
        b.collab_add_blob(bytes.to_vec());
    }
    assert!(a.doc.same_content(&b.doc));
    assert_eq!(b.collab_wanted(), Vec::<String>::new());
    assert_eq!(b.collab_take_messages(), Vec::<String>::new());
    clean(&mut a);
    clean(&mut b);
}

fn random_step(s: &mut Session, rng: &mut Rng, mail: &mut Vec<Vec<u8>>) {
    match rng.below(14) {
        0..=3 => {
            let w = WORDS[rng.below(WORDS.len())];
            let _ = s.run("text.insert", &json!({"text": w}));
        }
        4 => {
            let _ = s.run("text.newParagraph", &json!({}));
        }
        5 => {
            let _ = s.run("text.backspace", &json!({}));
        }
        6 => {
            let id = ["caret.left", "caret.right", "caret.docStart", "caret.docEnd", "caret.up", "caret.down"][rng.below(6)];
            let _ = s.run(id, &json!({}));
            for _ in 0..rng.below(4) {
                let _ = s.run("caret.right", &json!({"extend": true}));
            }
        }
        7 => {
            let _ = s.run("format.bold", &json!({}));
        }
        8 => {
            let _ = s.run("edit.undo", &json!({}));
        }
        9 => {
            let _ = s.run("edit.redo", &json!({}));
        }
        10 => {
            assert!(s.run("text.insert", &json!({"text": 7})).is_err());
        }
        11 => {
            let snap = s.edit_snapshot();
            let _ = s.run("text.insert", &json!({"text": "tmp"}));
            if let Some(bytes) = mail.pop() {
                s.collab_receive(&bytes);
            }
            s.restore(snap);
        }
        12 => {
            if s.run("text.backspace", &json!({})).is_ok() {
                s.join_next_ime_text_replacement();
                let _ = s.run("text.insert", &json!({"text": "\u{1ea1}"}));
            }
        }
        _ => {
            s.join_next_undo();
            let _ = s.run("text.insert", &json!({"text": "j"}));
        }
    }
}

fn converge(seed_value: u64) {
    let mut rng = Rng(seed_value);
    let first = seed("The quick brown fox\njumps over\nthe lazy dog");
    let mut peers = vec![join(&first), join(&first), first];
    peers.rotate_right(1);
    let mut mail: Vec<Vec<Vec<u8>>> = vec![Vec::new(); 3];
    for _ in 0..40 {
        let p = rng.below(3);
        random_step(&mut peers[p], &mut rng, &mut mail[p]);
        if rng.below(3) == 0
            && let Some(bytes) = peers[p].collab_take_local()
        {
            for (q, inbox) in mail.iter_mut().enumerate() {
                if q != p {
                    inbox.push(bytes.clone());
                }
            }
        }
        let q = rng.below(3);
        if !mail[q].is_empty() {
            let k = rng.below(mail[q].len());
            let bytes = if rng.below(4) == 0 { mail[q][k].clone() } else { mail[q].swap_remove(k) };
            peers[q].collab_receive(&bytes);
        }
    }
    for (p, peer) in peers.iter_mut().enumerate() {
        if let Some(bytes) = peer.collab_take_local() {
            for (q, inbox) in mail.iter_mut().enumerate() {
                if q != p {
                    inbox.push(bytes.clone());
                }
            }
        }
    }
    for (q, inbox) in mail.iter_mut().enumerate() {
        while !inbox.is_empty() {
            let k = rng.below(inbox.len());
            let bytes = inbox.swap_remove(k);
            peers[q].collab_receive(&bytes);
        }
    }
    for p in &mut peers {
        assert_eq!(p.collab_take_violations(), Vec::<String>::new(), "seed {seed_value}");
        assert!(p.collab_active(), "seed {seed_value}: {:?}", p.collab_stopped());
    }
    for p in 1..3 {
        assert_eq!(body(&peers[0]), body(&peers[p]), "seed {seed_value}");
        assert!(peers[0].doc.same_content(&peers[p].doc), "seed {seed_value}");
    }
}

#[test]
fn three_sessions_converge_whatever_they_run_and_however_bytes_arrive() {
    if let Ok(one) = std::env::var("WORDCRAFT_COLLAB_SEED") {
        converge(one.parse().unwrap());
        return;
    }
    let seeds: u64 = std::env::var("WORDCRAFT_COLLAB_SEEDS").ok().and_then(|s| s.parse().ok()).unwrap_or(24);
    for seed_value in 0..seeds {
        converge(seed_value);
    }
}

/// The undo property: alone in a room, every command, Undo and Redo leaves the document and the
/// selection exactly as the same commands do without a room. Alone, nothing arrives between a
/// step and its undo, so where the room's result differs from the step's snapshot the snapshot
/// is kept and the room is told; the room's own result is only checked where several people edit.
#[test]
fn alone_in_a_room_every_step_and_undo_matches_the_session_without_one() {
    let seeds: u64 = std::env::var("WORDCRAFT_COLLAB_SEEDS").ok().and_then(|s| s.parse().ok()).unwrap_or(24);
    for seed_value in 0..seeds {
        let text = "The quick brown fox\njumps over\nthe lazy dog";
        let mut alone = Session::new(Document::from_text(text));
        let mut roomed = seed(text);
        let (mut r1, mut r2) = (Rng(seed_value), Rng(seed_value));
        for step in 0..60 {
            random_step(&mut alone, &mut r1, &mut Vec::new());
            random_step(&mut roomed, &mut r2, &mut Vec::new());
            assert!(alone.doc.same_content(&roomed.doc), "seed {seed_value} step {step}: {:?} vs {:?}", body(&alone), body(&roomed));
            assert_eq!(alone.sel, roomed.sel, "seed {seed_value} step {step}");
            assert_eq!((alone.can_undo(), alone.can_redo()), (roomed.can_undo(), roomed.can_redo()), "seed {seed_value} step {step}");
        }
        clean(&mut roomed);
    }
}

/// `doc` seeded into a room and read back by someone who joins it, pictures handed over.
fn through_a_room(doc: &Document) -> Result<Document, String> {
    use wordcraft_engine::collab::{Link, Replica};
    let mut seeder = Replica::new(Link::new());
    seeder.seed(doc).map_err(|e| e.to_string())?;
    let link = Link::new();
    link.receive(&seeder.link().snapshot().map_err(|e| e.to_string())?);
    let (mut joiner, _) = Replica::join(link).map_err(|e| e.to_string())?;
    for (_, bytes) in seeder.take_uploads() {
        joiner.add_blob(bytes.to_vec());
    }
    let mut joined = joiner.synced().clone();
    joiner.apply(&mut joined, &mut []).map_err(|e| e.to_string())?;
    Ok(joined)
}

/// The schema gate (§8): a file opened, sent through a room and saved is the file opened and
/// saved, over the validator's calibration set and the built-in documents saved in each format
/// that writes what it read. Markup kept from an `.odt` (what only that writer uses) does not
/// cross a room, so those files are measured, not held to it.
#[test]
fn a_file_through_a_room_saves_as_it_does_without_one() {
    use wordcraft_engine::io::{open_bytes, save_bytes};
    let mut files: Vec<(String, Vec<u8>)> = Vec::new();
    let calibration = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../validate/corpus/calibration");
    let mut names: Vec<_> = std::fs::read_dir(&calibration).unwrap().filter_map(|e| e.ok().map(|e| e.path())).collect();
    names.sort();
    for p in names {
        files.push((p.file_name().unwrap().to_string_lossy().into_owned(), std::fs::read(&p).unwrap()));
    }
    let built_in = [
        ("sample", wordcraft_engine::sample::sample_document()),
        ("letter", wordcraft_engine::sample::letter()),
        ("resume", wordcraft_engine::sample::resume()),
        ("report", wordcraft_engine::sample::report()),
    ];
    for (name, doc) in &built_in {
        for ext in ["docx", "odt", "rtf"] {
            let file = format!("{name}.{ext}");
            files.push((file.clone(), save_bytes(&file, doc).unwrap()));
        }
    }
    let (mut checked, mut kept_drift, mut failures) = (0, Vec::new(), Vec::new());
    for (name, bytes) in &files {
        let Ok(doc) = open_bytes(name, bytes) else { continue };
        checked += 1;
        let direct = save_bytes(name, &doc).unwrap();
        let joined = match through_a_room(&doc) {
            Ok(d) => d,
            Err(e) => {
                failures.push(format!("{name}: {e}"));
                continue;
            }
        };
        if !joined.same_content(&doc) {
            failures.push(format!("{name}: the model read from the room differs"));
            continue;
        }
        if save_bytes(name, &joined).unwrap() == direct {
            continue;
        }
        let mut forgotten = doc.clone();
        forgotten.kept.clear();
        if save_bytes(name, &forgotten).unwrap() == save_bytes(name, &joined).unwrap() {
            kept_drift.push(name.clone());
        } else {
            failures.push(format!("{name}: the saved file differs"));
        }
    }
    eprintln!("schema gate: {checked} files opened, {} differ only by markup kept from the file: {kept_drift:?}", kept_drift.len());
    assert!(checked >= 30, "{checked}");
    assert!(kept_drift.iter().all(|n| n.ends_with(".odt")), "{kept_drift:?}");
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn text_boxes_added_at_once_by_two_people_both_stay() {
    let mut a = seed("one two three");
    let mut b = join(&a);
    run(&mut a, "caret.docStart", json!({}));
    run(&mut a, "insert.textBox", json!({"text": "Ann's box"}));
    run(&mut b, "caret.docEnd", json!({}));
    run(&mut b, "insert.textBox", json!({"text": "Bob's box"}));
    exchange(&mut a, &mut b);
    exchange(&mut a, &mut b);
    let boxes = |s: &Session| {
        let mut t: Vec<String> = s.doc.parts.keys().map(|k| s.doc.plain_text(StoryRef::Part(*k))).collect();
        t.sort();
        t
    };
    assert_eq!(boxes(&a), ["Ann's box", "Bob's box"]);
    assert_eq!(boxes(&b), boxes(&a));
    assert!(a.collab_take_messages().is_empty());
    assert!(b.collab_take_messages().is_empty());
    clean(&mut a);
    clean(&mut b);
}

fn base64(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in bytes.chunks(3) {
        let n = (u32::from(c[0]) << 16) | (u32::from(*c.get(1).unwrap_or(&0)) << 8) | u32::from(*c.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= c.len() {
                out.push(T[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn png_of(rgb: [u8; 3]) -> Vec<u8> {
    let img = image::RgbaImage::from_pixel(4, 4, image::Rgba([rgb[0], rgb[1], rgb[2], 255]));
    wordcraft_geom::picture::encode_format(&image::DynamicImage::from(img), image::ImageFormat::Png).unwrap()
}

#[test]
fn pictures_added_at_once_by_two_people_get_their_own_names() {
    let mut a = seed("pictures");
    let mut b = join(&a);
    let (red, blue) = (png_of([200, 0, 0]), png_of([0, 0, 200]));
    run(&mut a, "caret.docStart", json!({}));
    run(&mut a, "insert.picture", json!({"data": base64(&red), "width": 40}));
    run(&mut b, "caret.docEnd", json!({}));
    run(&mut b, "insert.picture", json!({"data": base64(&blue), "width": 40}));
    for _ in 0..2 {
        exchange(&mut a, &mut b);
        for (hash, bytes) in a.collab_uploads() {
            let _ = hash;
            b.collab_add_blob(bytes.to_vec());
        }
        for (_, bytes) in b.collab_uploads() {
            a.collab_add_blob(bytes.to_vec());
        }
    }
    exchange(&mut a, &mut b);
    assert_eq!(a.doc.media.len(), 2, "{:?}", a.doc.media.keys().collect::<Vec<_>>());
    assert_eq!(b.doc.media.len(), 2);
    assert!(a.doc.same_content(&b.doc));
    let told = a.collab_take_messages();
    assert!(told.iter().all(|m| m.contains("have not arrived")), "{told:?}");
    assert!(told.len() <= 1, "{told:?}");
    assert!(b.collab_wanted().is_empty() && a.collab_wanted().is_empty());
    clean(&mut a);
    clean(&mut b);
}

/// Tokens a person types are made of characters no other token has, so a whole-token insert
/// cannot be aligned with a neighbour's characters (a limit of diffing text without the caret).
fn token(who: usize, n: usize) -> String {
    let unique = char::from_u32(0x4e00 + (who * 1000 + n) as u32).unwrap();
    format!("{}{unique}", ['A', 'B', 'C'][who])
}

fn tokens(s: &Session, who: char) -> Vec<String> {
    let mut t: Vec<String> = body(s).split_whitespace().filter(|w| w.starts_with(who)).map(str::to_owned).collect();
    t.sort();
    t
}
fn settle(peers: &mut [Session]) {
    for _ in 0..3 {
        for p in 0..peers.len() {
            if let Some(bytes) = peers[p].collab_take_local() {
                for (q, o) in peers.iter_mut().enumerate() {
                    if q != p {
                        o.collab_receive(&bytes);
                    }
                }
            }
        }
    }
}

/// The multi-person undo property: whatever order several people type, undo and redo in, Undo
/// takes back only the undoing person's own tokens, everyone converges, and Redo brings back
/// exactly what that person's Undo took.
fn multi_undo(seed_value: u64) {
    let mut rng = Rng(seed_value);
    let first = seed("start ");
    let second = join(&first);
    let third = join(&first);
    let mut peers = vec![first, second, third];
    let names = ['A', 'B', 'C'];
    let mut count = [0usize; 3];
    for _ in 0..40 {
        let p = rng.below(3);
        let op = rng.below(6);
        match op {
            0..=2 => {
                let at = if rng.below(2) == 0 { "caret.docStart" } else { "caret.docEnd" };
                run(&mut peers[p], at, json!({}));
                count[p] += 1;
                run(&mut peers[p], "text.insert", json!({"text": format!("{} ", token(p, count[p]))}));
            }
            3 => {
                let _ = peers[p].run("edit.undo", &json!({}));
            }
            4 => {
                let _ = peers[p].run("edit.redo", &json!({}));
            }
            _ => {}
        }
        if rng.below(2) == 0 {
            settle(&mut peers);
        }
    }
    settle(&mut peers);
    for p in 1..3 {
        assert!(peers[0].doc.same_content(&peers[p].doc), "seed {seed_value}: converge");
    }
    let who = rng.below(3);
    for _ in 0..200 {
        let was = body(&peers[who]);
        let _ = peers[who].run("edit.redo", &json!({}));
        settle(&mut peers);
        if body(&peers[who]) == was {
            break;
        }
    }
    let before: Vec<Vec<String>> = names.iter().map(|n| tokens(&peers[0], *n)).collect();
    for _ in 0..200 {
        let was = body(&peers[who]);
        let _ = peers[who].run("edit.undo", &json!({}));
        settle(&mut peers);
        if body(&peers[who]) == was {
            break;
        }
    }
    assert_eq!(tokens(&peers[0], names[who]), Vec::<String>::new(), "seed {seed_value}: all of {}'s own tokens undone", names[who]);
    for o in 0..3 {
        if o != who {
            assert_eq!(tokens(&peers[0], names[o]), before[o], "seed {seed_value}: {} untouched by {}'s Undo", names[o], names[who]);
        }
    }
    for p in 1..3 {
        assert!(peers[0].doc.same_content(&peers[p].doc), "seed {seed_value}: converge after undo");
    }
    for _ in 0..200 {
        let was = body(&peers[who]);
        let _ = peers[who].run("edit.redo", &json!({}));
        settle(&mut peers);
        if body(&peers[who]) == was {
            break;
        }
    }
    assert_eq!(tokens(&peers[0], names[who]), before[who], "seed {seed_value}: Redo brings back what Undo took");
    for p in &mut peers {
        clean(p);
    }
}

#[test]
fn several_people_undoing_and_redoing_only_ever_move_their_own_changes() {
    let seeds: u64 = std::env::var("WORDCRAFT_COLLAB_SEEDS").ok().and_then(|s| s.parse().ok()).unwrap_or(24);
    for s in 0..seeds {
        multi_undo(s);
    }
}

#[test]
fn a_participants_name_is_cut_to_a_sane_length() {
    let a = seed("x");
    let mut b = join(&a);
    b.collab_set_participant("p1", &"n".repeat(5000), [1, 2, 3], &[]);
    b.collab_remove_participant("p1");
    let told = b.collab_take_presence_events();
    assert!(matches!(&told[..], [wordcraft_engine::PresenceEvent::Left { name }] if name.chars().count() == 64), "{told:?}");
}

/// Each character of the body with who made it as a tracked insertion, if it still is one.
fn tracked_inserts(s: &Session) -> Vec<(char, Option<String>)> {
    let mut out = Vec::new();
    for b in &s.doc.body {
        let wordcraft_doc::Block::Para(p) = &**b else { continue };
        let mut runs = p.runs.iter().flat_map(|r| std::iter::repeat_n(r.props.ins, r.len));
        for c in p.text.chars() {
            let ins = runs.by_ref().take(c.len_utf8()).last().flatten();
            out.push((c, ins.and_then(|i| s.doc.revisions.get(i as usize)).map(|r| r.author.clone())));
        }
    }
    out
}

fn seed_as(text: &str, peer: u64) -> Session {
    let mut s = Session::new(Document::from_text(text));
    s.collab_set_verify(true);
    let link = CollabLink::new();
    link.doc().set_peer_id(peer).unwrap();
    s.collab_seed(link).unwrap();
    assert!(s.collab_take_local().is_some());
    s
}

fn join_as(from: &Session, peer: u64) -> Session {
    let link = CollabLink::new();
    link.doc().set_peer_id(peer).unwrap();
    link.receive(&from.collab_link().unwrap().snapshot().unwrap());
    let mut s = Session::new(Document::default());
    s.collab_set_verify(true);
    s.collab_join(link).unwrap();
    s
}

fn author(name: &str, mut s: Session) -> Session {
    s.author = name.to_string();
    s.run("review.trackChanges", &json!({"value": true})).unwrap();
    s
}

#[test]
fn two_people_tracking_changes_at_once_each_keep_their_own_revision() {
    for order in [false, true] {
        let mut a = author("Ann", seed("one two three"));
        let mut b = author("Bob", join(&a));
        let mut c = author("Cy", join(&a));
        run(&mut a, "caret.docStart", json!({}));
        run(&mut a, "text.insert", json!({"text": "A"}));
        run(&mut b, "caret.docEnd", json!({}));
        run(&mut b, "text.insert", json!({"text": "B"}));
        run(&mut c, "caret.docEnd", json!({}));
        run(&mut c, "caret.left", json!({}));
        run(&mut c, "text.insert", json!({"text": "C"}));
        let (ma, mb, mc) = (a.collab_take_local().unwrap(), b.collab_take_local().unwrap(), c.collab_take_local().unwrap());
        let all = [&ma, &mb, &mc];
        for (s, skip) in [(&mut a, 0), (&mut b, 1), (&mut c, 2)] {
            let mut order_of: Vec<usize> = (0..3).filter(|i| *i != skip).collect();
            if order {
                order_of.reverse();
            }
            for i in order_of {
                s.collab_receive(all[i]);
            }
        }
        assert!(a.doc.same_content(&b.doc) && b.doc.same_content(&c.doc), "order {order}: converge");
        let t = tracked_inserts(&a);
        for (ch, who) in [('A', "Ann"), ('B', "Bob"), ('C', "Cy")] {
            let found = t.iter().find(|(c, _)| *c == ch).unwrap_or_else(|| panic!("{ch} is in the text"));
            assert_eq!(found.1.as_deref(), Some(who), "order {order}: {ch} is {who}'s tracked insertion");
        }
        assert_eq!(a.doc.revisions.len(), 3, "order {order}: one revision each");
        clean(&mut a);
        clean(&mut b);
        clean(&mut c);
    }
}

#[test]
fn accepting_all_while_another_tracks_a_new_change_keeps_the_new_change_tracked() {
    let mut a = author("Ann", seed("one two"));
    let mut b = author("Bob", join(&a));
    run(&mut a, "caret.docEnd", json!({}));
    run(&mut a, "text.insert", json!({"text": " AAA"}));
    exchange(&mut a, &mut b);
    run(&mut a, "review.acceptAll", json!({}));
    run(&mut b, "caret.docStart", json!({}));
    run(&mut b, "text.insert", json!({"text": "BBB "}));
    exchange(&mut a, &mut b);
    exchange(&mut a, &mut b);
    assert!(a.doc.same_content(&b.doc), "converge");
    let t = tracked_inserts(&a);
    assert!(t.iter().filter(|(c, _)| *c == 'B').all(|(_, w)| w.as_deref() == Some("Bob")), "Bob's insertion is still tracked as his: {t:?}");
    assert!(t.iter().filter(|(c, _)| *c == 'A').all(|(_, w)| w.is_none()), "Ann's accepted insertion is plain text");
    clean(&mut a);
    clean(&mut b);
}

#[test]
fn rejecting_while_another_types_in_the_same_change_loses_no_one_elses_revision() {
    let mut a = author("Ann", seed("base"));
    run(&mut a, "caret.docEnd", json!({}));
    run(&mut a, "text.insert", json!({"text": " AAA"}));
    let mut b = author("Bob", join(&a));
    let mut c = author("Cy", join(&a));
    run(&mut b, "caret.docStart", json!({}));
    run(&mut b, "text.insert", json!({"text": "BBB "}));
    run(&mut c, "caret.docStart", json!({}));
    run(&mut c, "text.insert", json!({"text": "CCC "}));
    run(&mut a, "review.rejectAll", json!({}));
    for _ in 0..2 {
        for (x, y, z) in [(0, 1, 2), (1, 0, 2), (2, 0, 1)] {
            let s = [&mut a, &mut b, &mut c];
            let bytes = s[x].collab_take_local();
            if let Some(bytes) = bytes {
                s[y].collab_receive(&bytes);
                s[z].collab_receive(&bytes);
            }
        }
    }
    let violations = c.collab_take_violations();
    assert!(
        a.doc.same_content(&b.doc) && a.doc.same_content(&c.doc),
        "converge: {:?} {:?} {:?}\n{:?}\n{:?}\n{:?}\n{:?} {:?} {:?} {:?}",
        tracked_inserts(&a),
        tracked_inserts(&b),
        tracked_inserts(&c),
        a.doc.revisions,
        b.doc.revisions,
        c.doc.revisions,
        a.collab_stopped(),
        b.collab_stopped(),
        c.collab_stopped(),
        violations
    );
    let t = tracked_inserts(&a);
    for (ch, who) in [('B', "Bob"), ('C', "Cy")] {
        assert!(t.iter().any(|(c, w)| *c == ch && w.as_deref() == Some(who)), "{ch} stays {who}'s tracked insertion: {t:?}");
    }
    clean(&mut a);
    clean(&mut b);
    clean(&mut c);
}

/// Three people track changes at once: typing, deleting, formatting, accepting, rejecting and
/// undoing, with updates arriving late, twice and out of order. Everyone ends with the same
/// document and the main check clean, and a character someone typed as a tracked insertion is
/// never one of another person's.
#[test]
fn three_people_tracking_changes_converge_whatever_bytes_arrive() {
    tracking_round(false);
}

/// The same with Undo and Redo. Loro's undo can re-assert a mark over a neighbour's character
/// written at the same time, so a character can then show as another
/// person's tracked insertion: that is not checked here.
#[test]
fn three_people_tracking_and_undoing_converge_whatever_bytes_arrive() {
    tracking_round(true);
}

#[allow(clippy::cognitive_complexity)]
fn tracking_round(undoing: bool) {
    let seeds: u64 = std::env::var("WORDCRAFT_COLLAB_REV_SEEDS").ok().and_then(|s| s.parse().ok()).unwrap_or(48);
    let (from, seeds) = match std::env::var("WORDCRAFT_COLLAB_SEED").ok().and_then(|s| s.parse::<u64>().ok()) {
        Some(one) => (one, one + 1),
        None => (0, seeds),
    };
    let steps: usize = std::env::var("WORDCRAFT_COLLAB_REV_STEPS").ok().and_then(|s| s.parse().ok()).unwrap_or(40);
    for seed in from..seeds {
        let mut rng = Rng(seed ^ 0x5eed);
        let mut ids = [seed.wrapping_mul(7919) + 11, seed.wrapping_mul(104729) + 5000, seed.wrapping_mul(1299709) + 123457];
        let lane = |id: u64| wordcraft_doc::IdLane::of_peer(id).0;
        for i in 1..3 {
            while ids[..i].iter().any(|&other| lane(other) == lane(ids[i])) {
                ids[i] += 1;
            }
        }
        let first = author("P0", seed_as("alpha beta gamma delta", ids[0]));
        let (p1, p2) = (author("P1", join_as(&first, ids[1])), author("P2", join_as(&first, ids[2])));
        let mut people = [first, p1, p2];
        let mut mail: Vec<Vec<Vec<u8>>> = vec![Vec::new(); 3];
        let mut typist = std::collections::BTreeMap::new();
        let mut next = 0u32;
        for _ in 0..steps {
            let p = rng.below(3);
            let s = &mut people[p];
            let roll = rng.below(10);
            match roll {
                0..=3 => {
                    next += 1;
                    let ch = char::from_u32(0x4e00 + next).unwrap();
                    typist.insert(ch, format!("P{p}"));
                    let _ = s.run("caret.docStart", &json!({}));
                    for _ in 0..rng.below(20) {
                        let _ = s.run("caret.right", &json!({}));
                    }
                    let _ = s.run("text.insert", &json!({"text": ch.to_string()}));
                }
                4 | 5 => {
                    let _ = s.run("caret.docStart", &json!({}));
                    for _ in 0..rng.below(20) {
                        let _ = s.run("caret.right", &json!({}));
                    }
                    let _ = s.run("text.deleteBackward", &json!({}));
                }
                6 => {
                    let _ = s.run("caret.docStart", &json!({}));
                    for _ in 0..rng.below(10) {
                        let _ = s.run("caret.right", &json!({}));
                    }
                    for _ in 0..1 + rng.below(4) {
                        let _ = s.run("caret.right", &json!({"extend": true}));
                    }
                    let _ = s.run("format.bold", &json!({}));
                }
                7 => {
                    let _ = s.run(["review.acceptAll", "review.rejectAll"][rng.below(2)], &json!({}));
                }
                8 if undoing => {
                    let _ = s.run("edit.undo", &json!({}));
                }
                _ if undoing => {
                    let _ = s.run("edit.redo", &json!({}));
                }
                _ => {}
            }
            for (q, person) in people.iter_mut().enumerate() {
                if rng.below(2) == 0
                    && let Some(bytes) = person.collab_take_local()
                {
                    for (r, inbox) in mail.iter_mut().enumerate() {
                        if r != q {
                            inbox.push(bytes.clone());
                        }
                    }
                }
                if !mail[q].is_empty() && rng.below(2) == 0 {
                    let k = rng.below(mail[q].len());
                    let bytes = if rng.below(4) == 0 { mail[q][k].clone() } else { mail[q].swap_remove(k) };
                    person.collab_receive(&bytes);
                }
            }
        }
        for _ in 0..2 {
            for (q, person) in people.iter_mut().enumerate() {
                if let Some(bytes) = person.collab_take_local() {
                    for (r, inbox) in mail.iter_mut().enumerate() {
                        if r != q {
                            inbox.push(bytes.clone());
                        }
                    }
                }
            }
            for (q, person) in people.iter_mut().enumerate() {
                while let Some(bytes) = mail[q].pop() {
                    person.collab_receive(&bytes);
                }
            }
        }
        for (q, person) in people.iter_mut().enumerate() {
            assert_eq!(person.collab_take_violations(), Vec::<String>::new(), "seed {seed}: person {q}");
            assert!(person.collab_active(), "seed {seed}: person {q} stopped: {:?}", person.collab_stopped());
        }
        for q in 1..3 {
            assert!(
                people[0].doc.same_content(&people[q].doc),
                "seed {seed}: people 0 and {q} agree: {:?} {:?}",
                tracked_inserts(&people[0]),
                tracked_inserts(&people[q])
            );
        }
        for (ch, who) in tracked_inserts(&people[0]) {
            if let (Some(who), Some(made), false) = (who, typist.get(&ch), undoing) {
                let lanes: Vec<u32> =
                    people.iter().map(|p| wordcraft_doc::IdLane::of_peer(p.collab_link().unwrap().doc().peer_id()).0.unwrap()).collect();
                assert_eq!(
                    &who,
                    made,
                    "seed {seed}: {ch} was typed by {made}, tracked as {who}'s; lanes {lanes:?}; revisions {:?}",
                    people[0].doc.revisions.iter().map(|r| &r.author).collect::<Vec<_>>()
                );
            }
        }
    }
}

fn list_ids(s: &Session) -> Vec<Option<u32>> {
    s.doc
        .body
        .iter()
        .map(|b| match &**b {
            wordcraft_doc::Block::Para(p) => p.props.numbering.map(|n| n.num),
            _ => None,
        })
        .collect()
}

#[test]
fn two_people_starting_a_list_at_once_get_lists_of_their_own() {
    let mut a = seed("one\ntwo");
    let mut b = join(&a);
    run(&mut a, "caret.docStart", json!({}));
    run(&mut a, "para.numbering", json!({}));
    run(&mut b, "caret.docEnd", json!({}));
    run(&mut b, "para.numbering", json!({}));
    exchange(&mut a, &mut b);
    assert!(a.doc.same_content(&b.doc), "converge");
    let ids = list_ids(&a);
    assert!(ids.iter().all(|i| i.is_some_and(|i| i != 0)), "both lines are in a list: {ids:?}");
    assert_ne!(ids[0], ids[1], "each person's list has its own id");
    assert_eq!(a.doc.numbering.nums.len(), 2, "both lists are kept");
    clean(&mut a);
    clean(&mut b);
}

/// The path of the first cell text of a table made in cell (1, 1) of the body's table.
fn in_nested(s: &mut Session, r: u32, c: u32) {
    let t = table_block(s).expect("a table") as u32;
    let path = wordcraft_doc::Path(vec![t, 1, 1, 0, r, c, 0]);
    run(s, "caret.set", json!({"pos": Pos::new(StoryRef::Body, path, 0)}));
}

#[test]
fn typing_in_a_table_nested_while_others_are_in_the_room_reaches_them_and_stays() {
    let mut a = seed("start");
    run(&mut a, "insert.table", json!({"rows": 2, "cols": 2}));
    let mut b = join(&a);
    in_cell(&mut a, 1, 1);
    run(&mut a, "insert.table", json!({"rows": 2, "cols": 2}));
    pass(&mut a, &mut b);
    in_nested(&mut a, 1, 1);
    run(&mut a, "text.insert", json!({"text": "from a"}));
    pass(&mut a, &mut b);
    assert!(format!("{:?}", b.doc.body).to_lowercase().contains("from a"), "the other person sees it");
    in_nested(&mut b, 0, 0);
    run(&mut b, "text.insert", json!({"text": "from b"}));
    pass(&mut b, &mut a);
    let fresh = join(&a);
    for s in [&a, &b, &fresh] {
        let all = format!("{:?}", s.doc.body).to_lowercase();
        assert!(all.contains("from a") && all.contains("from b"), "{all}");
    }
    assert!(a.doc.same_content(&b.doc) && a.doc.same_content(&fresh.doc));
    clean(&mut a);
    clean(&mut b);
}

/// A table whose rows all differ, so a row that comes back cannot be mistaken for another.
fn numbered_table(rows: usize, cols: usize) -> Session {
    let mut a = seed("start");
    run(&mut a, "insert.table", json!({"rows": rows, "cols": cols}));
    for r in 0..rows {
        for c in 0..cols {
            in_cell(&mut a, r, c);
            run(&mut a, "text.insert", json!({"text": format!("r{r}c{c} ")}));
        }
    }
    a
}

#[test]
fn undoing_a_removal_brings_back_what_another_person_typed_in_it() {
    for command in ["table.deleteRow", "table.deleteColumn", "table.deleteTable"] {
        for typing_first in [false, true] {
            let mut a = numbered_table(3, 3);
            let mut b = join(&a);
            pass(&mut a, &mut b);
            in_cell(&mut a, 1, 1);
            run(&mut a, "text.insert", json!({"text": "TYPED"}));
            in_cell(&mut b, 1, 1);
            run(&mut b, command, json!({}));
            if typing_first {
                pass(&mut a, &mut b);
                pass(&mut b, &mut a);
            } else {
                pass(&mut b, &mut a);
                pass(&mut a, &mut b);
            }
            run(&mut b, "edit.undo", json!({}));
            exchange(&mut a, &mut b);
            let fresh = join(&a);
            for (who, s) in [("typist", &a), ("deleter", &b), ("newcomer", &fresh)] {
                let cells = cell_texts(s).join("|");
                assert!(cells.contains("TYPED"), "{command} typing_first={typing_first} {who}: {cells}");
                assert!(cells.contains("r1c1"), "{command} typing_first={typing_first} {who}: {cells}");
            }
            assert!(a.doc.same_content(&b.doc) && a.doc.same_content(&fresh.doc), "{command} typing_first={typing_first}");
            clean(&mut a);
            clean(&mut b);
        }
    }
}

/// Every copy, and one joining now, reads the same document with every tracked mark naming a
/// revision that exists.
fn same_marks_everywhere(copies: &[&Session], when: &str) {
    let fresh = join(copies[0]);
    for s in copies.iter().copied().chain([&fresh]) {
        let mut named = Vec::new();
        wordcraft_doc::rev_refs::collect_doc_revisions(&s.doc, &mut |i| {
            named.push(i as usize);
            true
        });
        assert!(named.iter().all(|&i| i < s.doc.revisions.len()), "{when}: {named:?} of {}", s.doc.revisions.len());
        assert!(s.doc.same_content(&copies[0].doc), "{when}: the copies differ");
    }
}

#[test]
fn a_mark_whose_revision_is_gone_reads_the_same_live_and_on_a_fresh_join() {
    for verb in ["review.acceptAll", "review.rejectAll"] {
        let mut a = seed("start");
        let mut b = join(&a);
        run(&mut b, "review.trackChanges", json!({"value": true}));
        run(&mut b, "text.insert", json!({"text": "xy"}));
        pass(&mut b, &mut a);
        // Joins before the accept or reject and the Enter that crosses it, and hears of both at once.
        let mut late = join(&a);
        run(&mut b, "text.newParagraph", json!({}));
        run(&mut a, verb, json!({}));
        let mut between = join(&a);
        exchange(&mut a, &mut b);
        for c in [&mut late, &mut between] {
            c.collab_receive(&a.collab_link().unwrap().snapshot().unwrap());
        }
        same_marks_everywhere(&[&a, &b, &late, &between], verb);
        run(&mut a, "edit.undo", json!({}));
        exchange(&mut a, &mut b);
        for c in [&mut late, &mut between] {
            c.collab_receive(&a.collab_link().unwrap().snapshot().unwrap());
        }
        same_marks_everywhere(&[&a, &b, &late, &between], &format!("{verb} undone"));
        clean(&mut a);
        clean(&mut b);
    }
}

#[test]
fn a_mark_left_out_comes_back_when_undo_brings_its_revision_back_elsewhere() {
    let mut a = seed("one\ntwo");
    let mut b = join(&a);
    run(&mut b, "review.trackChanges", json!({"value": true}));
    run(&mut b, "text.insert", json!({"text": "xy"}));
    pass(&mut b, &mut a);
    // Typed in the other paragraph while the accept is on its way, so it names a revision that goes.
    run(&mut b, "caret.set", json!({"pos": {"story": "body", "path": [1], "off": 0}}));
    run(&mut b, "text.insert", json!({"text": "zz"}));
    run(&mut a, "review.acceptAll", json!({}));
    exchange(&mut a, &mut b);
    same_marks_everywhere(&[&a, &b], "accepted");
    run(&mut a, "edit.undo", json!({}));
    exchange(&mut a, &mut b);
    same_marks_everywhere(&[&a, &b], "accept undone");
    clean(&mut a);
    clean(&mut b);
}

#[test]
fn a_table_two_people_brought_back_at_once_shows_once_and_stays_when_the_shown_one_goes() {
    let mut a = numbered_table(2, 2);
    let mut b = join(&a);
    pass(&mut a, &mut b);
    for s in [&mut a, &mut b] {
        in_cell(s, 0, 0);
        run(s, "table.deleteTable", json!({}));
    }
    exchange(&mut a, &mut b);
    for s in [&mut a, &mut b] {
        run(s, "edit.undo", json!({}));
    }
    exchange(&mut a, &mut b);
    let tables = |s: &Session| s.doc.body.iter().filter(|b| matches!(***b, wordcraft_doc::Block::Table(_))).count();
    let fresh = join(&a);
    for s in [&a, &b, &fresh] {
        assert_eq!(tables(s), 1, "one of the two placeholders shows the table");
    }
    assert!(a.doc.same_content(&b.doc) && a.doc.same_content(&fresh.doc));
    in_cell(&mut a, 0, 0);
    run(&mut a, "table.deleteTable", json!({}));
    exchange(&mut a, &mut b);
    let fresh = join(&a);
    for s in [&a, &b, &fresh] {
        assert_eq!(tables(s), 1, "the other placeholder shows it now");
    }
    assert!(a.doc.same_content(&b.doc) && a.doc.same_content(&fresh.doc));
    clean(&mut a);
    clean(&mut b);
}

/// Every table has rows, and every row cells, on every copy and on one joining now.
fn tables_are_whole(a: &Session, b: &Session, when: &str) {
    let fresh = join(a);
    assert!(a.doc.same_content(&b.doc) && a.doc.same_content(&fresh.doc), "{when}: the copies differ");
    for block in &fresh.doc.body {
        if let wordcraft_doc::Block::Table(t) = &**block {
            assert!(!t.rows.is_empty() && t.rows.iter().all(|r| !r.cells.is_empty()), "{when}: {:?}", dims(&fresh));
        }
    }
}

#[test]
fn a_table_emptied_by_two_people_reads_as_a_paragraph_and_comes_back_with_undo() {
    for command in ["table.deleteRow", "table.deleteColumn"] {
        let mut a = numbered_table(2, 2);
        let mut b = join(&a);
        pass(&mut a, &mut b);
        in_cell(&mut a, 0, 0);
        run(&mut a, command, json!({}));
        in_cell(&mut b, usize::from(command == "table.deleteRow"), usize::from(command == "table.deleteColumn"));
        run(&mut b, command, json!({}));
        exchange(&mut a, &mut b);
        tables_are_whole(&a, &b, command);
        assert_eq!(table_block(&a), None, "{command}: nothing is left of the table");
        // Typing next to where it was leaves its place in the room.
        run(&mut a, "caret.docEnd", json!({}));
        run(&mut a, "text.insert", json!({"text": "after"}));
        exchange(&mut a, &mut b);
        run(&mut b, "edit.undo", json!({}));
        exchange(&mut a, &mut b);
        tables_are_whole(&a, &b, command);
        assert!(table_block(&a).is_some(), "{command}: the table is back: {}", body(&a));
        clean(&mut a);
        clean(&mut b);
    }
}

#[test]
fn a_row_whose_columns_were_all_replaced_elsewhere_still_has_cells() {
    let mut a = numbered_table(2, 2);
    let mut b = join(&a);
    pass(&mut a, &mut b);
    in_cell(&mut a, 0, 1);
    run(&mut a, "table.insertColumnRight", json!({}));
    for _ in 0..2 {
        in_cell(&mut a, 0, 0);
        run(&mut a, "table.deleteColumn", json!({}));
    }
    in_cell(&mut b, 1, 0);
    run(&mut b, "table.insertRowBelow", json!({}));
    exchange(&mut a, &mut b);
    tables_are_whole(&a, &b, "row without cells");
    assert_eq!(dims(&a), (3, 1));
    clean(&mut a);
    clean(&mut b);
}

#[test]
fn a_typist_in_a_nested_table_is_told_when_what_holds_it_is_removed() {
    for command in ["table.deleteRow", "table.deleteColumn", "table.deleteTable"] {
        for typing_first in [false, true] {
            let mut a = numbered_table(3, 3);
            in_cell(&mut a, 1, 1);
            run(&mut a, "insert.table", json!({"rows": 2, "cols": 2}));
            let mut b = join(&a);
            pass(&mut a, &mut b);
            in_nested(&mut a, 0, 0);
            run(&mut a, "text.insert", json!({"text": "TYPED"}));
            a.collab_take_messages();
            in_cell(&mut b, 0, 1);
            if command == "table.deleteRow" {
                in_cell(&mut b, 1, 0);
            }
            run(&mut b, command, json!({}));
            if typing_first {
                pass(&mut a, &mut b);
                pass(&mut b, &mut a);
            } else {
                pass(&mut b, &mut a);
                pass(&mut a, &mut b);
            }
            let told = a.collab_take_messages();
            assert!(told.iter().any(|m| m.contains("removed")), "{command} typing_first={typing_first}: {told:?}");
            clean(&mut a);
            clean(&mut b);
        }
    }
}

#[test]
fn pasting_text_cut_before_its_revision_went_leaves_no_mark_of_it() {
    let mut a = seed("start");
    let mut b = join(&a);
    run(&mut a, "review.trackChanges", json!({"value": true}));
    run(&mut a, "text.insert", json!({"text": "tracked"}));
    for _ in 0..3 {
        run(&mut a, "caret.left", json!({"extend": true}));
    }
    run(&mut a, "edit.cut", json!({}));
    run(&mut a, "review.acceptAll", json!({}));
    run(&mut a, "review.trackChanges", json!({"value": false}));
    run(&mut a, "edit.paste", json!({}));
    exchange(&mut a, &mut b);
    same_marks_everywhere(&[&a, &b], "paste after accept");
    clean(&mut a);
    clean(&mut b);
}

/// The paragraph styles of every comment's text, by comment id.
fn comment_styles(s: &Session) -> Vec<(u32, Option<String>)> {
    s.doc
        .comments
        .iter()
        .map(|(id, c)| (*id, s.doc.para(StoryRef::Part(c.part), &wordcraft_doc::Path(vec![0])).and_then(|p| p.props.style.clone())))
        .collect()
}

fn comment_on_word(s: &mut Session, end: bool, text: &str) {
    run(s, if end { "caret.docEnd" } else { "caret.docStart" }, json!({}));
    run(s, "review.newComment", json!({"text": text}));
}

#[test]
fn two_people_writing_the_first_comment_at_once_share_one_comment_style() {
    let mut a = seed("one two");
    let mut b = join(&a);
    comment_on_word(&mut a, false, "from a");
    comment_on_word(&mut b, true, "from b");
    exchange(&mut a, &mut b);
    assert!(a.doc.same_content(&b.doc));
    let styles = comment_styles(&a);
    assert_eq!(styles.len(), 2);
    assert!(styles.iter().all(|(_, st)| st.as_deref() == Some("CommentText")), "{styles:?}");
    assert_eq!(a.doc.styles.styles.iter().filter(|st| st.name == "annotation text").count(), 1);
    clean(&mut a);
    clean(&mut b);
}

#[test]
fn undoing_the_first_comment_leaves_another_persons_comment_its_style() {
    let mut a = seed("one two");
    let mut b = join(&a);
    comment_on_word(&mut a, false, "from a");
    exchange(&mut a, &mut b);
    comment_on_word(&mut b, true, "from b");
    exchange(&mut a, &mut b);
    run(&mut a, "edit.undo", json!({}));
    exchange(&mut a, &mut b);
    assert!(a.doc.same_content(&b.doc));
    let styles = comment_styles(&b);
    assert_eq!(styles.len(), 1, "only b's comment is left");
    let id = styles[0].1.clone().expect("a comment style");
    assert!(b.doc.styles.get(&id).is_some(), "the style b's comment names is still defined");
    run(&mut a, "edit.redo", json!({}));
    exchange(&mut a, &mut b);
    assert!(a.doc.same_content(&b.doc));
    assert_eq!(comment_styles(&b).len(), 2);
    assert_eq!(b.doc.styles.styles.iter().filter(|st| st.name == "annotation text").count(), 1);
    clean(&mut a);
    clean(&mut b);
}
