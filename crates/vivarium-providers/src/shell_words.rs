//! Shell-word splitting for the v0.1 `cmd` string (ARCHITECTURE §5/§6, R-2).
//!
//! v0.1 itself never splits `cmd`: `prepare_command`
//! (`vivarium-daemon/src/integration.rs:153`) puts the whole string in
//! argv[0] and the pane execs it verbatim (`vivarium-sys/src/tmux.rs:409-413`),
//! so a multi-word `cmd` cannot launch in v0.1. For every `cmd` v0.1 can
//! actually run (a single token) this splitter returns exactly that token,
//! which keeps the adapters below golden-equivalent to v0.1; multi-word
//! commands become runnable instead of failing with `ENOENT`. No shell is
//! ever involved: the result is an argv array.

use crate::ProviderError;

/// Split a command string into argv words, POSIX-shell style:
/// whitespace separates, single quotes are literal, double quotes group,
/// and a backslash quotes the next character (outside single quotes,
/// backslash in double quotes is only special before `"`, `\`, `$`, `` ` ``).
///
/// An unterminated quote or a trailing backslash is an error: silently
/// producing a different argv than the user wrote would be worse.
pub fn split_shell_words(input: &str) -> Result<Vec<String>, ProviderError> {
    #[derive(PartialEq)]
    enum State {
        Unquoted,
        Single,
        Double,
    }
    let mut words = Vec::new();
    let mut current = String::new();
    let mut started = false;
    let mut state = State::Unquoted;
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        match state {
            State::Unquoted => match ch {
                c if c.is_whitespace() => {
                    if started {
                        words.push(std::mem::take(&mut current));
                        started = false;
                    }
                }
                '\'' => {
                    state = State::Single;
                    started = true;
                }
                '"' => {
                    state = State::Double;
                    started = true;
                }
                '\\' => {
                    started = true;
                    match chars.next() {
                        Some(escaped) => current.push(escaped),
                        None => {
                            return Err(ProviderError::InvalidRequest(format!(
                                "trailing backslash in command {input:?}"
                            )));
                        }
                    }
                }
                _ => {
                    started = true;
                    current.push(ch);
                }
            },
            State::Single => match ch {
                '\'' => state = State::Unquoted,
                _ => current.push(ch),
            },
            State::Double => match ch {
                '"' => state = State::Unquoted,
                '\\' => match chars.peek() {
                    Some('"' | '\\' | '$' | '`') => {
                        current.push(chars.next().expect("peeked character"));
                    }
                    _ => current.push('\\'),
                },
                _ => current.push(ch),
            },
        }
    }
    if state != State::Unquoted {
        return Err(ProviderError::InvalidRequest(format!(
            "unterminated quote in command {input:?}"
        )));
    }
    if started {
        words.push(current);
    }
    Ok(words)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_token_matches_v01_argv0() {
        // Every cmd shipped by v0.1 defaults/tests is a single token; for
        // those, splitting is identity and v0.1 equivalence is exact.
        for cmd in ["codex", "opencode", "/usr/bin/codex", "./agent"] {
            assert_eq!(split_shell_words(cmd).unwrap(), vec![cmd], "{cmd}");
        }
    }

    #[test]
    fn splits_plain_words() {
        assert_eq!(
            split_shell_words("codex -c notify=[] --flag").unwrap(),
            vec!["codex", "-c", "notify=[]", "--flag"]
        );
        assert_eq!(
            split_shell_words("  a   b\tc ").unwrap(),
            vec!["a", "b", "c"]
        );
        assert_eq!(split_shell_words("").unwrap(), Vec::<String>::new());
        assert_eq!(split_shell_words("   ").unwrap(), Vec::<String>::new());
    }

    #[test]
    fn quotes_group_words_without_a_shell() {
        assert_eq!(
            split_shell_words(r#"'/path/with space/tool' run"#).unwrap(),
            vec!["/path/with space/tool", "run"]
        );
        assert_eq!(
            split_shell_words(r#"tool "a b" 'c d'"#).unwrap(),
            vec!["tool", "a b", "c d"]
        );
        // An empty quoted string is still one (empty) word.
        assert_eq!(split_shell_words("tool ''").unwrap(), vec!["tool", ""]);
    }

    #[test]
    fn backslash_escapes_next_character() {
        assert_eq!(
            split_shell_words(r"tool a\ b").unwrap(),
            vec!["tool", "a b"]
        );
        assert_eq!(
            split_shell_words(r#"tool "say \"hi\"""#).unwrap(),
            vec!["tool", r#"say "hi""#]
        );
        // Inside single quotes a backslash is literal.
        assert_eq!(
            split_shell_words(r"tool 'a\b'").unwrap(),
            vec!["tool", r"a\b"]
        );
        // Inside double quotes a backslash before a non-special char stays.
        assert_eq!(
            split_shell_words(r#"tool "a\nb""#).unwrap(),
            vec!["tool", r"a\nb"]
        );
    }

    #[test]
    fn unterminated_input_is_an_error_not_a_guess() {
        for input in ["tool 'open", r#"tool "open"#, "tool \\"] {
            assert!(
                matches!(
                    split_shell_words(input),
                    Err(ProviderError::InvalidRequest(_))
                ),
                "{input:?}"
            );
        }
    }
}
