use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FocusedLocalUsageValue {
    Absent,
    Explicit(bool),
    Malformed,
}

pub(super) fn resolve_local_usage_config_text(text: &str) -> LocalUsageConfigState {
    let focused = scan_local_usage_value(text);
    if focused == FocusedLocalUsageValue::Malformed {
        return LocalUsageConfigState::Malformed;
    }
    if focused == FocusedLocalUsageValue::Explicit(false) {
        // An explicit local opt-out remains authoritative even if an unrelated
        // part of the full config is malformed.
        return LocalUsageConfigState::Resolved(false);
    }
    let Ok(values) = parse_toml_subset(text) else {
        return LocalUsageConfigState::Unresolved;
    };
    let mut config = AppConfig::default();
    if config.apply_values(&values).is_err() {
        return LocalUsageConfigState::Unresolved;
    }
    LocalUsageConfigState::Resolved(match focused {
        FocusedLocalUsageValue::Explicit(enabled) => enabled,
        FocusedLocalUsageValue::Absent => LOCAL_USAGE_DEFAULT_ENABLED,
        FocusedLocalUsageValue::Malformed => unreachable!(),
    })
}

fn scan_local_usage_value(text: &str) -> FocusedLocalUsageValue {
    let mut section = "";
    let mut found = None;
    let mut local_usage_table_declared = false;
    for raw_line in text.lines() {
        let line = strip_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            if !line.ends_with(']') {
                if starts_with_local_usage_key(line.trim_start_matches('[')) {
                    return FocusedLocalUsageValue::Malformed;
                }
                section = "";
                continue;
            }
            let candidate = line[1..line.len() - 1].trim();
            if candidate == "local_usage" {
                if local_usage_table_declared || found.is_some() {
                    return FocusedLocalUsageValue::Malformed;
                }
                local_usage_table_declared = true;
                section = candidate;
            } else if starts_with_local_usage_key(candidate.trim_start_matches('[')) {
                return FocusedLocalUsageValue::Malformed;
            } else {
                section = candidate;
            }
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            if section == "local_usage" || (section.is_empty() && starts_with_local_usage_key(line))
            {
                return FocusedLocalUsageValue::Malformed;
            }
            continue;
        };
        let key = key.trim();
        let is_local_usage = (section == "local_usage" && key == "enabled")
            || (section.is_empty() && key == "local_usage.enabled");
        if (section == "local_usage" && key != "enabled")
            || (section.is_empty() && starts_with_local_usage_key(key) && !is_local_usage)
        {
            return FocusedLocalUsageValue::Malformed;
        }
        if !is_local_usage {
            continue;
        }
        if found.is_some() || (section.is_empty() && local_usage_table_declared) {
            return FocusedLocalUsageValue::Malformed;
        }
        found = Some(match value.trim() {
            "true" => true,
            "false" => false,
            _ => return FocusedLocalUsageValue::Malformed,
        });
    }
    found.map_or(
        FocusedLocalUsageValue::Absent,
        FocusedLocalUsageValue::Explicit,
    )
}

fn starts_with_local_usage_key(raw: &str) -> bool {
    const LOCAL_USAGE_KEY: &str = "local_usage";

    let candidate = raw.trim_start();
    if let Some(rest) = candidate.strip_prefix(LOCAL_USAGE_KEY) {
        return rest
            .chars()
            .next()
            .is_none_or(|character| character.is_whitespace() || matches!(character, '.' | ']'));
    }
    if candidate.starts_with('"') {
        return basic_quoted_key_starts_local_usage(candidate);
    }
    candidate.strip_prefix('\'').is_some_and(|quoted| {
        let key = quoted.split_once('\'').map_or(quoted, |(key, _)| key);
        key == LOCAL_USAGE_KEY || key.starts_with("local_usage.")
    })
}

fn basic_quoted_key_starts_local_usage(candidate: &str) -> bool {
    const LOCAL_USAGE_KEY: &str = "local_usage";
    const MAX_BASIC_KEY_SCAN_BYTES: usize = 256;

    let mut decoded = String::with_capacity(LOCAL_USAGE_KEY.len() + 1);
    let mut chars = candidate[1..].chars();
    let mut scanned_bytes = 1;
    while let Some(character) = chars.next() {
        scanned_bytes += character.len_utf8();
        if scanned_bytes > MAX_BASIC_KEY_SCAN_BYTES {
            return decoded == LOCAL_USAGE_KEY || decoded.starts_with("local_usage.");
        }
        let decoded_character = match character {
            '"' => return decoded == LOCAL_USAGE_KEY || decoded.starts_with("local_usage."),
            '\\' => {
                let Some(escape) = chars.next() else {
                    return decoded == LOCAL_USAGE_KEY || decoded.starts_with("local_usage.");
                };
                scanned_bytes += escape.len_utf8();
                match escape {
                    'b' => '\u{0008}',
                    't' => '\t',
                    'n' => '\n',
                    'f' => '\u{000c}',
                    'r' => '\r',
                    '"' => '"',
                    '\\' => '\\',
                    'u' => {
                        let Some(character) =
                            decode_basic_key_unicode_escape(&mut chars, 4, &mut scanned_bytes)
                        else {
                            return decoded == LOCAL_USAGE_KEY
                                || decoded.starts_with("local_usage.");
                        };
                        character
                    }
                    'U' => {
                        let Some(character) =
                            decode_basic_key_unicode_escape(&mut chars, 8, &mut scanned_bytes)
                        else {
                            return decoded == LOCAL_USAGE_KEY
                                || decoded.starts_with("local_usage.");
                        };
                        character
                    }
                    _ => {
                        return decoded == LOCAL_USAGE_KEY || decoded.starts_with("local_usage.");
                    }
                }
            }
            character if character.is_control() => {
                return decoded == LOCAL_USAGE_KEY || decoded.starts_with("local_usage.");
            }
            character => character,
        };
        decoded.push(decoded_character);
        if decoded.starts_with("local_usage.") {
            return true;
        }
        if decoded != LOCAL_USAGE_KEY && !LOCAL_USAGE_KEY.starts_with(&decoded) {
            return false;
        }
    }
    decoded == LOCAL_USAGE_KEY || decoded.starts_with("local_usage.")
}

fn decode_basic_key_unicode_escape(
    chars: &mut impl Iterator<Item = char>,
    digits: usize,
    scanned_bytes: &mut usize,
) -> Option<char> {
    let mut value = 0_u32;
    for _ in 0..digits {
        let digit = chars.next()?;
        *scanned_bytes += digit.len_utf8();
        value = value.checked_mul(16)?.checked_add(digit.to_digit(16)?)?;
    }
    char::from_u32(value)
}
