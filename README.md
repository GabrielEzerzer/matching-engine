# Matching engine

A price-time priority order-matching engine in Rust, run against a full Nasdaq trading day: all 268,744,780 ITCH 5.0 messages of 30 December 2019, every one matched and checked. It replays the day at 24.8 million messages a second on one core.

## Results

Medians of three whole-day runs on one pinned core of a cloud VM (Intel Xeon Platinum 8581C at 2.3 GHz, Linux, huge pages).

| | One message at a time (`Replay`) | In groups (`Burst`) |
|---|---|---|
| Throughput, messages a second | 8.9 million | **24.8 million** |
| Latency p50, each message on its own | 130 ns | 98 ns |
| Latency p99 | 474 ns | 462 ns |
| Latency p99.9 | 927 ns | 791 ns |
| Peak memory | 0.32 GB | 2.5 GB |

Both engines give exactly the same events. `Burst` needs messages waiting to reach that throughput: it works on about 100 at once, so that their cache misses overlap, and a message then takes up to 6.3 µs (median) from the start of its decoding until its events are out. The previous version did 7.9 million a second on this machine, so this is 3.1 times that, short of the ten times that was the aim. [docs/results.md](docs/results.md) has the method, what limits it, what didn't work and a comparison with public engines.

## How it's checked

- **Against a slow reference book.** Random command streams, a deep-book test and 5,000,000 commands of six busy symbols from the real day must give identical events and book snapshots in both books.
- **Against Nasdaq.** When an execution names the order at the front of the book while the security is trading, it's replayed as the incoming order it really was, and the book has to trade against exactly that order. 98.4% of the day's executions replay this way.
- **A golden hash of the day.** SHA-256 over every event and periodic snapshots of every book. Both engines give the same hash, on this day and on a second one.
- **Hostile streams.** Generated messages aimed at the fast engine's shortcuts, cut at every kind of boundary, must give the same events, errors and books in both engines and the reference book.

## How it works

Each instrument has one `OrderBook`: its price levels sit in a sorted vector with the best price cached, each level is a FIFO queue in a slab, and orders are found through an id map. An ITCH parser that never allocates feeds a replay driver that turns each message into book commands. `Burst` gives the same results from different structures: it decodes messages in groups, prefetches what they will touch, and runs the simple ones without branching on their type. The library has no runtime dependencies. [docs/design.md](docs/design.md) covers the parts and [docs/api.md](docs/api.md) the API.

## Run it

```sh
cargo test --all-targets
export ITCH_DIR="$HOME/.local/share/itch"
scripts/fetch-itch.sh                       # the ITCH sample, 3.5 GB compressed
cargo build --release --example replay
"${CARGO_TARGET_DIR:-target}"/release/examples/replay --check harness/golden/12302019.txt "$ITCH_DIR"/12302019.NASDAQ_ITCH50
export GLIBC_TUNABLES=glibc.malloc.hugetlb=1     # huge pages, as in the table above
scripts/bench.sh -e burst > bench.jsonl          # leave out -e burst for Replay
```

The replay and benchmark run on Linux. [docs/replay.md](docs/replay.md) covers the data, the golden hash, the differential replay and the benchmark, [docs/testing.md](docs/testing.md) the tests, and [BENCHMARKING.md](BENCHMARKING.md) how two builds are compared.

## Limits

- One instrument per book, and no self-trade prevention: orders carry no owner.
- After a halt the replay does not run the reopening cross: orders rest while a security is not trading, and Nasdaq's own executions of the cross then clear the book.
- The benchmark host is a shared cloud VM.

## License

Licensed under either of the [MIT license](LICENSE-MIT) or the [Apache License, Version 2.0](LICENSE-APACHE), at your option.
