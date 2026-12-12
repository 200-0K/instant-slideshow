//! An ordered list of item ids that grows while a folder is still being
//! scanned.
//!
//! The order is defined by a comparator over item ids (see `Collection`), so
//! the index never stores sort keys itself.  Ids live in blocks of at most
//! `BLOCK_MAX` entries; each block also counts its items per media category,
//! which makes "position 12 of 48,210 videos" cost O(blocks), not O(items).
//!
//! Every operation is O(log n) comparisons plus O(n / BLOCK) bookkeeping:
//! inserting a million items one by one, rank and select by position,
//! counting under a category filter.

use std::cmp::Ordering;

const BLOCK_MAX: usize = 2048;

/// Bit mask of media categories (see `media::Category`).
pub type Mask = u8;

#[derive(Default)]
struct Block {
    ids: Vec<u32>,
    cats: Vec<u8>,
    counts: [u32; 8],
}

impl Block {
    fn matching(&self, mask: Mask) -> usize {
        (0..8).filter(|c| mask & (1 << c) != 0).map(|c| self.counts[c] as usize).sum()
    }

    fn recount(&mut self) {
        self.counts = [0; 8];
        for &c in &self.cats {
            self.counts[c as usize] += 1;
        }
    }
}

#[derive(Default)]
pub struct OrderedIndex {
    blocks: Vec<Block>,
    len: usize,
}

fn matches(mask: Mask, cat: u8) -> bool {
    mask & (1 << cat) != 0
}

impl OrderedIndex {
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Number of items whose category is in `mask`.
    pub fn count(&self, mask: Mask) -> usize {
        self.blocks.iter().map(|b| b.matching(mask)).sum()
    }

    /// (block, offset) of the first item for which `before(item)` is false;
    /// (blocks.len(), 0) when there is none.  `before` must be monotone in
    /// the index order (true, ..., true, false, ...).
    fn find(&self, before: impl Fn(u32) -> bool) -> (usize, usize) {
        let b = self.blocks.partition_point(|blk| before(*blk.ids.last().expect("blocks are never empty")));
        match self.blocks.get(b) {
            Some(blk) => (b, blk.ids.partition_point(|&x| before(x))),
            None => (b, 0),
        }
    }

    fn global(&self, (b, i): (usize, usize)) -> usize {
        self.blocks[..b].iter().map(|blk| blk.ids.len()).sum::<usize>() + i
    }

    /// Global position of the first item for which `before(item)` is false.
    pub fn partition(&self, before: impl Fn(u32) -> bool) -> usize {
        let at = self.find(before);
        self.global(at)
    }

    /// (block, offset within block) for a global position < len.
    fn locate(&self, mut pos: usize) -> (usize, usize) {
        for (b, blk) in self.blocks.iter().enumerate() {
            if pos < blk.ids.len() {
                return (b, pos);
            }
            pos -= blk.ids.len();
        }
        unreachable!("position out of range")
    }

    /// The items on either side of the place `partition(before)` names:
    /// where an item would be inserted.
    pub fn around(&self, before: impl Fn(u32) -> bool) -> [Option<u32>; 2] {
        let (b, i) = self.find(before);
        let at = self.blocks.get(b).map(|blk| blk.ids[i]);
        let prev = match i.checked_sub(1) {
            Some(p) => Some(self.blocks[b].ids[p]),
            None => b.checked_sub(1).and_then(|p| self.blocks[p].ids.last().copied()),
        };
        [prev, at]
    }

    pub fn get(&self, pos: usize) -> Option<u32> {
        (pos < self.len).then(|| {
            let (b, i) = self.locate(pos);
            self.blocks[b].ids[i]
        })
    }

    /// Global position of `id`, found by the order's comparator.
    pub fn position(&self, id: u32, cmp: impl Fn(u32, u32) -> Ordering) -> Option<usize> {
        let pos = self.partition(|x| cmp(x, id) == Ordering::Less);
        (self.get(pos) == Some(id)).then_some(pos)
    }

    /// Insert `id` at its place in the order.
    pub fn insert(&mut self, id: u32, cat: u8, cmp: impl Fn(u32, u32) -> Ordering) {
        let at = self.find(|x| cmp(x, id) == Ordering::Less);
        self.insert_in(at, &[id], &[cat]);
    }

    /// Insert ids that are already sorted and adjacent in the final order
    /// (one folder's files, in name order).  Falls back to one-by-one
    /// insertion if another item turns out to sit between them, so a wrong
    /// guess costs time, never correctness.
    pub fn insert_run(&mut self, ids: &[u32], cats: &[u8], cmp: impl Fn(u32, u32) -> Ordering) {
        let (Some(&first), Some(&last)) = (ids.first(), ids.last()) else {
            return;
        };
        let at = self.find(|x| cmp(x, first) == Ordering::Less);
        let next = self.blocks.get(at.0).and_then(|blk| blk.ids.get(at.1));
        let contiguous = next.is_none_or(|&next| cmp(last, next) == Ordering::Less);
        if contiguous && ids.windows(2).all(|w| cmp(w[0], w[1]) == Ordering::Less) {
            self.insert_in(at, ids, cats);
        } else {
            for (&id, &cat) in ids.iter().zip(cats) {
                self.insert(id, cat, &cmp);
            }
        }
    }

    /// Append to the end (an order that is simply arrival order).
    pub fn push(&mut self, id: u32, cat: u8) {
        self.insert_in((self.blocks.len(), 0), &[id], &[cat]);
    }

    /// Insert before (block, offset); (blocks.len(), 0) appends.
    fn insert_in(&mut self, (b, i): (usize, usize), ids: &[u32], cats: &[u8]) {
        if ids.is_empty() {
            return;
        }
        let (b, i) = if b < self.blocks.len() {
            (b, i)
        } else if let Some(last) = self.blocks.len().checked_sub(1) {
            (last, self.blocks[last].ids.len())
        } else {
            self.blocks.push(Block::default());
            (0, 0)
        };
        let blk = &mut self.blocks[b];
        blk.ids.splice(i..i, ids.iter().copied());
        blk.cats.splice(i..i, cats.iter().copied());
        for &c in cats {
            blk.counts[c as usize] += 1;
        }
        self.len += ids.len();
        if blk.ids.len() > BLOCK_MAX {
            self.split(b);
        }
    }

    /// Split an oversized block into blocks of half the maximum.
    fn split(&mut self, b: usize) {
        let old = std::mem::take(&mut self.blocks[b]);
        let half = BLOCK_MAX / 2;
        let parts: Vec<Block> = old
            .ids
            .chunks(half)
            .zip(old.cats.chunks(half))
            .map(|(ids, cats)| {
                let mut blk = Block { ids: ids.to_vec(), cats: cats.to_vec(), counts: [0; 8] };
                blk.recount();
                blk
            })
            .collect();
        self.blocks.splice(b..=b, parts);
    }

    /// Count `id` under category `cat` from now on; its place stays.
    pub fn set_category(&mut self, id: u32, cat: u8, cmp: impl Fn(u32, u32) -> Ordering) {
        let (b, i) = self.find(|x| cmp(x, id) == Ordering::Less);
        if let Some(blk) = self.blocks.get_mut(b).filter(|blk| blk.ids.get(i) == Some(&id)) {
            blk.counts[blk.cats[i] as usize] -= 1;
            blk.counts[cat as usize] += 1;
            blk.cats[i] = cat;
        }
    }

    /// Remove `id`; returns whether it was present.
    pub fn remove(&mut self, id: u32, cmp: impl Fn(u32, u32) -> Ordering) -> bool {
        let (b, i) = self.find(|x| cmp(x, id) == Ordering::Less);
        if self.blocks.get(b).and_then(|blk| blk.ids.get(i)) != Some(&id) {
            return false;
        }
        let blk = &mut self.blocks[b];
        blk.ids.remove(i);
        let cat = blk.cats.remove(i);
        blk.counts[cat as usize] -= 1;
        if blk.ids.is_empty() {
            self.blocks.remove(b);
        }
        self.len -= 1;
        true
    }

    /// Position among items matching `mask` of the item at global `pos`
    /// (counting only matching items before it).
    pub fn rank(&self, pos: usize, mask: Mask) -> usize {
        let (b, i) = self.locate(pos);
        let before: usize = self.blocks[..b].iter().map(|blk| blk.matching(mask)).sum();
        before + self.blocks[b].cats[..i].iter().filter(|&&c| matches(mask, c)).count()
    }

    /// Global position of the `k`-th item matching `mask`.
    pub fn select(&self, mut k: usize, mask: Mask) -> Option<usize> {
        let mut offset = 0;
        for blk in &self.blocks {
            let n = blk.matching(mask);
            if k < n {
                let i = blk.cats.iter().enumerate().filter(|&(_, &c)| matches(mask, c)).nth(k).map(|(i, _)| i)?;
                return Some(offset + i);
            }
            k -= n;
            offset += blk.ids.len();
        }
        None
    }

    /// First global position >= `pos` whose item matches `mask`.
    pub fn next_match(&self, pos: usize, mask: Mask) -> Option<usize> {
        if pos >= self.len {
            return None;
        }
        let k = self.rank(pos, mask);
        self.select(k, mask)
    }

    /// Last global position < `pos` whose item matches `mask`.
    pub fn prev_match(&self, pos: usize, mask: Mask) -> Option<usize> {
        let pos = pos.min(self.len);
        let k = if pos == self.len { self.count(mask) } else { self.rank(pos, mask) };
        k.checked_sub(1).and_then(|k| self.select(k, mask))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: Mask = 0xff;

    fn ids(ix: &OrderedIndex) -> Vec<u32> {
        (0..ix.len()).map(|p| ix.get(p).unwrap()).collect()
    }

    #[test]
    fn random_inserts_stay_sorted_across_splits() {
        let mut ix = OrderedIndex::default();
        // A cheap deterministic permutation of 0..20_000.
        let n = 20_000u32;
        for k in 0..n {
            let id = (k * 7919) % n;
            ix.insert(id, (id % 3) as u8, |a, b| a.cmp(&b));
        }
        assert_eq!(ids(&ix), (0..n).collect::<Vec<_>>());
        assert_eq!(ix.count(ALL), n as usize);
        assert_eq!(ix.count(0b010), (0..n).filter(|i| i % 3 == 1).count());
        assert_eq!(ix.position(12_345, |a, b| a.cmp(&b)), Some(12_345));
    }

    #[test]
    fn filtered_rank_select_and_neighbours() {
        let mut ix = OrderedIndex::default();
        for id in 0..10_000u32 {
            ix.push(id, if id % 100 == 0 { 1 } else { 0 });
        }
        let videos = 0b10;
        assert_eq!(ix.count(videos), 100);
        assert_eq!(ix.select(3, videos), Some(300));
        assert_eq!(ix.rank(300, videos), 3);
        assert_eq!(ix.next_match(301, videos), Some(400));
        assert_eq!(ix.prev_match(301, videos), Some(300));
        assert_eq!(ix.prev_match(0, videos), None);
        assert_eq!(ix.next_match(9_901, videos), None);
    }

    #[test]
    fn runs_and_removal() {
        let cmp = |a: u32, b: u32| a.cmp(&b);
        let mut ix = OrderedIndex::default();
        ix.insert_run(&[10, 11, 12], &[0, 0, 0], cmp);
        ix.insert_run(&[1, 2, 3], &[0, 0, 0], cmp);
        // Not contiguous: 11 is already between 5 and 20.
        ix.insert_run(&[5, 20], &[0, 0], cmp);
        assert_eq!(ids(&ix), vec![1, 2, 3, 5, 10, 11, 12, 20]);
        assert!(ix.remove(11, cmp));
        assert!(!ix.remove(11, cmp));
        assert_eq!(ids(&ix), vec![1, 2, 3, 5, 10, 12, 20]);
        assert_eq!(ix.partition(|x| x < 6), 4);
        assert_eq!(ix.around(|x| x < 6), [Some(5), Some(10)]);
        assert_eq!(ix.around(|x| x < 1), [None, Some(1)]);
        assert_eq!(ix.around(|_| true), [Some(20), None]);
        // Refiled: counted under its new category, in the same place.
        ix.set_category(10, 2, cmp);
        assert_eq!((ix.count(0b001), ix.count(0b100), ix.select(0, 0b100)), (6, 1, Some(4)));
    }

    #[test]
    fn large_run_is_split() {
        let cmp = |a: u32, b: u32| a.cmp(&b);
        let mut ix = OrderedIndex::default();
        let run: Vec<u32> = (0..10_000).collect();
        ix.insert_run(&run, &vec![0; run.len()], cmp);
        ix.insert(5_000, 0, cmp);
        assert!(ix.blocks.iter().all(|b| b.ids.len() <= BLOCK_MAX));
        // Across a block boundary.
        let first = ix.blocks[0].ids.len() as u32;
        assert_eq!(ix.around(|x| x < first), [Some(first - 1), Some(first)]);
        assert_eq!(ix.len(), 10_001);
    }
}
