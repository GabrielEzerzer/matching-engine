//! The burst engine: replays whole slices of an ITCH 5.0 stream through every book at once, with the results of `Replay`.
//! Groups of messages run their adds and cancels on a fast path; a message the fast path refuses runs alone on the exact path.

mod fast;
mod group;
mod inspect;
mod ladder;
mod matching;
mod record;
mod table;
mod warm;

use std::fmt;

use group::{ADD, Cursor, FAULT, Group, PAIR, SLOW, is_book_kind, uncount};
use ladder::{ENTRIES, LEVELS, Ladder};
pub use record::Record;

use crate::itch::{self, ItchError, Locate, Message, Symbol};
use crate::replay::{Ledger, ReplayBook, ReplayError, Stats};
use crate::{Command, Event, Snapshot};

const STAGES: usize = 4;
const RECORD_SLACK: usize = 2;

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
    seq: u32,
}

struct Stop {
    delivered: usize,
    message: u16,
    error: BurstError,
}

impl Default for Burst {
    fn default() -> Self {
        Self::new()
    }
}

impl Burst {
    pub fn new() -> Self {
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
            seq: 0,
        }
    }

    pub fn run<F: FnMut(&[Record])>(
        &mut self,
        data: &[u8],
        mut sink: F,
    ) -> Result<usize, BurstError> {
        let mut ring: [Group; STAGES] = std::array::from_fn(|_| Group::new());
        let mut cursor = Cursor {
            offset: 0,
            message: 0,
            done: false,
        };
        let mut last = usize::MAX;
        let mut g = 0;
        loop {
            if cursor.done {
                ring[g % STAGES].clear();
            } else {
                ring[g % STAGES].fill(data, &mut cursor, &self.ladder);
                if cursor.done {
                    last = g;
                }
            }
            self.ladder.warm(&mut ring, g);
            if g + 1 >= STAGES {
                let group = &ring[(g + 1) % STAGES];
                match self.execute(group, data) {
                    Ok(count) if count > 0 => sink(&self.records[..count]),
                    Ok(_) => {}
                    Err(stop) => {
                        if stop.delivered > 0 {
                            sink(&self.records[..stop.delivered]);
                        }
                        self.uncount_rest(group, data, &stop);
                        return Err(stop.error);
                    }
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
        group.count(&mut self.ledger.stats);
        self.reserve_records(group.events);
        let (mut adds, mut outs, mut slows, mut base) = (0usize, 0usize, 0usize, 0usize);
        let (seq, first_message) = (self.seq, group.first_message);
        loop {
            let mut cut = usize::from(group.slows[slows]);
            let first_add = adds;
            let ladder = &mut self.ladder;
            let records = &mut self.records[base..];
            while usize::from(group.adds[adds]) < cut {
                let k = usize::from(group.adds[adds]);
                let cmd = &group.cmds[k];
                let at = usize::from(cmd.events_before);
                let message = first_message.wrapping_add(u32::from(cmd.message));
                if !ladder.put(cmd, seq.wrapping_add(k as u32), records, at, message) {
                    cut = k - usize::from(cmd.op == ADD | PAIR);
                    break;
                }
                adds += 1;
            }
            while usize::from(group.outs[outs]) < cut {
                let k = usize::from(group.outs[outs]);
                let cmd = &group.cmds[k];
                let at = usize::from(cmd.events_before);
                let message = first_message.wrapping_add(u32::from(cmd.message));
                if !ladder.take_out(cmd, seq.wrapping_add(k as u32), records, at, message) {
                    cut = k;
                    break;
                }
                outs += 1;
            }
            while adds > first_add && usize::from(group.adds[adds - 1]) >= cut {
                adds -= 1;
                ladder.undo_add(&group.cmds[usize::from(group.adds[adds])]);
            }
            if cut == group.len {
                return Ok(base + group.events);
            }
            let cmd = group.cmds[cut];
            let at = base + usize::from(cmd.events_before);
            let (produced, assumed) =
                self.run_exact(group, cmd.op, cmd.offset, cmd.message, data, at)?;
            base = at + produced - usize::from(cmd.events_before) - assumed;
            self.reserve_records(base + group.events);
            slows += usize::from(cmd.op & SLOW != 0);
            outs += usize::from(usize::from(group.outs[outs]) == cut);
            adds += usize::from(cmd.op == ADD || cmd.op == PAIR);
        }
    }

    #[inline(never)]
    fn run_exact(
        &mut self,
        group: &Group,
        op: u8,
        offset: u32,
        message: u16,
        data: &[u8],
        at: usize,
    ) -> Result<(usize, usize), Stop> {
        let offset = group.start + offset as usize;
        let precounted = op & FAULT == 0;
        let kind = data.get(offset + 2).copied().unwrap_or(0);
        let assumed = usize::from(precounted && is_book_kind(kind));
        if precounted {
            uncount(&mut self.ledger.stats, kind);
        }
        let stop = |cause| Stop {
            delivered: at,
            message,
            error: BurstError { offset, cause },
        };
        let decoded = decode_frame(data, offset);
        let msg = match &decoded {
            Ok(msg) => msg,
            Err(error) => return Err(stop(Cause::Frame(*error))),
        };
        let locate = msg.header().locate;
        self.events.clear();
        let ladder = &mut self.ladder;
        if let Err(error) = self
            .ledger
            .apply(msg, &mut self.events, || ladder.exact(locate))
        {
            return Err(stop(Cause::Replay(error)));
        }
        self.reserve_records(at + self.events.len());
        let index = group.first_message.wrapping_add(u32::from(message));
        for (i, &event) in self.events.iter().enumerate() {
            self.records[at + i] = Record::from_event(event, locate, index);
        }
        Ok((self.events.len(), assumed))
    }

    fn reserve_records(&mut self, count: usize) {
        if self.records.len() < count + RECORD_SLACK {
            self.records.resize(count + RECORD_SLACK, Record::default());
        }
    }

    #[cold]
    fn uncount_rest(&mut self, group: &Group, data: &[u8], stop: &Stop) {
        let precounted_end = group.messages - u32::from(group.ends_in_fault);
        let (mut offset, mut message) = (stop.error.offset, u32::from(stop.message));
        loop {
            let Ok(Some((_, used))) = itch::split_frame(data.get(offset..).unwrap_or_default())
            else {
                return;
            };
            offset += used;
            message += 1;
            let Some(&kind) = data.get(offset + 2) else {
                return;
            };
            if message >= precounted_end {
                return;
            }
            uncount(&mut self.ledger.stats, kind);
        }
    }
}

fn decode_frame(data: &[u8], offset: usize) -> Result<Message, ItchError> {
    match itch::split_frame(data.get(offset..).unwrap_or_default())? {
        Some((body, _)) => itch::decode(body),
        None => Err(ItchError::Empty),
    }
}

#[cfg(test)]
mod tests {
    use super::Burst;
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

    fn stream(seed: u64, messages: usize) -> Vec<u8> {
        let mut s = Stream {
            bytes: Vec::new(),
            seed,
        };
        let mut ids: Vec<(u16, u64)> = Vec::new();
        for n in 0..messages as u64 {
            let locate = [1, 2, 3, 20_000][s.next(4) as usize];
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

    #[test]
    fn full_tables_give_the_results_of_replay() {
        for (seed, entries, extra_levels) in [(7, 64, 0), (11, 256, 8), (13, 1 << 12, 64)] {
            let data = stream(seed, 6_000);
            let mut burst = Burst::with_limits(entries, extra_levels);
            let mut records = Vec::new();
            let used = burst
                .run(&data, |batch| records.extend_from_slice(batch))
                .expect("the stream is valid");
            assert_eq!(used, data.len());
            let mut replay = Replay::new();
            let mut want = Vec::new();
            for (index, frame) in Frames::new(&data).enumerate() {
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
            assert_eq!(got, want, "seed {seed}");
            assert_eq!(
                format!("{:?}", burst.stats()),
                format!("{:?}", replay.stats())
            );
            for locate in [1, 2, 3, 20_000] {
                let book = replay.book(locate).expect("the locate received commands");
                assert_eq!(burst.snapshot(locate), book.snapshot(), "locate {locate}");
            }
            burst.check_invariants().expect("the tables are consistent");
        }
    }
}
