//! Shared English and Russian lexical analysis. Callers own token boundaries
//! and keep the original postings for literal search.

use std::borrow::Cow;

use frostem::{Algorithm, Stemmer};

/// Returns a stem for an English or Russian word. Other scripts, mixed
/// scripts, digits and long identifier runs keep their original tokens.
pub fn stem_word(word: &str) -> Option<Cow<'_, str>> {
    if word.is_empty() || word.len() > 64 {
        return None;
    }
    if word.bytes().all(|byte| byte.is_ascii_lowercase()) {
        return Some(Stemmer::new(Algorithm::English).stem(word));
    }
    if word.bytes().all(|byte| byte.is_ascii_alphabetic()) {
        let lower = word.to_ascii_lowercase();
        return Some(Cow::Owned(
            Stemmer::new(Algorithm::English).stem(&lower).into_owned(),
        ));
    }
    if !word
        .chars()
        .all(|ch| matches!(ch, 'а'..='я' | 'А'..='Я' | 'ё' | 'Ё'))
    {
        return None;
    }
    let folded: String = word
        .chars()
        .map(|ch| match ch {
            'ё' | 'Ё' => 'е',
            _ => ch
                .to_lowercase()
                .next()
                .expect("a letter has a lowercase mapping"),
        })
        .collect();
    Some(Cow::Owned(
        Stemmer::new(Algorithm::Russian).stem(&folded).into_owned(),
    ))
}

/// Free text can use morphology. Quotes, paths, flags, numbers, camel case
/// and punctuation inside code tokens admit the original token stream.
pub fn is_prose_query(text: &str) -> bool {
    let multiword = text.split_whitespace().nth(1).is_some();
    text.split_whitespace().all(|part| {
        let word = part.trim_end_matches(['?', '!', ',', '.', ';']);
        let word = word
            .strip_suffix("'s")
            .or_else(|| word.strip_suffix("’s"))
            .unwrap_or(word);
        !word.is_empty()
            && word.chars().all(char::is_alphabetic)
            && (!word.chars().skip(1).any(char::is_uppercase)
                || (multiword && word.chars().all(char::is_uppercase)))
    })
}

/// A conservative query-time list. Callers keep these terms in the index and
/// fall back to them when the query contains no other words.
pub fn is_stop_word(lower: &str) -> bool {
    matches!(
        lower,
        "a" | "an"
            | "and"
            | "are"
            | "did"
            | "do"
            | "does"
            | "for"
            | "how"
            | "in"
            | "is"
            | "of"
            | "or"
            | "the"
            | "to"
            | "was"
            | "were"
            | "what"
            | "when"
            | "where"
            | "which"
            | "who"
            | "why"
            | "а"
            | "без"
            | "в"
            | "где"
            | "для"
            | "до"
            | "и"
            | "из"
            | "или"
            | "к"
            | "зачем"
            | "как"
            | "когда"
            | "кто"
            | "куда"
            | "ли"
            | "на"
            | "о"
            | "от"
            | "по"
            | "почему"
            | "при"
            | "про"
            | "с"
            | "у"
            | "что"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stems_english_and_russian_by_script() {
        for (forms, expected) in [
            (&["configure", "configuring", "Configured"][..], "configur"),
            (&["откат", "откатить", "Откати"][..], "откат"),
            (&["сервер", "сервера", "серверы"][..], "сервер"),
            (&["ёлки", "ЁЛКИ", "елками"][..], "елк"),
        ] {
            for word in forms {
                assert_eq!(stem_word(word).as_deref(), Some(expected), "{word}");
            }
        }
        for word in [
            "",
            "数据库",
            "café",
            "server42",
            "études",
            "sервер",
            "read_only",
        ] {
            assert!(stem_word(word).is_none(), "{word}");
        }
    }

    #[test]
    fn code_and_quotes_use_literal_tokens() {
        for query in [
            "how to configure?",
            "Как откатить релиз?",
            "настройки clients",
            "where does the server's API live?",
        ] {
            assert!(is_prose_query(query), "{query}");
        }
        for query in [
            "--where",
            "std::iter",
            "\"configured client\"",
            "clientConfig",
            "mod.rs",
            "sha256",
        ] {
            assert!(!is_prose_query(query), "{query}");
        }
        for word in ["как", "что", "где", "для", "при", "how", "what", "the"] {
            assert!(is_stop_word(word), "{word}");
        }
    }
}
