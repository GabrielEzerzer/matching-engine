//! A group of up to 32 commands decoded from consecutive whole frames, listed by sort: adds, outs and exact-path messages.
//! A replace is an out that names the new id, then an add marked PAIR. Decoding prefetches each command's id and book.

use super::ladder::{IDS, Ladder};
use super::table::Slots;
use crate::itch::message_length;
use crate::prefetch::prefetch_beyond;
use crate::replay::Stats;

pub(super) const GROUP_COMMANDS: usize = 32;
const GROUP_MESSAGES: u32 = 255;
pub(super) const FRAME_READ: usize = 54;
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
const UNKNOWN_LENGTH: u32 = 1 << 16;
const SIDE_AT: usize = 21;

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
    pub(super) add_count: usize,
    pub(super) out_count: usize,
    pub(super) pair_count: usize,
    pub(super) len: usize,
    pub(super) events: usize,
    pub(super) start: usize,
    pub(super) first_message: u32,
}

#[derive(Default)]
pub(super) struct Cursor {
    pub(super) offset: usize,
    pub(super) message: u32,
    pub(super) counted: usize,
    pub(super) done: bool,
}

#[derive(Clone, Copy)]
#[repr(align(32))]
struct Kind {
    counts: u64,
    id_limit: u64,
    new_id_limit: u64,
    length: u32,
    op: u8,
    cmds: u8,
    side_check: u8,
}

enum Irregular {
    Unfinished,
    Fault,
    LargeId,
}

static SIDE_FAULTS: [u8; 256] = side_faults();

const fn side_faults() -> [u8; 256] {
    let mut table = [u8::MAX; 256];
    table[b'B' as usize] = 0;
    table[b'S' as usize] = 0;
    table
}

static KINDS: [Kind; 256] = kinds();

const fn kinds() -> [Kind; 256] {
    let mut table = [Kind {
        counts: 0,
        id_limit: u64::MAX,
        new_id_limit: u64::MAX,
        length: UNKNOWN_LENGTH,
        op: 0,
        cmds: 0,
        side_check: 0,
    }; 256];
    let mut i = 0;
    while i < 256 {
        if let Some(length) = message_length(i as u8) {
            table[i] = kind(i as u8, length as u32);
        }
        i += 1;
    }
    table
}

const fn kind(byte: u8, length: u32) -> Kind {
    let (op, cmds, counts) = match byte {
        b'X' | b'E' | b'C' => (SLOW, 1, 1 << SLOWS | 1 << EVENTS),
        b'A' | b'F' => (ADD, 1, 1 << ADDS | 1 << EVENTS),
        b'D' => (0, 1, 1 << OUTS | 1 << EVENTS),
        b'U' => (PAIR, 2, 1 << ADDS | 1 << OUTS | 1 << EVENTS | 1 << PAIRS),
        b'H' | b'R' => (SLOW, 1, 1 << SLOWS),
        _ => (0, 0, 0),
    };
    let table_ids = IDS as u64 - 1;
    Kind {
        counts,
        id_limit: if matches!(byte, b'A' | b'F' | b'D' | b'U') {
            table_ids
        } else {
            u64::MAX
        },
        new_id_limit: if byte == b'U' { table_ids } else { u64::MAX },
        length,
        op,
        cmds,
        side_check: if matches!(byte, b'A' | b'F') {
            u8::MAX
        } else {
            0
        },
    }
}

fn is_book_kind(kind: u8) -> bool {
    matches!(kind, b'A' | b'F' | b'D' | b'U' | b'X' | b'E' | b'C')
}

pub(super) fn assumed_events(kind: u8) -> usize {
    usize::from(is_book_kind(kind))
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

#[cold]
#[inline(never)]
fn padded_frame(rest: &[u8]) -> Option<[u8; FRAME_READ]> {
    let mut frame = [0; FRAME_READ];
    frame.get_mut(..rest.len())?.copy_from_slice(rest);
    let whole = rest.len() >= 2 && rest.len() >= 2 + usize::from(be16(&frame, 0));
    whole.then_some(frame)
}

impl Group {
    pub(super) fn new() -> Self {
        Self {
            cmds: Slots([Cmd::default(); 64]),
            adds: Slots([0; 64]),
            outs: Slots([0; 64]),
            slows: Slots([0; 64]),
            pairs: Slots([0; 64]),
            add_count: 0,
            out_count: 0,
            pair_count: 0,
            len: 0,
            events: 0,
            start: 0,
            first_message: 0,
        }
    }

    pub(super) fn clear(&mut self) {
        self.close(0, 0);
    }

    fn close(&mut self, len: usize, counts: u64) {
        self.adds[(counts >> ADDS) as u8 as usize] = len as u8;
        self.outs[(counts >> OUTS) as u8 as usize] = len as u8;
        self.slows[(counts >> SLOWS) as u8 as usize] = len as u8;
        self.add_count = usize::from((counts >> ADDS) as u8);
        self.out_count = usize::from((counts >> OUTS) as u8);
        self.pair_count = usize::from((counts >> PAIRS) as u8);
        self.events = usize::from((counts >> EVENTS) as u8);
        self.len = len;
    }

    #[cold]
    #[inline(never)]
    fn push_irregular(&mut self, rest: &[u8], place: Cmd, k: usize, slows: usize) -> Irregular {
        let size = usize::from(u16::from_be_bytes([rest[0], rest[1]]));
        let Some(body) = rest.get(2..2 + size) else {
            return Irregular::Unfinished;
        };
        let sound = body.first().is_some_and(|&byte| {
            let kind = &KINDS[usize::from(byte)];
            kind.length as usize == size
                && (kind.side_check == 0 || SIDE_FAULTS[usize::from(rest[SIDE_AT])] == 0)
        });
        self.slows[slows] = k as u8;
        self.cmds[k] = Cmd {
            op: if sound { SLOW } else { SLOW | FAULT },
            ..place
        };
        if sound {
            Irregular::LargeId
        } else {
            Irregular::Fault
        }
    }

    #[inline(never)]
    pub(super) fn fill(
        &mut self,
        data: &[u8],
        cursor: &mut Cursor,
        ladder: &Ladder,
        stats: &mut Stats,
    ) {
        let start = cursor.offset;
        self.start = start;
        self.first_message = cursor.message;
        let (mut at, mut k, mut counts, mut messages) = (start, 0usize, 0u64, 0u32);
        let mut fault = None;
        let mut padded;
        while k < GROUP_COMMANDS && messages < GROUP_MESSAGES {
            let frame = if let Some(rest) = data.get(at..)
                && let Some(frame) = rest.first_chunk::<FRAME_READ>()
            {
                frame
            } else if let Some(frame) = padded_frame(data.get(at..).unwrap_or_default()) {
                padded = frame;
                &padded
            } else {
                cursor.done = true;
                break;
            };
            let size = usize::from(be16(frame, 0));
            let kind_byte = usize::from(frame[2]);
            let kind = &KINDS[kind_byte];
            let (id, new_id) = (be64(frame, 13), be64(frame, SIDE_AT));
            if kind.length != size as u32
                || SIDE_FAULTS[usize::from(frame[SIDE_AT])] & kind.side_check != 0
                || id > kind.id_limit
                || new_id > kind.new_id_limit
            {
                let place = Cmd {
                    offset: (at - start) as u32,
                    message: messages as u16,
                    events_before: (counts >> EVENTS) as u8,
                    ..Cmd::default()
                };
                let slows = (counts >> SLOWS) as u8 as usize;
                match self.push_irregular(&data[at..], place, k, slows) {
                    Irregular::Unfinished => {
                        cursor.done = true;
                        break;
                    }
                    Irregular::Fault => {
                        cursor.done = true;
                        fault = Some(at);
                        counts += 1 << SLOWS;
                    }
                    Irregular::LargeId => {
                        stats.by_type[kind_byte] += 1;
                        counts += 1 << SLOWS | 1 << EVENTS;
                    }
                }
                at += 2 + size;
                k += 1;
                messages += 1;
                if cursor.done {
                    break;
                }
                continue;
            }
            stats.by_type[kind_byte] += 1;
            let locate = be16(frame, 3);
            let key = u32::from(locate) * 2;
            let events_before = (counts >> EVENTS) as u8;
            let first = &mut self.cmds[k];
            first.id = id as u32;
            first.other = new_id as u32;
            first.price = be32(frame, 34);
            first.qty = be32(frame, 22);
            first.key = key + u32::from(frame[SIDE_AT] & 1);
            first.offset = (at - start) as u32;
            first.message = messages as u16;
            first.events_before = events_before;
            first.op = kind.op;
            let second = &mut self.cmds[k + 1];
            second.id = new_id as u32;
            second.price = be32(frame, 33);
            second.qty = be32(frame, 29);
            second.key = key;
            second.message = messages as u16;
            second.events_before = events_before + 1;
            second.op = ADD | PAIR;
            self.adds[(counts >> ADDS) as u8 as usize] = (k + usize::from(kind.cmds >> 1)) as u8;
            self.outs[(counts >> OUTS) as u8 as usize] = k as u8;
            self.slows[(counts >> SLOWS) as u8 as usize] = k as u8;
            self.pairs[(counts >> PAIRS) as u8 as usize] = (k + 1) as u8;
            counts += kind.counts;
            ladder.index.warm(id as usize);
            ladder.books.warm(usize::from(locate));
            prefetch_beyond(frame, PREFETCH_AHEAD);
            at += 2 + size;
            k += usize::from(kind.cmds);
            messages += 1;
        }
        self.close(k, counts);
        stats.messages += u64::from(messages) - u64::from(fault.is_some());
        stats.book_messages += self.events as u64;
        stats.events += self.events as u64;
        cursor.offset = at;
        cursor.message = cursor.message.wrapping_add(messages);
        cursor.counted = fault.unwrap_or(at);
    }
}
