//! A seeded generator of ITCH 5.0 byte streams that are hostile to an engine that decodes ahead and reorders work.
//! It tracks the true books with a `Replay` to aim each message at the front, middle or back of a queue.
//! docs/testing.md lists the cases; tests/burst.rs proves each one is reached.

use matching_engine::itch::{Locate, decode, message_length};
use matching_engine::replay::{Replay, TAKER_ID_BASE};
use matching_engine::{Event, OrderId, Price, Qty, Side};

pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed ^ 0x6A09_E667_F3BC_C908)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    pub fn below(&mut self, n: u64) -> u64 {
        if n == 0 { 0 } else { self.next_u64() % n }
    }

    pub fn range(&mut self, lo: u64, hi: u64) -> u64 {
        lo + self.below(hi - lo + 1)
    }

    pub fn one_in(&mut self, n: u64) -> bool {
        self.below(n) == 0
    }

    pub fn pick<T: Copy>(&mut self, xs: &[T]) -> T {
        xs[self.below(xs.len() as u64) as usize]
    }
}

pub const IGNORED: &[u8; 13] = b"YLVWKJhPQBINO";

pub const SPECIAL_LOCATES: [Locate; 4] = [0, 16383, 16384, 65535];

pub const EXTREME_PRICES: [Price; 6] = [0, 1, 2, u32::MAX - 2, u32::MAX - 1, u32::MAX];

pub const IGNORED_RUN: u64 = 5_001;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Malformed {
    Empty,
    UnknownType,
    BadLength,
    BadSide,
    BadPrintable,
}

pub struct Feed {
    pub bytes: Vec<u8>,
    pub frames: usize,
}

struct Book {
    locate: Locate,
    base: Price,
    tick: Price,
    symbol: [u8; 8],
}

struct Resting {
    id: OrderId,
    side: Side,
    price: Price,
    qty: Qty,
    level: usize,
    position: usize,
    queue: usize,
}

pub struct Generator {
    rng: Rng,
    fits_tables: bool,
    bytes: Vec<u8>,
    frames: usize,
    clock: u64,
    replay: Replay,
    books: Vec<Book>,
    ids: [u64; 4],
    gone: Vec<(Locate, OrderId)>,
    events: Vec<Event>,
}

pub fn stream(seed: u64) -> Feed {
    let mut g = Generator::new(seed, !seed.is_multiple_of(3));
    let target = g.rng.range(1_500, 3_000) as usize;
    let ignored_run = g.rng.one_in(3);
    let run_at = g.rng.range(100, target as u64 / 2) as usize;
    let mut ran = false;
    while g.frames < target {
        if ignored_run && !ran && g.frames >= run_at {
            g.ignored_run();
            ran = true;
        }
        g.scenario();
    }
    if g.rng.one_in(2) {
        g.truncated_tail();
    }
    g.finish()
}

pub fn giant_sweep(seed: u64, makers: usize) -> Feed {
    let mut g = Generator::new(seed, true);
    g.books.truncate(1);
    let b = 0;
    let locate = g.books[b].locate;
    let base = g.books[b].base;
    let tick = g.books[b].tick;
    g.admin();
    g.trading_action(b, b'T');
    let levels = 300;
    for i in 0..makers {
        let id = g.fresh_id();
        let price = base + tick * (i % levels) as u32;
        g.add(locate, id, false, 1 + (i % 3) as u32, price);
        if i % 997 == 0 {
            g.ignored(locate);
        }
    }
    let id = g.fresh_id();
    g.add(locate, id, true, u32::MAX, base + tick * levels as u32);
    g.delete(locate, id);
    g.finish()
}

impl Generator {
    pub fn new(seed: u64, fits_tables: bool) -> Self {
        let mut rng = Rng::new(seed);
        let special = if fits_tables {
            &SPECIAL_LOCATES[..2]
        } else {
            &SPECIAL_LOCATES[..]
        };
        let count = 1 + (rng.below(4) as usize).min(rng.below(4) as usize + 1);
        let mut books: Vec<Book> = Vec::new();
        while books.len() < count {
            let locate = if rng.one_in(2) {
                rng.pick(special)
            } else {
                rng.range(1, 40) as Locate
            };
            if books.iter().any(|b| b.locate == locate) {
                continue;
            }
            let sub_dollar = rng.one_in(3);
            let (base, tick) = if sub_dollar {
                (rng.range(200, 9_000) as Price, rng.pick(&[1, 1, 5, 10]))
            } else {
                (rng.range(50, 900) as Price * 10_000, 100)
            };
            let mut symbol = *b"        ";
            for (i, c) in format!("S{locate}").bytes().enumerate() {
                symbol[i] = c;
            }
            books.push(Book {
                locate,
                base,
                tick,
                symbol,
            });
        }
        let ids = [
            rng.range(1, 1_000),
            (1 << 29) + rng.below(1 << 20),
            (1 << 32) + rng.below(1 << 20),
            TAKER_ID_BASE - 1 - rng.below(1 << 10),
        ];
        Self {
            rng,
            fits_tables,
            bytes: Vec::new(),
            frames: 0,
            clock: 34_200_000_000_000,
            replay: Replay::new(),
            books,
            ids,
            gone: Vec::new(),
            events: Vec::new(),
        }
    }

    pub fn finish(self) -> Feed {
        Feed {
            bytes: self.bytes,
            frames: self.frames,
        }
    }

    fn scenario(&mut self) {
        match self.rng.below(100) {
            0..=11 => self.quick_remove(),
            12..=19 => self.replace_chain(),
            20..=25 => self.before_add(),
            26..=35 => self.cross_recent(),
            36..=39 => self.sweep(),
            40..=43 => self.deep_queue(),
            44..=49 => self.refill(),
            50..=54 => self.jump(),
            55..=62 => self.id_games(),
            63..=77 => self.execution(),
            78..=85 => self.partial_cancel(),
            86..=89 => self.zero_quantities(),
            90..=95 => self.admin(),
            96 => self.malformed(),
            _ => self.plain_adds(),
        }
    }

    fn book(&mut self) -> usize {
        self.rng.below(self.books.len() as u64) as usize
    }

    fn fresh_id(&mut self) -> OrderId {
        let space = match self.rng.below(20) {
            _ if self.fits_tables => 0,
            0 => 1,
            1 => 2,
            2 => 3,
            _ => 0,
        };
        let id = self.ids[space];
        self.ids[space] = if space == 3 { id - 1 } else { id + 1 };
        id
    }

    fn header(&mut self, kind: u8, locate: Locate) -> Vec<u8> {
        self.clock += self.rng.below(5_000);
        let mut m = vec![kind];
        m.extend_from_slice(&locate.to_be_bytes());
        m.extend_from_slice(&(self.rng.below(1 << 16) as u16).to_be_bytes());
        m.extend_from_slice(&self.clock.to_be_bytes()[2..]);
        m
    }

    fn emit(&mut self, body: Vec<u8>) {
        let len = u16::try_from(body.len()).expect("a frame fits a u16 length");
        self.bytes.extend_from_slice(&len.to_be_bytes());
        self.bytes.extend_from_slice(&body);
        self.frames += 1;
        let Ok(msg) = decode(&body) else { return };
        let locate = msg.header().locate;
        let Ok(applied) = self.replay.apply(&msg) else {
            return;
        };
        self.events.clear();
        self.events.extend_from_slice(applied.events);
        for e in &self.events {
            let id = match *e {
                Event::Filled { id } if id < TAKER_ID_BASE => id,
                Event::Cancelled { id, .. }
                | Event::Reduced {
                    id, remaining: 0, ..
                } => id,
                Event::Replaced { old_id, new_id } if old_id != new_id => old_id,
                _ => continue,
            };
            if self.gone.len() >= 64 {
                self.gone.swap_remove(self.rng.below(64) as usize);
            }
            self.gone.push((locate, id));
        }
    }

    pub fn add(&mut self, locate: Locate, id: OrderId, buy: bool, shares: Qty, price: Price) {
        let mpid = self.rng.one_in(4);
        let mut m = self.header(if mpid { b'F' } else { b'A' }, locate);
        m.extend_from_slice(&id.to_be_bytes());
        m.push(if buy { b'B' } else { b'S' });
        m.extend_from_slice(&shares.to_be_bytes());
        let symbol = self
            .books
            .iter()
            .find(|b| b.locate == locate)
            .map_or(*b"ZZZZ    ", |b| b.symbol);
        m.extend_from_slice(&symbol);
        m.extend_from_slice(&price.to_be_bytes());
        if mpid {
            m.extend_from_slice(b"MPID");
        }
        self.emit(m);
    }

    pub fn delete(&mut self, locate: Locate, id: OrderId) {
        let mut m = self.header(b'D', locate);
        m.extend_from_slice(&id.to_be_bytes());
        self.emit(m);
    }

    pub fn cancel(&mut self, locate: Locate, id: OrderId, shares: Qty) {
        let mut m = self.header(b'X', locate);
        m.extend_from_slice(&id.to_be_bytes());
        m.extend_from_slice(&shares.to_be_bytes());
        self.emit(m);
    }

    pub fn execute(&mut self, locate: Locate, id: OrderId, shares: Qty, price: Option<Price>) {
        let mut m = self.header(if price.is_some() { b'C' } else { b'E' }, locate);
        m.extend_from_slice(&id.to_be_bytes());
        m.extend_from_slice(&shares.to_be_bytes());
        m.extend_from_slice(&self.rng.next_u64().to_be_bytes());
        if let Some(p) = price {
            m.push(if self.rng.one_in(2) { b'Y' } else { b'N' });
            m.extend_from_slice(&p.to_be_bytes());
        }
        self.emit(m);
    }

    pub fn replace(
        &mut self,
        locate: Locate,
        old: OrderId,
        new: OrderId,
        shares: Qty,
        price: Price,
    ) {
        let mut m = self.header(b'U', locate);
        m.extend_from_slice(&old.to_be_bytes());
        m.extend_from_slice(&new.to_be_bytes());
        m.extend_from_slice(&shares.to_be_bytes());
        m.extend_from_slice(&price.to_be_bytes());
        self.emit(m);
    }

    fn ignored(&mut self, locate: Locate) {
        let kind = self.rng.pick(IGNORED);
        let mut m = self.header(kind, locate);
        let len = message_length(kind).expect("a listed type");
        while m.len() < len {
            m.push(self.rng.next_u64() as u8);
        }
        self.emit(m);
    }

    fn filler(&mut self) {
        for _ in 0..self.rng.below(3) {
            match self.rng.below(4) {
                0 => {
                    let b = self.book();
                    let locate = self.books[b].locate;
                    self.ignored(locate);
                }
                1 => self.plain_add(),
                2 => self.execution(),
                _ => self.partial_cancel(),
            }
        }
    }

    fn resting(&self, locate: Locate) -> Vec<Resting> {
        let Some(book) = self.replay.book(locate) else {
            return Vec::new();
        };
        let snapshot = book.snapshot();
        let mut out = Vec::new();
        for (side, levels) in [(Side::Buy, &snapshot.bids), (Side::Sell, &snapshot.asks)] {
            for (level, l) in levels.iter().enumerate() {
                for (position, &(id, qty)) in l.orders.iter().enumerate() {
                    out.push(Resting {
                        id,
                        side,
                        price: l.price,
                        qty,
                        level,
                        position,
                        queue: l.orders.len(),
                    });
                }
            }
        }
        out
    }

    fn pick_resting(&mut self, locate: Locate) -> Option<Resting> {
        let mut all = self.resting(locate);
        if all.is_empty() {
            return None;
        }
        let i = self.rng.below(all.len() as u64) as usize;
        Some(all.swap_remove(i))
    }

    fn best(&self, locate: Locate) -> (Option<Price>, Option<Price>) {
        self.replay
            .book(locate)
            .map_or((None, None), |b| (b.best_bid(), b.best_ask()))
    }

    fn passive_price(&mut self, b: usize, buy: bool) -> Price {
        let Book {
            locate, base, tick, ..
        } = self.books[b];
        let (bid, ask) = self.best(locate);
        let k = self.rng.below(6) as u32 * tick;
        if buy {
            let top = match (bid, ask) {
                (_, Some(a)) if a > tick => {
                    (a - tick).min(bid.unwrap_or(base).saturating_add(tick))
                }
                (_, Some(_)) => return 0,
                (Some(b), None) => b.saturating_add(tick),
                (None, None) => base,
            };
            top.saturating_sub(k)
        } else {
            let bottom = match (bid, ask) {
                (Some(b), _) if b < u32::MAX - tick => {
                    (b + tick).max(ask.unwrap_or(base).saturating_sub(tick))
                }
                (Some(_), _) => return u32::MAX,
                (None, Some(a)) => a.saturating_sub(tick),
                (None, None) => base + tick,
            };
            bottom.saturating_add(k)
        }
    }

    fn shares(&mut self) -> Qty {
        match self.rng.below(10) {
            0 => self.rng.range(1, 3) as Qty,
            1 => self.rng.range(1_000, 50_000) as Qty,
            _ => self.rng.range(1, 30) as Qty * 100,
        }
    }

    fn plain_add(&mut self) {
        let b = self.book();
        let locate = self.books[b].locate;
        let buy = self.rng.one_in(2);
        let price = self.passive_price(b, buy);
        let id = self.fresh_id();
        let shares = self.shares();
        self.add(locate, id, buy, shares, price);
    }

    fn plain_adds(&mut self) {
        for _ in 0..self.rng.range(1, 8) {
            self.plain_add();
        }
    }

    fn quick_remove(&mut self) {
        let b = self.book();
        let locate = self.books[b].locate;
        let buy = self.rng.one_in(2);
        let price = self.passive_price(b, buy);
        let id = self.fresh_id();
        let shares = self.shares();
        self.add(locate, id, buy, shares, price);
        if self.rng.one_in(2) {
            self.filler();
        }
        match self.rng.below(5) {
            0 | 1 => self.delete(locate, id),
            2 => self.cancel(locate, id, shares),
            3 => self.execute(locate, id, shares, None),
            _ => {
                let new = if self.rng.one_in(3) {
                    id
                } else {
                    self.fresh_id()
                };
                let price = self.passive_price(b, buy);
                self.replace(locate, id, new, shares, price);
                if self.rng.one_in(2) {
                    self.delete(locate, new);
                }
            }
        }
    }

    fn replace_chain(&mut self) {
        let b = self.book();
        let locate = self.books[b].locate;
        let buy = self.rng.one_in(2);
        let mut id = self.fresh_id();
        let price = self.passive_price(b, buy);
        let shares = self.shares();
        self.add(locate, id, buy, shares, price);
        for _ in 0..self.rng.range(2, 6) {
            if self.rng.one_in(3) {
                self.filler();
            }
            let new = if self.rng.one_in(3) {
                id
            } else {
                self.fresh_id()
            };
            let price = if self.rng.one_in(4) {
                self.passive_price(b, !buy)
            } else {
                self.passive_price(b, buy)
            };
            let shares = self.shares();
            self.replace(locate, id, new, shares, price);
            id = new;
        }
        if self.rng.one_in(2) {
            self.delete(locate, id);
        }
    }

    fn before_add(&mut self) {
        let b = self.book();
        let locate = self.books[b].locate;
        let id = self.fresh_id();
        let buy = self.rng.one_in(2);
        let price = self.passive_price(b, buy);
        let shares = self.shares();
        match self.rng.below(5) {
            0 => self.delete(locate, id),
            1 => {
                let new = self.fresh_id();
                self.replace(locate, id, new, shares, price);
            }
            2 => self.cancel(locate, id, shares / 2),
            3 => self.execute(locate, id, shares, None),
            _ => self.execute(locate, id, shares, Some(price)),
        }
        if self.rng.one_in(2) {
            self.filler();
        }
        self.add(locate, id, buy, shares, price);
        if self.rng.one_in(2) {
            self.delete(locate, id);
        }
    }

    fn cross_recent(&mut self) {
        let b = self.book();
        let Book { locate, tick, .. } = self.books[b];
        let buy = self.rng.one_in(2);
        let price = self.passive_price(b, buy);
        let id = self.fresh_id();
        let shares = self.shares();
        self.add(locate, id, buy, shares, price);
        match self.rng.below(4) {
            0 => self.delete(locate, id),
            1 => self.cancel(locate, id, shares / 2),
            2 => self.filler(),
            _ => {}
        }
        let through = self.rng.below(3) as u32 * tick;
        let cross = if buy {
            price.saturating_sub(through)
        } else {
            price.saturating_add(through)
        };
        let other = self.fresh_id();
        let qty = if self.rng.one_in(2) {
            shares
        } else {
            self.shares()
        };
        self.add(locate, other, !buy, qty, cross);
    }

    fn sweep(&mut self) {
        let b = self.book();
        let Book { locate, tick, .. } = self.books[b];
        let buy = self.rng.one_in(2);
        let makers = self.rng.range(100, 400);
        let levels = self.rng.range(1, 40) as u32;
        let start = self.passive_price(b, buy);
        let mut total = 0u64;
        let mut worst = start;
        for i in 0..makers {
            let step = (i as u32 % levels) * tick;
            let price = if buy {
                start.saturating_sub(step)
            } else {
                start.saturating_add(step)
            };
            worst = if buy {
                worst.min(price)
            } else {
                worst.max(price)
            };
            let id = self.fresh_id();
            let shares = self.rng.range(1, 300) as Qty;
            total += u64::from(shares);
            self.add(locate, id, buy, shares, price);
            if self.rng.one_in(50) {
                self.ignored(locate);
            }
        }
        let qty = match self.rng.below(3) {
            0 => total.saturating_sub(self.rng.range(1, 50)),
            1 => total,
            _ => total + self.rng.range(1, 500),
        } as Qty;
        let taker = self.fresh_id();
        if self.rng.one_in(3) {
            let price = self.passive_price(b, !buy);
            self.add(locate, taker, !buy, 100, price);
            self.replace(locate, taker, taker, qty.max(1), worst);
        } else {
            self.add(locate, taker, !buy, qty.max(1), worst);
        }
    }

    fn deep_queue(&mut self) {
        let b = self.book();
        let locate = self.books[b].locate;
        let buy = self.rng.one_in(2);
        let price = self.passive_price(b, buy);
        let depth = self.rng.range(150, 350);
        let mut ids = Vec::new();
        for _ in 0..depth {
            let id = self.fresh_id();
            ids.push(id);
            let shares = self.rng.range(1, 500) as Qty;
            self.add(locate, id, buy, shares, price);
        }
        for _ in 0..self.rng.range(10, 30) {
            let side = if buy { Side::Buy } else { Side::Sell };
            let queue: Vec<(OrderId, Qty)> = self
                .resting(locate)
                .into_iter()
                .filter(|r| r.price == price && r.side == side)
                .map(|r| (r.id, r.qty))
                .collect();
            if queue.is_empty() {
                break;
            }
            let at = match self.rng.below(3) {
                0 => 0,
                1 => queue.len() / 2,
                _ => queue.len() - 1,
            };
            let (id, qty) = queue[at];
            let part = self.rng.range(1, u64::from(qty)) as Qty;
            match self.rng.below(6) {
                0 => self.delete(locate, id),
                1 => self.cancel(locate, id, part),
                2 => self.cancel(locate, id, qty),
                3 => self.execute(locate, id, part, None),
                4 => self.execute(locate, id, qty, None),
                _ => {
                    let off = price.wrapping_add(self.rng.range(1, 99) as u32);
                    self.execute(locate, id, qty.min(7), Some(off));
                }
            }
        }
        if self.rng.one_in(2) {
            for id in ids {
                if self.rng.one_in(2) {
                    self.delete(locate, id);
                }
            }
        }
    }

    fn refill(&mut self) {
        let b = self.book();
        let locate = self.books[b].locate;
        let buy = self.rng.one_in(2);
        let price = self.passive_price(b, buy);
        for _ in 0..self.rng.range(3, 6) {
            let mut ids = Vec::new();
            for _ in 0..self.rng.range(1, 5) {
                let id = self.fresh_id();
                let shares = self.shares();
                self.add(locate, id, buy, shares, price);
                ids.push((id, shares));
            }
            for (id, shares) in ids {
                match self.rng.below(3) {
                    0 => self.delete(locate, id),
                    1 => self.cancel(locate, id, shares),
                    _ => self.execute(locate, id, shares, None),
                }
            }
            if self.rng.one_in(3) {
                self.filler();
            }
        }
    }

    fn jump(&mut self) {
        let b = self.book();
        let Book {
            locate, base, tick, ..
        } = self.books[b];
        let buy = self.rng.one_in(2);
        match self.rng.below(4) {
            0 => {
                let price = self.rng.pick(&EXTREME_PRICES);
                let id = self.fresh_id();
                let shares = self.shares();
                self.add(locate, id, buy, shares, price);
                if !self.rng.one_in(4) {
                    self.delete(locate, id);
                }
            }
            1 => {
                let id = self.fresh_id();
                let shares = self.shares();
                let price = if tick == 100 {
                    let p = self.passive_price(b, buy);
                    p.saturating_add(self.rng.range(1, 99) as u32)
                } else {
                    self.rng.range(1, 9_999) as u32
                };
                self.add(locate, id, buy, shares, price);
            }
            _ => {
                let far = self.rng.range(20_000, 60_000) as u32 * tick;
                let away = if buy {
                    base.saturating_sub(far)
                } else {
                    base.saturating_add(far)
                };
                let mut ids = Vec::new();
                for i in 0..self.rng.range(1, 4) {
                    let id = self.fresh_id();
                    let shares = self.shares();
                    self.add(
                        locate,
                        id,
                        buy,
                        shares,
                        away.saturating_add(i as u32 * tick),
                    );
                    ids.push(id);
                }
                let back = self.passive_price(b, buy);
                let id = self.fresh_id();
                let shares = self.shares();
                self.add(locate, id, buy, shares, back);
                for id in ids {
                    if self.rng.one_in(2) {
                        self.delete(locate, id);
                    }
                }
            }
        }
    }

    fn id_games(&mut self) {
        let b = self.book();
        let locate = self.books[b].locate;
        let buy = self.rng.one_in(2);
        let price = self.passive_price(b, buy);
        let shares = self.shares();
        match self.rng.below(8) {
            0 if !self.gone.is_empty() => {
                let (_, id) = self.gone[self.rng.below(self.gone.len() as u64) as usize];
                self.add(locate, id, buy, shares, price);
            }
            1 => {
                if let Some(r) = self.pick_resting(locate) {
                    self.add(locate, r.id, buy, shares, price);
                    if let Some(other) = self.pick_resting(locate)
                        && other.id != r.id
                    {
                        self.replace(locate, r.id, other.id, shares, price);
                    }
                }
            }
            2 if !self.fits_tables => {
                let other = self.book();
                let other_locate = self.books[other].locate;
                if let Some(r) = self.pick_resting(other_locate) {
                    self.add(locate, r.id, buy, shares, price);
                    if self.rng.one_in(2) {
                        self.delete(other_locate, r.id);
                    }
                }
            }
            3 => {
                self.add(locate, 0, buy, shares, price);
                if self.rng.one_in(2) {
                    self.delete(locate, 0);
                }
            }
            4 => {
                let id = TAKER_ID_BASE + self.rng.below(4);
                match self.rng.below(4) {
                    0 => self.add(locate, id, buy, shares, price),
                    1 => {
                        if let Some(r) = self.pick_resting(locate) {
                            self.replace(locate, r.id, id, shares, price);
                        }
                    }
                    2 => self.delete(locate, id),
                    _ => self.execute(locate, id, shares, None),
                }
            }
            5 if !self.fits_tables => {
                let near = self.rng.below(100);
                let id = self.rng.pick(&[
                    (1 << 29) + near,
                    (1 << 32) + near,
                    TAKER_ID_BASE - 1,
                    u64::from(u32::MAX),
                ]);
                self.add(locate, id, buy, shares, price);
            }
            _ => {
                let id = self.fresh_id();
                self.add(locate, id, buy, shares, price);
                self.add(locate, id, !buy, shares, price);
            }
        }
    }

    fn execution(&mut self) {
        let b = self.book();
        let locate = self.books[b].locate;
        let pick = self.pick_target(locate);
        let Some((id, qty, price)) = pick else {
            let id = self.fresh_id();
            let shares = self.shares();
            self.execute(locate, id, shares, None);
            return;
        };
        let shares = self.amount(qty);
        let with_price = match self.rng.below(4) {
            0 => Some(price),
            1 => Some(price.wrapping_add(self.rng.range(1, 300) as u32)),
            _ => None,
        };
        self.execute(locate, id, shares, with_price);
    }

    fn partial_cancel(&mut self) {
        let b = self.book();
        let locate = self.books[b].locate;
        match self.pick_target(locate) {
            Some((id, qty, _)) => {
                let shares = self.amount(qty);
                self.cancel(locate, id, shares);
            }
            None => {
                let id = self.fresh_id();
                self.cancel(locate, id, 100);
            }
        }
    }

    fn pick_target(&mut self, locate: Locate) -> Option<(OrderId, Qty, Price)> {
        let all = self.resting(locate);
        let choice = self.rng.below(5);
        let found = match choice {
            0 => all.iter().find(|r| r.level == 0 && r.position == 0),
            1 => all.iter().find(|r| r.level == 0 && r.position > 0),
            2 => all.iter().find(|r| r.level > 0),
            3 => {
                if !self.gone.is_empty() && self.rng.one_in(2) {
                    let (_, id) = self.gone[self.rng.below(self.gone.len() as u64) as usize];
                    return Some((id, 100, 0));
                }
                return Some((self.fresh_id(), 100, 0));
            }
            _ => all
                .iter()
                .filter(|r| r.queue > 2 && r.position > 0 && r.position + 1 < r.queue)
                .nth(self.rng.below(3) as usize),
        };
        found
            .or_else(|| all.first())
            .map(|r| (r.id, r.qty, r.price))
    }

    fn amount(&mut self, qty: Qty) -> Qty {
        match self.rng.below(8) {
            0 => 0,
            1 => qty.saturating_add(self.rng.range(1, 100) as u32),
            2 | 3 => qty,
            _ if qty > 1 => self.rng.range(1, u64::from(qty) - 1) as Qty,
            _ => qty,
        }
    }

    fn zero_quantities(&mut self) {
        let b = self.book();
        let locate = self.books[b].locate;
        let buy = self.rng.one_in(2);
        let price = self.passive_price(b, buy);
        match self.rng.below(4) {
            0 => {
                let id = self.fresh_id();
                self.add(locate, id, buy, 0, price);
            }
            1 => {
                if let Some(r) = self.pick_resting(locate) {
                    let new = self.fresh_id();
                    self.replace(locate, r.id, new, 0, price);
                }
            }
            2 => {
                if let Some(r) = self.pick_resting(locate) {
                    self.cancel(locate, r.id, 0);
                }
            }
            _ => {
                if let Some(r) = self.pick_resting(locate) {
                    self.execute(locate, r.id, 0, None);
                }
            }
        }
    }

    fn admin(&mut self) {
        let b = self.book();
        let Book { locate, symbol, .. } = self.books[b];
        match self.rng.below(5) {
            0 => {
                let mut m = self.header(b'R', locate);
                m.extend_from_slice(&symbol);
                m.extend_from_slice(b"QN");
                m.extend_from_slice(&100u32.to_be_bytes());
                m.extend_from_slice(b"NCZ PNN1N");
                m.extend_from_slice(&0u32.to_be_bytes());
                m.push(b'N');
                self.emit(m);
            }
            1 | 2 => {
                let state = self.rng.pick(b"HPQTTTX");
                self.trading_action(b, state);
            }
            3 => {
                let event = self.rng.pick(b"OSQMEC");
                let mut m = self.header(b'S', 0);
                m.push(event);
                self.emit(m);
            }
            _ => {
                for _ in 0..self.rng.range(1, 20) {
                    self.ignored(locate);
                }
            }
        }
    }

    fn trading_action(&mut self, b: usize, state: u8) {
        let Book { locate, symbol, .. } = self.books[b];
        let mut m = self.header(b'H', locate);
        m.extend_from_slice(&symbol);
        m.push(state);
        m.push(b' ');
        m.extend_from_slice(b"IPO1");
        self.emit(m);
    }

    fn ignored_run(&mut self) {
        let b = self.book();
        let locate = self.books[b].locate;
        for _ in 0..IGNORED_RUN + self.rng.below(300) {
            self.ignored(locate);
        }
    }

    fn malformed(&mut self) {
        let kind = self.rng.pick(&[
            Malformed::Empty,
            Malformed::UnknownType,
            Malformed::BadLength,
            Malformed::BadSide,
            Malformed::BadPrintable,
        ]);
        self.emit_malformed(kind);
    }

    pub fn emit_malformed(&mut self, kind: Malformed) {
        let b = self.book();
        let locate = self.books[b].locate;
        let body = match kind {
            Malformed::Empty => Vec::new(),
            Malformed::UnknownType => {
                let t = self.rng.pick(b"Zaz\x00\xffGT");
                let mut m = self.header(t, locate);
                m.truncate(self.rng.range(1, 11) as usize);
                m
            }
            Malformed::BadLength => {
                let t = self.rng.pick(b"ADUEXCFSRHYP");
                let len = message_length(t).expect("a listed type");
                let mut m = self.header(t, locate);
                let want = if self.rng.one_in(2) { len + 1 } else { len - 1 };
                m.resize(want, 0);
                m
            }
            Malformed::BadSide => {
                let mut m = self.header(b'A', locate);
                m.extend_from_slice(&self.fresh_id().to_be_bytes());
                m.push(b'X');
                m.extend_from_slice(&100u32.to_be_bytes());
                m.extend_from_slice(b"TEST    ");
                m.extend_from_slice(&1_000u32.to_be_bytes());
                m
            }
            Malformed::BadPrintable => {
                let mut m = self.header(b'C', locate);
                m.resize(31, 0);
                m.push(b'Z');
                m.resize(36, 0);
                m
            }
        };
        self.emit(body);
    }

    fn truncated_tail(&mut self) {
        let b = self.book();
        let locate = self.books[b].locate;
        let mut m = self.header(b'A', locate);
        m.resize(36, 0);
        self.bytes.extend_from_slice(&36u16.to_be_bytes());
        let keep = self.rng.below(36) as usize;
        self.bytes.extend_from_slice(&m[..keep]);
    }
}
