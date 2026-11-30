# Read guard A1: added latency

Design `alice-read-guard` §4.2 (ค) sets the budget for the time the guard adds to a call: p50 ≤ 2 ms and p99 ≤ 10 ms
with a cache, p99 ≤ 25 ms without one. It applies to `recall` (10 results), `context` and the briefing. A1 has no
cache. The latest numbers are in [the idle section](#idle-section-main-4ff6000-2026-12-01-no-idle-window-came): no
idle window came, so they were measured at load 4 to 54 on 14 cores. The older ones further down were measured at load
60 to 290.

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
  (`source=startup`), and `events_for` with 500 events. All of them carry a declared MCP audience, so the on side
  logs every row; none failed and none were dropped.

**The machine was not idle.** The load average is given for every run (other projects' test runs). `nice` was not
used. The p99 figures carry that noise, and the off side shows it as much as the on side.

## Idle section: main 4ff6000, 2026-12-01 (no idle window came)

**No run here was made on an idle machine.** A script waited 3 h (03:29–06:29) for load1 ≤ 4 with no `cargo` or
`rustc` process of anyone, sampling every 15 s (713 samples; load1 min 2.29, median 8.76, max 57.15). Load1 was ≤ 4
in 52 samples and no `cargo`/`rustc` ran in 3, but never both at once. The minimum, 2.29 at 05:48, had 2 such
processes. At the deadline the runs started back to back. The lowest load a run got is that of bench1 (load1 about
4.4), with builds of another project running. Every load sample of every run had a `cargo` or `rustc` process.

Release builds of fe7ca19 and 4ff6000. `alice --version` carries no commit id, so each was built from a clean tree at
that commit with the workspace crates rebuilt; only the 4ff6000 binary contains `gate_log`, and in the pairs only it
fences (a4). sha256: fe7ca19 `8c9e3fbd4a00…`, 4ff6000 `97ce4455977b…`.

A `CARGO_TARGET_DIR` shared by two worktrees is not safe: the workspace crates get the same artifact names, and cargo
judges them by file time, so a worktree whose files are older than the last build reuses the other commit's libraries.
Here the first 4ff6000 release build failed that way. `cargo clean -p` the four workspace crates when switching.

### Per row of §4.2 (ค)

Budgets: added p50 ≤ 2 ms, cached p99 ≤ +10 ms, first-call p99 ≤ +25 ms. Values are added time (after − before)
from `compare`, fe7ca19 → 4ff6000, two runs (ab1 / ab2). First-call p99 has 120 samples for recall and only 7 for
`context` and the briefing, so for those two it is the slowest call.

| call | added p50 (cached) | cached p99 | first-call p99 | verdict |
|---|---|---|---|---|
| recall(10) fast | +0.69 / +0.55 ms | **+16.08** / +4.93 ms | +12.00 / −1.49 ms | p50 and first call pass; cached p99 over in ab1, within in ab2 |
| recall(10) precise (fake judge) | −0.27 / +0.67 ms | −15.31 / +0.65 ms | −5.24 / +0.08 ms | pass in both |
| context | +0.04 / +0.31 ms | −34.97 / −30.68 ms | −0.50 / +0.05 ms | pass in both |
| briefing (SessionStart) | −0.05 / −0.15 ms | −1.64 / +1.81 ms | +0.07 / −0.26 ms | pass in both; slowest p99 30 ms against the 2 s hook deadline |

Log off → on, both 4ff6000 (log1 / log2). This measures the log alone; both sides fence.

| call | added p50 (cached) | cached p99 | first-call p99 | verdict |
|---|---|---|---|---|
| recall(10) fast | +0.34 / +0.01 ms | +2.40 / **+10.01** ms | +0.81 / −42.65 ms | cached p99 over by 0.01 ms in log2 |
| recall(10) precise | −1.01 / −0.78 ms | +0.37 / +9.26 ms | −15.17 / −100.95 ms | pass in both |
| context | +0.11 / +0.11 ms | +1.09 / **+16.24** ms | −0.74 / −1.68 ms | cached p99 over in log2 |
| briefing | −0.03 / −0.16 ms | +0.09 / +7.74 ms | −0.27 / +0.09 ms | pass in both |

So c1 as a whole passes in ab2 and log1 and fails in ab1 and log2, on cached p99 only. Each row that is over in one
run is within budget in the other run of its pair type, and `context`, over in log2 (load up to 54), was 31 to 35 ms
*faster* at p99 after than before in both ab runs. That points to load noise in the p99, but it is not an idle-machine
proof of it.

| run | sides | load1 min / median / max | c1 |
|---|---|---|---|
| ab1 | fe7ca19 → 4ff6000 | 6.58 / 10.21 / 16.06 | fail (recall fast cached p99) |
| log1 | 4ff6000, log off → on | 9.75 / 17.64 / 26.64 | pass |
| ab2 | fe7ca19 → 4ff6000 | 13.59 / 16.56 / 38.77 | pass |
| log2 | 4ff6000, log off → on | 21.17 / 33.49 / 54.21 | fail (recall fast, context cached p99) |

**a1, a2, a4, c2, e2 pass in all four.** a1: 0 of 240 answers differ. a2: 0 of 184 ordinary-only answers differ.
a4: 0 allowed rows lost; cross-project entity rows 762 → 0 in ab1 and ab2, 0 → 0 in the log pairs. c2: 0 of 184
differ. e2: 0 of 762 shown values cut.

The pairs seed and compare one store made by the fe7ca19 binary. After `seed`, that binary stopped cleanly but left a
non-empty `alice.db-wal`; `pair` ran, but its closing comparison and `compare --store` refused the store. After
`sqlite3 alice.db 'PRAGMA wal_checkpoint(TRUNCATE)'` (integrity ok, 270 memories) `compare --store` was run on the
recorded runs; nothing was measured again.

### In-process bench (`read_guard_latency`, 1,000 calls per kind, on against off)

| run (load1 min / median / max) | call | off p50 | on p50 | added p50 | off p99 | on p99 | added p99 |
|---|---|---|---|---|---|---|---|
| 1 (4.05 / 4.43 / 6.78) | recall(10) | 4.32 ms | 5.74 ms | +1.42 ms | 8.84 ms | 13.54 ms | +4.70 ms |
| 1 | context | 0.94 ms | 1.06 ms | +0.13 ms | 3.81 ms | 3.06 ms | −0.74 ms |
| 1 | briefing | 0.73 ms | 0.73 ms | −0.00 ms | 2.30 ms | 2.46 ms | +0.16 ms |
| 1 | events(500) | 1.32 ms | 1.68 ms | +0.36 ms | 3.59 ms | 4.14 ms | +0.55 ms |
| 2 (16.05 / 17.25 / 19.24) | recall(10) | 5.70 ms | 7.45 ms | +1.76 ms | 18.77 ms | 21.23 ms | +2.45 ms |
| 2 | context | 1.41 ms | 1.55 ms | +0.13 ms | 7.85 ms | 10.19 ms | +2.34 ms |
| 2 | briefing | 1.12 ms | 1.13 ms | +0.01 ms | 6.21 ms | 6.05 ms | −0.16 ms |
| 2 | events(500) | 1.69 ms | 2.02 ms | +0.32 ms | 7.28 ms | 6.79 ms | −0.50 ms |
| 3 (30.48 / 33.35 / 37.55) | recall(10) | 6.68 ms | 9.33 ms | +2.65 ms | 50.51 ms | 55.06 ms | +4.54 ms |
| 3 | context | 1.80 ms | 1.96 ms | +0.16 ms | 32.84 ms | 26.18 ms | −6.66 ms |
| 3 | briefing | 1.33 ms | 1.36 ms | +0.03 ms | 19.89 ms | 19.37 ms | −0.51 ms |
| 3 | events(500) | 2.05 ms | 2.35 ms | +0.30 ms | 23.06 ms | 23.13 ms | +0.07 ms |

Every call logged, none failed or dropped; both sides showed 4,200 related lines. The bench has no cache and no
separate first call; every added p99 is at most +4.70 ms, within both p99 budgets. **recall(10) added p50 was +1.42 and
+1.76 ms (within 2 ms) in the two runs at load ≤ 19, and +2.65 ms (over) at load 30–38.** That is 31 to 40% of the
call's own time, so it grows with load. Context and the briefing add at most +0.16 ms at p50. The pairs add less to
recall at p50 (fast ≤ +0.69 ms); they use another corpus and call the daemon over HTTP.

## Results (2026-12-01, branch read-guard-a1 at adfc2bc)

The machine was far from idle: load average 60 to 190 on 14 cores (other projects' test runs), so even the off side is
2 to 5 times slower than in the first runs. Three consecutive runs, `events(500)` included (a 500-row history, the
largest JSON answer the log reads):

| run (load1) | call | off p50 | on p50 | added p50 | off p99 | on p99 | added p99 |
|---|---|---|---|---|---|---|---|
| 1 (60–130) | recall(10) | 10.67 ms | 13.26 ms | +2.59 ms | 66.18 ms | 69.63 ms | +3.45 ms |
| 1 | context | 2.49 ms | 2.75 ms | +0.27 ms | 28.23 ms | 30.36 ms | +2.13 ms |
| 1 | briefing | 1.71 ms | 1.73 ms | +0.02 ms | 30.39 ms | 25.85 ms | −4.53 ms |
| 1 | events(500) | 2.62 ms | 2.67 ms | +0.06 ms | 25.18 ms | 29.56 ms | +4.38 ms |
| 2 (~164) | recall(10) | 5.29 ms | 7.40 ms | +2.11 ms | 33.42 ms | 40.53 ms | +7.12 ms |
| 2 | context | 1.27 ms | 1.43 ms | +0.16 ms | 16.39 ms | 12.30 ms | −4.10 ms |
| 2 | briefing | 1.05 ms | 1.07 ms | +0.01 ms | 11.60 ms | 13.43 ms | +1.83 ms |
| 2 | events(500) | 1.69 ms | 2.01 ms | +0.32 ms | 13.57 ms | 13.88 ms | +0.31 ms |
| 3 (~105) | recall(10) | 2.30 ms | 3.03 ms | +0.73 ms | 52.81 ms | 48.23 ms | −4.58 ms |
| 3 | context | 0.48 ms | 0.53 ms | +0.05 ms | 18.82 ms | 28.73 ms | +9.91 ms |
| 3 | briefing | 0.38 ms | 0.42 ms | +0.04 ms | 13.05 ms | 18.81 ms | +5.76 ms |
| 3 | events(500) | 0.70 ms | 0.86 ms | +0.16 ms | 18.60 ms | 18.82 ms | +0.23 ms |

- **Recall** pays for the §2.9 fence: the unfenced list plus the fenced queries that fill its free places. That adds
  about a third of the call's own time. It was +0.73 ms at p50 at the lowest load seen (budget 2 ms), and grows with
  load (+2.11 and +2.59 ms when the call itself took 5 to 11 ms). Lower-load runs are in the idle section below.
- **Context, briefing, events(500)**: at most +0.32 ms at p50. events(500) was +0.89 ms p50 and +10.3 ms p99 before
  its items moved off the answer's path.
- **p99** swings either way by up to ±10 ms on both sides at this load, and on no call is it worse in every run.

### The comparator (`alice-readguard pair`, design §4.2, 2026-11-30/12-01)

Release builds; the store is seeded with fe7ca19; 5 repeats; `compare --store` (main 72c140e). Every run passes a1
(id order, hit@k), a2 (ordinary answers byte for byte, `get_memory` access counts included), a4 (allowed related a
superset, cross-project entity rows 763–768 → 0), c2 (tokens) and e2.

| run | sides | load1 (min–max) | c1 |
|---|---|---|---|
| a, a2nd | fe7ca19 → 2347880 | 160–291 | fail: first-call / cached p99 deltas of ±100 to 560 ms in both directions |
| b | fe7ca19 → adfc2bc | 185–239 | **pass** (first p99 fast +18.3, precise −30.8 ms; cached p50 ≤ +0.89 ms) |
| iso, iso2 | 2347880, log off → on | 169–217 | fail: same swings both ways (iso2: fast first p99 −274 ms) |
| iso3 | adfc2bc, log off → on | 65–180 | fail on one value: precise cached p99 +36.7 ms. First-call p99 fast +8.5, precise +4.2 ms; cached p50 ≤ +0.24 ms |

With the log on, the T-4 stall (first-call recall 387–612 ms against 7–8 ms with the log off) does not come back in
any run. The remaining c1 failures are p99 values at a load average 5 to 15 times the core count. They go both ways,
and T-4's fe7ca19-against-itself pair showed the same size (+18 to +38 ms cached p99).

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
- A truly idle machine (load1 ≤ 4 with no build running). The idle section below is the closest run so far.
