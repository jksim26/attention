# attention

Standalone Attention layer for JK's PC and agents (separate from `lucid-dream`, which stays memory only).

Phase 1 scope:
- Open-loops ledger (`commitment`, `decision-needed`, `waiting-on`, `goal`) with MCP tools (`add_loop`, `update_loop`, `close_loop`, `list_due`)
- Sensors: Claude Code `Notification` (`permission_prompt`, `idle_prompt`) + `Stop` hooks, and Orca bot item sensor (`orca bot item list --bot "<name>" --status needs-you,waiting --json`)
- Plain-code timer engine (no LLM) with dedupe and quiet hours
- Escalation to owner agent first, and to ChatGPT Dot via `lucid-dream send` to `chatgpt` (`message.new`)

## Use

```
cargo build --release
attention setup              # Claude Code hooks, idempotent; --plan to preview
attention tick --dry-run     # one pass, prints what it would send
ATTENTION_TOKEN=... attention serve   # MCP at http://127.0.0.1:7890/mcp, ticks every 60 s
attention mcp                # MCP over stdio
```

Spec: [docs/phase-1-spec.md](docs/phase-1-spec.md).
