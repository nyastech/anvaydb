//! Limits how much memory one body can take once decoded.

/// Objects and arrays one body may hold. Each needs its own memory, up to about
/// 100 times its size as text, so many tiny ones would take far more than the body.
pub const MAX_CONTAINERS: usize = 10_000;

/// Counts the objects and arrays in `json`. Text that is not valid JSON is
/// counted correctly up to the first error, which is as far as it is decoded.
pub fn count(json: &[u8]) -> usize {
    let (mut found, mut in_string, mut escaped) = (0, false, false);
    for &byte in json {
        if in_string {
            in_string = escaped || byte != b'"';
            escaped = !escaped && byte == b'\\';
        } else {
            found += usize::from(matches!(byte, b'{' | b'['));
            in_string = byte == b'"';
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::count;

    #[test]
    fn only_brackets_outside_strings_count() {
        for (json, expected) in [
            ("", 0),
            ("7", 0),
            ("[]", 1),
            (r#"[{},[{"a":[1,2]}]]"#, 5),
            (r#"{"[{":"\"[{\\","b":[]}"#, 2),
        ] {
            assert_eq!(count(json.as_bytes()), expected, "{json}");
        }
    }
}
