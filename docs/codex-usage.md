# Codex usage-limit alert

One urgent alert when Codex runs out of usage, one when it works again.
Attention reads Codex's own session logs. It installs nothing in Codex, so it
cannot slow Codex down, and a busy or stopped Attention loses nothing.

## Turn it on

Name the Codex home (`CODEX_HOME`, else `~/.codex`) in `<root>/config.json`,
as an absolute path:

```json
{ "codex_homes": ["/home/me/.codex"] }
```

It takes effect on the next tick. What was logged before then is ignored.

## What it reads

Codex appends every session to `<home>/sessions/**/rollout-*.jsonl`. Each tick
(60 s) reads only the lines added since the last one, and uses only these:

| Line | Used for |
|---|---|
| `session_meta` | provider, and the account that created the session (kept as a hash) |
| `task_started`, `turn_context` | when a turn began, its model and folder |
| `token_usage_record` + `token_count` | a completed request and its own reading of the 5-hour and weekly windows |
| `task_complete` with `usage_limit_exceeded` | a refusal, and its reset time |

How far each log was read is saved in `loops.json` in the same write as the
result, so a crash neither skips nor doubles an event.

## How it decides

- **Out of usage**: a turn fails with `usage_limit_exceeded` and Codex's text
  `You've hit your usage limit.` The alert reads
  `Codex is out of usage: 5-hour limit, resets 22:04; paused: project-a`.
  "Paused" lists the folders whose requests were refused so far. The limit is
  the window with that reset time. If no reading has it, a reset over 5 hours
  away is the weekly limit, and a nearer one "probably the 5-hour limit".
- **One alert per outage**: more refusals only update that item, and closing
  it does not re-arm the alert. A refusal after the reset time, with a later
  reset, is a new outage: the limit was used up again somewhere else.
- **Usable again**: a completed request on the same quota, and either its turn
  began after the last refusal on the refused model, or its own reading shows
  new windows with room, all past the refused reset time. A request that was
  already running at the refusal is neither. The clock alone proves nothing.
- **Same quota**: the reading shares a window's reset time with the refused
  quota. The account that created the session counts only during the session's
  first turn, because Codex does not update it when a session is resumed under
  another login. Without either, nothing changes.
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
- If nobody uses Codex here after the reset, there is no recovery line until
  somebody does. After a weekly reset, a session that was already open cannot
  prove its quota; the next new session does.
- The log is Codex's internal format. This was checked with 0.167.0-alpha,
  0.171.0 and 0.179.0. If a release changes it, alerts stop until this is
  updated.
- Events older than 24 hours when Attention next runs are ignored.

## Turn it off

Remove `codex_homes`. Older builds of Attention reject that key, so remove it
before going back to one; they ignore and drop `codex_usage` in `loops.json`.
