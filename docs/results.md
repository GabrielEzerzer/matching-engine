# Results and correctness

The library has two engines with the same results. `Replay` applies one message at a time through an `OrderBook` per stock. `Burst` takes a slice of the stream and works on several groups of messages at once. This page has their measurements, why `Burst` is faster, what didn't work, and how both are checked.

## The full day on one core

All 268,744,780 messages of 30 December 2019 on one pinned core of a cloud VM (Google Cloud c4-standard-4, Intel Xeon Platinum 8581C at 2.3 GHz, Linux 7.0, `rustc 1.101.0`, fat LTO, default target flags). Medians of three runs, taken in turn so that every build met the same conditions. "Before" is the library at `0e5ddb4`, the commit before this work, timed by the same benchmark code as the later columns; those are `873f458`.

| Huge pages | Before | `Replay` | `Burst` |
|---|---|---|---|
| Throughput, messages per second | 7.92 million | 8.86 million | **24.81 million** |
| Against before | 1 | 1.12× | **3.13×** |
| `Burst` handing over its own records | | | 30.19 million |
| Latency p50, one message at a time | 139 ns | 130 ns | 98 ns |
| Latency p99 | 502 ns | 474 ns | 462 ns |
| Latency p99.9 | 964 ns | 927 ns | 791 ns |
| Slowest message | 958 µs | 687 µs | 678 µs |
| Peak memory | 0.32 GB | 0.32 GB | 2.5 GB |

| Default 4 KiB pages | Before | `Burst` |
|---|---|---|
| Throughput, messages per second | 6.95 million | **18.99 million** |
| Against before | 1 | **2.73×** |
| `Burst` handing over its own records | | 21.94 million |
| Latency p50, p99, p99.9 | 156, 562, 1058 ns | 130, 588, 2374 ns |

Between the fastest and slowest of three runs, throughput differed by at most 2.2% of the median and the latency percentiles by at most 5%. The slowest single message varied far more, up to 2.1 times its median. Huge pages are `GLIBC_TUNABLES=glibc.malloc.hugetlb=1`, set for both builds. `Replay`'s own 12% came with the change that lets both engines share their bookkeeping; it wasn't studied further.

**The aim was ten times, and this is not ten times.** 3.13× with huge pages is the best fair figure found. [What limits it](#what-limits-it) explains why the rest isn't there on one core of this machine.

What is timed: everything from the raw bytes in memory to the last result, so finding frames, parsing and matching are all included, and nothing is prepared beforehand. Files are read between the timed regions. Both engines validate every frame and produce every event.

Both engines hand every event to the benchmark as an `Event`, and it reads each one the same way. `Burst` produces flat 32-byte records and converts them for this, which at `873f458` branched on the kind of event and cost about 7 ns a message. A caller that can use the records as they are gets the higher figure in the extra row, but that isn't the comparison.

The timer costs about 23 ns and is included in every latency.

### Two kinds of latency

`Burst` gets its throughput from seeing the next messages early, so one latency figure would mislead.

- **One message at a time**, in the tables above: the engine is handed each message on its own and finishes it before the next. This is the latency when the engine keeps up with the feed. A slice this short runs on `Burst`'s exact path with no lookahead.
- **With a backlog:** at most p50 6.3 µs, p99 13.7 µs and p99.9 28.2 µs from the start of decoding a message that changes a book until its events come out. These are upper bounds: the clock starts at the delivery of a message known to come before the decoding starts ([BENCHMARKING.md](../BENCHMARKING.md#the-burst-engine)). Time spent waiting to be decoded is not included. This is the price of running at 24.8 million messages a second.

The slowest backlog figure is about 12 ms.

### Engine and pipeline apart

Two runs each over the full day with huge pages, from a separate timing program with the same event reads:

| Part | ns a message |
|---|---|
| `Replay`: parsing alone | 13.8 |
| `Replay`: applying messages parsed beforehand | 103 |
| `Replay`: both | 113 |
| `Burst`: both | 40 to 41 |
| `Burst`: both, leaving the events as records | 33 to 34 |

Parsing and matching can't be separated in `Burst`: it parses one group while earlier ones are being applied.

## Why it is faster

`Replay` spends about 367 cycles and 516 instructions a message. At the rate `Burst` reaches, those instructions would take half the cycles; the rest is waiting. The day has 8,906 books, up to 6.1 million resting orders, and half of all cancels refer to an order added more than 16,000 messages earlier. So nearly every message reads an order, a price level and a queue entry that aren't in the nearest caches, one after another, with 2.7 mispredicted branches on the way.

`Burst` changes the order of the work, not the result:

1. **Four groups in flight.** Messages are decoded in groups of 32. Each later stage prefetches the next thing a group will need, so the misses of about 100 messages overlap instead of adding up.
2. **An order is its queue entry.** A flat table indexed by order id points into its price level's append-only queue. There is no order record, no linked list and no hash map to visit. A cancel clears the entry, and queues are tidied later.
3. **Levels are found by arithmetic.** Each side has a window of 1,024 ticks that a price indexes directly. Levels outside it live in one hashed table.
4. **Adds first, then removals.** An add that can't trade and a cancel don't affect each other's events, so each group runs all its adds and then all its removals. That removes the branch on message type, which is close to random. A cheap upper bound on the opposite side's best price proves that an add can't trade.
5. **Everything else runs exactly.** Whatever the fast path can't prove safe stops the group at that message, undoes the later adds and runs the message alone, with full matching.

[design.md](design.md#the-burst-engine) has the structures in detail.

### What limits it

`Burst` spends about 127 cycles and 361 instructions a message, 2.8 instructions a cycle, with 1.1 mispredicted branches. Ten times the old throughput is 12.6 ns a message, about 40 cycles at the 3.2 GHz the core ran at, for everything: checking the frame, reading its fields, updating the id index, the queue and the level, and producing the event. `Replay`'s parser alone takes 13.8 ns. The waiting has mostly gone; what remains is work, and cutting it to under a third would mean dropping checks or events. More cores would help, since books are independent, but that is a different claim and isn't made here.

### What didn't work

Measured on the prototype or the finished engine, on the same machine and day with huge pages. These figures count the events without turning them into `Event`s, so they compare with the 30.19 million above, not with the headline.

| Idea | Result |
|---|---|
| Flat tables without lookahead | 16.5 million a second. |
| Flat tables with prefetching, still branching on each message | 19.3 million. Branch misses, about two a message, were the next limit. |
| One loop that warms all message kinds together | 22.7 against 31.5 million. The branch on message kind mispredicts. |
| AVX-512 decoding | No gain at first, 4% at best. Not worth a path that only runs on some CPUs. |
| One price level with its first orders per cache line | 30.2 against 34.7 million. The small lines overflow too often. |
| Splitting adds and removals into separate functions | No change. |
| A heap for the levels off the window | 1.6% less throughput and 5% more p99.9 latency than a list sorted when needed. |

The finished engine is about 12% slower than the prototype (34.5 million a second), which left out some of the checks. Turning records into events mispredicted often. Building the four common events in an array and picking one by index ([#47](https://github.com/GabrielEzerzer/matching-engine/issues/47)) later raised `Burst`'s full-day throughput, reading every event, by 9.0% to 9.7% on the same machine type with default pages, in two comparisons of six pairs.

## Against public engines

The first 97,526,600 messages of the day, on the same core with huge pages. The public engines were built with `-O3 -march=native`; this library uses the default target flags.

| Engine | Million messages a second | What it does |
|---|---|---|
| `Burst` | 23.9 (28.9 as records) | Matches, checks and reports every event |
| CppTrader, "optimized aggressive" | 15.8 to 16.2 | Tracks order and level quantities, no callbacks, no queues |
| [itch-order-book](https://github.com/charles-cooper/itch-order-book) `095ac97` | about 15 | Tracks level totals, no queues |
| CppTrader, "optimized" | 9.7 to 11.4 | Keeps the book and reports level changes |
| `Replay` before this work | 7.6 | Matches, checks and reports every event |
| [CppTrader](https://github.com/chronoxor/CppTrader) `d9625c83`, market manager | 4.8 | Keeps full queues, reports every change |

This isn't a like-for-like race. None of the others match orders in an ITCH replay: they follow Nasdaq's executions, which is less work. None of them look ahead either, which is most of `Burst`'s advantage. The slice is shorter than the day because CppTrader's two optimised variants hold a fixed 300 million orders and crash on the full day. CppTrader was built with fmt 11.2.0, since the fmt version it tracks no longer compiles.

## How correctness is checked

- **A golden hash of the whole day.** SHA-256 over every event of every book and periodic snapshots of every book's full state. `Burst` gave the hash recorded for 30 December 2019 before this work, `58ff0163…f647`. Since books rest orders while a security is not trading, both engines give `cb71d394…8d65` (`harness/golden/12302019.txt`).
- **A second day that played no part in the tuning.** On all 310,317,357 messages of 30 August 2019, both engines gave `4d7f6af8…314b`, and a direct comparison of every event found no difference. Both now give `f10e5579…21db` (`harness/golden/08302019.txt`), again with no difference.
- **Hostile streams.** `tests/burst.rs` feeds generated streams to `Burst`, `Replay` and a deliberately slow reference book, cut into slices at every kind of boundary. The streams aim at what reordering could break: cancels right after adds, replace chains, crossing and locking prices, reused and unknown ids, broken frames, and prices at the ends of the range. A separate review fuzzed about 750 million more messages and found no difference in results.
- **Deliberate bugs.** 22 bugs were put into `Burst` one at a time. The tests catch all but one, and that one only makes a prefetch guess wrong, which costs time and changes nothing. The first round caught 4 of 14, which showed that the streams rarely stayed on the fast path; the generator was fixed until they did.
- **The slow reference book.** `harness/reference.rs` keeps every order in one flat list and scans it for each match. Property tests require identical events and snapshots after every command, and `examples/diff_slice` does the same for 5,000,000 commands of six busy symbols of the real day.
- **Nasdaq's own executions.** When an execution names the order at the front of the best level of a book that is trading and not crossed, the replay sends it as the incoming order it really was, and the book has to trade against exactly that order. 98.4% of the day's executions replay this way.

What the replay covers and whether matching is correct are separate questions. The other 1.6% of executions (crosses, prices other than the displayed one, and executions on a book that is halted or still crossed) reduce the named order instead of matching. While a security is not trading, its book rests orders without matching, as Nasdaq does, and Nasdaq's executions of the reopening cross then clear it. On both days every book follows Nasdaq's: no add or replace trades, no command is rejected, and every book is empty at the end of the day. Before that change ([#44](https://github.com/GabrielEzerzer/matching-engine/issues/44)) the books always matched, and 15 books on the first day and 6 on the second traded where Nasdaq held orders for the cross.

## Limits

- `Burst` needs messages waiting to be fast. Fed one at a time, its latency is a little below `Replay`'s with huge pages, but without them its p99 is about 5% higher and its p99.9 about 2.2 times that of the code before this work.
- It reserves about 5 GiB of address space, and a hostile stream can make it use all of it.
- A hostile stream can also slow it down without changing its results ([#46](https://github.com/GabrielEzerzer/matching-engine/issues/46)).
- Order ids from 2^29 and stock locates from 2^14 move that book to an ordinary `OrderBook`, which is slower. Neither test day needs it.

## Earlier figures

This page used to give 2.38 million messages a second, 310 ns p50, 1.7 µs p99 and 6.8 µs p99.9 for `Replay` at `5639d81`. Those come from a shared Kaggle VM with an older Xeon at 2.20 GHz (Broadwell), so they don't compare with the tables above.

## Reproduce it

```sh
export ITCH_DIR="$HOME/.local/share/itch"
scripts/fetch-itch.sh
cargo build --release --example replay
"${CARGO_TARGET_DIR:-target}"/release/examples/replay --engine burst --check harness/golden/12302019.txt "$ITCH_DIR"/12302019.NASDAQ_ITCH50
export GLIBC_TUNABLES=glibc.malloc.hugetlb=1     # leave out for default pages
scripts/bench.sh -n 3 -e burst > burst.jsonl
scripts/bench.sh -n 3 > replay.jsonl
```

For the "Before" column, check out `0e5ddb4` and copy `throughput_pass`, `latency_pass` and the helpers they call from this version's `examples/bench.rs` into its own. The day of 30 August 2019 needs its file from the same Nasdaq server.
