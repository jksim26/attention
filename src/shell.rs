//! Quoting for the shells that run hook commands.

fn plain(text: &str) -> bool {
    !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-:".contains(c))
}

/// One literal word for `sh`, `bash` or `zsh`.
pub fn quote_posix(text: &str) -> Result<String, String> {
    Ok(if plain(text) {
        text.into()
    } else {
        format!("'{}'", text.replace('\'', r"'\''"))
    })
}

/// One literal word for `cmd.exe`. Quotes stop every special character but
/// `%`, and `%name%` has no escape on a command line.
pub fn quote_cmd(text: &str) -> Result<String, String> {
    if text.contains('"') || text.matches('%').count() > 1 {
        return Err(format!(
            "{text} cannot be written literally for cmd.exe; use another path"
        ));
    }
    Ok(if plain(text) {
        text.into()
    } else {
        format!("\"{text}\"")
    })
}

/// The words of a command written by either function, or by an older setup.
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
            let command = format!("{} hook", quote_posix(path).unwrap());
            assert_eq!(words(&command).unwrap(), [path, "hook"]);
        }
        for path in ["C:/bin/a.exe", "C:/a b & c^(d)/50% it's $x.exe"] {
            let command = format!("{} hook", quote_cmd(path).unwrap());
            assert_eq!(words(&command).unwrap(), [path, "hook"]);
        }
        assert!(quote_cmd("C:/%TEMP%/a.exe").is_err());
        assert_eq!(quote_cmd("C:/bin/a.exe").unwrap(), "C:/bin/a.exe");
        assert_eq!(words("C:\\bin\\a.exe x").unwrap(), ["C:\\bin\\a.exe", "x"]);
        assert_eq!(words("\"open"), None);
    }
}
