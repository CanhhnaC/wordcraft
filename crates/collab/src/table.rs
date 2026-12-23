//! Tables in a room: rows, columns and cells with identities of their own, so what two people do
//! to different parts of one table meets instead of replacing each other.
//!
//! The room holds a table `T` as roots named from ids that are unique per copy (so two copies
//! creating at once never write one container):
//!
//! ```text
//! tbl:T            Map           entries `owner|field`: `t` table props, `r:R` row props,
//!                                `c:R:C` cell props (`~end` is the id of the last column the cell covers),
//!                                `w:C|v` a column's width
//! rows:T, cols:T   MovableList   row ids and column ids in order
//! cell:T:R:C       Text          the cell's blocks, flat as in the body
//! ```
//!
//! A cell is the pair (row id, id of the column it starts in). The model has no ids, so a local
//! change is matched to them by comparing the old table with the new one ([`write`]); a table is
//! read back whole, and a change to one cell's text rebuilds only that cell.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use loro::{LoroDoc, LoroMovableList};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use wordcraft_doc::props::{CellProps, RowProps, TableProps};
use wordcraft_doc::{Block, Blocks, Cell, ControlWrap, Document, Paragraph, Path, Pos, Row, StoryRef, Table};

use crate::Error;
use crate::diff::{Op, diff};
use crate::entries::{self, Entry};
use crate::flat::{Ids, Lookup};
use crate::schema::TBL;
use crate::story::{Story, Writer};

/// Table size limits: a write over any is refused; a read cuts rows and columns to theirs, and
/// whole rows from the first one that would pass the cell limit or need too many cells made up
/// ([`most_made_up`]), the same on every copy.
const MAX_COLS: usize = 256;
const MAX_ROWS: usize = 32_767;
const MAX_CELLS: usize = 30_000;
/// Empty cells a read makes up where the room has none, for a table whose own cells number `held`.
/// Rows and columns people add at once meet in such cells. A few hundred row and column ids name
/// tens of thousands of them, and a room can hold many tables, so what they cost has to follow what
/// the room holds.
const fn most_made_up(held: usize) -> usize {
    1000 + 8 * held
}
/// Deepest table nesting written or read.
pub(crate) const MAX_DEPTH: usize = 40;
const CONTROLS: &str = "~controls";
const BARE: &str = "~bare";
const END: &str = "~end";

pub(crate) fn tbl_root(t: &str) -> String {
    format!("tbl:{t}")
}
pub(crate) fn rows_root(t: &str) -> String {
    format!("rows:{t}")
}
pub(crate) fn cols_root(t: &str) -> String {
    format!("cols:{t}")
}
pub(crate) fn cell_root(t: &str, r: &str, c: &str) -> String {
    format!("cell:{t}:{r}:{c}")
}

/// Whether `id` has the form `Writer::fresh_id` gives. Ids are parts of root names, so one of any
/// other form (a peer can write what it likes) is not read.
pub(crate) fn valid_id(id: &str) -> bool {
    let hex = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
    id.split_once('.').is_some_and(|(peer, n)| !peer.is_empty() && peer.bytes().all(hex) && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// The table a root container belongs to, by its name.
pub(crate) fn table_of_root(name: &str) -> Option<&str> {
    let rest = name.strip_prefix("tbl:").or_else(|| name.strip_prefix("rows:")).or_else(|| name.strip_prefix("cols:"));
    let t = match rest {
        Some(t) => t,
        None => name.strip_prefix("cell:")?.split(':').next()?,
    };
    Some(t).filter(|t| valid_id(t))
}

pub(crate) fn is_cell_root(name: &str) -> bool {
    name.starts_with("cell:")
}

/// A cell as the model last matched it to the room.
pub(crate) struct CellShape {
    pub col: String,
    pub story: Story,
    /// What the room holds for this cell differs from what was read (its span was cut short by a
    /// neighbour, or the cell was made up to fill a hole), so the next write sets its entries.
    pub dirty: bool,
}

pub(crate) struct RowShape {
    pub id: String,
    pub cells: Vec<CellShape>,
}

/// The ids a table block was read from or written to, parallel to its rows and cells.
pub(crate) struct TableShape {
    pub id: String,
    pub cols: Vec<String>,
    pub rows: Vec<RowShape>,
    /// The read left out some of the room's rows or columns.
    pub cut: bool,
}

impl TableShape {
    /// The shape of a placeholder shown as an empty paragraph.
    pub(crate) fn unshown(id: &str) -> TableShape {
        TableShape { id: id.to_string(), cols: Vec::new(), rows: Vec::new(), cut: false }
    }

    /// The text roots of the table's cells and of the cells of tables in them.
    pub(crate) fn roots(&self, out: &mut Vec<String>) {
        for row in &self.rows {
            for cell in &row.cells {
                out.push(cell.story.root.clone());
                cell.story.collect_roots(out);
            }
        }
    }
}

pub(crate) fn same_blocks(a: &[Arc<Block>], b: &[Arc<Block>]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| Arc::ptr_eq(x, y) || x == y)
}

fn same_cell(a: &Cell, b: &Cell) -> bool {
    a.props == b.props && a.controls == b.controls && same_blocks(&a.blocks, &b.blocks)
}

fn same_row(a: &Row, b: &Row) -> bool {
    a.props == b.props && a.controls == b.controls && a.cells.len() == b.cells.len() && a.cells.iter().zip(&b.cells).all(|(x, y)| same_cell(x, y))
}

/// Rows whose text is the same whatever columns were added around it: a row that only gained or
/// lost cells is still that row, so work typed in it by someone else is not thrown away.
fn same_content(a: &Row, b: &Row) -> bool {
    let full = |r: &Row| -> Vec<Vec<Arc<Block>>> { r.cells.iter().filter(|c| !is_empty_cell(c)).map(|c| c.blocks.clone()).collect() };
    let (x, y) = (full(a), full(b));
    x.len() == y.len() && x.iter().zip(&y).all(|(p, q)| same_blocks(p, q))
}

fn is_empty_cell(c: &Cell) -> bool {
    c.blocks.iter().all(|b| matches!(&**b, Block::Para(p) if p.text.is_empty()))
}

pub(crate) fn same_table(a: &Table, b: &Table) -> bool {
    a.props == b.props
        && a.grid == b.grid
        && a.controls == b.controls
        && a.rows.len() == b.rows.len()
        && a.rows.iter().zip(&b.rows).all(|(x, y)| same_row(x, y))
}

fn list_ids(l: &LoroMovableList) -> Vec<String> {
    let mut out = Vec::new();
    for i in 0..l.len() {
        if let Some(v) = l.get(i)
            && let Ok(s) = v.into_value().map(|v| v.into_string())
            && let Ok(s) = s
        {
            out.push(s.to_string());
        } else {
            out.push(String::new());
        }
    }
    out
}

fn dedupe(ids: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    ids.into_iter().filter(|s| valid_id(s) && seen.insert(s.clone())).collect()
}

/// Makes the list hold `new` where it held `old`, deleting, inserting and moving as little as it
/// can. An id in neither was cut from what was read and stays.
fn reconcile(l: &LoroMovableList, old: &[&str], new: &[String]) -> Result<(), Error> {
    let mut cur = list_ids(l);
    let want: HashSet<&str> = new.iter().map(String::as_str).collect();
    let had: HashSet<&str> = old.iter().copied().collect();
    let mut seen = HashSet::new();
    let again: Vec<bool> = cur.iter().map(|id| !seen.insert(id.clone())).collect();
    for i in (0..cur.len()).rev() {
        let id = cur[i].as_str();
        if again[i] || !valid_id(id) || (had.contains(id) && !want.contains(id)) {
            l.delete(i, 1).map_err(Error::loro)?;
            cur.remove(i);
        }
    }
    for (i, id) in new.iter().enumerate() {
        if cur.get(i) == Some(id) {
            continue;
        }
        match cur.iter().position(|x| x == id) {
            Some(j) => {
                l.mov(j, i).map_err(Error::loro)?;
                let x = cur.remove(j);
                cur.insert(i, x);
            }
            None => {
                l.insert(i, id.as_str()).map_err(Error::loro)?;
                cur.insert(i, id.clone());
            }
        }
    }
    Ok(())
}

struct By<'a, T>(&'a T, fn(&T, &T) -> bool);

impl<T> PartialEq for By<'_, T> {
    fn eq(&self, o: &Self) -> bool {
        (self.1)(self.0, o.0)
    }
}

/// Matches the items of `new` to those of `old`: the same items by `eq` first (in order), then
/// those between two matches by position. Returns the old index of each new item, if any, and the
/// old items nothing matched.
pub(crate) fn align<T>(old: &[&T], new: &[&T], eq: fn(&T, &T) -> bool, by_position: bool) -> (Vec<Option<usize>>, Vec<usize>) {
    let o: Vec<By<T>> = old.iter().map(|x| By(*x, eq)).collect();
    let n: Vec<By<T>> = new.iter().map(|x| By(*x, eq)).collect();
    let mut pairs = vec![None; new.len()];
    let mut deleted = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    let (mut gap_old, mut gap_new): (Vec<usize>, Vec<usize>) = (Vec::new(), Vec::new());
    let flush = |pairs: &mut Vec<Option<usize>>, deleted: &mut Vec<usize>, gap_old: &mut Vec<usize>, gap_new: &mut Vec<usize>| {
        let k = if by_position { gap_old.len().min(gap_new.len()) } else { 0 };
        for x in 0..k {
            pairs[gap_new[x]] = Some(gap_old[x]);
        }
        deleted.extend(gap_old.drain(k..));
        gap_old.clear();
        gap_new.clear();
    };
    for op in diff(&o, &n) {
        match op {
            Op::Keep(c) => {
                flush(&mut pairs, &mut deleted, &mut gap_old, &mut gap_new);
                for x in 0..c {
                    pairs[j + x] = Some(i + x);
                }
                i += c;
                j += c;
            }
            Op::Delete(c) => {
                gap_old.extend(i..i + c);
                i += c;
            }
            Op::Insert(c) => {
                gap_new.extend(j..j + c);
                j += c;
            }
        }
    }
    flush(&mut pairs, &mut deleted, &mut gap_old, &mut gap_new);
    (pairs, deleted)
}

fn object_of<T: Serialize>(v: &T) -> serde_json::Map<String, Value> {
    match serde_json::to_value(v) {
        Ok(Value::Object(m)) => m,
        _ => serde_json::Map::new(),
    }
}

fn props_fields<T: Serialize>(props: &T, controls: &ControlWrap) -> BTreeMap<String, String> {
    let mut out: BTreeMap<String, String> = object_of(props).into_iter().map(|(k, v)| (k, v.to_string())).collect();
    if !controls.is_empty()
        && let Ok(v) = serde_json::to_string(controls)
    {
        out.insert(CONTROLS.to_string(), v);
    }
    out
}

fn from_fields<T: DeserializeOwned + Default>(fields: Option<&BTreeMap<String, Value>>) -> (T, ControlWrap) {
    let Some(fields) = fields else { return (T::default(), ControlWrap::default()) };
    let obj: serde_json::Map<String, Value> = fields.iter().filter(|(k, _)| !k.starts_with('~')).map(|(k, v)| (k.clone(), v.clone())).collect();
    let props = if obj.is_empty() { T::default() } else { serde_json::from_value(Value::Object(obj)).unwrap_or_default() };
    let controls = fields.get(CONTROLS).and_then(|v| serde_json::from_value(v.clone()).ok()).unwrap_or_default();
    (props, controls)
}

/// The entries of a table's map, loaded when a write first needs to compare with them.
struct Held {
    entries: Option<BTreeMap<String, Entry>>,
}

struct Entries<'a> {
    id: &'a str,
    map: loro::LoroMap,
    held: Held,
    fresh: bool,
}

impl Entries<'_> {
    /// Makes `owner`'s entries exactly `fields`.
    fn set(&mut self, w: &mut Writer<'_>, owner: &str, fields: &BTreeMap<String, String>) -> Result<(), Error> {
        let prefix = format!("{owner}|");
        if !self.fresh && self.held.entries.is_none() {
            self.held.entries = Some(entries::all(&self.map));
        }
        let gone: Vec<String> = self
            .held
            .entries
            .as_ref()
            .map(|h| {
                h.range(prefix.clone()..)
                    .take_while(|(k, _)| k.starts_with(&prefix))
                    .filter(|(k, _)| !fields.contains_key(&k[prefix.len()..]))
                    .map(|(k, _)| k.clone())
                    .collect()
            })
            .unwrap_or_default();
        for (field, json) in fields {
            let key = format!("{prefix}{field}");
            if self.held.entries.as_ref().is_some_and(|h| h.get(&key).is_some_and(|e| e.json == *json)) {
                continue;
            }
            w.known.put_scoped(TBL, &format!("{}|{key}", self.id), &self.map, &key, json, None)?;
            if let Some(h) = self.held.entries.as_mut() {
                h.insert(key, Entry { json: json.clone(), base: 0, order: None });
            }
        }
        for key in gone {
            w.known.delete_scoped(TBL, &format!("{}|{key}", self.id), &self.map, &key)?;
            if let Some(h) = self.held.entries.as_mut() {
                h.remove(&key);
            }
        }
        Ok(())
    }
}

struct Col<'a> {
    cells: Vec<Option<&'a Cell>>,
}

fn to_cols<'a>(t: &'a Table, s: &[Vec<Option<usize>>], rows: Vec<usize>) -> Vec<Col<'a>> {
    s.iter().map(|col| Col { cells: col.iter().zip(&rows).map(|(k, &r)| k.map(|k| &t.rows[r].cells[k])).collect() }).collect()
}

/// Where each cell of `row` starts on the grid.
fn starts(row: &Row) -> Vec<usize> {
    let mut at = row.first_grid();
    row.cells
        .iter()
        .map(|c| {
            let s = at;
            at += c.span();
            s
        })
        .collect()
}

fn empty_old() -> Blocks {
    vec![Arc::new(Block::Para(Paragraph::new()))]
}

/// Writes the change from `old` (the table and the ids it was matched to) to `new` for table
/// `id`, and returns the ids `new` is matched to. Without an old table, writes a new one.
pub(crate) fn write(w: &mut Writer<'_>, id: &str, old: Option<(&Table, TableShape)>, new: &Table, caret: Option<&Pos>) -> Result<TableShape, Error> {
    if w.depth >= MAX_DEPTH {
        return Err(Error::TooDeep);
    }
    if new.rows.len() > MAX_ROWS
        || new.grid.len() > MAX_COLS
        || new.rows.iter().any(|r| r.cells.len() > MAX_COLS)
        || new.rows.iter().map(|r| r.cells.len()).sum::<usize>() > MAX_CELLS
    {
        return Err(Error::TooBig);
    }
    // Such a table or row reads back in another form (see `read`).
    *w.stale |= new.rows.is_empty() || new.cols() == 0 || new.rows.iter().any(|r| r.cells.is_empty());
    w.depth += 1;
    let out = write_in(w, id, old, new, caret);
    w.depth -= 1;
    out
}

fn write_in(w: &mut Writer<'_>, id: &str, old: Option<(&Table, TableShape)>, new: &Table, caret: Option<&Pos>) -> Result<TableShape, Error> {
    let d = w.doc.clone();
    let fresh = old.is_none();
    let mut ent = Entries { id, map: d.get_map(tbl_root(id).as_str()), held: Held { entries: None }, fresh };
    let rows_l = d.get_movable_list(rows_root(id).as_str());
    let cols_l = d.get_movable_list(cols_root(id).as_str());
    let (old_t, mut old_shape) = match old {
        Some((t, s)) => (Some(t), s),
        None => (None, TableShape { id: id.to_string(), cols: Vec::new(), rows: Vec::new(), cut: false }),
    };
    let old_rows: Vec<&Row> = old_t.map(|t| t.rows.iter().collect()).unwrap_or_default();
    let new_rows: Vec<&Row> = new.rows.iter().collect();
    let columns_changed = old_shape.cols.len() != new.cols();
    let (pairs, deleted) = if old_t.is_some() {
        align(&old_rows, &new_rows, if columns_changed { same_content } else { same_row }, false)
    } else {
        (vec![None; new_rows.len()], Vec::new())
    };
    let mut pairs = pairs;
    let mut moved_from: Vec<bool> = vec![false; old_rows.len()];
    if old_rows.len() <= 512 && new_rows.len() <= 512 {
        for eq in [same_row as fn(&Row, &Row) -> bool, same_content] {
            for (j, p) in pairs.iter_mut().enumerate() {
                if p.is_none()
                    && let Some(&o) = deleted.iter().find(|&&o| !moved_from[o] && eq(old_rows[o], new_rows[j]))
                {
                    *p = Some(o);
                    moved_from[o] = true;
                }
            }
        }
    }
    let mut spare = deleted.iter().copied().filter(|&o| !moved_from[o]).collect::<Vec<_>>().into_iter();
    for p in pairs.iter_mut().filter(|p| p.is_none()) {
        match spare.next() {
            Some(o) => {
                *p = Some(o);
                moved_from[o] = true;
            }
            None => break,
        }
    }

    let nc = new.cols();
    let new_cols: Vec<String> = match old_t {
        Some(_) if old_shape.cols.len() == nc => old_shape.cols.clone(),
        Some(ot) => {
            let matched: Vec<(usize, usize)> = pairs.iter().enumerate().filter_map(|(j, p)| p.map(|o| (o, j))).collect();
            let sig = |t: &Table, rows: Vec<usize>, n: usize| -> Vec<Vec<Option<usize>>> {
                let mut cols = vec![Vec::with_capacity(rows.len()); n];
                for r in rows {
                    let row = &t.rows[r];
                    let st = starts(row);
                    let mut at: Vec<Option<usize>> = vec![None; n];
                    for (k, s) in st.into_iter().enumerate() {
                        if s < n {
                            at[s] = Some(k);
                        }
                    }
                    for (g, cell) in at.into_iter().enumerate() {
                        cols[g].push(cell);
                    }
                }
                cols
            };
            let old_sig = sig(ot, matched.iter().map(|m| m.0).collect(), old_shape.cols.len());
            let new_sig = sig(new, matched.iter().map(|m| m.1).collect(), nc);
            let old_cols = to_cols(ot, &old_sig, matched.iter().map(|m| m.0).collect());
            let new_cols = to_cols(new, &new_sig, matched.iter().map(|m| m.1).collect());
            let oc: Vec<&Col> = old_cols.iter().collect();
            let nw: Vec<&Col> = new_cols.iter().collect();
            let (cp, _) = align(
                &oc,
                &nw,
                |a, b| {
                    a.cells.len() == b.cells.len()
                        && a.cells.iter().zip(&b.cells).all(|(x, y)| x.is_none() == y.is_none() && x.zip(*y).is_none_or(|(x, y)| same_cell(x, y)))
                },
                true,
            );
            cp.into_iter().map(|p| p.map(|o| old_shape.cols[o].clone()).unwrap_or_else(|| w.fresh_id())).collect()
        }
        None => (0..nc).map(|_| w.fresh_id()).collect(),
    };
    reconcile(&cols_l, &old_shape.cols.iter().map(String::as_str).collect::<Vec<_>>(), &new_cols)?;
    let widths_changed = old_t.is_none_or(|o| o.grid != new.grid) || old_shape.cols != new_cols;
    for (g, c) in new_cols.iter().enumerate().filter(|_| widths_changed) {
        let json = new
            .grid
            .get(g)
            .map_or_else(|| "null".to_string(), |x| serde_json::Number::from_f64(f64::from(*x)).map_or_else(|| "null".into(), |n| n.to_string()));
        let fields = BTreeMap::from([("v".to_string(), json)]);
        ent.set(w, &format!("w:{c}"), &fields)?;
    }

    let new_row_ids: Vec<String> = pairs.iter().map(|p| p.map(|o| old_shape.rows[o].id.clone()).unwrap_or_else(|| w.fresh_id())).collect();
    reconcile(&rows_l, &old_shape.rows.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), &new_row_ids)?;
    // Where rows or columns are cut, what this write leaves in the room may read differently.
    *w.stale |= old_shape.cut;

    let table_changed = old_t.is_none_or(|o| o.props != new.props || o.controls != new.controls);
    if table_changed {
        ent.set(w, "t", &props_fields(&new.props, &new.controls))?;
    }

    let mut old_rows_shape: Vec<Option<RowShape>> = old_shape.rows.drain(..).map(Some).collect();
    let mut shape_rows: Vec<RowShape> = Vec::with_capacity(new.rows.len());
    for (j, row) in new.rows.iter().enumerate() {
        let rid = new_row_ids[j].clone();
        let old_idx = pairs[j];
        let old_row = old_idx.map(|o| old_rows[o]);
        if old_row.is_none_or(|o| o.props != row.props || o.controls != row.controls) {
            ent.set(w, &format!("r:{rid}"), &props_fields(&row.props, &row.controls))?;
        }
        let mut old_cells: HashMap<String, (usize, CellShape)> = HashMap::new();
        let mut old_dirty: HashSet<String> = HashSet::new();
        let mut old_ends: HashMap<String, String> = HashMap::new();
        if let (Some(o), Some(rs)) = (old_idx, old_idx.and_then(|o| old_rows_shape[o].take())) {
            let ost = starts(old_rows[o]);
            for (k, cs) in rs.cells.into_iter().enumerate() {
                let span = old_rows[o].cells[k].span();
                let end = old_shape.cols.get(ost[k] + span - 1).cloned().unwrap_or_default();
                old_ends.insert(cs.col.clone(), end);
                if cs.dirty {
                    old_dirty.insert(cs.col.clone());
                }
                old_cells.insert(cs.col.clone(), (k, cs));
            }
        }
        let st = starts(row);
        let mut cells: Vec<CellShape> = Vec::with_capacity(row.cells.len());
        for (k, cell) in row.cells.iter().enumerate() {
            let g = st[k];
            let col = new_cols[g.min(new_cols.len() - 1)].clone();
            let end = new_cols[(g + cell.span() - 1).min(new_cols.len() - 1)].clone();
            let owner = format!("c:{rid}:{col}");
            let (mut story, old_cell) = match old_cells.remove(&col) {
                Some((q, cs)) => (cs.story, old_row.map(|r| &r.cells[q])),
                None => (Story::new(cell_root(id, &rid, &col)), None),
            };
            let was_end = old_ends.get(&col);
            let bare = cell.blocks.is_empty();
            let was_bare = old_cell.is_some_and(|o| o.blocks.is_empty());
            if old_cell.is_none_or(|o| o.props != cell.props || o.controls != cell.controls)
                || was_end != Some(&end)
                || old_dirty.contains(&col)
                || bare != was_bare
            {
                let mut fields = props_fields(&cell.props, &cell.controls);
                if bare || was_bare {
                    fields.insert(BARE.to_string(), bare.to_string());
                }
                fields.insert(END.to_string(), Value::String(end).to_string());
                ent.set(w, &owner, &fields)?;
            }
            let text = d.get_text(story.root.as_str());
            let before: &[Arc<Block>] = old_cell.map(|o| o.blocks.as_slice()).unwrap_or(&[]);
            let none = empty_old();
            let before = if old_cell.is_some() { before } else { &none };
            if !same_blocks(before, &cell.blocks) || old_cell.is_none() {
                let in_cell = caret
                    .filter(|p| p.path.0.len() > 3 && p.path.0[1] as usize == j && p.path.0[2] as usize == k)
                    .map(|p| Pos::new(p.story, Path(p.path.0[3..].to_vec()), p.off));
                if story.write(&text, before, &cell.blocks, in_cell.as_ref(), w)? {
                    w.typed.insert(story.root.clone());
                }
            }
            cells.push(CellShape { col, story, dirty: false });
        }
        for (_, (_, gone)) in old_cells {
            let text = d.get_text(gone.story.root.as_str());
            let len = text.len_unicode();
            if len > 0 {
                text.delete(0, len).map_err(Error::loro)?;
            }
            ent.set(w, &format!("c:{rid}:{}", gone.col), &BTreeMap::new())?;
        }
        shape_rows.push(RowShape { id: rid, cells });
    }
    Ok(TableShape { id: id.to_string(), cols: new_cols, rows: shape_rows, cut: old_shape.cut })
}

/// The table `id` as the room holds it now, with the ids its blocks are matched to, or `None`
/// when the room holds no row or no column for it (none ever, or people removed the last of them
/// between them). A row none of whose cells are left in the table's columns has an empty cell in
/// each.
pub(crate) fn read(d: &LoroDoc, look: &dyn Lookup, id: &str) -> Option<(Table, TableShape)> {
    let map = d.get_map(tbl_root(id).as_str());
    let held = entries::all(&map);
    let mut row_ids = dedupe(list_ids(&d.get_movable_list(rows_root(id).as_str())));
    let mut cols = dedupe(list_ids(&d.get_movable_list(cols_root(id).as_str())));
    if row_ids.is_empty() || cols.is_empty() {
        return None;
    }
    let mut cut = row_ids.len() > MAX_ROWS || cols.len() > MAX_COLS;
    row_ids.truncate(MAX_ROWS);
    cols.truncate(MAX_COLS);
    let mut owners: HashMap<&str, BTreeMap<String, Value>> = HashMap::new();
    for (k, e) in &held {
        let Some((owner, field)) = k.split_once('|') else { continue };
        let Ok(v) = serde_json::from_str::<Value>(&e.json) else { continue };
        if crate::entries::sane(&v) {
            owners.entry(owner).or_default().insert(field.to_string(), v);
        }
    }
    let (props, controls) = from_fields::<TableProps>(owners.get("t"));
    let grid: Vec<f32> = cols
        .iter()
        .filter_map(|c| owners.get(format!("w:{c}").as_str()).and_then(|f| f.get("v")).and_then(Value::as_f64).map(|x| x as f32))
        .collect();
    let col_idx: HashMap<&str, usize> = cols.iter().enumerate().map(|(i, c)| (c.as_str(), i)).collect();
    let mut by_row: HashMap<&str, Vec<(&str, &BTreeMap<String, Value>)>> = HashMap::new();
    for (owner, fields) in &owners {
        if let Some(rest) = owner.strip_prefix("c:")
            && let Some((r, c)) = rest.split_once(':')
        {
            by_row.entry(r).or_default().push((c, fields));
        }
    }
    let mut rows = Vec::with_capacity(row_ids.len());
    let mut shape_rows = Vec::with_capacity(row_ids.len());
    let mut shown = 0usize;
    let mut made_up = 0usize;
    let most = most_made_up(by_row.values().map(Vec::len).sum());
    for rid in &row_ids {
        let (row_props, row_controls) = from_fields::<RowProps>(owners.get(format!("r:{rid}").as_str()));
        let mut found: Vec<Planned<'_>> = Vec::new();
        for (c, fields) in by_row.get(rid.as_str()).map(Vec::as_slice).unwrap_or(&[]) {
            let (Some(&start), Some(end)) = (col_idx.get(c), fields.get(END).and_then(Value::as_str)) else { continue };
            let (mut props, controls) = from_fields::<CellProps>(Some(fields));
            let mut dirty = false;
            if let Some(&e) = col_idx.get(end)
                && e >= start
                && e - start < 63
                && e - start + 1 != props.span.clamp(1, 63) as usize
            {
                props.span = (e - start + 1) as u32;
                dirty = true;
            }
            let bare = fields.get(BARE).and_then(Value::as_bool).unwrap_or(false);
            found.push(Planned { start, col: c, props, controls, dirty, bare, made_up: false });
        }
        found.sort_by_key(|f| f.start);
        found.dedup_by_key(|f| f.start);
        // The row's cells, with one made up for each column no cell covers before the last.
        let mut plan: Vec<Planned<'_>> = Vec::with_capacity(found.len());
        let mut at = (row_props.grid_before as usize).min(63);
        for cell in found {
            if cell.start < at
                && let Some(prev) = plan.last_mut()
            {
                prev.props.span = (cell.start - prev.start).max(1) as u32;
                prev.dirty = true;
            }
            while at < cell.start {
                plan.push(Planned::empty(at, &cols[at]));
                at += 1;
            }
            at = cell.start + cell.props.span.clamp(1, 63) as usize;
            plan.push(cell);
        }
        if plan.is_empty() {
            plan = cols.iter().enumerate().map(|(at, col)| Planned::empty(at, col)).collect();
        }
        shown += plan.len();
        made_up += plan.iter().filter(|c| c.made_up).count();
        if shown > MAX_CELLS || made_up > most {
            cut = true;
            break;
        }
        let mut cells: Vec<Cell> = Vec::with_capacity(plan.len());
        let mut shapes: Vec<CellShape> = Vec::with_capacity(plan.len());
        for Planned { col, props, controls, dirty, bare, .. } in plan {
            let root = cell_root(id, rid, col);
            let mut story = Story::new(root.clone());
            let mut blocks = story.read_all(&d.get_text(root.as_str()), look);
            if bare && blocks.iter().all(|b| matches!(&**b, Block::Para(p) if p.text.is_empty())) {
                blocks.clear();
            }
            cells.push(Cell { props, blocks, controls });
            shapes.push(CellShape { col: col.to_string(), story, dirty });
        }
        rows.push(Row { props: row_props, cells, controls: row_controls });
        shape_rows.push(RowShape { id: rid.clone(), cells: shapes });
    }
    Some((Table { props, grid, rows, controls }, TableShape { id: id.to_string(), cols, rows: shape_rows, cut }))
}

/// A cell of a row being read, before its text is.
struct Planned<'a> {
    start: usize,
    col: &'a str,
    props: CellProps,
    controls: ControlWrap,
    dirty: bool,
    bare: bool,
    made_up: bool,
}

impl<'a> Planned<'a> {
    /// A cell made up where the room has none.
    fn empty(start: usize, col: &'a str) -> Planned<'a> {
        Planned {
            start,
            col,
            props: CellProps { span: 1, ..CellProps::default() },
            controls: ControlWrap::default(),
            dirty: true,
            bare: false,
            made_up: true,
        }
    }
}

/// The text roots of the cells table `id` has entries for.
pub(crate) fn roots_of(d: &LoroDoc, id: &str) -> Vec<String> {
    let map = d.get_map(tbl_root(id).as_str());
    let mut out = BTreeSet::new();
    for k in entries::all(&map).keys() {
        if let Some(owner) = k.split('|').next()
            && let Some(rest) = owner.strip_prefix("c:")
            && rest.split_once(':').is_some_and(|(r, c)| valid_id(r) && valid_id(c))
        {
            out.insert(format!("cell:{id}:{rest}"));
        }
    }
    out.into_iter().collect()
}

/// Where a table block is: the top story, the cells to go down through (block, row, cell), and
/// its block in the story it is then in.
pub(crate) struct TablePath {
    pub story: StoryRef,
    pub hops: Vec<(usize, usize, usize)>,
    pub block: usize,
}

/// A cell, as the hops down to it from its top story.
pub(crate) type CellPath = (StoryRef, Vec<(usize, usize, usize)>);

/// Where the tables of `tables` and the cells of `cells` (by text root) are now, in one walk.
#[derive(Default)]
pub(crate) struct Places<'a> {
    tables: HashSet<&'a str>,
    cells: HashSet<&'a str>,
    pub at_table: HashMap<String, TablePath>,
    pub at_cell: HashMap<String, CellPath>,
}

impl<'a> Places<'a> {
    pub(crate) fn of(stories: &BTreeMap<StoryRef, Story>, tables: HashSet<&'a str>, cells: HashSet<&'a str>) -> Places<'a> {
        let mut places = Places { tables, cells, ..Places::default() };
        for (key, story) in stories {
            places.walk(*key, story, &mut Vec::new());
        }
        places
    }

    fn walk(&mut self, top: StoryRef, story: &Story, hops: &mut Vec<(usize, usize, usize)>) {
        for (b, ids) in story.ids.iter().enumerate() {
            let Ids::Table(sh) = ids else { continue };
            // A wanted cell's table is among the wanted tables, so no other table's cells are.
            let wanted = self.tables.contains(sh.id.as_str());
            if wanted {
                self.at_table.entry(sh.id.clone()).or_insert_with(|| TablePath { story: top, hops: hops.clone(), block: b });
            }
            for (r, row) in sh.rows.iter().enumerate() {
                for (c, cell) in row.cells.iter().enumerate() {
                    hops.push((b, r, c));
                    if wanted && self.cells.contains(cell.story.root.as_str()) {
                        self.at_cell.insert(cell.story.root.clone(), (top, hops.clone()));
                    }
                    self.walk(top, &cell.story, hops);
                    hops.pop();
                }
            }
        }
    }
}

/// Whether some table has more than one placeholder, shown or not.
pub(crate) fn repeated(stories: &BTreeMap<StoryRef, Story>) -> bool {
    let mut once = HashSet::new();
    stories.values().any(|s| repeats(s, &mut once))
}

fn repeats<'a>(story: &'a Story, once: &mut HashSet<&'a str>) -> bool {
    story.ids.iter().any(|i| {
        let Ids::Table(sh) = i else { return false };
        !once.insert(sh.id.as_str()) || sh.rows.iter().any(|r| r.cells.iter().any(|c| repeats(&c.story, once)))
    })
}

fn walk<'a>(story: &'a mut Story, blocks: &'a mut Blocks, hops: &[(usize, usize, usize)]) -> Option<(&'a mut Story, &'a mut Blocks)> {
    let Some((&(b, r, c), rest)) = hops.split_first() else { return Some((story, blocks)) };
    let Ids::Table(sh) = story.ids.get_mut(b)? else { return None };
    let cell = sh.rows.get_mut(r)?.cells.get_mut(c)?;
    let Block::Table(t) = Arc::make_mut(blocks.get_mut(b)?) else { return None };
    let cell_blocks = &mut t.rows.get_mut(r)?.cells.get_mut(c)?.blocks;
    walk(&mut cell.story, cell_blocks, rest)
}

pub(crate) fn descend_hops<'a>(
    stories: &'a mut BTreeMap<StoryRef, Story>,
    doc: &'a mut Document,
    top: StoryRef,
    hops: &[(usize, usize, usize)],
) -> Option<(&'a mut Story, &'a mut Blocks)> {
    let story = stories.get_mut(&top)?;
    let blocks = match top {
        StoryRef::Body => &mut doc.body,
        StoryRef::Part(id) => &mut doc.parts.get_mut(&id)?.blocks,
    };
    walk(story, blocks, hops)
}

pub(crate) fn descend<'a>(
    stories: &'a mut BTreeMap<StoryRef, Story>,
    doc: &'a mut Document,
    path: &TablePath,
) -> Option<(&'a mut Story, &'a mut Blocks)> {
    descend_hops(stories, doc, path.story, &path.hops)
}

/// Whether the ids a table's shape holds are the room's rows and columns now. Returns what differs.
pub(crate) fn check_shape(d: &LoroDoc, sh: &TableShape) -> Result<(), String> {
    let rows = dedupe(list_ids(&d.get_movable_list(rows_root(&sh.id).as_str())));
    let have: Vec<&String> = sh.rows.iter().map(|r| &r.id).collect();
    if rows.iter().take(if sh.cut { have.len() } else { rows.len() }).collect::<Vec<_>>() != have {
        return Err(format!("table {} holds rows {have:?}, the room {rows:?}", sh.id));
    }
    let mut cols = dedupe(list_ids(&d.get_movable_list(cols_root(&sh.id).as_str())));
    if sh.cut {
        cols.truncate(sh.cols.len());
    }
    if cols != sh.cols {
        return Err(format!("table {} holds columns {:?}, the room {cols:?}", sh.id, sh.cols));
    }
    for row in &sh.rows {
        for cell in &row.cells {
            let len = d.get_text(cell.story.root.as_str()).len_unicode();
            if cell.story.len() != len {
                return Err(format!("cell {} spans {} scalars, its text {len}", cell.story.root, cell.story.len()));
            }
        }
    }
    Ok(())
}

pub(crate) fn check_story(d: &LoroDoc, story: &Story) -> Result<(), String> {
    for i in &story.ids {
        if let Ids::Table(sh) = i {
            if !sh.rows.is_empty() || !sh.cols.is_empty() {
                check_shape(d, sh)?;
            }
            for row in &sh.rows {
                for cell in &row.cells {
                    check_story(d, &cell.story)?;
                }
            }
        }
    }
    Ok(())
}
