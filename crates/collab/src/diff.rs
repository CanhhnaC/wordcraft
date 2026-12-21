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
    fn a_typed_character_is_one_insert() {
        let a: Vec<char> = "the cat sat".chars().collect();
        let b: Vec<char> = "the cart sat".chars().collect();
        assert_eq!(diff(&a, &b), vec![Op::Keep(6), Op::Insert(1), Op::Keep(5)]);
    }
}
