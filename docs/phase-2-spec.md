# Attention, Phase 2 spec

Phase 1 ([phase-1-spec.md](phase-1-spec.md)) built the open-loops ledger,
the Claude Code and Orca sensors, plain-code timers and escalation. Phase 2
makes Attention general (no names in code), adds goals and tasks with a
computed priority, a report cursor, a digest wake, batched escalation and an
OAuth door. Attention still runs no LLM: every rule below is plain code.

Nothing personal lives in this repository. Who the user is, which agent
speaks for them and how agents are woken is runtime configuration in
`<root>/config.json`, which is never committed.

## 1. Role config

`<root>/config.json` (root: `--root`, else `ATTENTION_ROOT`, else
`~/.attention`). Every key is optional; a missing file is all defaults.
Unknown keys are an error, so a typo is caught. The Phase 1 environment
variables (`ATTENTION_QUIET`, `ATTENTION_PERMISSION_MIN`, ...) still apply
and override the file.

```json
{
  "user": "user",
  "main_agent": "",
  "main_agent_session": null,
  "owner_agents": [],
  "memory_source": "",
  "wake_channel": [],
  "quiet_hours": "23:00-08:00",
  "ask_prefixes": [],
  "thresholds": {
    "permission_min": 15, "idle_min": 120, "orca_min": 240,
    "orca_wait_min": 1440, "owner_grace_min": 60, "batch_min": 30,
    "reversible_stale_min": 1440
  },
  "digest": { "triggers": [], "min_interval_min": 60 },
  "oauth": { "resource": null, "redirect_prefixes": [
    "https://chatgpt.com/connector_platform_oauth_redirect",
    "https://chatgpt.com/connector/oauth/" ] }
}
```

| Key | Role |
|---|---|
| `user` | The name the human goes by in `owner`. Sensors open loops owned by it; escalations about it go to `main_agent`. |
| `main_agent` | The agent that speaks to the user (voice) and digests new material. All user-stage escalations and digest wakes go here. Empty: they are planned and reported but not sent. |
| `main_agent_session` | Optional session id/number passed with every wake to `main_agent`. |
| `owner_agents` | Agents that may get a stage-1 nudge as a loop's owner. Empty: any owner that is not `user` and not `orca:<bot>` counts (Phase 1 behaviour). An owner outside the list skips stage 1. |
| `memory_source` | Free text named in the digest wake: where the main agent reads new material (a path, a tool, a URL). |
| `wake_channel` | Command argv; Attention runs `<argv...> '{"to":..,"session":..,"text":..}'`, 30 s timeout. Empty: nothing is sent (reported only). Example: a messaging CLI's `call send`. |
| `quiet_hours` | `HH:MM-HH:MM` local, or `off`. Non-urgent user-stage escalations wait for it to end. |
| `ask_prefixes` | Line prefixes that mark "the agent is asking the user" in a Claude transcript (Phase 1 hard-coded one). A last line ending in `?` always counts. |
| `thresholds` | Minutes; see section 4. |
| `digest` | Section 3. |
| `oauth` | Section 5. |

Upgrading a Phase 1 ledger: defaults carry no names, so an existing ledger
needs a `config.json` whose `user` is the owner name its sensor loops
already carry (and `main_agent`, `wake_channel`, `ask_prefixes`). Until then
`tick`, `serve` (at start and every tick) and `attention config` print a
warning when `config.json` is missing beside a non-empty ledger, and when
open sensor loops (rules `permission_prompt`, `idle_prompt`,
`orca_needs_you`, which are always made for the user) are owned by a name
other than `user`, naming that owner.

## 2. Two-level ledger: goals and tasks

New kind `task`. Kinds are now `goal`, `task`, `commitment`,
`decision-needed`, `waiting-on`.

New fields on every item (old records load with the defaults shown):

| Field | Meaning | Default for old records |
|---|---|---|
| `created_at` | When the item was first made; never reset (Phase 1 `created` is the escalation episode and is reset by sensors) | its `created` |
| `origin` | `stated_by_user`, `inferred_by_agent`, or `sensor` | `inferred_by_agent` |
| `goal_id` | The goal a non-goal item serves; must name an open `goal` | none |
| `risk` | Money, legal or safety is at stake | false |
| `urgent` | Escalate now: no threshold, no batching, no quiet hours | false |
| `progress_metric` | Goals only: what measures progress ("chapters drafted") | empty |
| `progress` | Goals only: the latest reading ("3 of 12") | empty |
| `progress_at` | When `progress` last changed | none |
| `reversible_default` | What will be assumed if nobody answers, for a reversible item | none |
| `struck` | The user struck it out with `remove_loop` | false |

`add_loop` defaults `origin` to `inferred_by_agent`: an agent writing an item
the user did not say is the common case, and those are the ones the user may
strike. Sensors write `sensor`.

### Computed priority (plain code)

`priority(item, now)` returns a score and the reasons, shown on every list.
Goals are not scored (they are the frame, not the queue).

| Factor | Points |
|---|---|
| `due` past | +100 |
| `due` within 24 h | +60 |
| `due` within 72 h | +30 |
| `due` within 7 d | +10 |
| `urgent` | +80 |
| `risk` | +50 |
| linked to an open goal (`goal_id`) | +20 |
| wait age (since `created_at`) | +2 per full day, at most +40 |

Lists sort by score, highest first, then by `created_at`.

### MCP tools

| Tool | Does |
|---|---|
| `add_loop` | as Phase 1, plus every field above |
| `update_loop` | as Phase 1, plus every field above; setting `progress` stamps `progress_at` |
| `close_loop` | unchanged: `evidence` required |
| `remove_loop` | strike out: `id` or `ids` (several in one call), optional `reason`. Closes each with evidence `struck out by the user[: reason]` and `struck: true`. All or nothing: an unknown or closed id strikes none. Meant for wrong inferred items; works on any open item. |
| `list_due` | as Phase 1, sorted by priority, each item with `priority` and `priority_reasons` |
| `list_goals` | open goals, each with its progress and its open linked items (sorted by priority) |
| `new_since_last_report` | open items with `created_at` after the cursor, sorted by priority; the number of items closed since; and `as_of`, the time of this answer |
| `mark_reported` | moves the cursor to `as_of` (from `new_since_last_report`; default now). Passing `as_of` keeps an item made between the two calls for the next report. |

The cursor lives in `loops.json` as `reported_at`. The morning report is
the main agent's job: it calls `new_since_last_report`, briefs the user,
then `mark_reported`. Urgent items do not wait for it (section 4).

Validation: `goal_id` must name an open goal and cannot be set on a goal;
`progress_metric` and `progress` only on goals; `reversible_default` is
refused on a `risk` item and when the text mentions money, deleting or
sending (`pay`, `buy`, `sell`, `transfer`, `money`, `delete`, `remove`,
`send`, `email`, `post`, `publish`); a goal with open linked items cannot be
closed (`close_loop`) or struck (`remove_loop`): the error lists the open
item ids, which must be closed, struck or relinked (`goal_id: null`) first,
or struck in the same `remove_loop` call. Such a goal cannot change kind
either.

## 3. Digest wake

Attention never reads memory itself. It notices that there is new material
and wakes the main agent, which reads `memory_source` and writes what it
finds with `add_loop` (`origin: inferred_by_agent`), silently.

`digest.triggers` is a list; each has a `name` and one of:

| Trigger | New material when |
|---|---|
| `{"name": "dream", "file": "<path>"}` | the file's modified time is newer than last seen (a nightly marker) |
| `{"name": "logs", "dir": "<path>"}` | the newest modified time of any file under the folder (recursive, at most 20 000 entries) is newer than last seen |
| `{"name": "x", "command": ["argv", ...]}` | the command exits 0 with non-empty output that differs from last time (30 s timeout) |

Each tick reads every trigger (outside the ledger lock). On the first
reading of a trigger the value is only recorded: installing Attention does
not wake anyone. When one or more triggers show new material, one wake goes
to `main_agent`, at most once per `digest.min_interval_min` (default 60).
The new readings are recorded only after the send succeeds, so a failed send
retries; the send is leased like an escalation so two ticks cannot both
send. Digest wakes ignore quiet hours: they talk to an agent, not the user.

Wake text:

```
Attention digest: new material (<trigger names>).
Read <memory_source> and record new goals and tasks with add_loop
(origin inferred_by_agent, source naming where you read it). Update goal
progress with update_loop. Do this silently: do not message the user.
```

## 4. Escalation: urgent now, the rest batched

Stages are as in Phase 1 with names replaced by roles: stage 1 goes to an
agent owner (if it is in `owner_agents`, or that list is empty), stage 2 to
`main_agent`. `user` replaces the hard-coded owner name.

- **Urgent** (`urgent: true`): due at once, whatever the rule; stage 2 is
  sent the same tick, ignoring `batch_min` and quiet hours, one message
  listing every urgent item due.
- **Batched** (everything else): all user-stage items due in a tick go in
  one message, at most once per `batch_min` (default 30 min; the last batch
  time is in `loops.json`). This fixes the Phase 1 first tick, which sent
  one message per item. Quiet hours hold the batch.
- **Owner nudges**: grouped by (agent, session), one message each.
- **Reversible default**: an item with `reversible_default` that has been
  open `reversible_stale_min` (default 24 h) since `created_at` is due, and
  its line in the batch reads `If no answer: <default> (reversible;
  Attention does not act on it)`. Attention never acts on anything.

Each line in a batch: `- [<id>] <title> (priority <n>; waiting <age>;
owner <owner>)`, then `goal`, `done when` and the reversible default when
set. Dedupe, leases, retry and the per-episode record are unchanged: every
item in a message is recorded as sent when the message is.

## 5. OAuth door

So a main agent that can only sign in with OAuth (a ChatGPT custom
connector, for one) can call the tools directly. The shape follows a
sibling project's door; no code, secret or token is shared with it.

Enabled when `oauth.resource` is set to the public HTTPS address of
`/oauth/mcp` on `attention serve` (e.g. behind a tunnel). Routes on the
same server:

| Route | Does |
|---|---|
| `GET /.well-known/oauth-protected-resource[/oauth/mcp]` | RFC 9728 metadata |
| `GET /.well-known/oauth-authorization-server` | RFC 8414 metadata: S256 only, `none` client auth, `iss` in the response |
| `POST /oauth/register` | RFC 7591 dynamic registration. Only redirects matching `oauth.redirect_prefixes` (exact, or a prefix ending in `/` plus one path segment). Nothing is stored: the client id encodes its redirects. |
| `GET /oauth/authorize` | checks the request, shows a login page asking for the one-time code |
| `POST /oauth/authorize` | spends the code, redirects with an authorization code (5 min) |
| `POST /oauth/token` | `authorization_code` (PKCE S256, client and redirect must match; the code is spent on any try) or `refresh_token` (rotates; the old pair dies) |
| `POST /oauth/mcp` | the MCP tools, bearer access token (1 h) required; origin must be the issuer or a redirect origin |

`attention pair` prints a one-time login code (`AT-XXXXX-XXXXX-XXXXX`,
75 bits, 60 min) that only someone at the machine can make. `attention
oauth status` and `attention oauth revoke` (every grant ends). State is
`<root>/oauth.json`, holding only SHA-256 hashes of codes and tokens,
written under its own lock file. At most 8 grants are kept. Refresh tokens
last 60 days.

The bearer-token door at `/mcp` (`ATTENTION_TOKEN`) is unchanged.
Client ID Metadata Documents are not supported (that needs an outbound
HTTPS client); a client that cannot fall back to dynamic registration
cannot sign in.

## 6. Commands

```
attention setup [--plan]           Claude Code hooks (unchanged)
attention hook notification|stop   Claude Code hook (unchanged)
attention tick [--dry-run]         sensors, digest, timers, escalation
attention mcp                      MCP over stdio
attention serve [--bind ADDR]      /mcp (token), the OAuth door if configured, tick every 60 s
attention call <tool> '<json>'     one MCP tool from a shell
attention pair                     one-time login code for the OAuth door
attention oauth status|revoke
attention config                   print the effective config
```

## 7. Not in Phase 2

Client ID Metadata Documents, auto-acting on anything, an LLM anywhere in
Attention, and per-goal progress history (only the latest reading is kept).
