//! Splits text into the words that are indexed and searched. A change here needs
//! a new analyzer version, since old and new words would not match.

use frostem::{Algorithm, Stemmer};
use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::is_combining_mark;
use unicode_segmentation::UnicodeSegmentation;

/// Longer runs are encoded data, not words anyone searches for.
const MAX_WORD_BYTES: usize = 256;

/// The words of one text, in order.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Words {
    /// As written, apart from case and character variants. Names such as
    /// `atlas.example` appear whole and in parts.
    pub exact: Vec<String>,
    /// English root forms of the plain words.
    pub roots: Vec<String>,
}

/// Marks belong to the letter before them. Hindi vowel signs and joined
/// consonants would fall apart without this.
fn in_word(char: char) -> bool {
    char.is_alphanumeric() || is_combining_mark(char)
}

/// Invisible hints on how to join letters. The same word is typed with and
/// without them.
const fn is_joiner(char: char) -> bool {
    matches!(char, '\u{200c}' | '\u{200d}' | '\u{ad}')
}

fn fold(text: &str) -> String {
    let lower: String = text.nfkc().filter(|char| !is_joiner(*char)).collect();
    // Lower-casing can produce sequences that have a composed form.
    lower.to_lowercase().nfkc().collect()
}

/// Splits `text` the same way for an event and for a query.
#[must_use]
pub fn split(text: &str) -> Words {
    let stemmer = Stemmer::new(Algorithm::English);
    let mut words = Words::default();
    for chunk in fold(text).split_whitespace() {
        let whole = chunk.trim_matches(|char| !in_word(char));
        if whole.contains(|char| !in_word(char)) && whole.len() <= MAX_WORD_BYTES {
            words.exact.push(whole.to_owned());
        }
        // Scripts without spaces, such as Chinese, still need splitting here.
        let parts = whole.split(|char| !in_word(char)).flat_map(str::unicode_words);
        for part in parts.filter(|part| part.len() <= MAX_WORD_BYTES) {
            if part.bytes().all(|byte| byte.is_ascii_alphabetic()) {
                words.roots.push(stemmer.stem(part).into_owned());
            }
            words.exact.push(part.to_owned());
        }
    }
    words
}

#[cfg(test)]
mod tests {
    use super::split;

    fn exact(text: &str) -> Vec<String> {
        split(text).exact
    }

    #[test]
    fn names_are_found_whole_and_in_parts() {
        assert_eq!(
            exact("See atlas.example, now!"),
            ["see", "atlas.example", "atlas", "example", "now"]
        );
        assert_eq!(exact("(demo-review-001)"), ["demo-review-001", "demo", "review", "001"]);
        let id = "0197a3f2-5a4e-7c11-8f00-1234567890ab";
        assert_eq!(exact(id)[0], id);
        assert_eq!(exact("  -- ... !?  "), Vec::<String>::new());
    }

    #[test]
    fn case_and_character_variants_do_not_matter() {
        assert_eq!(exact("ＡＴＬＡＳ Straße ﬁle CAFÉ"), exact("atlas straße file cafe\u{301}"));
        assert_eq!(exact("İstanbul"), exact("i\u{307}stanbul"));
    }

    #[test]
    fn hindi_words_stay_whole() {
        assert_eq!(exact("यह निर्देशिका सूची है।"), ["यह", "निर्देशिका", "सूची", "है"]);
        // The same word with and without a joining hint.
        assert_eq!(exact("क्\u{200d}ष"), exact("क्ष"));
        assert_eq!(split("निर्देशिका सूची").roots, Vec::<String>::new());
    }

    #[test]
    fn scripts_without_spaces_are_split() {
        assert!(exact("目录列表").len() > 1);
    }

    #[test]
    fn english_forms_share_a_root() {
        let root = |word| split(word).roots;
        assert_eq!(root("rejected"), root("Reject"));
        assert_eq!(root("listings"), root("listing"));
        assert_ne!(root("reject"), root("accept"));
        assert_eq!(root("key7"), Vec::<String>::new());
    }

    #[test]
    fn encoded_data_is_left_out_without_hiding_the_words_around_it() {
        let text = format!("before {} after", "a".repeat(100_000));
        assert_eq!(exact(&text), ["before", "after"]);
    }
}
