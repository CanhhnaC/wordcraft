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
    a.get_movable_list("rows:t").mov(0, 2).unwrap();
    a.get_text("cell:t:r1").insert(0, "typed").unwrap();
    b.get_movable_list("rows:t").delete(0, 1).unwrap();
    a.commit();
    b.commit();
    sync(&a, &b);
    let order = |d: &LoroDoc| d.get_movable_list("rows:t").to_vec();
    assert_eq!(order(&a), order(&b));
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
    undo.undo().unwrap();
    a.commit();
    sync(&a, &b);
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
    assert_eq!(a.get_text("cell:t:r1").to_string(), "typed by b");
    undo.redo().unwrap();
    a.commit();
    sync(&a, &b);
    assert_eq!(row_ids(&a), row_ids(&b));
}
