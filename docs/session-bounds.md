# Session labels and bounds

A launcher that starts an agent (Alula starts Claude Code and Codex panes for its bots) can declare, for that one
session, how its memories are labelled and how far it may read and write. Alice applies the labels itself and enforces
the bounds itself: the model is not asked to follow them, and cannot change them through a tool's arguments.

Nothing declared changes nothing. Every person and agent that uses Alice without these variables or headers gets the
behaviour of before, in every tool, route and command.

## Declaring

| What | HTTP / MCP-over-HTTP header | Environment (stdio `alice mcp`, `alice hook`, the CLI, the tenant script) | Values |
|---|---|---|---|
| session | `X-Alice-Session` | `ALICE_SESSION` (else `ALICE_AUDIENCE_SESSION`) | a short name |
| topics | `X-Alice-Topics` | `ALICE_TOPICS` | up to 8 short names, comma-separated |
| read scope | `X-Alice-Read-Scope` | `ALICE_READ_SCOPE` | `project`, `project+global`, `all` |
| writes | `X-Alice-Write` | `ALICE_WRITE` | `private`, `none` |
| sharing | `X-Alice-Share` | `ALICE_SHARE` | `deny`, `allow` |

A short name is 1 to 64 characters from `A-Z a-z 0-9 . _ : # % + -`, and nothing the secret detector takes for a
credential (the same rule as the audience fields in [read-guard.md](read-guard.md)).

A declaration only ever tightens:

* **Absent** is the only loose value: reads of every project, writes anywhere, sharing allowed.
* **Present but empty, unknown or unreadable** is the strictest value of that bound (`project`, `none`, `deny`). There
  is no value that loosens a bound: `ALICE_WRITE=any` is `none`.
* **A header sent more than once** counts as the strictest of its values, whatever the order.
* **Topics** sent more than once are all applied. A topic that is not a short name, or more than 8 topics, is a
  fault: every write of the session is refused until its launcher fixes the declaration, because a label that
  silently does not apply is worse than a refused write. The refusal never repeats the value.

Before relying on the bounds, check that the daemon knows them: `GET /api/v1/ping` lists the capability
`session-scope`. An older daemon ignores the headers.

The variables are not settings: `alice config` and `alice doctor` leave them alone. A daemon that a bounded session's
program happens to start does not inherit them (the daemon is the person's, not the session's).

## Labels

* **Session.** Every memory and fact the session writes records the declared session as its author's session. Over MCP
  the author's `session` and `model` are never taken from the tool's arguments once a session, a label or a bound is
  declared.
* **Topics.** The declared topics are put on every memory the session writes, first. Topics are stored as slugs, so
  `alula:bot:coder` is stored (and filtered) as `alula-bot-coder`.
* **Forging.** A declared topic reserves its namespace, the part before its first `:`. A topic the agent sends in that
  namespace (`alula:bot:reviewer`, `alula-task-t-9`, `Alula Bot X`) is dropped on `remember`; on `update_memory` the
  reserved topics a memory already has stay as they are, whatever the agent sends, so a label can be neither added nor
  removed by the agent. Topics outside the namespace are the agent's as before. A bulk retag
  (`POST /api/v1/memories/bulk`) sent with the session's labels is refused when it names a topic in the namespace.

Labels alone (topics and a session, no bound) do not restrict anything.

## Bounds

A session is **bounded** when it declares a read scope other than `all`, any `X-Alice-Write`, or `X-Alice-Share:
deny`.

**The session's project** is the project of its own place: the working directory or project hint its request carries
(over MCP, the client's workspace root), else the place its audience declared (`X-Alice-Chat-Cwd`,
`X-Alice-Chat-Project`). It is never the project a tool argument names. With no place at all it is the general memory
(`global`). Over MCP a bounded session's `client_project` argument is ignored.

**Read scope** (`project`: the session's project only; `project+global`: that and the general memory, the project
`global`; `all`: no limit):

| Call | With bounded reads |
|---|---|
| `recall` | Only memories, raw chunks, related memories and team results of the projects in reach. Naming another project is refused, the same way whether it exists or not. |
| `context`, `memory://context`, the SessionStart briefing | The session's project. "Your preferences" (general memory) only with `project+global`; the count of open review items is left out; the team's briefing only with `project+global`. |
| `get_memory`, `memory://m/<id>` | An id outside the reach (or merged into a memory outside it) is answered as an id nothing has. Links name only memories in reach. A merged id is answered with where it leads (`redirects`: the id asked, the memory shown), not with the memories on the way. |
| `query_facts` | A fact belongs to its source memory's project; a fact with no source is general memory. |
| `remember` | Naming a project outside the reach is refused. A `supersedes` id outside the reach is left untouched, like an unknown id. An idempotency key that answers with a memory outside the reach is refused without the id. |
| `update_memory` | An id outside the reach is an unknown id, and so is a `superseded_by` outside it. Moving a memory between projects is refused, whatever the id. |
| `assert_fact` | The session works among the facts in its reach, as `query_facts` shows them. Its fact cites a memory in reach (`source_memory_id`; an id outside the reach and an id no memory has get the same answer); with `project`, a fact with no source is refused, since it would be general memory. `add` of a fact another project holds records the session's own. `supersede` and `end` close facts in reach and leave every other as it is (they are not counted in `ended`). |

Items outside the reach are removed, not shown as held labels: a bounded session cannot tell that they exist.

The reach of a fact write is applied in the write itself: against the predicate the vocabulary resolves to there
(whatever spelling was sent, and whatever the judge mapped it to), and against the facts as they are at that moment.
The vocabulary is not per project: a predicate or an entity a bounded session names is created for everyone, as
before, and a new predicate may be mapped to an existing one.

`GET /api/v1/health` answers a bounded request with which daemon this is and whether it serves (instance, version,
models, read-only), and with nothing counted over the store: the numbers of memories, chunks and projects, the
backlogs, and the capture, backup and settings state are left out (zero or absent).

**Writes.** `none`: `remember`, `update_memory` and `assert_fact` are refused, nothing is queued while the daemon is
away, and the session is not captured (below). `private`: writes go to the person's own store only.

**Sharing.** With `X-Alice-Share: deny` or `X-Alice-Write: private`, `remember` with `shared: true` is refused before
anything is sent to the team store, and so is every change to a `team:` memory. The refusal does not repeat the text.

**Everything else is refused to a bounded session**: stats, the project list, history, reviews, merges, undo, ingest,
import, labels, settings, the admin routes, every `mempalace_*` compatibility tool, and the manager's routes (the
memory list, bulk changes, export, the graph, entities, the lines between projects, the team's list, "share with the
team"). Over HTTP this is a default deny: `http::BOUNDED_ROUTES` lists the routes a bounded request may call, and a
route added later is refused until it is listed (`the_bounds_guard_covers_every_private_route` checks the list
against the router). In the service the same calls refuse by themselves (`refuse_bounded`), so MCP and the local
backend are covered too. A test
(`responders_write_only_through_the_bounded_calls`) fails when a responder writes through any door but
`remember_for`, `assert_fact_for` and `update_for`.

## Captured sessions and distillation

Most memories of an agent session are not written by a tool call: Alice captures the transcript and distils it later,
with no request of the session's at hand. So the daemon keeps what a session's launcher declared, per agent session
(`session_bounds`, by agent and the agent's own session id):

* `alice hook` puts the declaration in its notice (`declared`), so it survives the spool, and sends the same as
  headers. An upload (`POST /api/v1/capture/transcript`) declares by its headers. `POST /api/v1/capture/declare`
  (`{agent, session_id, declared}`) keeps a declaration without capturing anything.
* What is kept only tightens: a later declaration can add topics and make a bound stricter, never loosen one. A
  subagent's transcript is its session's.
* **Distilled memories carry the session's topics**, and a session bounded to its project (`project`) distils nothing
  into `global`: a preference of the user's stays in the session's project. Distilled memories are never shared.
* **A session that writes nothing is not captured and not distilled**: `alice hook` sends no notice and spools none (it
  tells the daemon, so the declaration is kept); the daemon answers `202 {"queued": false}` to a notice and takes
  nothing from an upload; and every later pass of that session, by any way (a hook that declares nothing because the
  session was resumed outside its launcher, an upload, a sweep, a backfill, `alice capture distill`), finds what was
  kept and is dropped. A session captured before the declaration arrived keeps its chunks and is not distilled.
  Labels that cannot be applied are kept as "writes nothing".
* The briefing is a read: a session that writes nothing still gets it, within its read scope.

### One session id: a condition on the launcher

The two kinds of memory get their author session (`author_session`) from two places:

| Memory | `author_session` is |
|---|---|
| saved by a tool call (`remember`, a fact, an update) | what the launcher declared: `ALICE_SESSION` / `X-Alice-Session` |
| distilled from the transcript | **the agent's own session id** (Claude Code's or Codex's), whatever was declared |

Distillation does not take the declared name, because the session's best set (its size, its evictions, its one
handoff) is read by the agent's session id, and a transcript is found by it.

So **a launcher that needs one id on both kinds must set `ALICE_SESSION` to the agent's own session id**: the id it
starts the agent with (`claude --session-id <id>`) or the one the agent reports. Alula does this. Then every memory
of the session, saved or distilled, has the same `author_session` and the same topics (test
`a_session_declared_by_the_agents_own_id_is_one_author_on_saved_and_distilled_memories`).

When the launcher declares another name, nothing is refused and nothing is lost, but the two kinds differ: saved
memories have the declared name, distilled ones the agent's id. The declared name is kept beside the agent's id
(`session_bounds.label`, empty when the two are the same), and the session's topics, which both kinds carry, are then
the way to find all of them.

**The tenant script** (`alice-capture.sh`, for machines that capture into a server tenant): its worker declares the
hook's session (`/capture/declare`) before it sends that session's transcript, does not send a session that writes
nothing, and asks for the briefing with the bounds. Uploads themselves carry no declaration, because a worker also
sends other sessions' transcripts.

## What the bounds are not

* **Not authentication.** Like the audience, the declaration comes from whoever launched the agent. A program that
  holds the daemon's token and calls the HTTP API without the headers is not bound, and an agent with an unrestricted
  shell can read `<ALICE_HOME>/token` and the database. The bounds bind the tools the session is given (MCP, the
  `alice` CLI and hook in its environment); the launcher's own permissions bound its shell.
* **Not a mark.** The read guard's marks ([read-guard.md](read-guard.md)) still apply inside the reach: an item in the
  session's project that is marked `sensitive` is still a held label.

## Known gaps

* A session that was never told to the daemon (the daemon was away for its whole life, and `ALICE_WRITE=none` spools
  nothing) has no kept declaration. Nothing captures it by itself, but `alice capture backfill` run later by the
  person would import its transcript (not distilled unless asked).
* Sessions captured through the tenant script are declared by the script's worker, a moment before their first
  upload; an upload that some other client sends for the same session id before that is captured as undeclared.
* A fact with no source memory counts as general memory, as in the read guard: a session with `project+global`
  reads and writes such facts, one with `project` does neither.
* Labels without a bound restrict nothing, so such a session can still merge, move, archive or forget memories, undo
  and resolve review items: changes that put no label on anything. A launcher that wants every change of a session
  held to `remember`, `update_memory` and `assert_fact` declares a bound (`ALICE_SHARE=deny` is enough).

## Upgrading and going back

`session_bounds` is added like `gate_log` and `gate_labels`: without a schema version
(`store/sql/additive_session_bounds.sql`), created if missing on every open. The schema stays at v8, so an older binary
opens the database read and write and ignores the table. An older binary knows no bounds: going back releases
everything, and sessions it captures are neither labelled nor held back. A value in the table that a build does not
know is read as the strictest.
