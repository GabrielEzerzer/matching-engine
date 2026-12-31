# Replaying the ITCH day

## The ITCH data

The replay uses the public Nasdaq TotalView-ITCH 5.0 sample for 30 December 2019 (3,524,013,057 bytes compressed, 8,251,407,909 bytes and 268,744,780 messages decompressed). On Linux:

```sh
export ITCH_DIR="${XDG_DATA_HOME:-$HOME/.local/share}/itch"   # the default; any folder works
scripts/fetch-itch.sh
```

It downloads with resume, checks the pinned size and SHA-256 of the `.gz`, decompresses it and skips work already done. `VERIFY=1` also hashes an existing decompressed file. The data never goes into git.

All replay, golden, differential and benchmark runs below are Linux runs, from the repository root, in release mode, with `ITCH_DIR` set as above. If the checkout is on a slow filesystem (a Windows drive under WSL2, for example), keep the build output elsewhere: `export CARGO_TARGET_DIR="$HOME/cargo-target/matching-engine"`.

## How ITCH maps to book commands

| ITCH | Command |
|---|---|
| A, F (add order) | `Limit` with the ITCH reference number as the id |
| D (order delete) | `Cancel` |
| X (order cancel) | `Reduce` by the cancelled shares |
| U (order replace) | `Replace` with the new reference, price and shares |
| E, C (order executed) | an aggressor `Limit`, or `Reduce` as a fallback |

An execution names the resting order it executed. When that order is at the front of the best level of its side, the driver replays the execution as the incoming order it really was: an opposite-side `Limit` at the resting order's price for the executed shares, with a synthetic id at or above 2^63 that cannot collide with ITCH reference numbers. The book's matching then has to trade exactly against the named order, and the driver stops with an error if it does not. That way the matching path runs throughout the replay and the golden hash covers it. When the named order is not at the front (C executions at a price other than the displayed one, the opening and closing crosses), the execution is for zero shares or more than the order has left, or the book is not matching or is crossed (see below), the driver falls back to `Reduce`, so the book stays faithful to Nasdaq's. On the sample day, 98.39% of executions replay as aggressors, and 99.8% of plain E executions hit the order our book has at the front, which checks the book's price-time priority against Nasdaq's.

While a security is halted, paused or in a quotation-only period, Nasdaq accepts orders that cross the book and matches them only in the reopening cross. The replay does the same: an `H` message with state `H`, `P` or `Q` stops the book matching, so adds and replaces rest even when they cross, and any other state turns matching back on. The replay does not run the reopening cross itself. Nasdaq reports it as executions that name the resting orders, and while a book is not matching or is still crossed each of them reduces the named order (counted in `executions_fallback_halted_or_crossed` when no earlier reason applies, 432 on the sample day). With that, every book follows Nasdaq's through the day: no add or replace trades, nothing is rejected, and every book is empty at the end. The summary still counts what would show a difference (`unexpected_trade_messages*`, `unexpected_trades`, `rejections*`, `diverged_books`); a correct book and a consistent feed keep all of them at zero. A book diverges when an add or replace trades, and later commands on it may then be rejected.

## Checking the golden hash

```sh
cargo build --release --example replay
"${CARGO_TARGET_DIR:-target}"/release/examples/replay \
    --check harness/golden/12302019.txt "$ITCH_DIR"/12302019.NASDAQ_ITCH50
```

The run takes about five minutes. It recomputes every line of the golden file (the input's size and SHA-256, message counts by type, execution, rejection and unexpected-trade counts, and the replay hash) and exits with status 1, printing the recorded and computed value of each differing line, if anything changed. The `input_file` line is informational and never compared. `harness/golden/08302019.txt` holds the same lines for 30 August 2019, a second day from the same Nasdaq server (`08302019.NASDAQ_ITCH50.gz`) that is checked the same way. `--write FILE` records a new golden file; `--limit N` stops after N messages for quick looks; `--diagnose` prints each unexpected trade and rejection with its time and the book's best prices, and breaks down the fallback executions. `--book-hashes FILE` writes one line per book: its locate, symbol, number of events, resting orders at the end, and a SHA-256 over its events and final state in the golden encoding, with synthetic aggressor ids numbered within the book, so two runs can be compared book by book.

`--engine burst` computes the same lines with `Burst` instead of `Replay` (`--engine single`, the default). It hands `Burst::run` slices of the day that end after each `S` message, at each multiple of the checkpoint period and at the end, so the checkpoints are taken between calls; the hash encoding is the same, so the golden file is the same for both engines. `--compare` replays the day through both engines on the same slices and compares every event, the counters, the flags of every book, and snapshots and invariants at each multiple of `--snapshot-every K` (default 2^20) and at the end. It prints `no differences` or the first difference and exits with status 1. `--diagnose` works with the single engine only.

The replay hash is SHA-256 over every event of every book in message order, each tagged with its stock locate, plus the full state of every book (every level and order in priority order) every 2^20 messages (256 times over the sample day), after each system event and at the end. Events alone do not show where an order rests, since accepts, cancels and reductions carry no price and most orders are deleted without trading; the state checkpoints do. A change that alters any event, or the price level or queue position of any order resting at one of the checkpoints, changes the hash.

The hash encoding, version 2 (`harness/golden.rs`). All integers are little-endian and fixed width. Every record starts with its own tag byte and has a fixed length given by the tag or by a count inside it, so the stream parses one way only.

1. The ASCII domain string `matching-engine/replay-hash/v2\n` (31 bytes).
2. For every event, in message order and then event order: the tag, the stock locate (`u16`), then the fields:
   - `0x01` Accepted: id `u64`
   - `0x02` Trade: taker id `u64`, maker id `u64`, price `u32`, qty `u32`
   - `0x03` Filled: id `u64`
   - `0x04` Cancelled: id `u64`, remaining `u32`
   - `0x05` Reduced: id `u64`, by `u32`, remaining `u32`
   - `0x06` Replaced: old id `u64`, new id `u64`
   - `0x07` Rejected: id `u64`, reason `u8` (1 zero quantity, 2 duplicate order id, 3 unknown order, 4 reduce too large)

   After a message's events and before the next message's, up to two checkpoints: after each `S` message, `0xF1`, the system event code byte, then the state of every book as in 3; after every message whose 1-based position is a multiple of `PERIOD` (2^20), `0xF2`, that position (`u64`), then the state of every book. When both apply, `0xF1` comes first.
3. The final state: `0xF0`, then the number of books holding at least one order (`u32`), then each of those books by ascending locate: the locate (`u16`), then the bid side and the ask side, each a level count (`u32`) followed by every level best price first: price (`u32`), order count (`u32`), then each order in time priority as id (`u64`) and remaining qty (`u32`).
4. `0xFF`, the number of messages replayed (`u64`) and the number of events (`u64`), which catch a stream cut short.

Messages that change no book add nothing except to the message count and the checkpoints that fall on them. The `S` checkpoints add the start of market hours at 09:30 and the end at 16:00 to the periodic ones.

## Differential replay against the reference book

```sh
cargo build --release --example diff_slice
"${CARGO_TARGET_DIR:-target}"/release/examples/diff_slice "$ITCH_DIR"/12302019.NASDAQ_ITCH50
```

By default it takes AAPL, MSFT, AMD, TSLA, QQQ and SPY from the start of the day and stops after 5,000,000 of their book commands, which takes about two and a half minutes. It compares every event with the reference book, and snapshots and invariants every 200 commands per book and at the end. The default slice reaches books of up to 22,282 orders on 4,769 levels with queues of up to 1,336 orders. `--symbols A,B`, `--limit N` (0 for the whole day) and `--snapshot-every K` change the slice. `--limit` counts book commands of the chosen symbols. It exits with status 1 on the first difference, printing the command and both event lists.

## Benchmark

```sh
scripts/bench.sh > bench.jsonl          # 5 runs, pinned to the last CPU
scripts/bench.sh -n 3 -c 2 -l 20000000  # 3 quick runs of 20M messages on CPU 2
```

Each run makes two passes over the whole day with a fresh replay each time. The throughput pass times each 64 MiB chunk's parse-and-apply loop as a whole and reports messages per second. The latency pass times every message (parse plus apply, end to end) with the TSC and reports the mean, p50, p99, p99.9 and max for all messages and for book messages only, from HDR histograms. Each run reports the peak resident memory (`vmhwm_kib`, from `/proc/self/status`). `--engine burst` (`bench.sh -e burst`) times `Burst` instead; see [BENCHMARKING.md](../BENCHMARKING.md) for its latency figures. The input is read into a resident buffer before any timing; histogram recording happens after each chunk; nothing is hashed. Each run also reports the timer's own cost (included in the latency figures), the TSC frequency, the load average and a fixed CPU-bound control loop timed before and after, which shows when a run was slowed by other work on the host. `bench.sh` prints the git commit, one JSON line per run and a summary line with the median, min, max and spread of every field, and refuses to run anywhere but Linux. `bench --no-throughput` skips the throughput pass.

The release profile uses one codegen unit, fat LTO and full debug info (for `perf`; it costs nothing at run time).

Comparing two builds, the rule that decides whether an optimisation is kept, the microbenchmarks, the guardrail window and the Kaggle runner are described in [BENCHMARKING.md](../BENCHMARKING.md).

