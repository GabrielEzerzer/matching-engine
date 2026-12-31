//! Tests for the ITCH replay driver: the message-to-command mapping, the aggressor replay of executions and
//! its fallback, and the counters.

use matching_engine::itch::{ExecutionPrice, Header, Message};
use matching_engine::replay::{CommandKind, Replay, ReplayError, TAKER_ID_BASE};
use matching_engine::{Command, Event, RejectReason, Side};

const L: u16 = 7;

fn h(locate: u16) -> Header {
    Header {
        locate,
        tracking: 0,
        timestamp: 0,
    }
}

fn add(reference: u64, buy: bool, shares: u32, price: u32) -> Message {
    Message::AddOrder {
        header: h(L),
        reference,
        buy,
        shares,
        stock: *b"TEST    ",
        price,
        attribution: None,
    }
}

fn exec(reference: u64, shares: u32) -> Message {
    Message::OrderExecuted {
        header: h(L),
        reference,
        executed_shares: shares,
        match_number: 1,
        with_price: None,
    }
}

fn exec_at(reference: u64, shares: u32, price: u32) -> Message {
    Message::OrderExecuted {
        header: h(L),
        reference,
        executed_shares: shares,
        match_number: 1,
        with_price: Some(ExecutionPrice {
            printable: true,
            price,
        }),
    }
}

fn trading_action(state: u8) -> Message {
    Message::StockTradingAction {
        header: h(L),
        stock: *b"TEST    ",
        state,
        reason: *b"    ",
    }
}

fn run(replay: &mut Replay, msg: Message) -> (Option<Command>, Vec<Event>) {
    let applied = replay.apply(&msg).expect("replay ok");
    assert_eq!(applied.locate, msg.header().locate);
    (applied.command, applied.events.to_vec())
}

#[test]
fn adds_deletes_cancels_and_replaces_map_to_book_commands() {
    let mut r = Replay::new();
    let (cmd, events) = run(&mut r, add(1, true, 100, 500));
    assert_eq!(
        cmd,
        Some(Command::Limit {
            id: 1,
            side: Side::Buy,
            price: 500,
            qty: 100
        })
    );
    assert_eq!(events, [Event::Accepted { id: 1 }]);

    let (cmd, events) = run(
        &mut r,
        Message::OrderCancel {
            header: h(L),
            reference: 1,
            cancelled_shares: 40,
        },
    );
    assert_eq!(cmd, Some(Command::Reduce { id: 1, by: 40 }));
    assert_eq!(
        events,
        [Event::Reduced {
            id: 1,
            by: 40,
            remaining: 60
        }]
    );

    let (cmd, events) = run(
        &mut r,
        Message::OrderReplace {
            header: h(L),
            original_reference: 1,
            new_reference: 2,
            shares: 70,
            price: 501,
        },
    );
    assert_eq!(
        cmd,
        Some(Command::Replace {
            id: 1,
            new_id: 2,
            price: 501,
            qty: 70
        })
    );
    assert_eq!(
        events,
        [Event::Replaced {
            old_id: 1,
            new_id: 2
        }]
    );
    assert_eq!(r.book(L).unwrap().best_bid(), Some(501));

    let (cmd, events) = run(
        &mut r,
        Message::OrderDelete {
            header: h(L),
            reference: 2,
        },
    );
    assert_eq!(cmd, Some(Command::Cancel { id: 2 }));
    assert_eq!(
        events,
        [Event::Cancelled {
            id: 2,
            remaining: 70
        }]
    );
    let s = r.stats();
    assert_eq!(s.messages, 4);
    assert_eq!(s.book_messages, 4);
    assert_eq!(s.by_type[usize::from(b'A')], 1);
    assert_eq!(s.by_type[usize::from(b'X')], 1);
    assert_eq!(s.by_type[usize::from(b'U')], 1);
    assert_eq!(s.by_type[usize::from(b'D')], 1);
    assert_eq!(s.total_rejections(), 0);
}

#[test]
fn execution_of_the_front_order_replays_as_an_aggressor() {
    let mut r = Replay::new();
    run(&mut r, add(1, false, 50, 1000));
    run(&mut r, add(2, false, 50, 1000));

    let (cmd, events) = run(&mut r, exec(1, 30));
    let t = TAKER_ID_BASE;
    assert_eq!(
        cmd,
        Some(Command::Limit {
            id: t,
            side: Side::Buy,
            price: 1000,
            qty: 30
        })
    );
    assert_eq!(
        events,
        [
            Event::Accepted { id: t },
            Event::Trade {
                taker_id: t,
                maker_id: 1,
                price: 1000,
                qty: 30
            },
            Event::Filled { id: t },
        ]
    );

    let (_, events) = run(&mut r, exec(1, 20));
    let t2 = TAKER_ID_BASE + 1;
    assert_eq!(
        events,
        [
            Event::Accepted { id: t2 },
            Event::Trade {
                taker_id: t2,
                maker_id: 1,
                price: 1000,
                qty: 20
            },
            Event::Filled { id: 1 },
            Event::Filled { id: t2 },
        ]
    );
    let s = r.stats();
    assert_eq!(s.exec_aggressor, 2);
    assert_eq!(s.exec_fallback(), 0);
    assert_eq!(s.trades, 2);
    assert_eq!(s.unexpected_trade_messages, 0);
    assert_eq!(r.book(L).unwrap().front_order(Side::Sell), Some(2));
}

#[test]
fn default_replay_numbers_takers_like_new() {
    let mut r = Replay::default();
    run(&mut r, add(1, false, 2, 1000));
    let (cmd, _) = run(&mut r, exec(1, 1));
    assert!(matches!(cmd, Some(Command::Limit { id, .. }) if id == TAKER_ID_BASE));
    let (cmd, events) = run(&mut r, exec(1, 1));
    assert!(matches!(cmd, Some(Command::Limit { id, .. }) if id == TAKER_ID_BASE + 1));
    assert!(events.contains(&Event::Filled { id: 1 }));
}

#[test]
fn execution_behind_the_front_falls_back_to_reduce() {
    let mut r = Replay::new();
    run(&mut r, add(1, true, 50, 1000));
    run(&mut r, add(2, true, 50, 1000));
    let (cmd, events) = run(&mut r, exec(2, 50));
    assert_eq!(cmd, Some(Command::Reduce { id: 2, by: 50 }));
    assert_eq!(
        events,
        [Event::Reduced {
            id: 2,
            by: 50,
            remaining: 0
        }]
    );
    assert_eq!(r.stats().exec_fallback_behind_at_best, 1);
    assert_eq!(r.stats().exec_aggressor, 0);
}

#[test]
fn execution_away_from_the_best_price_falls_back_to_reduce() {
    let mut r = Replay::new();
    run(&mut r, add(1, true, 50, 1000));
    run(&mut r, add(2, true, 50, 999));
    let (cmd, _) = run(&mut r, exec(2, 10));
    assert_eq!(cmd, Some(Command::Reduce { id: 2, by: 10 }));
    assert_eq!(r.stats().exec_fallback_not_best_price, 1);
}

#[test]
fn execution_with_price_trades_at_the_resting_price_and_counts_the_difference() {
    let mut r = Replay::new();
    run(&mut r, add(1, false, 50, 1000));
    let (cmd, events) = run(&mut r, exec_at(1, 10, 990));
    assert_eq!(
        cmd,
        Some(Command::Limit {
            id: TAKER_ID_BASE,
            side: Side::Buy,
            price: 1000,
            qty: 10
        })
    );
    assert!(events.contains(&Event::Trade {
        taker_id: TAKER_ID_BASE,
        maker_id: 1,
        price: 1000,
        qty: 10
    }));
    run(&mut r, exec_at(1, 10, 1000));
    let s = r.stats();
    assert_eq!(s.by_type[usize::from(b'C')], 2);
    assert_eq!(s.c_price_differs, 1);
    assert_eq!(s.exec_aggressor, 2);
}

#[test]
fn execution_of_an_unknown_or_too_small_order_is_a_counted_rejection() {
    let mut r = Replay::new();
    let (cmd, events) = run(&mut r, exec(9, 10));
    assert_eq!(cmd, Some(Command::Reduce { id: 9, by: 10 }));
    assert_eq!(
        events,
        [Event::Rejected {
            id: 9,
            reason: RejectReason::UnknownOrder
        }]
    );
    run(&mut r, add(1, false, 5, 1000));
    let (_, events) = run(&mut r, exec(1, 6));
    assert_eq!(
        events,
        [Event::Rejected {
            id: 1,
            reason: RejectReason::ReduceTooLarge
        }]
    );
    let s = r.stats();
    assert_eq!(s.exec_fallback_unknown, 1);
    assert_eq!(s.exec_fallback_too_large, 1);
    assert_eq!(s.total_rejections(), 2);
    assert_eq!(
        s.rejections_for(CommandKind::ExecutionFallback, RejectReason::UnknownOrder),
        1
    );
    assert_eq!(
        s.rejections_for(CommandKind::ExecutionFallback, RejectReason::ReduceTooLarge),
        1
    );
    assert_eq!(s.rejections_on_diverged_books, 0);
}

#[test]
fn execution_of_zero_shares_on_the_front_order_falls_back_to_reduce() {
    let mut r = Replay::new();
    run(&mut r, add(1, false, 5, 1000));
    let (cmd, events) = run(&mut r, exec(1, 0));
    assert_eq!(cmd, Some(Command::Reduce { id: 1, by: 0 }));
    assert_eq!(
        events,
        [Event::Rejected {
            id: 1,
            reason: RejectReason::ZeroQuantity
        }]
    );
    let s = r.stats();
    assert_eq!(s.exec_fallback_zero_shares, 1);
    assert_eq!(s.exec_aggressor, 0);
    assert_eq!(
        s.rejections_for(CommandKind::ExecutionFallback, RejectReason::ZeroQuantity),
        1
    );
    run(&mut r, exec(1, 5));
    assert_eq!(r.stats().exec_aggressor, 1);
}

fn delete(reference: u64) -> Message {
    Message::OrderDelete {
        header: h(L),
        reference,
    }
}

#[test]
fn crossing_orders_rest_while_the_security_is_not_trading() {
    for state in *b"HPQ" {
        let mut r = Replay::new();
        run(&mut r, trading_action(state));
        assert_eq!(r.trading_state(L), Some(state));
        run(&mut r, add(1, false, 50, 1000));
        let (_, events) = run(&mut r, add(2, true, 20, 1001));
        assert_eq!(events, [Event::Accepted { id: 2 }]);
        let replace = Message::OrderReplace {
            header: h(L),
            original_reference: 1,
            new_reference: 3,
            shares: 30,
            price: 999,
        };
        let (_, events) = run(&mut r, replace);
        assert_eq!(
            events,
            [Event::Replaced {
                old_id: 1,
                new_id: 3
            }]
        );
        let book = r.book(L).unwrap();
        assert!(!book.matching());
        assert_eq!((book.best_bid(), book.best_ask()), (Some(1001), Some(999)));
        book.check_invariants().unwrap();
        let (_, events) = run(&mut r, delete(2));
        assert_eq!(
            events,
            [Event::Cancelled {
                id: 2,
                remaining: 20
            }]
        );
        let s = r.stats();
        assert_eq!(s.trades, 0);
        assert_eq!(s.unexpected_trade_messages, 0);
        assert_eq!(s.total_rejections(), 0);
        assert!(!r.diverged(L));
    }
}

#[test]
fn a_book_resumes_crossed_and_its_cross_executions_reduce_the_named_orders() {
    let mut r = Replay::new();
    run(&mut r, trading_action(b'H'));
    run(&mut r, add(1, false, 50, 1000));
    run(&mut r, add(2, true, 30, 1001));
    run(&mut r, trading_action(b'T'));
    let book = r.book(L).unwrap();
    assert!(book.matching());
    book.check_invariants().unwrap();

    let (cmd, events) = run(&mut r, exec_at(2, 30, 1000));
    assert_eq!(cmd, Some(Command::Reduce { id: 2, by: 30 }));
    assert_eq!(
        events,
        [Event::Reduced {
            id: 2,
            by: 30,
            remaining: 0
        }]
    );
    assert_eq!(r.stats().exec_fallback_halted_or_crossed, 1);

    let (cmd, _) = run(&mut r, exec_at(1, 30, 1000));
    assert!(matches!(cmd, Some(Command::Limit { id, .. }) if id == TAKER_ID_BASE));
    let s = r.stats();
    assert_eq!(s.exec_aggressor, 1);
    assert_eq!(s.exec_fallback(), 1);
    assert_eq!(s.unexpected_trade_messages, 0);
}

#[test]
fn an_add_on_a_book_that_resumed_crossed_trades() {
    let mut r = Replay::new();
    run(&mut r, trading_action(b'H'));
    run(&mut r, add(1, false, 50, 1000));
    run(&mut r, add(2, true, 30, 1001));
    run(&mut r, trading_action(b'T'));
    let (_, events) = run(&mut r, add(3, true, 10, 1000));
    assert!(matches!(events[1], Event::Trade { maker_id: 1, .. }));
    assert_eq!(r.stats().unexpected_trade_messages, 1);
    assert!(r.diverged(L));
}

#[test]
fn an_execution_while_halted_reduces_the_named_order() {
    let mut r = Replay::new();
    run(&mut r, add(1, false, 50, 1000));
    run(&mut r, trading_action(b'H'));
    let (cmd, _) = run(&mut r, exec(1, 10));
    assert_eq!(cmd, Some(Command::Reduce { id: 1, by: 10 }));
    assert_eq!(r.stats().exec_fallback_halted_or_crossed, 1);
    run(&mut r, trading_action(b'T'));
    let (cmd, _) = run(&mut r, exec(1, 10));
    assert!(matches!(cmd, Some(Command::Limit { .. })));
}

#[test]
fn crossing_adds_while_trading_are_counted_and_mark_the_book_diverged() {
    let mut r = Replay::new();
    run(&mut r, trading_action(b'T'));
    run(&mut r, add(1, false, 50, 1000));
    let (_, events) = run(&mut r, add(2, true, 20, 1001));
    assert!(matches!(events[1], Event::Trade { maker_id: 1, .. }));
    assert!(r.diverged(L));
    let s = r.stats();
    assert_eq!(s.unexpected_trade_messages, 1);
    assert_eq!(s.unexpected_trade_messages_on_clean_trading_books, 1);
    assert_eq!(s.unexpected_trades, 1);

    run(&mut r, delete(2));
    let s = r.stats();
    assert_eq!(
        s.rejections_for(CommandKind::Delete, RejectReason::UnknownOrder),
        1
    );
    assert_eq!(s.rejections_on_diverged_books, 1);

    run(&mut r, add(3, true, 10, 1000));
    let s = r.stats();
    assert_eq!(s.unexpected_trade_messages, 2);
    assert_eq!(s.unexpected_trade_messages_on_clean_trading_books, 1);
}

#[test]
fn crossing_add_before_any_trading_action_trades() {
    let mut r = Replay::new();
    assert_eq!(r.trading_state(L), None);
    run(&mut r, add(1, false, 50, 1000));
    run(&mut r, add(2, true, 50, 1000));
    let s = r.stats();
    assert_eq!(s.trades, 1);
    assert_eq!(s.unexpected_trade_messages_on_clean_trading_books, 1);
}

#[test]
fn references_in_the_taker_range_are_an_error() {
    let mut r = Replay::new();
    let err = r.apply(&add(TAKER_ID_BASE, true, 1, 1)).unwrap_err();
    assert_eq!(
        err,
        ReplayError::ReferenceInTakerSpace {
            locate: L,
            reference: TAKER_ID_BASE
        }
    );
    run(&mut r, add(1, true, 1, 1));
    let replace = Message::OrderReplace {
        header: h(L),
        original_reference: 1,
        new_reference: u64::MAX,
        shares: 1,
        price: 1,
    };
    assert!(matches!(
        r.apply(&replace),
        Err(ReplayError::ReferenceInTakerSpace { .. })
    ));
}

#[test]
fn non_book_messages_change_no_book_and_books_are_per_locate() {
    let mut r = Replay::new();
    let dir = Message::StockDirectory {
        header: h(3),
        stock: *b"ABCD    ",
        market_category: b'Q',
        financial_status: b'N',
        round_lot_size: 100,
        round_lots_only: b'N',
        issue_classification: b'C',
        issue_subtype: *b"Z ",
        authenticity: b'P',
        short_sale_threshold: b'N',
        ipo_flag: b'N',
        luld_reference_price_tier: b'1',
        etp_flag: b'N',
        etp_leverage_factor: 0,
        inverse_indicator: b'N',
    };
    let (cmd, events) = run(&mut r, dir);
    assert_eq!((cmd, events.len()), (None, 0));
    assert_eq!(r.symbol(3), Some(*b"ABCD    "));
    assert_eq!(r.symbol(4), None);
    let (cmd, _) = run(
        &mut r,
        Message::Other {
            kind: b'P',
            header: h(3),
        },
    );
    assert_eq!(cmd, None);

    let mut a = add(1, true, 10, 100);
    if let Message::AddOrder { header, .. } = &mut a {
        header.locate = 3;
    }
    run(&mut r, a);
    run(&mut r, add(1, false, 10, 100));
    assert_eq!(r.book(3).unwrap().best_bid(), Some(100));
    assert_eq!(r.book(L).unwrap().best_ask(), Some(100));
    let s = r.stats();
    assert_eq!(s.messages, 4);
    assert_eq!(s.book_messages, 2);
    assert_eq!(s.unexpected_trade_messages, 0);
}
