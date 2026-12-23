# Codex usage-limit alert

One urgent alert when Codex runs out of usage, one when it works again.
Attention reads Codex's own session logs. It installs nothing in Codex, so it
cannot slow Codex down. If Attention is stopped, it catches up on the last 24
hours when it runs again.

## Turn it on

Name the Codex home (`CODEX_HOME`, else `~/.codex`) in `<root>/config.json`,
as an absolute path:

```json
{ "codex_homes": ["/home/me/.codex"] }
```

It takes effect on the next tick. What was logged before then is ignored.

## What it reads

Codex appends every session to `<home>/sessions/**/rollout-*.jsonl`, and moves
the file to `<home>/archived_sessions` when the session is archived. Attention
follows a log by its file name, so a move neither loses nor repeats anything.
Each tick (60 s) reads only the lines added since the last one, and uses only
these:

| Line | Used for |
|---|---|
| `session_meta` | provider, creation time, and the account that created the session (kept as a hash) |
| `task_started`, `turn_context` | when a turn began, and its model |
| `token_usage_record`, `token_count` | that a response came, and the latest reading of the 5-hour and weekly windows |
| `task_complete` | how the turn ended: well, or refused with `usage_limit_exceeded` and a reset time |

How far each log was read is saved in `loops.json` in the same write as the
result, so a crash neither skips nor doubles an event.

## How it decides

A false recovery or a second alert is worse than a late or missing recovery, so
whatever is not proven changes nothing.

- **Out of usage**: a turn ends with `usage_limit_exceeded` and Codex's text
  `You've hit your usage limit.` The alert reads
  `Codex is out of usage: 5-hour limit, resets 22:04`. The limit is the window
  with that reset time. If no reading has it, a reset over 5 hours away is the
  weekly limit, and a nearer one "probably the 5-hour limit".
- **One alert per outage**: more refusals only update that item, and closing
  it does not re-arm the alert.
- **The next outage**: a new alert needs a recovery, or a reading with room in
  every window after the old reset, followed by a refusal from one of those
  windows. The second covers a session that simply stays open. A weekly limit
  that was already used up behind a 5-hour one is still the same outage.
- **Usable again**: the first turn of a new session on the refused account
  ends well, began after the last refusal, and used the refused model or read
  room in the account's own windows. A response that was cut short does not
  count, nor does a turn that was already running at the refusal or the clock
  alone. A success is held for 5 seconds, in case a refusal is still being
  written to another log.
- **Which account**: Codex logs the account that created a session and does not
  update it when the session is resumed under another login. So only the first
  turn, begun within a minute of the session's creation, proves the account.
  Matching reset times prove nothing. A refusal in a later turn still raises
  the alert, but gets a recovery line only if a first turn on a known account is
  refused too. Otherwise it is dropped quietly after its reset time.
- **Privacy**: an alert holds only the limit and times. Folder names, prompts,
  account ids and Codex's error text stay out of it.
- **Delivery**: each change is its own item (`att-12`) and stays open until the
  main agent has been sent it, even if Codex has changed again since. An unsent
  item also shows in `new_since_last_report`. A send that failed or was never
  confirmed is repeated with the same id and marked, so the main agent can skip
  it if it did arrive.

## Not covered

- Sessions without a local log: `codex exec --ephemeral`, Codex in the cloud,
  other machines, and homes not in `codex_homes`.
- Sessions that are not signed in with ChatGPT, and custom model providers.
- One model's own limit (`usage limit for <model>`), workspace credits or
  spend caps, and API-key quota.
- If nobody starts a new session here after the reset, there is no recovery
  line until somebody does. Turns in sessions that were already open do not
  count, but the next outage in them is still told.
- The log is Codex's internal format. This was checked with 0.167.0-alpha,
  0.171.0 and 0.179.0. If a release changes it, alerts stop until this is
  updated.
- Events older than 24 hours when Attention next runs are ignored.

## Turn it off

Remove `codex_homes`. Older builds of Attention reject that key, so remove it
before going back to one; they ignore and drop `codex_usage` in `loops.json`.
