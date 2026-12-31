//! Price levels and order queues of every table book: a window of levels by tick per side, and levels off the window.
//! An order is its entry in its level's append-only queue; a cancel zeroes the entry, and queues are cleaned up lazily.

use std::collections::HashMap;

use super::table::Table;
use crate::OrderBook;
use crate::itch::Locate;
use crate::orders::IdHashBuilder;

pub(super) const BOOKS: usize = 1 << 14;
const LOCATES: usize = 1 << 16;
pub(super) const IDS: usize = 1 << 29;
pub(super) const WINDOW: u32 = 1024;
const WINDOW_WORDS: usize = WINDOW as usize / 64;
pub(super) const RUNGS: usize = (2 * BOOKS + 2) * WINDOW as usize;
const RUNG_WORDS: usize = (RUNGS / 64).next_power_of_two();
const OFF_SLOTS: usize = 1 << 22;
pub(super) const LEVELS: usize = 1 << 26;
pub(super) const ENTRIES: usize = 1 << 27;
const SIZE_CLASSES: usize = 32;
const FIRST_CLASS: u32 = 4;
const LEVEL_RESERVE: usize = 4 * WINDOW as usize + 8;
const ENTRY_RESERVE: usize = 4 << FIRST_CLASS;
pub(super) const QUEUE_END: u32 = u32::MAX;

pub(super) const QTY: usize = 0;
pub(super) const ID: usize = 1;
pub(super) const PRICE: usize = 2;
pub(super) const KEY: usize = 3;
pub(super) const HEAD: usize = 0;
pub(super) const TAIL: usize = 1;
const SHAPE: usize = 3;
const LISTED: u32 = 1 << 16;

pub(super) type Entry = [u32; 4];
pub(super) type Level = [u32; 4];

#[derive(Clone, Copy, Default)]
#[repr(C, align(32))]
pub(super) struct Book {
    pub(super) bound: [u64; 2],
    base: [u32; 2],
    fine: [bool; 2],
    far_unsorted: [bool; 2],
    pub(super) plain: bool,
    pub(super) halted: bool,
    pub(super) may_cross: bool,
}

impl Book {
    pub(super) const PLAIN: Book = Book {
        bound: [u64::MAX; 2],
        base: [0; 2],
        fine: [false; 2],
        far_unsorted: [false; 2],
        plain: true,
        halted: false,
        may_cross: false,
    };
}

pub(super) struct Ladder {
    pub(super) books: Table<Book, LOCATES>,
    pub(super) levels: Table<Level, LEVELS>,
    pub(super) log: Table<Entry, ENTRIES>,
    pub(super) index: Table<u32, IDS>,
    listed: Table<u64, RUNG_WORDS>,
    made: Table<u64, RUNG_WORDS>,
    free_blocks: Vec<Vec<u32>>,
    pub(super) far: Vec<Vec<(u32, u32)>>,
    overflow: HashMap<u64, u32, IdHashBuilder>,
    spare: Vec<u32>,
    entries_used: usize,
    levels_used: usize,
    entry_limit: usize,
    level_limit: usize,
    pub(super) plain: HashMap<Locate, OrderBook>,
}

#[inline(always)]
pub(super) fn flip(side: u32) -> u32 {
    side.wrapping_neg()
}

#[inline(always)]
pub(super) fn price_key(price: u32, side: u32) -> u32 {
    price ^ flip(side)
}

#[inline(always)]
fn tick(price: u32, side: u32, fine: bool) -> u32 {
    std::hint::select_unpredictable(fine, price, price / 100) ^ flip(side)
}

#[inline(always)]
pub(super) fn rung(book_side: u32, tick: u32) -> usize {
    ((book_side + 2) * WINDOW + (tick & (WINDOW - 1))) as usize
}

#[inline(always)]
pub(super) fn off_slot(book_side: u32, price: u32) -> u32 {
    let spread =
        (price.wrapping_mul(0x9E37_79B1) >> 10).wrapping_add(book_side.wrapping_mul(0x2_4F35));
    RUNGS as u32 + (spread & (OFF_SLOTS as u32 - 1))
}

#[inline(always)]
pub(super) fn class(level: &Level) -> u32 {
    level[SHAPE] & (LISTED - 1)
}

#[inline(always)]
pub(super) fn is_listed(level: &Level) -> bool {
    level[SHAPE] & LISTED != 0
}

#[inline(always)]
pub(super) fn queue_full(level: &Level) -> bool {
    (level[TAIL] + 1) & ((1 << class(level)) - 1) == 0
}

fn block_start(level: &Level) -> u32 {
    level[TAIL] & !((1 << class(level)) - 1)
}

fn window_below(tick: u32) -> u32 {
    tick.saturating_sub(WINDOW * 3 / 4)
        .min(u32::MAX - WINDOW + 1)
}

fn unreachable_price(rung: usize) -> u32 {
    let lands = |p: u32| {
        [p, !p, p / 100, !(p / 100)]
            .iter()
            .any(|t| *t as usize % WINDOW as usize == rung % WINDOW as usize)
    };
    (0..).find(|&p| !lands(p)).unwrap_or(0)
}

impl Ladder {
    pub(super) fn new(entry_limit: usize, extra_levels: usize) -> Self {
        let mut ladder = Self {
            books: Table::filled(Book::default()),
            levels: Table::filled([0; 4]),
            log: Table::filled([0; 4]),
            index: Table::filled(0),
            listed: Table::filled(0),
            made: Table::filled(0),
            free_blocks: vec![Vec::new(); SIZE_CLASSES],
            far: vec![Vec::new(); 2 * BOOKS],
            overflow: HashMap::default(),
            spare: Vec::new(),
            entries_used: 1 << FIRST_CLASS,
            levels_used: RUNGS + OFF_SLOTS,
            entry_limit: entry_limit.min(ENTRIES),
            level_limit: (RUNGS + OFF_SLOTS).saturating_add(extra_levels).min(LEVELS),
            plain: HashMap::new(),
        };
        ladder.log[0][ID] = QUEUE_END;
        for book in BOOKS..LOCATES {
            ladder.books[book] = Book::PLAIN;
        }
        ladder
    }

    pub(super) fn is_table_book(&self, locate: Locate) -> bool {
        usize::from(locate) < BOOKS && !self.books[usize::from(locate)].plain
    }

    pub(super) fn has_room(&self) -> bool {
        self.levels_used + LEVEL_RESERVE <= self.level_limit
            && self.entries_used + ENTRY_RESERVE <= self.entry_limit
    }

    #[inline(always)]
    pub(super) fn target(&self, book_side: u32, price: u32) -> u32 {
        let side = (book_side & 1) as usize;
        let book = &self.books[book_side as usize / 2];
        let t = tick(price, side as u32, book.fine[side]);
        std::hint::select_unpredictable(
            t.wrapping_sub(book.base[side]) < WINDOW,
            rung(book_side, t) as u32,
            off_slot(book_side, price),
        )
    }

    #[inline(never)]
    pub(super) fn prepare_level(&mut self, book_side: u32, price: u32) {
        let side = book_side & 1;
        let book = self.books[book_side as usize / 2];
        if book.plain || !self.has_room() {
            return;
        }
        let (fine, base) = (book.fine[side as usize], book.base[side as usize]);
        let t = tick(price, side, fine);
        let level = if t.wrapping_sub(base) < WINDOW {
            if !fine && price % 100 != 0 {
                return;
            }
            let level = rung(book_side, t);
            if self.make(level, price).is_none() {
                return;
            }
            level
        } else {
            if t > base || book.bound[side as usize] == 0 {
                return;
            }
            let level = off_slot(book_side, price) as usize;
            if self.levels[level][TAIL] == 0 && self.far_level(book_side, price).is_none() {
                return;
            }
            if self.levels[level][PRICE] != price {
                return;
            }
            level
        };
        let l = self.levels[level];
        if queue_full(&l) && self.has_block(class(&l) + 1) {
            self.compact(level as u32);
        }
    }

    fn make(&mut self, rung: usize, price: u32) -> Option<()> {
        if self.levels[rung][TAIL] == 0 {
            self.give_block(rung)?;
        }
        self.levels[rung][PRICE] = price;
        self.made[rung / 64] |= 1 << (rung % 64);
        Some(())
    }

    fn give_block(&mut self, level: usize) -> Option<()> {
        let at = self.block(FIRST_CLASS)?;
        let listed = self.levels[level][SHAPE] & LISTED;
        let price = self.levels[level][PRICE];
        self.levels[level] = [at, at, price, FIRST_CLASS | listed];
        Some(())
    }

    #[inline(always)]
    pub(super) fn list(&mut self, rung: u32) {
        self.levels[rung as usize][SHAPE] |= LISTED;
        self.listed[rung as usize / 64] |= 1 << (rung % 64);
    }

    #[inline(always)]
    pub(super) fn alive(&mut self, level: usize) -> bool {
        let l = self.levels[level];
        if l[HEAD] < l[TAIL] && self.log[l[HEAD] as usize][QTY] != 0 {
            return true;
        }
        self.advance(level)
    }

    #[inline(never)]
    fn advance(&mut self, level: usize) -> bool {
        let l = self.levels[level];
        let head = (l[HEAD]..l[TAIL]).find(|&p| self.log[p as usize][QTY] != 0);
        let start = block_start(&l);
        match head {
            Some(p) => self.levels[level][HEAD] = p,
            None => (self.levels[level][HEAD], self.levels[level][TAIL]) = (start, start),
        }
        head.is_some()
    }

    #[inline(always)]
    pub(super) fn best(&mut self, book: usize, side: u32) -> u64 {
        let b = self.books[book];
        let bound = b.bound[side as usize];
        if bound == 0 {
            return 0;
        }
        let t = tick(
            price_key((bound - 1) as u32, side),
            side,
            b.fine[side as usize],
        );
        if t.wrapping_sub(b.base[side as usize]) < WINDOW {
            let r = rung(book as u32 * 2 + side, t);
            if u64::from(price_key(self.levels[r][PRICE], side)) + 1 == bound && self.alive(r) {
                return bound;
            }
        }
        self.tighten(book, side)
    }

    #[inline(always)]
    pub(super) fn best_level(&self, book: usize, side: u32, best: u64) -> usize {
        let fine = self.books[book].fine[side as usize];
        rung(
            book as u32 * 2 + side,
            tick(price_key((best - 1) as u32, side), side, fine),
        )
    }

    #[inline(never)]
    fn tighten(&mut self, book: usize, side: u32) -> u64 {
        let first = (book * 2 + side as usize + 2) * WINDOW_WORDS;
        let base = self.books[book].base[side as usize];
        let top = base.wrapping_add(WINDOW - 1) & (WINDOW - 1);
        let mut word = top as usize / 64;
        let mut mask = u64::MAX >> (63 - top % 64);
        for _ in 0..=WINDOW_WORDS {
            while self.listed[first + word] & mask != 0 {
                let bits = self.listed[first + word] & mask;
                let r = (first + word) * 64 + 63 - bits.leading_zeros() as usize;
                if self.alive(r) {
                    let best = u64::from(price_key(self.levels[r][PRICE], side)) + 1;
                    self.books[book].bound[side as usize] = best;
                    return best;
                }
                self.levels[r][SHAPE] &= !LISTED;
                self.listed[first + word] &= !(1 << (r % 64));
            }
            word = (word + WINDOW_WORDS - 1) % WINDOW_WORDS;
            mask = u64::MAX;
        }
        self.refill(book, side);
        self.books[book].bound[side as usize]
    }

    pub(super) fn compact(&mut self, level: u32) -> bool {
        let l = self.levels[level as usize];
        let class = class(&l);
        let size = 1u32 << class;
        let start = block_start(&l);
        let live = (l[HEAD]..l[TAIL])
            .filter(|&p| self.log[p as usize][QTY] != 0)
            .count() as u32;
        let grown = if live * 4 > size {
            let Some(larger) = self.block(class + 1) else {
                return false;
            };
            Some(larger)
        } else {
            None
        };
        let to = grown.unwrap_or(start);
        let mut write = to;
        for p in l[HEAD]..l[TAIL] {
            let entry = self.log[p as usize];
            if entry[QTY] != 0 {
                self.log[write as usize] = entry;
                self.index[entry[ID] as usize] = write;
                write += 1;
            }
        }
        if grown.is_some() {
            self.free_blocks[class as usize].push(start);
        }
        let new_class = class + u32::from(grown.is_some());
        let l = &mut self.levels[level as usize];
        l[HEAD] = to;
        l[TAIL] = write;
        l[SHAPE] = l[SHAPE] & LISTED | new_class;
        !queue_full(l)
    }

    fn has_block(&self, class: u32) -> bool {
        let size = 1usize << class;
        !self.free_blocks[class as usize].is_empty()
            || self.entries_used.next_multiple_of(size) + size <= self.entry_limit
    }

    fn block(&mut self, class: u32) -> Option<u32> {
        if let Some(at) = self.free_blocks[class as usize].pop() {
            return Some(at);
        }
        let size = 1usize << class;
        let at = self.entries_used.next_multiple_of(size);
        if at + size > self.entry_limit {
            return None;
        }
        self.entries_used = at + size;
        self.log[at + size - 1][ID] = QUEUE_END;
        Some(at as u32)
    }

    #[inline(never)]
    pub(super) fn make_level(&mut self, locate: usize, side: u32, price: u32) -> Option<u32> {
        let (si, book_side) = (side as usize, locate as u32 * 2 + side);
        if tick(price, side, self.books[locate].fine[si]) < self.books[locate].base[si] {
            self.best(locate, side);
        }
        let t = tick(price, side, self.books[locate].fine[si]);
        let book = self.books[locate];
        if t.wrapping_sub(book.base[si]) >= WINDOW && (t >= book.base[si] || book.bound[si] == 0) {
            self.slide(locate, side, window_below(t));
        }
        if t < self.books[locate].base[si] {
            return self.far_level(book_side, price);
        }
        if !self.books[locate].fine[si] && price % 100 != 0 {
            self.refine(locate, side);
            return self.make_level(locate, side, price);
        }
        let r = rung(book_side, t);
        self.make(r, price)?;
        Some(r as u32)
    }

    #[inline(never)]
    fn far_level(&mut self, book_side: u32, price: u32) -> Option<u32> {
        let slot = off_slot(book_side, price);
        let l = self.levels[slot as usize];
        if l[TAIL] != 0 && l[PRICE] == price {
            return Some(slot);
        }
        if let Some(&level) = self.overflow.get(&overflow_key(book_side, price)) {
            return Some(level);
        }
        let far = &self.far[book_side as usize];
        if far.len() == far.capacity() {
            self.prune(book_side);
        }
        let at = self.block(FIRST_CLASS)?;
        let level = self.place(book_side, price);
        self.levels[level as usize] = [at, at, price, FIRST_CLASS | LISTED];
        Some(level)
    }

    fn place(&mut self, book_side: u32, price: u32) -> u32 {
        let mut level = off_slot(book_side, price);
        if self.levels[level as usize][TAIL] != 0 {
            level = self.spare.pop().unwrap_or_else(|| {
                self.levels_used += 1;
                self.levels_used as u32 - 1
            });
            self.overflow.insert(overflow_key(book_side, price), level);
        }
        self.levels[level as usize] = [0, 0, price, LISTED];
        let far = &mut self.far[book_side as usize];
        let key = price_key(price, book_side & 1);
        if far.last().is_some_and(|e| e.0 > key) {
            self.books[book_side as usize / 2].far_unsorted[book_side as usize & 1] = true;
        }
        far.push((key, level));
        level
    }

    #[cold]
    #[inline(never)]
    fn prune(&mut self, book_side: u32) {
        let mut far = std::mem::take(&mut self.far[book_side as usize]);
        far.retain(|&(_, level)| {
            self.alive(level as usize) || {
                self.free_level(book_side, level);
                false
            }
        });
        let room = far.len() + 4;
        far.reserve(room);
        self.far[book_side as usize] = far;
    }

    pub(super) fn free_level(&mut self, book_side: u32, level: u32) {
        let l = std::mem::take(&mut self.levels[level as usize]);
        if l[TAIL] != 0 {
            self.free_blocks[class(&l) as usize].push(block_start(&l));
        }
        if level >= (RUNGS + OFF_SLOTS) as u32 {
            self.overflow.remove(&overflow_key(book_side, l[PRICE]));
            self.spare.push(level);
        }
    }

    #[cold]
    #[inline(never)]
    fn slide(&mut self, book: usize, side: u32, base: u32) {
        let old = self.books[book].base[side as usize];
        let gone = if base >= old {
            (base - old).min(WINDOW)
        } else {
            WINDOW
        };
        self.sweep(book, side, gone);
        self.books[book].base[side as usize] = base;
    }

    #[cold]
    #[inline(never)]
    fn sweep(&mut self, book: usize, side: u32, gone: u32) {
        let book_side = book as u32 * 2 + side;
        let old = self.books[book].base[side as usize];
        let end = u64::from(old) + u64::from(gone);
        let mut t = u64::from(old);
        while t < end {
            let r = rung(book_side, t as u32);
            let word = self.made[r / 64] >> (r % 64);
            if word == 0 {
                t += 64 - t % 64;
                continue;
            }
            t += u64::from(word.trailing_zeros());
            if t >= end {
                break;
            }
            let r = rung(book_side, t as u32);
            self.listed[r / 64] &= !(1u64 << (r % 64));
            self.made[r / 64] &= !(1u64 << (r % 64));
            self.levels[r][SHAPE] &= !LISTED;
            if self.alive(r) {
                let level = self.place(book_side, self.levels[r][PRICE]);
                self.levels[level as usize] = self.levels[r];
                self.levels[level as usize][SHAPE] |= LISTED;
                self.levels[r] = [0; 4];
            }
            self.levels[r][PRICE] = unreachable_price(r);
            t += 1;
        }
    }

    #[cold]
    #[inline(never)]
    fn refill(&mut self, book: usize, side: u32) {
        let (si, book_side) = (side as usize, book as u32 * 2 + side);
        self.sweep(book, side, WINDOW);
        if std::mem::take(&mut self.books[book].far_unsorted[si]) {
            self.far[book_side as usize].sort_unstable();
        }
        while let Some(&(_, level)) = self.far[book_side as usize].last() {
            if self.alive(level as usize) {
                break;
            }
            self.far[book_side as usize].pop();
            self.free_level(book_side, level);
        }
        let far = &self.far[book_side as usize];
        let b = &mut self.books[book];
        let Some(&(top, _)) = far.last() else {
            b.bound[si] = 0;
            return;
        };
        b.bound[si] = u64::from(top) + 1;
        b.base[si] = window_below(tick(price_key(top, side), side, b.fine[si]));
        let base = b.base[si];
        let off_grid = !b.fine[si]
            && far
                .iter()
                .rev()
                .map(|e| price_key(e.0, side))
                .take_while(|&p| tick(p, side, false) >= base)
                .any(|p| p % 100 != 0);
        if off_grid {
            b.fine[si] = true;
            b.base[si] = window_below(top);
        }
        let (base, fine) = (b.base[si], b.fine[si]);
        while let Some(&(key, level)) = self.far[book_side as usize].last() {
            let t = tick(price_key(key, side), side, fine);
            if t < base {
                break;
            }
            self.far[book_side as usize].pop();
            if !self.alive(level as usize) {
                self.free_level(book_side, level);
                continue;
            }
            let r = rung(book_side, t);
            self.listed[r / 64] |= 1 << (r % 64);
            self.made[r / 64] |= 1 << (r % 64);
            let (moved, old) = (self.levels[level as usize], self.levels[r]);
            self.levels[r] = moved;
            self.levels[r][SHAPE] |= LISTED;
            self.levels[level as usize] = old;
            self.levels[level as usize][PRICE] = moved[PRICE];
            self.free_level(book_side, level);
        }
    }

    #[cold]
    #[inline(never)]
    fn refine(&mut self, book: usize, side: u32) {
        self.sweep(book, side, WINDOW);
        self.books[book].fine[side as usize] = true;
        self.refill(book, side);
    }

    pub(super) fn book_levels(&self, book_side: u32) -> impl Iterator<Item = u32> + '_ {
        let first = rung(book_side, 0) as u32;
        self.far[book_side as usize]
            .iter()
            .map(|&(_, level)| level)
            .chain(first..first + WINDOW)
    }

    pub(super) fn live_entries(&self, level: u32) -> impl Iterator<Item = Entry> + '_ {
        let l = self.levels[level as usize];
        (l[HEAD]..l[TAIL])
            .map(|p| self.log[p as usize])
            .filter(|e| e[QTY] != 0)
    }

    pub(super) fn far_marked_unsorted(&self, book_side: u32) -> bool {
        self.books[book_side as usize / 2].far_unsorted[book_side as usize & 1]
    }

    pub(super) fn made_word(&self, word: usize) -> u64 {
        self.made[word]
    }

    pub(super) fn listed_bit(&self, rung: usize) -> bool {
        self.listed[rung / 64] >> (rung % 64) & 1 == 1
    }

    pub(super) fn release_book(&mut self, book: usize) {
        for side in 0..2 {
            let book_side = book as u32 * 2 + side;
            for (_, level) in std::mem::take(&mut self.far[book_side as usize]) {
                self.free_level(book_side, level);
            }
            let first = rung(book_side, 0);
            for r in first..first + WINDOW as usize {
                let l = std::mem::take(&mut self.levels[r]);
                if l[TAIL] != 0 {
                    self.free_blocks[class(&l) as usize].push(block_start(&l));
                }
            }
            for word in first / 64..(first + WINDOW as usize) / 64 {
                self.listed[word] = 0;
                self.made[word] = 0;
            }
        }
    }
}

fn overflow_key(book_side: u32, price: u32) -> u64 {
    u64::from(book_side) << 32 | u64::from(price)
}
