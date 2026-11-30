# Read guard A1: added latency

Design `alice-read-guard` §4.2 (ค) sets the budget for the time the guard adds to a call: p50 ≤ 2 ms and p99 ≤ 10 ms
with a cache, p99 ≤ 25 ms without one. It applies to `recall` (10 results), `context` and the briefing. A1 has no
cache, and every number below meets the stricter budget.

## How it was measured

`crates/alice-daemon/tests/read_guard_latency.rs`, release build, run in-process:

```
ALICE_GATE_BENCH_CALLS=1000 cargo test --release -p alice-daemon --test read_guard_latency -- --ignored --nocapture
```

- Two services hold the same corpus: 900 memories, 300 in each of 3 projects. Each memory mentions 3 of 20 common-word
  entities, so the entity-related search has many cross-project candidates.
- **on** runs the defaults (`gate.related = "fenced"`, `gate.log = true`). **off** runs `gate.related = "all"` and
  `gate.log = false`, which is the fe7ca19 behaviour: the same SQL, with no log.
- Each kind gets 1,000 measured calls after 30 warm-up calls. The on and off calls alternate, and which one goes first
  alternates too, so machine load affects both sides the same way.
- Calls: `recall_for` (10 results, two-word query, chat in `alpha`), `context_for` and `capture_briefing_for`
  (`source=startup`). All of them carry a declared MCP audience, so the on side logs every row. 25,132 rows were
  written, none failed and none were dropped.

**The machine was not idle.** Load average was 15 to 23 on 14 cores (other people's OrbStack, Xcode and Go test
runs). `nice` was not used. The p99 figures carry that noise, and the off side shows it as much as the on side.

## Results (2026-11-30, branch read-guard-a1)

Three consecutive runs:

| run | call | off p50 | on p50 | added p50 | off p99 | on p99 | added p99 |
|---|---|---|---|---|---|---|---|
| 1 | recall(10) | 2.20 ms | 1.84 ms | −0.35 ms | 7.95 ms | 10.70 ms | +2.74 ms |
| 1 | context | 0.43 ms | 0.49 ms | +0.06 ms | 3.28 ms | 3.45 ms | +0.17 ms |
| 1 | briefing | 0.33 ms | 0.32 ms | −0.01 ms | 1.42 ms | 2.03 ms | +0.61 ms |
| 2 | recall(10) | 2.89 ms | 2.20 ms | −0.69 ms | 9.72 ms | 8.87 ms | −0.86 ms |
| 2 | context | 0.62 ms | 0.61 ms | −0.01 ms | 3.75 ms | 4.25 ms | +0.50 ms |
| 2 | briefing | 0.40 ms | 0.38 ms | −0.02 ms | 2.28 ms | 1.72 ms | −0.56 ms |
| 3 | recall(10) | 2.69 ms | 2.11 ms | −0.58 ms | 14.82 ms | 12.28 ms | −2.54 ms |
| 3 | context | 0.59 ms | 0.60 ms | +0.01 ms | 4.40 ms | 3.74 ms | −0.66 ms |
| 3 | briefing | 0.40 ms | 0.37 ms | −0.03 ms | 3.50 ms | 1.91 ms | −1.59 ms |

Against the budget, the largest added values seen are p50 +0.06 ms (budget 2 ms) and p99 +2.74 ms (budget 10 ms).

With A1 on, recall is *faster* at p50: the fenced entity query sorts only the allowed projects' rows. Logging adds
nothing measurable at p50. A read only appends to an in-memory buffer, and a separate thread hands the rows to the
writer.

## What changed after the first measurement

1. **The dropped rows.** The first version ran the entity query a second time, unfenced, just to list the `dropped`
   rows: +0.56 to +0.66 ms at p50 on every recall. It then moved that query off the answer's path. Review T-5 and the
   B1 comparator (T-4, row a4) showed the fenced list could lose an allowed row that the five places had held before.
   The recall now works out the pre-A1 list on the answer's path, as §2.9 states: it keeps its links and allowed rows,
   fills the free places from the fenced queries, and logs only that list's other-project entity rows as `dropped`.
   Its cost is in the tables above (recall p50 is still at or below the log-off side).
2. **The log under a polling client (T-4 row c1).** The comparator polls `get` with all 270 ids every 3 ms while it
   waits for access counts. With the log on, that wrote about 17,000 rows a second. Each 256-row commit reset the page
   cache of every reader, and the writer's automatic checkpoint (pwrite + fsync of the database file, about half of
   the writer's samples) competed with the readers' `pread`s. Recall in that repro (`/tmp/rg5/scripts/stall.py`,
   40 s, one recall every 200 ms) went from p50 6.7 / p99 78 ms (log off) to 69 / 858 ms (log on). Now identical reads
   within 2 s are one row with a `reads` count, the buffer flushes on a timer, and the writer runs log writes only
   when no other write waits. The same repro gives p50 6.7 / p99 52 ms (log on) and 6.5 / 42 ms (log off), at load
   about 20. The 1.2 million reads became 8,993 rows.
3. **JSON answers (`get_memory`, history, …).** Finding their items on the answer's path added +0.89 ms p50 and
   +10.3 ms p99 to `events(500)`. The answer is now serialized once on the path, and the log's thread finds the items.

## Log size

Measured on the repro store: 132 bytes per row on disk with no declared audience (528,763 rows, 70 MB). A row with a
full audience (client, cli, provider, a 36-character session id, pane) adds about 65 bytes, plus about 70 bytes in the
session index, so about 270 bytes. A recall writes 10 to 20 rows (its results, up to five related, and the dropped
ones); `context` and the briefing write one row per memory they show. 500 recalls a day at 18 rows is about 2.4 MB a
day, or about 73 MB at the default `gate.log_days = 30`. A client that re-reads the same memories writes one row per
memory and audience every 2 s, however often it reads. The table is in the database, so every backup holds it.

## Not measured

- The briefing through the real hook (`alice hook session-start` → HTTP). The service-level briefing above adds
  ≤ 0.61 ms at p99, so the hook's 2 s deadline is not at risk.
- An idle machine. This bench is the tool for that run.
