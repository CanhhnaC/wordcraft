//! Replicas editing one document at once through the model's own edit functions: every flush and
//! every apply keeps the model equal to the room (the main check), and the peers converge.

use std::sync::Arc;

use wordcraft_collab::{Link, Notice, Replica};
use wordcraft_doc::{Block, CharProps, Document, Part, PartKind, Path, Pos, StoryRef, Table};

pub struct Peer {
    pub r: Replica,
    pub doc: Document,
    pub step: i64,
    pub notices: Vec<Notice>,
}

impl Peer {
    pub fn seed(doc: Document) -> Peer {
        let mut r = Replica::new(Link::new());
        r.seed(&doc).unwrap();
        r.check(&doc).unwrap();
        Peer { r, doc, step: 0, notices: Vec::new() }
    }

    pub fn join(from: &Peer) -> Peer {
        let link = Link::new();
        link.receive(&from.r.link().snapshot().unwrap());
        let (r, doc) = Replica::join(link).unwrap();
        r.check(&doc).unwrap();
        Peer { r, doc, step: 0, notices: Vec::new() }
    }

    pub fn edit(&mut self, f: impl FnOnce(&mut Document)) {
        f(&mut self.doc);
        self.step += 1;
        self.r.flush(&self.doc, self.step).unwrap();
        self.r.check(&self.doc).unwrap();
    }

    pub fn take(&mut self) -> Vec<u8> {
        self.r.link().take_local().unwrap_or_default()
    }

    pub fn receive(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.r.link().receive(bytes);
        let s = self.r.apply(&mut self.doc, &mut []).unwrap();
        self.notices.extend(s.notices);
        self.r.check(&self.doc).unwrap();
    }
}

/// Sends what each has not sent yet to the other.
pub fn exchange(a: &mut Peer, b: &mut Peer) {
    let from_a = a.take();
    let from_b = b.take();
    b.receive(&from_a);
    a.receive(&from_b);
}

pub fn text(doc: &Document) -> Vec<String> {
    doc.body
        .iter()
        .map(|b| match &**b {
            Block::Para(p) => p.text.clone(),
            Block::Table(_) => "<table>".to_string(),
        })
        .collect()
}

fn at(block: usize, off: usize) -> Pos {
    Pos::body(block, off)
}

fn plain() -> CharProps {
    CharProps::default()
}

#[test]
fn typing_reaches_the_other_peer() {
    let mut a = Peer::seed(Document::from_text("Hello world\nSecond line"));
    let mut b = Peer::join(&a);
    a.edit(|d| {
        d.insert_text(&at(0, 5), ",", &plain()).unwrap();
    });
    exchange(&mut a, &mut b);
    assert_eq!(text(&b.doc), ["Hello, world", "Second line"]);
    assert!(a.doc.same_content(&b.doc));
}

#[test]
fn splitting_a_paragraph_while_another_peer_types_loses_no_character() {
    let mut a = Peer::seed(Document::from_text("Hello world"));
    let mut b = Peer::join(&a);
    a.edit(|d| {
        d.split_paragraph(&at(0, 5)).unwrap();
    });
    b.edit(|d| {
        d.insert_text(&at(0, 11), "!!!", &plain()).unwrap();
    });
    b.edit(|d| {
        d.insert_text(&at(0, 0), "X", &plain()).unwrap();
    });
    b.edit(|d| {
        d.insert_text(&at(0, 6), "_", &plain()).unwrap();
    });
    exchange(&mut a, &mut b);
    assert!(a.doc.same_content(&b.doc), "{:?} vs {:?}", text(&a.doc), text(&b.doc));
    // "_" went in where the break did; which comes first is Loro's order for the two peers.
    let paras = text(&a.doc);
    assert_eq!(paras.len(), 2);
    assert_eq!(paras.concat(), "XHello_ world!!!");
    assert!(paras[0].starts_with("XHello") && paras[1].ends_with(" world!!!"));
}

#[test]
fn joining_two_paragraphs_while_another_peer_types_in_the_second() {
    let mut a = Peer::seed(Document::from_text("one\ntwo\nthree"));
    let mut b = Peer::join(&a);
    a.edit(|d| {
        d.delete_range(&at(0, 3), &at(1, 0)).unwrap();
    });
    b.edit(|d| {
        d.insert_text(&at(1, 3), "!", &plain()).unwrap();
    });
    exchange(&mut a, &mut b);
    assert!(a.doc.same_content(&b.doc));
    assert_eq!(text(&a.doc), ["onetwo!", "three"]);
}

#[test]
fn formatting_and_typing_in_the_same_words_both_land() {
    let mut a = Peer::seed(Document::from_text("make this bold"));
    let mut b = Peer::join(&a);
    a.edit(|d| {
        d.format_range(&at(0, 5), &at(0, 9), &|c: &mut CharProps| c.bold = Some(true)).unwrap();
    });
    b.edit(|d| {
        d.insert_text(&at(0, 7), "IS", &plain()).unwrap();
    });
    exchange(&mut a, &mut b);
    assert!(a.doc.same_content(&b.doc));
    let Block::Para(p) = &*a.doc.body[0] else { panic!() };
    assert_eq!(p.text, "make thISis bold");
    let bold: String = p
        .runs
        .iter()
        .scan(0usize, |at, r| {
            let s = *at;
            *at += r.len;
            Some((s, r))
        })
        .filter(|(_, r)| r.props.bold == Some(true))
        .map(|(s, r)| p.text[s..s + r.len].to_string())
        .collect();
    assert!(bold.contains("th") && bold.contains("is"), "bold: {bold:?}");
}

#[test]
fn deleting_a_paragraph_while_another_peer_types_in_it_keeps_the_typing() {
    let mut a = Peer::seed(Document::from_text("keep\ngone\nafter"));
    let mut b = Peer::join(&a);
    a.edit(|d| {
        d.remove_block(StoryRef::Body, &Path::top(1)).unwrap();
    });
    b.edit(|d| {
        d.insert_text(&at(1, 2), "TYPED", &plain()).unwrap();
    });
    exchange(&mut a, &mut b);
    assert!(a.doc.same_content(&b.doc));
    assert!(text(&a.doc).concat().contains("TYPED"), "{:?}", text(&a.doc));
}

#[test]
fn two_peers_typing_in_different_cells_of_one_table_keep_both() {
    let mut doc = Document::from_text("before\nafter");
    doc.insert_block(StoryRef::Body, &Path::top(1), Block::Table(Table::new(2, 2, 400.0))).unwrap();
    let mut a = Peer::seed(doc);
    let mut b = Peer::join(&a);
    let cell = |r: usize, t: usize| Pos::new(StoryRef::Body, Path(vec![1, r as u32, t as u32, 0]), 0);
    a.edit(|d| {
        d.insert_text(&cell(0, 0), "from a", &plain()).unwrap();
    });
    b.edit(|d| {
        d.insert_text(&cell(1, 1), "from b", &plain()).unwrap();
    });
    exchange(&mut a, &mut b);
    assert!(a.doc.same_content(&b.doc));
    assert!(a.notices.is_empty() && b.notices.is_empty());
    let grid = |p: &Peer| -> Vec<String> {
        let Block::Table(t) = &*p.doc.body[1] else { panic!("a table") };
        t.rows
            .iter()
            .flat_map(|r| {
                r.cells.iter().map(|c| {
                    c.blocks
                        .iter()
                        .map(|b| match &**b {
                            Block::Para(p) => p.text.clone(),
                            Block::Table(_) => "<table>".into(),
                        })
                        .collect::<String>()
                })
            })
            .collect()
    };
    assert_eq!(grid(&a), ["from a", "", "", "from b"]);
    assert_eq!(text(&a.doc), ["before", "<table>", "after"]);
}

#[test]
fn two_peers_setting_one_cell_property_at_once_keep_one_and_say_so() {
    let mut doc = Document::from_text("before\nafter");
    doc.insert_block(StoryRef::Body, &Path::top(1), Block::Table(Table::new(1, 2, 400.0))).unwrap();
    let mut a = Peer::seed(doc);
    let mut b = Peer::join(&a);
    let shade = |p: &mut Peer, rgb: wordcraft_doc::Rgb| {
        p.edit(|d| {
            let Block::Table(t) = Arc::make_mut(&mut d.body[1]) else { panic!("a table") };
            t.rows[0].cells[0].props.shading = Some(rgb);
        })
    };
    shade(&mut a, wordcraft_doc::Rgb(255, 0, 0));
    shade(&mut b, wordcraft_doc::Rgb(0, 0, 255));
    exchange(&mut a, &mut b);
    assert!(a.doc.same_content(&b.doc));
    assert!(a.notices.contains(&Notice::Table) || b.notices.contains(&Notice::Table));
}

#[test]
fn text_typed_around_a_table_by_another_peer_arrives() {
    let mut doc = Document::from_text("before\nafter");
    doc.insert_block(StoryRef::Body, &Path::top(1), Block::Table(Table::new(1, 1, 200.0))).unwrap();
    let mut a = Peer::seed(doc);
    let mut b = Peer::join(&a);
    a.edit(|d| {
        d.insert_text(&at(0, 6), " A", &plain()).unwrap();
    });
    b.edit(|d| {
        d.insert_text(&at(2, 0), "B ", &plain()).unwrap();
    });
    exchange(&mut a, &mut b);
    assert!(a.doc.same_content(&b.doc));
    assert_eq!(text(&a.doc), ["before A", "<table>", "B after"]);
}

#[test]
fn two_notes_made_at_once_with_one_number_keep_one_and_say_so() {
    let mut a = Peer::seed(Document::from_text("body"));
    let mut b = Peer::join(&a);
    let note = |s: &str| Part { kind: PartKind::Footnote, blocks: Document::from_text(s).body, ..Part::default() };
    a.edit(|d| {
        d.parts.insert(1, note("note from a"));
    });
    b.edit(|d| {
        d.parts.insert(1, note("note from b"));
    });
    exchange(&mut a, &mut b);
    assert!(a.doc.same_content(&b.doc));
    assert_eq!(a.doc.parts.len(), 1);
    assert!(a.notices.contains(&Notice::Part) || b.notices.contains(&Notice::Part));
    a.edit(|d| {
        d.insert_text(&Pos::new(StoryRef::Part(1), Path::top(0), 0), "edited ", &plain()).unwrap();
    });
    exchange(&mut a, &mut b);
    assert!(a.doc.same_content(&b.doc));
}

#[test]
fn styles_and_settings_changed_on_different_entries_both_land() {
    let mut a = Peer::seed(Document::from_text("body"));
    let mut b = Peer::join(&a);
    a.edit(|d| {
        let s = Arc::make_mut(&mut d.styles);
        s.default_chr.size = Some(15.0);
    });
    b.edit(|d| {
        d.settings.even_odd_headers = !d.settings.even_odd_headers;
    });
    exchange(&mut a, &mut b);
    assert!(a.doc.same_content(&b.doc));
    assert_eq!(a.doc.styles.default_chr.size, Some(15.0));
    assert!(a.notices.is_empty() && b.notices.is_empty());
}

#[test]
fn a_picture_arrives_with_its_content() {
    let mut a = Peer::seed(Document::from_text("body"));
    let mut b = Peer::join(&a);
    a.edit(|d| {
        d.add_media(vec![1, 2, 3, 4], "png");
    });
    let bytes = a.take();
    b.receive(&bytes);
    assert!(b.doc.media.is_empty());
    assert_eq!(b.r.wanted().len(), 1);
    for (_, blob) in a.r.take_uploads() {
        b.r.add_blob(blob.to_vec());
    }
    let mut doc = b.doc.clone();
    b.r.apply(&mut doc, &mut []).unwrap();
    b.doc = doc;
    b.r.check(&b.doc).unwrap();
    assert!(a.doc.same_content(&b.doc));
}

#[test]
fn positions_follow_the_text_around_them() {
    let mut a = Peer::seed(Document::from_text("Hello world\nnext"));
    let mut b = Peer::join(&a);
    a.edit(|d| {
        d.insert_text(&at(0, 0), ">> ", &plain()).unwrap();
    });
    a.edit(|d| {
        d.split_paragraph(&at(0, 8)).unwrap();
    });
    let bytes = a.take();
    b.r.link().receive(&bytes);
    let mut positions = [at(0, 6), at(0, 11), at(1, 2)];
    b.r.apply(&mut b.doc, &mut positions).unwrap();
    assert_eq!(text(&b.doc), [">> Hello", " world", "next"]);
    assert_eq!(positions, [at(1, 1), at(1, 6), at(2, 2)]);
}

#[test]
fn a_caret_crosses_as_presence() {
    let mut a = Peer::seed(Document::from_text("Hello world\nnext"));
    let mut b = Peer::join(&a);
    let bytes = a.r.presence(&at(1, 2), &at(0, 3));
    let caret = b.r.caret(&bytes).unwrap();
    assert_eq!((caret.head, caret.anchor), (at(1, 2), at(0, 3)));
    b.edit(|d| {
        d.insert_text(&at(0, 0), "123", &plain()).unwrap();
    });
    exchange(&mut a, &mut b);
    let caret = b.r.caret(&bytes).unwrap();
    assert_eq!(caret.anchor, at(0, 6));
    assert!(b.r.caret(&[1, 2, 3]).is_none());
}

#[test]
fn a_seed_lands_after_the_empty_room_already_arrived() {
    let link = Link::new();
    link.receive(&Link::new().snapshot().unwrap());
    let mut r = Replica::new(link);
    let doc = Document::from_text("Hello world");
    r.seed(&doc).unwrap();
    r.check(&doc).unwrap();
    let joined = Peer::join(&Peer { r, doc, step: 0, notices: Vec::new() });
    assert_eq!(text(&joined.doc), ["Hello world"]);
}

#[test]
fn a_room_that_already_holds_a_document_refuses_another_seed() {
    let a = Peer::seed(Document::from_text("Hello world"));
    let link = Link::new();
    link.receive(&a.r.link().snapshot().unwrap());
    let mut r = Replica::new(link);
    assert!(matches!(r.seed(&Document::from_text("Other")), Err(wordcraft_collab::Error::NotEmpty)));
}

#[test]
fn two_sources_added_at_once_both_stay() {
    use wordcraft_doc::Source;
    let mut a = Peer::seed(Document::from_text("cite me"));
    let mut b = Peer::join(&a);
    a.edit(|d| d.sources.push(Source { tag: "Smith2020".into(), ..Default::default() }));
    b.edit(|d| d.sources.push(Source { tag: "Jones2021".into(), ..Default::default() }));
    exchange(&mut a, &mut b);
    let tags = |p: &Peer| {
        let mut t: Vec<String> = p.doc.sources.iter().map(|s| s.tag.clone()).collect();
        t.sort();
        t
    };
    assert_eq!(tags(&a), ["Jones2021", "Smith2020"]);
    assert_eq!(tags(&b), ["Jones2021", "Smith2020"]);
    assert!(a.doc.same_content(&b.doc));
}

#[test]
fn entries_no_text_refers_to_are_collected_only_when_nothing_can_be_undone() {
    let mut doc = Document::from_text("before\nafter");
    doc.insert_block(StoryRef::Body, &Path::top(1), Block::Table(Table::new(2, 2, 400.0))).unwrap();
    let mut a = Peer::seed(doc);
    a.edit(|d| {
        d.remove_block(StoryRef::Body, &Path::top(1)).unwrap();
    });
    assert_eq!(a.r.collect_orphans().unwrap(), 0, "an Undo could bring the table back");

    let link = Link::new();
    link.receive(&a.r.link().snapshot().unwrap());
    let (mut fresh, doc) = Replica::join(link).unwrap();
    assert_eq!(text(&doc), ["before", "after"]);
    assert_eq!(fresh.collect_orphans().unwrap(), 1);
    assert_eq!(fresh.collect_orphans().unwrap(), 0);

    let link = Link::new();
    link.receive(&fresh.link().snapshot().unwrap());
    let (later, doc) = Replica::join(link).unwrap();
    assert_eq!(text(&doc), ["before", "after"]);
    assert!(later.materialize().same_content(&doc));
}

#[test]
fn undo_past_the_cap_stops_at_the_cap_and_redo_never_revives_a_dropped_redo() {
    let mut a = Peer::seed(Document::from_text(""));
    a.r.set_undo_limit(3);
    for c in "abcdefgh".chars() {
        let n = a.doc.plain_text(StoryRef::Body).chars().count();
        a.edit(|d| {
            d.insert_text(&at(0, n), &c.to_string(), &plain()).unwrap();
        });
    }
    let all = a.doc.plain_text(StoryRef::Body);
    assert_eq!(all, "abcdefgh");
    let first = a.step - 7;
    for back in 0..8 {
        let step = a.step - back;
        let _ = a.r.undo(&mut a.doc, step, &mut []);
    }
    assert_eq!(a.doc.plain_text(StoryRef::Body), "abcde", "only the newest three steps are undoable");
    let now = a.step + 1;
    a.r.redo(&mut a.doc, now, first..i64::MAX, &mut []).unwrap();
    assert_eq!(a.doc.plain_text(StoryRef::Body), all, "Redo brings back what the cap let Undo take");

    for back in 0..2 {
        let step = a.step - back;
        a.r.undo(&mut a.doc, step, &mut []).unwrap();
    }
    assert_eq!(a.doc.plain_text(StoryRef::Body), "abcdef");
    a.r.forget_redo();
    let step = a.step - 2;
    a.r.undo(&mut a.doc, step, &mut []).unwrap();
    assert_eq!(a.doc.plain_text(StoryRef::Body), "abcde");
    a.r.redo(&mut a.doc, now, first..i64::MAX, &mut []).unwrap();
    assert_eq!(a.doc.plain_text(StoryRef::Body), "abcdef", "only the Redo made after the fence comes back");
    a.r.check(&a.doc).unwrap();
}

#[test]
fn every_entry_two_people_change_at_once_leaves_a_notice() {
    let mut a = Peer::seed(Document::from_text("body"));
    let mut b = Peer::join(&a);
    a.edit(|d| {
        Arc::make_mut(&mut d.styles).default_chr.size = Some(15.0);
        d.settings.even_odd_headers = true;
    });
    b.edit(|d| {
        Arc::make_mut(&mut d.styles).default_chr.size = Some(17.0);
        d.settings.even_odd_headers = false;
        d.settings.mirror_margins = true;
    });
    exchange(&mut a, &mut b);
    exchange(&mut a, &mut b);
    assert!(a.doc.same_content(&b.doc));
    let told = |p: &Peer| p.notices.contains(&Notice::Document);
    assert!(told(&a) || told(&b), "a document setting or style changed at once is told");
}

#[test]
fn a_story_longer_than_the_limit_is_refused_not_read() {
    let mut a = Peer::seed(Document::from_text("short"));
    let mut b = Peer::join(&a);
    b.r.set_story_limit(100);
    a.edit(|d| {
        d.insert_text(&at(0, 5), &"x".repeat(200), &plain()).unwrap();
    });
    let bytes = a.take();
    b.r.link().receive(&bytes);
    let mut doc = b.doc.clone();
    assert_eq!(b.r.apply(&mut doc, &mut []).unwrap_err(), wordcraft_collab::Error::TooBig);
    assert_eq!(text(&b.doc), ["short"]);
}

fn table_of(p: &mut Peer, at: usize) -> &mut Table {
    let Block::Table(t) = Arc::make_mut(&mut p.doc.body[at]) else { panic!("a table") };
    t
}

#[test]
fn a_merged_cell_split_again_is_written_as_the_model_has_it() {
    let mut doc = Document::from_text("before\nafter");
    doc.insert_block(StoryRef::Body, &Path::top(1), Block::Table(Table::new(2, 3, 400.0))).unwrap();
    let mut a = Peer::seed(doc);
    a.edit(|d| {
        let Block::Table(t) = Arc::make_mut(&mut d.body[1]) else { panic!("a table") };
        t.merge_right(1, 0, 2);
    });
    a.edit(|d| {
        let Block::Table(t) = Arc::make_mut(&mut d.body[1]) else { panic!("a table") };
        t.split_cell_grid(1, 0, 2, 1);
    });
    let spans: Vec<usize> = table_of(&mut a, 1).rows[1].cells.iter().map(|c| c.span()).collect();
    eprintln!("spans after split: {spans:?}");
}
