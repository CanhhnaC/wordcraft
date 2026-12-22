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

/// Most columns and rows one table is read with.
const MAX_COLS: usize = 256;
const MAX_ROWS: usize = 32_767;
const MAX_CELLS: usize = 30_000;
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

/// The table a root container belongs to, by its name.
pub(crate) fn table_of_root(name: &str) -> Option<&str> {
    let rest = name.strip_prefix("tbl:").or_else(|| name.strip_prefix("rows:")).or_else(|| name.strip_prefix("cols:"));
    if let Some(t) = rest {
        return Some(t);
    }
    name.strip_prefix("cell:")?.split(':').next()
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
    /// Some cell holds a table.
    pub nested: bool,
}

pub(crate) fn nested(rows: &[RowShape]) -> bool {
    rows.iter().any(|r| r.cells.iter().any(|c| c.story.ids.iter().any(|i| matches!(i, Ids::Table(_)))))
}

impl TableShape {
    pub(crate) fn roots(&self, out: &mut Vec<String>) {
        for row in &self.rows {
            for cell in &row.cells {
                out.push(cell.story.root.clone());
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
    ids.into_iter().filter(|s| !s.is_empty() && seen.insert(s.clone())).collect()
}

/// Makes the list hold `new`, deleting, inserting and moving as little as it can.
fn reconcile(l: &LoroMovableList, new: &[String]) -> Result<(), Error> {
    let mut cur = list_ids(l);
    let want: HashSet<&String> = new.iter().collect();
    for i in (0..cur.len()).rev() {
        let keep = want.contains(&cur[i]);
        let first_of_all = !cur[..i].contains(&cur[i]);
        if !keep || !first_of_all {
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
        None => (None, TableShape { id: id.to_string(), cols: Vec::new(), rows: Vec::new(), nested: false }),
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
    reconcile(&cols_l, &new_cols)?;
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
    reconcile(&rows_l, &new_row_ids)?;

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
    let nested = nested(&shape_rows);
    Ok(TableShape { id: id.to_string(), cols: new_cols, rows: shape_rows, nested })
}

/// The table `id` as the room holds it now, with the ids its blocks are matched to, or `None`
/// when the room holds nothing for it.
pub(crate) fn read(d: &LoroDoc, look: &dyn Lookup, id: &str) -> Option<(Table, TableShape)> {
    let map = d.get_map(tbl_root(id).as_str());
    let held = entries::all(&map);
    let mut row_ids = dedupe(list_ids(&d.get_movable_list(rows_root(id).as_str())));
    let mut cols = dedupe(list_ids(&d.get_movable_list(cols_root(id).as_str())));
    if held.is_empty() && row_ids.is_empty() && cols.is_empty() {
        return None;
    }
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
    for rid in &row_ids {
        let (row_props, row_controls) = from_fields::<RowProps>(owners.get(format!("r:{rid}").as_str()));
        let mut found: Vec<(usize, &str, CellProps, ControlWrap, bool, bool)> = Vec::new();
        for (c, fields) in by_row.get(rid.as_str()).map(Vec::as_slice).unwrap_or(&[]) {
            let (Some(&start), Some(end)) = (col_idx.get(c), fields.get(END).and_then(Value::as_str)) else { continue };
            let (mut cp, cc) = from_fields::<CellProps>(Some(fields));
            let mut changed = false;
            if let Some(&e) = col_idx.get(end)
                && e >= start
                && e - start < 63
                && e - start + 1 != cp.span.clamp(1, 63) as usize
            {
                cp.span = (e - start + 1) as u32;
                changed = true;
            }
            let bare = fields.get(BARE).and_then(Value::as_bool).unwrap_or(false);
            found.push((start, c, cp, cc, changed, bare));
        }
        found.sort_by_key(|f| f.0);
        found.dedup_by_key(|f| f.0);
        let mut cells: Vec<Cell> = Vec::with_capacity(found.len());
        let mut shapes: Vec<CellShape> = Vec::with_capacity(found.len());
        let mut starts_of: Vec<usize> = Vec::new();
        let mut at = (row_props.grid_before as usize).min(63);
        let push =
            |cells: &mut Vec<Cell>, shapes: &mut Vec<CellShape>, col: &str, props: CellProps, controls: ControlWrap, dirty: bool, bare: bool| {
                let root = cell_root(id, rid, col);
                let mut story = Story::new(root.clone());
                let mut blocks = story.read_all(&d.get_text(root.as_str()), look);
                if bare && blocks.iter().all(|b| matches!(&**b, Block::Para(p) if p.text.is_empty())) {
                    blocks.clear();
                }
                cells.push(Cell { props, blocks, controls });
                shapes.push(CellShape { col: col.to_string(), story, dirty });
            };
        for (start, c, cp, cc, changed, bare) in found {
            if start < at
                && let (Some(prev), Some(&ps)) = (cells.last_mut(), starts_of.last())
            {
                prev.props.span = (start - ps).max(1) as u32;
                if let Some(s) = shapes.last_mut() {
                    s.dirty = true;
                }
            }
            while at < start {
                let col = &cols[at];
                push(&mut cells, &mut shapes, col, CellProps { span: 1, ..CellProps::default() }, ControlWrap::default(), true, false);
                starts_of.push(at);
                at += 1;
            }
            let span = cp.span.clamp(1, 63) as usize;
            push(&mut cells, &mut shapes, c, cp, cc, changed, bare);
            starts_of.push(start);
            at = start + span;
        }
        rows.push(Row { props: row_props, cells, controls: row_controls });
        shape_rows.push(RowShape { id: rid.clone(), cells: shapes });
    }
    let nested = nested(&shape_rows);
    Some((Table { props, grid, rows, controls }, TableShape { id: id.to_string(), cols, rows: shape_rows, nested }))
}

/// The tables the room holds, with how many of their rows' cells hold text: only ids with
/// containers named by a table's roots count.
pub(crate) fn roots_of(d: &LoroDoc, id: &str) -> Vec<String> {
    let map = d.get_map(tbl_root(id).as_str());
    let mut out = BTreeSet::new();
    for k in entries::all(&map).keys() {
        if let Some(owner) = k.split('|').next()
            && let Some(rest) = owner.strip_prefix("c:")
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

fn find(story: &Story, id: &str, hops: &mut Vec<(usize, usize, usize)>) -> Option<usize> {
    for (b, ids) in story.ids.iter().enumerate() {
        if let Ids::Table(sh) = ids
            && sh.id == id
        {
            return Some(b);
        }
    }
    for (b, ids) in story.ids.iter().enumerate() {
        if let Ids::Table(sh) = ids
            && sh.nested
        {
            for (r, row) in sh.rows.iter().enumerate() {
                for (c, cell) in row.cells.iter().enumerate() {
                    hops.push((b, r, c));
                    if let Some(x) = find(&cell.story, id, hops) {
                        return Some(x);
                    }
                    hops.pop();
                }
            }
        }
    }
    None
}

pub(crate) fn find_in(stories: &BTreeMap<StoryRef, Story>, id: &str) -> Option<TablePath> {
    for (key, story) in stories {
        let mut hops = Vec::new();
        if let Some(block) = find(story, id, &mut hops) {
            return Some(TablePath { story: *key, hops, block });
        }
    }
    None
}

/// The hops from the top story down to the cell of `root` in the table at `path`.
pub(crate) fn cell_hops(stories: &BTreeMap<StoryRef, Story>, path: &TablePath, root: &str) -> Option<Vec<(usize, usize, usize)>> {
    let mut story = stories.get(&path.story)?;
    for &(b, r, c) in &path.hops {
        let Ids::Table(sh) = story.ids.get(b)? else { return None };
        story = &sh.rows.get(r)?.cells.get(c)?.story;
    }
    let Ids::Table(sh) = story.ids.get(path.block)? else { return None };
    for (r, row) in sh.rows.iter().enumerate() {
        for (c, cell) in row.cells.iter().enumerate() {
            if cell.story.root == root {
                let mut hops = path.hops.clone();
                hops.push((path.block, r, c));
                return Some(hops);
            }
        }
    }
    None
}

/// Keeps one placeholder for each table: when two people undo the removal of a table at once each
/// brings its placeholder back, and the later one is shown as an empty paragraph, the same on every
/// copy.
pub(crate) fn dedupe_tables(stories: &mut BTreeMap<StoryRef, Story>, doc: &mut Document) -> Vec<String> {
    let mut once: HashSet<&str> = HashSet::new();
    if !stories.values().any(|s| repeats(s, &mut once, 0)) {
        return Vec::new();
    }
    let mut seen: HashSet<String> = HashSet::new();
    let mut repeated: Vec<String> = Vec::new();
    for (key, story) in stories.iter_mut() {
        let blocks = match key {
            StoryRef::Body => &mut doc.body,
            StoryRef::Part(id) => match doc.parts.get_mut(id) {
                Some(p) => &mut p.blocks,
                None => continue,
            },
        };
        dedupe_story(story, blocks, &mut seen, &mut repeated, 0);
    }
    repeated
}

fn repeats<'a>(story: &'a Story, once: &mut HashSet<&'a str>, depth: usize) -> bool {
    if depth > MAX_DEPTH {
        return false;
    }
    for i in &story.ids {
        let Ids::Table(sh) = i else { continue };
        if !sh.id.is_empty() && !once.insert(sh.id.as_str()) {
            return true;
        }
        if sh.rows.iter().any(|r| r.cells.iter().any(|c| repeats(&c.story, once, depth + 1))) {
            return true;
        }
    }
    false
}

fn dedupe_story(story: &mut Story, blocks: &mut Blocks, seen: &mut HashSet<String>, repeated: &mut Vec<String>, depth: usize) {
    if depth > MAX_DEPTH {
        return;
    }
    for b in 0..story.ids.len().min(blocks.len()) {
        let Ids::Table(sh) = &mut story.ids[b] else { continue };
        if sh.id.is_empty() {
            continue;
        }
        if !seen.insert(sh.id.clone()) {
            repeated.push(sh.id.clone());
            story.ids[b] = Ids::Table(Box::new(TableShape { id: String::new(), cols: Vec::new(), rows: Vec::new(), nested: false }));
            blocks[b] = Arc::new(Block::Para(Paragraph::new()));
            continue;
        }
        if let Block::Table(t) = Arc::make_mut(&mut blocks[b]) {
            for (r, row) in sh.rows.iter_mut().enumerate() {
                for (c, cell) in row.cells.iter_mut().enumerate() {
                    if let Some(slot) = t.rows.get_mut(r).and_then(|x| x.cells.get_mut(c)) {
                        dedupe_story(&mut cell.story, &mut slot.blocks, seen, repeated, depth + 1);
                    }
                }
            }
        }
    }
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
    if rows.iter().collect::<Vec<_>>() != have {
        return Err(format!("table {} holds rows {have:?}, the room {rows:?}", sh.id));
    }
    let cols = dedupe(list_ids(&d.get_movable_list(cols_root(&sh.id).as_str())));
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
