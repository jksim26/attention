# attention

An open-loops ledger and plain-code timers that tell a user, through their
main agent, when agent work went stale or needs them. No LLM runs inside
Attention. Who the user is and which agent plays which role is runtime
config (`<root>/config.json`), never code.

- Ledger of goals (with a progress metric) and tasks linked to them, plus
  commitments, decisions and waits; computed priority (deadline, urgent,
  money/risk, goal link, wait age); stated vs inferred origin; one-call
  strike-out; a report cursor for a daily brief.
- Sensors: Claude Code `Notification`/`Stop` hooks and Orca bot items.
- Escalation: owner agent first, then the main agent; urgent at once, the
  rest batched; quiet hours.
- Digest: when a marker file, log folder or command shows new material,
  wake the main agent to read it and record goals and tasks.
- MCP over stdio, over HTTP with a bearer token, and over an OAuth 2.1 door
  (PKCE, dynamic registration, one-time login code).

## Use

```
cargo build --release
attention setup              # Claude Code hooks, idempotent; --plan to preview
attention config             # the effective config
attention tick --dry-run     # one pass, prints what it would send
ATTENTION_TOKEN=... attention serve   # MCP at http://127.0.0.1:7890/mcp, ticks every 60 s
attention mcp                # MCP over stdio
attention pair               # one-time login code for the OAuth door
```

A minimal `config.json` (every key optional; see the spec for all of them):

```json
{
  "user": "me",
  "main_agent": "assistant",
  "wake_channel": ["my-messenger", "call", "send"],
  "ask_prefixes": ["ASK:"],
  "digest": { "triggers": [{ "name": "nightly", "file": "/path/to/marker" }] }
}
```

Specs: [Phase 1](docs/phase-1-spec.md), [Phase 2](docs/phase-2-spec.md).
