//! Moves the three groups behind the newest one each a dependent memory step closer to the cache, so execution rarely waits.
//! Warming only prefetches, or gives an unused level the price an add will need: execution reads all state afresh.

use super::STAGES;
use super::group::Group;
use super::ladder::{KEY, Ladder, PRICE, TAIL, queue_full};

impl Ladder {
    #[inline(never)]
    pub(super) fn warm(&mut self, ring: &mut [Group; STAGES], g: usize) {
        let stage = |back: usize| (g + STAGES - back) % STAGES;
        let Ok([newest, middle, oldest]) = ring.get_disjoint_mut([stage(1), stage(2), stage(3)])
        else {
            return;
        };
        self.warm_orders_and_levels(newest);
        self.warm_replaced_sides(middle);
        self.warm_queue_tails(oldest);
    }

    fn warm_orders_and_levels(&self, group: &mut Group) {
        for i in 0..group.out_count.next_multiple_of(4) {
            let cmd = &group.cmds[usize::from(group.outs[i])];
            self.log.warm(self.index[cmd.id as usize] as usize);
        }
        for i in 0..group.add_count.next_multiple_of(4) {
            let cmd = &mut group.cmds[usize::from(group.adds[i])];
            cmd.rung = self.target(cmd.key, cmd.price);
            self.levels.warm(cmd.rung as usize);
        }
    }

    fn warm_replaced_sides(&self, group: &mut Group) {
        for i in 0..group.pair_count {
            let k = usize::from(group.pairs[i]);
            let out = &mut group.cmds[k.wrapping_sub(1)];
            let side = self.log[self.index[out.id as usize] as usize][KEY] & 1;
            let key = out.key & !1 | side;
            out.key = key;
            let add = &mut group.cmds[k];
            add.key = key;
            add.rung = self.target(key, add.price);
            self.levels.warm(add.rung as usize);
        }
    }

    fn warm_queue_tails(&mut self, group: &mut Group) {
        for i in 0..group.add_count {
            let cmd = group.cmds[usize::from(group.adds[i])];
            let level = self.levels[cmd.rung as usize];
            self.log.warm(level[TAIL] as usize);
            if (level[PRICE] != cmd.price) | queue_full(&level) {
                self.prepare_level(cmd.key, cmd.price);
            }
        }
    }
}
