//! A group of up to 32 commands decoded from consecutive whole frames, listed by sort: adds, outs and exact-path messages.
//! A replace is an out that names the new id, then an add marked PAIR. Decoding prefetches each command's id and book.

use super::ladder::{IDS, Ladder};
use super::table::Slots;
use crate::itch::message_length;
use crate::prefetch::prefetch_beyond;
use crate::replay::Stats;

pub(super) const GROUP_COMMANDS: usize = 32;
const GROUP_MESSAGES: u32 = 255;
const FRAME_READ: usize = 54;
const PREFETCH_AHEAD: usize = 1024;

pub(super) const ADD: u8 = 1;
pub(super) const PAIR: u8 = 2;
pub(super) const SLOW: u8 = 4;
pub(super) const FAULT: u8 = 8;

const ADDS: u32 = 0;
const OUTS: u32 = 8;
const SLOWS: u32 = 16;
const EVENTS: u32 = 24;
const PAIRS: u32 = 32;
const BOOK_KINDS: [u8; 7] = *b"AFDUXEC";

#[derive(Clone, Copy, Default)]
#[repr(C, align(32))]
pub(super) struct Cmd {
    pub(super) id: u32,
    pub(super) other: u32,
    pub(super) price: u32,
    pub(super) qty: u32,
    pub(super) key: u32,
    pub(super) rung: u32,
    pub(super) offset: u32,
    pub(super) message: u16,
    pub(super) events_before: u8,
    pub(super) op: u8,
}

pub(super) struct Group {
    pub(super) cmds: Slots<Cmd, 64>,
    pub(super) adds: Slots<u8, 64>,
    pub(super) outs: Slots<u8, 64>,
    pub(super) slows: Slots<u8, 64>,
    pub(super) pairs: Slots<u8, 64>,
    seen: [u8; 256],
    pub(super) add_count: usize,
    pub(super) out_count: usize,
    pub(super) pair_count: usize,
    pub(super) len: usize,
    pub(super) events: usize,
    pub(super) start: usize,
    pub(super) first_message: u32,
    pub(super) messages: u32,
    pub(super) ends_in_fault: bool,
}

pub(super) struct Cursor {
    pub(super) offset: usize,
    pub(super) message: u32,
    pub(super) done: bool,
}

#[derive(Clone, Copy)]
struct Kind {
    counts: u64,
    len: u32,
    op: u8,
    cmds: u8,
    side_check: u8,
}

const UNKNOWN_LEN: u32 = 1 << 16;
const SIDE_AT: usize = 21;

static SIDE_FAULTS: [u8; 256] = side_faults();

const fn side_faults() -> [u8; 256] {
    let mut table = [u8::MAX; 256];
    table[b'B' as usize] = 0;
    table[b'S' as usize] = 0;
    table
}

const KNOWN_KINDS: [u8; known_kind_count()] = known_kinds();

const fn known_kind_count() -> usize {
    let mut count = 0;
    let mut i = 0;
    while i < 256 {
        if message_length(i as u8).is_some() {
            count += 1;
        }
        i += 1;
    }
    count
}

const fn known_kinds() -> [u8; known_kind_count()] {
    let mut kinds = [0; known_kind_count()];
    let (mut i, mut n) = (0, 0);
    while i < 256 {
        if message_length(i as u8).is_some() {
            kinds[n] = i as u8;
            n += 1;
        }
        i += 1;
    }
    kinds
}

static KINDS: [Kind; 256] = kinds();

const fn kinds() -> [Kind; 256] {
    let unknown = Kind {
        counts: 0,
        len: UNKNOWN_LEN,
        op: 0,
        cmds: 0,
        side_check: 0,
    };
    let mut table = [unknown; 256];
    let mut i = 0;
    while i < 256 {
        let byte = i as u8;
        let Some(len) = message_length(byte) else {
            i += 1;
            continue;
        };
        let slow = (SLOW, 1, 1 << SLOWS | 1 << EVENTS);
        let (op, cmds, counts) = match byte {
            b'X' | b'E' | b'C' => slow,
            b'A' | b'F' => (ADD, 1, 1 << ADDS | 1 << EVENTS),
            b'D' => (0, 1, 1 << OUTS | 1 << EVENTS),
            b'U' => (PAIR, 2, 1 << ADDS | 1 << OUTS | 1 << EVENTS | 1 << PAIRS),
            b'H' | b'R' => (SLOW, 1, 1 << SLOWS),
            _ => (0, 0, 0),
        };
        let side_check = match byte {
            b'A' | b'F' => u8::MAX,
            _ => 0,
        };
        table[i] = Kind {
            counts,
            len: len as u32,
            op,
            cmds,
            side_check,
        };
        i += 1;
    }
    table
}

pub(super) fn is_book_kind(kind: u8) -> bool {
    matches!(kind, b'A' | b'F' | b'D' | b'U' | b'X' | b'E' | b'C')
}

pub(super) fn uncount(stats: &mut Stats, kind: u8) {
    stats.messages -= 1;
    stats.by_type[usize::from(kind)] -= 1;
    if is_book_kind(kind) {
        stats.book_messages -= 1;
        stats.events -= 1;
    }
}

#[inline(always)]
fn be16(frame: &[u8; FRAME_READ], at: usize) -> u16 {
    u16::from_be_bytes([frame[at], frame[at + 1]])
}

#[inline(always)]
fn be32(frame: &[u8; FRAME_READ], at: usize) -> u32 {
    let mut bytes = [0; 4];
    bytes.copy_from_slice(&frame[at..at + 4]);
    u32::from_be_bytes(bytes)
}

#[inline(always)]
fn be64(frame: &[u8; FRAME_READ], at: usize) -> u64 {
    let mut bytes = [0; 8];
    bytes.copy_from_slice(&frame[at..at + 8]);
    u64::from_be_bytes(bytes)
}

#[inline(always)]
fn table_id(id: u64) -> u32 {
    std::hint::select_unpredictable(id >= IDS as u64, u32::MAX, id as u32)
}

#[cold]
#[inline(never)]
fn pad(rest: &[u8], tail: &mut [u8; FRAME_READ]) {
    tail.fill(0);
    tail[..rest.len()].copy_from_slice(rest);
}

impl Group {
    pub(super) fn new() -> Self {
        Self {
            cmds: Slots([Cmd::default(); 64]),
            adds: Slots([0; 64]),
            outs: Slots([0; 64]),
            slows: Slots([0; 64]),
            pairs: Slots([0; 64]),
            seen: [0; 256],
            add_count: 0,
            out_count: 0,
            pair_count: 0,
            len: 0,
            events: 0,
            start: 0,
            first_message: 0,
            messages: 0,
            ends_in_fault: false,
        }
    }

    pub(super) fn clear(&mut self) {
        self.add_count = 0;
        self.out_count = 0;
        self.pair_count = 0;
        self.len = 0;
        self.events = 0;
        self.messages = 0;
        self.ends_in_fault = false;
        self.seen = [0; 256];
        self.adds[0] = 0;
        self.outs[0] = 0;
        self.slows[0] = 0;
    }

    #[inline(never)]
    pub(super) fn fill(&mut self, data: &[u8], cursor: &mut Cursor, ladder: &Ladder) {
        self.clear();
        let start = cursor.offset;
        self.start = start;
        self.first_message = cursor.message;
        let (mut k, mut counts, mut messages) = (0usize, 0u64, 0u32);
        let mut rest = data.get(start..).unwrap_or_default();
        let span = rest.len();
        let mut tail = [0u8; FRAME_READ];
        while k < GROUP_COMMANDS && messages < GROUP_MESSAGES {
            let frame = match rest.first_chunk::<FRAME_READ>() {
                Some(frame) => frame,
                None => {
                    pad(rest, &mut tail);
                    &tail
                }
            };
            let size = usize::from(be16(frame, 0));
            let Some(next) = rest.get(2 + size..) else {
                cursor.done = true;
                break;
            };
            let kind_byte = frame[2];
            let locate = be16(frame, 3);
            let kind = KINDS[usize::from(kind_byte)];
            let side_fault = SIDE_FAULTS[usize::from(frame[SIDE_AT])] & kind.side_check;
            let valid = (kind.len as usize == size) & (side_fault == 0);
            let events_before = (counts >> EVENTS) as u8;
            let at = Cmd {
                offset: (span - rest.len()) as u32,
                message: messages as u16,
                events_before,
                ..Cmd::default()
            };
            if !valid {
                self.cmds[k] = Cmd {
                    op: SLOW | FAULT,
                    ..at
                };
                self.slows[(counts >> SLOWS) as u8 as usize] = k as u8;
                self.ends_in_fault = true;
                counts += 1 << SLOWS;
                k += 1;
                messages += 1;
                rest = next;
                cursor.done = true;
                break;
            }
            let (id, new_id) = (be64(frame, 13), be64(frame, 21));
            let key = u32::from(locate) * 2;
            self.cmds[k] = Cmd {
                id: table_id(id),
                other: table_id(new_id),
                price: be32(frame, 34),
                qty: be32(frame, 22),
                key: key + u32::from(frame[21] & 1),
                op: kind.op,
                ..at
            };
            self.cmds[k + 1] = Cmd {
                id: table_id(new_id),
                price: be32(frame, 33),
                qty: be32(frame, 29),
                key,
                events_before: events_before + 1,
                op: ADD | PAIR,
                ..at
            };
            self.adds[(counts >> ADDS) as u8 as usize] = (k + usize::from(kind.cmds >> 1)) as u8;
            self.outs[(counts >> OUTS) as u8 as usize] = k as u8;
            self.slows[(counts >> SLOWS) as u8 as usize] = k as u8;
            self.pairs[(counts >> PAIRS) as u8 as usize] = (k + 1) as u8;
            self.seen[usize::from(kind_byte)] += 1;
            counts += kind.counts;
            ladder.index.warm(id as usize);
            ladder.books.warm(usize::from(locate));
            prefetch_beyond(rest, PREFETCH_AHEAD);
            rest = next;
            k += usize::from(kind.cmds);
            messages += 1;
        }
        self.adds[(counts >> ADDS) as u8 as usize] = k as u8;
        self.outs[(counts >> OUTS) as u8 as usize] = k as u8;
        self.slows[(counts >> SLOWS) as u8 as usize] = k as u8;
        self.add_count = usize::from((counts >> ADDS) as u8);
        self.out_count = usize::from((counts >> OUTS) as u8);
        self.pair_count = usize::from((counts >> PAIRS) as u8);
        self.events = usize::from((counts >> EVENTS) as u8);
        self.len = k;
        self.messages = messages;
        cursor.offset = data.len() - rest.len();
        cursor.message = cursor.message.wrapping_add(messages);
    }

    pub(super) fn count(&self, stats: &mut Stats) {
        for kind in KNOWN_KINDS {
            stats.by_type[usize::from(kind)] += u64::from(self.seen[usize::from(kind)]);
        }
        let book_messages = BOOK_KINDS
            .iter()
            .map(|&kind| u64::from(self.seen[usize::from(kind)]))
            .sum::<u64>();
        let fault = u64::from(self.ends_in_fault);
        stats.messages += u64::from(self.messages) - fault;
        stats.book_messages += book_messages;
        stats.events += self.events as u64;
    }
}
