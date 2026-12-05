//! Domain name normalisation shared by every source parser.

/// Normalises one list entry to a bare lowercase domain, or `None` if it is not one.
///
/// Accepts plain domains plus the decorations that show up in public lists: URL schemes,
/// paths, ports, a leading `www.`, adblock `||domain^`, wildcard `*.domain`, a trailing root
/// dot, and trailing columns or comments after whitespace or a comma.
pub fn normalize(raw: &str) -> Option<String> {
    let token = raw
        .trim()
        .split(|c: char| c.is_whitespace() || c == ',')
        .next()?;
    let mut s = token.to_ascii_lowercase();

    for prefix in ["http://", "https://", "||", "*."] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest.to_owned();
        }
    }
    if let Some(end) = s.find(['/', ':', '^']) {
        s.truncate(end);
    }
    if s.ends_with('.') {
        s.pop();
    }
    if let Some(rest) = s.strip_prefix("www.") {
        s = rest.to_owned();
    }

    is_valid(&s).then_some(s)
}

/// Hostname syntax check: 2+ labels of `[a-z0-9_-]`, each 1..=63 bytes, no leading or trailing
/// hyphen, total <= 253 bytes, and a TLD starting with a letter (rejects IPv4 addresses).
fn is_valid(s: &str) -> bool {
    if s.is_empty() || s.len() > 253 {
        return false;
    }
    let mut labels = 0;
    for label in s.split('.') {
        let bytes = label.as_bytes();
        if bytes.is_empty()
            || bytes.len() > 63
            || bytes[0] == b'-'
            || bytes[bytes.len() - 1] == b'-'
            || !bytes
                .iter()
                .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
        {
            return false;
        }
        labels += 1;
    }
    labels >= 2 && tld(s).as_bytes()[0].is_ascii_alphabetic()
}

/// Last label of a normalised domain.
pub fn tld(domain: &str) -> &str {
    domain.rsplit('.').next().unwrap_or(domain)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_list_decorations() {
        let cases = [
            ("Example.COM", "example.com"),
            ("  https://www.example.com:8443/path?q=1 ", "example.com"),
            ("||ads.example.org^", "ads.example.org"),
            ("*.example.net", "example.net"),
            ("example.io.", "example.io"),
            ("example.com,2026-12-01,foo", "example.com"),
            ("example.com # inline comment", "example.com"),
            ("xn--fiqs8s.xn--55qx5d", "xn--fiqs8s.xn--55qx5d"),
        ];
        for (input, want) in cases {
            assert_eq!(normalize(input).as_deref(), Some(want), "input {input:?}");
        }
    }

    #[test]
    fn rejects_non_domains() {
        for input in [
            "",
            "localhost",
            "0.0.0.0",
            "192.168.1.1",
            "-bad.com",
            "bad-.com",
            "a..b.com",
            "exa mple.com",
            "例子.com",
            &format!("{}.com", "a".repeat(64)),
        ] {
            assert_eq!(normalize(input), None, "input {input:?}");
        }
    }

    #[test]
    fn tld_is_last_label() {
        assert_eq!(tld("a.b.co.uk"), "uk");
    }
}
