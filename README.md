# Matching engine

A price-time priority order-matching engine in Rust, run against a full Nasdaq trading day: all 268,744,780 ITCH 5.0 messages of 30 December 2019, every one matched and timed. It does 2.38 million messages a second on one shared cloud vCPU.

## Results

Median of three whole-day runs of build `5639d81` on one pinned vCPU of a shared Kaggle VM (Intel Xeon at 2.20 GHz, Broadwell, Linux).

| Measure | Result |
|---|---|
| Latency per message, p50 | 310 ns |
| Latency per message, p99 | 1.7 µs |
| Latency per message, p99.9 | 6.8 µs |
| Throughput | 2.38 million messages a second |

A latency covers one message from its bytes in memory to the updated book, matching included. These numbers aren't comparable with ITCH replays that rebuild the book from Nasdaq's executions without matching, and several published engines report higher throughput. [docs/results.md](docs/results.md) has the method and the comparison with the previous build.

## How it's checked

- **Against a slow reference book.** Random command streams, a deep-book test and 5,000,000 commands of six busy symbols from the real day must give identical events and book snapshots in both books.
- **Against Nasdaq.** When an execution names the order at the front of the book, it's replayed as the incoming order it really was, and the book has to trade against exactly that order. 98.4% of the day's executions replay this way.
- **A golden hash of the day.** SHA-256 over every event and periodic snapshots of every book. Every optimisation that was kept reproduced it.

## How it works

Each instrument has one `OrderBook`: its price levels sit in a sorted vector with the best price cached, each level is a FIFO queue in a slab, and orders are found through an id map. An ITCH parser that never allocates feeds a replay driver that turns each message into book commands. The library has no runtime dependencies. [docs/design.md](docs/design.md) covers the parts and [docs/api.md](docs/api.md) the API.

## Run it

```sh
cargo test --all-targets
export ITCH_DIR="$HOME/.local/share/itch"
scripts/fetch-itch.sh                       # the ITCH sample, 3.5 GB compressed
cargo build --release --example replay
"${CARGO_TARGET_DIR:-target}"/release/examples/replay --check harness/golden/12302019.txt "$ITCH_DIR"/12302019.NASDAQ_ITCH50
scripts/bench.sh > bench.jsonl
```

The replay and benchmark run on Linux. [docs/replay.md](docs/replay.md) covers the data, the golden hash, the differential replay and the benchmark, [docs/testing.md](docs/testing.md) the tests, and [BENCHMARKING.md](BENCHMARKING.md) how two builds are compared.

## Limits

- One instrument per book, and no self-trade prevention: orders carry no owner.
- While a security is halted, Nasdaq holds crossing orders for the reopening cross, but this book always matches. On the sample day 15 books diverge from Nasdaq's for that reason.
- The benchmark host is a shared cloud VM.

## License

Licensed under either of the [MIT license](LICENSE-MIT) or the [Apache License, Version 2.0](LICENSE-APACHE), at your option.
