//! The burst engine: replays slices of an ITCH 5.0 stream through every book at once, with the results of `Replay`.
//! Groups of messages run adds and cancels on a fast path; a message it refuses runs alone on the exact path.

mod fast;
mod group;
mod inspect;
mod ladder;
mod matching;
mod record;
mod table;
mod warm;

use std::fmt;

use group::{ADD, Cursor, FAULT, FRAME_READ, Group, PAIR, SLOW, assumed_events, uncount};
use ladder::{ENTRIES, LEVELS, Ladder};
pub use record::Record;

use crate::itch::{self, ItchError, Locate, Message, Symbol};
use crate::replay::{Ledger, ReplayBook, ReplayError, Stats};
use crate::{Command, Event, Snapshot};

const STAGES: usize = 4;
const BATCH: usize = 64;
const SHORT_SLICE: usize = 2 * FRAME_READ;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BurstError {
    pub offset: usize,
    pub cause: Cause,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Cause {
    Frame(ItchError),
    Replay(ReplayError),
}

impl fmt::Display for BurstError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.cause {
            Cause::Frame(e) => write!(f, "frame at byte {}: {e}", self.offset),
            Cause::Replay(e) => write!(f, "message at byte {}: {e}", self.offset),
        }
    }
}

impl std::error::Error for BurstError {}

pub struct Burst {
    ladder: Ladder,
    ledger: Ledger,
    records: Vec<Record>,
    events: Vec<Event>,
    ring: Vec<Group>,
    seq: u32,
}

struct Stop {
    delivered: usize,
    error: BurstError,
}

impl Default for Burst {
    fn default() -> Self {
        Self::new()
    }
}

impl Burst {
    pub fn new() -> Self {
        if cfg!(not(target_pointer_width = "64")) {
            panic!("Burst needs a 64-bit target");
        }
        Self::with_ladder(Ladder::new(ENTRIES, LEVELS))
    }

    #[cfg(any(test, feature = "internals"))]
    pub fn with_limits(entries: usize, extra_levels: usize) -> Self {
        Self::with_ladder(Ladder::new(entries, extra_levels))
    }

    fn with_ladder(ladder: Ladder) -> Self {
        Self {
            ladder,
            ledger: Ledger::new(),
            records: Vec::new(),
            events: Vec::new(),
            ring: Vec::new(),
            seq: 0,
        }
    }

    pub fn run<F: FnMut(&[Record])>(
        &mut self,
        data: &[u8],
        mut sink: F,
    ) -> Result<usize, BurstError> {
        if data.len() <= SHORT_SLICE {
            return self.run_each_alone(data, sink);
        }
        let mut ring = std::mem::take(&mut self.ring);
        ring.resize_with(STAGES, Group::new);
        let used = self.run_groups(data, &mut ring, &mut sink);
        self.ring = ring;
        used
    }

    fn run_each_alone<F: FnMut(&[Record])>(
        &mut self,
        data: &[u8],
        mut sink: F,
    ) -> Result<usize, BurstError> {
        let (mut offset, mut message) = (0, 0);
        while let Some(length) = data.get(offset..).and_then(|rest| rest.first_chunk()) {
            let next = offset + 2 + usize::from(u16::from_be_bytes(*length));
            if next > data.len() {
                break;
            }
            let produced = self
                .run_exact(data, offset, message, 0)
                .map_err(|cause| BurstError { offset, cause })?;
            if produced > 0 {
                sink(&self.records[..produced]);
            }
            offset = next;
            message += 1;
        }
        Ok(offset)
    }

    fn run_groups<F: FnMut(&[Record])>(
        &mut self,
        data: &[u8],
        ring: &mut [Group],
        sink: &mut F,
    ) -> Result<usize, BurstError> {
        for group in ring.iter_mut() {
            group.clear();
        }
        let mut cursor = Cursor::default();
        let mut last = usize::MAX;
        let mut g = 0;
        loop {
            if cursor.done {
                ring[g % STAGES].clear();
            } else {
                let stats = &mut self.ledger.stats;
                ring[g % STAGES].fill(data, &mut cursor, &self.ladder, stats);
                if cursor.done {
                    last = g;
                }
            }
            self.ladder.warm(ring, g);
            if g + 1 >= STAGES {
                let executed = self.execute(&ring[(g + 1) % STAGES], data);
                let count = match &executed {
                    Ok(count) => *count,
                    Err(stop) => stop.delivered,
                };
                if count > 0 {
                    sink(&self.records[..count]);
                }
                if let Err(stop) = executed {
                    self.uncount_after(data, stop.error.offset, cursor.counted);
                    return Err(stop.error);
                }
                if g + 1 - STAGES == last {
                    return Ok(cursor.offset);
                }
            }
            g += 1;
        }
    }

    pub fn apply(&mut self, locate: Locate, command: Command, events: &mut Vec<Event>) {
        self.ladder.exact(locate).apply(command, events);
    }

    pub fn set_matching(&mut self, locate: Locate, on: bool) {
        self.ladder.exact(locate).set_matching(on);
    }

    pub fn stats(&self) -> &Stats {
        &self.ledger.stats
    }

    pub fn symbol(&self, locate: Locate) -> Option<Symbol> {
        self.ledger.symbol(locate)
    }

    pub fn trading_state(&self, locate: Locate) -> Option<u8> {
        self.ledger.trading_state(locate)
    }

    pub fn diverged(&self, locate: Locate) -> bool {
        self.ledger.diverged(locate)
    }

    pub fn snapshot(&self, locate: Locate) -> Snapshot {
        self.ladder.snapshot(locate)
    }

    pub fn check_invariants(&self) -> Result<(), String> {
        self.ladder.check_invariants()
    }

    #[inline(never)]
    fn execute(&mut self, group: &Group, data: &[u8]) -> Result<usize, Stop> {
        self.seq = self.seq.wrapping_add(64);
        let (mut adds, mut outs, mut slows, mut base) = (0usize, 0usize, 0usize, 0usize);
        let (seq, first_message) = (self.seq, group.first_message);
        loop {
            self.reserve_records(base + BATCH);
            let first_add = adds;
            let ladder = &mut self.ladder;
            let Some(records) = self.records[base..].first_chunk_mut::<BATCH>() else {
                unreachable!("a whole batch was reserved");
            };
            let mut cut = usize::from(group.slows[slows]);
            (adds, cut) = ladder.put_until(group, adds, cut, seq, records);
            (outs, cut) = ladder.take_out_until(group, outs, cut, seq, records);
            while adds > first_add && usize::from(group.adds[adds - 1]) >= cut {
                adds -= 1;
                ladder.undo_add(&group.cmds[usize::from(group.adds[adds])]);
            }
            if cut == group.len {
                return Ok(base + group.events);
            }
            let cmd = group.cmds[cut];
            let events_before = usize::from(cmd.events_before);
            let at = base + events_before;
            let offset = group.start + cmd.offset as usize;
            let mut assumed = 0;
            if cmd.op & FAULT == 0 {
                let kind = data.get(offset + 2).copied().unwrap_or_default();
                uncount(&mut self.ledger.stats, kind);
                assumed = assumed_events(kind);
            }
            let message = first_message.wrapping_add(u32::from(cmd.message));
            let produced = self
                .run_exact(data, offset, message, at)
                .map_err(|cause| Stop {
                    delivered: at,
                    error: BurstError { offset, cause },
                })?;
            base = at + produced - events_before - assumed;
            slows += usize::from(cmd.op & SLOW != 0);
            outs += usize::from(usize::from(group.outs[outs]) == cut);
            adds += usize::from(cmd.op == ADD || cmd.op == PAIR);
        }
    }

    #[inline(never)]
    fn run_exact(
        &mut self,
        data: &[u8],
        offset: usize,
        message: u32,
        at: usize,
    ) -> Result<usize, Cause> {
        let msg = decode_frame(data, offset).map_err(Cause::Frame)?;
        let locate = msg.header().locate;
        self.events.clear();
        let ladder = &mut self.ladder;
        self.ledger
            .apply(&msg, &mut self.events, || ladder.exact(locate))
            .map_err(Cause::Replay)?;
        let produced = self.events.len();
        self.reserve_records(at + produced);
        for (record, &event) in self.records[at..].iter_mut().zip(&self.events) {
            *record = Record::from_event(event, locate, message);
        }
        Ok(produced)
    }

    fn reserve_records(&mut self, count: usize) {
        if self.records.len() < count {
            self.records.resize(count, Record::default());
        }
    }

    #[cold]
    fn uncount_after(&mut self, data: &[u8], failed: usize, counted: usize) {
        let mut offset = failed;
        while let Ok(Some((body, used))) =
            itch::split_frame(data.get(offset..counted).unwrap_or_default())
        {
            if offset != failed
                && let Some(&kind) = body.first()
            {
                uncount(&mut self.ledger.stats, kind);
            }
            offset += used;
        }
    }
}

fn decode_frame(data: &[u8], offset: usize) -> Result<Message, ItchError> {
    match itch::split_frame(data.get(offset..).unwrap_or_default())? {
        Some((body, _)) => itch::decode(body),
        None => Err(ItchError::Empty),
    }
}

#[cfg(all(test, target_pointer_width = "64"))]
mod tests {
    use super::Burst;
    use super::ladder::off_slot;
    use crate::itch::Frames;
    use crate::replay::Replay;

    struct Stream {
        bytes: Vec<u8>,
        seed: u64,
    }

    impl Stream {
        fn next(&mut self, below: u64) -> u64 {
            self.seed ^= self.seed << 13;
            self.seed ^= self.seed >> 7;
            self.seed ^= self.seed << 17;
            self.seed % below
        }

        fn frame(&mut self, kind: u8, locate: u16, fields: &[&[u8]]) {
            let body_len: usize = 11 + fields.iter().map(|f| f.len()).sum::<usize>();
            self.bytes
                .extend_from_slice(&(body_len as u16).to_be_bytes());
            self.bytes.push(kind);
            self.bytes.extend_from_slice(&locate.to_be_bytes());
            self.bytes.extend_from_slice(&[0; 8]);
            for field in fields {
                self.bytes.extend_from_slice(field);
            }
        }
    }

    fn stream(seed: u64, messages: usize, halts: bool) -> Vec<u8> {
        let mut s = Stream {
            bytes: Vec::new(),
            seed,
        };
        let mut ids: Vec<(u16, u64)> = Vec::new();
        for n in 0..messages as u64 {
            let locate = [1, 2, 3, 20_000][s.next(4) as usize];
            if halts && s.next(40) == 0 {
                let state = b"HPQTT"[s.next(5) as usize];
                s.frame(b'H', locate, &[b"TEST    ", &[state, b' '], b"IPO1"]);
                continue;
            }
            let pick = s.next(10);
            if pick < 5 || ids.is_empty() {
                let id = if s.next(20) == 0 {
                    (1 << 29) + n
                } else {
                    n + 1
                };
                let side = if s.next(2) == 0 { b'B' } else { b'S' };
                let price = (10_000 + s.next(400)) as u32;
                let shares = (1 + s.next(300)) as u32;
                s.frame(
                    b'A',
                    locate,
                    &[
                        &id.to_be_bytes(),
                        &[side],
                        &shares.to_be_bytes(),
                        b"TEST    ",
                        &price.to_be_bytes(),
                    ],
                );
                ids.push((locate, id));
                continue;
            }
            let (owner, id) = ids[s.next(ids.len() as u64) as usize];
            let locate = if s.next(30) == 0 { locate } else { owner };
            match pick {
                5 | 6 => s.frame(b'D', locate, &[&id.to_be_bytes()]),
                7 => {
                    let shares = (1 + s.next(200)) as u32;
                    s.frame(
                        b'E',
                        locate,
                        &[&id.to_be_bytes(), &shares.to_be_bytes(), &n.to_be_bytes()],
                    );
                }
                _ => {
                    let price = (10_000 + s.next(400)) as u32;
                    let shares = (1 + s.next(300)) as u32;
                    let new_id = 1_000_000 + n;
                    s.frame(
                        b'U',
                        locate,
                        &[
                            &id.to_be_bytes(),
                            &new_id.to_be_bytes(),
                            &shares.to_be_bytes(),
                            &price.to_be_bytes(),
                        ],
                    );
                    ids.push((locate, new_id));
                }
            }
        }
        s.bytes
    }

    fn colliding_prices(book_side: u32, pairs: usize) -> Vec<u32> {
        let same_slot = |a, b| off_slot(book_side, a) == off_slot(book_side, b);
        let apart = (1..80_000_000)
            .find(|d| (1..=20).all(|price| same_slot(price * 100, price * 100 + d)))
            .expect("some distance keeps the slot");
        (1..=pairs as u32)
            .flat_map(|n| [n * 100, n * 100 + apart])
            .collect()
    }

    fn colliding_stream(seed: u64, messages: u64) -> Vec<u8> {
        let mut s = Stream {
            bytes: Vec::new(),
            seed,
        };
        let prices = colliding_prices(2, 4);
        let mut ids = Vec::new();
        add_order(&mut s, 1, b'B', 900_000_000);
        for id in 2..messages {
            if s.next(5) < 3 {
                let price = prices[s.next(prices.len() as u64) as usize];
                add_order(&mut s, id, b'B', price);
                ids.push(id);
            } else if !ids.is_empty() {
                let at = s.next(ids.len() as u64) as usize;
                let gone = ids.swap_remove(at);
                s.frame(b'D', 1, &[&gone.to_be_bytes()]);
            }
            if id == messages / 2 {
                s.frame(b'D', 1, &[&1u64.to_be_bytes()]);
            }
        }
        s.bytes
    }

    #[test]
    fn colliding_levels_off_the_window_give_the_results_of_replay() {
        for seed in [3, 5, 9] {
            check(&colliding_stream(seed, 4_000), Burst::new());
        }
    }

    #[test]
    fn full_tables_give_the_results_of_replay() {
        for (seed, entries, extra_levels) in
            [(7, 64, 0), (11, 1 << 12, 4_110), (13, 1 << 14, 4_200)]
        {
            check(
                &stream(seed, 6_000, false),
                Burst::with_limits(entries, extra_levels),
            );
        }
        for seed in 41..45 {
            for entries in [200, 300, 600, 1_500, 5_000] {
                let few_levels = |s: &mut Stream, side: u8| {
                    let step = s.next(4) as u32 * 100;
                    if side == b'B' {
                        10_000 - step
                    } else {
                        10_100 + step
                    }
                };
                let data = deep_stream(seed, 6_000, few_levels);
                check(&data, Burst::with_limits(entries, 4_104));
            }
        }
    }

    #[test]
    fn halted_and_crossed_books_give_the_results_of_replay() {
        for seed in [17, 19, 23] {
            check(&stream(seed, 8_000, true), Burst::new());
            check(&stream(seed, 8_000, true), Burst::with_limits(64, 0));
        }
    }

    fn add_order(s: &mut Stream, id: u64, side: u8, price: u32) {
        let fields: [&[u8]; 5] = [
            &id.to_be_bytes(),
            &[side],
            &100u32.to_be_bytes(),
            b"TEST    ",
            &price.to_be_bytes(),
        ];
        s.frame(b'A', 1, &fields);
    }

    fn wide_stream(
        seed: u64,
        messages: usize,
        mut price: impl FnMut(&mut Stream, u8) -> u32,
    ) -> Vec<u8> {
        let mut s = Stream {
            bytes: Vec::new(),
            seed,
        };
        for _ in 0..messages {
            let (id, new_id) = (s.next(60), s.next(60));
            let side = if s.next(2) == 0 { b'B' } else { b'S' };
            let price = price(&mut s, side);
            match s.next(10) {
                0..=4 => add_order(&mut s, id, side, price),
                5 | 6 => s.frame(b'D', 1, &[&id.to_be_bytes()]),
                _ => {
                    let shares = 50u32.to_be_bytes();
                    let (id, new_id) = (id.to_be_bytes(), new_id.to_be_bytes());
                    s.frame(b'U', 1, &[&id, &new_id, &shares, &price.to_be_bytes()]);
                }
            }
        }
        s.bytes
    }

    fn deep_stream(seed: u64, messages: u64, price: impl Fn(&mut Stream, u8) -> u32) -> Vec<u8> {
        let mut s = Stream {
            bytes: Vec::new(),
            seed,
        };
        for id in 1..messages {
            if s.next(10) < 7 {
                let side = if s.next(2) == 0 { b'B' } else { b'S' };
                let price = price(&mut s, side);
                add_order(&mut s, id, side, price);
            } else {
                let gone = s.next(id);
                s.frame(b'D', 1, &[&gone.to_be_bytes()]);
            }
        }
        s.bytes
    }

    #[test]
    fn prices_across_many_windows_give_the_results_of_replay() {
        for seed in 21..27 {
            for base in [0, 1_000_000, 2_147_000_000] {
                let spread = |s: &mut Stream, side: u8| {
                    let cents = base + s.next(3_000) as u32 * 100;
                    let price = if s.next(400) == 0 {
                        cents + s.next(100) as u32
                    } else {
                        cents
                    };
                    if side == b'B' {
                        price
                    } else {
                        price.saturating_add(1 << 31)
                    }
                };
                check(&wide_stream(seed, 3_000, spread), Burst::new());
            }
        }
    }

    #[test]
    fn the_smallest_and_largest_prices_give_the_results_of_replay() {
        for seed in 31..37 {
            for near in [200, 2_000] {
                let extremes = |s: &mut Stream, _: u8| {
                    let from_end = s.next(near) as u32;
                    if s.next(2) == 0 {
                        from_end
                    } else {
                        u32::MAX - from_end
                    }
                };
                check(&wide_stream(seed, 3_000, extremes), Burst::new());
                let one_side = |s: &mut Stream, side: u8| {
                    let from_end = s.next(near) as u32;
                    if side == b'B' {
                        from_end
                    } else {
                        u32::MAX - from_end
                    }
                };
                check(&wide_stream(seed, 3_000, one_side), Burst::new());
            }
        }
    }

    #[test]
    fn off_cent_prices_entering_the_window_give_the_results_of_replay() {
        for (side, top) in [(b'B', 900_000_000), (b'S', 100)] {
            let mut s = Stream {
                bytes: Vec::new(),
                seed: 1,
            };
            add_order(&mut s, 1, side, top);
            add_order(&mut s, 2, side, 1_000_050);
            s.frame(b'D', 1, &[&1u64.to_be_bytes()]);
            add_order(
                &mut s,
                3,
                side ^ b'B' ^ b'S',
                top.midpoint(1_000_000) + 100_000,
            );
            s.frame(b'D', 1, &[&3u64.to_be_bytes()]);
            for (id, price) in (4..).zip([1_000_000, 1_000_099, 1_000_050, 1_000_000]) {
                add_order(&mut s, id, side, price);
            }
            check(&s.bytes, Burst::new());
        }
    }

    #[test]
    fn prices_at_the_edges_of_a_window_give_the_results_of_replay() {
        for (side, tick) in [(b'B', 1), (b'B', 100), (b'S', -1), (b'S', -100)] {
            for top in [255, 256] {
                for jump in [1023, 1024, 1025, 2048] {
                    let mut s = Stream {
                        bytes: Vec::new(),
                        seed: 1,
                    };
                    for (id, at) in (1..).zip([0, top, top + jump, top + jump - 1024, 3]) {
                        let start = if tick % 100 == 0 {
                            1_000_000
                        } else {
                            1_000_007
                        };
                        add_order(&mut s, id, side, (start + tick * at) as u32);
                    }
                    check(&s.bytes, Burst::new());
                }
            }
        }
    }

    fn check(data: &[u8], mut burst: Burst) {
        let mut records = Vec::new();
        let used = burst
            .run(data, |batch| records.extend_from_slice(batch))
            .expect("the stream is valid");
        assert_eq!(used, data.len());
        let mut replay = Replay::new();
        let mut want = Vec::new();
        for (index, frame) in Frames::new(data).enumerate() {
            let msg = frame.expect("the stream is valid");
            let applied = replay.apply(&msg).expect("the stream is valid");
            want.extend(
                applied
                    .events
                    .iter()
                    .map(|&e| (index as u32, applied.locate, e)),
            );
        }
        let got: Vec<_> = records
            .iter()
            .map(|r| (r.message(), r.locate(), r.event()))
            .collect();
        assert_eq!(got, want);
        assert_eq!(
            format!("{:?}", burst.stats()),
            format!("{:?}", replay.stats())
        );
        for locate in [1, 2, 3, 20_000] {
            let book = replay.book(locate).map(|book| book.snapshot());
            assert_eq!(
                burst.snapshot(locate),
                book.unwrap_or_default(),
                "locate {locate}"
            );
        }
        burst.check_invariants().expect("the tables are consistent");
    }
}
