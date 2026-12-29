//! The Telegram channel (SEED.md §5): Bot API long polling in, throttled
//! messages + approval keyboards out. Final answers and notices render a
//! safe HTML subset (`ka_agent_core::markdown`, everything escaped first) with a
//! plain-text fallback; router replies and approval cards stay plain.

//! Split from telegram.rs (moves only).

pub(crate) mod channel;
pub(crate) mod client;
pub(crate) mod media;
pub(crate) mod surface;

pub use channel::{AuthFailure, TelegramChannel, TelegramConfig};
pub(crate) use client::TelegramClient;
pub use client::telegram_get_me;
pub use surface::TelegramSurface;

use std::error::Error as _;
use std::time::Duration;

use serde_json::Value;
use thiserror::Error;
const POLL_TIMEOUT_SECS: u64 = 25;
const POLL_HTTP_TIMEOUT: Duration = Duration::from_secs(40);
/// Media uploads (`sendPhoto`/`sendDocument`) get their own timeout: the
/// tool cap is 50 MB, which does not fit 40 s over a slow upstream link.
const MEDIA_HTTP_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const TYPING_INTERVAL: Duration = Duration::from_secs(4);
const NOTE_EDIT_INTERVAL_MS: i64 = 3_000;
const SEND_SPACING_MS: i64 = 1_000;
const UNAUTHORIZED_NOTE_SECS: i64 = 60;
const START_REPLY_INTERVAL_MS: i64 = 60 * 60 * 1000;
const MAX_MESSAGE_CHARS: usize = 4096;
const START_REPLY: &str = "This is a private assistant. If you are its owner, run `ka-agent pair telegram` on your computer and send the code here.";

/// The bot's "What can this bot do?" text (`setMyDescription`, ≤ 512
/// chars) — the empty-chat screen before the first message.
pub(crate) const BOT_DESCRIPTION: &str = "Ka Agent — a resident personal assistant. \
This private chat answers its paired operator; run `ka-agent pair telegram` \
on your computer to pair.";
/// The chat-list blurb (`setMyShortDescription`, ≤ 120 chars).
pub(crate) const BOT_SHORT_DESCRIPTION: &str = "Resident personal assistant daemon";

#[derive(Debug, Error)]
pub(crate) enum ChannelError {
    #[error("telegram api: {description}")]
    Api {
        description: String,
        /// Bot API `error_code`: 429 is flood control (retry), 400/404 mean
        /// the method itself is unavailable.
        error_code: Option<i64>,
        /// `parameters.retry_after` (seconds) on a 429 answer.
        retry_after: Option<i64>,
    },
    /// A transport failure. The request URL is `/bot<token>/<method>`, and
    /// this error reaches the journal, `status` and a doctor bundle: it is
    /// built masked ([`TelegramClient::http`]), never through `?`.
    #[error("telegram http: {0}")]
    Http(HttpError),
}

/// A `reqwest::Error` as text — its own message, then each cause — with
/// the bot token masked wherever it appears, and whether the request may
/// have reached the API before the transport failed.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct HttpError {
    text: String,
    may_have_posted: bool,
}

impl HttpError {
    fn new(source: reqwest::Error, token: &str) -> Self {
        // Connect/DNS and builder failures never delivered the call: any
        // error after the request went out (a timeout, a dropped answer, a
        // response-body failure) may have been applied, so it is ambiguous.
        let may_have_posted = !(source.is_connect() || source.is_builder());
        let mut text = source.to_string();
        let mut cause = source.source();
        while let Some(c) = cause {
            text.push_str(": ");
            text.push_str(&c.to_string());
            cause = c.source();
        }
        Self {
            text: if token.is_empty() {
                text
            } else {
                text.replace(token, "<redacted>")
            },
            may_have_posted,
        }
    }

    pub(crate) fn may_have_posted(&self) -> bool {
        self.may_have_posted
    }
}

impl std::fmt::Display for HttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

impl ChannelError {
    fn api(description: impl Into<String>) -> Self {
        Self::Api {
            description: description.into(),
            error_code: None,
            retry_after: None,
        }
    }

    /// One Bot API `{ok:false,…}` answer, keeping the fields a caller needs
    /// to tell a transient refusal (429) from a missing method (404).
    fn from_api_answer(v: &Value) -> Self {
        Self::Api {
            description: v["description"]
                .as_str()
                .unwrap_or("unknown api error")
                .to_string(),
            error_code: v["error_code"].as_i64(),
            retry_after: v["parameters"]["retry_after"].as_i64(),
        }
    }

    /// The Bot API refused the markup itself (`can't parse entities`, a
    /// 400): the one answer that makes a plain-text resend the HTML's
    /// fault. A 5xx, a 429 the retry did not clear, any other code is the
    /// API's trouble and is reported as what it is.
    pub(crate) fn is_parse_refusal(&self) -> bool {
        matches!(self, Self::Api { description, .. } if description.contains("can't parse entities"))
    }

    /// The refusal as the journal names it: a Bot API answer with its code
    /// (`500: Internal Server Error`), a transport failure as its
    /// `Display` text.
    pub(crate) fn coded(&self) -> String {
        match self {
            Self::Api {
                description,
                error_code: Some(code),
                ..
            } => format!("{code}: {description}"),
            _ => self.to_string(),
        }
    }

    /// Whether the call may have reached the Bot API and been acted on.
    /// Only a transport failure after the request went out is ambiguous;
    /// an API error answer, or a connect/builder/body failure, is safe to
    /// retry.
    pub(crate) fn may_have_posted(&self) -> bool {
        match self {
            Self::Api { .. } => false,
            Self::Http(e) => e.may_have_posted(),
        }
    }

    /// Bad-token failures: Telegram answers 401/404 with these descriptions.
    pub(crate) fn is_auth_failure(&self) -> bool {
        match self {
            Self::Api {
                description,
                error_code,
                ..
            } => {
                matches!(error_code, Some(401) | Some(404))
                    || description.contains("Unauthorized")
                    || description.contains("Not Found")
                    || description.contains("401")
                    || description.contains("404")
            }
            Self::Http(_) => false,
        }
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// One final chunk as a message of its own. The runtime splits an answer
/// at paragraph boundaries, which can fall inside a code block: `open`
/// says whether the chunk before left one open, and this chunk then starts
/// inside it — it opens the block again, so the renderer keeps its lines
/// code. A block this chunk leaves open is the renderer's to close (it
/// takes a fence nobody closes to the end of the text): nothing is added
/// to what the model wrote. Returns the text to send and whether a block
/// is open after it.
pub(crate) fn balance_fences(text: &str, open: bool) -> (String, bool) {
    // Fence lines, as the renderer reads them: a ``` in running text is
    // no fence.
    let fences = text
        .lines()
        .filter(|line| line.trim_start().starts_with("```"))
        .count();
    let left_open = (fences % 2 == 1) != open;
    let sent = match open {
        true => format!("```\n{text}"),
        false => text.to_string(),
    };
    (sent, left_open)
}

/// Split an over-long plain-text fallback into sendable pieces at
/// paragraph boundaries, hard-splitting when no paragraph fits (the
/// same shape the runtime's `split_final_text` uses for final answers).
pub(crate) fn split_plain(text: &str) -> Vec<String> {
    const PLAIN_CHUNK: usize = 4000;
    if text.chars().count() <= PLAIN_CHUNK {
        return vec![text.to_string()];
    }
    let mut out = Vec::new();
    let mut cur = String::new();
    for para in text.split("\n\n") {
        if !cur.is_empty() && cur.chars().count() + 2 + para.chars().count() > PLAIN_CHUNK {
            out.push(std::mem::take(&mut cur));
        }
        if para.chars().count() > PLAIN_CHUNK {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            let bounds: Vec<usize> = para
                .char_indices()
                .map(|(i, _)| i)
                .chain(std::iter::once(para.len()))
                .collect();
            let n = bounds.len() - 1;
            let mut lo = 0;
            while lo + PLAIN_CHUNK < n {
                out.push(para[bounds[lo]..bounds[lo + PLAIN_CHUNK]].to_string());
                lo += PLAIN_CHUNK;
            }
            cur.push_str(&para[bounds[lo]..]);
        } else {
            if !cur.is_empty() {
                cur.push_str("\n\n");
            }
            cur.push_str(para);
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

/// Last `n` characters of an id, for compact rendering and callback data.
pub(crate) fn short_id(id: &str, n: usize) -> String {
    id.chars()
        .rev()
        .take(n)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::balance_fences;
    use super::{ChannelError, MEDIA_HTTP_TIMEOUT, POLL_HTTP_TIMEOUT};

    #[test]
    fn media_uploads_get_a_longer_timeout() {
        // A 50 MB `sendDocument` does not fit the polling timeout.
        assert_eq!(MEDIA_HTTP_TIMEOUT, std::time::Duration::from_secs(600));
        assert!(MEDIA_HTTP_TIMEOUT > POLL_HTTP_TIMEOUT);
    }

    #[test]
    fn api_errors_keep_the_code_and_retry_after() {
        let err = ChannelError::from_api_answer(&serde_json::json!({
            "ok": false,
            "error_code": 429,
            "description": "Too Many Requests: retry after 7",
            "parameters": { "retry_after": 7 },
        }));
        match err {
            ChannelError::Api {
                error_code,
                retry_after,
                ..
            } => {
                assert_eq!(error_code, Some(429));
                assert_eq!(retry_after, Some(7));
            }
            other => panic!("expected an API error, got {other:?}"),
        }
    }

    #[test]
    fn only_a_parse_refusal_blames_the_markup() {
        let refusal = ChannelError::from_api_answer(&serde_json::json!({
            "ok": false,
            "error_code": 400,
            "description": "Bad Request: can't parse entities: Unsupported start tag",
        }));
        assert!(refusal.is_parse_refusal());
        assert_eq!(
            refusal.coded(),
            "400: Bad Request: can't parse entities: Unsupported start tag"
        );
        // A server failure and a second flood-control answer carry their
        // code and never read as the markup's fault.
        for (code, description, coded) in [
            (500, "Internal Server Error", "500: Internal Server Error"),
            (
                429,
                "Too Many Requests: retry after 5",
                "429: Too Many Requests: retry after 5",
            ),
        ] {
            let err = ChannelError::from_api_answer(&serde_json::json!({
                "ok": false, "error_code": code, "description": description,
            }));
            assert!(!err.is_parse_refusal(), "{err:?}");
            assert_eq!(err.coded(), coded);
        }
        assert!(!ChannelError::api("download failed").is_parse_refusal());
    }

    #[test]
    fn fence_balancing() {
        // after a closed chunk: the text as it is, nothing left open
        assert_eq!(balance_fences("plain", false), ("plain".into(), false));
        assert_eq!(
            balance_fences("```a\nb\n```\ntail", false),
            ("```a\nb\n```\ntail".into(), false)
        );
        // a fence line opens, and only a line of backticks closes: the
        // renderer takes this block to the end, so the next chunk continues it
        assert_eq!(
            balance_fences("```a\nb``` tail", false),
            ("```a\nb``` tail".into(), true)
        );
        // a block opened here and not closed: the text as it is (the
        // renderer closes it), and remembered for the next chunk
        assert_eq!(
            balance_fences("```rust\nfn main() {}", false),
            ("```rust\nfn main() {}".into(), true)
        );
        // the chunk before left a block open: this one opens it again, and
        // its own closing fence line closes it
        assert_eq!(
            balance_fences("still in the block\n```", true),
            ("```\nstill in the block\n```".into(), false)
        );
        // a ``` that ends a line of text closes nothing: the block stays open
        assert_eq!(
            balance_fences("still in the block```", true),
            ("```\nstill in the block```".into(), true)
        );
        // nothing added to a chunk that keeps the block open
        assert_eq!(
            balance_fences("more code", true),
            ("```\nmore code".into(), true)
        );
        // a ``` in running text is no fence
        assert_eq!(
            balance_fences("use ``` to fence, then ``` again", false),
            ("use ``` to fence, then ``` again".into(), false)
        );
        assert!(!balance_fences("a `code` span\n```rust\nfn a(){}\n```", false).1);
    }
}
