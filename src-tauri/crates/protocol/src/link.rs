//! Links a program on a Host asks to open (`term.open-url`, capability
//! [`crate::cap::TERM_OPEN_URL`]): the one check the helper, the Daemon and the Desktop all
//! apply. Only a plain `http`/`https` URL with a host passes; everything else (`file:`,
//! `javascript:`, custom handlers, anything a shell or an opener could read as more than one
//! word) is refused before it travels and again before it is opened.

/// The longest URL that is opened, in bytes.
pub const URL_MAX_BYTES: usize = 4096;

/// Why [`checked_url`] refused a URL. The text is what the helper prints.
pub const NOT_HTTP: &str = "only http and https links are opened";

/// `url` if it is an `http`/`https` URL that names a host, at most [`URL_MAX_BYTES`] long,
/// without whitespace, control characters, quotes, angle brackets, backslashes or backticks.
pub fn checked_url(url: &str) -> Result<&str, &'static str> {
    if url.is_empty() || url.len() > URL_MAX_BYTES {
        return Err("the link is empty or too long");
    }
    let lower = url.get(..8).unwrap_or(url).to_ascii_lowercase();
    let rest = if lower.starts_with("https://") {
        &url[8..]
    } else if lower.starts_with("http://") {
        &url[7..]
    } else {
        return Err(NOT_HTTP);
    };
    if rest.is_empty() || rest.starts_with(['/', '?', '#', '@', ':']) {
        return Err("the link names no host");
    }
    if url
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '"' | '<' | '>' | '\\' | '`'))
    {
        return Err("the link has characters a link cannot have");
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_and_https_with_a_host_pass() {
        for ok in [
            "https://example.com",
            "https://example.com/x",
            "http://localhost:8080/cb?code=abc&state=d%20e#frag",
            "HTTPS://Example.com/",
            "https://claude.ai/oauth/authorize?code=true&client_id=9d1c&scope=a+b",
            "https://[::1]:3000/",
            "https://bücher.example/ä",
        ] {
            assert_eq!(checked_url(ok), Ok(ok), "{ok}");
        }
    }

    #[test]
    fn everything_else_is_refused() {
        for bad in [
            "",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "ftp://example.com/",
            "mailto:a@b.c",
            "vscode://file/x",
            "example.com",
            "https://",
            "https:///etc/passwd",
            "https://?x",
            "https://#x",
            "http:/example.com",
            " https://example.com",
            "https://example.com/a b",
            "https://example.com/\n",
            "https://example.com/\u{7f}",
            "https://example.com/\"x",
            "https://example.com/<x>",
            "https://example.com/\\x",
            "https://example.com/`x`",
            "https://example.com/\u{2028}",
        ] {
            assert!(checked_url(bad).is_err(), "{bad:?}");
        }
        assert_eq!(checked_url("file:///etc/passwd"), Err(NOT_HTTP));
        let long = format!("https://example.com/{}", "a".repeat(URL_MAX_BYTES));
        assert!(checked_url(&long).is_err());
        let edge = format!("https://e.com/{}", "a".repeat(URL_MAX_BYTES - 14));
        assert_eq!(edge.len(), URL_MAX_BYTES);
        assert!(checked_url(&edge).is_ok());
        // Not a char boundary at byte 8: no panic.
        assert!(checked_url("ab\u{e4}\u{e4}\u{e4}\u{e4}").is_err());
    }
}
