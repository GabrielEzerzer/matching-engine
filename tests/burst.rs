//! Checks `Burst` against `Replay` and an independently driven reference book on hostile ITCH streams cut into
//! `run` calls at every kind of boundary, and checks that the stream generator reaches every case it is meant to.
//! BURST_STREAMS sets the number of streams (default 24); PROPTEST_CASES the number of command sequences.

#![cfg(target_pointer_width = "64")]

#[path = "../harness/commands.rs"]
mod commands;
#[path = "../harness/feed.rs"]
mod feed;
#[path = "../harness/reference.rs"]
mod reference;

use std::collections::{BTreeMap, BTreeSet, HashMap};

use matching_engine::burst::{Burst, Cause, Record};
use matching_engine::itch::{ItchError, Locate, Message, decode, split_frame};
use matching_engine::replay::{Replay, ReplayError, Stats, TAKER_ID_BASE};
use matching_engine::{Command, Event, OrderBook, OrderId, Price, RejectReason, Side, Snapshot};
use proptest::prelude::*;
use proptest::test_runner::Config;
use reference::ReferenceBook;

const DEFAULT_STREAMS: u64 = 24;
const DEFAULT_CASES: u32 = 500;
const INVARIANT_EVERY: usize = 32;
const GIANT_MAKERS: usize = 70_001;

fn streams() -> u64 {
    std::env::var("BURST_STREAMS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_STREAMS)
}

fn seed(i: u64) -> u64 {
    0xB0B5_7000 + i
}

#[derive(Clone, Copy, Debug)]
enum Cuts {
    AllAtOnce,
    OneByte,
    OneMessage,
    Random(u64),
}

#[derive(Clone, Debug, PartialEq)]
enum Outcome {
    Applied(Vec<(Locate, Event)>),
    BadFrame(ItchError),
    Refused(ReplayError),
}

struct Frame {
    start: usize,
    end: usize,
    outcome: Outcome,
}

fn frames_of(bytes: &[u8]) -> (Vec<Frame>, usize) {
    let mut replay = Replay::new();
    let mut out = Vec::new();
    let mut at = 0;
    while let Ok(Some((body, used))) = split_frame(&bytes[at..]) {
        let outcome = match decode(body) {
            Err(e) => Outcome::BadFrame(e),
            Ok(msg) => match replay.apply(&msg) {
                Ok(a) => Outcome::Applied(a.events.iter().map(|&e| (a.locate, e)).collect()),
                Err(e) => Outcome::Refused(e),
            },
        };
        out.push(Frame {
            start: at,
            end: at + used,
            outcome,
        });
        at += used;
    }
    (out, at)
}

fn slices(bytes: &[u8], frames: &[Frame], cuts: Cuts) -> Vec<usize> {
    let len = bytes.len();
    let mut ends: Vec<usize> = match cuts {
        Cuts::AllAtOnce => vec![len],
        Cuts::OneByte => (1..=len).collect(),
        Cuts::OneMessage => frames.iter().map(|f| f.end).chain([len]).collect(),
        Cuts::Random(seed) => {
            let mut rng = feed::Rng::new(seed);
            let n = rng.range(1, 60) as usize;
            let mut v: Vec<usize> = (0..n)
                .map(|_| match rng.below(4) {
                    0 if !frames.is_empty() => {
                        let f = &frames[rng.below(frames.len() as u64) as usize];
                        f.start + rng.below(3) as usize
                    }
                    1 if !frames.is_empty() => frames[rng.below(frames.len() as u64) as usize].end,
                    _ => rng.below(len as u64 + 1) as usize,
                })
                .map(|p| p.min(len))
                .collect();
            v.push(len);
            v
        }
    };
    ends.sort_unstable();
    ends.dedup();
    ends.retain(|&e| e > 0);
    ends
}

struct ItchReference {
    books: BTreeMap<Locate, ReferenceBook>,
    halted: BTreeSet<Locate>,
    next_taker: OrderId,
}

fn book_crossed(book: &OrderBook) -> bool {
    matches!((book.best_bid(), book.best_ask()), (Some(bid), Some(ask)) if bid >= ask)
}

fn crossed(snapshot: &Snapshot) -> bool {
    matches!(
        (snapshot.bids.first(), snapshot.asks.first()),
        (Some(bid), Some(ask)) if bid.price >= ask.price
    )
}

impl ItchReference {
    fn new() -> Self {
        Self {
            books: BTreeMap::new(),
            halted: BTreeSet::new(),
            next_taker: TAKER_ID_BASE,
        }
    }

    fn command(&mut self, msg: &Message) -> Option<Command> {
        let locate = msg.header().locate;
        Some(match *msg {
            Message::AddOrder {
                reference,
                buy,
                shares,
                price,
                ..
            } => Command::Limit {
                id: reference,
                side: if buy { Side::Buy } else { Side::Sell },
                price,
                qty: shares,
            },
            Message::OrderDelete { reference, .. } => Command::Cancel { id: reference },
            Message::OrderCancel {
                reference,
                cancelled_shares,
                ..
            } => Command::Reduce {
                id: reference,
                by: cancelled_shares,
            },
            Message::OrderReplace {
                original_reference,
                new_reference,
                shares,
                price,
                ..
            } => Command::Replace {
                id: original_reference,
                new_id: new_reference,
                price,
                qty: shares,
            },
            Message::OrderExecuted {
                reference,
                executed_shares,
                ..
            } => {
                let fallback = Command::Reduce {
                    id: reference,
                    by: executed_shares,
                };
                let snapshot = self.books.entry(locate).or_default().snapshot();
                let continuous = !self.halted.contains(&locate) && !crossed(&snapshot);
                let found = [(Side::Buy, &snapshot.bids), (Side::Sell, &snapshot.asks)]
                    .into_iter()
                    .find_map(|(side, levels)| {
                        levels.iter().enumerate().find_map(|(li, l)| {
                            l.orders
                                .iter()
                                .position(|&(id, _)| id == reference)
                                .map(|pos| (side, l.price, l.orders[pos].1, li == 0 && pos == 0))
                        })
                    });
                match found {
                    Some((side, price, qty, true))
                        if executed_shares > 0 && executed_shares <= qty && continuous =>
                    {
                        let id = self.next_taker;
                        self.next_taker += 1;
                        Command::Limit {
                            id,
                            side: match side {
                                Side::Buy => Side::Sell,
                                Side::Sell => Side::Buy,
                            },
                            price,
                            qty: executed_shares,
                        }
                    }
                    _ => fallback,
                }
            }
            _ => return None,
        })
    }

    fn apply(&mut self, msg: &Message, out: &mut Vec<(Locate, Event)>) -> Result<(), String> {
        let locate = msg.header().locate;
        let in_taker_space = match *msg {
            Message::AddOrder { reference, .. } => reference >= TAKER_ID_BASE,
            Message::OrderReplace { new_reference, .. } => new_reference >= TAKER_ID_BASE,
            _ => false,
        };
        if in_taker_space {
            return Err("reference in the taker range".into());
        }
        if let Message::StockTradingAction { state, .. } = *msg {
            let on = !matches!(state, b'H' | b'P' | b'Q');
            self.books.entry(locate).or_default().set_matching(on);
            if on {
                self.halted.remove(&locate);
            } else {
                self.halted.insert(locate);
            }
        }
        if let Some(cmd) = self.command(msg) {
            let mut events = Vec::new();
            self.books
                .entry(locate)
                .or_default()
                .apply(cmd, &mut events);
            out.extend(events.into_iter().map(|e| (locate, e)));
        }
        Ok(())
    }

    fn snapshot(&self, locate: Locate) -> Snapshot {
        self.books
            .get(&locate)
            .map(|b| b.snapshot())
            .unwrap_or_default()
    }
}

struct Oracle<'a> {
    bytes: &'a [u8],
    frames: &'a [Frame],
    replay: Replay,
    reference: Option<ItchReference>,
    done: usize,
}

impl Oracle<'_> {
    fn advance(&mut self, to: usize) -> Result<(), String> {
        while self.done < to {
            let f = &self.frames[self.done];
            let body = &self.bytes[f.start + 2..f.end];
            if let Ok(msg) = decode(body) {
                let applied = self.replay.apply(&msg);
                if let Some(reference) = self.reference.as_mut() {
                    let mut want = Vec::new();
                    let refused = reference.apply(&msg, &mut want).is_err();
                    let got: Vec<(Locate, Event)> = match &applied {
                        Ok(a) => a.events.iter().map(|&e| (a.locate, e)).collect(),
                        Err(_) => Vec::new(),
                    };
                    if refused != applied.is_err() || got != want {
                        return Err(format!(
                            "Replay and the reference disagree at message {}: {msg:?}\n  replay    {got:?} {:?}\n  reference {want:?}",
                            self.done,
                            applied.err()
                        ));
                    }
                }
            }
            self.done += 1;
        }
        Ok(())
    }
}

fn stats_diff(a: &Stats, b: &Stats) -> Option<String> {
    let fields: [(&str, u64, u64); 18] = [
        ("messages", a.messages, b.messages),
        ("book_messages", a.book_messages, b.book_messages),
        ("events", a.events, b.events),
        ("trades", a.trades, b.trades),
        ("exec_aggressor", a.exec_aggressor, b.exec_aggressor),
        (
            "exec_fallback_not_best_price",
            a.exec_fallback_not_best_price,
            b.exec_fallback_not_best_price,
        ),
        (
            "exec_fallback_behind_at_best",
            a.exec_fallback_behind_at_best,
            b.exec_fallback_behind_at_best,
        ),
        (
            "exec_fallback_unknown",
            a.exec_fallback_unknown,
            b.exec_fallback_unknown,
        ),
        (
            "exec_fallback_too_large",
            a.exec_fallback_too_large,
            b.exec_fallback_too_large,
        ),
        (
            "exec_fallback_zero_shares",
            a.exec_fallback_zero_shares,
            b.exec_fallback_zero_shares,
        ),
        ("c_price_differs", a.c_price_differs, b.c_price_differs),
        (
            "unexpected_trade_messages",
            a.unexpected_trade_messages,
            b.unexpected_trade_messages,
        ),
        (
            "exec_fallback_halted_or_crossed",
            a.exec_fallback_halted_or_crossed,
            b.exec_fallback_halted_or_crossed,
        ),
        (
            "unexpected_trade_messages_on_clean_trading_books",
            a.unexpected_trade_messages_on_clean_trading_books,
            b.unexpected_trade_messages_on_clean_trading_books,
        ),
        (
            "unexpected_trades",
            a.unexpected_trades,
            b.unexpected_trades,
        ),
        (
            "rejections_on_diverged_books",
            a.rejections_on_diverged_books,
            b.rejections_on_diverged_books,
        ),
        (
            "total_rejections",
            a.total_rejections(),
            b.total_rejections(),
        ),
        ("exec_fallback", a.exec_fallback(), b.exec_fallback()),
    ];
    for (name, x, y) in fields {
        if x != y {
            return Some(format!("stats.{name}: burst {x}, replay {y}"));
        }
    }
    if let Some(t) = (0..256).find(|&t| a.by_type[t] != b.by_type[t]) {
        return Some(format!(
            "stats.by_type[{:?}]: burst {}, replay {}",
            t as u8 as char, a.by_type[t], b.by_type[t]
        ));
    }
    if a.rejections != b.rejections {
        return Some(format!(
            "stats.rejections: burst {:?}, replay {:?}",
            a.rejections, b.rejections
        ));
    }
    None
}

fn locates_of(bytes: &[u8], frames: &[Frame]) -> Vec<Locate> {
    let mut set: BTreeSet<Locate> = [1, 2, 9999].into();
    for f in frames {
        let body = &bytes[f.start + 2..f.end];
        if body.len() >= 3 {
            set.insert(u16::from_be_bytes([body[1], body[2]]));
        }
    }
    set.into_iter().collect()
}

fn compare_state(
    burst: &Burst,
    oracle: &Oracle,
    locates: &[Locate],
    books: bool,
) -> Result<(), String> {
    if let Some(d) = stats_diff(burst.stats(), oracle.replay.stats()) {
        return Err(d);
    }
    for &l in locates {
        if burst.symbol(l) != oracle.replay.symbol(l) {
            return Err(format!("symbol of locate {l} differs"));
        }
        if burst.trading_state(l) != oracle.replay.trading_state(l) {
            return Err(format!(
                "trading state of locate {l}: burst {:?}, replay {:?}",
                burst.trading_state(l),
                oracle.replay.trading_state(l)
            ));
        }
        if burst.diverged(l) != oracle.replay.diverged(l) {
            return Err(format!("diverged flag of locate {l} differs"));
        }
    }
    if !books {
        return Ok(());
    }
    burst
        .check_invariants()
        .map_err(|e| format!("invariant broken: {e}"))?;
    for &l in locates {
        let got = burst.snapshot(l);
        let want = oracle
            .replay
            .book(l)
            .map(|b| b.snapshot())
            .unwrap_or_default();
        if got != want {
            return Err(format!(
                "book of locate {l} differs from Replay's: {}",
                first_difference(&got, &want)
            ));
        }
        if let Some(reference) = &oracle.reference
            && got != reference.snapshot(l)
        {
            return Err(format!("book of locate {l} differs from the reference"));
        }
    }
    Ok(())
}

fn first_difference(got: &Snapshot, want: &Snapshot) -> String {
    for (name, g, w) in [
        ("bid", &got.bids, &want.bids),
        ("ask", &got.asks, &want.asks),
    ] {
        for i in 0..g.len().max(w.len()) {
            if g.get(i) != w.get(i) {
                let show = |l: Option<&matching_engine::LevelSnapshot>| {
                    l.map(|l| {
                        format!(
                            "{} x {} {:?}",
                            l.price,
                            l.orders.len(),
                            &l.orders[..l.orders.len().min(6)]
                        )
                    })
                };
                return format!(
                    "{name} level {i}: burst {:?}, replay {:?}",
                    show(g.get(i)),
                    show(w.get(i))
                );
            }
        }
    }
    "none".into()
}

struct Checked {
    run_calls: u64,
    records: u64,
    errors: u64,
}

fn check(bytes: &[u8], cuts: Cuts, with_reference: bool, stride: u64) -> Result<Checked, String> {
    let (frames, whole) = frames_of(bytes);
    let locates = locates_of(bytes, &frames);
    let ends = slices(bytes, &frames, cuts);
    let mut oracle = Oracle {
        bytes,
        frames: &frames,
        replay: Replay::new(),
        reference: with_reference.then(ItchReference::new),
        done: 0,
    };
    let mut burst = Burst::new();
    let mut consumed = 0usize;
    let mut next_frame = 0usize;
    let mut out = Checked {
        run_calls: 0,
        records: 0,
        errors: 0,
    };
    let mut got: Vec<(u32, Locate, Event)> = Vec::new();
    let mut advanced = 0u64;
    let last = *ends.last().unwrap_or(&0);
    for &end in &ends {
        loop {
            let pending = &bytes[consumed..end];
            got.clear();
            let result = burst.run(pending, |records: &[Record]| {
                got.extend(records.iter().map(|r| (r.message(), r.locate(), r.event())));
            });
            out.run_calls += 1;
            out.records += got.len() as u64;
            let mut k = next_frame;
            let mut want: Vec<(u32, Locate, Event)> = Vec::new();
            let mut expected_error = None;
            while k < frames.len() && frames[k].end <= end {
                match &frames[k].outcome {
                    Outcome::Applied(events) => {
                        want.extend(events.iter().map(|&(l, e)| ((k - next_frame) as u32, l, e)))
                    }
                    Outcome::BadFrame(e) => {
                        expected_error = Some((frames[k].start - consumed, Cause::Frame(*e)));
                        break;
                    }
                    Outcome::Refused(e) => {
                        expected_error =
                            Some((frames[k].start - consumed, Cause::Replay(e.clone())));
                        break;
                    }
                }
                k += 1;
            }
            let ctx = format!(
                "run call {} over stream bytes {consumed}..{end}, messages {next_frame}..{k}",
                out.run_calls
            );
            let failed = expected_error.is_some();
            if got != want {
                let i = got.iter().zip(&want).take_while(|(a, b)| a == b).count();
                return Err(format!(
                    "{ctx}: records differ at record {i} of {} delivered, {} expected: burst {:?}, expected {:?}",
                    got.len(),
                    want.len(),
                    got.get(i),
                    want.get(i)
                ));
            }
            match (result, expected_error) {
                (Ok(n), None) => {
                    let want_n = frames[..k].last().map_or(0, |f| f.end).max(consumed) - consumed;
                    if n != want_n {
                        return Err(format!("{ctx}: run returned {n} bytes, expected {want_n}"));
                    }
                }
                (Ok(n), Some((offset, cause))) => {
                    return Err(format!(
                        "{ctx}: run returned Ok({n}), expected an error at byte {offset}: {}",
                        describe(&cause)
                    ));
                }
                (Err(e), None) => {
                    return Err(format!(
                        "{ctx}: run failed at byte {} with {}, expected no error",
                        e.offset,
                        describe(&e.cause)
                    ));
                }
                (Err(e), Some((offset, cause))) => {
                    if e.offset != offset || describe(&e.cause) != describe(&cause) {
                        return Err(format!(
                            "{ctx}: run failed at byte {} with {}, expected byte {offset} with {}",
                            e.offset,
                            describe(&e.cause),
                            describe(&cause)
                        ));
                    }
                }
            }
            let through = if failed { k + 1 } else { k };
            let moved = through > next_frame;
            oracle.advance(through)?;
            next_frame = through;
            consumed = if failed {
                frames[k].end
            } else {
                frames[..k].last().map_or(consumed, |f| f.end).max(consumed)
            };
            if moved {
                advanced += 1;
            }
            let books = (moved && advanced.is_multiple_of(stride)) || (end == last && !failed);
            if moved || end == last {
                compare_state(&burst, &oracle, &locates, books)
                    .map_err(|e| format!("{ctx}: {e}"))?;
            }
            if failed {
                out.errors += 1;
                continue;
            }
            break;
        }
    }
    if consumed != whole {
        return Err(format!(
            "stream ends with {consumed} bytes consumed, expected {whole}"
        ));
    }
    Ok(out)
}

fn describe(cause: &Cause) -> String {
    match cause {
        Cause::Frame(e) => format!("frame error {e:?}"),
        Cause::Replay(e) => format!("replay error {e:?}"),
    }
}

fn render(bytes: &[u8]) -> String {
    let (frames, whole) = frames_of(bytes);
    let mut s = String::new();
    for (i, f) in frames.iter().enumerate() {
        let body = &bytes[f.start + 2..f.end];
        match decode(body) {
            Ok(m) => s += &format!("  {i:>5} {m:?}\n"),
            Err(e) => s += &format!("  {i:>5} bad frame {e}: {body:02x?}\n"),
        }
    }
    if whole < bytes.len() {
        s += &format!("  tail {:02x?}\n", &bytes[whole..]);
    }
    s
}

fn shrink(bytes: &[u8], fails: impl Fn(&[u8]) -> bool) -> Vec<u8> {
    let (frames, whole) = frames_of(bytes);
    let mut parts: Vec<Vec<u8>> = frames
        .iter()
        .map(|f| bytes[f.start..f.end].to_vec())
        .collect();
    if whole < bytes.len() {
        parts.push(bytes[whole..].to_vec());
    }
    let mut chunk = parts.len().div_ceil(2).max(1);
    let mut tries = 0;
    let started = std::time::Instant::now();
    let budget = |tries: u32| tries < 3_000 && started.elapsed().as_secs() < 120;
    loop {
        let mut i = 0;
        while i < parts.len() && budget(tries) {
            let candidate: Vec<u8> = parts[..i]
                .iter()
                .chain(&parts[(i + chunk).min(parts.len())..])
                .flatten()
                .copied()
                .collect();
            tries += 1;
            if fails(&candidate) {
                parts.drain(i..(i + chunk).min(parts.len()));
            } else {
                i += chunk;
            }
        }
        if chunk == 1 || !budget(tries) {
            break;
        }
        chunk = chunk.div_ceil(2);
    }
    parts.concat()
}

fn check_or_report(
    name: &str,
    seed: u64,
    bytes: &[u8],
    cuts: Cuts,
    with_reference: bool,
    stride: u64,
) -> Checked {
    match check(bytes, cuts, with_reference, stride) {
        Ok(c) => c,
        Err(first) => {
            let fails = |b: &[u8]| check(b, cuts, with_reference, 1).is_err();
            let small = shrink(bytes, fails);
            let again = check(&small, cuts, with_reference, 1)
                .err()
                .unwrap_or_default();
            panic!(
                "{name}: stream seed {seed:#x}, cuts {cuts:?}: {first}\n\
                 shrunk to {} bytes, failing with: {again}\n{}",
                small.len(),
                render(&small)
            );
        }
    }
}

fn run_streams(name: &str, cuts: impl Fn(u64) -> Cuts, stride: u64) {
    let started = std::time::Instant::now();
    let (mut calls, mut records, mut errors, mut bytes) = (0, 0, 0, 0);
    for i in 0..streams() {
        let s = seed(i);
        let f = feed::stream(s);
        assert_eq!(
            frames_of(&f.bytes).0.len(),
            f.frames,
            "the generator miscounted its frames"
        );
        let c = check_or_report(name, s, &f.bytes, cuts(s), true, stride);
        calls += c.run_calls;
        records += c.records;
        errors += c.errors;
        bytes += f.bytes.len();
    }
    println!(
        "{name}: {} streams, {bytes} bytes, {calls} run calls, {records} records, {errors} errors resumed, {:.1} s",
        streams(),
        started.elapsed().as_secs_f64()
    );
}

#[test]
fn record_is_flat_and_32_bytes() {
    assert_eq!(std::mem::size_of::<Record>(), 32);
}

#[test]
fn streams_all_at_once() {
    run_streams("all at once", |_| Cuts::AllAtOnce, 1);
}

#[test]
fn streams_one_message_at_a_time() {
    run_streams("one message at a time", |_| Cuts::OneMessage, 16);
}

#[test]
fn streams_one_byte_at_a_time() {
    run_streams("one byte at a time", |_| Cuts::OneByte, 16);
}

#[test]
fn streams_cut_at_random() {
    run_streams("random cuts", |s| Cuts::Random(s ^ 0x5EED), 1);
    run_streams("random cuts, second set", |s| Cuts::Random(s ^ 0xC0FFEE), 1);
}

#[test]
fn giant_sweep_against_replay() {
    let f = feed::giant_sweep(seed(0), GIANT_MAKERS);
    for cuts in [Cuts::AllAtOnce, Cuts::Random(7)] {
        check_or_report("giant sweep", seed(0), &f.bytes, cuts, false, 1);
    }
}

#[test]
fn every_stream_ends_with_the_same_books_however_it_is_cut() {
    let f = feed::stream(seed(1));
    let snapshot_after = |cuts: Cuts| {
        let (frames, _) = frames_of(&f.bytes);
        let mut burst = Burst::new();
        let mut consumed = 0;
        for end in slices(&f.bytes, &frames, cuts) {
            while consumed < end {
                match burst.run(&f.bytes[consumed..end], |_| {}) {
                    Ok(n) => {
                        consumed += n;
                        break;
                    }
                    Err(e) => {
                        let at = consumed + e.offset;
                        let len = usize::from(u16::from_be_bytes([f.bytes[at], f.bytes[at + 1]]));
                        consumed = at + 2 + len;
                    }
                }
            }
        }
        locates_of(&f.bytes, &frames)
            .into_iter()
            .map(|l| burst.snapshot(l))
            .collect::<Vec<_>>()
    };
    let whole = snapshot_after(Cuts::AllAtOnce);
    assert_eq!(whole, snapshot_after(Cuts::OneMessage));
    assert_eq!(whole, snapshot_after(Cuts::Random(3)));
}

fn directory(locate: Locate, symbol: &[u8; 8]) -> Vec<u8> {
    let mut m = vec![0, 39, b'R'];
    m.extend_from_slice(&locate.to_be_bytes());
    m.extend_from_slice(&[0; 8]);
    m.extend_from_slice(symbol);
    m.extend_from_slice(b"QN\0\0\0dNCZ PNN1N\0\0\0\0N");
    m
}

#[test]
fn the_latest_directory_message_names_the_locate() {
    let mut bytes = directory(7, b"FIRST   ");
    bytes.extend(directory(8, b"OTHER   "));
    bytes.extend(directory(7, b"SECOND  "));
    let (frames, _) = frames_of(&bytes);
    assert_eq!(frames.len(), 3);
    for cuts in [Cuts::AllAtOnce, Cuts::OneMessage] {
        let mut burst = Burst::new();
        let mut start = 0;
        for end in slices(&bytes, &frames, cuts) {
            start += burst.run(&bytes[start..end], |_| {}).unwrap();
        }
        assert_eq!(start, bytes.len());
        assert_eq!(burst.symbol(7), Some(*b"SECOND  "));
        assert_eq!(burst.symbol(8), Some(*b"OTHER   "));
        assert_eq!(burst.symbol(9), None);
        check(&bytes, cuts, true, 1).unwrap();
    }
}

fn apply_config() -> Config {
    let cases = std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_CASES);
    Config {
        cases,
        rng_seed: proptest::test_runner::RngSeed::Fixed(0xB0B5_7A99),
        failure_persistence: None,
        ..Config::default()
    }
}

const APPLY_LOCATES: [Locate; 3] = [0, 3, 300];

proptest! {
    #![proptest_config(apply_config())]

    #[test]
    fn apply_matches_the_reference(
        cmds in commands::commands(),
        books in prop::collection::vec(0..APPLY_LOCATES.len(), 200),
        switches in prop::collection::vec(prop::option::weighted(0.05, any::<bool>()), 200),
    ) {
        let mut burst = Burst::new();
        let mut references: HashMap<Locate, ReferenceBook> =
            APPLY_LOCATES.iter().map(|&l| (l, ReferenceBook::new())).collect();
        let mut got = Vec::new();
        let mut want = Vec::new();
        for (i, ((&cmd, &l), &switch)) in cmds.iter().zip(&books).zip(&switches).enumerate() {
            let locate = APPLY_LOCATES[l];
            if let Some(on) = switch {
                burst.set_matching(locate, on);
                references.entry(locate).or_default().set_matching(on);
            }
            got.clear();
            want.clear();
            burst.apply(locate, cmd, &mut got);
            let reference = references.entry(locate).or_default();
            reference.apply(cmd, &mut want);
            prop_assert_eq!(&got, &want, "events differ at command {} on locate {}: {:?}", i, locate, cmd);
            prop_assert_eq!(burst.snapshot(locate), reference.snapshot(), "books differ after command {}", i);
            if (i % INVARIANT_EVERY == 0 || i + 1 == cmds.len())
                && let Err(e) = burst.check_invariants()
            {
                prop_assert!(false, "invariant broken after command {}: {:?}: {}", i, cmd, e);
            }
        }
        for l in APPLY_LOCATES {
            let want = references.get(&l).map(|r| r.snapshot()).unwrap_or_default();
            prop_assert_eq!(burst.snapshot(l), want);
        }
        prop_assert_eq!(burst.snapshot(9), Snapshot::default());
    }
}

#[derive(Default)]
struct Reached(BTreeMap<&'static str, u64>);

impl Reached {
    fn hit(&mut self, case: &'static str) {
        *self.0.entry(case).or_default() += 1;
    }
}

const CASES: &[&str] = &[
    "add then remove within 4 messages",
    "replace chain within 4 messages",
    "remove or replace before the add of that id",
    "add crosses an order added within 4 messages",
    "add locks an order added within 4 messages",
    "add would cross an order deleted within 4 messages",
    "one order sweeps 200 or more makers",
    "one order sweeps more than 70,000 makers",
    "cancel at the front of a queue 200 deep",
    "cancel in the middle of a queue 200 deep",
    "cancel at the back of a queue 200 deep",
    "level emptied and refilled 3 times",
    "price jumps 20,000 or more and comes back",
    "price 0",
    "price 1",
    "price 2",
    "price u32::MAX - 2",
    "price u32::MAX - 1",
    "price u32::MAX",
    "off-cent price in a cent book",
    "sub-dollar price",
    "id reused after leaving the book",
    "id duplicated while resting",
    "id resting on two books at once",
    "id 0 accepted",
    "id at or above 2^29 accepted",
    "id at or above 2^32 accepted",
    "id just under 2^63 accepted",
    "add in the taker range refused",
    "replace into the taker range refused",
    "delete or execution naming the taker range",
    "locate 0",
    "locate 16383",
    "locate 16384",
    "locate 65535",
    "add of zero shares",
    "replace to zero shares",
    "partial cancel of zero shares",
    "execution of zero shares",
    "partial cancel at the front",
    "partial cancel behind the front",
    "partial cancel behind the best price",
    "partial cancel of an unknown order",
    "partial cancel too large",
    "partial cancel of the whole order",
    "partial cancel of part of the order",
    "execution as aggressor, whole",
    "execution as aggressor, partial",
    "execution behind the front at the best price",
    "execution behind the best price",
    "execution of an unknown order",
    "execution too large",
    "C execution at a different price",
    "H message",
    "add or replace rests across the book while halted",
    "trading resumes on a crossed book",
    "execution on a halted or crossed book",
    "R message",
    "S message",
    "every ignored message type",
    "more than 5,000 ignored messages between commands",
    "bad frame: empty",
    "bad frame: unknown type",
    "bad frame: bad length",
    "bad frame: bad side",
    "bad frame: bad printable",
    "stream ends inside a frame",
];

fn observe(bytes: &[u8], reached: &mut Reached) {
    let mut replay = Replay::new();
    let mut at = 0;
    let mut accepted: HashMap<(Locate, OrderId), usize> = HashMap::new();
    let mut replaced_into: HashMap<(Locate, OrderId), usize> = HashMap::new();
    let mut unknown_named: HashMap<(Locate, OrderId), usize> = HashMap::new();
    let mut left: BTreeSet<(Locate, OrderId)> = BTreeSet::new();
    let mut deleted: Vec<(usize, Locate, Side, Price)> = Vec::new();
    let mut empties: HashMap<(Locate, bool, Price), (bool, u32)> = HashMap::new();
    let mut last_add: HashMap<Locate, (Price, Option<Price>)> = HashMap::new();
    let mut ignored_seen: BTreeSet<u8> = BTreeSet::new();
    let mut quiet = 0u64;
    let mut used_locates: BTreeSet<Locate> = BTreeSet::new();
    let mut i = 0usize;
    loop {
        let (body, used) = match split_frame(&bytes[at..]) {
            Ok(Some(x)) => x,
            Ok(None) => break,
            Err(_) => {
                reached.hit("stream ends inside a frame");
                break;
            }
        };
        at += used;
        i += 1;
        let msg = match decode(body) {
            Ok(m) => m,
            Err(e) => {
                reached.hit(match e {
                    ItchError::Empty => "bad frame: empty",
                    ItchError::UnknownType { .. } => "bad frame: unknown type",
                    ItchError::BadLength { .. } => "bad frame: bad length",
                    ItchError::BadField { field: "side", .. } => "bad frame: bad side",
                    _ => "bad frame: bad printable",
                });
                continue;
            }
        };
        let locate = msg.header().locate;
        let book = replay.book(locate);
        let order_of = |id: OrderId| book.and_then(|b| b.order(id));
        let named = match msg {
            Message::OrderDelete { reference, .. }
            | Message::OrderCancel { reference, .. }
            | Message::OrderExecuted { reference, .. } => Some(reference),
            Message::OrderReplace {
                original_reference, ..
            } => Some(original_reference),
            _ => None,
        };
        let before = named.and_then(order_of);
        let front = before.and_then(|o| book.and_then(|b| b.front_order(o.side)));
        let best = before.and_then(|o| {
            book.and_then(|b| match o.side {
                Side::Buy => b.best_bid(),
                Side::Sell => b.best_ask(),
            })
        });
        let cancels = matches!(
            msg,
            Message::OrderDelete { .. } | Message::OrderCancel { .. }
        );
        let queue = before.filter(|_| cancels).and_then(|o| {
            book.and_then(|b| {
                let s = b.snapshot();
                let levels = if o.side == Side::Buy { s.bids } else { s.asks };
                levels.into_iter().find(|l| l.price == o.price).map(|l| {
                    let pos = l
                        .orders
                        .iter()
                        .position(|&(id, _)| Some(id) == named)
                        .unwrap_or(0);
                    (pos, l.orders.len())
                })
            })
        });
        let stats_before = replay.stats().clone();
        let crossed_before = book.is_some_and(book_crossed);
        let is_book = matches!(
            msg,
            Message::AddOrder { .. }
                | Message::OrderDelete { .. }
                | Message::OrderCancel { .. }
                | Message::OrderExecuted { .. }
                | Message::OrderReplace { .. }
        );
        match msg {
            Message::Other { kind, .. } => {
                ignored_seen.insert(kind);
            }
            Message::StockTradingAction { state, .. } => {
                reached.hit("H message");
                if state == b'T' && book.is_some_and(book_crossed) {
                    reached.hit("trading resumes on a crossed book");
                }
            }
            Message::StockDirectory { .. } => reached.hit("R message"),
            Message::SystemEvent { .. } => reached.hit("S message"),
            _ => {}
        }
        if is_book {
            used_locates.insert(locate);
            if quiet > 5_000 {
                reached.hit("more than 5,000 ignored messages between commands");
            }
            quiet = 0;
            match locate {
                0 => reached.hit("locate 0"),
                16383 => reached.hit("locate 16383"),
                16384 => reached.hit("locate 16384"),
                65535 => reached.hit("locate 65535"),
                _ => {}
            }
        } else {
            quiet += 1;
        }
        let result = replay.apply(&msg);
        let events: Vec<Event> = match result {
            Ok(a) => a.events.to_vec(),
            Err(ReplayError::ReferenceInTakerSpace { .. }) => {
                reached.hit(if matches!(msg, Message::AddOrder { .. }) {
                    "add in the taker range refused"
                } else {
                    "replace into the taker range refused"
                });
                continue;
            }
            Err(e) => panic!("unexpected replay error {e}"),
        };
        let stats = replay.stats();
        let book = replay.book(locate);
        let recent = |m: &HashMap<(Locate, OrderId), usize>, id| {
            m.get(&(locate, id)).is_some_and(|&j| i - j <= 4)
        };
        let trades: Vec<(OrderId, Price)> = events
            .iter()
            .filter_map(|e| match *e {
                Event::Trade {
                    maker_id, price, ..
                } => Some((maker_id, price)),
                _ => None,
            })
            .collect();
        if trades.len() >= 200 {
            reached.hit("one order sweeps 200 or more makers");
        }
        if trades.len() > 70_000 {
            reached.hit("one order sweeps more than 70,000 makers");
        }
        if let Some(id) = named
            && id >= TAKER_ID_BASE
        {
            reached.hit("delete or execution naming the taker range");
        }
        if let Some(id) = named
            && before.is_none()
        {
            unknown_named.insert((locate, id), i);
        }
        for e in &events {
            match *e {
                Event::Cancelled { id, .. }
                | Event::Reduced {
                    id, remaining: 0, ..
                }
                | Event::Replaced { old_id: id, .. }
                | Event::Filled { id }
                    if id < TAKER_ID_BASE =>
                {
                    if recent(&accepted, id) {
                        reached.hit("add then remove within 4 messages");
                    }
                    left.insert((locate, id));
                }
                _ => {}
            }
            if let Event::Replaced { old_id, new_id } = *e {
                if recent(&replaced_into, old_id) {
                    reached.hit("replace chain within 4 messages");
                }
                replaced_into.insert((locate, new_id), i);
            }
        }
        if let Some((pos, len)) = queue
            && len >= 200
            && matches!(
                msg,
                Message::OrderDelete { .. } | Message::OrderCancel { .. }
            )
        {
            reached.hit(if pos == 0 {
                "cancel at the front of a queue 200 deep"
            } else if pos + 1 == len {
                "cancel at the back of a queue 200 deep"
            } else {
                "cancel in the middle of a queue 200 deep"
            });
        }
        if let Some(o) = before {
            let gone = book.is_none_or(|b| !b.depth(o.side).iter().any(|l| l.price == o.price));
            if gone {
                let e = empties
                    .entry((locate, o.side == Side::Buy, o.price))
                    .or_default();
                e.0 = true;
            }
            if matches!(msg, Message::OrderDelete { .. }) {
                deleted.push((i, locate, o.side, o.price));
            }
        }
        if let Message::OrderCancel {
            cancelled_shares, ..
        } = msg
        {
            reached.hit(match before {
                None => "partial cancel of an unknown order",
                Some(_) if cancelled_shares == 0 => "partial cancel of zero shares",
                Some(o) if cancelled_shares > o.qty => "partial cancel too large",
                Some(o) if cancelled_shares == o.qty => "partial cancel of the whole order",
                Some(_) => "partial cancel of part of the order",
            });
            if let Some(o) = before {
                reached.hit(if front == named {
                    "partial cancel at the front"
                } else if best == Some(o.price) {
                    "partial cancel behind the front"
                } else {
                    "partial cancel behind the best price"
                });
            }
        }
        if let Message::OrderExecuted {
            executed_shares, ..
        } = msg
        {
            let d = |f: fn(&Stats) -> u64| f(stats) > f(&stats_before);
            if d(|s| s.exec_aggressor) {
                reached.hit(if before.is_some_and(|o| o.qty == executed_shares) {
                    "execution as aggressor, whole"
                } else {
                    "execution as aggressor, partial"
                });
            }
            for (f, case) in [
                (
                    (|s: &Stats| s.exec_fallback_behind_at_best) as fn(&Stats) -> u64,
                    "execution behind the front at the best price",
                ),
                (
                    |s: &Stats| s.exec_fallback_not_best_price,
                    "execution behind the best price",
                ),
                (
                    |s: &Stats| s.exec_fallback_unknown,
                    "execution of an unknown order",
                ),
                (|s: &Stats| s.exec_fallback_too_large, "execution too large"),
                (
                    |s: &Stats| s.exec_fallback_zero_shares,
                    "execution of zero shares",
                ),
                (
                    |s: &Stats| s.c_price_differs,
                    "C execution at a different price",
                ),
                (
                    |s: &Stats| s.exec_fallback_halted_or_crossed,
                    "execution on a halted or crossed book",
                ),
            ] {
                if d(f) {
                    reached.hit(case);
                }
            }
        }
        if matches!(msg, Message::AddOrder { .. } | Message::OrderReplace { .. })
            && !crossed_before
            && book.is_some_and(|b| !b.matching() && book_crossed(b))
        {
            reached.hit("add or replace rests across the book while halted");
        }
        if let Message::OrderReplace { shares: 0, .. } = msg
            && matches!(
                events.first(),
                Some(Event::Rejected {
                    reason: RejectReason::ZeroQuantity,
                    ..
                })
            )
        {
            reached.hit("replace to zero shares");
        }
        if let Message::AddOrder {
            reference,
            buy,
            price,
            ..
        } = msg
        {
            let side = if buy { Side::Buy } else { Side::Sell };
            match events.first() {
                Some(Event::Rejected {
                    reason: RejectReason::ZeroQuantity,
                    ..
                }) => reached.hit("add of zero shares"),
                Some(Event::Rejected {
                    reason: RejectReason::DuplicateOrderId,
                    ..
                }) => reached.hit("id duplicated while resting"),
                Some(Event::Accepted { .. }) => {
                    if left.contains(&(locate, reference)) {
                        reached.hit("id reused after leaving the book");
                    }
                    if recent(&unknown_named, reference) {
                        reached.hit("remove or replace before the add of that id");
                    }
                    match reference {
                        0 => reached.hit("id 0 accepted"),
                        r if r >= TAKER_ID_BASE - (1 << 10) => {
                            reached.hit("id just under 2^63 accepted")
                        }
                        r if r >= 1 << 32 => reached.hit("id at or above 2^32 accepted"),
                        r if r >= 1 << 29 => reached.hit("id at or above 2^29 accepted"),
                        _ => {}
                    }
                    if book.is_some_and(|b| b.order(reference).is_some())
                        && used_locates.iter().any(|&l| {
                            l != locate
                                && replay.book(l).is_some_and(|b| b.order(reference).is_some())
                        })
                    {
                        reached.hit("id resting on two books at once");
                    }
                    for &(maker, p) in &trades {
                        if recent(&accepted, maker) {
                            reached.hit(if p == price {
                                "add locks an order added within 4 messages"
                            } else {
                                "add crosses an order added within 4 messages"
                            });
                        }
                    }
                    accepted.insert((locate, reference), i);
                    if let Some(k) = EXTREME_NAMES.iter().position(|&(p, _)| p == price) {
                        reached.hit(EXTREME_NAMES[k].1);
                    }
                    if price > 0 && price < 10_000 {
                        reached.hit("sub-dollar price");
                    }
                    if price % 100 != 0
                        && price >= 10_000
                        && book.is_some_and(|b| {
                            let s = b.snapshot();
                            s.bids
                                .iter()
                                .chain(&s.asks)
                                .any(|l| l.price % 100 == 0 && l.price >= 10_000)
                        })
                    {
                        reached.hit("off-cent price in a cent book");
                    }
                    if deleted.iter().any(|&(j, l, s, p)| {
                        l == locate
                            && i - j <= 4
                            && s != side
                            && match side {
                                Side::Buy => price >= p,
                                Side::Sell => price <= p,
                            }
                    }) {
                        reached.hit("add would cross an order deleted within 4 messages");
                    }
                    if let Some(e) = empties.get_mut(&(locate, buy, price))
                        && e.0
                        && book.is_some_and(|b| b.depth(side).iter().any(|l| l.price == price))
                    {
                        e.0 = false;
                        e.1 += 1;
                        if e.1 == 3 {
                            reached.hit("level emptied and refilled 3 times");
                        }
                    }
                    let (prev, jumped_from) =
                        last_add.get(&locate).copied().unwrap_or((price, None));
                    let jump = price.abs_diff(prev) >= 20_000;
                    let from = match jumped_from {
                        Some(origin) if price.abs_diff(origin) < prev.abs_diff(origin) / 4 => {
                            reached.hit("price jumps 20,000 or more and comes back");
                            None
                        }
                        Some(origin) => Some(origin),
                        None if jump => Some(prev),
                        None => None,
                    };
                    last_add.insert(locate, (price, from));
                }
                _ => {}
            }
        }
        for e in &events {
            if let Event::Replaced { new_id, .. } = *e {
                accepted.insert((locate, new_id), i);
            }
        }
        deleted.retain(|&(j, ..)| i - j <= 4);
    }
    if ignored_seen.len() == feed::IGNORED.len() {
        reached.hit("every ignored message type");
    }
}

const EXTREME_NAMES: [(Price, &str); 6] = [
    (0, "price 0"),
    (1, "price 1"),
    (2, "price 2"),
    (u32::MAX - 2, "price u32::MAX - 2"),
    (u32::MAX - 1, "price u32::MAX - 1"),
    (u32::MAX, "price u32::MAX"),
];

#[test]
fn generator_reaches_every_case() {
    let mut reached = Reached::default();
    for i in 0..DEFAULT_STREAMS {
        observe(&feed::stream(seed(i)).bytes, &mut reached);
    }
    observe(
        &feed::giant_sweep(seed(0), GIANT_MAKERS).bytes,
        &mut reached,
    );
    for case in CASES {
        println!("{:>8}  {case}", reached.0.get(case).copied().unwrap_or(0));
    }
    let missing: Vec<&str> = CASES
        .iter()
        .copied()
        .filter(|c| !reached.0.contains_key(c))
        .collect();
    assert!(missing.is_empty(), "cases never reached: {missing:#?}");
    let unlisted: Vec<&&str> = reached.0.keys().filter(|k| !CASES.contains(k)).collect();
    assert!(
        unlisted.is_empty(),
        "cases reached but not listed: {unlisted:?}"
    );
}
