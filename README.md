# attention

An open-loops ledger and plain-code timers that tell a user, through their
main agent, when agent work went stale or needs them. No LLM runs inside
Attention. Who the user is and which agent plays which role is runtime
config (`<root>/config.json`), never code.

- Ledger of goals (with a progress metric) and tasks linked to them, plus
  commitments, decisions and waits; computed priority (deadline, urgent,
  money/risk, goal link, wait age); stated vs inferred origin; one-call
  strike-out; a report cursor for a daily brief.
- Sensors: Claude Code `Notification`/`Stop` hooks, Codex usage-limit hooks
  ([details](docs/codex-usage.md)), Orca bot items, and
  expectation checks (a file exists, is fresh, contains a line, a command
  exits 0).
- Escalation: owner agent first, then the main agent; urgent at once, the
  rest batched; quiet hours.
- Wakes for the main agent: a daily morning report, and a digest when new
  material shows up.
- MCP over stdio, over HTTP with a bearer token, and over an OAuth 2.1 door
  (PKCE, dynamic registration, one-time login code).

Specs: [Phase 1](docs/phase-1-spec.md), [Phase 2](docs/phase-2-spec.md),
[Phase 3](docs/phase-3-spec.md). Agent rule:
[promise capture](docs/promise-capture.md). macOS service:
[launchd](docs/macos-launchd.md).

## Quick start

From nothing to a running Attention. Steps are the same on every system
unless a block is marked Windows, macOS or Linux.

### 1. Install Rust and build

Install Rust from <https://rustup.rs> (Windows also needs the "Desktop
development with C++" build tools the installer offers). Then:

```sh
git clone https://github.com/jksim26/attention
cd attention
cargo build --release
```

Put the binary somewhere stable; the Claude Code hooks will name this path.

macOS / Linux:

```sh
mkdir -p ~/.local/bin && cp target/release/attention ~/.local/bin/
export PATH="$HOME/.local/bin:$PATH"   # add this line to ~/.zshrc or ~/.bashrc
attention --version
```

Windows (PowerShell):

```powershell
New-Item -ItemType Directory -Force "$env:USERPROFILE\bin" | Out-Null
Copy-Item target\release\attention.exe "$env:USERPROFILE\bin\"
# Add %USERPROFILE%\bin to PATH in Settings > System > About > Advanced system settings > Environment Variables
attention --version
```

Or install in one step on any system: `cargo install --git
https://github.com/jksim26/attention` (the binary lands in `~/.cargo/bin`).

### 2. Write `config.json`

Attention keeps everything in one folder, the root: `--root DIR`, else
`ATTENTION_ROOT`, else `~/.attention` (`%USERPROFILE%\.attention` on
Windows). Create `<root>/config.json`. Every key is optional and an unknown
key is an error, so typos are caught:

```json
{
  "user": "me",
  "main_agent": "assistant",
  "wake_channel": ["/path/to/send-to-agent"],
  "quiet_hours": "23:00-08:00",
  "morning_report_at": "07:30"
}
```

- `user`: the name you go by in `owner`.
- `main_agent`: the agent that talks to you. Escalations, digests and the
  morning report go to it.
- `wake_channel`: how Attention reaches an agent. It runs
  `<argv...> '{"to":"<agent>","session":"<optional>","text":"<message>"}'`
  and expects exit 0 within 30 s. Point it at whatever delivers a message
  to your agent (a messaging CLI, a small script that posts to a chat, an
  agent framework's `send` command). Empty: Attention plans and reports
  but sends nothing, which is a safe way to start.

Check it:

```sh
attention config            # the effective config, or the error
attention tick --dry-run    # one pass; prints what it would send, writes nothing
```

All keys: [Phase 2 spec, section 1](docs/phase-2-spec.md#1-role-config)
and [Phase 3](docs/phase-3-spec.md).

### 3. Claude Code hooks (optional)

If you use Claude Code, `attention setup` adds `Notification` and `Stop`
hooks to `~/.claude/settings.json` (found from `USERPROFILE` on Windows,
`HOME` on macOS and Linux), so a session waiting on you becomes a loop. It
keeps your other hooks, is safe to run twice, and backs up the old file to
`settings.json.attention-bak` (then `.attention-bak.1` and so on).

```sh
attention setup --plan      # preview
attention setup
```

Run it again if you move the binary. If the server uses a `--root` other than
the default, pass the same `--root` here too.

If you use Codex, `attention setup --codex` adds hooks that alert you once
when Codex runs out of usage and once when it is back; trust them with `/hooks`
in Codex afterwards. See [docs/codex-usage.md](docs/codex-usage.md).

### 4. Run the server

`attention serve` answers MCP at `http://127.0.0.1:7890/mcp` (bearer token)
and ticks every 60 s. The token is any secret of 16+ characters.

macOS / Linux:

```sh
export ATTENTION_TOKEN="$(openssl rand -hex 24)"
attention serve
```

Windows (PowerShell):

```powershell
$env:ATTENTION_TOKEN = [guid]::NewGuid().ToString('N') + [guid]::NewGuid().ToString('N')
attention serve
```

`--bind ADDR` changes the address. Keep it on `127.0.0.1` unless something
in front of it (a tunnel, a reverse proxy) handles TLS.

Keep it running after you log out:

- **macOS**: a `launchd` agent; see [docs/macos-launchd.md](docs/macos-launchd.md).
- **Linux**: a `systemd --user` unit, `~/.config/systemd/user/attention.service`:

  ```ini
  [Unit]
  Description=Attention

  [Service]
  Environment=ATTENTION_TOKEN=PASTE-THE-TOKEN-HERE
  ExecStart=%h/.local/bin/attention serve
  Restart=on-failure

  [Install]
  WantedBy=default.target
  ```

  ```sh
  chmod 600 ~/.config/systemd/user/attention.service
  systemctl --user daemon-reload && systemctl --user enable --now attention
  loginctl enable-linger "$USER"   # keep it running when logged out
  journalctl --user -u attention -f
  ```

- **Windows**: Task Scheduler, a task that runs at log on with action
  `attention.exe serve` and the token set as a user environment variable
  (`setx ATTENTION_TOKEN <token>`, then sign out and in). Or keep a terminal
  open with `attention serve`.

No server? `attention tick` from cron or Task Scheduler every minute does
the same work without MCP over HTTP, and `attention mcp` gives an agent the
tools over stdio.

### 5. Connect your agents

- **Stdio MCP** (Claude Code, Codex, most desktop clients): command
  `attention mcp`. For Claude Code:
  `claude mcp add attention -- attention mcp`.
- **HTTP MCP**: `http://127.0.0.1:7890/mcp` with header
  `Authorization: Bearer <ATTENTION_TOKEN>`.
- **OAuth** (clients that only sign in with OAuth, such as a ChatGPT custom
  connector): expose `attention serve` on a public HTTPS address (a tunnel
  or reverse proxy), set it in `config.json`, and restart `serve`:

  ```json
  { "oauth": { "resource": "https://attention.example.com/oauth/mcp" } }
  ```

  Add `https://attention.example.com/oauth/mcp` as the connector URL. When
  its sign-in page asks for a code, run `attention pair` on the machine and
  paste the code (it works once, for 60 min). `attention oauth status`
  lists grants; `attention oauth revoke` ends them all.

### 6. Teach agents to capture promises

```sh
attention rule
```

prints a short rule, with your `user` filled in, to paste into `AGENTS.md`,
`CLAUDE.md`, a persona file or your MCP client's instructions. With it, when
you say "I'll pay the invoice Friday", the agent records a task for you in
the same turn. See [docs/promise-capture.md](docs/promise-capture.md).

### 7. Morning report

With `"morning_report_at": "07:30"` (local time; `"off"` or leave it out to
disable), Attention wakes `main_agent` once a day at or after that time and
asks it to call `new_since_last_report`, brief you on new goals and tasks
and the top-priority open items, then `mark_reported`. The day it was sent
is stored in `loops.json` after the send succeeds, so a restart does not
send it again. One edge case: a crash between a successful send and that
write can repeat the wake once, 5 or more minutes later.

### 8. Expectations

Plain-code checks that something you rely on is still true. A failing rule
opens a loop for its owner (an agent is nudged first; you hear through the
main agent only if it stays broken past `owner_grace_min`, default 60), and
the loop closes itself when the check passes again.

```json
{
  "expectations": [
    { "id": "backup-fresh", "title": "Nightly backup ran", "owner": "builder",
      "grace_min": 30, "check_every_min": 15,
      "check": { "type": "file_max_age_min", "path": "/srv/backup/last.log", "max_age_min": 1500 } },
    { "id": "status-ok", "title": "Service reports ok", "owner": "me",
      "check": { "type": "file_contains", "path": "/var/run/example/status", "pattern": "state: ok" } }
  ]
}
```

Check types: `file_exists`, `file_max_age_min`, `file_contains` (plain
substring) and `command` (an argv that must exit 0, `timeout_sec` default
30). Use absolute paths. Details: [Phase 3 spec, section 3](docs/phase-3-spec.md#3-expectation-checks).

## Commands

```
attention setup [--plan] [--settings FILE]   install the Claude Code hooks (idempotent)
attention setup --codex [--plan]             install the Codex usage-limit hooks (idempotent)
attention hook notification|stop|codex       Claude Code or Codex hook (reads stdin, never fails)
attention tick [--dry-run]                   one pass: sensors, checks, digest, morning report, escalation
attention mcp                                MCP over stdio
attention serve [--bind ADDR]                MCP over HTTP, the OAuth door if configured, a tick every 60 s
attention call <tool> ['<json>']             run one MCP tool from a shell
attention pair                               one-time login code for the OAuth door
attention oauth status|revoke                OAuth grants
attention config                             print the effective config
attention rule                               print the promise-capture rule
```

Every command takes `--root DIR`.

## Uninstall or roll back

1. Stop the server: `launchctl bootout gui/$(id -u)/com.example.attention`
   (macOS), `systemctl --user disable --now attention` (Linux), or delete
   the scheduled task (Windows).
2. Remove the Claude Code hooks: restore `~/.claude/settings.json.attention-bak`
   if nothing else changed since `attention setup`, or delete the hook
   entries whose command runs `attention hook notification` or
   `attention hook stop` from `~/.claude/settings.json`. For Codex, see
   [docs/codex-usage.md](docs/codex-usage.md#remove).
3. Remove the MCP server from each agent (`claude mcp remove attention`,
   or the client's settings), and the promise-capture rule from its
   instructions.
4. Delete the binary and, if you do not want the ledger, the root folder
   (`~/.attention`).

To roll back to an older build, check out its commit and rebuild (or
`cargo install --git https://github.com/jksim26/attention --rev <commit>`).
The ledger stays readable by older builds; they ignore and drop the keys
they do not know. Older builds reject config keys they do not know, so
remove `morning_report_at` and `expectations` before going back to Phase 2.
