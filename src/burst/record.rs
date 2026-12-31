//! One event of a burst run, flat and 32 bytes, so that the fast path writes it without a branch.

use crate::itch::Locate;
use crate::{Event, RejectReason};

pub(super) const ACCEPTED: u32 = 0;
pub(super) const CANCELLED: u32 = 1;
pub(super) const REPLACED: u32 = 2;
pub(super) const FILLED: u32 = 3;
pub(super) const TRADE: u32 = 4;
pub(super) const REDUCED: u32 = 5;
pub(super) const REJECTED: u32 = 6;
const COMMON: u32 = 4;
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
        let kind = self.kind_and_locate & ((1 << LOCATE_SHIFT) - 1);
        if kind < COMMON {
            let common = [
                Event::Accepted { id },
                Event::Cancelled { id, remaining: qty },
                Event::Replaced {
                    old_id: id,
                    new_id: self.second_id,
                },
                Event::Filled { id },
            ];
            return common[kind as usize];
        }
        match kind {
            TRADE => Event::Trade {
                taker_id: self.second_id,
                maker_id: id,
                price: self.price,
                qty,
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

#[cfg(test)]
mod tests {
    use super::Record;
    use crate::{Event, RejectReason};

    #[test]
    fn every_kind_round_trips() {
        let reasons = [
            RejectReason::ZeroQuantity,
            RejectReason::DuplicateOrderId,
            RejectReason::UnknownOrder,
            RejectReason::ReduceTooLarge,
        ];
        let mut events = vec![
            Event::Accepted { id: u64::MAX },
            Event::Trade {
                taker_id: 1 << 63,
                maker_id: 7,
                price: u32::MAX,
                qty: 3,
            },
            Event::Filled { id: 9 },
            Event::Cancelled {
                id: 11,
                remaining: u32::MAX,
            },
            Event::Replaced {
                old_id: 13,
                new_id: 14,
            },
            Event::Reduced {
                id: 15,
                by: 4,
                remaining: 0,
            },
        ];
        events.extend(reasons.map(|reason| Event::Rejected { id: 17, reason }));
        for event in events {
            for (locate, message) in [(0, 0), (65535, u32::MAX), (1234, 99)] {
                let record = Record::from_event(event, locate, message);
                assert_eq!(record.event(), event);
                assert_eq!(record.locate(), locate);
                assert_eq!(record.message(), message);
            }
        }
    }
}
