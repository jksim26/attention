# Promise capture

People say what they will do in passing: "I'll reply to the landlord
tonight", "I need to cancel that trial before the 30th", "sign me up for the
dentist next week". Those promises are the open loops most likely to be
forgotten, and the agent hearing them is the only one who can write them
down. This page is a rule any agent stack can adopt so they land in the
Attention ledger the moment they are said.

It is plain instructions, not code: paste it where your agent reads its
standing instructions. Attention then keeps the item, ranks it, and reminds
through the usual escalation (owner first, then the main agent).

## The rule

Print it, with your configured `user` filled in:

```
attention rule
```

Or copy it from here and replace `<user>` with the name in your
`config.json`'s `user`:

```markdown
## Promise capture (Attention)

When the user says they will do, cancel, pay, reply to, sign up for, or
otherwise act on something ("I'll call the plumber Friday", "remind me to
cancel the trial"), call the Attention MCP tool `add_loop` in the same turn,
before you answer:

- `kind`: "task" (or "commitment" for a promise to someone else)
- `title`: the action in a few words, starting with a verb
- `origin`: "stated_by_user"
- `owner`: "<user>"
- `source`: where it was said (this chat, an email subject, a meeting)
- `due`: only when a time was mentioned (RFC 3339, or +30m / +2h / +1d)

Do not ask permission first. A promise you make yourself is the same call
with `owner` set to your own agent name. When the user says it is done, call
`close_loop` with evidence; if the item is wrong, `remove_loop`.
```

## Where to paste it

| Agent stack | Put the rule in |
|---|---|
| Claude Code | `CLAUDE.md` (project) or `~/.claude/CLAUDE.md` (every project) |
| Codex and other `AGENTS.md` readers | `AGENTS.md` |
| An agent with a persona file | that file (for example `SOUL.md`) |
| A ChatGPT custom connector or other MCP client | the connector's or project's instructions |

The agent needs the Attention MCP tools: `attention mcp` (stdio),
`attention serve` (`/mcp` with a bearer token), or the OAuth door. See the
README.

## Example

The user says: "I'll send the signed lease back by Thursday."

The agent calls:

```json
{
  "kind": "task",
  "title": "Send the signed lease back",
  "origin": "stated_by_user",
  "owner": "user",
  "source": "chat",
  "due": "2026-12-24T17:00:00Z"
}
```

and answers the user as it would anyway. If Thursday passes with the item
still open, Attention's timer includes it in the next batch to the main
agent, which tells the user.

## Why `stated_by_user`

`origin` separates what the user said (`stated_by_user`) from what an agent
guessed (`inferred_by_agent`, the default) and what a sensor saw (`sensor`).
The morning report can then show "you said you would" items apart from
guesses, and the user can strike wrong guesses with `remove_loop` without
second-guessing their own promises.
