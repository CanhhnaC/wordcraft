//! One story's text in the room: writing what changed in its blocks, and reading back the blocks
//! that changes from elsewhere touched.
//!
//! A [`Story`] keeps how many scalars each of its blocks takes in the text as it was at the last
//! sync, so a block's place in the text is a sum, and a change at a place names its blocks.

use std::sync::Arc;

use loro::cursor::PosType;
use std::collections::{BTreeSet, HashMap, HashSet};

use loro::{LoroDoc, LoroMap, LoroText, LoroValue, TextDelta};
use wordcraft_doc::{Block, Blocks, Pos, Table};

use crate::Error;
use crate::changes::Changes;
use crate::diff::{Op, diff_at};
use crate::entries::{self, Known};
use crate::flat::{self, Attrs, Ids, Lookup, Tok};
use crate::schema::{K_OBJECT, K_TABLE};
use crate::table::{self, TableShape};

/// Tells `look` which cell texts the tables in `old` held that no table in `now` holds.
fn note_gone(old: &[Ids], now: &[Ids], look: &dyn Lookup) {
    if !old.iter().any(|i| matches!(i, Ids::Table(_))) {
        return;
    }
    let mut kept = Vec::new();
    collect(now, &mut kept);
    let kept: HashSet<String> = kept.into_iter().collect();
    let mut was = Vec::new();
    collect(old, &mut was);
    was.retain(|r| !kept.contains(r));
    if !was.is_empty() {
        look.gone(was);
    }
}

fn collect(ids: &[Ids], out: &mut Vec<String>) {
    for i in ids {
        if let Ids::Table(sh) = i {
            for row in &sh.rows {
                for cell in &row.cells {
                    out.push(cell.story.root.clone());
                    cell.story.collect_roots(out);
                }
            }
        }
    }
}

pub(crate) struct Story {
    pub root: String,
    /// Scalars per block, as in the text at the last sync.
    pub spans: Vec<u32>,
    pub ids: Vec<Ids>,
}

/// What writing needs besides the text: the maps tables and inline objects live in, and how to
/// name new ones.
pub(crate) struct Writer<'a> {
    pub doc: &'a LoroDoc,
    pub objects: &'a LoroMap,
    pub known: &'a mut Known,
    pub peer: u64,
    pub next_id: &'a mut u64,
    /// Roots of cells this copy wrote text to.
    pub typed: &'a mut BTreeSet<String>,
    /// Set when the model may no longer be what reading the room gives.
    pub stale: &'a mut bool,
    pub depth: usize,
}

impl Writer<'_> {
    pub(crate) fn fresh_id(&mut self) -> String {
        *self.next_id += 1;
        format!("{:x}.{}", self.peer, self.next_id)
    }
}

fn same(a: &Arc<Block>, b: &Arc<Block>) -> bool {
    Arc::ptr_eq(a, b) || a == b
}

/// Where `p` is among the tokens of `region` (blocks from `first` on, `lens` tokens each).
fn token_at(lens: &[u32], region: &[Arc<Block>], first: usize, p: &Pos) -> Option<usize> {
    let block = (*p.path.0.first()? as usize).checked_sub(first).filter(|b| p.path.0.len() == 1 && *b < region.len())?;
    let Block::Para(para) = &*region[block] else { return None };
    let before: usize = lens[..block].iter().map(|&l| l as usize).sum();
    Some(before + para.text[..para.clamp(p.off)].chars().count())
}

fn slice(text: &LoroText, start: usize, end: usize) -> Result<Vec<TextDelta>, Error> {
    if start >= end {
        return Ok(Vec::new());
    }
    text.slice_delta(start, end, PosType::Unicode).map_err(Error::loro)
}

impl Story {
    pub(crate) fn new(root: String) -> Story {
        Story { root, spans: vec![0], ids: vec![Ids::None] }
    }

    fn start_of(&self, block: usize) -> usize {
        self.spans.iter().take(block).map(|&s| s as usize).sum()
    }

    pub(crate) fn len(&self) -> usize {
        self.spans.iter().map(|&s| s as usize).sum()
    }

    /// The block holding scalar `at`: the last block when `at` is past the end.
    pub(crate) fn block_at(&self, at: usize) -> (usize, usize) {
        let mut start = 0usize;
        for (i, &s) in self.spans.iter().enumerate() {
            let end = start + s as usize;
            if at < end {
                return (i, start);
            }
            if i + 1 == self.spans.len() {
                return (i, start);
            }
            start = end;
        }
        (0, 0)
    }

    pub(crate) fn block_start(&self, block: usize) -> usize {
        self.start_of(block)
    }

    /// Writes the change from `old` (the blocks as at the last sync) to `new`. Returns whether
    /// anything was written.
    pub(crate) fn write(
        &mut self,
        text: &LoroText,
        old: &[Arc<Block>],
        new: &[Arc<Block>],
        caret: Option<&Pos>,
        w: &mut Writer<'_>,
    ) -> Result<bool, Error> {
        if self.spans.len() != old.len() || self.len() != text.len_unicode() {
            return self.rewrite(text, new, w);
        }
        let shortest = old.len().min(new.len());
        let mut prefix = 0;
        while prefix < shortest && self.spans[prefix] > 0 && same(&old[prefix], &new[prefix]) {
            prefix += 1;
        }
        let mut suffix = 0;
        while suffix < shortest - prefix && self.spans[old.len() - 1 - suffix] > 0 && same(&old[old.len() - 1 - suffix], &new[new.len() - 1 - suffix])
        {
            suffix += 1;
        }
        if prefix == old.len() && prefix == new.len() {
            return Ok(false);
        }
        while prefix > 0 && matches!(&*old[prefix - 1], Block::Para(_)) {
            let end = self.start_of(prefix);
            if flat::tokens(&slice(text, end - 1, end)?).0.first() == Some(&Tok::Break) {
                break;
            }
            prefix -= 1;
        }
        let start = self.start_of(prefix);
        let old_end = start + self.spans[prefix..old.len() - suffix].iter().map(|&s| s as usize).sum::<usize>();
        let (old_toks, old_ids) = flat::tokens(&slice(text, start, old_end)?);
        let unshown: HashMap<*const Block, String> = old[prefix..old.len() - suffix]
            .iter()
            .zip(&self.ids[prefix..old.len() - suffix])
            .filter_map(|(block, ids)| match (&**block, ids) {
                (Block::Para(_), Ids::Table(sh)) => Some((Arc::as_ptr(block), sh.id.clone())),
                _ => None,
            })
            .collect();
        let flat = flat::flatten(&new[prefix..new.len() - suffix], &unshown);
        let region = &new[prefix..new.len() - suffix];
        let script = diff_at(&old_toks, &flat.toks, caret.and_then(|p| token_at(&flat.lens, region, prefix, p)));
        let mut old_tables: HashMap<String, (&Table, TableShape)> = HashMap::new();
        for (b, block) in old.iter().enumerate().take(old.len() - suffix).skip(prefix) {
            if let Block::Table(t) = &**block
                && let Ids::Table(sh) = std::mem::take(&mut self.ids[b])
            {
                old_tables.insert(sh.id.clone(), (t, *sh));
            }
        }

        let mut ids: Vec<Option<String>> = vec![None; flat.toks.len()];
        let (mut i, mut j, mut at) = (0usize, 0usize, start);
        for op in script {
            match op {
                Op::Keep(n) => {
                    ids[j..j + n].clone_from_slice(&old_ids[i..i + n]);
                    i += n;
                    j += n;
                    at += n;
                }
                Op::Delete(n) => {
                    text.delete(at, n).map_err(Error::loro)?;
                    i += n;
                }
                Op::Insert(n) => {
                    let s: String = flat.toks[j..j + n].iter().map(|t| t.ch()).collect();
                    text.insert(at, &s).map_err(Error::loro)?;
                    j += n;
                    at += n;
                }
            }
        }
        for (k, id) in &flat.unshown {
            ids[*k].get_or_insert_with(|| id.clone());
        }
        for (id, tok) in ids.iter_mut().zip(&flat.toks) {
            if matches!(tok, Tok::Table | Tok::Obj) && id.is_none() {
                *id = Some(w.fresh_id());
            }
        }

        let mut desired: Vec<Arc<Attrs>> = flat.attrs.clone();
        let mut shapes: HashMap<String, TableShape> = HashMap::new();
        for &(k, table) in &flat.tables {
            let Some(id) = ids[k].clone() else { continue };
            let here = caret.filter(|p| {
                p.path.0.first().is_some_and(|&b| new.get(b as usize).is_some_and(|x| matches!(&**x, Block::Table(t) if std::ptr::eq(t, table))))
            });
            let shape = match old_tables.remove(&id) {
                Some((old_table, shape)) if table::same_table(old_table, table) => shape,
                Some(old) => table::write(w, &id, Some(old), table, here)?,
                None => table::write(w, &id, None, table, here)?,
            };
            desired[k] = Arc::new(vec![(K_TABLE.to_string(), LoroValue::from(id.as_str()))]);
            shapes.insert(id, shape);
        }
        for &(k, _) in &flat.unshown {
            let Some(id) = &ids[k] else { continue };
            desired[k] = Arc::new(vec![(K_TABLE.to_string(), LoroValue::from(id.as_str()))]);
        }
        for &(k, object) in &flat.objects {
            let Some(id) = &ids[k] else { continue };
            put_entry(w, id, object)?;
            let mut a = Attrs::clone(&desired[k]);
            a.push((K_OBJECT.to_string(), LoroValue::from(id.as_str())));
            a.sort_by(|x, y| x.0.cmp(&y.0));
            desired[k] = Arc::new(a);
        }
        fix_marks(text, start, &desired)?;

        let mut block_ids = Vec::with_capacity(flat.lens.len());
        let mut k = 0usize;
        for (b, &len) in flat.lens.iter().enumerate() {
            let toks = k..k + len as usize;
            k += len as usize;
            block_ids.push(match &*new[prefix + b] {
                Block::Table(_) => {
                    ids.get(toks.start).cloned().flatten().and_then(|id| shapes.remove(&id)).map(|s| Ids::Table(Box::new(s))).unwrap_or_default()
                }
                Block::Para(_) if flat.unshown.iter().any(|u| u.0 == toks.start) => {
                    ids[toks.start].as_deref().map(|id| Ids::Table(Box::new(TableShape::unshown(id)))).unwrap_or_default()
                }
                Block::Para(_) => {
                    let o: Vec<String> = toks.filter(|&t| flat.toks[t] == Tok::Obj).filter_map(|t| ids[t].clone()).collect();
                    if o.is_empty() { Ids::None } else { Ids::Objects(o) }
                }
            });
        }
        self.spans.splice(prefix..old.len() - suffix, flat.lens.iter().copied());
        self.ids.splice(prefix..old.len() - suffix, block_ids);
        Ok(true)
    }

    /// Replaces the whole text with `blocks`.
    fn rewrite(&mut self, text: &LoroText, blocks: &[Arc<Block>], w: &mut Writer<'_>) -> Result<bool, Error> {
        let len = text.len_unicode();
        if len > 0 {
            text.delete(0, len).map_err(Error::loro)?;
        }
        self.spans = Vec::new();
        self.ids = Vec::new();
        let empty: Vec<Arc<Block>> = Vec::new();
        self.write(text, &empty, blocks, None, w)
    }

    /// Reads the whole story.
    pub(crate) fn read_all(&mut self, text: &LoroText, look: &dyn Lookup) -> Blocks {
        let parsed = flat::parse(&text.to_delta(), look, true);
        self.spans = parsed.lens;
        let old = std::mem::replace(&mut self.ids, parsed.ids);
        note_gone(&old, &self.ids, look);
        parsed.blocks
    }

    /// Rebuilds the blocks that `changes` (made to the text since the last sync) touched.
    pub(crate) fn read_changes(&mut self, text: &LoroText, blocks: &mut Blocks, changes: &Changes, look: &dyn Lookup) -> Result<(), Error> {
        if self.spans.len() != blocks.len() || self.spans.is_empty() {
            *blocks = self.read_all(text, look);
            return Ok(());
        }
        let n = self.spans.len();
        let mut starts = Vec::with_capacity(n + 1);
        let mut at = 0usize;
        starts.push(0);
        for &s in &self.spans {
            at += s as usize;
            starts.push(at);
        }
        let total = at;
        let block_of = |p: usize| -> usize {
            match starts.binary_search(&p) {
                Ok(mut i) => {
                    while i + 1 < starts.len() && starts[i + 1] == p {
                        i += 1;
                    }
                    i.min(n - 1)
                }
                Err(i) => (i - 1).min(n - 1),
            }
        };
        let mut regions: Vec<(usize, usize, isize)> = Vec::new();
        for (a, b, new_len) in changes.stretches() {
            if a > total {
                *blocks = self.read_all(text, look);
                return Ok(());
            }
            let first = if a == 0 { 0 } else { block_of(a - 1) };
            let last = if b >= total { n } else { block_of(b) + 1 };
            let grow = new_len as isize - (b.min(total) - a) as isize;
            match regions.last_mut() {
                Some(r) if first < r.1 => {
                    r.1 = r.1.max(last);
                    r.2 += grow;
                }
                _ => regions.push((first, last, grow)),
            }
        }
        let mut shift = 0isize;
        let mut placed: Vec<(usize, usize, usize, usize)> = Vec::with_capacity(regions.len());
        for &(first, last, grow) in &regions {
            let from = (starts[first] as isize + shift) as usize;
            let len = (starts[last] - starts[first]) as isize + grow;
            placed.push((first, last, from, len.max(0) as usize));
            shift += grow;
        }
        let text_len = text.len_unicode();
        let mut old = Vec::new();
        for &(first, last, from, len) in placed.iter().rev() {
            let to = if last == n { text_len } else { (from + len).min(text_len) };
            let parsed = flat::parse(&slice(text, from, to)?, look, from == 0 && to == text_len);
            let mut fresh = parsed.blocks;
            for (k, b) in fresh.iter_mut().enumerate() {
                if let Some(old) = blocks.get(first + k).filter(|_| first + k < last)
                    && **old == **b
                {
                    *b = old.clone();
                }
            }
            blocks.splice(first..last, fresh);
            self.spans.splice(first..last, parsed.lens);
            old.extend(self.ids.splice(first..last, parsed.ids));
        }
        note_gone(&old, &self.ids, look);
        Ok(())
    }

    /// The roots of every cell under this story's tables.
    pub(crate) fn collect_roots(&self, out: &mut Vec<String>) {
        for i in &self.ids {
            if let Ids::Table(sh) = i {
                for row in &sh.rows {
                    for cell in &row.cells {
                        out.push(cell.story.root.clone());
                        cell.story.collect_roots(out);
                    }
                }
            }
        }
    }

    /// Whether a block of this story, or of a cell in it, holds one of `ids`.
    fn holds_deep(&self, ids: &[String]) -> bool {
        self.ids.iter().any(|i| match i {
            Ids::Table(sh) => sh.rows.iter().any(|r| r.cells.iter().any(|c| c.story.holds_deep(ids))),
            other => ids.iter().any(|id| other.holds(id)),
        })
    }

    /// Rebuilds the blocks holding one of `ids` (inline objects whose entries changed), in cells too.
    pub(crate) fn read_ids(&mut self, d: &LoroDoc, blocks: &mut Blocks, ids: &[String], look: &dyn Lookup) -> Result<bool, Error> {
        let text = d.get_text(self.root.as_str());
        let mut changed = false;
        let mut start = 0usize;
        for b in 0..self.spans.len() {
            let len = self.spans[b] as usize;
            match &mut self.ids[b] {
                Ids::Table(sh) => {
                    if sh.rows.iter().any(|r| r.cells.iter().any(|c| c.story.holds_deep(ids)))
                        && let Some(Block::Table(t)) = blocks.get_mut(b).map(Arc::make_mut)
                    {
                        for (r, row) in sh.rows.iter_mut().enumerate() {
                            for (c, cell) in row.cells.iter_mut().enumerate() {
                                if let Some(slot) = t.rows.get_mut(r).and_then(|x| x.cells.get_mut(c)) {
                                    changed |= cell.story.read_ids(d, &mut slot.blocks, ids, look)?;
                                }
                            }
                        }
                    }
                }
                held if ids.iter().any(|id| held.holds(id)) => {
                    let whole = start == 0 && b + 1 == self.spans.len();
                    let parsed = flat::parse(&slice(&text, start, start + len)?, look, whole);
                    if parsed.blocks.len() == 1
                        && let (Some(fresh), Some(slot)) = (parsed.blocks.into_iter().next(), blocks.get_mut(b))
                        && **slot != *fresh
                    {
                        *slot = fresh;
                        changed = true;
                    }
                }
                _ => {}
            }
            start += len;
        }
        Ok(changed)
    }
}

fn put_entry<T: serde::Serialize>(w: &mut Writer<'_>, id: &str, value: &T) -> Result<(), Error> {
    let Ok(json) = serde_json::to_string(value) else { return Ok(()) };
    let map = w.objects;
    let held = map.get(id).as_ref().and_then(entries::read);
    if held.is_some_and(|e| e.json == json) {
        return Ok(());
    }
    w.known.put(crate::schema::OBJECTS, map, id, &json, None)
}

fn live(v: &LoroValue) -> bool {
    !matches!(v, LoroValue::Null)
}

/// Marks and unmarks the text from `start` so each token carries exactly the marks `desired`
/// gives it. Ranges that need the same change are joined, so a long run is one op.
fn fix_marks(text: &LoroText, start: usize, desired: &[Arc<Attrs>]) -> Result<(), Error> {
    if desired.is_empty() {
        return Ok(());
    }
    let actual = slice(text, start, start + desired.len())?;
    struct Range {
        key: String,
        value: Option<LoroValue>,
        from: usize,
        to: usize,
    }
    let mut ranges: Vec<Range> = Vec::new();
    let mut open: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut k = 0usize;
    for seg in &actual {
        let TextDelta::Insert { insert, attributes } = seg else { continue };
        let seg_len = insert.chars().count();
        let seg_end = (k + seg_len).min(desired.len());
        while k < seg_end {
            let want = &desired[k];
            let mut e = k + 1;
            while e < seg_end && Arc::ptr_eq(&desired[e], want) {
                e += 1;
            }
            let mut changes: Vec<(&str, Option<&LoroValue>)> = Vec::new();
            for (key, v) in want.iter() {
                let have = attributes.as_ref().and_then(|a| a.get(key)).filter(|v| live(v));
                if have != Some(v) {
                    changes.push((key, Some(v)));
                }
            }
            if let Some(a) = attributes {
                for (key, v) in a {
                    if live(v) && !want.iter().any(|(w, _)| w == key) {
                        changes.push((key, None));
                    }
                }
            }
            for (key, value) in changes {
                match open.get(key).and_then(|&i| ranges.get_mut(i)) {
                    Some(r) if r.to == k && r.value.as_ref() == value => r.to = e,
                    _ => {
                        open.insert(key.to_string(), ranges.len());
                        ranges.push(Range { key: key.to_string(), value: value.cloned(), from: k, to: e });
                    }
                }
            }
            k = e;
        }
    }
    for r in ranges {
        let span = start + r.from..start + r.to;
        match r.value {
            Some(v) => text.mark(span, &r.key, v).map_err(Error::loro)?,
            None => text.unmark(span, &r.key).map_err(Error::loro)?,
        }
    }
    Ok(())
}
