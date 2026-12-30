//! One event of a burst run, flat and 32 bytes, so that the fast path writes it without a branch.

use crate::itch::Locate;
use crate::{Event, RejectReason};

pub(super) const ACCEPTED: u32 = 1;
pub(super) const TRADE: u32 = 2;
pub(super) const FILLED: u32 = 3;
pub(super) const CANCELLED: u32 = 4;
pub(super) const REPLACED: u32 = 5;
pub(super) const REDUCED: u32 = 6;
pub(super) const REJECTED: u32 = 7;
const LOCATE_SHIFT: u32 = 16;

#[derive(Clone, Copy, Debug, Default)]
#[repr(C, align(32))]
pub struct Record {
    first_id: u64,
    second_id: u64,
    qty: u32,
    price: u32,
    kind_and_locate: u32,
    message: u32,
}

impl Record {
    #[inline(always)]
    pub(super) fn new(
        kind: u32,
        locate: u32,
        message: u32,
        first_id: u64,
        second_id: u64,
        qty: u32,
    ) -> Self {
        Self {
            first_id,
            second_id,
            qty,
            price: 0,
            kind_and_locate: kind | locate << LOCATE_SHIFT,
            message,
        }
    }

    pub(super) fn from_event(event: Event, locate: Locate, message: u32) -> Self {
        let locate = u32::from(locate);
        let simple = |kind, id| Self::new(kind, locate, message, id, 0, 0);
        match event {
            Event::Accepted { id } => simple(ACCEPTED, id),
            Event::Trade {
                taker_id,
                maker_id,
                price,
                qty,
            } => Self {
                price,
                ..Self::new(TRADE, locate, message, maker_id, taker_id, qty)
            },
            Event::Filled { id } => simple(FILLED, id),
            Event::Cancelled { id, remaining } => {
                Self::new(CANCELLED, locate, message, id, 0, remaining)
            }
            Event::Replaced { old_id, new_id } => {
                Self::new(REPLACED, locate, message, old_id, new_id, 0)
            }
            Event::Reduced { id, by, remaining } => Self {
                price: by,
                ..Self::new(REDUCED, locate, message, id, 0, remaining)
            },
            Event::Rejected { id, reason } => {
                Self::new(REJECTED, locate, message, id, 0, reason_code(reason))
            }
        }
    }

    pub fn message(&self) -> u32 {
        self.message
    }

    pub fn locate(&self) -> Locate {
        (self.kind_and_locate >> LOCATE_SHIFT) as Locate
    }

    pub fn event(&self) -> Event {
        let (id, qty) = (self.first_id, self.qty);
        match self.kind_and_locate & ((1 << LOCATE_SHIFT) - 1) {
            ACCEPTED => Event::Accepted { id },
            TRADE => Event::Trade {
                taker_id: self.second_id,
                maker_id: id,
                price: self.price,
                qty,
            },
            FILLED => Event::Filled { id },
            CANCELLED => Event::Cancelled { id, remaining: qty },
            REPLACED => Event::Replaced {
                old_id: id,
                new_id: self.second_id,
            },
            REDUCED => Event::Reduced {
                id,
                by: self.price,
                remaining: qty,
            },
            _ => Event::Rejected {
                id,
                reason: reason_from_code(qty),
            },
        }
    }
}

fn reason_code(reason: RejectReason) -> u32 {
    match reason {
        RejectReason::ZeroQuantity => 0,
        RejectReason::DuplicateOrderId => 1,
        RejectReason::UnknownOrder => 2,
        RejectReason::ReduceTooLarge => 3,
    }
}

fn reason_from_code(code: u32) -> RejectReason {
    match code {
        0 => RejectReason::ZeroQuantity,
        1 => RejectReason::DuplicateOrderId,
        2 => RejectReason::UnknownOrder,
        _ => RejectReason::ReduceTooLarge,
    }
}
