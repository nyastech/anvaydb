//! Finds JSON numbers that parsing would round, so they can be refused instead
//! of being stored as a different value.

use serde_json::Number;

/// A number's sign, significant digits and power of ten, without redundant zeros.
fn normalize(token: &str) -> Option<(bool, String, i64)> {
    let (negative, rest) = token.strip_prefix('-').map_or((false, token), |rest| (true, rest));
    let (mantissa, exponent) = rest.split_once(['e', 'E']).unwrap_or((rest, "0"));
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = format!("{whole}{fraction}");
    let significant = digits.trim_end_matches('0');
    let dropped = i64::try_from(digits.len() - significant.len()).ok()?;
    let significant = significant.trim_start_matches('0');
    if significant.is_empty() {
        return Some((negative, String::new(), 0));
    }
    let scale = i64::try_from(fraction.len()).ok()?;
    let power = exponent.parse::<i64>().ok()?.checked_sub(scale)?.checked_add(dropped)?;
    Some((negative, significant.to_owned(), power))
}

fn is_exact(token: &str) -> bool {
    serde_json::from_str::<Number>(token).is_ok_and(|parsed| {
        let original = normalize(token);
        original.is_some() && original == normalize(&parsed.to_string())
    })
}

/// True if every number in `json` keeps its exact value. `json` must already
/// have parsed successfully.
pub fn all_exact(json: &[u8]) -> bool {
    let (mut in_string, mut escaped) = (false, false);
    let mut token = String::new();
    // The trailing space ends a number at the very end of the input.
    for &byte in json.iter().chain(b" ") {
        if in_string {
            in_string = escaped || byte != b'"';
            escaped = !escaped && byte == b'\\';
            continue;
        }
        let starts = byte == b'-' || byte.is_ascii_digit();
        if starts || (!token.is_empty() && matches!(byte, b'+' | b'.' | b'e' | b'E')) {
            token.push(char::from(byte));
            continue;
        }
        if !token.is_empty() && !is_exact(&token) {
            return false;
        }
        token.clear();
        in_string = byte == b'"';
    }
    true
}

#[cfg(test)]
mod tests {
    use super::all_exact;

    #[test]
    fn exact_numbers_are_accepted() {
        for json in [
            "0",
            "-0",
            "-0.0",
            "1.50",
            "1e3",
            "1E+2",
            "0.1",
            "12.0e-1",
            "-7",
            "18446744073709551615",
            "-9223372036854775808",
            "0.30000000000000004",
            "1.7976931348623157e308",
            r#"{"a":[1,2.5],"b":"18446744073709551617 \" 1.00000000000000000001"}"#,
        ] {
            assert!(all_exact(json.as_bytes()), "{json}");
        }
    }

    #[test]
    fn rounded_numbers_are_refused() {
        for json in [
            "18446744073709551617",
            "[1,18446744073709551617]",
            r#"{"a\"":-9223372036854775809}"#,
            "0.1000000000000000055",
            "1.00000000000000000001",
            "1e-400",
        ] {
            assert!(!all_exact(json.as_bytes()), "{json}");
        }
    }
}
