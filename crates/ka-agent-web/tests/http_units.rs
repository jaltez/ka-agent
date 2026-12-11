//! Unit tests for the web crate's pure helpers: escaping and URL decoding.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use ka_agent_web::{escape_html, url_decode};

#[test]
fn escape_html_neutralizes_every_dangerous_char() {
    assert_eq!(
        escape_html("<script>alert('x')</script>"),
        "&lt;script&gt;alert(&#x27;x&#x27;)&lt;/script&gt;"
    );
    assert_eq!(
        escape_html(r#"<img src=x onerror="a">"#),
        "&lt;img src=x onerror=&quot;a&quot;&gt;"
    );
    // `&` is escaped first, so entity output is never double-escaped back.
    assert_eq!(escape_html("a & b"), "a &amp; b");
    assert_eq!(escape_html("&lt;"), "&amp;lt;");
    assert_eq!(escape_html(""), "");
    assert_eq!(escape_html("plain text"), "plain text");
}

#[test]
fn url_decode_handles_percent_plus_and_malformed_input() {
    assert_eq!(url_decode("a+b"), "a b");
    assert_eq!(url_decode("a%20b"), "a b");
    assert_eq!(url_decode("%3Cscript%3E"), "<script>");
    assert_eq!(url_decode("plain"), "plain");
    assert_eq!(url_decode(""), "");
    // Malformed escapes must never panic: the raw `%` survives.
    assert_eq!(url_decode("%zz"), "%zz");
    assert_eq!(url_decode("%"), "%");
    assert_eq!(url_decode("%2"), "%2");
    assert_eq!(url_decode("id=1&decision=y"), "id=1&decision=y");
    // Multi-byte UTF-8 survives the byte round-trip (the old
    // char-by-char decoder mangled it).
    assert_eq!(url_decode("%C3%A9"), "é");
}

/// The panel's pages act only through `ka_agent_channels::ops`: no page
/// function reads the runtime or the state store directly, so the same
/// operation serves the panel, `/op` and `/v1/op`.
#[test]
fn pages_make_no_direct_runtime_or_store_calls() {
    for (name, source) in [
        ("pages.rs", include_str!("../src/pages.rs")),
        (
            "pages_accounts.rs",
            include_str!("../src/pages_accounts.rs"),
        ),
    ] {
        // The unit tests may build fixtures; production code may not.
        let production = source.split("#[cfg(test)]").next().unwrap_or(source);
        for (line_no, line) in production.lines().enumerate() {
            let code = line.trim_start();
            if code.starts_with("//") {
                continue;
            }
            assert!(
                !code.contains("runtime.") && !code.contains("store."),
                "{name}:{} reaches past the operations: {line}",
                line_no + 1
            );
        }
    }
}
