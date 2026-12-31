//! Replays an ITCH 5.0 file through one book per instrument and prints the summary counts and the golden replay hash.
//! It optionally records them or checks them against a recorded file, exiting with status 1 on any difference.
//! `--engine burst` replays through `Burst`; `--compare` checks every event of `Burst` against `Replay`.
//! `--book-hashes FILE` also writes one hash per book, over its events and its final state.

#[path = "../harness/golden.rs"]
mod golden;
#[path = "../harness/stream.rs"]
mod stream;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use matching_engine::burst::{Burst, BurstError, Cause};
use matching_engine::itch::{Frames, ItchError, Locate, split_frame};
use matching_engine::replay::{CommandKind, Replay, Stats, TAKER_ID_BASE};
use matching_engine::{Event, OrderId, RejectReason, Side};
use sha2::{Digest, Sha256};

use golden::{BurstState, PERIOD, ReplayHasher, encode_book, encode_event, hex};
use stream::{ChunkReader, DEFAULT_CHUNK};

enum Mode {
    Print,
    Write(PathBuf),
    Check(PathBuf),
    Compare,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Engine {
    Single,
    Burst,
}

struct Args {
    mode: Mode,
    engine: Engine,
    limit: Option<u64>,
    diagnose: bool,
    snapshot_every: u64,
    book_hashes: Option<PathBuf>,
    file: PathBuf,
}

const USAGE: &str = "usage: replay [--write GOLDEN | --check GOLDEN | --compare] [--engine single|burst] \
                     [--limit N] [--diagnose] [--snapshot-every N] [--book-hashes FILE] FILE";

fn parse_args() -> Result<Args, String> {
    let mut mode = Mode::Print;
    let mut engine = Engine::Single;
    let mut limit = None;
    let mut diagnose = false;
    let mut snapshot_every = PERIOD;
    let mut book_hashes = None;
    let mut file = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--write" => mode = Mode::Write(args.next().ok_or("--write needs a path")?.into()),
            "--check" => mode = Mode::Check(args.next().ok_or("--check needs a path")?.into()),
            "--limit" => {
                let n = args.next().ok_or("--limit needs a number")?;
                limit = Some(n.parse().map_err(|_| format!("bad --limit {n}"))?);
            }
            "--diagnose" => diagnose = true,
            "--book-hashes" => {
                book_hashes = Some(args.next().ok_or("--book-hashes needs a path")?.into())
            }
            "--compare" => mode = Mode::Compare,
            "--engine" => {
                engine = match args.next().as_deref() {
                    Some("single") => Engine::Single,
                    Some("burst") => Engine::Burst,
                    other => return Err(format!("--engine takes single or burst, not {other:?}")),
                }
            }
            "--snapshot-every" => {
                let n = args.next().ok_or("--snapshot-every needs a number")?;
                snapshot_every = n
                    .parse()
                    .ok()
                    .filter(|&k| k > 0)
                    .ok_or(format!("bad --snapshot-every {n}"))?;
            }
            _ if arg.starts_with("--") => return Err(format!("unknown option {arg}")),
            _ => file = Some(PathBuf::from(arg)),
        }
    }
    if (diagnose || book_hashes.is_some())
        && (engine == Engine::Burst || matches!(mode, Mode::Compare))
    {
        return Err("--diagnose and --book-hashes need the single engine and no --compare".into());
    }
    Ok(Args {
        mode,
        engine,
        limit,
        diagnose,
        snapshot_every,
        book_hashes,
        file: file.ok_or(USAGE)?,
    })
}

fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };
    let started = Instant::now();
    if let Mode::Compare = args.mode {
        let result = compare(&args.file, args.limit, args.snapshot_every);
        eprintln!("compare took {:.1} s", started.elapsed().as_secs_f64());
        return match result {
            Ok(report) => {
                println!("{report}");
                ExitCode::SUCCESS
            }
            Err(Failure::Differs(msg)) => {
                eprintln!("DIFFERENCE: {msg}");
                ExitCode::from(1)
            }
            Err(Failure::Other(msg)) => {
                eprintln!("compare failed: {msg}");
                ExitCode::from(2)
            }
        };
    }
    let result = match args.engine {
        Engine::Single => run(
            &args.file,
            args.limit,
            args.diagnose,
            args.book_hashes.as_deref(),
        ),
        Engine::Burst => run_burst(&args.file, args.limit),
    };
    let lines = match result {
        Ok(lines) => lines,
        Err(e) => {
            eprintln!("replay failed: {e}");
            return ExitCode::from(2);
        }
    };
    eprintln!("replay took {:.1} s", started.elapsed().as_secs_f64());
    let text: String = lines.iter().map(|(k, v)| format!("{k} {v}\n")).collect();
    print!("{text}");
    match args.mode {
        Mode::Print => ExitCode::SUCCESS,
        Mode::Write(path) => match std::fs::write(&path, &text) {
            Ok(()) => {
                eprintln!("wrote {}", path.display());
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("cannot write {}: {e}", path.display());
                ExitCode::from(2)
            }
        },
        Mode::Check(path) => check(&path, &lines),
        Mode::Compare => unreachable!("handled above"),
    }
}

fn check(path: &Path, computed: &[(String, String)]) -> ExitCode {
    let recorded = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) => {
            eprintln!("cannot read {}: {e}", path.display());
            return ExitCode::from(2);
        }
    };
    let recorded: Vec<(String, String)> = recorded
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| match l.split_once(' ') {
            Some((k, v)) => (k.to_string(), v.to_string()),
            None => (l.to_string(), String::new()),
        })
        .collect();
    let mut mismatches = 0;
    let lookup = |list: &[(String, String)], key: &str| {
        list.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
    };
    let mut keys: Vec<&str> = recorded.iter().map(|(k, _)| k.as_str()).collect();
    for (k, _) in computed {
        if !keys.contains(&k.as_str()) {
            keys.push(k);
        }
    }
    for key in keys {
        if key == "input_file" {
            continue;
        }
        let want = lookup(&recorded, key);
        let got = lookup(computed, key);
        if want != got {
            mismatches += 1;
            eprintln!(
                "MISMATCH {key}: recorded {} computed {}",
                want.as_deref().unwrap_or("(missing)"),
                got.as_deref().unwrap_or("(missing)")
            );
        }
    }
    if mismatches == 0 {
        eprintln!("golden check passed against {}", path.display());
        ExitCode::SUCCESS
    } else {
        eprintln!(
            "golden check FAILED against {}: {mismatches} line(s) differ",
            path.display()
        );
        ExitCode::from(1)
    }
}

fn run(
    file: &Path,
    limit: Option<u64>,
    diagnose: bool,
    book_hashes: Option<&Path>,
) -> Result<Vec<(String, String)>, String> {
    let mut reader = ChunkReader::open(file, DEFAULT_CHUNK).map_err(|e| e.to_string())?;
    let mut input_sha = Sha256::new();
    let mut input_bytes = 0u64;
    let mut consumed_bytes = 0u64;
    let mut replay = Replay::new();
    let mut hasher = ReplayHasher::new();
    let mut next_progress = 50_000_000u64;
    let mut diag = Diagnostics::default();
    let mut books = BookHashes::default();
    'file: loop {
        let new = reader.fill().map_err(|e| e.to_string())?;
        let data = reader.data();
        input_sha.update(&data[data.len() - new..]);
        input_bytes += new as u64;
        if data.is_empty() {
            break;
        }
        let mut frames = Frames::new(data);
        while let Some(item) = frames.next() {
            let msg = match item {
                Ok(msg) => msg,
                Err(ItchError::Truncated { .. }) if !reader.eof() => break,
                Err(e) => {
                    return Err(format!(
                        "bad frame at byte {}: {e}",
                        consumed_bytes + frames.offset() as u64
                    ));
                }
            };
            let before = diagnose.then(|| Before::capture(&replay, &msg));
            let applied = replay.apply(&msg).map_err(|e| e.to_string())?;
            hasher.events(applied.locate, applied.events);
            if book_hashes.is_some() {
                books.events(applied.locate, applied.events);
            }
            hasher.after_message(&msg, &replay);
            if let Some(before) = before {
                diag.record(&before, &msg, &replay);
            }
            let n = replay.stats().messages;
            if n >= next_progress {
                eprintln!(
                    "  {n} messages, {:.1} GB",
                    (consumed_bytes + frames.offset() as u64) as f64 / 1e9
                );
                next_progress += 50_000_000;
            }
            if limit.is_some_and(|l| n >= l) {
                break 'file;
            }
        }
        let used = frames.offset();
        consumed_bytes += used as u64;
        reader.consume(used);
    }
    if diagnose {
        diag.print();
    }
    if let Some(path) = book_hashes {
        books.write(path, &replay)?;
    }
    let complete = limit.is_none();
    let hash = hasher.finish(&replay);
    let mut totals = Totals::default();
    for (locate, book) in replay.books() {
        let orders: usize = [Side::Buy, Side::Sell]
            .into_iter()
            .flat_map(|side| book.depth(side))
            .map(|l| l.order_count)
            .sum();
        totals.add(replay.diverged(locate), orders);
    }
    Ok(summary(
        file,
        replay.stats(),
        &totals,
        complete,
        input_bytes,
        input_sha,
        hash,
    ))
}

#[derive(Default)]
struct BookHashes {
    books: BTreeMap<Locate, BookHash>,
    buf: Vec<u8>,
}

#[derive(Default)]
struct BookHash {
    sha: Sha256,
    events: u64,
    takers: u64,
    last_taker: OrderId,
}

impl BookHash {
    fn local(&mut self, id: &mut OrderId) {
        if *id >= TAKER_ID_BASE {
            if *id != self.last_taker {
                self.last_taker = *id;
                self.takers += 1;
            }
            *id = TAKER_ID_BASE + self.takers;
        }
    }
}

impl BookHashes {
    fn events(&mut self, locate: Locate, events: &[Event]) {
        if events.is_empty() {
            return;
        }
        self.buf.clear();
        let book = self.books.entry(locate).or_default();
        for &event in events {
            let mut event = event;
            match &mut event {
                Event::Accepted { id }
                | Event::Filled { id }
                | Event::Cancelled { id, .. }
                | Event::Reduced { id, .. }
                | Event::Rejected { id, .. } => book.local(id),
                Event::Trade {
                    taker_id, maker_id, ..
                } => {
                    book.local(taker_id);
                    book.local(maker_id);
                }
                Event::Replaced { old_id, new_id } => {
                    book.local(old_id);
                    book.local(new_id);
                }
            }
            encode_event(&mut self.buf, locate, &event);
        }
        book.sha.update(&self.buf);
        book.events += events.len() as u64;
    }

    fn write(mut self, path: &Path, replay: &Replay) -> Result<(), String> {
        for (locate, _) in replay.books() {
            self.books.entry(locate).or_default();
        }
        let mut text = String::new();
        for (
            locate,
            BookHash {
                mut sha, events, ..
            },
        ) in self.books
        {
            let snapshot = replay
                .book(locate)
                .map(|b| b.snapshot())
                .unwrap_or_default();
            let mut state = Vec::new();
            encode_book(&mut state, locate, &snapshot);
            sha.update(&state);
            let symbol = replay
                .symbol(locate)
                .map(|s| String::from_utf8_lossy(&s).trim().to_string())
                .unwrap_or_else(|| "-".into());
            let orders: usize = snapshot
                .bids
                .iter()
                .chain(&snapshot.asks)
                .map(|l| l.orders.len())
                .sum();
            text += &format!(
                "{locate} {symbol} {events} {orders} {}\n",
                hex(&sha.finalize())
            );
        }
        std::fs::write(path, text).map_err(|e| format!("cannot write {}: {e}", path.display()))
    }
}

#[derive(Default)]
struct Totals {
    diverged: u64,
    books: u64,
    orders: u64,
}

impl Totals {
    fn add(&mut self, diverged: bool, orders: usize) {
        self.diverged += u64::from(diverged);
        if orders > 0 {
            self.books += 1;
            self.orders += orders as u64;
        }
    }
}

struct Cut {
    bytes: usize,
    messages: u64,
    system_event: Option<u8>,
}

fn next_cut(data: &[u8], done: u64, every: u64, limit: Option<u64>) -> Cut {
    let mut cut = Cut {
        bytes: 0,
        messages: 0,
        system_event: None,
    };
    while let Ok(Some((body, used))) = split_frame(&data[cut.bytes..]) {
        cut.bytes += used;
        cut.messages += 1;
        let position = done + cut.messages;
        if body.len() == 12 && body[0] == b'S' {
            cut.system_event = Some(body[11]);
            break;
        }
        if position.is_multiple_of(every) || limit.is_some_and(|l| position >= l) {
            break;
        }
    }
    cut
}

fn burst_error(e: &BurstError, base: u64) -> String {
    let at = base + e.offset as u64;
    match &e.cause {
        Cause::Frame(e) => format!("bad frame at byte {at}: {e}"),
        Cause::Replay(e) => format!("message at byte {at}: {e}"),
    }
}

fn run_burst(file: &Path, limit: Option<u64>) -> Result<Vec<(String, String)>, String> {
    let mut reader = ChunkReader::open(file, DEFAULT_CHUNK).map_err(|e| e.to_string())?;
    let mut input_sha = Sha256::new();
    let mut input_bytes = 0u64;
    let mut consumed_bytes = 0u64;
    let mut burst = Burst::new();
    let mut locates: BTreeSet<Locate> = BTreeSet::new();
    let mut hasher = ReplayHasher::new();
    let mut next_progress = 50_000_000u64;
    let mut messages = 0u64;
    'file: loop {
        let new = reader.fill().map_err(|e| e.to_string())?;
        let data = reader.data();
        input_sha.update(&data[data.len() - new..]);
        input_bytes += new as u64;
        if data.is_empty() {
            break;
        }
        let mut used = 0;
        loop {
            let cut = next_cut(&data[used..], messages, PERIOD, limit);
            if cut.messages == 0 {
                break;
            }
            let n = burst
                .run(&data[used..used + cut.bytes], |records| {
                    for r in records {
                        locates.insert(r.locate());
                        hasher.events(r.locate(), &[r.event()]);
                    }
                })
                .map_err(|e| burst_error(&e, consumed_bytes + used as u64))?;
            if n != cut.bytes {
                return Err(format!("burst applied {n} of {} bytes", cut.bytes));
            }
            used += n;
            messages += cut.messages;
            let state = BurstState {
                burst: &burst,
                locates: &locates,
            };
            hasher.checkpoint(cut.system_event, &state);
            if messages >= next_progress {
                eprintln!(
                    "  {messages} messages, {:.1} GB",
                    (consumed_bytes + used as u64) as f64 / 1e9
                );
                next_progress += 50_000_000;
            }
            if limit.is_some_and(|l| messages >= l) {
                break 'file;
            }
        }
        consumed_bytes += used as u64;
        reader.consume(used);
        if reader.eof() && !reader.data().is_empty() {
            return Err(format!("truncated frame at byte {consumed_bytes}"));
        }
    }
    if burst.stats().messages != messages {
        return Err(format!(
            "burst counted {} messages, the frames were {messages}",
            burst.stats().messages
        ));
    }
    let complete = limit.is_none();
    let state = BurstState {
        burst: &burst,
        locates: &locates,
    };
    let mut totals = Totals::default();
    for &l in &locates {
        let s = burst.snapshot(l);
        let orders = s.bids.iter().chain(&s.asks).map(|l| l.orders.len()).sum();
        totals.add(burst.diverged(l), orders);
    }
    let hash = hasher.finish(&state);
    Ok(summary(
        file,
        burst.stats(),
        &totals,
        complete,
        input_bytes,
        input_sha,
        hash,
    ))
}

enum Failure {
    Differs(String),
    Other(String),
}

fn compare(file: &Path, limit: Option<u64>, every: u64) -> Result<String, Failure> {
    let other = |e: String| Failure::Other(e);
    let mut reader =
        ChunkReader::open(file, DEFAULT_CHUNK).map_err(|e| Failure::Other(e.to_string()))?;
    let mut consumed_bytes = 0u64;
    let mut burst = Burst::new();
    let mut replay = Replay::new();
    let mut locates: BTreeSet<Locate> = BTreeSet::new();
    let mut messages = 0u64;
    let mut events = 0u64;
    let mut snapshots = 0u64;
    let mut got: Vec<(u64, Locate, Event)> = Vec::new();
    let mut want: Vec<(u64, Locate, Event)> = Vec::new();
    'file: loop {
        reader.fill().map_err(|e| Failure::Other(e.to_string()))?;
        let data = reader.data();
        if data.is_empty() {
            break;
        }
        let mut used = 0;
        loop {
            let cut = next_cut(&data[used..], messages, every, limit);
            if cut.messages == 0 {
                break;
            }
            let slice = &data[used..used + cut.bytes];
            got.clear();
            want.clear();
            let consumed = burst
                .run(slice, |records| {
                    got.extend(
                        records
                            .iter()
                            .map(|r| (messages + u64::from(r.message()), r.locate(), r.event())),
                    );
                })
                .map_err(|e| other(burst_error(&e, consumed_bytes + used as u64)))?;
            if consumed != cut.bytes {
                return Err(Failure::Differs(format!(
                    "the slice after message {messages} is {} bytes long, burst applied {consumed}",
                    cut.bytes
                )));
            }
            for (i, item) in Frames::new(slice).enumerate() {
                let msg = item.map_err(|e| other(e.to_string()))?;
                let applied = replay.apply(&msg).map_err(|e| other(e.to_string()))?;
                let index = messages + i as u64;
                want.extend(applied.events.iter().map(|&e| (index, applied.locate, e)));
                locates.insert(applied.locate);
            }
            if got != want {
                let i = got.iter().zip(&want).take_while(|(a, b)| a == b).count();
                return Err(Failure::Differs(format!(
                    "event {} of the slice of messages {messages}..{}: burst {:?}, replay {:?}",
                    i,
                    messages + cut.messages,
                    got.get(i),
                    want.get(i)
                )));
            }
            events += got.len() as u64;
            used += cut.bytes;
            messages += cut.messages;
            let at_interval = messages.is_multiple_of(every);
            compare_state(&burst, &replay, &locates, at_interval, messages)?;
            snapshots += u64::from(at_interval);
            if limit.is_some_and(|l| messages >= l) {
                break 'file;
            }
        }
        consumed_bytes += used as u64;
        reader.consume(used);
        if reader.eof() && !reader.data().is_empty() {
            return Err(other(format!("truncated frame at byte {consumed_bytes}")));
        }
    }
    compare_state(&burst, &replay, &locates, true, messages)?;
    Ok(format!(
        "no differences: {messages} messages, {events} events, {} books, every book compared at {} points",
        locates.len(),
        snapshots + 1
    ))
}

fn compare_state(
    burst: &Burst,
    replay: &Replay,
    locates: &BTreeSet<Locate>,
    books: bool,
    messages: u64,
) -> Result<(), Failure> {
    let differs = |what: String| Failure::Differs(format!("after message {messages}: {what}"));
    if !same_stats(burst.stats(), replay.stats()) {
        return Err(differs(format!(
            "stats differ:\n  burst  {:?}\n  replay {:?}",
            burst.stats(),
            replay.stats()
        )));
    }
    if !books {
        return Ok(());
    }
    burst
        .check_invariants()
        .map_err(|e| differs(format!("invariant broken: {e}")))?;
    for &l in locates {
        let want = replay.book(l).map(|b| b.snapshot()).unwrap_or_default();
        if burst.snapshot(l) != want {
            return Err(differs(format!("book of locate {l} differs")));
        }
        if burst.symbol(l) != replay.symbol(l)
            || burst.trading_state(l) != replay.trading_state(l)
            || burst.diverged(l) != replay.diverged(l)
        {
            return Err(differs(format!(
                "symbol, trading state or diverged flag of locate {l} differs"
            )));
        }
    }
    Ok(())
}

fn same_stats(a: &Stats, b: &Stats) -> bool {
    format!("{a:?}") == format!("{b:?}")
}

fn summary(
    file: &Path,
    s: &Stats,
    totals: &Totals,
    complete: bool,
    input_bytes: u64,
    input_sha: Sha256,
    hash: [u8; 32],
) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut put = |k: &str, v: String| out.push((k.to_string(), v));
    put("format", "matching-engine-golden-v2".into());
    put(
        "input_file",
        file.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
    );
    if complete {
        put("input_bytes", input_bytes.to_string());
        put("input_sha256", hex(&input_sha.finalize()));
    } else {
        put("input_bytes", "partial-run".into());
        put("input_sha256", "partial-run".into());
    }
    put("messages", s.messages.to_string());
    for (kind, &count) in s.by_type.iter().enumerate() {
        if count > 0 {
            put(
                &format!("messages_{}", kind as u8 as char),
                count.to_string(),
            );
        }
    }
    put("book_messages", s.book_messages.to_string());
    put("events", s.events.to_string());
    put("trades", s.trades.to_string());
    let executions = s.exec_aggressor + s.exec_fallback();
    put("executions", executions.to_string());
    put("executions_aggressor", s.exec_aggressor.to_string());
    put("executions_fallback", s.exec_fallback().to_string());
    put(
        "executions_fallback_not_best_price",
        s.exec_fallback_not_best_price.to_string(),
    );
    put(
        "executions_fallback_behind_at_best",
        s.exec_fallback_behind_at_best.to_string(),
    );
    put(
        "executions_fallback_unknown_order",
        s.exec_fallback_unknown.to_string(),
    );
    put(
        "executions_fallback_too_large",
        s.exec_fallback_too_large.to_string(),
    );
    put(
        "executions_fallback_zero_shares",
        s.exec_fallback_zero_shares.to_string(),
    );
    put(
        "executions_fallback_halted_or_crossed",
        s.exec_fallback_halted_or_crossed.to_string(),
    );
    let pct = if executions == 0 {
        0.0
    } else {
        100.0 * s.exec_aggressor as f64 / executions as f64
    };
    put("executions_aggressor_percent", format!("{pct:.4}"));
    put("c_price_differs", s.c_price_differs.to_string());
    put("rejections", s.total_rejections().to_string());
    put(
        "rejections_on_diverged_books",
        s.rejections_on_diverged_books.to_string(),
    );
    put(
        "rejections_on_clean_books",
        (s.total_rejections() - s.rejections_on_diverged_books).to_string(),
    );
    for kind in CommandKind::ALL {
        for reason in REJECT_REASONS {
            let n = s.rejections_for(kind, reason);
            if n > 0 {
                put(
                    &format!(
                        "rejections_{}_{}",
                        command_kind_name(kind),
                        reject_reason_name(reason)
                    ),
                    n.to_string(),
                );
            }
        }
    }
    put(
        "unexpected_trade_messages",
        s.unexpected_trade_messages.to_string(),
    );
    put(
        "unexpected_trade_messages_on_clean_trading_books",
        s.unexpected_trade_messages_on_clean_trading_books
            .to_string(),
    );
    put("unexpected_trades", s.unexpected_trades.to_string());
    put("diverged_books", totals.diverged.to_string());
    put("final_books_with_orders", totals.books.to_string());
    put("final_resting_orders", totals.orders.to_string());
    put("replay_hash_algorithm", "sha256".into());
    put("replay_hash", hex(&hash));
    out
}

const REJECT_REASONS: [RejectReason; 4] = [
    RejectReason::ZeroQuantity,
    RejectReason::DuplicateOrderId,
    RejectReason::UnknownOrder,
    RejectReason::ReduceTooLarge,
];

fn reject_reason_name(reason: RejectReason) -> &'static str {
    match reason {
        RejectReason::ZeroQuantity => "zero_quantity",
        RejectReason::DuplicateOrderId => "duplicate_order_id",
        RejectReason::UnknownOrder => "unknown_order",
        RejectReason::ReduceTooLarge => "reduce_too_large",
    }
}

fn command_kind_name(kind: CommandKind) -> &'static str {
    match kind {
        CommandKind::Add => "add",
        CommandKind::Delete => "delete",
        CommandKind::PartialCancel => "partial_cancel",
        CommandKind::Replace => "replace",
        CommandKind::ExecutionAggressor => "execution_aggressor",
        CommandKind::ExecutionFallback => "execution_fallback",
    }
}

struct Before {
    best_bid: Option<u32>,
    best_ask: Option<u32>,
    stats: matching_engine::replay::Stats,
}

impl Before {
    fn capture(replay: &Replay, msg: &matching_engine::itch::Message) -> Self {
        let book = replay.book(msg.header().locate);
        Self {
            best_bid: book.and_then(|b| b.best_bid()),
            best_ask: book.and_then(|b| b.best_ask()),
            stats: replay.stats().clone(),
        }
    }
}

#[derive(Default)]
struct Diagnostics {
    printed: u64,
    fallback_buckets: std::collections::BTreeMap<u64, u64>,
    fallback_kinds: std::collections::BTreeMap<(char, &'static str, char, bool), u64>,
    unexpected_buckets: std::collections::BTreeMap<u64, u64>,
}

impl Diagnostics {
    fn record(&mut self, before: &Before, msg: &matching_engine::itch::Message, replay: &Replay) {
        let after = replay.stats();
        let ts = msg.header().timestamp;
        let bucket = ts / (300 * 1_000_000_000);
        let fallback = after.exec_fallback() - before.stats.exec_fallback();
        if fallback > 0 {
            *self.fallback_buckets.entry(bucket).or_default() += 1;
            let kind = match msg {
                matching_engine::itch::Message::OrderExecuted {
                    with_price: Some(_),
                    ..
                } => 'C',
                _ => 'E',
            };
            let b = &before.stats;
            let reason = if after.exec_fallback_not_best_price > b.exec_fallback_not_best_price {
                "not_best_price"
            } else if after.exec_fallback_behind_at_best > b.exec_fallback_behind_at_best {
                "behind_at_best"
            } else if after.exec_fallback_unknown > b.exec_fallback_unknown {
                "unknown"
            } else if after.exec_fallback_zero_shares > b.exec_fallback_zero_shares {
                "zero_shares"
            } else if after.exec_fallback_halted_or_crossed > b.exec_fallback_halted_or_crossed {
                "halted_or_crossed"
            } else {
                "too_large"
            };
            let locate = msg.header().locate;
            let state = replay.trading_state(locate).map_or('?', char::from);
            *self
                .fallback_kinds
                .entry((kind, reason, state, replay.diverged(locate)))
                .or_default() += 1;
        }
        let unexpected = after.unexpected_trade_messages - before.stats.unexpected_trade_messages;
        if unexpected > 0 {
            *self.unexpected_buckets.entry(bucket).or_default() += 1;
        }
        let rejected = after.total_rejections() - before.stats.total_rejections();
        if (unexpected > 0 || rejected > 0) && self.printed < 200 {
            self.printed += 1;
            let locate = msg.header().locate;
            let symbol = replay
                .symbol(locate)
                .map(|s| String::from_utf8_lossy(&s).trim().to_string())
                .unwrap_or_default();
            eprintln!(
                "{} {} {symbol} (locate {locate}) bid {:?} ask {:?} before; {:?}",
                if unexpected > 0 {
                    "UNEXPECTED"
                } else {
                    "REJECTED"
                },
                clock(ts),
                before.best_bid,
                before.best_ask,
                msg
            );
        }
    }

    fn print(&self) {
        eprintln!("fallback executions by (type, reason, trading state, book diverged):");
        for (key, n) in &self.fallback_kinds {
            eprintln!("  {key:?} {n}");
        }
        for (name, buckets) in [
            ("fallback executions", &self.fallback_buckets),
            ("unexpected trade messages", &self.unexpected_buckets),
        ] {
            eprintln!("{name} per 5 minutes:");
            for (bucket, n) in buckets {
                eprintln!("  {} {n}", clock(bucket * 300 * 1_000_000_000));
            }
        }
    }
}

fn clock(ns: u64) -> String {
    let s = ns / 1_000_000_000;
    format!(
        "{:02}:{:02}:{:02}.{:09}",
        s / 3600,
        s / 60 % 60,
        s % 60,
        ns % 1_000_000_000
    )
}
