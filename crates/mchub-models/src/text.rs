//! Text helpers that work for every language.

/// Removes an ASCII `prefix` from the start of `text`, ignoring case. Unlike slicing by length,
/// this cannot cut a multi-byte character in half.
pub fn strip_prefix_ci<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let (head, rest) = text.split_at_checked(prefix.len())?;
    head.eq_ignore_ascii_case(prefix).then_some(rest)
}

#[cfg(test)]
mod tests {
    use super::strip_prefix_ci;

    #[test]
    fn strips_ascii_prefixes_in_any_case() {
        assert_eq!(strip_prefix_ci("HTTPS://a.b", "https://"), Some("a.b"));
        assert_eq!(strip_prefix_ci("https://", "https://"), Some(""));
        assert_eq!(strip_prefix_ci("http://a.b", "https://"), None);
        assert_eq!(strip_prefix_ci("", "https://"), None);
    }

    #[test]
    fn never_cuts_inside_a_character() {
        // Byte 8 is the second half of the first "é", byte 9 the second half of the "и".
        assert_eq!(strip_prefix_ci("http://été.fr", "https://"), None);
        assert_eq!(strip_prefix_ci("http://été.fr", "http://"), Some("été.fr"));
        assert_eq!(strip_prefix_ci("Гостиная ТВ", "jellyfin "), None);
    }
}
