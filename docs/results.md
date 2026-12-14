# Results and correctness

## How correctness is checked

- **Differential testing against a reference model.** `harness/reference.rs` keeps every order in one flat list and scans it for each match. Property tests send random command streams to both books and require identical events, and identical snapshots of every resting order, after every command. A deterministic deep-book test does the same over 8,684 commands on 300 price levels per side, and `examples/diff_slice` replays 5,000,000 commands of six busy symbols from the real day through both books and compares every event.
- **Aggressor replay against Nasdaq's own executions.** When an ITCH execution names the order at the front of the best level, the replay sends it as the incoming order it really was, and the book's own matching has to trade against exactly that order or the replay stops. On the sample day 98.4% of executions replay this way, and 99.8% of plain E executions name the order this book has at the front, which checks the book's price-time priority against Nasdaq's.
- **A golden hash of the whole day.** SHA-256 over every event of every book and periodic snapshots of every book's full state, for all 268,744,780 messages of 30 December 2019. Every kept optimisation reproduced it.

## Results

Median of three whole-day runs of the measured build (`5639d81`) on one pinned vCPU of a shared Kaggle cloud VM: 4 vCPUs, Intel Xeon at 2.20 GHz (Broadwell), Linux, `rustc 1.100.0`, fat LTO.

| Measure | Result |
|---|---|
| Latency per message, p50 | 310 ns |
| Latency per message, p99 | 1.7 µs |
| Latency per message, p99.9 | 6.8 µs |
| Throughput, one vCPU | 2.38 million messages per second |
| Full-day latency p50, against previous `main` (`b0f637f`) | 23.9% less time (98% interval 20.5% to 27.2%) |
| Full-day throughput, against previous `main` (`b0f637f`) | 32.5% higher (98% interval 17.7% to 49.2%) |

What is timed: each message on its own, from splitting its frame off an in-memory buffer through decoding it and applying it to its book, matching included. Messages run back to back; the file is read in 64 MiB chunks outside the timed regions. The timer's own cost, about 20 ns on that machine, is included in every latency. Throughput comes from a separate pass with no per-message timer. The last two rows compare `5639d81` against `b0f637f` over the full 268,744,780-message day in 6 alternating pairs in the same session (A/A check in that session: inconclusive at +1.6%, interval −2.9% to +6.2% on p50, and −4.9%, interval −16.0% to +7.7% on throughput). In the same comparison, full-day p99 latency fell 16.9% (interval 10.0% to 23.3%), p99.9 latency fell 16.4% (interval 5.1% to 26.4%), and mean book-message latency fell 22.7% (interval 18.6% to 26.6%). On the six-symbol pre-decoded `book` microbenchmark, the combined change took 18.7% longer (interval +17.2% to +20.3%): each price level now takes 32 bytes instead of 8, so inserting or removing a level deep in one large book moves more memory. Over all 8,906 symbols of the full day the change is faster end to end.

These numbers are not directly comparable with the messages-per-second figures that ITCH book-building replays publish. Those replays rebuild the book from Nasdaq's executions without matching and divide wall time by the message count. Here matching runs throughout, the latency rows time each message separately, and the throughput pass times only parsing and applying from memory, leaving file reads out. Several published engines report higher throughput than this one.

