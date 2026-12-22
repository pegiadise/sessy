//! The words of a search, looked for all at once: a prompt pasted into the
//! search box has hundreds, and looking for each in turn, again after every
//! hit, takes seconds in a long conversation.

use aho_corasick::{AhoCorasick, MatchKind};

/// Search words, folded (see `fold`).
pub struct Terms(Option<AhoCorasick>);

impl Terms {
    pub fn new<S: AsRef<str>>(terms: &[S]) -> Self {
        let mut words: Vec<&str> = terms.iter().map(AsRef::as_ref).filter(|t| !t.is_empty()).collect();
        words.sort_unstable();
        words.dedup();
        if words.is_empty() {
            return Self(None);
        }
        Self(AhoCorasick::builder().match_kind(MatchKind::LeftmostLongest).build(words).ok())
    }

    /// Whether any of them is in `folded` (as `fold_spaced` gives it).
    pub fn are_in(&self, folded: &str) -> bool {
        self.0.as_ref().is_some_and(|words| words.is_match(folded))
    }

    /// Byte ranges of `text` where they occur, ignoring case, accents and how
    /// wide the gaps are; the earliest first, the longest where two start
    /// together, none overlapping.
    pub fn hits(&self, text: &str) -> Vec<(usize, usize)> {
        let Some(words) = &self.0 else {
            return Vec::new();
        };
        let (folded, origin) = crate::fold::fold_spaced_with_origin(text);
        let mut hits: Vec<(usize, usize)> = Vec::new();
        for m in words.find_iter(&folded) {
            let (start, end) = (origin[m.start()], origin[m.end()]);
            // (One char can fold to several, and hits be in the same one.)
            if start < end && hits.last().is_none_or(|last| start >= last.1) {
                hits.push((start, end));
            }
        }
        hits
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn marked(text: &str, terms: &[&str]) -> Vec<String> {
        Terms::new(terms).hits(text).into_iter().map(|(a, b)| text[a..b].to_string()).collect()
    }

    #[test]
    fn hits_are_the_earliest_then_the_longest() {
        assert_eq!(marked("Release the releases", &["release", "releases"]), ["Release", "releases"]);
        assert_eq!(marked("abcd", &["bc", "abc", "cd"]), ["abc"]);
        assert_eq!(marked("Οδός Café", &["οδοσ", "cafe"]), ["Οδός", "Café"]);
        assert!(marked("nothing", &["", "x"]).is_empty());
        assert!(marked("nothing", &[]).is_empty());
    }

    #[test]
    fn gaps_of_any_width_match() {
        assert_eq!(marked("name\tsize", &["name size"]), ["name\tsize"]);
        assert_eq!(marked("let  x   = 1", &["x = 1"]), ["x   = 1"]);
        assert_eq!(marked("a  b", &["a"]), ["a"], "not the gap after it");
    }

    #[test]
    fn a_long_pasted_search_is_quick() {
        let words: Vec<String> = (0..3000).map(|i| format!("word{}", i % 1500)).collect();
        let text = words.join(" ").repeat(4);
        let start = std::time::Instant::now();
        assert_eq!(Terms::new(&words).hits(&text).len(), 12_000);
        assert!(start.elapsed().as_secs() < 5, "took {:?}", start.elapsed());
    }
}
