//! A whole string checked as one web address, by the same rules the
//! scanner applies to a link in text: what a PDF's link annotation names
//! before anyone may open it (docs/guidelines/text.md T4, T6;
//! docs/guidelines/app.md F2).

use reqwest::Url;

use super::accept;

/// The parsed address and its ASCII host when all of `text` is one `http`
/// or `https` address the scanner accepts as written: the scanner's own
/// check over the whole string, whose accepted range must be all of it, so
/// nothing hidden, no credentials, one host spelled one way, and nothing
/// the scanner would trim (a trailing period, an unbalanced bracket).
/// Anything else is `None`.
pub(crate) fn web_address(text: &str) -> Option<(Url, String)> {
    if text.is_empty()
        || text.len() > super::super::MAX_TEXT_BYTES
        || text.chars().any(char::is_whitespace)
    {
        return None;
    }
    let found = accept(text, 0..text.len(), 0, 0)?;
    (found.bytes == (0..text.len())).then_some((found.url, found.host))
}

#[cfg(test)]
mod tests {
    use super::web_address;

    #[test]
    fn only_a_whole_plain_web_address() {
        let host = |text: &str| web_address(text).map(|(_, host)| host);
        assert_eq!(
            host("https://example.com/a?b=c#d"),
            Some("example.com".into())
        );
        assert_eq!(host("HTTP://Example.COM:8080/"), Some("example.com".into()));
        for refused in [
            "",
            "javascript:alert(1)",
            "mailto:someone@example.com",
            "file:///etc/passwd",
            "https://user:pass@example.com/",
            "https://example.com/ two",
            "https://exa\u{200b}mple.com/",
            "https://example.com\\@evil.com/",
            "https:///nohost",
            "https://example.com:99999/",
            "https://example.com/<script>",
            "https://example.com/.",
            "https://example.com/a)",
            "(https://example.com/a",
        ] {
            assert_eq!(host(refused), None, "{refused:?}");
        }
    }
}
