# Codex usage-limit alert

One urgent alert when Codex runs out of usage, one when it works again.
Plain code, no polling: Codex's own `PostModelRequest` hook starts it.

## Install

```sh
attention setup --codex --plan --root /path/to/root   # preview
attention setup --codex --root /path/to/root
```

This adds one entry to `hooks.json` in `CODEX_HOME` (else `~/.codex`),
keeps the others, and backs up the old file to `hooks.json.attention-bak`.
Pass the same `--root` as the server uses: a hook does not see the server's
arguments or environment. Leave it out only if the server uses the default.

Codex skips a new hook until it is trusted. Open `codex`, run `/hooks`,
review the entry and trust it. Do this again after any change to the
command. Codex sessions already running need a restart.

## What it does

- `status: failed` with Codex's text `You've hit your usage limit.` opens one
  urgent loop, which the next tick (60 s at most) sends to the main agent:
  `Codex is out of usage: 5-hour limit, resets 22:04; paused: project-a`.
  "Paused" lists the folders whose requests were refused so far.
- The error has no error code and does not name the limit. The name comes
  from the session's last rate-limit reading with the same reset time.
  Without one, a reset over 5 hours away is the weekly limit, and a nearer
  one is reported as "probably the 5-hour limit".
- More refusals only update that item. The outage is kept in `codex_outage`
  in `loops.json`, so closing the item does not re-arm the alert.
- It ends with the first completed request after the reset time. Before
  then, only a request to the refused model in a turn begun after the last
  refusal counts, because requests already running, and models with their
  own allowance, still complete. One line follows: `Codex is usable again`.
- If a wake is lost, the item stays open and `new_since_last_report` lists
  it, so the morning report carries it.

## Not covered

- `codex exec --ignore-user-config`, another `CODEX_HOME`, hooks turned off,
  and Codex in the cloud or on another machine: the hook does not run.
- A Codex too old to have `PostModelRequest`.
- One model's own limit (`usage limit for <model>`), workspace credits or
  spend caps, and API-key quota.
- If nobody calls Codex after the reset, there is no recovery line until
  somebody does.
- If a Codex release rewords the error, alerts stop until this is updated.

## Remove

Delete the `PostModelRequest` entry whose command runs `attention hook codex`
from `hooks.json`. Older builds of Attention ignore and drop `codex_outage`.
