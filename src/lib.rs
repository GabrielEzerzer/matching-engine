//! A single-instrument, price-time priority limit order book, an ITCH 5.0 parser and a replay driver.

#[forbid(unsafe_code)]
mod book;
#[cfg(target_pointer_width = "64")]
#[forbid(unsafe_code)]
pub mod burst;
#[forbid(unsafe_code)]
pub mod itch;
#[forbid(unsafe_code)]
mod level;
#[forbid(unsafe_code)]
mod orders;
#[cfg(target_pointer_width = "64")]
mod prefetch;
#[forbid(unsafe_code)]
pub mod replay;
#[forbid(unsafe_code)]
mod side;
#[forbid(unsafe_code)]
mod types;

#[cfg(feature = "internals")]
pub mod internals {
    pub use crate::level::{Level, Nodes};
    pub use crate::orders::{OrderMap, RestingOrder};
    pub use crate::side::BookSide;
}

pub use book::OrderBook;
pub use types::{
    Command, Event, LevelDepth, LevelSnapshot, OrderId, OrderInfo, Price, Qty, RejectReason, Side,
    Snapshot,
};
