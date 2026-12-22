//! Tracked changes. The model names a revision by its place in `Document::revisions`, which two
//! people adding one each would both call the same. The room names each by a number from its
//! maker's lane (as ids of comments and notes are), keeps the revisions in a map by that number,
//! and the model lists them in the order of their numbers. This module turns the model's
//! references (`ins`, `del` and `rev` anywhere in the document) into the room's and back.

use wordcraft_doc::rev_refs::rewrite_doc_revisions;
use wordcraft_doc::{Document, ID_LANES, IdLane, Revision};

use crate::table::align;

pub(crate) fn lane_of(peer: u64) -> u32 {
    IdLane::of_peer(peer).0.unwrap_or(0)
}

/// The smallest number above `after` in `lane`.
fn next_in_lane(after: Option<u32>, lane: u32) -> u32 {
    match after {
        None => lane,
        Some(a) => {
            let base = a - a % ID_LANES + lane;
            if base > a { base } else { base + ID_LANES }
        }
    }
}

/// `doc` with each reference to revision `i` made one to `nums[i]`; references to no revision go.
pub(crate) fn to_room(doc: &Document, nums: &[u32]) -> Document {
    let mut d = doc.clone();
    let remap: Vec<Option<u32>> = nums.iter().map(|&n| Some(n)).collect();
    rewrite_doc_revisions(&mut d, &remap);
    d
}

/// `view` (references are numbers of the room) with each reference to number `nums[i]` made one to
/// revision `i`; references to a number no revision has go.
pub(crate) fn to_model(view: &Document, nums: &[u32]) -> Document {
    let mut d = view.clone();
    let mut remap: Vec<Option<u32>> = vec![None; nums.iter().max().map_or(0, |m| *m as usize + 1)];
    for (i, &n) in nums.iter().enumerate() {
        remap[n as usize] = Some(i as u32);
    }
    rewrite_doc_revisions(&mut d, &remap);
    d
}

/// Where each revision of the list numbered `before` is in the list numbered `after`.
pub(crate) fn shift(before: &[u32], after: &[u32]) -> Vec<Option<u32>> {
    before.iter().map(|b| after.iter().position(|a| a == b).map(|i| i as u32)).collect()
}

pub(crate) struct Plan {
    pub nums: Vec<u32>,
    /// The revisions (by place in the new list) whose entries are to be written.
    pub put: Vec<usize>,
    /// The numbers whose entries are to be deleted.
    pub gone: Vec<u32>,
}

/// Matches the revisions of `new` to those of `old` (numbered `old_nums`), giving the same number
/// to the same revision and a new number of the maker's `lane`, above every number there is, to
/// the others. Numbers rise along the list, as the room orders the model.
pub(crate) fn plan(old: &[Revision], old_nums: &[u32], new: &[Revision], lane: u32, highest: Option<u32>) -> Plan {
    let o: Vec<&Revision> = old.iter().collect();
    let n: Vec<&Revision> = new.iter().collect();
    let (pairs, _) = align(&o, &n, |a, b| a == b, true);
    let mut top = highest.into_iter().chain(old_nums.iter().copied()).max();
    let mut prev: Option<u32> = None;
    let mut nums = Vec::with_capacity(new.len());
    let mut put = Vec::new();
    for (j, p) in pairs.iter().enumerate() {
        match p.map(|o| (o, old_nums[o])).filter(|(_, num)| prev.is_none_or(|x| *num > x)) {
            Some((o, num)) => {
                if old[o] != new[j] {
                    put.push(j);
                }
                nums.push(num);
                prev = Some(num);
            }
            None => {
                let num = next_in_lane(top, lane);
                top = Some(num);
                nums.push(num);
                prev = Some(num);
                put.push(j);
            }
        }
    }
    let gone = old_nums.iter().copied().filter(|n| !nums.contains(n)).collect();
    Plan { nums, put, gone }
}
