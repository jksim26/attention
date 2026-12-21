//! The promise-capture rule an agent pastes into its instructions, printed
//! by `attention rule`. `docs/promise-capture.md` carries the same text.

/// The rule with `<user>` standing for the configured user name.
pub const TEMPLATE: &str = "\
## Promise capture (Attention)

When the user says they will do, cancel, pay, reply to, sign up for, or
otherwise act on something (\"I'll call the plumber Friday\", \"remind me to
cancel the trial\"), call the Attention MCP tool `add_loop` in the same turn,
before you answer:

- `kind`: \"task\" (or \"commitment\" for a promise to someone else)
- `title`: the action in a few words, starting with a verb
- `origin`: \"stated_by_user\"
- `owner`: \"<user>\"
- `source`: where it was said (this chat, an email subject, a meeting)
- `due`: only when a time was mentioned (RFC 3339, or +30m / +2h / +1d)

Do not ask permission first. A promise you make yourself is the same call
with `owner` set to your own agent name. When the user says it is done, call
`close_loop` with evidence; if the item is wrong, `remove_loop`.
";

pub fn render(user: &str) -> String {
    TEMPLATE.replace("<user>", user)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rule_names_the_tool_fields_and_user() {
        let r = render("pat");
        for want in [
            "add_loop",
            "\"task\"",
            "\"commitment\"",
            "\"stated_by_user\"",
            "`owner`: \"pat\"",
            "`source`",
            "`due`",
            "same turn",
        ] {
            assert!(r.contains(want), "missing {want}");
        }
        assert!(!r.contains("<user>"));
    }

    #[test]
    fn the_doc_carries_the_same_rule() {
        let doc = include_str!("../docs/promise-capture.md").replace("\r\n", "\n");
        assert!(
            doc.contains(TEMPLATE),
            "docs/promise-capture.md drifted from src/rule.rs"
        );
    }
}
