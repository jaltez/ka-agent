//! `/voice`: the voice provider's state and the spoken-reply switch.

use super::{CmdFuture, Ctx, Outcome};
use ka_agent_core::Voice;
use ka_agent_runtime::Runtime;

/// `/voice [out on|off]`: with `out` on, a settled reply on Telegram and
/// Matrix arrives as a voice note instead of text (the terminal and the
/// TUI stay text); `off` is text only. Bare `/voice` shows both ways.
pub(super) fn run_voice<'a>(ctx: Ctx<'a>) -> CmdFuture<'a> {
    Box::pin(async move {
        let cfg = ctx.runtime.config();
        let Some(voice) = cfg.voice.as_ref() else {
            return Outcome::Reply(match ctx.args.trim() {
                "" => "voice is not set up — ka-agent setup voice (voice notes in, spoken \
                     replies out)"
                    .into(),
                _ => "voice out needs the voice provider first — ka-agent setup voice".into(),
            });
        };
        match ctx.args.trim() {
            "" => Outcome::Reply(state(voice)),
            arg @ ("out on" | "out off") => {
                // The profile's config is the operator's (rbac.md).
                if !ctx.principal.is_admin() {
                    return Outcome::Reply(
                        "voice out is the operator's setting — an admin switches it".into(),
                    );
                }
                Outcome::Reply(set_out(ctx.runtime, arg == "out on").await)
            }
            _ => Outcome::Reply("usage: /voice [out on|off]".into()),
        }
    })
}

/// The state as `/voice` shows it.
fn state(voice: &Voice) -> String {
    let out = match (voice.out, voice.out_model(), voice.out_voice()) {
        (true, Some(model), Some(name)) => {
            format!("on — {model} speaking as {name} (/voice out off)")
        }
        (true, _, _) => "on — but this provider has no speech model or voice: set \
             voice.out_model and voice.out_voice"
            .into(),
        (false, _, _) => "off (/voice out on)".into(),
    };
    format!(
        "🎙 voice in: {} on {provider}\nvoice out: {out}",
        voice.model(),
        provider = voice.provider
    )
}

/// Switch `voice.out` through the live `config set` path: the file, then
/// the running config, then the switch the phone surfaces read — the next
/// reply follows, no channel restart.
async fn set_out(runtime: &Runtime, on: bool) -> String {
    match crate::ops::config_set(runtime, &[("voice.out".to_string(), on.to_string())], "").await {
        Ok(_) => {
            crate::voice::Out::global().sync_config(runtime.config().voice.as_ref());
            if on {
                "voice out on — replies on Telegram and Matrix arrive as voice notes; the \
                 terminal stays text"
                    .into()
            } else {
                "voice out off — text replies".into()
            }
        }
        Err(e) => format!("voice out unchanged: {e}"),
    }
}
