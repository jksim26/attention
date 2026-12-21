# Attention, Phase 1 spec

Goal (2026-12-21): the user's main agent reminds them when a task on their
machine, whether an Orca bot item or a Claude Code session, went stale or
needs their decision.

Attention is one Rust binary, separate from the memory store. A messaging
tool (lucid-dream in the first deployment) stays the memory and the message
carrier; Attention only keeps a ledger of open loops, watches for stale ones
in plain code, and hands each escalation to that tool's `send`. No LLM runs
anywhere in Attention.

Phase 2 ([phase-2-spec.md](phase-2-spec.md)) replaced every name below
(the user's owner name, the main agent, the send command, the reply marker)
with runtime config roles; this file keeps the Phase 1 design.

## 1. Open-loops ledger

One JSON file, `<root>/loops.json` (root: `--root`, else `ATTENTION_ROOT`,
else `~/.attention`). Every write takes `<root>/loops.lock` (create-new file,
stale after 30 s), writes a temp file and renames it over `loops.json`
(Rust's rename replaces an existing file on Windows too, via
`MOVEFILE_REPLACE_EXISTING`; a brief sharing refusal is retried for up to
1 s), so the hooks, the sensor and the MCP server can all write without a
daemon in between. The lock is only ever held for in-memory work: no child
process (`orca`, `lucid-dream`) runs while it is held, so a held lock never
gets old enough to be taken as stale.

| Field | Meaning |
|---|---|
| `id` | `att-<n>`, never reused |
| `kind` | `commitment`, `decision-needed`, `waiting-on`, `goal` |
| `title` | one line |
| `owner` | the user, an agent (`builder`), an agent session (`builder#5`), or `orca:<bot>` |
| `source` | where it came from: `claude:<session id>`, `orca:<bot>#<n>`, a URL, free text |
| `created` | RFC 3339 UTC |
| `due` | optional deadline |
| `expected_state` | what "done" looks like |
| `last_activity` | last time a sensor or a tool touched it |
| `status` | `open`, `claimed`, `closed` |
| `close_evidence` | required to close: why it is done (PR URL, "turn ended", ...) |
| `check_back_at` | optional: look again at this time |

Internal fields, kept in the same record: `rule` (which timer applies),
`key` (the sensor's dedupe key, e.g. `claude:perm:<session>`), `transcript`
(Claude transcript path), `escalations` (what was sent, when, to whom).

### MCP tools (Beads' ready / claim / close-with-reason shape)

| Tool | Does |
|---|---|
| `add_loop` | create a loop; `kind`, `title`, `owner` required |
| `update_loop` | change fields by `id`; `claim: true` sets `status: claimed` and `owner` to the caller-given owner (Beads `claim`) |
| `close_loop` | `id` and `evidence` required; refuses an empty `evidence` |
| `list_due` | open or claimed loops whose timer has fired (Beads `ready`); `all: true` lists every open loop |

`due` and `check_back_at` accept RFC 3339 or a relative `+30m`, `+2h`, `+1d`.

### Server and the main agent

- `attention mcp`: MCP over stdio, for local agents.
- `attention serve --bind 127.0.0.1:7890`: MCP over HTTP at `/mcp`
  (JSON-RPC, one response per request), bearer token from `ATTENTION_TOKEN`;
  it also runs `tick` every 60 s. Loopback only in Phase 1.
- Reaching a main agent that signs in only with OAuth comes in Phase 2,
  following the shape of the messaging tool's own OAuth door (one-time code,
  PKCE S256, opaque access token, rotating refresh token, only hashes
  stored) with its own state under the Attention root. No secret is shared
  or copied between the two. Until then the main agent does not need to call
  Attention: Attention pushes to it through the messaging tool.

## 2. Sensors

### 2a. Claude Code hooks

`attention setup` adds three entries to `~/.claude/settings.json`, keeping
every existing hook and key order; running it twice changes nothing
(`--plan` prints the result without writing):

| Event | Matcher | Command |
|---|---|---|
| `Notification` | `permission_prompt` | `attention hook notification` |
| `Notification` | `idle_prompt` | `attention hook notification` |
| `Stop` | (none) | `attention hook stop` |

The hook reads Claude Code's JSON on stdin (`session_id`, `cwd`,
`transcript_path`, `notification_type`, `message`), always exits 0 and
prints nothing.

- `permission_prompt`: open or refresh `claude:perm:<session>`, kind
  `waiting-on`, owner the user, rule `permission_prompt`.
- `idle_prompt`: Claude Code sends this about 60 s after every finished turn,
  so it is filtered. It counts only when the last assistant message in the
  transcript asks the user something: it has a line with the user's reply
  marker (Phase 2: `ask_prefixes`) or its last line ends in `?`. Then open or refresh
  `claude:idle:<session>`, kind `decision-needed`, rule `idle_prompt`.
  Anything else is ignored.
- `Stop`: close the session's `perm` loop (evidence "turn ended"), then
  re-read the transcript tail. If the turn's last message still asks the user,
  open or refresh the `idle` loop (a different question restarts the
  episode); if not, close it (evidence "turn ended with nothing for the user").

Title: `<project> #<n>: <what it waits for>`. Project is the last folder of
`cwd`. `#<n>` is the lucid-dream session number, read (read-only) from
`<LUCID_ROOT>/.lucid/presence/claude/id-<session id>.json`; without it the
first 8 characters of the session id are used. "What it waits for" is the
notification `message` for permission prompts and the marked line (or the
last question) for idle ones.

A session can move on without a hook firing (permission granted, long turn).
So at each tick, a `perm` or `idle` loop whose transcript file changed after
the loop's `last_activity` is closed with evidence "session moved on".

### 2b. Orca bot items

Plain code, each tick:

1. `orca bot list --json` -> `result.bots[].name`. No `result.bots` array
   is an error for the whole tick (nothing is closed). Paused bots are not
   queried, and their open loops are closed with evidence "Orca bot paused"
   (a fresh loop opens if the bot is unpaused and the item is still open).
2. For each bot: `orca bot item list --bot "<name>" --status needs-you,waiting --limit 100 --json`
   (`--everyone` only returns the caller's own items, so bots are walked one by one).
3. Each item becomes loop `orca:<bot>#<number>`:
   - `needs_you`: kind `decision-needed`, owner the user, rule `orca_needs_you`,
     title `<bot> #<n>: <question.gist or question.text or title>`.
   - `waiting`: kind `waiting-on`, owner `orca:<bot>`. `wait.at` is when
     the wait started (it equals `lastActivityAt` in practice, checked
     2026-12-21), so it becomes the loop's `created` (waiting since). The
     wake time is `links[].wakesAt` on an `automation` link with `active`
     not false (earliest one if several): with a wake, `check_back_at` =
     `wakesAt` + 1 h (`ATTENTION_OWNER_GRACE_MIN`), i.e. the bot had its own
     chance to check first; with no wake, rule `orca_waiting` applies.
   - `last_activity` = `lastActivityAt` (else `updatedAt`); `created` = that
     time on first sight (for `waiting`, `wait.at` when given), and is reset when the status or question changes
     (a new episode). Timestamps are epoch milliseconds in practice; RFC 3339 is
     also accepted.
   - `snoozedUntil` in the future: the loop is not escalated before then.
4. An Orca loop no longer in the result is closed with evidence "Orca item
   left needs-you/waiting". A bot whose item query fails, or whose answer
   has no `result.items` array, keeps its loops open that tick; items with
   no `number` or another status are skipped.

## 3. Timer engine (plain code)

`attention tick` (and every 60 s inside `serve`) evaluates every open loop.
A loop is **due** when:

| Rule | Due when open longer than | Default | Env |
|---|---|---|---|
| `permission_prompt` | since `created` | 15 min | `ATTENTION_PERMISSION_MIN` |
| `idle_prompt` | since `created` | 2 h | `ATTENTION_IDLE_MIN` |
| `orca_needs_you` | since `last_activity` | 4 h | `ATTENTION_ORCA_MIN` |
| `orca_waiting` (no wake) | since `last_activity` | 24 h | `ATTENTION_ORCA_WAIT_MIN` |
| any loop | `due` or `check_back_at` is past | | |

A snoozed Orca loop is never due before `snoozedUntil`.

## 4. Escalation

- Stage 1, owner: a due loop whose owner is an agent (not the user, not
  `orca:`) gets one silent message to that agent via
  `lucid-dream call send '{"to":"<agent>","session":"<n>","text":...}'`.
- Stage 2, main agent: a loop owned by the user when it is due, or an agent-owned loop
  still open 1 h (`ATTENTION_OWNER_GRACE_MIN`) after stage 1, gets one
  message to the main agent (`message.new` is the event it answers).
  Orca-owned `waiting` loops skip stage 1: lucid-dream cannot reach an Orca
  bot.
- On the first tick, any Orca item already past its threshold escalates at
  once (one message each).
- Dedupe: each send is recorded on the loop as `(stage, episode)`, where the
  episode is the loop's `created`/refresh time. The same stage is never sent
  twice in one episode, so one stale item is one message.
- Quiet hours: default 23:00 to 08:00 local (`ATTENTION_QUIET=23:00-08:00`,
  `off` to disable). Stage 2 waits until quiet hours end; stage 1 is silent
  to the user and still goes out.
- Sending in three steps: under the lock, plan the sends and claim each
  with a `sending_since` lease (another tick skips a loop leased in the last
  5 min); release the lock and run each send with a 30 s timeout (killed
  after); take the lock again to clear the lease and record the result. A
  failed send is not recorded, so the next tick retries; a crash mid-send
  leaves a lease that expires after 5 min (lucid-dream `send` drops the
  same text to the same recipient within 10 min, so a retry is not a
  second message).
- The send command is `ATTENTION_LUCID` (default `lucid-dream`) plus
  `call send <json>`; it inherits `LUCID_URL` and `LUCID_TOKEN`, so messages
  arrive through the running server and wake the main agent.

Message to the main agent, one loop per message (Phase 2 batches them) (an owner message adds "Finish it
and close_loop with evidence, or update_loop with a new check_back_at"):

```
Attention: <title>
Waiting since <created, local time> (<age>). Owner: <owner>. Source: <source>.
Done when: <expected_state>
Loop <id>. Close it with close_loop when handled.
```

## 5. Commands

```
attention setup [--plan]           install the Claude Code hooks (idempotent)
attention hook notification|stop   Claude Code hook (stdin JSON)
attention tick [--dry-run]         one pass: sensors, timers, escalation;
                                   --dry-run plans in memory, prints, writes nothing
attention mcp                      MCP over stdio
attention serve [--bind ADDR]      MCP over HTTP + tick every 60 s
attention call <tool> '<json>'     one MCP tool from a shell
```

## 6. Out of Phase 1

OAuth door for the main agent, a session-number lookup that does not depend on
lucid-dream's presence file layout, a UserPromptSubmit or PostToolUse hook
for faster "the user answered" detection, Orca result pagination beyond 100 items
per bot, and installing `serve` as a Windows scheduled task.
