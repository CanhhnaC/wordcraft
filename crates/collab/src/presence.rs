//! A person's caret and selection as presence bytes: two stable cursors (head and anchor) that
//! every replica of the room resolves to the same place, whatever changed since they were sent.

use wordcraft_doc::Pos;

use crate::replica::{Replica, Spot};

const VERSION: u8 = 2;
/// Room presence is capped at 4 KiB; a caret is far smaller, and anything longer is refused.
const MAX_BYTES: usize = 4096;

/// Where another person's caret and selection are in this replica's model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Caret {
    pub head: Pos,
    pub anchor: Pos,
}

fn put(out: &mut Vec<u8>, part: Option<Spot>) {
    let Some(Spot { cursor, inner, off, cell }) = part else {
        out.extend_from_slice(&0u16.to_le_bytes());
        return;
    };
    out.extend_from_slice(&(cursor.len().min(u16::MAX as usize) as u16).to_le_bytes());
    out.extend_from_slice(&cursor);
    out.push(inner.len().min(u8::MAX as usize) as u8);
    for v in inner.iter().take(u8::MAX as usize) {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out.extend_from_slice(&(off as u64).to_le_bytes());
    let cell = cell.unwrap_or_default();
    out.extend_from_slice(&(cell.len().min(u16::MAX as usize) as u16).to_le_bytes());
    out.extend_from_slice(&cell);
}

struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn take(&mut self, n: usize) -> Option<&[u8]> {
        if self.0.len() < n {
            return None;
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Some(a)
    }

    fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|b| b[0])
    }

    fn u16(&mut self) -> Option<u16> {
        Some(u16::from_le_bytes(self.take(2)?.try_into().ok()?))
    }

    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }

    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }

    fn part(&mut self) -> Option<Option<Spot>> {
        let n = self.u16()? as usize;
        if n == 0 {
            return Some(None);
        }
        let cursor = self.take(n)?.to_vec();
        let k = self.u8()? as usize;
        let mut inner = Vec::with_capacity(k);
        for _ in 0..k {
            inner.push(self.u32()?);
        }
        let off = usize::try_from(self.u64()?).ok()?;
        let n = self.u16()? as usize;
        let cell = self.take(n)?.to_vec();
        Some(Some(Spot { cursor, inner, off, cell: (n > 0).then_some(cell) }))
    }
}

impl Replica {
    /// Presence bytes for a caret at `head` with the selection reaching back to `anchor`
    /// (positions in the synced model).
    pub fn presence(&self, head: &Pos, anchor: &Pos) -> Vec<u8> {
        let mut out = vec![VERSION];
        put(&mut out, self.spot(head));
        put(&mut out, if anchor == head { None } else { self.spot(anchor) });
        out
    }

    /// Where the caret that `bytes` (another replica's [`Replica::presence`]) describes is in
    /// the synced model. `None` for bytes this replica can't read, or a caret in a part it
    /// doesn't have.
    pub fn caret(&self, bytes: &[u8]) -> Option<Caret> {
        if bytes.len() > MAX_BYTES {
            return None;
        }
        let mut r = Reader(bytes);
        if r.u8()? != VERSION {
            return None;
        }
        let head = self.spot_pos(r.part()??)?;
        let anchor = match r.part()? {
            Some(spot) => self.spot_pos(spot).unwrap_or_else(|| head.clone()),
            None => head.clone(),
        };
        Some(Caret { head, anchor })
    }
}
