//! Quoting for the shell that runs hook commands.

fn plain(text: &str) -> bool {
    !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-:".contains(c))
}

/// One literal word for `sh`, `bash` or `zsh`.
pub fn quote(text: &str) -> String {
    if plain(text) {
        text.into()
    } else {
        format!("'{}'", text.replace('\'', r"'\''"))
    }
}

/// The words of a command written with `quote`, or by an older setup.
/// `None` when a quote is left open.
pub fn words(command: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let mut word: Option<String> = None;
    let mut quote = None;
    let mut chars = command.chars().peekable();
    while let Some(c) = chars.next() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => word.get_or_insert_default().push(c),
            None if c == '\'' || c == '"' => {
                quote = Some(c);
                word.get_or_insert_default();
            }
            None if c == '\\' && chars.peek() == Some(&'\'') => {
                word.get_or_insert_default().extend(chars.next());
            }
            None if c.is_whitespace() => out.extend(word.take()),
            None => word.get_or_insert_default().push(c),
        }
    }
    out.extend(word);
    quote.is_none().then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoted_paths_read_back_as_one_word() {
        for path in [
            "C:/bin/a.exe",
            "/a b/it's $HOME `x` & \"y\"",
            "/a;b|c>(d)",
            "",
        ] {
            let command = format!("{} hook", quote(path));
            assert_eq!(words(&command).unwrap(), [path, "hook"]);
        }
        assert_eq!(words("C:\\bin\\a.exe x").unwrap(), ["C:\\bin\\a.exe", "x"]);
        assert_eq!(words("\"open"), None);
    }
}
