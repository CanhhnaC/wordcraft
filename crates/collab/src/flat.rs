//! A story's blocks as the flat text a room holds, and back.
//!
//! Each block is a run of tokens: a paragraph is its text (inline objects as [`PLACEHOLDER`]) then
//! one [`BREAK`]; a table is one [`PLACEHOLDER`]. [`flatten`] gives the tokens and the marks each
//! should carry; [`parse`] reads a slice of the text back into blocks. Reading is total: text left
//! without a break (where two edits met, or from a hostile peer) still makes a paragraph, and a
//! story that would end in a table or hold nothing gets an empty last paragraph of no length.

use std::collections::HashMap;
use std::hash::BuildHasher;
use std::sync::Arc;

use loro::{LoroValue, TextDelta};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use wordcraft_doc::{Block, Blocks, CharProps, InlineObject, ParaProps, Paragraph, Run, SectionProps, Table};

use crate::schema::{BREAK, K_BREAK, K_OBJECT, K_SECTION, K_TABLE, P_CHAR, P_MARK, P_PARA, PLACEHOLDER};
use crate::table::{self, TableShape};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Tok {
    Ch(char),
    Break,
    Table,
    Obj,
}

impl Tok {
    pub(crate) fn ch(self) -> char {
        match self {
            Tok::Ch(c) => c,
            Tok::Break => BREAK,
            Tok::Table | Tok::Obj => PLACEHOLDER,
        }
    }
}

/// Marks by key, sorted.
pub(crate) type Attrs = Vec<(String, LoroValue)>;

/// One mark per field of `value`'s JSON object, keyed `prefix:field`, valued with the field's JSON.
pub(crate) fn attrs_of<T: Serialize>(prefix: &str, value: &T, out: &mut Attrs) {
    if let Ok(Value::Object(fields)) = serde_json::to_value(value) {
        for (k, v) in fields {
            out.push((format!("{prefix}:{k}"), LoroValue::from(v.to_string())));
        }
    }
}

/// The value a mark set by [`attrs_of`] stands for, from the marks of one character.
fn value_of<T: DeserializeOwned + Default, S: BuildHasher>(prefix: &str, attrs: Option<&HashMap<String, LoroValue, S>>) -> T {
    let Some(attrs) = attrs else { return T::default() };
    let mut obj = serde_json::Map::new();
    for (k, v) in attrs {
        if let Some(field) = k.strip_prefix(prefix).and_then(|r| r.strip_prefix(':'))
            && let LoroValue::String(s) = v
            && let Ok(v) = serde_json::from_str::<Value>(s)
            && crate::entries::sane(&v)
        {
            obj.insert(field.to_string(), v);
        }
    }
    if obj.is_empty() {
        return T::default();
    }
    serde_json::from_value(Value::Object(obj)).unwrap_or_default()
}

fn text_attr<S: BuildHasher>(attrs: Option<&HashMap<String, LoroValue, S>>, key: &str) -> Option<String> {
    match attrs?.get(key)? {
        LoroValue::String(s) => Some(s.to_string()),
        _ => None,
    }
}

/// Blocks as tokens, each with the marks it should carry ([`Flat::ids`] adds the table and object
/// ids once they are known).
pub(crate) struct Flat<'a> {
    pub toks: Vec<Tok>,
    pub attrs: Vec<Arc<Attrs>>,
    /// Tables and inline objects by token index.
    pub tables: Vec<(usize, &'a Table)>,
    pub objects: Vec<(usize, &'a InlineObject)>,
    /// Unshown tables by token index.
    pub unshown: Vec<(usize, String)>,
    /// Tokens per block.
    pub lens: Vec<u32>,
}

/// `unshown` gives the table id of a block that is the empty paragraph shown for a table's
/// placeholder, which stays a placeholder of that table.
pub(crate) fn flatten<'a>(blocks: &'a [Arc<Block>], unshown: &HashMap<*const Block, String>) -> Flat<'a> {
    let mut f = Flat {
        toks: Vec::new(),
        attrs: Vec::new(),
        tables: Vec::new(),
        objects: Vec::new(),
        unshown: Vec::new(),
        lens: Vec::with_capacity(blocks.len()),
    };
    let none: Arc<Attrs> = Arc::new(Vec::new());
    for b in blocks {
        let start = f.toks.len();
        match &**b {
            Block::Table(t) => {
                f.tables.push((f.toks.len(), t));
                f.toks.push(Tok::Table);
                f.attrs.push(none.clone());
            }
            Block::Para(p) => match unshown.get(&Arc::as_ptr(b)) {
                Some(id) => {
                    f.unshown.push((f.toks.len(), id.clone()));
                    f.toks.push(Tok::Table);
                    f.attrs.push(none.clone());
                }
                None => flatten_para(p, &mut f),
            },
        }
        f.lens.push((f.toks.len() - start) as u32);
    }
    f
}

fn flatten_para<'a>(p: &'a Paragraph, f: &mut Flat<'a>) {
    let mut objects = p.objects.iter();
    let mut runs = p.runs.iter();
    let mut run_left = 0usize;
    let mut run_attrs: Arc<Attrs> = Arc::new(Vec::new());
    for c in p.text.chars() {
        while run_left == 0 {
            match runs.next() {
                Some(r) => {
                    run_left = r.len;
                    let mut a = Vec::new();
                    attrs_of(P_CHAR, &r.props, &mut a);
                    a.sort_by(|x, y| x.0.cmp(&y.0));
                    run_attrs = Arc::new(a);
                }
                None => {
                    run_left = usize::MAX;
                    run_attrs = Arc::new(Vec::new());
                }
            }
        }
        run_left = run_left.saturating_sub(c.len_utf8());
        if c == PLACEHOLDER {
            if let Some(o) = objects.next() {
                f.objects.push((f.toks.len(), o));
            }
            f.toks.push(Tok::Obj);
        } else {
            f.toks.push(Tok::Ch(c));
        }
        f.attrs.push(run_attrs.clone());
    }
    let mut a: Attrs = vec![(K_BREAK.to_string(), LoroValue::Bool(true))];
    attrs_of(P_PARA, &p.props, &mut a);
    attrs_of(P_MARK, &p.mark, &mut a);
    if let Some(s) = &p.section
        && let Ok(json) = serde_json::to_string(s)
    {
        a.push((K_SECTION.to_string(), LoroValue::from(json)));
    }
    a.sort_by(|x, y| x.0.cmp(&y.0));
    f.toks.push(Tok::Break);
    f.attrs.push(Arc::new(a));
}

fn table_attr<S: BuildHasher>(attrs: Option<&HashMap<String, LoroValue, S>>) -> Option<String> {
    text_attr(attrs, K_TABLE).filter(|id| table::valid_id(id))
}

/// The tokens a slice of a story's text holds, with each token's table or object id.
pub(crate) fn tokens(delta: &[TextDelta]) -> (Vec<Tok>, Vec<Option<String>>) {
    let mut toks = Vec::new();
    let mut ids = Vec::new();
    for d in delta {
        let TextDelta::Insert { insert, attributes } = d else { continue };
        let a = attributes.as_ref();
        let brk = a.is_some_and(|a| a.contains_key(K_BREAK));
        let table = table_attr(a);
        let object = text_attr(a, K_OBJECT);
        for c in insert.chars() {
            let (t, id) = if brk && c == BREAK {
                (Tok::Break, None)
            } else if table.is_some() && c == PLACEHOLDER {
                (Tok::Table, table.clone())
            } else if object.is_some() && c == PLACEHOLDER {
                (Tok::Obj, object.clone())
            } else {
                (Tok::Ch(c), None)
            };
            toks.push(t);
            ids.push(id);
        }
    }
    (toks, ids)
}

/// What a parsed slice needs from the rest of the room.
pub(crate) trait Lookup {
    fn table(&self, id: &str) -> Option<(Table, TableShape)>;
    fn object(&self, id: &str) -> Option<InlineObject>;
    /// Cell texts whose table a read just took out of the model.
    fn gone(&self, _roots: Vec<String>) {}
}

/// The table or inline objects a block holds, by their ids in the room.
#[derive(Default)]
pub(crate) enum Ids {
    #[default]
    None,
    Table(Box<TableShape>),
    Objects(Vec<String>),
}

impl Ids {
    pub(crate) fn holds(&self, id: &str) -> bool {
        match self {
            Ids::None => false,
            Ids::Table(t) => t.id == id,
            Ids::Objects(o) => o.iter().any(|x| x == id),
        }
    }
}

/// Blocks read from a slice of a story's text, the tokens each takes there, and their ids.
pub(crate) struct Parsed {
    pub blocks: Blocks,
    pub lens: Vec<u32>,
    pub ids: Vec<Ids>,
}

struct Building {
    p: Paragraph,
    toks: u32,
    last: Option<CharProps>,
    ids: Vec<String>,
}

impl Building {
    fn new() -> Building {
        Building { p: Paragraph::new(), toks: 0, last: None, ids: Vec::new() }
    }

    fn push(&mut self, c: char, props: &CharProps) {
        self.p.text.push(c);
        match self.p.runs.last_mut() {
            Some(r) if self.last.as_ref() == Some(props) => r.len += c.len_utf8(),
            _ => {
                self.p.runs.push(Run { len: c.len_utf8(), props: props.clone() });
                self.last = Some(props.clone());
            }
        }
    }
}

/// Reads blocks from `delta`, a slice of a story that starts at a block. `whole` says the slice
/// is the whole story, which gets an empty paragraph when it holds nothing: a story the people
/// in a room emptied between them still has a paragraph to type in.
///
/// The break and table marks count only on the character they belong to ([`BREAK`],
/// [`PLACEHOLDER`]). Loro's undo re-marks a break when it undoes another mark of exactly the same
/// range, and a letter that lands inside the new mark would otherwise be read as a paragraph break.
pub(crate) fn parse(delta: &[TextDelta], look: &dyn Lookup, whole: bool) -> Parsed {
    let mut out = Parsed { blocks: Vec::new(), lens: Vec::new(), ids: Vec::new() };
    let mut cur = Building::new();
    let mut cached = None;
    let finish = |out: &mut Parsed, cur: &mut Building| {
        let b = std::mem::replace(cur, Building::new());
        out.blocks.push(Arc::new(Block::Para(b.p)));
        out.lens.push(b.toks);
        out.ids.push(if b.ids.is_empty() { Ids::None } else { Ids::Objects(b.ids) });
    };
    for d in delta {
        let TextDelta::Insert { insert, attributes } = d else { continue };
        let a = attributes.as_ref();
        let brk = a.is_some_and(|a| a.contains_key(K_BREAK));
        let table = table_attr(a);
        let object_id = text_attr(a, K_OBJECT);
        let object = object_id.as_deref().and_then(|id| look.object(id));
        let mut props: Option<CharProps> = None;
        for c in insert.chars() {
            if brk && c == BREAK {
                cur.toks += 1;
                cur.p.props = value_of::<ParaProps, _>(P_PARA, a);
                cur.p.mark = value_of::<CharProps, _>(P_MARK, a);
                cur.p.section = text_attr(a, K_SECTION).and_then(|s| serde_json::from_str::<SectionProps>(&s).ok()).map(Box::new);
                finish(&mut out, &mut cur);
                continue;
            }
            if let (Some(id), true) = (&table, c == PLACEHOLDER) {
                if cur.toks > 0 {
                    finish(&mut out, &mut cur);
                }
                let shape = match look.table(id) {
                    Some((t, shape)) => {
                        out.blocks.push(Arc::new(Block::Table(t)));
                        shape
                    }
                    None => {
                        out.blocks.push(Arc::new(Block::Para(Paragraph::new())));
                        TableShape::unshown(id)
                    }
                };
                out.lens.push(1);
                out.ids.push(Ids::Table(Box::new(shape)));
                continue;
            }
            cur.toks += 1;
            let props = props.get_or_insert_with(|| match a {
                None => CharProps::default(),
                Some(a) => match &cached {
                    Some((key, props)) if key == a => CharProps::clone(props),
                    _ => {
                        let props = value_of::<CharProps, _>(P_CHAR, Some(a));
                        cached = Some((a.clone(), props.clone()));
                        props
                    }
                },
            });
            if c == PLACEHOLDER {
                if let (Some(o), Some(id)) = (&object, &object_id) {
                    cur.p.objects.push(o.clone());
                    cur.ids.push(id.clone());
                    cur.push(c, props);
                }
            } else {
                cur.push(c, props);
            }
        }
    }
    if cur.toks > 0 {
        finish(&mut out, &mut cur);
    }
    if whole && out.blocks.is_empty() {
        out.blocks.push(Arc::new(Block::Para(Paragraph::new())));
        out.lens.push(0);
        out.ids.push(Ids::None);
    }
    out
}
