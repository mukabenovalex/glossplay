//! Mandarin readings for the subtitle overlay. Keep readings separate from the
//! original cue so lookups, translations, exports and word offsets stay intact.

use crate::{Token, lang};
use pinyin_pro::{get_pinyin, options::SurnameMode};

/// An explicit track language wins over the language selected for the video.
/// In particular, never annotate Japanese kanji just because they look like Hanzi.
pub fn applies(track: Option<&str>, video: &str) -> bool {
    match track.map(lang::normalize).as_deref() {
        Some("zh") => true,
        None | Some("" | "und" | "auto") => lang::normalize(video) == "zh",
        _ => false,
    }
}

/// One annotation per token from `tokenize(text, ...)`. Resolve polyphonic
/// characters over the full cue before assigning syllables to clickable words.
pub fn for_tokens(text: &str, tokens: &[Token]) -> Vec<String> {
    let chars: Vec<_> = text.chars().collect();
    let (readings, _) = get_pinyin(&chars, SurnameMode::Off, false);
    let mut readings = readings.into_iter();
    tokens
        .iter()
        .map(|token| {
            let count = text[token.range.clone()].chars().count();
            readings
                .by_ref()
                .take(count)
                .filter(|s| s.is_zh)
                .map(|s| s.result)
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{TokenKind, tokenize};

    #[test]
    fn only_mandarin_tracks_or_untagged_mandarin_video() {
        assert!(applies(Some("zh-Hans"), "ja"));
        assert!(applies(Some("chi"), ""));
        assert!(applies(None, "zh"));
        assert!(applies(Some("und"), "cmn"));
        assert!(!applies(Some("jpn"), "zh"));
        assert!(!applies(Some("ru"), "zh"));
        assert!(!applies(None, "ja"));
        assert!(!applies(Some("yue"), "zh"));
    }

    #[test]
    fn context_survives_word_boundaries() {
        let text = "银行音乐";
        let tokens: Vec<_> = text
            .char_indices()
            .map(|(i, c)| Token {
                range: i..i + c.len_utf8(),
                kind: TokenKind::Word,
            })
            .collect();
        assert_eq!(for_tokens(text, &tokens), ["yín", "háng", "yīn", "yuè"]);
    }

    #[test]
    fn no_duplicate_latin_punctuation_or_line_breaks() {
        let text = "你好，Alex!\n👋2026 音乐";
        let tokens = tokenize(text, Some("zh"));
        let readings = for_tokens(text, &tokens);
        assert_eq!(readings.len(), tokens.len());
        let words: Vec<_> = tokens
            .iter()
            .zip(readings)
            .filter(|(_, s)| !s.is_empty())
            .map(|(token, s)| (&text[token.range.clone()], s))
            .collect();
        assert_eq!(
            words,
            [("你好", "nǐ hǎo".into()), ("音乐", "yīn yuè".into())]
        );
        assert!(for_tokens("", &[]).is_empty());
    }
}
