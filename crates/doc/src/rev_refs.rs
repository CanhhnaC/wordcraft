//! Where a document refers to its tracked changes: every `ins`, `del` and `rev` index in the
//! text, tables, parts, styles and numbering. Callers read them to see which are used, or
//! rewrite them when the table of revisions changes its order.

use std::sync::Arc;

use crate::{Block, InlineObject, Paragraph};

/// Where a reference points after a rewrite; `None` drops the tracked change that holds it.
pub type Remap<'a> = dyn Fn(u32) -> Option<u32> + 'a;

fn remap_opt_rev(slot: &mut Option<u32>, remap: &Remap<'_>) -> bool {
    let Some(old) = *slot else { return false };
    let next = remap(old);
    if next != *slot {
        *slot = next;
        true
    } else {
        false
    }
}

fn step_prop_change<'a, T>(slot: &'a mut Option<Box<crate::props::PropChange<T>>>, remap: &Remap<'_>, changed: &mut bool) -> Option<&'a mut T> {
    let old = slot.as_ref()?.rev;
    let Some(new) = remap(old) else {
        *slot = None;
        *changed = true;
        return None;
    };
    let ch = slot.as_deref_mut()?;
    if ch.rev != new {
        ch.rev = new;
        *changed = true;
    }
    Some(&mut ch.old)
}

fn collect_char(mut c: &crate::CharProps, f: &mut impl FnMut(u32) -> bool) {
    loop {
        if let Some(i) = c.ins {
            f(i);
        }
        if let Some(i) = c.del {
            f(i);
        }
        let Some(ch) = c.fmt_change.as_deref() else { break };
        if !f(ch.rev) {
            break;
        }
        c = &ch.old;
    }
}

fn remap_char(mut c: &mut crate::CharProps, remap: &Remap<'_>) -> bool {
    let mut changed = false;
    loop {
        changed |= remap_opt_rev(&mut c.ins, remap);
        changed |= remap_opt_rev(&mut c.del, remap);
        let Some(old) = step_prop_change(&mut c.fmt_change, remap, &mut changed) else { break };
        c = old;
    }
    changed
}

fn collect_para_props(mut p: &crate::ParaProps, f: &mut impl FnMut(u32) -> bool) {
    loop {
        if let Some(nc) = p.num_change.as_deref() {
            f(nc.rev);
        }
        let Some(ch) = p.fmt_change.as_deref() else { break };
        if !f(ch.rev) {
            break;
        }
        p = &ch.old;
    }
}

fn remap_para_props(mut p: &mut crate::ParaProps, remap: &Remap<'_>) -> bool {
    let mut changed = false;
    loop {
        if let Some(old) = p.num_change.as_deref().map(|nc| nc.rev) {
            match remap(old) {
                Some(new) => {
                    if let Some(nc) = p.num_change.as_deref_mut()
                        && nc.rev != new
                    {
                        nc.rev = new;
                        changed = true;
                    }
                }
                None => {
                    p.num_change = None;
                    changed = true;
                }
            }
        }
        let Some(old) = step_prop_change(&mut p.fmt_change, remap, &mut changed) else { break };
        p = old;
    }
    changed
}

fn collect_section(mut s: &crate::SectionProps, f: &mut impl FnMut(u32) -> bool) {
    while let Some(ch) = s.fmt_change.as_deref() {
        if !f(ch.rev) {
            break;
        }
        s = &ch.old;
    }
}

fn remap_section(mut s: &mut crate::SectionProps, remap: &Remap<'_>) -> bool {
    let mut changed = false;
    while let Some(old) = step_prop_change(&mut s.fmt_change, remap, &mut changed) {
        s = old;
    }
    changed
}

fn collect_table_props(mut t: &crate::props::TableProps, f: &mut impl FnMut(u32) -> bool) {
    while let Some(ch) = t.fmt_change.as_deref() {
        if !f(ch.rev) {
            break;
        }
        t = &ch.old;
    }
}

fn remap_table_props(mut t: &mut crate::props::TableProps, remap: &Remap<'_>) -> bool {
    let mut changed = false;
    while let Some(old) = step_prop_change(&mut t.fmt_change, remap, &mut changed) {
        t = old;
    }
    changed
}

fn collect_row_props(mut r: &crate::props::RowProps, f: &mut impl FnMut(u32) -> bool) {
    loop {
        if let Some(ex) = r.exceptions.as_deref() {
            collect_table_props(ex, f);
        }
        let Some(ch) = r.fmt_change.as_deref() else { break };
        if !f(ch.rev) {
            break;
        }
        r = &ch.old;
    }
}

fn remap_row_props(mut r: &mut crate::props::RowProps, remap: &Remap<'_>) -> bool {
    let mut changed = false;
    loop {
        if let Some(ex) = r.exceptions.as_deref_mut() {
            changed |= remap_table_props(ex, remap);
        }
        let Some(old) = step_prop_change(&mut r.fmt_change, remap, &mut changed) else { break };
        r = old;
    }
    changed
}

fn collect_cell_props(mut c: &crate::props::CellProps, f: &mut impl FnMut(u32) -> bool) {
    loop {
        if let Some(m) = c.merge_change {
            f(m.rev);
        }
        let Some(ch) = c.fmt_change.as_deref() else { break };
        if !f(ch.rev) {
            break;
        }
        c = &ch.old;
    }
}

fn remap_cell_props(mut c: &mut crate::props::CellProps, remap: &Remap<'_>) -> bool {
    let mut changed = false;
    loop {
        if let Some(m) = c.merge_change {
            let next = remap(m.rev).map(|rev| crate::props::CellMergeChange { rev, ..m });
            if next != c.merge_change {
                c.merge_change = next;
                changed = true;
            }
        }
        let Some(old) = step_prop_change(&mut c.fmt_change, remap, &mut changed) else { break };
        c = old;
    }
    changed
}

fn collect_leaf_object(obj: &InlineObject, f: &mut impl FnMut(u32) -> bool) {
    match obj {
        InlineObject::Ruby { props, .. } => collect_char(props, f),
        InlineObject::ControlStart { control } => {
            if let Some(rp) = &control.run_props {
                collect_char(rp, f);
            }
        }
        _ => {}
    }
}

fn collect_object(obj: &InlineObject, f: &mut impl FnMut(u32) -> bool) {
    let InlineObject::Group { children, .. } = obj else {
        collect_leaf_object(obj, f);
        return;
    };
    let mut stack = Vec::new();
    let mut cur = children.as_slice();
    loop {
        for ch in cur {
            match &ch.obj {
                InlineObject::Group { children: inner, .. } => {
                    if !inner.is_empty() {
                        stack.push(inner.as_slice());
                    }
                }
                other => collect_leaf_object(other, f),
            }
        }
        let Some(next) = stack.pop() else { break };
        cur = next;
    }
}

fn remap_leaf_object(obj: &mut InlineObject, remap: &Remap<'_>) -> bool {
    match obj {
        InlineObject::Ruby { props, .. } => remap_char(props, remap),
        InlineObject::ControlStart { control } => control.run_props.as_mut().is_some_and(|rp| remap_char(rp, remap)),
        _ => false,
    }
}

fn remap_object(obj: &mut InlineObject, remap: &Remap<'_>) -> bool {
    let InlineObject::Group { children, .. } = obj else {
        return remap_leaf_object(obj, remap);
    };
    let mut changed = false;
    let mut stack = Vec::new();
    let mut cur = children.as_mut_slice();
    loop {
        for ch in cur {
            match &mut ch.obj {
                InlineObject::Group { children: inner, .. } => {
                    if !inner.is_empty() {
                        stack.push(inner.as_mut_slice());
                    }
                }
                other => changed |= remap_leaf_object(other, remap),
            }
        }
        let Some(next) = stack.pop() else { break };
        cur = next;
    }
    changed
}

fn collect_controls(wrap: &crate::ControlWrap, f: &mut impl FnMut(u32) -> bool) {
    for c in &wrap.open {
        if let Some(rp) = &c.run_props {
            collect_char(rp, f);
        }
    }
}

fn remap_controls(wrap: &mut crate::ControlWrap, remap: &Remap<'_>) -> bool {
    let mut changed = false;
    for c in &mut wrap.open {
        if let Some(rp) = &mut c.run_props {
            changed |= remap_char(rp, remap);
        }
    }
    changed
}

fn collect_para(p: &Paragraph, f: &mut impl FnMut(u32) -> bool) {
    collect_para_props(&p.props, f);
    for r in &p.runs {
        collect_char(&r.props, f);
    }
    collect_char(&p.mark, f);
    if let Some(sec) = p.section.as_deref() {
        collect_section(sec, f);
    }
    for obj in &p.objects {
        collect_object(obj, f);
    }
}

fn collect_table(table: &crate::table::Table, f: &mut impl FnMut(u32) -> bool) {
    let mut stack = Vec::new();
    let mut cur = table;
    loop {
        collect_table_props(&cur.props, f);
        collect_controls(&cur.controls, f);
        for row in &cur.rows {
            collect_row_props(&row.props, f);
            collect_controls(&row.controls, f);
            for cell in &row.cells {
                collect_cell_props(&cell.props, f);
                collect_controls(&cell.controls, f);
                for b in &cell.blocks {
                    match b.as_ref() {
                        crate::Block::Para(p) => collect_para(p, f),
                        crate::Block::Table(nested) => stack.push(nested),
                    }
                }
            }
        }
        let Some(next) = stack.pop() else { break };
        cur = next;
    }
}

fn collect_block(block: &crate::Block, f: &mut impl FnMut(u32) -> bool) {
    match block {
        crate::Block::Para(p) => collect_para(p, f),
        crate::Block::Table(t) => collect_table(t, f),
    }
}

fn collect_blocks(blocks: &[Arc<Block>], f: &mut impl FnMut(u32) -> bool) {
    for b in blocks {
        collect_block(b, f);
    }
}

fn block_needs_rewrite(block: &crate::Block, remap: &Remap<'_>) -> bool {
    let mut needs = false;
    collect_block(block, &mut |idx| {
        let next = remap(idx);
        if next != Some(idx) {
            needs = true;
        }
        next.is_some()
    });
    needs
}

fn remap_blocks(blocks: &mut crate::Blocks, remap: &Remap<'_>) {
    let mut stack: Vec<&mut std::sync::Arc<crate::Block>> = blocks.iter_mut().collect();
    while let Some(arc_b) = stack.pop() {
        if !block_needs_rewrite(arc_b, remap) {
            continue;
        }
        match std::sync::Arc::make_mut(arc_b) {
            crate::Block::Para(p) => {
                let mut changed = remap_para_props(&mut p.props, remap);
                for r in &mut p.runs {
                    changed |= remap_char(&mut r.props, remap);
                }
                changed |= remap_char(&mut p.mark, remap);
                if let Some(sec) = p.section.as_deref_mut() {
                    changed |= remap_section(sec, remap);
                }
                for obj in &mut p.objects {
                    changed |= remap_object(obj, remap);
                }
                if changed {
                    // A dropped reference can leave neighbouring runs alike.
                    p.normalize();
                    p.touch();
                }
            }
            crate::Block::Table(t) => {
                remap_table_props(&mut t.props, remap);
                remap_controls(&mut t.controls, remap);
                for row in &mut t.rows {
                    remap_row_props(&mut row.props, remap);
                    remap_controls(&mut row.controls, remap);
                    for cell in &mut row.cells {
                        remap_cell_props(&mut cell.props, remap);
                        remap_controls(&mut cell.controls, remap);
                        stack.extend(cell.blocks.iter_mut());
                    }
                }
            }
        }
    }
}

fn collect_styles(styles: &crate::styles::StyleSheet, f: &mut impl FnMut(u32) -> bool) {
    collect_char(&styles.default_chr, f);
    collect_para_props(&styles.default_para, f);
    for st in &styles.styles {
        collect_para_props(&st.para, f);
        collect_char(&st.chr, f);
        if let Some(ch) = st.para_change.as_deref()
            && f(ch.rev)
        {
            collect_para_props(&ch.old, f);
        }
        if let Some(ch) = st.chr_change.as_deref()
            && f(ch.rev)
        {
            collect_char(&ch.old, f);
        }
        if let Some(tbl) = &st.table {
            for c in [&tbl.header_chr, &tbl.band_chr, &tbl.first_col_chr, &tbl.total_chr, &tbl.last_col_chr, &tbl.col_band_chr] {
                collect_char(c, f);
            }
            for pf in tbl.regions.values() {
                collect_char(&pf.chr, f);
            }
        }
    }
}

fn remap_styles(styles: &mut std::sync::Arc<crate::styles::StyleSheet>, remap: &Remap<'_>) {
    let mut needs = false;
    collect_styles(styles, &mut |idx| {
        let next = remap(idx);
        if next != Some(idx) {
            needs = true;
        }
        next.is_some()
    });
    if !needs {
        return;
    }
    let styles = std::sync::Arc::make_mut(styles);
    remap_char(&mut styles.default_chr, remap);
    remap_para_props(&mut styles.default_para, remap);
    for st in &mut styles.styles {
        remap_para_props(&mut st.para, remap);
        remap_char(&mut st.chr, remap);
        let mut dummy = false;
        if let Some(old) = step_prop_change(&mut st.para_change, remap, &mut dummy) {
            remap_para_props(old, remap);
        }
        if let Some(old) = step_prop_change(&mut st.chr_change, remap, &mut dummy) {
            remap_char(old, remap);
        }
        if let Some(tbl) = &mut st.table {
            for c in
                [&mut tbl.header_chr, &mut tbl.band_chr, &mut tbl.first_col_chr, &mut tbl.total_chr, &mut tbl.last_col_chr, &mut tbl.col_band_chr]
            {
                remap_char(c, remap);
            }
            for pf in tbl.regions.values_mut() {
                remap_char(&mut pf.chr, remap);
            }
        }
    }
}

fn collect_numbering(numbering: &crate::numbering::Numbering, f: &mut impl FnMut(u32) -> bool) {
    for abs in &numbering.abstracts {
        for lvl in &abs.levels {
            collect_char(&lvl.chr, f);
        }
    }
    for num in &numbering.nums {
        for (_, lvl) in &num.level_overrides {
            collect_char(&lvl.chr, f);
        }
    }
}

fn remap_numbering(numbering: &mut std::sync::Arc<crate::numbering::Numbering>, remap: &Remap<'_>) {
    let mut needs = false;
    collect_numbering(numbering, &mut |idx| {
        let next = remap(idx);
        if next != Some(idx) {
            needs = true;
        }
        next.is_some()
    });
    if !needs {
        return;
    }
    let numbering = std::sync::Arc::make_mut(numbering);
    for abs in &mut numbering.abstracts {
        for lvl in &mut abs.levels {
            remap_char(&mut lvl.chr, remap);
        }
    }
    for num in &mut numbering.nums {
        for (_, lvl) in &mut num.level_overrides {
            remap_char(&mut lvl.chr, remap);
        }
    }
}

pub fn collect_doc_revisions(doc: &crate::Document, f: &mut impl FnMut(u32) -> bool) {
    collect_blocks(&doc.body, f);
    collect_section(&doc.last_section, f);
    for part in doc.parts.values() {
        collect_blocks(&part.blocks, f);
    }
    for sep in [&doc.footnote_separators, &doc.endnote_separators] {
        for blocks in [&sep.separator, &sep.continuation_separator, &sep.continuation_notice].into_iter().flatten() {
            collect_blocks(blocks, f);
        }
    }
    for bb in &doc.glossary {
        collect_blocks(&bb.blocks, f);
    }
    collect_styles(&doc.styles, f);
    collect_numbering(&doc.numbering, f);
}

/// [`collect_doc_revisions`], leaving out what `doc` shares with `old`: body and part blocks
/// kept at the ends, unchanged styles and numbering, and other content equal to `old`'s. For a
/// caller that knows `old` refers to no revision.
pub fn collect_new_revisions(old: &crate::Document, doc: &crate::Document, f: &mut impl FnMut(u32) -> bool) {
    fn new_blocks<'a>(old: &[Arc<Block>], new: &'a [Arc<Block>]) -> &'a [Arc<Block>] {
        let head = old.iter().zip(new).take_while(|(a, b)| Arc::ptr_eq(a, b)).count();
        let (old, new) = (old.get(head..).unwrap_or_default(), new.get(head..).unwrap_or_default());
        let tail = old.iter().rev().zip(new.iter().rev()).take_while(|(a, b)| Arc::ptr_eq(a, b)).count();
        new.get(..new.len() - tail).unwrap_or_default()
    }
    collect_blocks(new_blocks(&old.body, &doc.body), f);
    if old.last_section != doc.last_section {
        collect_section(&doc.last_section, f);
    }
    for (id, part) in &doc.parts {
        let was = old.parts.get(id).map(|p| p.blocks.as_slice()).unwrap_or_default();
        collect_blocks(new_blocks(was, &part.blocks), f);
    }
    for (was, sep) in [(&old.footnote_separators, &doc.footnote_separators), (&old.endnote_separators, &doc.endnote_separators)] {
        if was == sep {
            continue;
        }
        for blocks in [&sep.separator, &sep.continuation_separator, &sep.continuation_notice].into_iter().flatten() {
            collect_blocks(blocks, f);
        }
    }
    if old.glossary != doc.glossary {
        for bb in &doc.glossary {
            collect_blocks(&bb.blocks, f);
        }
    }
    if !Arc::ptr_eq(&old.styles, &doc.styles) {
        collect_styles(&doc.styles, f);
    }
    if !Arc::ptr_eq(&old.numbering, &doc.numbering) {
        collect_numbering(&doc.numbering, f);
    }
}

pub fn rewrite_doc_revisions(doc: &mut crate::Document, remap: &Remap<'_>) {
    remap_blocks(&mut doc.body, remap);
    remap_section(&mut doc.last_section, remap);
    for part in doc.parts.values_mut() {
        remap_blocks(&mut part.blocks, remap);
    }
    for sep in [&mut doc.footnote_separators, &mut doc.endnote_separators] {
        for blocks in [&mut sep.separator, &mut sep.continuation_separator, &mut sep.continuation_notice].into_iter().flatten() {
            remap_blocks(blocks, remap);
        }
    }
    for bb in &mut doc.glossary {
        remap_blocks(&mut bb.blocks, remap);
    }
    remap_styles(&mut doc.styles, remap);
    remap_numbering(&mut doc.numbering, remap);
}
