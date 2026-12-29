# Routing nested filters

[Issue #93](https://github.com/juspay/streamgres/issues/93) asks when it pays to
share parts of filters across subscriptions. This experiment builds on
[`fix/filter-cost`](https://github.com/juspay/streamgres/tree/fix/filter-cost).
The benchmark and both alternative evaluators compile only in the library test
target. The server's routing code is unchanged.

## Reproduce

On Linux with Rust in release mode, run from the repository root:

```sh
cargo test --locked --release --lib ivm::filter_bench -- --include-ignored --nocapture
```

[Source](../src/ivm/filter_bench.rs) · [All 81 measurements (CSV)](filter-routing.csv)

Each cell is the median of three independent processes on an Intel Core
i5-12450H with rustc 1.96.1. Each process builds one index and removes its
subscriptions in registration order. Times in the CSV are nanoseconds per
registration attempt, per complete row image routed, and per subscription
removed. Peak memory is Linux VmHWM in KiB for the entire child process,
including the test harness, input and allocator. Small RSS differences and
sub-microsecond timings are noisy. A dash means the guard refused the filter,
so there was nothing to route or remove.

## Results

Eight subscriptions, 12 binary OR groups joined by AND, six groups shared.
Raw DNF generates 4,096 disjuncts per subscription, each with 12 conditions.

| OR shape | Method | Register (µs) | Peak RSS (MiB) | Route (µs/write) | Remove (µs) |
| --- | --- | ---: | ---: | ---: | ---: |
| Same column | DNF | 15,264 | 103.4 | 1,027 | 82,404 |
| Same column | Limit + list rewrite | 241 | 14.3 | 2.75 | 5.79 |
| Same column | Tree | 2.63 | 7.0 | 2.12 | 1.49 |
| Same column | Shared DAG | 17.54 | 7.1 | 0.60 | 7.07 |
| Cross-column | DNF | 15,740 | 101.7 | 966 | 82,682 |
| Cross-column | Limit (refused) | 297 | 13.9 | — | — |
| Cross-column | Tree | 2.92 | 7.1 | 1.65 | 1.65 |
| Cross-column | Shared DAG | 18.21 | 7.1 | 0.63 | 7.33 |

The refusal policy rescued the same-column case by folding each OR into an
IN. At **eight** groups the filter was below the cap, so the policy still
built 256 disjuncts per subscription. At **ten** groups the estimated cost
was 10,240, just above the 10,000 default. At that point it folded the
same-column case and refused the cross-column case. Removal of the raw index
cost about five times registration at 12 groups. One place to investigate is
[`unlink`](../src/ivm/index.rs), which retains the surviving counters for
each condition as each dead disjunct is removed.

The DAG traded more expensive registration and removal for cheaper writes
in the half-shared cases above. Small filters still benefit from the existing
index. With two same-column groups it routed in 155 ns, versus 460 ns for
the tree and 204 ns for the DAG.

### How much does sharing matter?

For 256 subscriptions with 12 cross-column groups, the guard refused every
filter. Here are the two fallback paths in µs per write over all 256 roots.
Raw DNF was confined to the eight-subscription sweep to bound setup and
teardown costs.

| Identical OR groups | Tree | Shared DAG |
| ---: | ---: | ---: |
| 0/12 | 40.16 | 21.84 |
| 6/12 | 55.70 | 10.92 |
| 12/12 | 65.79 | 1.40 |

Even at zero shared groups the first leaf of each OR is common. At full
overlap the DAG shares the entire root. The targeted write then matches
everyone, which also changes the tree's short-circuiting and output cost.
These numbers describe this workload. A useful next experiment would measure
how many expensive filters on one table actually receive each write, since
both prototypes visit every root and the current index probes by value.

## Method

- **Dnf** uses `Where::to_dnf` and the real `TableIndex` registration, matching
  and unregistration paths. **Limited** also runs the maintainer's
  `Translated::within(10_000)` check, including the query wrapper, list rewrite
  and warning path when applicable.
- **Tree** stores a filter per subscription and short-circuits using
  `evaluate`. **Dag** interns structurally equal ordered subtrees, evaluates a
  visited node once per row epoch, and releases nodes when their last owner
  leaves. Both force the fallback path at every size to isolate its cost.
  A hybrid could use either only for filters the guard would refuse.
- Each group is `a_i = 0 OR a_i = token` or `a_i = 0 OR b_i = token`.
  The first shared groups use token 1, the others use the subscription
  number plus two. With eight subscriptions the group count varies from
  2 to 12 at half sharing. At ten groups, sharing varies independently
  through 0, 2, 5, 8 and 10 groups.
- The row mix is 25% each early miss, late miss, all first arms true,
  and matching the second arms of one target subscription in rotation.
  The timed loop runs whole batches for at least 20 ms and includes collecting
  IDs. It measures filter routing on a complete single-table insert image.
  Parsing, storage, old-row membership, windows, joins and delivery are outside
  the measurement.
- Each worker checks exact IDs against direct evaluation before timing,
  halfway through removal and after the last removal. The unit tests also
  cover duplicate roots, empty AND/OR, NULL, missing columns and the guard's
  rewrite/refusal boundary.
