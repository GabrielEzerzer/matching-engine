//! Read-only views of the tables: a book's snapshot and the check that the tables agree with each other.
//! Neither moves any lazy cleanup forward, so both work on a shared reference.

use super::ladder::{
    BOOKS, HEAD, ID, IDS, KEY, Ladder, PRICE, QTY, RUNGS, TAIL, WINDOW, is_listed, price_key, rung,
};
use super::matching::KEY_MASK;
use crate::itch::Locate;
use crate::{LevelSnapshot, Snapshot};

impl Ladder {
    pub(super) fn snapshot(&self, locate: Locate) -> Snapshot {
        if !self.is_table_book(locate) {
            return self
                .plain
                .get(&locate)
                .map(|book| book.snapshot())
                .unwrap_or_default();
        }
        let book = u32::from(locate);
        Snapshot {
            bids: self.side_snapshot(book * 2),
            asks: self.side_snapshot(book * 2 + 1),
        }
    }

    fn side_snapshot(&self, book_side: u32) -> Vec<LevelSnapshot> {
        let mut levels: Vec<(u32, LevelSnapshot)> = self
            .book_levels(book_side)
            .filter_map(|level| {
                let orders: Vec<_> = self
                    .live_entries(level)
                    .map(|e| (u64::from(e[ID]), e[QTY]))
                    .collect();
                let price = self.levels[level as usize][PRICE];
                (!orders.is_empty()).then(|| {
                    (
                        price_key(price, book_side & 1),
                        LevelSnapshot { price, orders },
                    )
                })
            })
            .collect();
        levels.sort_unstable_by_key(|level| std::cmp::Reverse(level.0));
        levels.into_iter().map(|(_, level)| level).collect()
    }

    pub(super) fn check_invariants(&self) -> Result<(), String> {
        for book in 0..BOOKS as u32 {
            if self.books[book as usize].plain {
                continue;
            }
            let mut best = [None; 2];
            for side in 0..2 {
                best[side as usize] = self.check_side(book * 2 + side)?;
            }
            if let [Some(bid), Some(ask)] = best
                && bid >= ask
                && !self.books[book as usize].may_cross
            {
                return Err(format!(
                    "book {book} is crossed: best bid {bid} >= best ask {ask}"
                ));
            }
        }
        for (locate, book) in &self.plain {
            book.check_invariants()
                .map_err(|e| format!("plain book {locate}: {e}"))?;
        }
        Ok(())
    }

    fn check_side(&self, book_side: u32) -> Result<Option<u32>, String> {
        let first = rung(book_side, 0);
        let made = (first / 64..(first + WINDOW as usize) / 64).any(|w| self.made_word(w) != 0);
        if !made && self.far[book_side as usize].is_empty() {
            return Ok(None);
        }
        let side = book_side & 1;
        if !self.far_marked_unsorted(book_side)
            && !self.far[book_side as usize].is_sorted_by_key(|e| e.0)
        {
            return Err(format!(
                "book side {book_side}: off-window levels are out of order but not marked so"
            ));
        }
        let mut best: Option<u32> = None;
        for level in self.book_levels(book_side) {
            let l = self.levels[level as usize];
            let mut occupied = false;
            for at in l[HEAD]..l[TAIL] {
                let entry = self.log[at as usize];
                if entry[QTY] == 0 {
                    continue;
                }
                occupied = true;
                if (entry[ID] as usize) >= IDS || self.index[entry[ID] as usize] != at {
                    return Err(format!(
                        "order {} at entry {at} is not where the index points",
                        entry[ID]
                    ));
                }
                if entry[KEY] & KEY_MASK != book_side || entry[PRICE] != l[PRICE] {
                    return Err(format!(
                        "order {} is queued at level {level} of another book, side or price",
                        entry[ID]
                    ));
                }
            }
            if occupied {
                if (level as usize) < RUNGS && !(is_listed(&l) && self.listed_bit(level as usize)) {
                    return Err(format!(
                        "occupied level {level} at price {} is not listed",
                        l[PRICE]
                    ));
                }
                let key = price_key(l[PRICE], side);
                best = Some(best.map_or(key, |b| b.max(key)));
            }
        }
        let bound = self.books[book_side as usize / 2].bound[side as usize];
        if let Some(key) = best
            && bound < u64::from(key) + 1
        {
            return Err(format!(
                "book side {book_side}: bound {bound} is below the best price key {key} + 1"
            ));
        }
        Ok(best.map(|key| price_key(key, side)))
    }
}
