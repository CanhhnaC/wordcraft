//! The Loro behaviour WordCraft's co-editing layer is built on: a document crosses replicas as
//! bytes, and which text offsets are UTF-8 bytes (the model's unit) and which are not.

mod converge;
mod hostile;
mod proto;
mod roundtrip;
mod tables;
mod sync;

use std::sync::{Arc, Mutex};

use wordcraft_collab::loro::cursor::{PosType, Side};
use wordcraft_collab::loro::event::Diff;
use wordcraft_collab::loro::{ContainerTrait as _, ExportMode, LoroDoc, TextDelta};
use wordcraft_doc::{CharProps, Paragraph};

/// Every width of UTF-8 sequence, so bytes, scalar values and UTF-16 units all differ.
const TEXT: &str = "aé😀b";

#[test]
fn a_paragraph_crosses_replicas() {
    let para = Paragraph::with_text(TEXT, CharProps::default());
    let a = LoroDoc::new();
    a.get_text("p").insert_utf8(0, &para.text).unwrap();
    a.commit();

    let b = LoroDoc::new();
    b.import(&a.export(ExportMode::Snapshot).unwrap()).unwrap();
    let copy = Paragraph::with_text(&b.get_text("p").to_string(), CharProps::default());
    assert_eq!(copy.text, para.text);

    // And back, as an update: B's edit reaches A.
    let seen = a.oplog_vv();
    let text = b.get_text("p");
    text.insert_utf8(text.len_utf8(), "!").unwrap();
    b.commit();
    a.import(&b.export(ExportMode::updates(&seen)).unwrap()).unwrap();
    assert_eq!(a.get_text("p").to_string(), format!("{TEXT}!"));
}

#[test]
fn utf8_offsets_only_where_the_method_says_so() {
    let mut para = Paragraph::with_text(TEXT, CharProps::default());
    let doc = LoroDoc::new();
    let text = doc.get_text("p");
    text.insert_utf8(0, &para.text).unwrap();
    doc.commit();
    let b_at = para.text.find('b').unwrap();
    let emoji = para.text.find('😀').unwrap()..b_at;

    // insert_utf8 takes the model's byte offset as it is.
    para.insert_text(b_at, "X", &CharProps::default()).unwrap();
    text.insert_utf8(b_at, "X").unwrap();
    assert_eq!(text.to_string(), para.text);
    assert_eq!(text.len_utf8(), para.text.len());

    // mark_utf8 and slice_delta(PosType::Bytes) take bytes.
    text.mark_utf8(emoji.clone(), "bold", true).unwrap();
    let marked = text.slice_delta(emoji.start, emoji.end, PosType::Bytes).unwrap();
    assert!(matches!(&marked[..], [TextDelta::Insert { insert, attributes: Some(a) }] if insert == "😀" && a.contains_key("bold")));

    // unmark has no UTF-8 form: it counts scalar values, so convert first.
    let scalar = |byte| text.convert_pos(byte, PosType::Bytes, PosType::Unicode).unwrap();
    assert_ne!(scalar(emoji.end), emoji.end);
    text.unmark(scalar(emoji.start)..scalar(emoji.end), "bold").unwrap();
    let unmarked = text.slice_delta(emoji.start, emoji.end, PosType::Bytes).unwrap();
    assert!(matches!(&unmarked[..], [TextDelta::Insert { attributes: None, .. }]));

    // Change events count scalar values too, on wasm32 as on the desktop (Loro's `wasm`
    // feature, which switches them to UTF-16, is off).
    doc.commit();
    let retained = Arc::new(Mutex::new(Vec::new()));
    let seen = retained.clone();
    let _sub = doc.subscribe(
        &text.id(),
        Arc::new(move |event| {
            for diff in &event.events {
                if let Diff::Text(deltas) = &diff.diff {
                    seen.lock().unwrap().extend(deltas.iter().filter_map(|d| match d {
                        TextDelta::Retain { retain, .. } => Some(*retain),
                        _ => None,
                    }));
                }
            }
        }),
    );
    para.delete(emoji.start, emoji.end).unwrap();
    text.delete_utf8(emoji.start, emoji.len()).unwrap();
    doc.commit();
    assert_eq!(text.to_string(), para.text);
    assert_eq!(*retained.lock().unwrap(), vec![scalar(emoji.start)]);
    drop(_sub);

    // Cursors are placed and resolved in scalar values: an emoji typed before one moves it
    // by one, not by four bytes or two UTF-16 units.
    let b_at = para.text.find('b').unwrap();
    let before = scalar(b_at);
    let cursor = text.get_cursor(before, Side::Left).unwrap();
    assert_eq!(doc.get_cursor_pos(&cursor).unwrap().current.pos, before);
    text.insert_utf8(0, "😀").unwrap();
    assert_eq!(doc.get_cursor_pos(&cursor).unwrap().current.pos, before + 1);
}
