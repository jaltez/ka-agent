//! Voice for the phone channels on one OpenAI-compatible `[voice]` provider
//! (OpenAI, Groq, a local server): voice notes in are transcribed
//! (`POST {base}/audio/transcriptions`) and, with `voice.out` on, settled
//! replies go out spoken (`POST {base}/audio/speech`). The daemon resolves
//! the provider key from the engine `.env` tier.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, RwLock};
use std::time::Duration;

use ka_agent_core::Voice;

/// Longest voice note transcribed (Telegram notes are rarely longer).
pub const MAX_SECONDS: i64 = 600;
/// Largest file sent to the transcription API.
pub const MAX_BYTES: usize = 20 * 1024 * 1024;

/// The spoken reply's file: Opus in Ogg — what Telegram's `sendVoice`
/// takes and what a Matrix `m.audio` event points at.
pub const REPLY_FILE: &str = "reply.ogg";
pub const REPLY_MIME: &str = "audio/ogg";

/// How long a surface holds the first chunk of a settled answer before
/// speaking it: the runtime emits a split answer's chunks back to back,
/// and only a one-chunk answer is spoken. A second chunk inside the hold
/// makes the whole answer text.
pub const CHUNK_HOLD: Duration = Duration::from_millis(300);

/// Serializes the unit tests that arm the process-wide [`Out::global`]:
/// the Telegram and Matrix surface tests share this test binary.
#[cfg(test)]
pub(crate) static TEST_OUT_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// How long one speech request may take.
const SPEECH_TIMEOUT: Duration = Duration::from_secs(120);

/// Whether a final chunk opens its answer: the runtime numbers a split
/// answer from 1, and a one-chunk answer is `1` too.
pub fn opens_answer(index: u32) -> bool {
    index <= 1
}

#[derive(Debug, Clone)]
pub struct Transcriber {
    base: String,
    model: String,
    key: Option<String>,
    http: reqwest::Client,
}

impl Transcriber {
    pub fn new(base: String, model: String, key: Option<String>) -> Self {
        Self {
            base: base.trim_end_matches('/').to_string(),
            model,
            key,
            http: reqwest::Client::new(),
        }
    }

    /// From `[voice]` and the engine `.env` map; `Err` names the missing
    /// key. Also arms voice out on the same provider ([`Out::arm`]), key
    /// or no key, so a reply that cannot be spoken names the reason.
    pub fn from_config(voice: &Voice, env: &BTreeMap<String, String>) -> Result<Self, String> {
        let key = provider_key(voice, env);
        Out::global().arm(voice, key.clone());
        Ok(Self::new(voice.base(), voice.model(), key?))
    }

    /// Transcribe one audio file; the text, trimmed.
    pub async fn transcribe(&self, audio: Vec<u8>, filename: &str) -> Result<String, String> {
        let part = reqwest::multipart::Part::bytes(audio).file_name(filename.to_string());
        let form = reqwest::multipart::Form::new()
            .text("model", self.model.clone())
            .text("response_format", "json")
            .part("file", part);
        let mut req = self
            .http
            .post(format!("{}/audio/transcriptions", self.base))
            .timeout(Duration::from_secs(120))
            .multipart(form);
        if let Some(key) = &self.key {
            req = req.bearer_auth(key);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| format!("transcription: {e}"))?;
        let status = resp.status();
        let body: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| format!("transcription: bad answer: {e}"))?;
        if !status.is_success() {
            let msg = body["error"]["message"]
                .as_str()
                .unwrap_or("request failed");
            return Err(format!("transcription: {status}: {msg}"));
        }
        Ok(body["text"].as_str().unwrap_or("").trim().to_string())
    }
}

/// The `[voice]` provider's key from the engine `.env` map; `Err` names a
/// missing one.
fn provider_key(voice: &Voice, env: &BTreeMap<String, String>) -> Result<Option<String>, String> {
    match voice.key_env() {
        Some(name) => Ok(Some(
            env.get(name)
                .cloned()
                .filter(|k| !k.is_empty())
                .ok_or_else(|| format!("voice: {name} is not set — ka-agent key set {name}"))?,
        )),
        None => Ok(None),
    }
}

// ---------------------------------------------------------------------------
// Voice out (spoken replies)
// ---------------------------------------------------------------------------

/// The provider's speech endpoint for one daemon run. `voice.provider`,
/// `voice.base_url` and the key need a restart to change, so this is
/// built once when `[voice]` is first read.
#[derive(Debug, Clone)]
pub struct Speech {
    base: String,
    key: Option<String>,
    http: reqwest::Client,
}

impl Speech {
    /// One synthesis: `POST {base}/audio/speech` with `{model, voice,
    /// input, response_format: "opus"}` → the audio bytes. `Err` names what
    /// went wrong: the HTTP status, a transport failure, an empty answer.
    pub async fn synthesize(
        &self,
        model: &str,
        voice: &str,
        input: &str,
    ) -> Result<Vec<u8>, String> {
        let mut req = self
            .http
            .post(format!("{}/audio/speech", self.base))
            .timeout(SPEECH_TIMEOUT)
            .json(&serde_json::json!({
                "model": model,
                "voice": voice,
                "input": input,
                "response_format": "opus",
            }));
        if let Some(key) = &self.key {
            req = req.bearer_auth(key);
        }
        let resp = req.send().await.map_err(|e| format!("speech: {e}"))?;
        let status = resp.status();
        let bytes = resp.bytes().await.map_err(|e| format!("speech: {e}"))?;
        if !status.is_success() {
            let body: String = String::from_utf8_lossy(&bytes).chars().take(200).collect();
            return Err(format!("speech: {status}: {body}"));
        }
        if bytes.is_empty() {
            return Err("speech: the provider returned no audio".into());
        }
        Ok(bytes.to_vec())
    }
}

/// Voice out, process-wide: the daemon has one `[voice]` provider and one
/// `voice.out` switch, and the phone surfaces are built before the runtime
/// exists — so the speech endpoint is armed here once at start
/// ([`Transcriber::from_config`]) and the live switches are re-read here
/// after every config swap ([`Out::sync_config`]). A surface speaks only
/// once it opted in (`TelegramSurface::set_voice_out`,
/// `MatrixSurface::set_voice_out`).
#[derive(Debug, Default)]
pub struct Out {
    /// `None` until `[voice]` is configured; `Err` when the provider cannot
    /// speak (its key is not set) — the reason a notice names.
    speech: RwLock<Option<Result<Arc<Speech>, String>>>,
    on: AtomicBool,
    /// `voice.out_model`: the configured one, else the provider's.
    model: RwLock<Option<String>>,
    /// `voice.out_voice`: the configured one, else the provider's.
    voice: RwLock<Option<String>>,
}

static OUT: LazyLock<Out> = LazyLock::new(Out::default);

impl Out {
    pub fn global() -> &'static Out {
        &OUT
    }

    /// Arm the speech endpoint for this run from `[voice]` and its
    /// provider key, and take the live switches as configured.
    fn arm(&self, voice: &Voice, key: Result<Option<String>, String>) {
        *self.speech.write().unwrap_or_else(|e| e.into_inner()) = Some(match key {
            Ok(key) => Ok(Arc::new(Speech {
                base: voice.base(),
                key,
                http: reqwest::Client::new(),
            })),
            Err(reason) => Err(reason),
        });
        self.sync_config(Some(voice));
    }

    /// Take the live `voice.out*` switches from the (re)loaded config.
    /// They are `Apply::Live`: a `config set` reaches the next reply
    /// without a restart.
    pub fn sync_config(&self, voice: Option<&Voice>) {
        self.on
            .store(voice.is_some_and(|v| v.out), Ordering::Release);
        *self.model.write().unwrap_or_else(|e| e.into_inner()) = voice.and_then(Voice::out_model);
        *self.voice.write().unwrap_or_else(|e| e.into_inner()) = voice.and_then(Voice::out_voice);
    }

    /// Whether settled replies are to be spoken at all.
    pub fn is_on(&self) -> bool {
        self.on.load(Ordering::Acquire)
    }

    /// Speak `input` with the live speech model and voice → Opus bytes.
    /// `Err` names what is missing or failed.
    pub async fn speak(&self, input: &str) -> Result<Vec<u8>, String> {
        let speech = self
            .speech
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| "voice is not set up — ka-agent setup voice".to_string())??;
        let (model, voice) = (
            self.model.read().unwrap_or_else(|e| e.into_inner()).clone(),
            self.voice.read().unwrap_or_else(|e| e.into_inner()).clone(),
        );
        let (Some(model), Some(voice)) = (model, voice) else {
            return Err(
                "no speech model or voice for this provider — set voice.out_model and \
                 voice.out_voice"
                    .into(),
            );
        };
        speech.synthesize(&model, &voice, input).await
    }
}

/// What a reply says aloud: its Markdown stripped the way the renderer
/// reads it — headings, bullets, bold and code lose their markers, a link
/// keeps its text, a fenced block keeps its lines. Built from the HTML
/// rendering rather than a second parser, so speech can never read a
/// reply differently from the surfaces that show it.
pub fn speech_text(md: &str) -> String {
    let html = ka_agent_core::markdown::render(md, ka_agent_core::markdown::Target::Html);
    let mut out = String::with_capacity(html.len());
    let mut rest = html.as_str();
    while let Some(open) = rest.find('<') {
        out.push_str(&unescape(&rest[..open]));
        let Some(close) = rest[open + 1..].find('>') else {
            // Unreachable for the renderer's output (model text arrives
            // escaped, so every `<` opens one of its own tags); keep the
            // text rather than drop it.
            break;
        };
        // `</h4>`, `</li>` and `</pre>` end their block; `<br>` is a line
        // break; every other tag is markup and goes.
        let tag = &rest[open..open + close + 2];
        if matches!(tag, "<br>" | "</h4>" | "</li>" | "</pre>") {
            out.push('\n');
        }
        rest = &rest[open + 1 + close + 1..];
    }
    out.push_str(&unescape(rest));
    out.trim().to_string()
}

/// The renderer's escapes undone (`&lt; &gt; &amp; &quot;`), in one pass,
/// so the model's own `&lt;` stays what it wrote.
fn unescape(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        let at = &rest[i..];
        match [
            ("&lt;", "<"),
            ("&gt;", ">"),
            ("&amp;", "&"),
            ("&quot;", "\""),
        ]
        .into_iter()
        .find(|(entity, _)| at.starts_with(entity))
        {
            Some((entity, c)) => {
                out.push_str(c);
                rest = &at[entity.len()..];
            }
            None => {
                out.push('&');
                rest = &at[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn speech_text_strips_the_markup_the_renderer_reads() {
        assert_eq!(speech_text("plain **there**"), "plain there");
        assert_eq!(speech_text("run `a<b` now"), "run a<b now");
        assert_eq!(speech_text("## Title\nbody"), "Title\nbody");
        // A heading's inline markers stay literal, as on every surface.
        assert_eq!(speech_text("## Title **x**\nbody"), "Title **x**\nbody");
        assert_eq!(speech_text("- one\n  * **two**"), "one\ntwo");
        assert_eq!(speech_text("see [docs](https://d.x/?a=1&b=2)"), "see docs");
        assert_eq!(speech_text("[https://d.x](https://d.x)"), "https://d.x");
        assert_eq!(
            speech_text("```rust\nfn a(){}\n```\nafter"),
            "fn a(){}\nafter"
        );
        assert_eq!(speech_text("a\nb"), "a\nb");
        // The model's own text survives: an entity it wrote, an unbalanced
        // marker, an unknown link scheme.
        assert_eq!(
            speech_text("&lt;b&gt; &amp; **open"),
            "&lt;b&gt; &amp; **open"
        );
        assert_eq!(
            speech_text("[x](javascript:alert(1))"),
            "[x](javascript:alert(1))"
        );
    }

    #[test]
    fn the_first_chunk_opens_the_answer() {
        assert!(opens_answer(0));
        assert!(opens_answer(1));
        assert!(!opens_answer(2));
    }

    #[tokio::test]
    async fn an_unarmed_or_unconfigured_out_refuses_to_speak() {
        let out = Out::default();
        assert!(!out.is_on());
        // Not armed: nothing to speak with, whatever the switches say.
        out.on.store(true, Ordering::Release);
        async fn reason(out: &Out) -> String {
            out.speak("hi").await.unwrap_err()
        }
        assert!(reason(&out).await.contains("ka-agent setup voice"));
        // A local server given no speech model or voice.
        let voice = Voice {
            provider: "local".into(),
            base_url: Some("http://127.0.0.1:9/v1".into()),
            out: true,
            ..Voice::default()
        };
        out.arm(&voice, Ok(None));
        assert!(out.is_on());
        assert!(reason(&out).await.contains("voice.out_model"));
        // A missing provider key is the reason, kept for the notice.
        let voice = Voice {
            provider: "openai".into(),
            ..Voice::default()
        };
        out.arm(&voice, provider_key(&voice, &BTreeMap::new()));
        assert!(
            reason(&out)
                .await
                .contains("ka-agent key set OPENAI_API_KEY")
        );
        // The live switches follow the config: off, and the defaults of a
        // provider that has them.
        out.sync_config(Some(&Voice {
            provider: "groq".into(),
            ..Voice::default()
        }));
        assert!(!out.is_on());
        assert_eq!(
            (
                out.model.read().unwrap().clone(),
                out.voice.read().unwrap().clone()
            ),
            (Some("playai-tts".into()), Some("Celeste-PlayAI".into()))
        );
    }
}
