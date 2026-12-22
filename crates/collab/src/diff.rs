//! A shortest edit script between two token sequences (Myers), after the common suffix and then
//! the common prefix are set aside. Past [`MAX_D`] differences it gives up on alignment and
//! replaces the rest whole, which is still correct, only coarser for concurrent edits.

/// One step of an edit script, in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Op {
    Keep(usize),
    Delete(usize),
    Insert(usize),
}

const MAX_D: usize = 2_000;

/// [`diff`], with the edit that ends at new position `caret` slid there when equal neighbours let
/// it sit in several places. Without it the suffix wins, so an insert next to equal characters
/// could be aligned with them and the edit would be written over someone else's characters.
pub(crate) fn diff_at<T: PartialEq>(old: &[T], new: &[T], caret: Option<usize>) -> Vec<Op> {
    let ops = diff(old, new);
    match caret {
        Some(c) => slide(&ops, old, new, c),
        None => ops,
    }
}

/// Keep, then what was deleted and what was inserted before the next Keep.
type Group = (usize, usize, usize);

fn slide<T: PartialEq>(ops: &[Op], old: &[T], new: &[T], caret: usize) -> Vec<Op> {
    let mut groups: Vec<Group> = vec![(0, 0, 0)];
    for op in ops {
        let last = groups.last_mut().expect("one group");
        match *op {
            Op::Keep(n) if last.1 + last.2 == 0 => last.0 += n,
            Op::Keep(n) => groups.push((n, 0, 0)),
            Op::Delete(n) => last.1 += n,
            Op::Insert(n) => last.2 += n,
        }
    }
    let (mut i, mut j) = (0usize, 0usize);
    for g in 0..groups.len() {
        let (keep, d, n) = groups[g];
        i += keep;
        j += keep;
        if d + n > 0 {
            let want = caret as isize - (j + n) as isize;
            let after = groups.get(g + 1).map_or(0, |x| x.0);
            let moved = if want < 0 && (-want) as usize <= keep {
                let t = (-want) as usize;
                (1..=t).all(|k| (d == 0 || old[i - k] == old[i + d - k]) && (n == 0 || new[j - k] == new[j + n - k])).then_some(want)
            } else if want > 0 && want as usize <= after {
                let t = want as usize;
                (0..t).all(|k| (d == 0 || old[i + d + k] == old[i + k]) && (n == 0 || new[j + n + k] == new[j + k])).then_some(want)
            } else {
                None
            };
            if let Some(w) = moved {
                groups[g].0 = (keep as isize + w) as usize;
                if let Some(x) = groups.get_mut(g + 1) {
                    x.0 = (x.0 as isize - w) as usize;
                }
                i = (i as isize + w) as usize;
                j = (j as isize + w) as usize;
            }
        }
        i += d;
        j += n;
    }
    let mut out = Vec::new();
    for (keep, d, n) in groups {
        push(&mut out, Op::Keep(keep));
        push(&mut out, Op::Delete(d));
        push(&mut out, Op::Insert(n));
    }
    out
}

pub(crate) fn diff<T: PartialEq>(old: &[T], new: &[T]) -> Vec<Op> {
    let suffix = old.iter().rev().zip(new.iter().rev()).take_while(|(a, b)| a == b).count();
    let (old_head, new_head) = (&old[..old.len() - suffix], &new[..new.len() - suffix]);
    let prefix = old_head.iter().zip(new_head).take_while(|(a, b)| a == b).count();
    let (a, b) = (&old_head[prefix..], &new_head[prefix..]);
    let mut ops = Vec::new();
    push(&mut ops, Op::Keep(prefix));
    for op in middle(a, b) {
        push(&mut ops, op);
    }
    push(&mut ops, Op::Keep(suffix));
    ops
}

fn push(ops: &mut Vec<Op>, op: Op) {
    match (ops.last_mut(), op) {
        (_, Op::Keep(0) | Op::Delete(0) | Op::Insert(0)) => {}
        (Some(Op::Keep(n)), Op::Keep(m)) | (Some(Op::Delete(n)), Op::Delete(m)) | (Some(Op::Insert(n)), Op::Insert(m)) => *n += m,
        _ => ops.push(op),
    }
}

fn middle<T: PartialEq>(a: &[T], b: &[T]) -> Vec<Op> {
    if a.is_empty() || b.is_empty() {
        return vec![Op::Delete(a.len()), Op::Insert(b.len())];
    }
    let (n, m) = (a.len() as isize, b.len() as isize);
    let max = (a.len() + b.len()).min(MAX_D) as isize;
    let offset = max + 1;
    let width = (2 * max + 3) as usize;
    let mut v = vec![0isize; width];
    let mut trace: Vec<Vec<isize>> = Vec::new();
    let mut found = None;
    'outer: for d in 0..=max {
        trace.push(v.clone());
        let mut k = -d;
        while k <= d {
            let i = (k + offset) as usize;
            let mut x = if k == -d || (k != d && v[i - 1] < v[i + 1]) { v[i + 1] } else { v[i - 1] + 1 };
            let mut y = x - k;
            while x < n && y < m && a[x as usize] == b[y as usize] {
                x += 1;
                y += 1;
            }
            v[i] = x;
            if x >= n && y >= m {
                found = Some(d);
                break 'outer;
            }
            k += 2;
        }
    }
    let Some(d_end) = found else {
        return vec![Op::Delete(a.len()), Op::Insert(b.len())];
    };
    let mut steps = Vec::new();
    let (mut x, mut y) = (n, m);
    for d in (1..=d_end).rev() {
        let v = &trace[d as usize];
        let k = x - y;
        let i = (k + offset) as usize;
        let prev_k = if k == -d || (k != d && v[i - 1] < v[i + 1]) { k + 1 } else { k - 1 };
        let prev_x = v[(prev_k + offset) as usize];
        let prev_y = prev_x - prev_k;
        while x > prev_x && y > prev_y {
            steps.push(Op::Keep(1));
            x -= 1;
            y -= 1;
        }
        steps.push(if x == prev_x { Op::Insert(1) } else { Op::Delete(1) });
        x = prev_x;
        y = prev_y;
    }
    while x > 0 && y > 0 {
        steps.push(Op::Keep(1));
        x -= 1;
        y -= 1;
    }
    let mut ops = Vec::new();
    for op in steps.into_iter().rev() {
        push(&mut ops, op);
    }
    ops
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apply(old: &[char], new: &[char], ops: &[Op]) -> Vec<char> {
        let (mut i, mut j, mut out) = (0, 0, Vec::new());
        for op in ops {
            match *op {
                Op::Keep(n) => {
                    assert_eq!(old[i..i + n], new[j..j + n]);
                    out.extend_from_slice(&old[i..i + n]);
                    i += n;
                    j += n;
                }
                Op::Delete(n) => i += n,
                Op::Insert(n) => {
                    out.extend_from_slice(&new[j..j + n]);
                    j += n;
                }
            }
        }
        assert_eq!((i, j), (old.len(), new.len()));
        out
    }

    #[test]
    fn scripts_turn_the_old_sequence_into_the_new_one() {
        let cases = [("", ""), ("abc", ""), ("", "abc"), ("abcdef", "abXdef"), ("kitten", "sitting"), ("a¶b¶", "ab¶"), ("xaxbxcx", "abc")];
        for (a, b) in cases {
            let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
            let ops = diff(&a, &b);
            assert_eq!(apply(&a, &b, &ops), b, "{a:?} -> {b:?}: {ops:?}");
        }
    }

    #[test]
    fn an_insert_next_to_equal_characters_goes_where_the_caret_is() {
        let chars = |s: &str| s.chars().collect::<Vec<_>>();
        let (old, new) = (chars("A1 "), chars("A1 B1 "));
        assert_eq!(diff(&old, &new), vec![Op::Keep(1), Op::Insert(3), Op::Keep(2)], "without a caret the suffix wins");
        assert_eq!(diff_at(&old, &new, Some(6)), vec![Op::Keep(3), Op::Insert(3)]);
        let (old, new) = (chars("aaa"), chars("aaaa"));
        for caret in 1..=4 {
            let want: Vec<Op> = [Op::Keep(caret - 1), Op::Insert(1), Op::Keep(4 - caret)].into_iter().filter(|o| *o != Op::Keep(0)).collect();
            assert_eq!(diff_at(&old, &new, Some(caret)), want);
        }
        let (old, new) = (chars("abab"), chars("ab"));
        assert_eq!(diff_at(&old, &new, Some(2)), vec![Op::Keep(2), Op::Delete(2)]);
        assert_eq!(diff_at(&old, &new, Some(0)), vec![Op::Delete(2), Op::Keep(2)]);
    }

    #[test]
    fn sliding_never_changes_what_the_script_makes() {
        let chars = |s: &str| s.chars().collect::<Vec<_>>();
        for (a, b) in [("aab", "aaxab"), ("xaay", "xay"), ("abab", "abXab"), ("aaaa", "aXaaa"), ("a¶a¶", "a¶a¶a¶"), ("kitten", "sitting")] {
            let (a, b) = (chars(a), chars(b));
            for caret in 0..=b.len() {
                let ops = diff_at(&a, &b, Some(caret));
                assert_eq!(apply(&a, &b, &ops), b, "{a:?} -> {b:?} caret {caret}: {ops:?}");
            }
        }
    }

    #[test]
    fn a_typed_character_is_one_insert() {
        let a: Vec<char> = "the cat sat".chars().collect();
        let b: Vec<char> = "the cart sat".chars().collect();
        assert_eq!(diff(&a, &b), vec![Op::Keep(6), Op::Insert(1), Op::Keep(5)]);
    }
}
