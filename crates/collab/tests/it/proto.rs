//! Prototype of the risky Loro assumptions behind cell-level tables.

use std::sync::{Arc, Mutex};

use wordcraft_collab::loro::event::Diff;
use wordcraft_collab::loro::{ContainerID, ExportMode, LoroDoc, LoroValue};

fn sync(a: &LoroDoc, b: &LoroDoc) {
    let (va, vb) = (a.oplog_vv(), b.oplog_vv());
    let ab = a.export(ExportMode::updates(&vb)).unwrap();
    let ba = b.export(ExportMode::updates(&va)).unwrap();
    b.import(&ab).unwrap();
    a.import(&ba).unwrap();
}

#[test]
fn root_containers_made_at_once_under_one_name_merge() {
    let a = LoroDoc::new();
    let b = LoroDoc::new();
    a.get_text("cell:t1:r1:c1").insert(0, "AAA").unwrap();
    b.get_text("cell:t1:r1:c1").insert(0, "BBB").unwrap();
    a.get_movable_list("rows:t1").push("r1").unwrap();
    b.get_movable_list("rows:t1").push("r2").unwrap();
    a.commit();
    b.commit();
    sync(&a, &b);
    assert_eq!(a.get_text("cell:t1:r1:c1").to_string(), b.get_text("cell:t1:r1:c1").to_string());
    assert_eq!(a.get_text("cell:t1:r1:c1").len_unicode(), 6);
    assert_eq!(a.get_movable_list("rows:t1").len(), 2);
    assert_eq!(a.get_movable_list("rows:t1").to_vec(), b.get_movable_list("rows:t1").to_vec());
}

#[test]
fn a_subscription_sees_roots_made_after_it_and_their_names() {
    let a = LoroDoc::new();
    let b = LoroDoc::new();
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let s = seen.clone();
    let _sub = b.subscribe_root(Arc::new(move |e| {
        for c in &e.events {
            if let ContainerID::Root { name, .. } = c.target {
                let kind = match &c.diff {
                    Diff::Text(_) => "text",
                    Diff::List(_) => "list",
                    Diff::Map(_) => "map",
                    _ => "other",
                };
                s.lock().unwrap().push(format!("{kind}:{name}"));
            }
        }
    }));
    a.get_text("cell:x:y:z").insert(0, "hi").unwrap();
    a.get_movable_list("rows:x").push("r1").unwrap();
    a.get_map("tbl:x").insert("k", LoroValue::from("v")).unwrap();
    a.commit();
    sync(&a, &b);
    let mut got = seen.lock().unwrap().clone();
    got.sort();
    assert_eq!(got, ["list:rows:x", "map:tbl:x", "text:cell:x:y:z"]);
}

#[test]
fn a_row_deleted_while_another_moves_it_and_types_in_it() {
    let a = LoroDoc::new();
    let rows = a.get_movable_list("rows:t");
    for r in ["r1", "r2", "r3"] {
        rows.push(r).unwrap();
    }
    a.commit();
    let b = LoroDoc::new();
    b.import(&a.export(ExportMode::Snapshot).unwrap()).unwrap();
    // A moves r1 to the end and types in its cell; B deletes r1.
    a.get_movable_list("rows:t").mov(0, 2).unwrap();
    a.get_text("cell:t:r1").insert(0, "typed").unwrap();
    b.get_movable_list("rows:t").delete(0, 1).unwrap();
    a.commit();
    b.commit();
    sync(&a, &b);
    let order = |d: &LoroDoc| d.get_movable_list("rows:t").to_vec();
    assert_eq!(order(&a), order(&b));
    // The outcome is what the design note must define: whichever it is, both agree and the text stays.
    eprintln!("rows after delete vs move: {:?}", order(&a));
    assert_eq!(a.get_text("cell:t:r1").to_string(), "typed");
}

fn row_ids(d: &LoroDoc) -> Vec<String> {
    d.get_movable_list("rows:t").to_vec().into_iter().map(|v| v.into_string().map(|s| s.to_string()).unwrap_or_default()).collect()
}

#[test]
fn undo_of_a_delete_that_lost_to_a_move_does_not_double_a_row() {
    use wordcraft_collab::loro::UndoManager;
    let a = LoroDoc::new();
    for r in ["r1", "r2", "r3"] {
        a.get_movable_list("rows:t").push(r).unwrap();
    }
    a.commit();
    let b = LoroDoc::new();
    b.import(&a.export(ExportMode::Snapshot).unwrap()).unwrap();
    let mut undo = UndoManager::new(&a);
    a.get_movable_list("rows:t").delete(0, 1).unwrap();
    a.commit();
    b.get_movable_list("rows:t").mov(0, 2).unwrap();
    b.commit();
    sync(&a, &b);
    eprintln!("after delete vs move: {:?}", row_ids(&a));
    undo.undo().unwrap();
    a.commit();
    sync(&a, &b);
    eprintln!("after A's undo: {:?} / {:?}", row_ids(&a), row_ids(&b));
    assert_eq!(row_ids(&a), row_ids(&b));
    let mut ids = row_ids(&a);
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), row_ids(&a).len(), "no row id twice");
}

#[test]
fn undo_and_redo_of_a_row_someone_typed_in() {
    use wordcraft_collab::loro::UndoManager;
    let a = LoroDoc::new();
    let b = LoroDoc::new();
    let mut undo = UndoManager::new(&a);
    a.get_movable_list("rows:t").push("r1").unwrap();
    a.get_text("cell:t:r1").insert(0, "").unwrap();
    a.commit();
    sync(&a, &b);
    b.get_text("cell:t:r1").insert(0, "typed by b").unwrap();
    b.commit();
    sync(&a, &b);
    undo.undo().unwrap();
    a.commit();
    sync(&a, &b);
    eprintln!("after undo: {:?} text {:?}", row_ids(&a), a.get_text("cell:t:r1").to_string());
    assert_eq!(a.get_text("cell:t:r1").to_string(), "typed by b");
    undo.redo().unwrap();
    a.commit();
    sync(&a, &b);
    eprintln!("after redo: {:?} / {:?}", row_ids(&a), row_ids(&b));
    assert_eq!(row_ids(&a), row_ids(&b));
}

#[test]
fn many_root_texts_cost() {
    use std::time::Instant;
    use wordcraft_collab::loro::LoroValue;
    for (rows, cols) in [(200usize, 10usize), (2000, 10)] {
        let a = LoroDoc::new();
        a.config_default_text_style(Some(wordcraft_collab::loro::StyleConfig { expand: wordcraft_collab::loro::ExpandType::None }));
        let t0 = Instant::now();
        for r in 0..rows {
            a.get_movable_list("rows:t").push(format!("r{r}")).unwrap();
            for c in 0..cols {
                let t = a.get_text(format!("cell:t:r{r}:c{c}").as_str());
                t.insert(0, "x\u{2029}").unwrap();
                t.mark(1..2, "b", LoroValue::Bool(true)).unwrap();
                t.mark(1..2, "p:align", LoroValue::from("\"left\"")).unwrap();
            }
        }
        a.commit();
        let seed = t0.elapsed();
        let snap = a.export(ExportMode::Snapshot).unwrap();
        let t1 = Instant::now();
        let b = LoroDoc::new();
        b.config_default_text_style(Some(wordcraft_collab::loro::StyleConfig { expand: wordcraft_collab::loro::ExpandType::None }));
        b.import(&snap).unwrap();
        let join = t1.elapsed();
        let t2 = Instant::now();
        let mut n = 0;
        for r in 0..rows {
            for c in 0..cols {
                n += b.get_text(format!("cell:t:r{r}:c{c}").as_str()).len_unicode();
            }
        }
        let read = t2.elapsed();
        let t3 = Instant::now();
        let vv = b.oplog_vv();
        b.get_text("cell:t:r5:c5").insert(0, "k").unwrap();
        b.commit();
        let upd = b.export(ExportMode::updates(&vv)).unwrap();
        let t4 = Instant::now();
        a.import(&upd).unwrap();
        eprintln!(
            "{rows}x{cols}: seed {seed:?}, snapshot {} KB, join {join:?}, read all {read:?} ({n}), local key {:?}, remote import {:?}",
            snap.len() / 1024,
            t3.elapsed(),
            t4.elapsed()
        );
    }
}
