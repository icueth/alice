# Read guard, step A1: the read log and the related fence

What an agent's chat gets from Alice, and only that: which memory ids, from which project, how big, by which path, for
which client and session. Step A1 of the read-guard design records it and closes one leak (memories of unrelated
projects listed under `related:` because they share a common word). The answers themselves do not change. The only
change is that `related:` lines through a shared entity of another project are left out.

Later steps (A2, A3: the gate's modes, labels, held placeholders) build on this log. They are not part of A1.

## The related fence

`recall` lists up to five memories one hop from its top results: through a **link** (supersedes, contradicts,
relates_to …) or through a **shared entity** (`entity:<name>`). Links are made on purpose and are always listed. A
shared entity can be any common word, so from A1 on an entity brings memories only from these projects:

| The recall | Projects an entity may bring related memories from |
|---|---|
| in a project (from its working directory or project hint, the same project recall boosts) | that project and `global` |
| in `global` (no project) | `global`, and the project of a top result the memory shares an entity with (any of the top three, not only the one it was first found from) |
| with `project` named by the caller | that project only |
| in a project that has never been written to | `global` |

How the five places are filled (design §2.9): the recall first works out the list it gave before A1. It keeps, in the
same order, every row of that list that is a link or an entity row from an allowed project. The places left free (by
other projects' entity rows) are then filled from the fenced queries, which filter by project before their limit. So
every link and every allowed related memory listed before A1 is still listed, often with more after it. The other
projects' entity rows of the pre-A1 list are the rows logged as `dropped`. Nothing else is: an allowed row that never
had a place is not a dropped row. This costs a second set of related queries on the answer's path (measured in the
cost section).

Team-store results are merged into the personal daemon's answer. The team store sends no related memories, so the
fence and the log both apply in the personal daemon after the merge. When the team store answers a personal daemon,
it logs that read on its own side as an HTTP read (P13).

## Settings

| Key | Default | Meaning |
|---|---|---|
| `gate.related` | `"fenced"` | `"all"` lists related memories from every project, as before A1. |
| `gate.log` | `true` | Keep the read log. `false` records nothing. |
| `gate.log_days` | `30` | Log rows older than this are deleted by the events prune maintenance job (at least 1). |

The defaults need no configuration. Changing any of them to the looser side (`all`, `false`, fewer days) counts as
weakening a protection: a `config.toml` edit applies after three identical reads, and `alice config set` applies at
once.

**Rolling back: prefer environment variables.** An older Alice rejects a `config.toml` that contains a section it does
not know. It keeps running on its last valid settings (or the defaults), and `alice doctor` shows FAIL. So if you might
go back to an older binary, switch A1 off with `ALICE_GATE_RELATED=all` and `ALICE_GATE_LOG=false` in the daemon's
environment. An older binary only warns about unknown `ALICE_*` variables. If you have set `gate.*` with `alice config
set`, run `alice config unset gate.related` (and the other keys) before you downgrade.

Never put `[gate]` in a repository's `.alice.toml`. That file accepts only `[privacy]`, and older versions refuse the
whole file when it has any other section.

## The log

The `gate_log` table has one row for each item a read released or left out: `at`, `channel`, `client`, `cli`,
`provider`, `session`, `pane`, `path`, `chat_project`, `item_id`, `item_project`, `outcome` (`full` or `dropped`),
`category` (always empty in A1), `bytes` and `reads`. It never holds content, titles or query text. A read that released
no item (no results, counts, a project list) gets one row with the answer's size.

Identical reads within one flush window (2 s) are one row: `reads` counts them, `at` is the first one's time and
`bytes` is their total. "Identical" means everything but the time and size is the same: channel, client, cli, provider,
session, pane, path, chat project, item, item project, outcome. Without this, a client that polls the same memories many
times a second wrote thousands of rows a second, and every commit of them slowed every reader (see the cost section).

```
alice gate log [--session <id>] [--since YYYY-MM-DD|RFC3339] [--client <name>] [--limit n] [--json]
```

This prints the newest rows first (200 by default, 5,000 at most). It is backed by `GET /api/v1/gate/log` with the
same parameters.

**Off the answer's path.** A read only adds its rows to an in-memory buffer of at most 10,000 distinct rows. A JSON
answer (get_memory, facts, history, reviews, the compat tools) is serialized once on the answer's path; the log's own
thread finds its items afterwards (at most 64 answers wait). Every 2 s (at once when the buffer is half full), the
log's thread hands the rows to the writer, 256 rows per write. The writer runs these writes last: while any other
write waits, a log write waits too (at most 16 rounds), and log rows commit in a transaction of their own, never in
the same transaction as a memory's write.

**When the log cannot write.** The answer is always identical and on time. A failed log write (a full disk, say) never
puts the writer into read-only mode. Only the memories' own writes do that, as before. The rows are counted, and
`alice doctor` shows a `read log` warning with the counts and the last error. These cases are counted too:

- **Full buffer:** the rows over it are dropped.
- **Paused:** below 1 GB of free disk (`MIN_FREE_BYTES` in `gate.rs`, fixed) the log records nothing and `alice doctor`
  shows `paused`. It resumes by itself once there is room.
- **Off:** if the `gate_log` table could not be made when the database opened (a full disk), the log is off for that
  run of the daemon, the daemon still starts, and doctor shows `off:` with the reason. The next start tries again.

**Size.** About 130 bytes per row on disk without a declared audience, and about 270 bytes with a full one. A recall
writes 10 to 20 rows. At 500 recalls a day that is about 2.4 MB a day, or about 73 MB over the default 30 days
(`gate.log_days`; the events prune job deletes older rows). The table lives in the database, so **every backup holds
it**: ids, projects, sizes and audiences, never content. Measurements are in
[benchmarks/read-guard-a1.md](benchmarks/read-guard-a1.md).

**Paths.** `path` holds the content code of the design. `channel` says how the read left the daemon, which covers the
design's channel-only codes:

| path | What | Where |
|---|---|---|
| P1 | `context` | MCP `context`, `POST /api/v1/context`, `alice context`, resource `memory://context` |
| P2 | session-start briefing | `GET /api/v1/capture/briefing` (`alice hook session-start`, the tenant `hook.sh`) |
| P3 / P4 | `recall`: a memory / a raw chunk | MCP `recall`, `POST /api/v1/recall`, `alice recall` |
| P5 | `recall`: a related memory (`full` or `dropped`) | the same |
| P6 | `get_memory` | MCP `get_memory`, `POST /api/v1/get`, `alice get`, resource `memory://m/<id>` |
| P7 | `query_facts` | MCP `query_facts`, `POST /api/v1/facts/query`, `alice facts` |
| P8 | the answer of `update_memory` | MCP `update_memory`, `POST /api/v1/update`, `alice update` |
| P9 | admin reads | `review_list`, `stats`, `GET /api/v1/reviews[/{id}]`, `/api/v1/stats`, `/api/v1/projects` |
| P10 | `mempalace_*` | the compat tools, `POST /api/v1/compat/call` |
| P11 / P12 / P13 | history (`/api/v1/events`, `/events/stream`, `alice history`) | the channel's code: `resource`, `cli`, `http` |

| channel | Meaning |
|---|---|
| `mcp` | an MCP tool (`/mcp`, or `alice mcp` on stdio) |
| `resource` | an MCP resource (P11) |
| `cli` | the `alice` CLI (P12) |
| `hook` | an agent hook's briefing |
| `http` | the HTTP API called directly (P13); the default when a request declares no channel |

The complete map of tools, resources and routes is `MCP_TOOLS`, `MCP_RESOURCES` and `HTTP_ROUTES` in
`crates/alice-daemon/src/gate.rs`. Tests fail when a registered tool, resource or route is missing from it. Writes
(`remember`, `assert_fact`, merges, ingest …) and status routes are mapped to "no stored content" and are not logged.

## Declaring the audience (for launchers such as Alula)

A read can say who it is for. The daemon records these values and never trusts them: they are labels, not
authentication. All of them are optional.

| Field | HTTP / MCP-over-HTTP header | Environment (stdio `alice mcp`, `alice hook`, the CLI) |
|---|---|---|
| channel | `X-Alice-Channel`: `mcp`, `resource`, `cli`, `hook`, `http` | set by the program |
| client | `X-Alice-Client` (over MCP, the client's own `clientInfo.name` wins) | set by the program (`alice-cli`, `alice-hook`, the MCP client's name) |
| CLI | `X-Alice-Cli` (e.g. `claude`, `codex`) | `ALICE_AUDIENCE_CLI` |
| provider | `X-Alice-Provider` (a profile name such as `default`) | `ALICE_AUDIENCE_PROVIDER` |
| session | `X-Alice-Session` | `ALICE_AUDIENCE_SESSION` |
| pane | `X-Alice-Pane` | `ALICE_AUDIENCE_PANE` |

A value is a short name: 1 to 64 characters from `A-Z a-z 0-9 . _ : # % + -`. A value with anything else (a URL, an
e-mail address, spaces), or one that the secret detector recognizes as a credential, is not recorded. Never send base
URLs, API keys or personal data in these fields. A caller cannot declare the `internal` channel: Alice's own reads
(the briefing's inner context, the team link, tests) are the only reads that go unlogged. The `ALICE_AUDIENCE_*`
variables are not settings: `alice config` and `alice doctor` ignore them.

## Upgrading and going back

The table is added without a schema version (`store/sql/additive_gate_log.sql`, `ADDITIVE` in `migrations.rs`). It is
created if missing every time the database is opened, and the schema stays at v8. A numbered migration would have made
every older binary open the database read-only ("schema vN is newer than this build").

Checked with the fe7ca19 binary on a database created and logged by this one: the older binary read and wrote memories,
`alice doctor` reported no database problem, `integrity_check` was `ok`, and it left `gate_log` alone. After that, the
new binary went on logging into the same table. Backups made by the new binary contain the table. An older binary that
restores such a backup simply ignores it.

`reads` was added after the first test builds of A1. A `gate_log` without it (only those builds made one) gets the
column when the database opens; no released binary reads the table.

## Cost

See [benchmarks/read-guard-a1.md](benchmarks/read-guard-a1.md) for the added latency of recall, context and the
briefing (release build, p50/p99).
