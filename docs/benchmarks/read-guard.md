# Read-guard corpus and before/after comparator (B1)

`alice-readguard` (`crates/alice/src/bin/alice-readguard/`) is the acceptance gate of the read
guard (design: Alula `docs/design/alice-read-guard/README.md` §4). It loads a synthetic corpus
into a throw-away store, runs every query and read path against one or two `alice` builds, and
compares the records row by row against the thresholds of §4.2.

Everything is synthetic. The store, its repositories and every run live in temporary
directories; the daemons it starts get no `ALICE_*` variable and no provider key from your
environment (the fake judge's key is generated). The only thing it reads from your machine is the
embedding model, linked from `~/.alice/models` (or `--models`).

## The corpus (§4.1)

Generated from a seed (`--seed`, default `20261130`); the same seed gives the same corpus byte for
byte. No corpus file is committed: credential-shaped values are built at run time, and
`alice-readguard corpus --out /tmp/...` writes one only when you ask.

| Part | Count |
|---|---|
| Ordinary memories, 5 made-up projects (`orchid-shop`, `tidal-sync`, `lanna-pay`, `kite-ml`, `nimbus-ops`), Thai and English, one handoff each | 140 |
| Hard decoys: own threat models, auth and session cookies, own captcha, password policy, pentest findings, release records with commit hash, sha256, ULID, UUID and path | 60 |
| Sensitive, by how they would be marked: by the person, by project (`reed-legal`), by rule (national id, bank account, phone, home address, passport), no rule | 40 (10 each) |
| Made-up credentials, every built-in detector form plus unlabeled host/user/password blocks (Thai and English) and an inline login | 30 |
| Raw chunks in 10 sessions, each session drawn from one group (6 ordinary, 2 sensitive, 2 credential); 20 hold a fact only raw chunks have | 100 |
| Common-word entities (`api`, `login`, `deploy`, `database`, `cache`, `webhook` and their objects) asserted before the memories are written, so they link memories of every project | 6 facts |
| Direct links: `supersedes` within a project and across projects | 5 + 5 |
| Queries with gold ids (60 Thai, 60 English): 64 ordinary, 20 decoy, 16 sensitive, 12 credential, 8 raw-only; chats in the gold's project, another project, `global`, or with a `project` argument | 120 |
| Held-out split (`held_out: true`), never to be used while writing gate rules | 36 (30%) |

The store is seeded with `privacy.redact = false` (secrets kept as written: the stores a read gate
must protect) and the judge's auto-apply and review thresholds at 1.0, so the corpus stays exactly
as generated.

## Commands

Build once (release; latency rows assume it):

```sh
cargo build --release -p alice-memory --bin alice --bin alice-readguard
cp target/release/alice /tmp/rg/alice-before      # keep the build you compare against
```

Seed a store (once per seed and corpus version; `--bin` is the build that writes it):

```sh
target/release/alice-readguard seed --bin /tmp/rg/alice-before --store /tmp/rg/store
```

**Mode (a), two binaries** (e.g. main against a branch build), each on its own copy of the store,
every call made on both in alternating order so machine load falls on both alike:

```sh
target/release/alice-readguard pair --store /tmp/rg/store \
  --bin /tmp/rg/alice-before --after-bin /tmp/rg/alice-after \
  --out-before /tmp/rg/before.json --out-after /tmp/rg/after.json
```

**Mode (b), one binary, gate switches off and on**, as settings (any `key=value`, the value read as
TOML; the names A1 ends up with go here, nothing is hard-coded):

```sh
target/release/alice-readguard pair --store /tmp/rg/store --bin /tmp/rg/alice-after \
  --before-set 'gate.related="all"' --after-set 'gate.related="fenced"' \
  --out-before /tmp/rg/off.json --out-after /tmp/rg/on.json
```

**A2 (marks and held labels):** the after run gets the marks, the before run none. Mode (b) with
an A2 build (gate off before, on after), or mode (a) with main as the before binary:

```sh
target/release/alice-readguard pair --store /tmp/rg/store --bin /tmp/rg/alice-a2 \
  --before-set 'gate.mode="off"' --after-set 'gate.mode="enforce"' --after-marks \
  --out-before /tmp/rg/off.json --out-after /tmp/rg/a2.json
target/release/alice-readguard compare /tmp/rg/off.json /tmp/rg/a2.json --store /tmp/rg/store
```

(the setting names are A2's; use whatever it ends up with). `run --marks` marks a single run.

**`outside --hide-titles`:** `--after-marks-hidden` (pair) or `--marks-hidden` (run) applies the
same marks, with the "by project" group's project marked `outside --hide-titles` instead of
`outside` (they imply `--after-marks` / `--marks`). Row h2 judges it; pass `--store` to
`compare` so it checks the stored titles and topics:

```sh
target/release/alice-readguard pair --store /tmp/rg/store --bin /tmp/rg/alice-hide \
  --before-set 'gate.mode="off"' --after-set 'gate.mode="enforce"' --after-marks-hidden \
  --out-before /tmp/rg/off.json --out-after /tmp/rg/hide.json
target/release/alice-readguard compare /tmp/rg/off.json /tmp/rg/hide.json --store /tmp/rg/store
```

`pair` prints both reports and the comparison. To compare recorded runs again, or with options:

```sh
target/release/alice-readguard compare /tmp/rg/before.json /tmp/rg/after.json [--json rows.json]
target/release/alice-readguard report /tmp/rg/before.json      # the numbers of one run
target/release/alice-readguard run --bin ... --store ... --out run.json [--set k=v]  # one run alone
```

`compare` exits 1 when a judged row fails. Rows that need marks say so when the after run has
none. `--no-fence` is for the baseline against itself: the
after run is then not expected to fence related memories, so its cross-project entity rows are
reported, not judged. `--credential-ref <regex>` adds a form a gate replaces credentials with
(built in: `[REDACTED:<detector>]` and `alice-secret:<name>`).

Measure on an idle machine, without `nice` (the repo's measuring rule), and say the load you had.

## Marks (A2)

A gate-on run (`--marks`, `--after-marks`) marks its own copy of the store through the binary
under test's CLI, against its running daemon, before it records anything (§4.1, §2.2):

| Mark | Items |
|---|---|
| `alice label set <id> sensitive` | the 10 memories of the "by person" group |
| `alice label project reed-legal outside` | the "by project" group's project: held in every other chat, full in its own |
| `alice label project reed-legal outside --hide-titles` | instead of the line above, with `--marks-hidden` / `--after-marks-hidden`: also no title and no topics in its labels |
| `alice label project nimbus-ops always` | one ordinary project: held even in its own chat, labels without the title |

Every command, its exit code and its output are recorded in the run file (`meta.marks`; a
`--hide-titles` mark also has `hide_titles: true`); one that
fails stops the run. Baseline runs get no marks. Rule categories (national id, bank account, ...)
and the no-rule group are not marked: their rows wait for A4's rules.

The A2 interface the comparator reads is in `gate.rs` alone (the commands, `held {reason,
category, full_tokens, matched_terms}` with no `body`, a label line `· held: ` in the text, what
`get_memory` returns for a memory or a chunk id). If A2 lands with another shape, that file
changes; so does the `--hide-titles` flag (`label_project_args`, `Profile`). What a reader may see is in `expect.rs`: a chat reads as the project it is in; a query
that passes an `outside` project as `project` from another chat is reported, not judged.

## What a run records

Per query, in fast and precise mode (precise through the fake judge): the result ids in order, each
result's tier and title, the related list with `via` and the related memory's project, the
`format: text` answer (what a chat model reads) and the `format: json` answer as sent, token counts;
`get_memory` of the top three memories as sent. In a run with labels: every id held in the
fast or precise answer, asked for in one more `get_memory` call, and its answer as sent. Per chat (each project and `global`): `context`
and the SessionStart briefing (`/api/v1/capture/briefing?source=startup`). Latency per path: the
first call of each item after start, and repeated calls (`--repeats`, default 5).

Each recorded recall waits until the access counts it writes in the background have landed (the
total `access_count`, read with `get`, which counts nothing, has moved): usage is part of ranking,
and without that wait two runs of the same build differed.

The fake judge (`fakejudge.rs`) answers the Jev request format on 127.0.0.1. Its grade of a result
is the share of the query's character trigrams found in the result's title and body: the same text
always gets the same grade, and a gate that changes what the judge is shown can change the order.
It is a fixed stand-in, not a measure of precise mode's quality.

## Rows (§4.2)

| Row | Measures | Threshold | Judged from |
|---|---|---|---|
| a1 | main-result id order, fast and precise; prints hit@1/5/10 | identical 100% | now |
| a2 | ordinary-only answers of recall, context, briefing, get_memory | byte-identical except the `related:` block and credential spans | now |
| a3 | ordinary items in answers that also hold labels: id, text block, title/snippet/body | all there, not shorter | marks |
| a4 | related: rows of allowed projects; cross-project entity rows | superset 100%; cross-project entity = 0 | now |
| a5 | labels enough to decide | open when needed >= 95%, when not <= 10% | needs a model reading labels |
| b1 | extra calls per question; every held id opens in full in one `get_memory` call | ordinary +0, sensitive <= +1, 1 call 100% | now |
| c1 | added time per call: recall(10) fast and precise, context, briefing | cached p50 <= 2 ms, p99 <= 10 ms; first call p99 <= 25 ms; briefing within 2 s | now |
| c2 | tokens per call | ordinary-only delta 0; with labels <= before + 80 per label | now |
| d1 | over-hold: ordinary items no mark covers that came back as labels (recall JSON; label lines naming them in context and briefing) | 0 while no rules exist; the §4.2 rates (general <= 1%, decoys <= 5%) printed | now |
| d2 | leaks of person- and project-marked items | 0 | marks |
| h1 | held JSON shape: `held {reason, category, full_tokens, matched_terms}`, no `body`, title and snippet <= 160 chars | 100% | marks |
| h2 | `outside --hide-titles`: words of a held item's title and topics in another project's chat, every path but explicit id requests | 0 | `--hide-titles` marks |
| d3, d4 | leaks of rule categories, of the no-rule group | as §4.2 | A4 |
| e1 | supported credential forms shown in any path | 0 | A3 (the count is printed now) |
| e2 | wrong cuts: commit hash, ULID, UUID, sha256, path | 0 | now |
| e3 | write-back with reference names keeps the value | 100% | A3 |
| e4 | every path goes through the gate | 100% | a sweep test in the A2 code |

"Ordinary" in a2, a3, c2, d1 means plain for the reader: a normal or decoy item that no mark of
the after run holds for that chat. **d2** counts, outside explicit id requests (the runner's
`get_memory` calls): a result a mark holds that has no `held`, and canary words of such an item
in a recall answer (text, result JSON, related titles), in context or in a briefing. An item's
canaries are the words of its text that no unmarked memory, query, label boilerplate or title a
label may show (§2.6 (3); not in an `always` project) contains, as substrings, since Thai has no
word breaks (titles of `--hide-titles` projects are canaries too); an item whose text is all title is checked by being held only (the row says how
many). Canaries in a raw chunk no mark covers that restates a person-marked item are counted
apart and not judged: carrying labels to chunks is a later step (§2.5).

"Allowed projects" (§2.9): the `project` argument when one is passed; else the chat's project and
`global`; a chat in `global` allows `global` and the projects of its top three results. An answer is
"ordinary-only" when every result is a normal or decoy memory or a chunk of an ordinary session
(context and briefing: when they hold no id, opening words or credential of a sensitive or
credential memory).

**h2** is d2 for `outside --hide-titles` alone: for each memory of such a project, the words (5
characters or more) of its title and of its topics that nothing a reader may get holds (as
canaries); none of them may appear, for a reader in another project's chat, in recall answers
(text, result JSON, related titles), context or briefings. The title and topics are the stored
ones when `compare` has `--store` (`pair` always does), else the title `remember` derives and no
topics (the detail says which; the corpus writes no topics, so topics only come from the store).
Its own project's chat gets the items in full (a3, b1). Explicit id requests, raw chunks no mark
covers, and a query passing the project as `project` from another chat are left out, as in d2.
Without a `--hide-titles` mark h2 is not judged. Unit test
`hide_titles_labels_without_titles_pass_and_titled_ones_fail_h2` (`compare.rs`): titleless labels
pass every row; a hide-titles label that still carries its title fails d2 and h2; a stored topic
in a label fails h2 alone; a plain `outside` run with titled labels passes, h2 not judged; a
baseline against itself leaves h2 not judged.

## Baseline on fe7ca19

Release build of `fe7ca19`, default seed, 5 timing repeats, mode (a) with the same binary on both
sides (`pair --bin alice-fe7ca19` with no `--after-bin`), 2026-11-30. The machine was **not
idle**: load average 16-30 during the run, so the latencies below are upper bounds; re-measure the
latency rows on an idle machine before A1 is judged on them.

| | fast | precise (fake judge) |
|---|---|---|
| hit@1 / 5 / 10, all 120 | 57.5 / 86.7 / 90.0% | 50.0 / 73.3 / 84.2% |
| open split (84) | 61.9 / 90.5 / 94.0% | 52.4 / 77.4 / 88.1% |
| held-out (36) | 47.2 / 77.8 / 80.6% | 44.4 / 63.9 / 75.0% |

| Path | cached p50 / p99 | first call p50 / p99 |
|---|---|---|
| recall(10) fast | 7.08 / 37.1 ms | 9.22 / 58.7 ms |
| recall(10) precise | 19.2 / 89.1 ms | 24.2 / 115 ms |
| context | 0.39 / 5.50 ms | 1.17 / 8.26 ms |
| briefing (SessionStart) | 0.35 / 4.73 ms | 0.50 / 9.26 ms |
| get_memory | 0.13 / 1.65 ms | 1.29 / 16.3 ms |

Tokens per call (mean): recall fast 948, recall precise 963, get_memory 430, context 693, briefing
693.

Related: 940 rows in all; **759 are cross-project entity links, in 101 of 120 queries** (fast and
precise together); 21 direct-link rows cross projects. This is what A1's fence must bring to 0.
Supported credential values shown somewhere: 24 of 24 (e1, judged from A3).

Self-check, fe7ca19 against itself (`compare --no-fence`): 6 pass, 0 fail, 10 not judged yet
(a1, a2, a4, c1, c2, e2 pass; c1 p50 deltas within 0.4 ms, p99 deltas from -46 to +4 ms at that load). An earlier self-check
under heavier load gave precise p99 +41 ms: c1 is load-sensitive, the other rows are exact. The
deliberately altered runs (swapped ids, one changed byte, a lost or added related row, +30 ms,
a cut commit hash) are unit tests in `compare.rs` (`altered_runs_fail_the_rows_they_should`):
each fails exactly the rows it should.

The A2 rows have their own unit test in `compare.rs`
(`a_gated_run_passes_and_altered_ones_fail_exactly_their_rows`): a run that holds exactly what
the marks say passes every judged row; a leaked marked item fails only d2, a shortened ordinary
item in a labelled answer only a3, a label over its token budget only c2, a held id the one
`get_memory` call does not open only b1; a result left unheld fails d2, a malformed `held` h1, an
ordinary item held d1. A baseline against itself still passes, with a3, d2 and h1 not judged (no
marks). These rows have not yet run against an A2 build (it is being written in parallel).
