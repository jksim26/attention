# Attention, Phase 3 spec

Phase 2 ([phase-2-spec.md](phase-2-spec.md)) made Attention general and
added goals, tasks, priority, the report cursor, the digest wake, batching
and the OAuth door. Phase 3 adds a daily morning-report wake, a promise
capture rule for agents, expectation checks, and install docs for Windows,
macOS and Linux. Attention still runs no LLM: every rule below is plain
code. Nothing personal is in the repository; examples use made-up paths.

## 1. Morning-report wake

New optional config key:

```json
{ "morning_report_at": "07:30" }
```

`"HH:MM"` in local time; `null`, `"off"` or a missing key turns it off.

Each tick, when `morning_report_at` is set, the local time is at or after
it, and `last_morning_report_date` in `loops.json` is not today's local
date, one wake goes to `main_agent` (with `main_agent_session`) through
`wake_channel`:

```
Attention morning report (<YYYY-MM-DD>). Call new_since_last_report, then
brief the user: the new goals and tasks it lists, and the top-priority open
items (list_due with all: true). Then call mark_reported with the as_of that
new_since_last_report returned.
```

- Once per local calendar day. The date is recorded in `loops.json`
  (`last_morning_report_date`) only after the send succeeds, so an ordinary
  restart does not send it again and a failed send retries on the next
  tick.
- At least once, not exactly once: if the process dies after the wake
  channel accepted the message but before the date is written, the lease
  (below) expires and the next tick sends that day's wake again, 5 min or
  more later. The main agent should treat a second wake for the same date
  as a repeat; `new_since_last_report` makes the brief itself idempotent
  once `mark_reported` has run.
- The send is leased (`morning_sending_since`, 5 min) like an escalation,
  so two concurrent ticks cannot both send it.
- "At or after": if Attention was not running at 07:30, the wake goes on
  the first tick after it that day. It does not carry over to the next day.
- Quiet hours do not apply: the user picked the time.
- No `main_agent`: reported in the tick output, nothing sent, nothing
  recorded.

The brief itself is the main agent's job; Attention only wakes it.

## 2. Promise capture

[promise-capture.md](promise-capture.md) is a rule any agent stack can
paste into its standing instructions (`AGENTS.md`, `CLAUDE.md`, a persona
file such as `SOUL.md`, MCP client instructions): when the user says they
will do, cancel, pay, reply to or sign up for something, call `add_loop` in
the same turn with `kind: "task"` (or `"commitment"`), `origin:
"stated_by_user"`, `owner: <user>`, `source`, and `due` when a time was
mentioned.

`attention rule` prints that rule with the configured `user` filled in.
The text lives in `src/rule.rs`; a unit test fails if
`docs/promise-capture.md` drifts from it. The MCP server's `instructions`
carry a one-sentence version too.

## 3. Expectation checks

New optional config key `expectations`, a list of rules:

```json
{
  "expectations": [
    { "id": "backup-fresh", "title": "Nightly backup ran", "owner": "builder",
      "check": { "type": "file_max_age_min", "path": "/srv/backup/last.log", "max_age_min": 1500 },
      "grace_min": 30, "check_every_min": 15 },
    { "id": "service-ok", "title": "Status page says ok", "owner": "builder",
      "check": { "type": "file_contains", "path": "/var/run/example/status", "pattern": "state: ok" } },
    { "id": "report-written", "title": "Weekly report file exists", "owner": "user",
      "check": { "type": "file_exists", "path": "/home/me/reports/this-week.md" } },
    { "id": "web-up", "title": "Local web app answers", "owner": "builder", "urgent": true,
      "check": { "type": "command", "argv": ["curl", "-fsS", "--max-time", "5", "http://127.0.0.1:8080/health"],
                 "timeout_sec": 10 } }
  ]
}
```

| Field | Meaning |
|---|---|
| `id` | Unique, no spaces. The loop key is `expectation:<id>`. |
| `title` | What should be true, shown in messages. |
| `owner` | An agent name (stage 1 nudge first) or the configured `user` (straight to `main_agent`). |
| `check` | One of the four below. |
| `grace_min` | Minutes a rule must keep failing before a loop opens. Default 0. |
| `check_every_min` | Minutes between checks. Default 0: every tick (60 s under `serve`). |
| `urgent` | Default false. True makes the loop urgent: like any urgent loop it skips the owner stage, batching and quiet hours. |

| `check.type` | Passes when |
|---|---|
| `file_exists` (`path`) | the path exists (file or folder) |
| `file_max_age_min` (`path`, `max_age_min` > 0) | the file exists and was modified at most `max_age_min` minutes ago |
| `file_contains` (`path`, `pattern`) | the file exists and contains `pattern` (a plain substring, not a regex; read as UTF-8, lossy) |
| `command` (`argv`, optional `timeout_sec`, default 30) | the program exits 0 within the timeout. No shell is involved unless `argv` names one. Output is ignored. |

Validation at load (any failure is a config error, so `tick`, `serve` and
`attention config` refuse it): unknown keys anywhere in a rule or its
check, an unknown `type`, a missing field, an empty or spaced or duplicate
`id`, an empty `title` or `owner`, an empty `path`, `pattern` or `argv`,
and any number out of range: `grace_min` and `check_every_min` must be 0
to 527040 (one year), `max_age_min` 1 to 527040, `timeout_sec` 1 to 3600.
The bounds keep the minute arithmetic far from overflow.

### Lifecycle (plain code)

Each tick, before taking the ledger lock, Attention reads `loops.json`
(no lock) to see which rules are due a check (`check_every_min` since
`checked_at`), and runs those checks. Then, under the lock:

1. Every checked rule gets `checked_at = now` (state lives in `loops.json`
   under `expectations`).
2. **Fails**: `failing_since` is set if it was not. Before
   `failing_since + grace_min`, nothing opens (reported as "in grace").
   After it, a loop with key `expectation:<id>` is opened if none is open:
   kind `task`, origin `sensor`, rule `expectation`, owner the rule's
   `owner`, `due` = `failing_since + grace_min`, done when "the expectation
   passes again", title `<title> (expectation <id> failing: <reason>)`. An
   open loop is refreshed (title, owner, urgent) without starting a new
   escalation episode, so a still-broken rule is not re-sent.
3. **Passes**: `failing_since` is cleared; an open `expectation:<id>` loop
   is closed with evidence `expectation passed again`. A pass inside the
   grace restarts the grace.
4. **Removed from config**: its open loop is closed with evidence
   `expectation removed from config` and its state is dropped.

Escalation is the Phase 2 engine, unchanged: the loop is due at once, so an
agent owner gets a stage-1 nudge, and `main_agent` hears only if the loop
is still open `owner_grace_min` later. A user-owned rule (or an owner
outside `owner_agents`) goes straight to `main_agent` in the next batch.

Closing an expectation loop by hand while the check still fails reopens a
new one on the next check (a new episode, so the owner is nudged again).

## 4. Install docs and macOS

- `README.md` walks a new user from zero to running on Windows, macOS and
  Linux: build, `config.json`, `attention setup`, `attention serve`, OAuth
  pairing, `attention rule`, expectations, the morning report, and
  uninstall/rollback.
- [macos-launchd.md](macos-launchd.md): a `launchd` agent plist that keeps
  `attention serve` running.
- `attention setup` finds `~/.claude/settings.json` from `USERPROFILE`
  (Windows) or `HOME` (macOS, Linux); an empty value is ignored. It creates
  `~/.claude/` when missing. Unit tests cover POSIX home and binary paths.

## 5. Commands

```
attention rule        print the promise-capture rule, with the configured user filled in
```

Everything else is as in Phase 2. `attention config` now prints
`morning_report_at` and `expectations`.

## 6. `loops.json` additions

| Key | Meaning |
|---|---|
| `last_morning_report_date` | Local date (`YYYY-MM-DD`) of the last morning-report wake sent |
| `morning_sending_since` | A morning wake claimed and not yet recorded |
| `expectations` | `id` → `{ checked_at, failing_since }` |

Older ledgers load with these empty.

## 7. Not in Phase 3

Regular-expression patterns, HTTP checks, `~` expansion in paths (use
absolute paths), an LLM anywhere in Attention, and acting on anything:
Attention still only reminds.
