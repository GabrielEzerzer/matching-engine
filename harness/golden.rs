//! The golden replay hash: SHA-256 over every event and periodic full-state checkpoints of every book.
//! The byte encoding is specified in docs/replay.md under "Checking the golden hash".
//! `with_period` lets tests reach the periodic checkpoints in a few messages; the golden value always uses `PERIOD`.

use std::collections::BTreeSet;

use matching_engine::burst::Burst;
use matching_engine::itch::{Locate, Message};
use matching_engine::replay::Replay;
use matching_engine::{Event, RejectReason, Snapshot};
use sha2::{Digest, Sha256};

pub const DOMAIN: &[u8] = b"matching-engine/replay-hash/v2\n";

pub const PERIOD: u64 = 1 << 20;

const FLUSH_AT: usize = 1 << 16;

pub trait BookState {
    fn messages(&self) -> u64;
    fn books_with_orders(&self) -> Vec<(Locate, Snapshot)>;
}

impl BookState for Replay {
    fn messages(&self) -> u64 {
        self.stats().messages
    }

    fn books_with_orders(&self) -> Vec<(Locate, Snapshot)> {
        self.books()
            .filter(|(_, b)| b.best_bid().is_some() || b.best_ask().is_some())
            .map(|(l, b)| (l, b.snapshot()))
            .collect()
    }
}

pub struct BurstState<'a> {
    pub burst: &'a Burst,
    pub locates: &'a BTreeSet<Locate>,
}

impl BookState for BurstState<'_> {
    fn messages(&self) -> u64 {
        self.burst.stats().messages
    }

    fn books_with_orders(&self) -> Vec<(Locate, Snapshot)> {
        self.locates
            .iter()
            .map(|&l| (l, self.burst.snapshot(l)))
            .filter(|(_, s)| !s.bids.is_empty() || !s.asks.is_empty())
            .collect()
    }
}

pub struct ReplayHasher {
    sha: Sha256,
    buf: Vec<u8>,
    events: u64,
    period: u64,
}

impl Default for ReplayHasher {
    fn default() -> Self {
        Self::new()
    }
}

impl ReplayHasher {
    pub fn new() -> Self {
        Self::with_period(PERIOD)
    }

    pub fn with_period(period: u64) -> Self {
        assert!(period > 0, "checkpoint period must be positive");
        let mut buf = Vec::with_capacity(FLUSH_AT + 1024);
        buf.extend_from_slice(DOMAIN);
        Self {
            sha: Sha256::new(),
            buf,
            events: 0,
            period,
        }
    }

    pub fn events(&mut self, locate: Locate, events: &[Event]) {
        for event in events {
            encode_event(&mut self.buf, locate, event);
        }
        self.events += events.len() as u64;
        if self.buf.len() >= FLUSH_AT {
            self.flush();
        }
    }

    pub fn after_message(&mut self, msg: &Message, state: &impl BookState) {
        let system_event = match *msg {
            Message::SystemEvent { event, .. } => Some(event),
            _ => None,
        };
        self.checkpoint(system_event, state);
    }

    pub fn checkpoint(&mut self, system_event: Option<u8>, state: &impl BookState) {
        if let Some(event) = system_event {
            self.buf.push(0xF1);
            self.buf.push(event);
            self.state(state);
        }
        let position = state.messages();
        if position.is_multiple_of(self.period) {
            self.buf.push(0xF2);
            self.buf.extend_from_slice(&position.to_le_bytes());
            self.state(state);
        }
    }

    pub fn finish(mut self, state: &impl BookState) -> [u8; 32] {
        self.buf.push(0xF0);
        self.state(state);
        self.buf.push(0xFF);
        self.buf.extend_from_slice(&state.messages().to_le_bytes());
        self.buf.extend_from_slice(&self.events.to_le_bytes());
        self.flush();
        self.sha.finalize().into()
    }

    fn state(&mut self, state: &impl BookState) {
        let books = state.books_with_orders();
        self.buf
            .extend_from_slice(&count(books.len()).to_le_bytes());
        for (locate, snapshot) in &books {
            encode_book(&mut self.buf, *locate, snapshot);
            if self.buf.len() >= FLUSH_AT {
                self.flush();
            }
        }
    }

    fn flush(&mut self) {
        self.sha.update(&self.buf);
        self.buf.clear();
    }
}

pub fn encode_event(out: &mut Vec<u8>, locate: Locate, event: &Event) {
    let tag = match event {
        Event::Accepted { .. } => 0x01,
        Event::Trade { .. } => 0x02,
        Event::Filled { .. } => 0x03,
        Event::Cancelled { .. } => 0x04,
        Event::Reduced { .. } => 0x05,
        Event::Replaced { .. } => 0x06,
        Event::Rejected { .. } => 0x07,
    };
    out.push(tag);
    out.extend_from_slice(&locate.to_le_bytes());
    match *event {
        Event::Accepted { id } => {
            out.extend_from_slice(&id.to_le_bytes());
        }
        Event::Trade {
            taker_id,
            maker_id,
            price,
            qty,
        } => {
            out.extend_from_slice(&taker_id.to_le_bytes());
            out.extend_from_slice(&maker_id.to_le_bytes());
            out.extend_from_slice(&price.to_le_bytes());
            out.extend_from_slice(&qty.to_le_bytes());
        }
        Event::Filled { id } => {
            out.extend_from_slice(&id.to_le_bytes());
        }
        Event::Cancelled { id, remaining } => {
            out.extend_from_slice(&id.to_le_bytes());
            out.extend_from_slice(&remaining.to_le_bytes());
        }
        Event::Reduced { id, by, remaining } => {
            out.extend_from_slice(&id.to_le_bytes());
            out.extend_from_slice(&by.to_le_bytes());
            out.extend_from_slice(&remaining.to_le_bytes());
        }
        Event::Replaced { old_id, new_id } => {
            out.extend_from_slice(&old_id.to_le_bytes());
            out.extend_from_slice(&new_id.to_le_bytes());
        }
        Event::Rejected { id, reason } => {
            out.extend_from_slice(&id.to_le_bytes());
            out.push(match reason {
                RejectReason::ZeroQuantity => 1,
                RejectReason::DuplicateOrderId => 2,
                RejectReason::UnknownOrder => 3,
                RejectReason::ReduceTooLarge => 4,
            });
        }
    }
}

pub fn encode_book(out: &mut Vec<u8>, locate: Locate, snapshot: &Snapshot) {
    out.extend_from_slice(&locate.to_le_bytes());
    for side in [&snapshot.bids, &snapshot.asks] {
        out.extend_from_slice(&count(side.len()).to_le_bytes());
        for level in side {
            out.extend_from_slice(&level.price.to_le_bytes());
            out.extend_from_slice(&count(level.orders.len()).to_le_bytes());
            for &(id, qty) in &level.orders {
                out.extend_from_slice(&id.to_le_bytes());
                out.extend_from_slice(&qty.to_le_bytes());
            }
        }
    }
}

fn count(n: usize) -> u32 {
    u32::try_from(n).expect("fewer than 2^32 levels or orders")
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
