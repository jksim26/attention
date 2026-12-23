# Codex usage-limit alert

One urgent alert when Codex runs out of usage, one when it works again.
Plain code, no polling of Codex: its own `PreModelRequest` and
`PostModelRequest` hooks start it.

## Install

```sh
attention setup --codex --plan --root /path/to/root   # preview
attention setup --codex --root /path/to/root
```

This adds one entry per hook to `hooks.json` in `CODEX_HOME` (else
`~/.codex`) and keeps the others. The old file goes to
`hooks.json.attention-bak`, or `.attention-bak.1` and so on if that exists. A
file with an unexpected layout is refused and left alone. Pass the same
`--root` as the server uses: a hook does not see the server's arguments or
environment. Leave it out only if the server uses the default. On Windows, a
path with two `%` signs is refused, because `cmd.exe` cannot take it literally.

Codex skips new hooks until they are trusted. Open `codex`, run `/hooks`,
review both entries and trust them. Do this again after any change to the
command. Codex sessions already running need a restart.

## What it does

**The hooks** only drop a small file under `<root>/codex`. They take no lock,
so a busy ledger neither delays Codex nor loses an event. Completed requests
are recorded only while an outage may be open. The `PreModelRequest` hook runs
in the background. Codex waits for the `PostModelRequest` hook, because it
stops background hooks when it exits, and `codex exec` exits right after a
refusal. The hook itself takes about 20 ms, but Codex on Windows was measured
to need about 0.5 s to start any hook, so expect that much per model request.

**The tick** (every 60 s) reads those files:

- `status: failed` with Codex's text `You've hit your usage limit.` opens one
  urgent loop and sends it to the main agent:
  `Codex is out of usage: 5-hour limit, resets 22:04; paused: project-a`.
  "Paused" lists the folders whose requests were refused so far.
- The session transcript must name Codex's built-in `openai` provider, since
  another provider can send the same error about its own quota.
- The error does not name the limit. The name comes from the session's last
  rate-limit reading with the same reset time. Without one, a reset over 5
  hours away is the weekly limit, and a nearer one is reported as "probably
  the 5-hour limit".
- More refusals only update that item. The outage is kept under `codex` in
  `loops.json`, so closing the item does not re-arm the alert.
- The outage ends with a completed request that **began** at least 5 s after
  the last refusal ended (the start may be recorded that late), in the same Codex home, on the refused model. Another model
  counts only if its session then shows room in the account's own limit. The
  reset time alone proves nothing. One line follows: `Codex is usable again`.
- Events are ordered by their own times, so late, repeated and overlapping
  ones neither reopen nor end an outage.
- Two accounts in one home are kept apart when Codex names both. It leaves the
  account out of some sessions; those share the home's outage.

**Delivery.** Each change is its own item with its own id (`att-12`), and it
stays open until the main agent has been sent it, even if Codex has recovered
or run out again since. An unsent item also shows in `new_since_last_report`,
so the morning report carries it. A send that failed or was never confirmed is
repeated with the same id and marked, so the main agent can skip it if it did
arrive.

## Not covered

- `codex exec --ignore-user-config`, another `CODEX_HOME`, hooks turned off,
  and Codex in the cloud or on another machine: the hook does not run.
- Sessions without a transcript (`codex exec --ephemeral`) and custom model
  providers.
- A Codex too old to have these hooks.
- One model's own limit (`usage limit for <model>`), workspace credits or
  spend caps, and API-key quota.
- If nobody calls Codex after the reset, there is no recovery line until
  somebody does.
- If a Codex release rewords the error, alerts stop until this is updated.

## Remove

Delete the `PreModelRequest` and `PostModelRequest` entries whose command runs
`attention hook codex` from `hooks.json`, then the folder `<root>/codex`.
Older builds of Attention ignore and drop `codex` in `loops.json`.
