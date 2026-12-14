# Tests

```sh
cargo test --all-targets
```

- `tests/book.rs` holds the unit tests for the edge cases.
- `tests/prop.rs` sends random command streams to both books and requires identical events and identical snapshots after every command, along with the book's internal invariants. It runs 2,000 streams by default; set `PROPTEST_CASES` to run more, for example `PROPTEST_CASES=50000 cargo test --release --test prop`. It also checks that the generators reach the cases they are meant to cover.
- `tests/prop.rs` also checks four properties of the book on its own, from a fixed seed: matching never leaves the book crossed; shares are conserved (twice the traded shares plus the resting, cancelled, reduced and replaced-away shares equal the shares submitted); makers trade best price first and oldest first within a price; and cancelling a resting order twice cancels it once and then rejects it with `UnknownOrder`, leaving the book unchanged.
- `tests/layout.rs` requires every tracked file to sit under a known top-level folder or be a known top-level file, and `tests/features.rs` keeps `features.json`, the map of user-facing capabilities, complete: every library module, example and script is mapped, every mapped file exists, and each Python script's `--help` exits 0.
- `tests/deep.rs` is a deterministic deep-book differential test. It builds 300 price levels per side with queues of up to 252 orders, then cancels, reduces, replaces, sweeps, drains and repopulates, comparing events, snapshots and invariants with the reference after each of its 8,684 commands.
- `tests/replay.rs` covers the ITCH-to-command mapping and the counters; `tests/golden.rs` pins the hash encoding with digests computed independently from the documented byte layout; the parser's tests are in `src/itch.rs`.
- `tests/workload.rs` checks the microbenchmark workloads (see "Microbenchmarks" in [BENCHMARKING.md](../BENCHMARKING.md)) on a hand-made command stream: the derived operations rebuild each book's orders, levels and resting shares, each order-map operation matches a lookup the book makes, and the encoding round-trips. It also checks that the `level` operations contain exactly the looks at the front of a queue that the book makes. Its tests of the adapters that drive the real parts, of the share totals that catch an adapter skipping quantity changes, and of the read check that catches an adapter skipping a lookup or returning the wrong result, need the `internals` feature, so run the suite a second time with it:

```sh
cargo test --all-targets --features internals
```

CI runs the comment-ban lint (`python3 setup/lint/ratchet --base origin/main`, see `setup/lint/README.md`, with the layer rules in `setup/lint/rules/matching-engine-layers.yml`), the layer rules' tests (`python3 -m unittest discover -s setup/lint/tests -p test_layers.py`), `python3 scripts/test_compare_summary.py` and `python3 scripts/kaggle_bench.py --self-test`, then `cargo fmt --check`, then `cargo clippy --all-targets -- -D warnings` and `cargo test --all-targets` both without and with `--features internals`, on every push to a branch other than `main`. CI never sees the ITCH file. The golden check, the differential slice and the benchmark are local runs under Linux.

