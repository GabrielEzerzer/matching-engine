//! The fast path: an add that rests at a known level and cannot trade, a cancel, and a replace's cancel.
//! Each either completes with exactly one event or changes nothing and refuses, sending its message to the exact path.

use super::BATCH;
use super::group::{ADD, Cmd, Group, PAIR};
use super::ladder::{ID, KEY, Ladder, PRICE, QTY, QUEUE_END, TAIL, is_listed, price_key};
use super::matching::{KEY_BITS, KEY_MASK};
use super::record::{ACCEPTED, CANCELLED, REPLACED, Record};

const STAMP_RANGE: u32 = (1 << (32 - KEY_BITS)) - 1;
const GROUP_STAMPS: u32 = 64;

impl Ladder {
    #[inline(always)]
    pub(super) fn put_until(
        &mut self,
        group: &Group,
        mut next: usize,
        cut: usize,
        stamp: u32,
        records: &mut [Record; BATCH],
    ) -> (usize, usize) {
        loop {
            let k = usize::from(group.adds[next]);
            if k >= cut {
                return (next, cut);
            }
            let cmd = &group.cmds[k];
            let message = group.first_message.wrapping_add(u32::from(cmd.message));
            if !self.put(cmd, stamp.wrapping_add(k as u32), records, message) {
                return (next, k - usize::from(cmd.op == ADD | PAIR));
            }
            next += 1;
        }
    }

    #[inline(always)]
    pub(super) fn take_out_until(
        &mut self,
        group: &Group,
        mut next: usize,
        cut: usize,
        stamp: u32,
        records: &mut [Record; BATCH],
    ) -> (usize, usize) {
        loop {
            let k = usize::from(group.outs[next]);
            if k >= cut {
                return (next, cut);
            }
            let cmd = &group.cmds[k];
            let message = group.first_message.wrapping_add(u32::from(cmd.message));
            if !self.take_out(cmd, stamp.wrapping_add(k as u32), records, message) {
                return (next, k);
            }
            next += 1;
        }
    }

    #[inline(always)]
    fn put(&mut self, cmd: &Cmd, stamp: u32, records: &mut [Record; BATCH], message: u32) -> bool {
        let side = cmd.key & 1;
        let level = self.levels[cmd.rung as usize];
        let tail = level[TAIL];
        let opposite_bound = self.books[cmd.key as usize / 2].bound[side as usize ^ 1];
        let refused = (self.index[cmd.id as usize] != 0)
            | (cmd.qty == 0)
            | (level[PRICE] != cmd.price)
            | (self.log[tail as usize][ID] == QUEUE_END)
            | (opposite_bound > u64::from(price_key(cmd.price, side ^ 1)));
        if refused {
            return false;
        }
        self.log[tail as usize] = [cmd.qty, cmd.id, cmd.price, cmd.key | stamp << KEY_BITS];
        self.index[cmd.id as usize] = tail;
        self.levels[cmd.rung as usize][TAIL] = tail + 1;
        let bound = &mut self.books[cmd.key as usize / 2].bound[side as usize];
        *bound = (*bound).max(u64::from(price_key(cmd.price, side)) + 1);
        if !is_listed(&level) {
            self.list(cmd.rung);
        }
        records[usize::from(cmd.events_before) % BATCH] =
            Record::new(ACCEPTED, cmd.key >> 1, message, u64::from(cmd.id), 0, 0);
        true
    }

    #[inline(always)]
    fn take_out(
        &mut self,
        cmd: &Cmd,
        stamp: u32,
        records: &mut [Record; BATCH],
        message: u32,
    ) -> bool {
        let pair = cmd.op == PAIR;
        let slot = self.index[cmd.id as usize];
        let entry = self.log[slot as usize];
        let added_later =
            stamp.wrapping_sub(entry[KEY] >> KEY_BITS) & STAMP_RANGE > STAMP_RANGE - GROUP_STAMPS;
        let side_may_differ = u32::from(!pair);
        let refused =
            (slot == 0) | ((entry[KEY] ^ cmd.key) & KEY_MASK > side_may_differ) | added_later;
        if refused {
            return false;
        }
        self.log[slot as usize][QTY] = 0;
        self.index[cmd.id as usize] = 0;
        let kind = if pair { REPLACED } else { CANCELLED };
        records[usize::from(cmd.events_before) % BATCH] = Record::new(
            kind,
            cmd.key >> 1,
            message,
            u64::from(cmd.id),
            std::hint::select_unpredictable(pair, u64::from(cmd.other), 0),
            entry[QTY],
        );
        true
    }

    #[inline(always)]
    pub(super) fn undo_add(&mut self, cmd: &Cmd) {
        self.index[cmd.id as usize] = 0;
        self.levels[cmd.rung as usize][TAIL] -= 1;
    }
}
