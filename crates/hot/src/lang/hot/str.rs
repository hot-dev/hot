use crate::lang::hot::r#type::HotResult;
use crate::lang::runtime::limits;
use crate::val::Val;
use crate::{check_limit, validate_args, validate_args_range};

/// Split a string by a delimiter
pub fn split(args: &[Val]) -> HotResult<Val> {
    validate_args!("::hot::str/split", args, 2);

    {
        let string = match &args[0] {
            Val::Str(s) => s,
            _ => {
                return HotResult::Err(Val::from(
                    "split expects string as first argument".to_string(),
                ));
            }
        };
        let delimiter = match &args[1] {
            Val::Str(d) => d,
            _ => {
                return HotResult::Err(Val::from(
                    "split expects string as second argument".to_string(),
                ));
            }
        };

        let parts: Vec<Val> = string.split(&**delimiter).map(Val::from).collect();
        HotResult::Ok(Val::vec(parts))
    }
}

/// Join a collection of strings with a delimiter
pub fn join(args: &[Val]) -> HotResult<Val> {
    match args.len() {
        2 => {
            let collection = match &args[0] {
                Val::Vec(v) => v,
                _ => {
                    return HotResult::Err(Val::from(
                        "join expects vector as first argument".to_string(),
                    ));
                }
            };
            let delimiter = match &args[1] {
                Val::Str(d) => d,
                _ => {
                    return HotResult::Err(Val::from(
                        "join expects string as second argument".to_string(),
                    ));
                }
            };

            let strings: Result<Vec<&str>, _> = collection
                .iter()
                .map(|v| match v {
                    Val::Str(s) => Ok(&**s),
                    _ => Err("join expects all elements to be strings"),
                })
                .collect();

            match strings {
                Ok(strs) => {
                    let text = strs
                        .iter()
                        .fold(0usize, |bytes, text| bytes.saturating_add(text.len()));
                    let gaps = strs.len().saturating_sub(1);
                    check_limit!(limits::check_string_bytes(
                        "join",
                        text.saturating_add(delimiter.len().saturating_mul(gaps))
                    ));
                    HotResult::Ok(Val::from(strs.join(&**delimiter)))
                }
                Err(e) => HotResult::Err(Val::from(e)),
            }
        }
        _ => HotResult::Err(Val::from("join expects 2 arguments")),
    }
}

/// Trim whitespace from a string
pub fn trim(args: &[Val]) -> HotResult<Val> {
    match args.len() {
        1 => {
            let string = match &args[0] {
                Val::Str(s) => s,
                _ => return HotResult::Err(Val::from("trim expects string argument")),
            };

            HotResult::Ok(Val::from(string.trim().to_string()))
        }
        _ => HotResult::Err(Val::from("trim expects 1 argument")),
    }
}

/// Convert string to lowercase
pub fn lowercase(args: &[Val]) -> HotResult<Val> {
    match args.len() {
        1 => {
            let string = match &args[0] {
                Val::Str(s) => s,
                _ => {
                    return HotResult::Err(Val::from(
                        "lowercase expects string argument".to_string(),
                    ));
                }
            };

            HotResult::Ok(Val::from(string.to_lowercase()))
        }
        _ => HotResult::Err(Val::from("lowercase expects 1 argument")),
    }
}

/// Convert string to uppercase
pub fn uppercase(args: &[Val]) -> HotResult<Val> {
    match args.len() {
        1 => {
            let string = match &args[0] {
                Val::Str(s) => s,
                _ => {
                    return HotResult::Err(Val::from(
                        "uppercase expects string argument".to_string(),
                    ));
                }
            };

            HotResult::Ok(Val::from(string.to_uppercase()))
        }
        _ => HotResult::Err(Val::from("uppercase expects 1 argument")),
    }
}

/// Check if string contains substring
pub fn contains(args: &[Val]) -> HotResult<Val> {
    match args.len() {
        2 => {
            let string = match &args[0] {
                Val::Str(s) => s,
                _ => {
                    return HotResult::Err(Val::from(format!(
                        "contains expects string as first argument, got {:?}",
                        args[0]
                    )));
                }
            };
            let substring = match &args[1] {
                Val::Str(s) => s,
                _ => {
                    return HotResult::Err(Val::from(
                        "contains expects string as second argument".to_string(),
                    ));
                }
            };

            HotResult::Ok(Val::Bool(string.contains(&**substring)))
        }
        _ => HotResult::Err(Val::from("contains expects 2 arguments")),
    }
}

/// Check if string starts with prefix
pub fn starts_with(args: &[Val]) -> HotResult<Val> {
    match args.len() {
        2 => {
            let string = match &args[0] {
                Val::Str(s) => s,
                _ => {
                    return HotResult::Err(Val::from(
                        "starts-with expects string as first argument".to_string(),
                    ));
                }
            };
            let prefix = match &args[1] {
                Val::Str(p) => p,
                _ => {
                    return HotResult::Err(Val::from(
                        "starts-with expects string as second argument".to_string(),
                    ));
                }
            };

            HotResult::Ok(Val::Bool(string.starts_with(&**prefix)))
        }
        _ => HotResult::Err(Val::from("starts-with expects 2 arguments")),
    }
}

/// Check if string ends with suffix
pub fn ends_with(args: &[Val]) -> HotResult<Val> {
    match args.len() {
        2 => {
            let string = match &args[0] {
                Val::Str(s) => s,
                _ => {
                    return HotResult::Err(Val::from(
                        "ends-with expects string as first argument".to_string(),
                    ));
                }
            };
            let suffix = match &args[1] {
                Val::Str(s) => s,
                _ => {
                    return HotResult::Err(Val::from(
                        "ends-with expects string as second argument".to_string(),
                    ));
                }
            };

            HotResult::Ok(Val::Bool(string.ends_with(&**suffix)))
        }
        _ => HotResult::Err(Val::from("ends-with expects 2 arguments")),
    }
}

/// Trim whitespace from the start of a string
pub fn trim_start(args: &[Val]) -> HotResult<Val> {
    validate_args!("::hot::str/trim-start", args, 1);

    let text = match &args[0] {
        Val::Str(s) => s,
        _ => return HotResult::Err(Val::from("trim-start expects a string")),
    };

    HotResult::Ok(Val::from(text.trim_start().to_string()))
}

/// Trim whitespace from the end of a string
pub fn trim_end(args: &[Val]) -> HotResult<Val> {
    validate_args!("::hot::str/trim-end", args, 1);

    let text = match &args[0] {
        Val::Str(s) => s,
        _ => return HotResult::Err(Val::from("trim-end expects a string")),
    };

    HotResult::Ok(Val::from(text.trim_end().to_string()))
}

/// Replace all occurrences of a substring in a string
pub fn replace(args: &[Val]) -> HotResult<Val> {
    validate_args!("::hot::str/replace", args, 3);

    let text = match &args[0] {
        Val::Str(s) => s,
        _ => return HotResult::Err(Val::from("replace text must be a string")),
    };

    let from = match &args[1] {
        Val::Str(s) => s,
        _ => return HotResult::Err(Val::from("replace from must be a string")),
    };

    let to = match &args[2] {
        Val::Str(s) => s,
        _ => return HotResult::Err(Val::from("replace to must be a string")),
    };

    if to.len() > from.len() {
        let grown = text
            .matches(&**from)
            .count()
            .saturating_mul(to.len() - from.len());
        check_limit!(limits::check_string_bytes(
            "replace",
            text.len().saturating_add(grown)
        ));
    }
    HotResult::Ok(Val::from(text.replace(&**from, to)))
}

/// Replace only the first occurrence of a substring in a string
pub fn replace_first(args: &[Val]) -> HotResult<Val> {
    validate_args!("::hot::str/replace-first", args, 3);

    let text = match &args[0] {
        Val::Str(s) => s,
        _ => return HotResult::Err(Val::from("replace-first text must be a string")),
    };

    let from = match &args[1] {
        Val::Str(s) => s,
        _ => return HotResult::Err(Val::from("replace-first from must be a string")),
    };

    let to = match &args[2] {
        Val::Str(s) => s,
        _ => return HotResult::Err(Val::from("replace-first to must be a string")),
    };

    check_limit!(limits::check_string_bytes(
        "replace-first",
        text.len()
            .saturating_add(to.len())
            .saturating_sub(from.len())
    ));
    HotResult::Ok(Val::from(text.replacen(&**from, to, 1)))
}

/// The bytes of `count` characters taken from `pattern` over and over.
fn padding_bytes(pattern: &str, count: usize) -> usize {
    let chars = pattern.chars().count();
    let rest: usize = pattern
        .chars()
        .take(count % chars)
        .map(char::len_utf8)
        .sum();
    (count / chars)
        .saturating_mul(pattern.len())
        .saturating_add(rest)
}

/// Pad a string at the start to a target length
pub fn pad_start(args: &[Val]) -> HotResult<Val> {
    validate_args_range!("::hot::str/pad-start", args, 2, 3);

    // Coerce first argument to string (strings remain unquoted)
    let text: String = match &args[0] {
        Val::Str(s) => (**s).to_owned(),
        other => other.to_string().trim_matches('"').to_string(),
    };

    // Length: allow negative -> return unchanged
    let target_len_i64 = match &args[1] {
        Val::Int(i) => *i,
        _ => return HotResult::Err(Val::from("pad-start length must be an integer")),
    };
    if target_len_i64 < 0 {
        return HotResult::Ok(Val::from(text));
    }
    let target_len = target_len_i64 as usize;

    // Pad pattern (string). Default to space. If empty, return unchanged to avoid infinite loop
    let pad_pattern: String = if args.len() == 3 {
        match &args[2] {
            Val::Str(s) => (**s).to_owned(),
            Val::Null => return HotResult::Err(Val::from("pad-start pad must be a string")),
            other => other.to_string().trim_matches('"').to_string(),
        }
    } else {
        " ".to_string()
    };
    let text_len = text.chars().count();
    if text_len >= target_len || pad_pattern.is_empty() {
        return HotResult::Ok(Val::from(text));
    }

    let missing = target_len - text_len;
    check_limit!(limits::check_string_bytes(
        "pad-start",
        text.len()
            .saturating_add(padding_bytes(&pad_pattern, missing))
    ));
    let padding: String = pad_pattern.chars().cycle().take(missing).collect();

    HotResult::Ok(Val::from(format!("{}{}", padding, text)))
}

/// Pad a string at the end to a target length
pub fn pad_end(args: &[Val]) -> HotResult<Val> {
    validate_args_range!("::hot::str/pad-end", args, 2, 3);

    // Coerce first argument to string
    let text: String = match &args[0] {
        Val::Str(s) => (**s).to_owned(),
        other => other.to_string().trim_matches('"').to_string(),
    };

    // Length: allow negative -> return unchanged
    let target_len_i64 = match &args[1] {
        Val::Int(i) => *i,
        _ => return HotResult::Err(Val::from("pad-end length must be an integer")),
    };
    if target_len_i64 < 0 {
        return HotResult::Ok(Val::from(text));
    }
    let target_len = target_len_i64 as usize;

    // Pad pattern string
    let pad_pattern: String = if args.len() == 3 {
        match &args[2] {
            Val::Str(s) => (**s).to_owned(),
            Val::Null => return HotResult::Err(Val::from("pad-end pad must be a string")),
            other => other.to_string().trim_matches('"').to_string(),
        }
    } else {
        " ".to_string()
    };
    let text_len = text.chars().count();
    if text_len >= target_len || pad_pattern.is_empty() {
        return HotResult::Ok(Val::from(text));
    }

    let missing = target_len - text_len;
    check_limit!(limits::check_string_bytes(
        "pad-end",
        text.len()
            .saturating_add(padding_bytes(&pad_pattern, missing))
    ));
    let padding: String = pad_pattern.chars().cycle().take(missing).collect();

    HotResult::Ok(Val::from(format!("{}{}", text, padding)))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Padding counts characters, as `length` does, and a multi-byte pad
    // pattern is cut between characters, not inside one.
    #[test]
    fn pad_counts_characters() {
        let pad = |f: fn(&[Val]) -> HotResult<Val>, text: &str, n: i64, pattern: &str| {
            f(&[Val::from(text), Val::Int(n), Val::from(pattern)])
        };
        assert_eq!(
            pad(pad_start, "héllo", 7, "*"),
            HotResult::Ok(Val::from("**héllo"))
        );
        assert_eq!(
            pad(pad_end, "héllo", 7, "*"),
            HotResult::Ok(Val::from("héllo**"))
        );
        assert_eq!(
            pad(pad_start, "héllo", 5, "*"),
            HotResult::Ok(Val::from("héllo"))
        );
        assert_eq!(
            pad(pad_start, "x", 4, "é·"),
            HotResult::Ok(Val::from("é·éx"))
        );
        assert_eq!(pad(pad_end, "x", 4, "é·"), HotResult::Ok(Val::from("xé·é")));
    }

    #[test]
    fn test_replace_all_occurrences() {
        let result = replace(&[Val::from("aaa"), Val::from("a"), Val::from("b")]);
        assert_eq!(result, HotResult::Ok(Val::from("bbb")));
        // Escaping-style usage must replace every occurrence
        let result = replace(&[Val::from("a&b&c"), Val::from("&"), Val::from("&amp;")]);
        assert_eq!(result, HotResult::Ok(Val::from("a&amp;b&amp;c")));
    }

    #[test]
    fn test_replace_first_only() {
        let result = replace_first(&[Val::from("aaa"), Val::from("a"), Val::from("b")]);
        assert_eq!(result, HotResult::Ok(Val::from("baa")));
        // No match leaves the string unchanged
        let result = replace_first(&[Val::from("abc"), Val::from("z"), Val::from("y")]);
        assert_eq!(result, HotResult::Ok(Val::from("abc")));
    }

    /// What a call would produce is checked before it is built, so none of
    /// these allocate it.
    #[test]
    fn text_past_the_limit_is_refused() {
        let past = (limits::max_string_bytes() / (1024 * 1024)) + 1;
        let big = Val::from("x".repeat(1024 * 1024));
        let many = Val::from("a".repeat(past));
        let items = Val::vec(vec![Val::from("a"); past + 1]);
        let wide = Val::Int(limits::max_string_bytes() as i64 + 1);
        for (name, answer) in [
            ("join", join(&[items, big.clone()])),
            ("replace", replace(&[many, Val::from("a"), big])),
            ("pad-start", pad_start(&[Val::from("a"), wide.clone()])),
            ("pad-end", pad_end(&[Val::from("a"), wide])),
        ] {
            match answer {
                HotResult::Err(error) => {
                    assert!(error.to_string().contains("HOT_MAX_STRING_BYTES"), "{name}")
                }
                HotResult::Ok(_) => panic!("{name} built a text past the limit"),
            }
        }
    }

    #[test]
    fn padding_is_measured_in_bytes() {
        assert_eq!(padding_bytes("ab", 5), 5);
        assert_eq!(padding_bytes("é-", 3), 5);
    }
}
