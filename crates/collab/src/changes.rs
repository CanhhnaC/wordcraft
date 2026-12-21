//! What a run of text deltas did to a story, relative to its text before the first of them: the
//! stretches left alone and the stretches changed (with their length before and after). Deltas
//! count Unicode scalar values, as Loro's text events do.

use loro::TextDelta;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Piece {
    Same(usize),
    Changed { old: usize, new: usize },
}

/// The composed change; past the last piece the text is unchanged.
#[derive(Clone, Debug, Default)]
pub(crate) struct Changes {
    pieces: Vec<Piece>,
}

impl Changes {
    /// Composes one more delta, given in the coordinates the text had just before it.
    pub(crate) fn add(&mut self, delta: &[TextDelta]) {
        let mut rest = std::mem::take(&mut self.pieces).into_iter();
        let mut carry: Option<Piece> = None;
        let mut out: Vec<Piece> = Vec::new();
        // Takes `n` units of the current text from the old pieces: what they were, in order.
        let take = |n: usize, out_pieces: &mut Vec<Piece>, carry: &mut Option<Piece>, rest: &mut std::vec::IntoIter<Piece>| {
            let mut n = n;
            while n > 0 {
                let piece = match carry.take().or_else(|| rest.next()) {
                    Some(p) => p,
                    None => Piece::Same(usize::MAX),
                };
                match piece {
                    Piece::Same(len) => {
                        let used = len.min(n);
                        out_pieces.push(Piece::Same(used));
                        if len > used {
                            *carry = Some(Piece::Same(len - used));
                        }
                        n -= used;
                    }
                    Piece::Changed { old, new } => {
                        if new == 0 {
                            out_pieces.push(Piece::Changed { old, new: 0 });
                            continue;
                        }
                        let used = new.min(n);
                        out_pieces.push(Piece::Changed { old, new: used });
                        if new > used {
                            *carry = Some(Piece::Changed { old: 0, new: new - used });
                        }
                        n -= used;
                    }
                }
            }
        };
        for op in delta {
            match op {
                TextDelta::Retain { retain, attributes } => {
                    let mut taken = Vec::new();
                    take(*retain, &mut taken, &mut carry, &mut rest);
                    let formatted = attributes.as_ref().is_some_and(|a| !a.is_empty());
                    out.extend(taken.into_iter().map(|p| match p {
                        Piece::Same(n) if formatted => Piece::Changed { old: n, new: n },
                        p => p,
                    }));
                }
                TextDelta::Insert { insert, .. } => out.push(Piece::Changed { old: 0, new: insert.chars().count() }),
                TextDelta::Delete { delete } => {
                    let mut taken = Vec::new();
                    take(*delete, &mut taken, &mut carry, &mut rest);
                    out.extend(taken.into_iter().map(|p| match p {
                        Piece::Same(n) => Piece::Changed { old: n, new: 0 },
                        Piece::Changed { old, .. } => Piece::Changed { old, new: 0 },
                    }));
                }
            }
        }
        out.extend(carry);
        out.extend(rest.filter(|p| *p != Piece::Same(usize::MAX)));
        let mut merged: Vec<Piece> = Vec::with_capacity(out.len());
        for p in out {
            match (merged.last_mut(), p) {
                (_, Piece::Same(0)) | (_, Piece::Changed { old: 0, new: 0 }) => {}
                (Some(Piece::Same(a)), Piece::Same(b)) => *a = a.saturating_add(b),
                (Some(Piece::Changed { old: a, new: b }), Piece::Changed { old: c, new: d }) => {
                    *a += c;
                    *b += d;
                }
                _ => merged.push(p),
            }
        }
        while matches!(merged.last(), Some(Piece::Same(_))) {
            merged.pop();
        }
        self.pieces = merged;
    }

    /// The changed stretches as (old start, old end, new length), in order.
    pub(crate) fn stretches(&self) -> Vec<(usize, usize, usize)> {
        let mut at = 0usize;
        let mut out = Vec::new();
        for p in &self.pieces {
            match *p {
                Piece::Same(n) => at = at.saturating_add(n),
                Piece::Changed { old, new } => {
                    out.push((at, at + old, new));
                    at += old;
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn retain(n: usize) -> TextDelta {
        TextDelta::Retain { retain: n, attributes: None }
    }
    fn insert(s: &str) -> TextDelta {
        TextDelta::Insert { insert: s.to_string(), attributes: None }
    }
    fn delete(n: usize) -> TextDelta {
        TextDelta::Delete { delete: n }
    }

    #[test]
    fn deltas_compose_into_stretches_of_the_old_text() {
        let mut c = Changes::default();
        c.add(&[retain(3), insert("ab")]);
        assert_eq!(c.stretches(), vec![(3, 3, 2)]);
        // In the new coordinates, delete the inserted "b" and the old character after it.
        c.add(&[retain(4), delete(2)]);
        assert_eq!(c.stretches(), vec![(3, 4, 1)]);
        c.add(&[retain(10), insert("z")]);
        assert_eq!(c.stretches(), vec![(3, 4, 1), (10, 10, 1)]);
        c.add(&[retain(1), TextDelta::Retain { retain: 1, attributes: Some([("c:bold".to_string(), true.into())].into_iter().collect()) }]);
        assert_eq!(c.stretches(), vec![(1, 2, 1), (3, 4, 1), (10, 10, 1)]);
    }
}
