# Read guard, step A1: the read log and the related fence

What an agent's chat gets from Alice, and only that: which memory ids, from which project, how big, by which path, for
which client and session. Step A1 of the read-guard design records it and closes one leak (memories of unrelated
projects listed under `related:` because they share a common word). The answers themselves do not change. The only
change is that `related:` lines through a shared entity of another project are left out.

Step A2 (marks, held labels, reader levels, the gate's modes) is described in [Step A2](#step-a2-marks-and-held-labels)
below. Later steps (A3 credential references, A4 category rules) build on both.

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
thread finds its items afterwards (at most 64 answers wait). 2 s after the first waiting row came (at once when the
buffer is half full), the log's thread hands the rows to the writer, 256 rows per write. While no row waits, the thread
sleeps until a read wakes it, so a daemon nobody reads from is not woken for its log; only a paused log (low disk)
keeps looking every 2 s, to resume by itself. The rows waiting when the daemon stops are written before the writer
ends. The writer runs these writes last: while any other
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

A launcher can also label one session's writes and bound what it reads and writes (`ALICE_SESSION`, `ALICE_TOPICS`,
`ALICE_READ_SCOPE`, `ALICE_WRITE`, `ALICE_SHARE` and their `X-Alice-*` headers). Unlike the audience, those are
enforced: see [session-bounds.md](session-bounds.md).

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

# Step A2: marks and held labels

From A2 on, a person can mark a memory, a raw chunk or a whole project, and a chat's **general reads** (recall,
context, the briefing, facts, history, reviews, `mempalace_*` searches, resources, the HTTP API, the CLI without a
terminal) get a short **label** in place of a marked item. Asking for an item **by id** (`get_memory`,
`memory://m/<id>`, `mempalace_get_drawer`) is the request: it returns the item whole in that one call, with no
confirmation step.

**With no marks in the store and no reader level declared, every answer is byte-identical to A1** (0d7fc3c). The gate
then decides nothing: it checks one in-memory flag per call.

## Marks

| Command | Effect |
|---|---|
| `alice label set <id> sensitive [--label "…"]` | The memory or raw chunk is held from every chat's general reads. `--label` is your own label text (one line, at most 160 characters), shown instead of its title. |
| `alice label set <id> normal` | Never held, whatever its project's mark (a person's mark beats a project's). |
| `alice label clear <id>` | Removes your mark from the item. |
| `alice label project <slug> outside` | The project's memories and raw chunks are held from chats of **other** projects. A chat in `global`, or one that does not say where it is, counts as another project. |
| `alice label project <slug> outside --hide-titles` | As `outside`, and its labels show **no title and no topics** (see [Hidden titles](#hidden-titles)). Its own chat still gets everything whole. |
| `alice label project <slug> always` | Held from **every** chat, the project's own included, and its labels show no title and no topics (as hidden titles, below). |
| `alice label project <slug> off` | Removes the project's mark. |
| `alice label list` | Every mark (a hidden-titles project shows `outside (titles hidden)`). |
| `alice gate why <id>` | The item's marks (`project mark: outside (titles hidden)`), and what a chat of its own project and of another project get. |

Only positive evidence holds an item: a mark. Top wins: the person's mark on the item, then its project's mark. A fact
takes the mark of the memory it cites as its source (`source_memory_id`); a raw chunk takes its own mark, else its
session's project mark; team results are gated in the personal daemon after the merge.

Marks are stored in the database (`gate_labels`), never in `.alice.toml`. A mark stays across edits of the item. When
`alice projects merge` merges a marked project, the target takes the **stricter** of the two project marks (`always` >
`outside --hide-titles` > `outside` > none), so merged rows stay held; `alice undo` of the merge puts the target's own mark back.

**Lowering a mark** (sensitive → normal or cleared, a project to a looser level or `off`, hidden titles → shown,
`always` → `outside --hide-titles`) works only from the `alice` CLI on a terminal; over MCP there is no tool for it, and without a terminal it is refused. Every mark change is in the
read log (path `label`, outcome `mark` or `downgrade`) and in the daemon's log. The writer checks the change against
the mark as it is when the change is written, so a mark raised by another change in between is never lowered
unchecked.

**What counts as a person at a terminal.** The `alice` CLI takes a run for a person's only when stdin and stdout are
terminals **and** none of the variables agents and launchers set in their shells is set (non-empty):
`ALICE_AUDIENCE_CLI`, `ALICE_AUDIENCE_PROVIDER`, `ALICE_AUDIENCE_SESSION`, `ALICE_AUDIENCE_PANE`, `CLAUDECODE`,
`CLAUDE_CODE_ENTRYPOINT`, `CLAUDE_CODE_SESSION_ID`, `AI_AGENT`, `ALULA_PANE`, `AGENTSPACE_PANE`, `OPENRIG_SESSION`,
`GEMINI_CLI`, `CURSOR_AGENT`, `AIDER_MODEL`, and any `CODEX_*` or `CLAUDE_CODE_*` variable except `CODEX_HOME`
(`alice_daemon::gate::AGENT_MARKERS`). A shell with one of them set is gated like an agent and cannot lower a mark, even
in a terminal window. `--full` still gives whole answers there, and is logged as `full`. `ALICE_AUDIENCE_LEVEL` is not
a marker: a person may set it to see less. This is a guess, not proof: a process can unset variables.

To lower a mark yourself while working in an Alula, Claude Code or other agent pane (whose shell carries
`ALULA_PANE` or another marker), run the command in a plain terminal window, or clear the markers for that one
command: `env -u ALULA_PANE alice label project <slug> outside` (add `-u NAME` for each marker that shell sets;
`env | grep -E '^(ALULA|AGENTSPACE|CLAUDE|CODEX|ALICE_AUDIENCE|OPENRIG|GEMINI|CURSOR|AIDER|AI_AGENT)'` lists them).
Do this only for a command you type yourself.

Codex may export no `CODEX_*` variable at all in its shell (for example without its sandbox), so its marker is not
guaranteed. Under Alula a Codex pane still carries `ALULA_PANE`, and a launcher that sets the `ALICE_AUDIENCE_*`
variables marks it too.

**Declarations over HTTP.** The HTTP API cannot see a terminal. Its label request's `tty: true` (with the CLI's client
header) and the `X-Alice-Full: 1` header are declarations the `alice` CLI makes: any caller holding the daemon's token
can make them too. The token is the boundary there. MCP has neither: an MCP chat cannot lower a mark or ask for whole
answers.

### Which chat is reading

`outside` depends on the chat's project. Recall and context resolve it from their own request (the `project`
argument, `cwd`, the MCP client's root, a tenant's `X-Alice-Project` or `?project=`). Facts, history, reviews,
`update_memory` and `merge_memories` carry no project, so the chat declares its place:

* MCP: the same root / `cwd` / project hint recall uses (nothing to configure);
* the CLI: the directory the command runs in;
* the HTTP API: `X-Alice-Chat-Cwd` (a local daemon) or `X-Alice-Chat-Project` (a tenant), percent-encoded UTF-8.

A request that declares no place is from an unknown chat: an `outside` project's items are held there. The place is
resolved only when some project is marked.

## Held labels

In text answers a held item keeps its place, its number, its id and its kind:

```
[2] 01JEXAMPLE0000000000000002 · howto · demo-shop · 2026-01-05 · matched: vector+words · held: sensitive
label: <your label, else the title; no label line for a hidden-titles or `always` project>
category: person · query terms found: "ลูกค้า", "อีเมล" · full ~320 tokens
Open only if the task needs it: get_memory(["01JEXAMPLE0000000000000002"])
```

`query terms found` lists the words of the agent's own query found in the item (`none` when it matched by meaning
only). A held warning still shows as a warning. In context and the briefing a held memory is one line with its id, in
its old section and slot, no longer than the entry it replaces (the label is shortened with `…` to fit). Only an entry
shorter than a bare label line (`- [kind] · held: <reason> (<id>)`) gets a longer line; the SessionStart briefing's
cut at 10,000 characters moves by that many characters, so it keeps every line it kept without the gate. A held
`mempalace_search` row has an empty `room` (unless the call filtered by room) and `source_file`. In JSON answers the item keeps its old fields, its `title` (and `snippet`) is the label text,
its content fields are empty, and it gains

```json
"held": {"reason": "sensitive", "category": "person", "full_tokens": 320, "matched_terms": ["ลูกค้า"]}
```

A label of a project marked `outside --hide-titles` (below) has no `label:` line and an empty JSON `title`.

`reason` is `sensitive`, `titles` or `gate-error`; `category` is `person`, `project-outside`, `project-always`, `titles`
or `gate-error`. A held fact keeps its id, subject and predicate; its object is the label. History events of a held
memory keep their fields but not their texts.

### Hidden titles

A memory's title can itself be sensitive: a title such as "… K BIZ Credential Extraction …" in another project's
chat can be enough for a provider to flag the chat. `alice label project <slug> outside --hide-titles` holds the
project like `outside`, and its labels show **nothing of the item's own words but its id**:

* kept: id, kind, project slug, date, `matched`, `held: sensitive`, category (`project-outside`), `query terms
  found` (words of the reader's own query), `full ~N tokens` and the open line;
* gone: the title (no `label:` line in recall; JSON `title` and `snippet` empty; context and briefing lines
  `- [kind] · held: sensitive (<id>)`; a related line without the label; a held fact's other end `held:
  sensitive`; review subjects without titles), and the topics (a JSON memory's `topics`, a diary entry's `topic`
  is `general`, a held `mempalace_search` row's `room`). `mempalace_status` and `mempalace_list_rooms` leave the
  project's topics out of `rooms` for chats of other projects (and list no rooms at all when the marks cannot be
  read). A `mempalace_search` room filter never matches such a held row, so another chat cannot test topic
  guesses by trying room names.

It holds in every chat: a person-marked item of the project, or one read at level `titles`, also gets a bare label
in the project's own chat. A person's own label text (`alice label set <id> sensitive --label …`) replaces the
title, but the topics stay hidden whatever it says. Asking by id still gives the item whole.

**`always` labels are bare too.** Its labels show no title and no topics, in every chat (its own included), and its
topics are left out of `rooms` in every chat. So raising hidden titles to `always`, or merging a hidden-titles
project into an `always` one, never shows more. This departs from the design's §2.6 step 4 (a label with no text
showed the category and the topics): for a hidden-titles or `always` project there is no step 4, only the
person's own label or no label line.

The mark is stored as its own level value, `outside-hide-titles`, in `gate_labels.level` (no schema change).
Going from hidden titles back to `outside` (or `off`) is a lowering; `outside` → hidden titles, and hidden titles
→ `always`, are raises. A stored level this build does not know (one a newer build set) is an error wherever it is
read, never "no mark": the gate holds every item, and a mark change or a project merge that meets it is refused,
so a stricter mark is never overwritten or dropped unranked.

**Packing (§2.1).** The packer decides what fits using the items' original sizes, then swaps labels in. So ranking is
unchanged, held items still count as accessed, an item that showed before still shows with no less text, and a label
costs at most the block it replaces plus 80 tokens.

## Reader levels and the gate's mode

A reader may declare how much it may see. A declaration only tightens the gate; an unknown value is the normal gate.

| Level | `X-Alice-Level` / `ALICE_AUDIENCE_LEVEL` | Effect |
|---|---|---|
| full (default) | `full` | The normal gate. |
| titles | `titles` | Every item is a label; an unmarked one shows its title. Opening by id still gives it whole. |
| off | `off` | Reads are refused with a clear error; nothing is read. |

`ping` advertises the capabilities `read-gate` and `read-gate-levels:full,titles,off` (absent with `gate.mode = off`),
and `health` has `read_gate: {mode, levels}`, so a launcher can check before it relies on a level.

| `gate.mode` (`ALICE_GATE_MODE`) | Effect |
|---|---|
| `enforce` (default) | Marked items are held. |
| `shadow` | Decides and logs `held` rows, but returns everything whole. |
| `off` | No gate: answers as in A1 (marks are kept, and apply again when the mode returns). |

Loosening the mode (`enforce` → `shadow` → `off`) counts as weakening a protection, like the A1 keys. The CLI on a
terminal (or `--full`) gets marked items whole and is logged as `full` with category `requested:<category>`.

The read log gains outcome `held` (with the category) for every held item, in shadow mode too.

## Failing closed

Each item is decided on its own. An error or a panic deciding one item holds **that item** with a minimal label (no
title, reason `gate-error`); the rest of the answer is unaffected. When the marks cannot be read at all, every item of
the call gets a minimal label, and `alice doctor` reports FAIL on its `read gate` line.

## How a new read path is forced through the gate

**Enforced by the types.** Outside the `alice-daemon` crate nothing can make a `Released<T>`
(`crates/alice-daemon/src/gate/guard.rs`): its field is private, and `Guard::release`, `Guard::internal` and
`Released::map` are `pub(crate)`. Inside the crate one is made by a `Guard` (built per call from the reader's
`Audience`, the chat's project and the marks loaded for that call in one query) or by `released_by_daemon` for an answer
a daemon already released (stdio `alice mcp`, the CLI's `DaemonClient`). Every `Service::*_for` read takes `&Audience`
and returns `Released<…>`, and the helpers that send stored content (`mcp::reply`, `http::Gated`, the CLI's client
calls) take `Released<…>`.

**Not enforced by the types, caught by tests.** The ungated reads (`Service::recall`, `get`, `facts`, `context`, …)
stay public (tests and `alice bench` use them), and `mcp::json`/`text` and axum's `Json` take any value, so a new
responder could still call an ungated read and send what it got. Two tests catch that:

* `responders_call_only_gated_reads` scans the responders' code (`mcp.rs`, `http.rs`, the `impl Service` blocks of
  `compat.rs`, and the CLI's `cmd.rs`, `hook.rs`, `main.rs`) for calls to a `Service` read that has a gated `*_for`
  twin. Each allowed call is listed with why (a `mempalace_*` handler that gates what it read right after, or a write
  that answers ids only); any other fails the test.
* `MCP_TOOLS`, `MCP_RESOURCES`, `HTTP_ROUTES` and `CLI_COMMANDS` are checked against what is registered. The sweep tests
  (`crates/alice-daemon/tests/read_guard_a2.rs`, and `the_cli_without_a_terminal_holds_marked_items` in
  `crates/alice/tests/cli.rs`) call every registered tool, resource, route and CLI command with canary items marked by a
  person, by an `outside` project and by an `always` project. A canary may appear only in answers to requests by id; a
  registered path missing from the sweep fails the test.

## Known gaps

* **Team briefing text** from the team store is not gated by the person's own marks: team memories are shared by
  choice, and the team store has its own gate. Team recall results *are* gated in the personal daemon.
* `mempalace_diary_read` logs each diary entry it returns as a whole row (its id), not per field.
* **`matched_terms`** (`query terms found`) is computed on the item's stored text. It shows only words of the agent's
  own query, but it confirms that such a word is in the item. A3 (credential references) must compute it on the
  masked text, so a query that guesses a secret is never told it guessed right.
* **A label shows the title** of a person-marked or `outside` item. A memory saved without a title takes its first
  line as the title, so a one-line memory's label is its whole text. For a project whose titles or first lines are
  themselves sensitive, mark it `outside --hide-titles` (labels show neither title nor topics) or `always`, or
  give its memories titles.
* **`mempalace_status` / `mempalace_list_rooms`** count topics over all memories: a person-marked memory's topics
  are counted there (its labels show its title). Hidden-titles projects (from other chats) and `always` projects
  (from every chat) are left out.
* **A fact with no `source_memory_id`** belongs to no project and takes no mark, so it is never gated: a fact
  asserted from a hidden-titles project's chat without a source shows in every chat. Rules (A4) will cover facts.
* In the corpus comparator, rows a2/c2 pick "ordinary-only" answers by the ids of the **JSON** answer, but compare the
  **text** answer, which packs more results (JSON has a smaller byte budget). With marks, 3 of 105 text answers held
  a marked item past the JSON's cut and were counted as "ordinary-only answers that differ"; each was a correct label
  within the +80-token budget.

## Upgrading and going back (A2)

`gate_labels` is added like `gate_log`: without a schema version (`store/sql/additive_gate_labels.sql`), created if
missing on every open. The schema stays at v8, so older binaries (0d7fc3c, fe7ca19) open a database with marks read and
write, and ignore the table. An older binary does not gate: going back releases everything as A1 did.

Checked 2026-12-01 with real release builds: a store made by the A2 build with a person's mark and an `outside` project
was opened in turn by 0d7fc3c and fe7ca19. Each recalled (whole, no gate), wrote a memory and opened one by id;
`alice doctor` reported the database OK and `PRAGMA integrity_check` was `ok`. The A2 build then opened it again: both
marks were there, the marked items were labels again from another project's chat, whole from the `outside` project's
own chat, and the memories the old binaries wrote were found.

**Hidden titles and older builds.** `outside --hide-titles` is stored as the level `outside-hide-titles`, a
value only this build knows. An A2 build without it (3aff021) cannot read the marks, so its gate fails closed:
every item of every general read is a minimal `gate-error` label (no title, no topics, no body), in the project's
own chat too, and `alice doctor` reports FAIL on its `read gate` line until you go forward again or a person sets
the project back to `outside` or `off` with the new build. Builds before A2 (0d7fc3c, fe7ca19) have no gate and
release everything, as above. An older A2 build reads the unknown level as no mark when it changes a mark or
merges projects, so do not change marks or merge projects with it.

3aff021 also has no gating of topics outside the items themselves: its `mempalace_status` and
`mempalace_list_rooms` still list the hidden project's topics in `rooms`, and its `mempalace_diary_read` shows
an entry's real `topic` (the entry's text is held). On a rollback to it, those topics reach every chat; prefer
`ALICE_GATE_MODE` and staying on this build.

Checked 2026-12-01 with real release builds: a store made by this build with a project marked `outside
--hide-titles` was opened by 0d7fc3c (recalled whole, no gate; wrote a memory; doctor database OK) and by 3aff021
(recall, JSON recall and context from another chat and from the project's own chat: no title, topic or body; 3
items, all `held: gate-error`; it wrote a memory and opened one by id whole; `alice label list` showed the raw
level; doctor FAIL `read gate`, database OK). `PRAGMA integrity_check` was `ok` after each. This build then read
the mark back: bare labels from another chat, whole in the project's own chat, and both old builds' memories found.

To switch the gate off without going back, set `ALICE_GATE_MODE=off` in the daemon's environment (prefer it to
`config.toml`, which an older binary refuses when it holds a section it does not know). Marks stay in the table and
apply again when the mode returns to `enforce`.
