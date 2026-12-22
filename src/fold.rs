//! Search compares text folded: lowercased, with the accents of Latin and
//! Greek letters dropped (é → e, ç → c, ά → α, ΐ → ι) and final sigma
//! written as sigma, so "οδος" finds "Οδός" and "cafe" finds "Café".
//! Other scripts are only lowercased: there an accent can make a different
//! letter (Cyrillic й is not и). Letters written in parts (и + a breve, as
//! macOS file names have them) are put together first.

use std::collections::HashMap;
use std::sync::OnceLock;
use unicode_normalization::char::canonical_combining_class;
use unicode_normalization::UnicodeNormalization;

/// Accents left as separate characters (e + U+0301) are dropped too.
fn is_accent(c: char) -> bool {
    ('\u{0300}'..='\u{036F}').contains(&c)
}

/// Latin and Greek letters, where an accent is just an accent.
fn accent_folds(c: char) -> bool {
    matches!(c as u32, 0x00C0..=0x024F | 0x0370..=0x03FF | 0x1E00..=0x1FFF)
}

/// Append `c`, folded, to `out`.
pub fn push_folded(c: char, out: &mut String) {
    if c.is_ascii() {
        out.push(c.to_ascii_lowercase());
        return;
    }
    for lc in c.to_lowercase() {
        if is_accent(lc) {
            continue;
        }
        if lc == 'ς' {
            out.push('σ');
        } else if accent_folds(lc) {
            unicode_normalization::char::decompose_canonical(lc, |d| {
                if !is_accent(d) {
                    out.push(d);
                }
            });
        } else {
            out.push(lc);
        }
    }
}

/// Whether `c` can be part of the letter before it: an accent of any kind,
/// or a later part of a Hangul syllable.
fn joins_previous(c: char) -> bool {
    !c.is_ascii() && (matches!(c, '\u{1160}'..='\u{11FF}') || canonical_combining_class(c) != 0)
}

/// Give `f` the letters of `s` with what belongs to them: where each starts,
/// and its chars, put together where there's one char for them.
fn for_each_letter(s: &str, f: &mut dyn FnMut(usize, char)) {
    let mut chars = s.char_indices().peekable();
    while let Some((start, c)) = chars.next() {
        if chars.peek().is_none_or(|&(_, next)| !joins_previous(next)) {
            f(start, c);
            continue;
        }
        let mut end = start + c.len_utf8();
        while let Some((at, next)) = chars.next_if(|&(_, next)| joins_previous(next)) {
            end = at + next.len_utf8();
        }
        for whole in s[start..end].nfc() {
            f(start, whole);
        }
    }
}

/// `s` folded.
pub fn fold(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    fold_into(s, &mut out);
    out
}

/// Append `s`, folded, to `out`.
pub fn fold_into(s: &str, out: &mut String) {
    if s.is_ascii() {
        let from = out.len();
        out.push_str(s);
        out[from..].make_ascii_lowercase();
        return;
    }
    out.reserve(s.len());
    for_each_letter(s, &mut |_, c| push_folded(c, out));
}

/// `s` folded, and for each byte of the result (plus one past its end) the
/// byte offset in `s` of the char it came from.
pub fn fold_with_origin(s: &str) -> (String, Vec<usize>) {
    let mut out = String::with_capacity(s.len());
    let mut origin = Vec::with_capacity(s.len() + 1);
    for_each_letter(s, &mut |start, c| {
        push_folded(c, &mut out);
        origin.resize(out.len(), start);
    });
    origin.push(s.len());
    (out, origin)
}

/// `s` folded, with each run of spaces and tabs as one space: what's found
/// in a conversation by eye ("name size" in a table) is found by typing it.
pub fn fold_spaced(s: &str) -> String {
    if !s.contains('\t') && !s.contains("  ") {
        return fold(s);
    }
    fold_spaced_with_origin(s).0
}

/// `fold_spaced`, with what `fold_with_origin` gives.
pub fn fold_spaced_with_origin(s: &str) -> (String, Vec<usize>) {
    let (folded, origin) = fold_with_origin(s);
    if !folded.contains('\t') && !folded.contains("  ") {
        return (folded, origin);
    }
    let mut out = String::with_capacity(folded.len());
    let mut from = Vec::with_capacity(origin.len());
    let mut in_gap = false;
    for (at, c) in folded.char_indices() {
        let gap = c == ' ' || c == '\t';
        if !(gap && in_gap) {
            out.push(if gap { ' ' } else { c });
            from.extend(&origin[at..at + c.len_utf8()]);
        }
        in_gap = gap;
    }
    from.push(s.len());
    (out, from)
}

/// A regex matching `folded` (folded text) wherever the original has any
/// case or accents: each letter that accented ones fold to stands for all
/// of them, and may carry separate accent marks.
pub fn unfolding_pattern(folded: &str) -> String {
    let variants = variants();
    let mut pattern = String::with_capacity(folded.len() * 2);
    for c in folded.chars() {
        match variants.get(&c) {
            Some(more) => {
                pattern.push_str("(?:[");
                pattern.push_str(&regex::escape(&c.to_string()));
                for v in more {
                    pattern.push_str(&regex::escape(&v.to_string()));
                }
                pattern.push_str("][\\x{300}-\\x{36F}]*)");
            }
            None => {
                let whole = c.to_string();
                let parts: String = whole.nfd().collect();
                if parts == whole {
                    pattern.push_str(&regex::escape(&whole));
                } else {
                    pattern.push_str(&format!("(?:{}|{})", regex::escape(&whole), regex::escape(&parts)));
                }
            }
        }
    }
    pattern
}

/// For each folded letter, the other letters that fold to it.
fn variants() -> &'static HashMap<char, Vec<char>> {
    static VARIANTS: OnceLock<HashMap<char, Vec<char>>> = OnceLock::new();
    VARIANTS.get_or_init(|| {
        let mut map: HashMap<char, Vec<char>> = HashMap::new();
        let ranges = [0x00C0..=0x024F, 0x0370..=0x03FF, 0x1E00..=0x1FFF];
        for c in ranges.into_iter().flatten().filter_map(char::from_u32) {
            let folded = fold(&c.to_string());
            let mut chars = folded.chars();
            if let (Some(f), None) = (chars.next(), chars.next()) {
                // Capitals too: case-insensitive matching doesn't take `i`
                // to İ, or ϒ to ϓ and ϔ.
                if f != c {
                    map.entry(f).or_default().push(c);
                }
            }
        }
        map
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folds_case_accents_and_final_sigma() {
        assert_eq!(fold("Οδός ΟΔΟΣ Café NAÏVE"), "οδοσ οδοσ cafe naive");
        assert_eq!(fold("ΐ ϋ Ώ"), "ι υ ω");
        assert_eq!(fold("e\u{301}te"), "ete", "separate accent marks too");
        assert_eq!(fold("İstanbul"), "istanbul");
        assert_eq!(fold("ЙОД"), "йод", "Cyrillic keeps its letters");
        assert_eq!(fold("नमस्ते"), "नमस्ते", "and so does Devanagari");
        assert_eq!(fold("plain ASCII"), "plain ascii");
    }

    #[test]
    fn letters_in_parts_fold_like_whole_ones() {
        for word in ["йод", "한글", "ガイド", "Ελλάδα", "Übergröße", "ệ"] {
            let parts: String = word.nfd().collect();
            assert_eq!(fold(&parts), fold(word), "{}", word);
            let (folded, origin) = fold_with_origin(&parts);
            assert_eq!(folded, fold(word));
            assert_eq!(origin.len(), folded.len() + 1);
            assert!(origin.iter().all(|&i| parts.is_char_boundary(i)));
            let pattern = format!("(?i)^{}$", unfolding_pattern(&folded));
            let re = regex::Regex::new(&pattern).unwrap();
            assert!(re.is_match(&parts) && re.is_match(word), "{}", word);
        }
        // Accents with no letter before them.
        assert_eq!(fold("\u{301}a"), "a");
    }

    #[test]
    fn origin_maps_each_folded_byte_back() {
        let (folded, origin) = fold_with_origin("Αθήνα é");
        assert_eq!(folded, "αθηνα e");
        assert_eq!(origin.len(), folded.len() + 1);
        // "η" (2 bytes) comes from "ή" at byte 4.
        assert_eq!(&origin[4..6], &[4, 4]);
        assert_eq!(*origin.last().unwrap(), "Αθήνα é".len());
    }

    #[test]
    fn unfolding_pattern_matches_the_written_forms() {
        let re = regex::RegexBuilder::new(&unfolding_pattern(&fold("Οδός Café")))
            .case_insensitive(true)
            .build()
            .unwrap();
        for written in ["Οδός Café", "ΟΔΟΣ CAFE", "οδος cafe\u{301}"] {
            assert!(re.is_match(written), "{}", written);
        }
        assert!(!re.is_match("οδοι cafe"));
        let re = regex::RegexBuilder::new(&unfolding_pattern(&fold("istanbul")))
            .case_insensitive(true)
            .build()
            .unwrap();
        assert!(re.is_match("İstanbul"), "capitals that don't lowercase to their letter");
    }
}
