# Library API rules

The book (`OrderBook`, `Command`, `Event`):

- `OrderId` is `u64`, as ITCH order reference numbers are.
- `Limit` matches against the opposite side while its price crosses, then rests the remainder. `Market` matches at any price and cancels its remainder.
- `Reduce { by }` keeps time priority; reducing by the whole remaining quantity removes the order.
- `Replace` cancels the order and enters a new limit order on the same side with `new_id` (which may equal `id`), `price` and `qty`. The new order loses time priority and may trade.
- Events per command, in order:
  - Limit: `Rejected`, or `Accepted`, then for each maker a `Trade` followed by the maker's `Filled` if the trade emptied it, then the taker's `Filled` if nothing is left. A remainder rests with no event.
  - Market: `Rejected`, or `Accepted`, the same trades, then `Filled` or `Cancelled` for the taker's remainder.
  - Cancel: `Rejected` or `Cancelled`. Reduce: `Rejected` or `Reduced`, with `remaining == 0` when the order was removed.
  - Replace: `Rejected`, or `Replaced` followed by the new order's events as for Limit, without its `Accepted`.
- `Filled` means the order has nothing left and is gone from the book. `Rejected.id` is the first id the command names (for Replace, the old id).
- Rejection checks run in this order. Limit and Market: `ZeroQuantity`, `DuplicateOrderId`. Reduce: `UnknownOrder`, `ZeroQuantity`, `ReduceTooLarge`. Replace: `UnknownOrder`, `ZeroQuantity`, `DuplicateOrderId` (a `new_id` equal to the old id is fine).
- `DuplicateOrderId` means the id belongs to an order resting in the book. `UnknownOrder` covers ids that never existed and orders already filled or cancelled.
- `apply` never panics on bad input.
- `check_invariants` returns an error when the book is crossed, a level is empty, a level's total differs from the sum of its orders, the levels and the id map disagree on an order's side, price or queue node, an order rests with zero quantity, a level's queue links disagree, or a queue node is in use that no order or level owns.
- `LevelSnapshot.orders` lists `(id, remaining qty)` in time priority. `Snapshot` and `depth` list levels best price first.
- The `internals` feature exposes the book's parts for `examples/micro.rs`. They are not a stable API.

The ITCH parser (`itch`):

- A stream is a sequence of frames, each a 2-byte big-endian length followed by that many bytes of message. Nothing allocates; decoded fields are integers and byte arrays copied out of the input.
- `decode` takes the bytes after the length prefix and checks errors in this order: an empty body is `Empty`, an unknown type byte is `UnknownType` whatever the length, a length that does not match the type is `BadLength`, and only a message of the right length can be `BadField`.
- `decode` never panics. It reads a message's fields only after checking the body's length against its type, so every field read is in bounds.
- `message_length` counts the type byte and not the length prefix.
- `split_frame` returns `Ok(None)` for an empty buffer and `Truncated` when the buffer ends inside a frame.
- `Frames` yields one `Truncated` error for a trailing partial frame and ends; any other error also ends it. `Frames::offset` counts the bytes of the frames returned so far, so a chunked reader can carry a partial frame over.
- `Header.timestamp` is nanoseconds since midnight (48 bits on the wire). `Locate` is the per-day index of an instrument. `Symbol` is 8 bytes of space-padded ASCII.
- An add order's `buy` is `true` for `B` and `false` for `S`. An `H` message's state is `H` (halted), `P` (paused), `Q` (quotation only) or `T` (trading). An `S` message's event code is one of `O`, `S`, `Q`, `M`, `E`, `C`.
- Recognised and length-checked but not decoded: `Y` (Reg SHO restriction), `L` (market participant position), `V` (MWCB decline level), `W` (MWCB status), `K` (IPO quoting period update), `J` (LULD auction collar), `h` (operational halt), `P` (non-cross trade), `Q` (cross trade), `B` (broken trade), `I` (net order imbalance), `N` (retail price improvement), `O` (direct listing with capital raise price discovery).

The replay driver (`replay`):

- Synthetic aggressor ids start at `TAKER_ID_BASE` (2^63). An ITCH reference number at or above it is a `ReplayError`, and so is an aggressor that did not trade exactly against the named order.
- A `C` execution's price is ignored: the aggressor trades at the resting order's price, and `c_price_differs` counts how often the two differ.
- `R` records a locate's symbol and `H` its trading state; no other non-order message changes a book.
- An execution falls back to `Reduce`, counted in `exec_fallback_*`, when the named order rests at a price worse than its side's best (`not_best_price`), at the best price behind an older order (`behind_at_best`), is not in the book (`unknown`), has fewer shares left than the execution (`too_large`), or the execution is for zero shares (`zero_shares`).
- Only an explicit halted (`H`), paused (`P`) or quotation-only (`Q`) state counts as not trading. A security whose last `H` state was `T` or any other byte, or that has had no `H` yet, counts as trading.
- `rejections` is indexed by command kind (`CommandKind::ALL`) and reason (zero quantity, duplicate order id, unknown order, reduce too large); read it with `Stats::rejections_for`.
- `books` returns every book up to the highest locate that has received a command, by ascending locate; locates that never received one have empty books.

