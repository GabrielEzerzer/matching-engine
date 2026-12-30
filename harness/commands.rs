//! The random command generators shared by the property tests: ids, prices and quantities weighted
//! towards collisions, extremes and rejections.

use matching_engine::{Command, OrderId, Side};
use proptest::prelude::*;

pub fn id() -> impl Strategy<Value = OrderId> {
    prop_oneof![
        24 => 1..=16u64,
        2 => 1_000..=1_000_000u64,
        1 => prop_oneof![Just(0u64), Just(u64::MAX)],
    ]
}

pub fn qty() -> impl Strategy<Value = u32> {
    prop_oneof![
        2 => Just(0u32),
        24 => 1..=10u32,
        6 => 11..=60u32,
        1 => prop_oneof![Just(u32::MAX - 1), Just(u32::MAX)],
    ]
}

pub fn reduce_by() -> impl Strategy<Value = u32> {
    prop_oneof![
        1 => Just(0u32),
        6 => 1..=3u32,
        3 => 4..=12u32,
    ]
}

pub fn price() -> impl Strategy<Value = u32> {
    prop_oneof![
        30 => 96..=104u32,
        1 => prop_oneof![Just(0u32), Just(1), Just(u32::MAX - 1), Just(u32::MAX)],
    ]
}

pub fn side() -> impl Strategy<Value = Side> {
    prop_oneof![Just(Side::Buy), Just(Side::Sell)]
}

pub fn command() -> impl Strategy<Value = Command> {
    prop_oneof![
        10 => (id(), side(), price(), qty())
            .prop_map(|(id, side, price, qty)| Command::Limit { id, side, price, qty }),
        3 => (id(), side(), qty()).prop_map(|(id, side, qty)| Command::Market { id, side, qty }),
        3 => id().prop_map(|id| Command::Cancel { id }),
        3 => (id(), reduce_by()).prop_map(|(id, by)| Command::Reduce { id, by }),
        3 => (id(), prop::option::weighted(0.7, id()), price(), qty()).prop_map(
            |(id, new_id, price, qty)| Command::Replace {
                id,
                new_id: new_id.unwrap_or(id),
                price,
                qty,
            }
        ),
    ]
}

pub fn commands() -> impl Strategy<Value = Vec<Command>> {
    prop::collection::vec(command(), 1..200)
}
