//! The wacli CLI as a typed client: `auth status`, the two sends, the
//! `sync --follow` command line, and the webhook signature
//! (`internal/app/webhook.go` in wacli: `X-Wacli-Signature: sha256=<hex
//! HMAC-SHA256(secret, raw body)>`). One child process per call.

use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::process::Command;

/// Secret-store name of the webhook shared secret the daemon generates per
/// install and hands `wacli sync --webhook-secret` (never a config key).
pub const WEBHOOK_SECRET_NAME: &str = "wacli.webhook";

/// Where wacli is installed, for every "it is missing" error.
pub const INSTALL_URL: &str = "https://github.com/openclaw/wacli/releases";

/// `auth status` is a short local read; sends connect (or delegate to the
/// running sync) and may upload, so they get longer.
const STATUS_TIMEOUT: Duration = Duration::from_secs(90);
const SEND_TIMEOUT: Duration = Duration::from_secs(180);

/// wacli's own example for a bounded store: 250 000 messages, 2 GB of
/// `wacli.db` (`docs/sync.md`). Reaching a cap makes `sync` exit; the
/// channel then reports it and restarts the child with backoff.
const MAX_MESSAGES: &str = "250000";
const MAX_DB_SIZE: &str = "2GB";

/// `wacli auth status --json` → `data`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AuthStatus {
    pub authenticated: bool,
    pub linked_jid: Option<String>,
}

/// The wacli binary pointed at one store.
#[derive(Debug, Clone)]
pub struct WacliClient {
    pub binary: String,
    pub store: PathBuf,
}

impl WacliClient {
    pub fn new(binary: &str, store: &Path) -> Self {
        Self {
            binary: binary.to_string(),
            store: store.to_path_buf(),
        }
    }

    /// `<binary> --store DIR …` with no stdio inheritance: every caller
    /// picks its own pipes.
    fn command(&self) -> Command {
        let mut cmd = Command::new(&self.binary);
        cmd.arg("--store").arg(&self.store);
        cmd.stdin(std::process::Stdio::null());
        cmd.stdout(std::process::Stdio::null());
        cmd.stderr(std::process::Stdio::null());
        cmd.kill_on_drop(true);
        cmd
    }

    /// The linked-device identity, or `authenticated: false` when the
    /// store holds no session.
    pub async fn auth_status(&self) -> Result<AuthStatus, String> {
        let mut cmd = self.command();
        cmd.arg("auth")
            .arg("status")
            .arg("--json")
            .stdout(std::process::Stdio::piped());
        let out = run(&mut cmd, STATUS_TIMEOUT).await?;
        parse_auth_status(&out)
    }

    /// `send text --to JID --message TEXT`. `--allow-self`: the assistant
    /// only ever writes the self-chat, which wacli refuses by default.
    /// `--no-preview`: answers are sent as typed, without fetching the
    /// first URL in them. Returns the message id.
    pub async fn send_text(&self, to: &str, text: &str) -> Result<String, String> {
        let mut cmd = self.command();
        cmd.arg("send")
            .arg("text")
            .arg("--to")
            .arg(to)
            .arg("--message")
            .arg(text)
            .arg("--allow-self")
            .arg("--no-preview")
            .arg("--json")
            .stdout(std::process::Stdio::piped());
        self.send(&mut cmd).await
    }

    /// `send file --to JID --file PATH`. `as_` is `document`, `image`,
    /// `audio` or `video`. Returns the message id.
    pub async fn send_file(
        &self,
        to: &str,
        file: &Path,
        filename: &str,
        caption: &str,
        as_: &str,
    ) -> Result<String, String> {
        let mut cmd = self.command();
        cmd.arg("send")
            .arg("file")
            .arg("--to")
            .arg(to)
            .arg("--file")
            .arg(file)
            .arg("--as")
            .arg(as_)
            .arg("--json")
            .stdout(std::process::Stdio::piped());
        if !filename.is_empty() {
            cmd.arg("--filename").arg(filename);
        }
        if !caption.is_empty() {
            cmd.arg("--caption").arg(caption);
        }
        self.send(&mut cmd).await
    }

    async fn send(&self, cmd: &mut Command) -> Result<String, String> {
        let out = run(cmd, SEND_TIMEOUT).await?;
        let data = envelope_data(&out)?;
        match (data["sent"].as_bool(), data["id"].as_str()) {
            (Some(true), Some(id)) => Ok(id.to_string()),
            (sent, id) => Err(format!("wacli did not send it (sent={sent:?} id={id:?})")),
        }
    }

    /// `media download --chat J --id ID --output PATH` in read-only mode:
    /// the cached copy a `sync --download-media` child kept (the running
    /// sync holds the store lock, so a fresh download is not possible
    /// here). `Ok` once `out` exists.
    pub async fn media_download(&self, chat: &str, id: &str, out: &Path) -> Result<(), String> {
        let mut cmd = self.command();
        cmd.arg("--read-only")
            .arg("media")
            .arg("download")
            .arg("--chat")
            .arg(chat)
            .arg("--id")
            .arg(id)
            .arg("--output")
            .arg(out)
            .arg("--max-size-mb")
            .arg("50")
            .arg("--json")
            .stdout(std::process::Stdio::piped());
        run(&mut cmd, SEND_TIMEOUT).await?;
        if out.is_file() {
            Ok(())
        } else {
            Err("wacli stored no media for this message".into())
        }
    }

    /// The long-running `sync --follow --events --webhook …` child: stdin
    /// and stdout closed, stderr piped (the caller reads the NDJSON
    /// lifecycle events). `--webhook-allow-private`: the webhook is the
    /// daemon's own loopback port, which wacli's safe HTTP client refuses
    /// otherwise.
    pub fn sync_command(&self, webhook_url: &str, secret: &str, download_media: bool) -> Command {
        let mut cmd = self.command();
        cmd.args([
            "sync",
            "--follow",
            "--events",
            "--webhook",
            webhook_url,
            "--webhook-secret",
            secret,
            "--webhook-allow-private",
            "--webhook-events",
            "message",
            "--max-messages",
            MAX_MESSAGES,
            "--max-db-size",
            MAX_DB_SIZE,
        ]);
        if download_media {
            cmd.arg("--download-media");
        }
        cmd.stderr(std::process::Stdio::piped());
        cmd
    }
}

/// Run one short-lived wacli command under a timeout; `Ok(stdout)` on exit
/// 0, else the stderr text (a missing binary names the install).
async fn run(cmd: &mut Command, timeout: Duration) -> Result<Vec<u8>, String> {
    cmd.stderr(std::process::Stdio::piped());
    let out = tokio::time::timeout(timeout, cmd.output())
        .await
        .map_err(|_| format!("{} timed out", binary_name(cmd)))?;
    let out = match out {
        Ok(out) => out,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(format!(
                "{} not found — install it: {INSTALL_URL} (or set whatsapp.binary)",
                binary_name(cmd)
            ));
        }
        Err(e) => return Err(format!("{}: {e}", binary_name(cmd))),
    };
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if err.is_empty() {
            format!("{} exited {}", binary_name(cmd), out.status)
        } else {
            err.chars().take(400).collect()
        });
    }
    Ok(out.stdout)
}

fn binary_name(cmd: &Command) -> String {
    cmd.as_std().get_program().to_string_lossy().into_owned()
}

/// The `data` object of wacli's `{"success":bool,"data":…,"error":…}`
/// envelope (a bare `data`-shaped object is accepted too).
fn envelope_data(stdout: &[u8]) -> Result<Value, String> {
    let text = String::from_utf8_lossy(stdout);
    let line = text.lines().rev().find(|l| l.trim().starts_with('{'));
    let Some(line) = line else {
        return Err("wacli printed no JSON".into());
    };
    let value: Value = serde_json::from_str(line).map_err(|e| format!("wacli output: {e}"))?;
    if let Some(data) = value.get("data") {
        if value["success"].as_bool() == Some(false) {
            return Err(value["error"]
                .as_str()
                .unwrap_or("wacli reported a failure")
                .to_string());
        }
        return Ok(data.clone());
    }
    Ok(value)
}

/// `wacli auth status --json` stdout → the status.
pub fn parse_auth_status(stdout: &[u8]) -> Result<AuthStatus, String> {
    let data = envelope_data(stdout)?;
    Ok(AuthStatus {
        authenticated: data["authenticated"].as_bool().unwrap_or(false),
        linked_jid: data["linked_jid"]
            .as_str()
            .map(str::trim)
            .filter(|j| !j.is_empty())
            .map(str::to_string),
    })
}

// -- webhook signature ------------------------------------------------------

/// `X-Wacli-Signature` for `body`: `sha256=<hex hmac>`.
pub fn sign(secret: &str, body: &[u8]) -> String {
    let mac = hmac_sha256(secret.as_bytes(), body);
    let mut out = String::with_capacity(7 + 64);
    out.push_str("sha256=");
    for b in mac {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// Whether `header` is a valid `X-Wacli-Signature` for `body`. The digests
/// compare in constant time; a malformed header is simply wrong.
pub fn signature_ok(secret: &str, body: &[u8], header: Option<&str>) -> bool {
    let Some(given) = header.and_then(|h| h.trim().strip_prefix("sha256=")) else {
        return false;
    };
    let Some(given) = hex32(given) else {
        return false;
    };
    let want = hmac_sha256(secret.as_bytes(), body);
    given
        .iter()
        .zip(want)
        .fold(0u8, |acc, (a, b)| acc | (a ^ b))
        == 0
}

fn hex32(s: &str) -> Option<[u8; 32]> {
    let s = s.trim();
    if s.len() != 64 || !s.is_ascii() {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, b) in out.iter_mut().enumerate() {
        let hi = (s.as_bytes()[2 * i] as char).to_digit(16)?;
        let lo = (s.as_bytes()[2 * i + 1] as char).to_digit(16)?;
        *b = (hi * 16 + lo) as u8;
    }
    Some(out)
}

/// HMAC-SHA256 (RFC 2104) over sha2: the workspace adds no `hmac` crate
/// for one call site.
fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut block = [0u8; BLOCK];
    if key.len() > BLOCK {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    let mut outer = Sha256::new();
    for k in block.iter() {
        inner.update([k ^ 0x36]);
        outer.update([k ^ 0x5c]);
    }
    inner.update(msg);
    outer.update(inner.finalize());
    outer.finalize().into()
}

/// Split `text` into sends of at most `cap` chars, cutting at the last
/// paragraph, line or space inside the chunk, else at the cap itself.
pub fn chunk_text(text: &str, cap: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while rest.chars().count() > cap {
        let cut = char_index(rest, cap);
        let head = &rest[..cut];
        let at = ["\n\n", "\n", " "]
            .iter()
            .filter_map(|sep| head.rfind(sep).filter(|p| *p > cut / 4))
            .max()
            .unwrap_or(cut);
        let (chunk, tail) = rest.split_at(at);
        let chunk = chunk.trim_end();
        if !chunk.is_empty() {
            out.push(chunk.to_string());
        }
        rest = tail.trim_start();
    }
    if !rest.is_empty() {
        out.push(rest.to_string());
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

/// The byte offset of the `cap`th char of `s` (s has more than `cap`).
fn char_index(s: &str, cap: usize) -> usize {
    s.char_indices().nth(cap).map_or(s.len(), |(i, _)| i)
}

/// Whether a webhook `Chat` is the linked account's own chat. The two JIDs
/// come from different places (`auth status` and the canonical store), so
/// they may differ in server part (`@s.whatsapp.net` vs `@lid`): the same
/// non-empty user part is the same account.
pub fn same_account(a: &str, b: &str) -> bool {
    fn user(j: &str) -> &str {
        j.split('@')
            .next()
            .unwrap_or("")
            .split(':')
            .next()
            .unwrap_or("")
    }
    match (user(a), user(b)) {
        ("", _) | (_, "") => false,
        (x, y) => x == y,
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn signature_matches_the_wacli_formula() {
        // RFC 4231 test case 1: key `0x0b` × 20, "Hi There".
        let mac = hmac_sha256(&[0x0b; 20], b"Hi There");
        let hex: String = mac.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex,
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
        let body = br#"{"Chat":"1@s.whatsapp.net","ID":"x"}"#;
        let header = sign("s3cret", body);
        assert!(header.starts_with("sha256=") && header.len() == 7 + 64);
        assert!(signature_ok("s3cret", body, Some(&header)));
        assert!(!signature_ok("other", body, Some(&header)));
        assert!(!signature_ok("s3cret", b"{}", Some(&header)));
        assert!(!signature_ok("s3cret", body, None));
        assert!(!signature_ok("s3cret", body, Some("sha256=zz")));
    }

    #[test]
    fn chunks_cut_on_boundaries() {
        let text = "ab\n\ncd ef gh";
        assert_eq!(chunk_text(text, 8), vec!["ab\n\ncd", "ef gh"]);
        assert_eq!(chunk_text("héllo wörld", 5), vec!["héllo", "wörld"]);
        assert_eq!(chunk_text("abcdefgh", 3), vec!["abc", "def", "gh"]);
        assert_eq!(chunk_text("short", 10), vec!["short"]);
        assert_eq!(chunk_text("", 10), vec![""]);
    }

    #[test]
    fn envelope_and_account_matching() {
        let d = envelope_data(br#"{"success":true,"data":{"sent":true,"id":"FAKE_1"}}"#).unwrap();
        assert_eq!(d["id"], "FAKE_1");
        let d = envelope_data(b"warning: x\n{\"authenticated\":true}\n").unwrap();
        assert_eq!(d["authenticated"], true);
        assert!(envelope_data(b"nope").is_err());
        assert!(same_account("1@s.whatsapp.net", "1@s.whatsapp.net"));
        assert!(same_account("1@s.whatsapp.net", "1@lid"));
        assert!(!same_account("1@s.whatsapp.net", "2@s.whatsapp.net"));
        assert!(!same_account("", "1@s.whatsapp.net"));
    }
}
