# Design

## What exists

The library crate has a single-instrument `OrderBook`.

- Commands: limit and market orders, cancel, reduce (keeps time priority) and replace (new id, price and quantity; loses time priority and may trade). Invalid commands are rejected with a reason and leave the book unchanged.
- Each command appends its events (accepted, trades, fills, cancels, reductions, replacements, rejections) to a `Vec<Event>` the caller owns, in a deterministic order listed in [api.md](api.md). A trade always prints at the resting order's price.
- Queries: best bid and ask, depth per level, a full snapshot of every resting order in priority order, one resting order's side, price and quantity (`order`), and the order with time priority at the best price of a side (`front_order`).
- Prices are `u32` ticks of $0.0001 and quantities are `u32` shares, matching ITCH 5.0. Level totals are `u64`.
- There is no self-trade prevention: orders carry no owner.

The book is split into modules that can be measured and replaced one at a time: `side` (price-level lookup, a sorted vector of inline levels with the best price cached), `level` (the FIFO queue at one price, a sentinel-free doubly linked list in a slab of nodes per book), `orders` (the id map, a `HashMap` with a keyed integer hasher) and `book` (matching). Stage 3 replaced the first three, which started as a `BTreeMap` of levels, a `VecDeque` per level and a `HashMap` with SipHash; the subsequent end-to-end pass inlined levels into `side`, removed sentinel nodes from `level`, switched `itch` to fixed-size-array decoding with cold admin paths and inlined frame parsing, and streamlined `replay` dispatch.

`harness/reference.rs` is the slow reference book. Only the tests and the differential replay compile it.

The replay and measurement rig:

- `src/itch.rs` parses ITCH 5.0 without allocating. It fully decodes the order messages (A, F, E, C, X, D, U) and the system event (S), stock directory (R) and stock trading action (H) messages. Every other 5.0 message type is recognised and length-checked. An unknown type, a wrong length or a cut-off frame is an error.
- `src/replay.rs` drives one `OrderBook` per stock locate from the messages (see [replay.md](replay.md#how-itch-maps-to-book-commands)).
- `examples/replay.rs` replays a whole day, prints the summary counts and the golden hash, and records or checks them against `harness/golden/12302019.txt`. The hash encoding is in [replay.md](replay.md#checking-the-golden-hash).
- `examples/diff_slice.rs` replays busy symbols through the real book and the reference book and compares every event.
- `examples/bench.rs` and `scripts/bench.sh` measure latency per message and throughput; `examples/micro.rs` times one part of the book at a time (see [BENCHMARKING.md](../BENCHMARKING.md)).

## How it was built


The work ran in three initial stages followed by an end-to-end optimisation pass. Stage 1 built a correct, unoptimised order book and the reference book that checks it. Stage 2 built the rig that makes measurements trustworthy: an ITCH 5.0 parser, a replay driver, a golden hash of the whole day's output, differential checks and a latency benchmark. Stage 3 replaced the book's core containers one part at a time under a rule fixed before any numbers were seen, and a subsequent pass measured thirteen further end-to-end ideas in eleven rounds and kept four of them.


Built with AI coding agents under the author's direction. Every pull request that changed code was reviewed before it merged by a separate review agent with a fresh context, and most also by a second model (GPT); each pull request's description records its reviews. Documentation-only changes were merged without review.


## The burst engine

`src/burst.rs` and `src/burst/` replay a slice of the stream through every book at once with the results of `Replay`, about three times as fast. The day's message mix makes this possible: almost every message is an add that rests without trading, a cancel, or a replace, and each of those touches one price level and one queue entry.

- Messages are decoded in groups of 32 (`group`). Each group passes through four stages before it executes; while it waits, the stages prefetch the cache lines it will touch (`warm`): the queue entries of the orders it removes, the price levels its adds land on, and the queue tails. By the time a group executes, its memory is in cache.
- A book's levels sit in a window of 1,024 consecutive prices per side, indexed directly by price (`ladder`). A price outside the window gets a slot from a hashed table. An order is its entry in its level's append-only queue; a removed order leaves an empty entry that is skipped and reclaimed later.
- Within a group, the fast path (`fast`) runs all adds and then all removals, each producing exactly one event. An add that could trade, lands on a level that does not exist yet, or anything else the fast path cannot prove refuses; the group is cut there, the adds after the cut are undone, and the refused message runs alone on the exact path (`matching`), which matches like `OrderBook` and produces every event. Executions, trading actions and directory messages always take the exact path.
- The exact path decodes with `itch::decode` and applies the same `Ledger` as `Replay`, so counters, aggressor ids and errors share one implementation with the replay driver.
- Books the tables cannot represent move to an `OrderBook` and stay there.
- The prefetch is the crate's only unsafe code, in `src/prefetch.rs`; every other module forbids unsafe code.
