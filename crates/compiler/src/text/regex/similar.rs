//! The patterns of `SIMILAR TO`: those of `LIKE` together with what regular expressions have for repetitions, groups, alternatives and sets of characters. They are always
//! about all of a text.
//!
//! ```text
//! (a|b)%.c → ^(?s:(a|b)(?:.*)\.c)$
//! ```

/// The same as a regular expression. Whatever comes after the escape character stands for itself.
pub fn to_regex(pattern: &str, escape: Option<char>) -> Result<String, String> {
    let mut result = String::from("^(?s:");
    let itself = |char: char| if char.is_ascii_punctuation() { format!("\\{char}") } else { char.into() };
    let mut chars = pattern.chars().peekable();
    while let Some(char) = chars.next() {
        match char {
            _ if Some(char) == escape => result += &itself(chars.next().ok_or("it ends with the escape character")?),
            '%' => result += "(?:.*)",
            '_' => result.push('.'),
            // It would mean something else after a bracket, such as in `(?:a)`.
            '(' if chars.peek() == Some(&'?') => return Err("there's nothing before `?` to repeat".into()),
            '|' | '*' | '+' | '?' | '(' | ')' => result.push(char),
            '{' => {
                result.push(char);
                while let Some(char) = chars.next_if(|char| char.is_ascii_digit() || [',', '}'].contains(char)) {
                    result.push(char);
                }
            }
            '[' => {
                result.push(char);
                result.extend(chars.next_if_eq(&'^'));
                // Right after the start, it stands for itself.
                let mut is_first = true;
                loop {
                    let char = chars.next().ok_or("a `[` has no `]`")?;
                    match char {
                        ']' if !is_first => break,
                        _ if Some(char) == escape => result += &itself(chars.next().ok_or("it ends with the escape character")?),
                        // A class such as `[:alpha:]`
                        '[' if chars.peek() == Some(&':') => {
                            result.push(char);
                            loop {
                                let char = chars.next().ok_or("a `[:` has no `:]`")?;
                                result.push(char);
                                if char == ']' {
                                    break;
                                }
                            }
                        }
                        '-' => result.push(char),
                        _ => result += &itself(char),
                    }
                    is_first = false;
                }
                result.push(']');
            }
            _ => result += &itself(char),
        }
    }
    Ok(result + ")$")
}

#[cfg(test)]
mod tests {
    #[test]
    fn patterns() {
        for (pattern, expected) in [
            ("a%_b", "a(?:.*).b"), ("(a|b)+", "(a|b)+"), ("a.c^$", r"a\.c\^\$"), (r"a\%\_", r"a\%\_"), ("[a-c_%]*", r"[a-c\_\%]*"), ("[^]a]", r"[^\]a]"), ("[[:alpha:]_]{2,3}", r"[[:alpha:]\_]{2,3}"),
        ] {
            assert_eq!(super::to_regex(pattern, Some('\\')).unwrap(), format!("^(?s:{expected})$"), "{pattern}");
        }
        assert_eq!(super::to_regex(r"a#%\", Some('#')).unwrap(), r"^(?s:a\%\\)$");
        ["a\\", "[a", "[[:alpha", "(?:a)"].iter().for_each(|pattern| assert!(super::to_regex(pattern, Some('\\')).is_err(), "{pattern}"));
    }
}
