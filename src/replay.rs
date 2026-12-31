//! Replays an ITCH 5.0 stream through one order book per stock locate.

use crate::itch::{Locate, Message, Symbol};
use crate::{Command, Event, OrderBook, OrderId, OrderInfo, Price, RejectReason, Side};

pub const TAKER_ID_BASE: OrderId = 1 << 63;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandKind {
    Add,
    Delete,
    PartialCancel,
    Replace,
    ExecutionAggressor,
    ExecutionFallback,
}

impl CommandKind {
    pub const ALL: [CommandKind; 6] = [
        CommandKind::Add,
        CommandKind::Delete,
        CommandKind::PartialCancel,
        CommandKind::Replace,
        CommandKind::ExecutionAggressor,
        CommandKind::ExecutionFallback,
    ];
}

fn reason_index(reason: RejectReason) -> usize {
    match reason {
        RejectReason::ZeroQuantity => 0,
        RejectReason::DuplicateOrderId => 1,
        RejectReason::UnknownOrder => 2,
        RejectReason::ReduceTooLarge => 3,
    }
}

#[derive(Clone, Debug)]
pub struct Stats {
    pub messages: u64,
    pub by_type: [u64; 256],
    pub book_messages: u64,
    pub events: u64,
    pub trades: u64,
    pub exec_aggressor: u64,
    pub exec_fallback_not_best_price: u64,
    pub exec_fallback_behind_at_best: u64,
    pub exec_fallback_unknown: u64,
    pub exec_fallback_too_large: u64,
    pub exec_fallback_zero_shares: u64,
    pub exec_fallback_halted_or_crossed: u64,
    pub c_price_differs: u64,
    pub rejections: [[u64; 4]; 6],
    pub unexpected_trade_messages: u64,
    pub unexpected_trade_messages_on_clean_trading_books: u64,
    pub unexpected_trades: u64,
    pub rejections_on_diverged_books: u64,
}

impl Default for Stats {
    fn default() -> Self {
        Self {
            messages: 0,
            by_type: [0; 256],
            book_messages: 0,
            events: 0,
            trades: 0,
            exec_aggressor: 0,
            exec_fallback_not_best_price: 0,
            exec_fallback_behind_at_best: 0,
            exec_fallback_unknown: 0,
            exec_fallback_too_large: 0,
            exec_fallback_zero_shares: 0,
            exec_fallback_halted_or_crossed: 0,
            c_price_differs: 0,
            rejections: [[0; 4]; 6],
            unexpected_trade_messages: 0,
            unexpected_trade_messages_on_clean_trading_books: 0,
            unexpected_trades: 0,
            rejections_on_diverged_books: 0,
        }
    }
}

impl Stats {
    pub fn exec_fallback(&self) -> u64 {
        self.exec_fallback_not_best_price
            + self.exec_fallback_behind_at_best
            + self.exec_fallback_unknown
            + self.exec_fallback_too_large
            + self.exec_fallback_zero_shares
            + self.exec_fallback_halted_or_crossed
    }

    pub fn total_rejections(&self) -> u64 {
        self.rejections.iter().flatten().sum()
    }

    pub fn rejections_for(&self, kind: CommandKind, reason: RejectReason) -> u64 {
        let k = CommandKind::ALL
            .iter()
            .position(|&c| c == kind)
            .expect("listed");
        self.rejections[k][reason_index(reason)]
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReplayError {
    ReferenceInTakerSpace {
        locate: Locate,
        reference: u64,
    },
    AggressorMismatch {
        locate: Locate,
        reference: OrderId,
        events: Vec<Event>,
    },
}

impl std::fmt::Display for ReplayError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReplayError::ReferenceInTakerSpace { locate, reference } => write!(
                f,
                "locate {locate}: reference {reference} is in the synthetic taker id range"
            ),
            ReplayError::AggressorMismatch {
                locate,
                reference,
                events,
            } => write!(
                f,
                "locate {locate}: aggressor for order {reference} did not trade exactly against it: {events:?}"
            ),
        }
    }
}

impl std::error::Error for ReplayError {}

#[derive(Debug)]
pub struct Applied<'a> {
    pub locate: Locate,
    pub command: Option<Command>,
    pub events: &'a [Event],
}

pub(crate) trait ReplayBook {
    fn order(&mut self, id: OrderId) -> Option<OrderInfo>;
    fn front_order(&mut self, side: Side) -> Option<OrderId>;
    fn best_price(&mut self, side: Side) -> Option<Price>;
    fn apply(&mut self, command: Command, events: &mut Vec<Event>);
    fn set_matching(&mut self, on: bool);
    fn continuous(&mut self) -> bool;
}

impl ReplayBook for &mut OrderBook {
    #[inline(always)]
    fn order(&mut self, id: OrderId) -> Option<OrderInfo> {
        OrderBook::order(self, id)
    }

    #[inline(always)]
    fn front_order(&mut self, side: Side) -> Option<OrderId> {
        OrderBook::front_order(self, side)
    }

    #[inline(always)]
    fn best_price(&mut self, side: Side) -> Option<Price> {
        match side {
            Side::Buy => self.best_bid(),
            Side::Sell => self.best_ask(),
        }
    }

    #[inline(always)]
    fn apply(&mut self, command: Command, events: &mut Vec<Event>) {
        OrderBook::apply(self, command, events);
    }

    fn set_matching(&mut self, on: bool) {
        OrderBook::set_matching(self, on);
    }

    #[inline(always)]
    fn continuous(&mut self) -> bool {
        OrderBook::continuous(self)
    }
}

#[derive(Debug)]
pub struct Replay {
    books: Vec<OrderBook>,
    events: Vec<Event>,
    ledger: Ledger,
}

impl Default for Replay {
    fn default() -> Self {
        Self::new()
    }
}

impl Replay {
    pub fn new() -> Self {
        Self {
            books: Vec::new(),
            events: Vec::new(),
            ledger: Ledger::new(),
        }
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

    pub fn book(&self, locate: Locate) -> Option<&OrderBook> {
        self.books.get(usize::from(locate))
    }

    pub fn books(&self) -> impl Iterator<Item = (Locate, &OrderBook)> {
        self.books.iter().enumerate().map(|(i, book)| {
            (
                Locate::try_from(i).expect("books are indexed by a u16"),
                book,
            )
        })
    }

    #[inline(always)]
    pub fn apply(&mut self, msg: &Message) -> Result<Applied<'_>, ReplayError> {
        let locate = msg.header().locate;
        self.events.clear();
        let books = &mut self.books;
        let command = self
            .ledger
            .apply(msg, &mut self.events, || book_at(books, locate))?;
        Ok(Applied {
            locate,
            command,
            events: &self.events,
        })
    }
}

#[derive(Debug)]
pub(crate) struct Ledger {
    pub(crate) stats: Stats,
    symbols: Vec<Option<Symbol>>,
    trading_states: Vec<u8>,
    diverged: Vec<bool>,
    next_taker: OrderId,
}

impl Ledger {
    pub(crate) fn new() -> Self {
        Self {
            stats: Stats::default(),
            symbols: Vec::new(),
            trading_states: Vec::new(),
            diverged: Vec::new(),
            next_taker: TAKER_ID_BASE,
        }
    }

    pub(crate) fn symbol(&self, locate: Locate) -> Option<Symbol> {
        self.symbols.get(usize::from(locate)).copied().flatten()
    }

    pub(crate) fn trading_state(&self, locate: Locate) -> Option<u8> {
        match self.trading_states.get(usize::from(locate)) {
            Some(&state) if state != 0 => Some(state),
            _ => None,
        }
    }

    pub(crate) fn diverged(&self, locate: Locate) -> bool {
        self.diverged
            .get(usize::from(locate))
            .copied()
            .unwrap_or(false)
    }

    #[inline(always)]
    pub(crate) fn apply<B: ReplayBook>(
        &mut self,
        msg: &Message,
        events: &mut Vec<Event>,
        book: impl FnOnce() -> B,
    ) -> Result<Option<Command>, ReplayError> {
        let locate = msg.header().locate;
        self.stats.messages += 1;

        let (mut book, command, kind) = match *msg {
            Message::AddOrder {
                reference,
                buy,
                shares,
                price,
                attribution,
                ..
            } => {
                let kind_byte = if attribution.is_some() { b'F' } else { b'A' };
                self.stats.by_type[usize::from(kind_byte)] += 1;
                check_reference(locate, reference)?;
                let side = if buy { Side::Buy } else { Side::Sell };
                let cmd = Command::Limit {
                    id: reference,
                    side,
                    price,
                    qty: shares,
                };
                (book(), cmd, CommandKind::Add)
            }
            Message::OrderDelete { reference, .. } => {
                self.stats.by_type[usize::from(b'D')] += 1;
                (
                    book(),
                    Command::Cancel { id: reference },
                    CommandKind::Delete,
                )
            }
            Message::OrderReplace {
                original_reference,
                new_reference,
                shares,
                price,
                ..
            } => {
                self.stats.by_type[usize::from(b'U')] += 1;
                check_reference(locate, new_reference)?;
                let cmd = Command::Replace {
                    id: original_reference,
                    new_id: new_reference,
                    price,
                    qty: shares,
                };
                (book(), cmd, CommandKind::Replace)
            }
            Message::OrderExecuted {
                reference,
                executed_shares,
                with_price,
                ..
            } => {
                let kind_byte = if with_price.is_some() { b'C' } else { b'E' };
                self.stats.by_type[usize::from(kind_byte)] += 1;
                let mut book = book();
                let (cmd, kind) = self.execution(
                    &mut book,
                    reference,
                    executed_shares,
                    with_price.map(|p| p.price),
                );
                (book, cmd, kind)
            }
            Message::OrderCancel {
                reference,
                cancelled_shares,
                ..
            } => {
                self.stats.by_type[usize::from(b'X')] += 1;
                let cmd = Command::Reduce {
                    id: reference,
                    by: cancelled_shares,
                };
                (book(), cmd, CommandKind::PartialCancel)
            }
            Message::Other { kind, .. } => {
                self.stats.by_type[usize::from(kind)] += 1;
                return Ok(None);
            }
            Message::StockDirectory { stock, .. } => {
                self.record_stock_directory(locate, stock);
                return Ok(None);
            }
            Message::StockTradingAction { state, .. } => {
                self.record_trading_action(locate, state);
                book().set_matching(!matches!(state, b'H' | b'P' | b'Q'));
                return Ok(None);
            }
            Message::SystemEvent { .. } => {
                self.stats.by_type[usize::from(b'S')] += 1;
                return Ok(None);
            }
        };

        book.apply(command, events);
        self.stats.book_messages += 1;
        let event_count = events.len();
        self.stats.events += event_count as u64;
        if event_count == 1 {
            if let Event::Rejected { reason, .. } = events[0] {
                self.record_rejection(locate, kind, reason);
            }
            if kind == CommandKind::ExecutionAggressor {
                let Message::OrderExecuted { reference, .. } = *msg else {
                    unreachable!("only executions become aggressors");
                };
                self.check_aggressor(locate, command, reference, events)?;
            }
        } else {
            self.finish_multi_event(locate, kind, command, msg, events)?;
        }
        Ok(Some(command))
    }

    #[cold]
    #[inline(never)]
    fn record_stock_directory(&mut self, locate: Locate, stock: Symbol) {
        self.stats.by_type[usize::from(b'R')] += 1;
        *slot(&mut self.symbols, locate) = Some(stock);
    }

    #[cold]
    #[inline(never)]
    fn record_trading_action(&mut self, locate: Locate, state: u8) {
        self.stats.by_type[usize::from(b'H')] += 1;
        *slot(&mut self.trading_states, locate) = state;
    }

    #[inline(never)]
    fn finish_multi_event(
        &mut self,
        locate: Locate,
        kind: CommandKind,
        command: Command,
        msg: &Message,
        events: &[Event],
    ) -> Result<(), ReplayError> {
        let trades = events
            .iter()
            .filter(|e| matches!(e, Event::Trade { .. }))
            .count() as u64;
        self.stats.trades += trades;
        if let Some(Event::Rejected { reason, .. }) = events.first() {
            self.record_rejection(locate, kind, *reason);
        }
        match kind {
            CommandKind::Add | CommandKind::Replace if trades > 0 => {
                self.record_unexpected_trade(locate, trades);
            }
            CommandKind::ExecutionAggressor => {
                let Message::OrderExecuted { reference, .. } = *msg else {
                    unreachable!("only executions become aggressors");
                };
                self.check_aggressor(locate, command, reference, events)?;
            }
            _ => {}
        }
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn record_rejection(&mut self, locate: Locate, kind: CommandKind, reason: RejectReason) {
        let k = CommandKind::ALL
            .iter()
            .position(|&c| c == kind)
            .expect("listed");
        self.stats.rejections[k][reason_index(reason)] += 1;
        if self.diverged(locate) {
            self.stats.rejections_on_diverged_books += 1;
        }
    }

    #[cold]
    #[inline(never)]
    fn record_unexpected_trade(&mut self, locate: Locate, trades: u64) {
        self.stats.unexpected_trade_messages += 1;
        self.stats.unexpected_trades += trades;
        if !self.diverged(locate) {
            self.stats.unexpected_trade_messages_on_clean_trading_books += 1;
        }
        *slot(&mut self.diverged, locate) = true;
    }

    #[inline(never)]
    fn execution<B: ReplayBook>(
        &mut self,
        book: &mut B,
        reference: OrderId,
        shares: u32,
        c_price: Option<u32>,
    ) -> (Command, CommandKind) {
        let fallback = Command::Reduce {
            id: reference,
            by: shares,
        };
        let Some(order) = book.order(reference) else {
            self.stats.exec_fallback_unknown += 1;
            return (fallback, CommandKind::ExecutionFallback);
        };
        if c_price.is_some_and(|p| p != order.price) {
            self.stats.c_price_differs += 1;
        }
        if shares == 0 {
            self.stats.exec_fallback_zero_shares += 1;
            return (fallback, CommandKind::ExecutionFallback);
        }
        if shares > order.qty {
            self.stats.exec_fallback_too_large += 1;
            return (fallback, CommandKind::ExecutionFallback);
        }
        if book.front_order(order.side) != Some(reference) {
            if book.best_price(order.side) == Some(order.price) {
                self.stats.exec_fallback_behind_at_best += 1;
            } else {
                self.stats.exec_fallback_not_best_price += 1;
            }
            return (fallback, CommandKind::ExecutionFallback);
        }
        if !book.continuous() {
            self.stats.exec_fallback_halted_or_crossed += 1;
            return (fallback, CommandKind::ExecutionFallback);
        }
        let taker = self.next_taker;
        self.next_taker += 1;
        let side = match order.side {
            Side::Buy => Side::Sell,
            Side::Sell => Side::Buy,
        };
        let cmd = Command::Limit {
            id: taker,
            side,
            price: order.price,
            qty: shares,
        };
        (cmd, CommandKind::ExecutionAggressor)
    }

    #[inline(never)]
    fn check_aggressor(
        &mut self,
        locate: Locate,
        command: Command,
        named: OrderId,
        events: &[Event],
    ) -> Result<(), ReplayError> {
        let Command::Limit {
            id: taker,
            price,
            qty,
            ..
        } = command
        else {
            unreachable!("aggressors are limit orders");
        };
        let ok = match events {
            [
                Event::Accepted { id: a },
                Event::Trade {
                    taker_id,
                    maker_id,
                    price: p,
                    qty: q,
                },
                rest @ ..,
            ] if *a == taker
                && *taker_id == taker
                && *maker_id == named
                && *p == price
                && *q == qty =>
            {
                match rest {
                    [Event::Filled { id }] => *id == taker,
                    [Event::Filled { id: m }, Event::Filled { id: t }] => {
                        *m == named && *t == taker
                    }
                    _ => false,
                }
            }
            _ => false,
        };
        if ok {
            self.stats.exec_aggressor += 1;
            Ok(())
        } else {
            Err(ReplayError::AggressorMismatch {
                locate,
                reference: named,
                events: events.to_vec(),
            })
        }
    }
}

#[cold]
#[inline(never)]
fn grow_slot<T: Default + Clone>(table: &mut Vec<T>, len: usize) {
    table.resize(len, T::default());
}

#[inline(always)]
fn slot<T: Default + Clone>(table: &mut Vec<T>, locate: Locate) -> &mut T {
    let i = usize::from(locate);
    if table.len() <= i {
        grow_slot(table, i + 1);
    }
    &mut table[i]
}

#[cold]
#[inline(never)]
fn grow_books(books: &mut Vec<OrderBook>, len: usize) {
    books.resize_with(len, OrderBook::new);
}

#[inline(always)]
fn book_at(books: &mut Vec<OrderBook>, locate: Locate) -> &mut OrderBook {
    let i = usize::from(locate);
    if books.len() <= i {
        grow_books(books, i + 1);
    }
    &mut books[i]
}

#[inline(always)]
fn check_reference(locate: Locate, reference: u64) -> Result<(), ReplayError> {
    if reference >= TAKER_ID_BASE {
        Err(reference_error(locate, reference))
    } else {
        Ok(())
    }
}

#[cold]
#[inline(never)]
fn reference_error(locate: Locate, reference: u64) -> ReplayError {
    ReplayError::ReferenceInTakerSpace { locate, reference }
}
