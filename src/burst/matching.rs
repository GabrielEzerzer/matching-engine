//! The exact path on a table book: every command with OrderBook's checks, events and matching, on the ladder's tables.
//! A book whose ids, locate or size the tables cannot hold moves into a plain OrderBook and stays there.

use super::ladder::{
    Book, Entry, HEAD, ID, IDS, KEY, Ladder, PRICE, QTY, QUEUE_END, TAIL, is_listed, price_key,
};
use crate::itch::Locate;
use crate::replay::ReplayBook;
use crate::{Command, Event, OrderBook, OrderId, OrderInfo, Price, Qty, RejectReason, Side};

pub(super) const KEY_BITS: u32 = 17;
pub(super) const KEY_MASK: u32 = (1 << KEY_BITS) - 1;

pub(super) enum ExactBook<'a> {
    Table {
        ladder: &'a mut Ladder,
        locate: Locate,
    },
    Plain(&'a mut OrderBook),
}

impl Ladder {
    pub(super) fn exact(&mut self, locate: Locate) -> ExactBook<'_> {
        if self.is_table_book(locate) {
            ExactBook::Table {
                ladder: self,
                locate,
            }
        } else {
            ExactBook::Plain(self.plain.entry(locate).or_default())
        }
    }

    fn slot(&self, id: OrderId, locate: Locate) -> u32 {
        if id >= IDS as u64 {
            return 0;
        }
        let at = self.index[id as usize];
        let owner = (self.log[at as usize][KEY] & KEY_MASK) >> 1;
        if at != 0 && owner == u32::from(locate) {
            at
        } else {
            0
        }
    }

    fn table_apply(&mut self, locate: Locate, command: Command, events: &mut Vec<Event>) {
        match command {
            Command::Limit {
                id,
                side,
                price,
                qty,
            } => {
                if self.admit(locate, id, qty, events) {
                    self.submit(locate, id, side_bit(side), Some(price), qty, events);
                }
            }
            Command::Market { id, side, qty } => {
                if self.admit(locate, id, qty, events) {
                    let remaining = self.submit(locate, id, side_bit(side), None, qty, events);
                    if remaining > 0 {
                        events.push(Event::Cancelled { id, remaining });
                    }
                }
            }
            Command::Cancel { id } => match self.slot(id, locate) {
                0 => events.push(rejected(id, RejectReason::UnknownOrder)),
                at => {
                    let remaining = self.log[at as usize][QTY];
                    events.push(Event::Cancelled { id, remaining });
                    self.remove(id, at);
                }
            },
            Command::Reduce { id, by } => self.reduce(locate, id, by, events),
            Command::Replace {
                id,
                new_id,
                price,
                qty,
            } => self.replace(locate, id, new_id, price, qty, events),
        }
    }

    fn admit(&self, locate: Locate, id: OrderId, qty: Qty, events: &mut Vec<Event>) -> bool {
        let reason = if qty == 0 {
            RejectReason::ZeroQuantity
        } else if self.slot(id, locate) != 0 {
            RejectReason::DuplicateOrderId
        } else {
            events.push(Event::Accepted { id });
            return true;
        };
        events.push(rejected(id, reason));
        false
    }

    fn reduce(&mut self, locate: Locate, id: OrderId, by: Qty, events: &mut Vec<Event>) {
        let at = self.slot(id, locate);
        if at == 0 {
            return events.push(rejected(id, RejectReason::UnknownOrder));
        }
        let qty = self.log[at as usize][QTY];
        if by == 0 {
            return events.push(rejected(id, RejectReason::ZeroQuantity));
        }
        if by > qty {
            return events.push(rejected(id, RejectReason::ReduceTooLarge));
        }
        if by == qty {
            self.remove(id, at);
        } else {
            self.log[at as usize][QTY] = qty - by;
        }
        events.push(Event::Reduced {
            id,
            by,
            remaining: qty - by,
        });
    }

    fn replace(
        &mut self,
        locate: Locate,
        id: OrderId,
        new_id: OrderId,
        price: Price,
        qty: Qty,
        events: &mut Vec<Event>,
    ) {
        let at = self.slot(id, locate);
        let reason = if at == 0 {
            RejectReason::UnknownOrder
        } else if qty == 0 {
            RejectReason::ZeroQuantity
        } else if new_id != id && self.slot(new_id, locate) != 0 {
            RejectReason::DuplicateOrderId
        } else {
            let side = self.log[at as usize][KEY] & 1;
            self.remove(id, at);
            events.push(Event::Replaced { old_id: id, new_id });
            self.submit(locate, new_id, side, Some(price), qty, events);
            return;
        };
        events.push(rejected(id, reason));
    }

    fn remove(&mut self, id: OrderId, at: u32) {
        self.log[at as usize][QTY] = 0;
        self.index[id as usize] = 0;
    }

    fn submit(
        &mut self,
        locate: Locate,
        id: OrderId,
        side: u32,
        limit: Option<Price>,
        qty: Qty,
        events: &mut Vec<Event>,
    ) -> Qty {
        let opposite = side ^ 1;
        let limit_key = limit.map_or(0, |price| u64::from(price_key(price, opposite)));
        let book = usize::from(locate);
        let mut qty = qty;
        if !self.books[book].halted
            && self.books[book].bound[opposite as usize] > limit_key
            && self.best(book, opposite) > limit_key
        {
            qty = self.cross(book, id, opposite, limit_key, qty, events);
            if qty == 0 {
                events.push(Event::Filled { id });
                return 0;
            }
        }
        let Some(price) = limit else {
            return qty;
        };
        if !self.rest(locate, id, side, price, qty) {
            self.rest_in_plain_book(locate, id, side, price, qty);
        }
        0
    }

    fn cross(
        &mut self,
        book: usize,
        taker_id: OrderId,
        opposite: u32,
        limit_key: u64,
        mut qty: Qty,
        events: &mut Vec<Event>,
    ) -> Qty {
        while qty > 0 {
            let best = self.best(book, opposite);
            if best <= limit_key {
                break;
            }
            let at = self.levels[self.best_level(book, opposite, best)][HEAD];
            let maker = self.log[at as usize];
            let fill = qty.min(maker[QTY]);
            qty -= fill;
            let maker_id = u64::from(maker[ID]);
            let price = price_key((best - 1) as u32, opposite);
            events.push(Event::Trade {
                taker_id,
                maker_id,
                price,
                qty: fill,
            });
            if maker[QTY] == fill {
                self.remove(maker_id, at);
                events.push(Event::Filled { id: maker_id });
            } else {
                self.log[at as usize][QTY] -= fill;
            }
        }
        qty
    }

    fn rest(&mut self, locate: Locate, id: OrderId, side: u32, price: Price, qty: Qty) -> bool {
        if id >= IDS as u64 || self.index[id as usize] != 0 || !self.has_room() {
            return false;
        }
        let book_side = u32::from(locate) * 2 + side;
        let mut level = self.target(book_side, price);
        let l = self.levels[level as usize];
        if l[PRICE] != price || l[TAIL] == 0 {
            match self.make_level(usize::from(locate), side, price) {
                Some(made) => level = made,
                None => return false,
            }
        }
        let tail = self.levels[level as usize][TAIL];
        if self.log[tail as usize][ID] == QUEUE_END && !self.compact(level) {
            return false;
        }
        let l = &mut self.levels[level as usize];
        let at = l[TAIL];
        l[TAIL] += 1;
        let listed = is_listed(l);
        self.log[at as usize] = [qty, id as u32, price, book_side];
        self.index[id as usize] = at;
        if !listed {
            self.list(level);
        }
        let bound = &mut self.books[usize::from(locate)].bound[side as usize];
        *bound = (*bound).max(u64::from(price_key(price, side)) + 1);
        true
    }

    #[cold]
    #[inline(never)]
    fn rest_in_plain_book(
        &mut self,
        locate: Locate,
        id: OrderId,
        side: u32,
        price: Price,
        qty: Qty,
    ) {
        self.make_plain(locate);
        let side = if side == 0 { Side::Buy } else { Side::Sell };
        let book = self.plain.entry(locate).or_default();
        book.apply(
            Command::Limit {
                id,
                side,
                price,
                qty,
            },
            &mut Vec::new(),
        );
    }

    #[cold]
    #[inline(never)]
    pub(super) fn make_plain(&mut self, locate: Locate) {
        let book = usize::from(locate);
        let halted = self.books[book].halted;
        let mut orders = Vec::new();
        for side in 0..2 {
            for level in self.book_levels(book as u32 * 2 + side) {
                orders.extend(self.live_entries(level));
            }
        }
        self.release_book(book);
        let plain = self.plain.entry(locate).or_default();
        plain.set_matching(false);
        let mut ignored = Vec::new();
        for entry in orders {
            self.index[entry[ID] as usize] = 0;
            let command = Command::Limit {
                id: u64::from(entry[ID]),
                side: if entry[KEY] & 1 == 0 {
                    Side::Buy
                } else {
                    Side::Sell
                },
                price: entry[PRICE],
                qty: entry[QTY],
            };
            plain.apply(command, &mut ignored);
        }
        plain.set_matching(!halted);
        self.books[book] = Book::PLAIN;
    }

    fn table_order(&self, locate: Locate, id: OrderId) -> Option<OrderInfo> {
        match self.slot(id, locate) {
            0 => None,
            at => Some(order_info(&self.log[at as usize])),
        }
    }

    fn table_front_order(&mut self, locate: Locate, side: Side) -> Option<OrderId> {
        let (book, side) = (usize::from(locate), side_bit(side));
        let best = self.best(book, side);
        if best == 0 {
            return None;
        }
        let head = self.levels[self.best_level(book, side, best)][HEAD];
        Some(u64::from(self.log[head as usize][ID]))
    }

    fn table_set_matching(&mut self, locate: Locate, on: bool) {
        let book = usize::from(locate);
        self.books[book].halted = !on;
        self.books[book].may_cross = !on || self.table_crossed(book);
    }

    fn table_continuous(&mut self, locate: Locate) -> bool {
        let book = usize::from(locate);
        if self.books[book].may_cross {
            self.books[book].may_cross = self.books[book].halted || self.table_crossed(book);
        }
        !self.books[book].may_cross
    }

    fn table_crossed(&mut self, book: usize) -> bool {
        let (bid, ask) = (self.best(book, 0), self.best(book, 1));
        bid != 0 && ask != 0 && price_key((bid - 1) as u32, 0) >= price_key((ask - 1) as u32, 1)
    }

    fn table_best_price(&mut self, locate: Locate, side: Side) -> Option<Price> {
        let side = side_bit(side);
        match self.best(usize::from(locate), side) {
            0 => None,
            best => Some(price_key((best - 1) as u32, side)),
        }
    }
}

impl ReplayBook for ExactBook<'_> {
    fn order(&mut self, id: OrderId) -> Option<OrderInfo> {
        match self {
            ExactBook::Table { ladder, locate } => ladder.table_order(*locate, id),
            ExactBook::Plain(book) => book.order(id),
        }
    }

    fn front_order(&mut self, side: Side) -> Option<OrderId> {
        match self {
            ExactBook::Table { ladder, locate } => ladder.table_front_order(*locate, side),
            ExactBook::Plain(book) => book.front_order(side),
        }
    }

    fn best_price(&mut self, side: Side) -> Option<Price> {
        match self {
            ExactBook::Table { ladder, locate } => ladder.table_best_price(*locate, side),
            ExactBook::Plain(book) => match side {
                Side::Buy => book.best_bid(),
                Side::Sell => book.best_ask(),
            },
        }
    }

    fn apply(&mut self, command: Command, events: &mut Vec<Event>) {
        match self {
            ExactBook::Table { ladder, locate } => ladder.table_apply(*locate, command, events),
            ExactBook::Plain(book) => book.apply(command, events),
        }
    }

    fn set_matching(&mut self, on: bool) {
        match self {
            ExactBook::Table { ladder, locate } => ladder.table_set_matching(*locate, on),
            ExactBook::Plain(book) => book.set_matching(on),
        }
    }

    fn continuous(&mut self) -> bool {
        match self {
            ExactBook::Table { ladder, locate } => ladder.table_continuous(*locate),
            ExactBook::Plain(book) => book.continuous(),
        }
    }
}

pub(super) fn order_info(entry: &Entry) -> OrderInfo {
    OrderInfo {
        side: if entry[KEY] & 1 == 0 {
            Side::Buy
        } else {
            Side::Sell
        },
        price: entry[PRICE],
        qty: entry[QTY],
    }
}

fn side_bit(side: Side) -> u32 {
    match side {
        Side::Buy => 0,
        Side::Sell => 1,
    }
}

fn rejected(id: OrderId, reason: RejectReason) -> Event {
    Event::Rejected { id, reason }
}
