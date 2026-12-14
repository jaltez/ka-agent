//! `/watch`: work that starts outside this conversation. A shell watcher
//! (`every 5m <name> -- <command>`) runs a command on its schedule with no
//! model and speaks only when the command prints; a schedule trigger
//! (`schedule every … <prompt>`) asks the model in its own session; a
//! webhook trigger (`webhook <path> <prompt>`) answers each POST. The list
//! and the operations on a live one cover all three. The rules and the
//! words are `trigger_ops`'s, shared with `ka-agent watch`.

use super::schedule::{contract_refused, gate_allowed, gate_refused, take_contract, with_contract};
use super::{CmdFuture, Ctx, Outcome};
use ka_agent_core::TriggerMemoryScope;
use ka_agent_runtime::Runtime;
use ka_agent_runtime::trigger_ops::{self, Watch, WebhookArgs};

pub(super) fn run_watch<'a>(ctx: Ctx<'a>) -> CmdFuture<'a> {
    Box::pin(async move {
        Outcome::Reply(watch_command(
            ctx.runtime,
            ctx.source,
            &ctx.principal,
            ctx.args,
        ))
    })
}

/// The command's words, for a wrong verb or a missing piece.
fn watch_usage() -> String {
    [
        "usage: /watch [list]".to_string(),
        "  /watch every <when> <name> -- <command>   runs the command on schedule with no \
         model; tells you only when it prints (--wake: asks the model instead)"
            .to_string(),
        "  /watch schedule every <when> <prompt>       a prompt that runs in its own session, \
         machine memory only"
            .to_string(),
        "  /watch webhook <path> <prompt>              each POST to /api/hook/<path> starts a \
         turn"
            .to_string(),
        "  schedule and webhook take contract flags: --allow <glob> · --forbid <glob> · --confirm \
         <tool> · --outcome <text> (a fire outside the contract's bounds is denied; path clauses \
         do not bind shell commands — add --confirm bash)"
            .to_string(),
        "  /watch rm|pause|resume|run|runs <id> · /watch scope <id> automation|creator".to_string(),
    ]
    .join("\n")
}

/// `/watch`, as every channel routes it. `source` is the channel identity
/// (`telegram:123`, `console`, `web`); `rest` is the text after the command
/// word. A refusal starts with `! [watch]` or `usage:`, so a surface can
/// tell it from a creation.
fn watch_command(
    runtime: &Runtime,
    source: &str,
    who: &ka_agent_core::Principal,
    rest: &str,
) -> String {
    let (verb, tail) = split_head(rest);
    // `/watch add …` is the same watch (the CLI's and the design's spelling).
    let (verb, tail) = if verb == "add" && !tail.is_empty() {
        split_head(tail)
    } else {
        (verb, tail)
    };
    match verb {
        "" | "list" => list(runtime, who),
        "webhook" | "hook" => add_webhook(runtime, source, who, tail),
        // `schedule` is always a prompt: it may carry ` -- ` like any text.
        // A command belongs to the bare form alone.
        "schedule" => add_schedule(runtime, source, who, tail),
        "every" | "in" => {
            let args = format!("{verb} {tail}");
            if args.contains(" -- ") || args.trim_end().ends_with(" --") {
                add_shell_watch(runtime, source, who, &args)
            } else {
                if let Some(why) = contract_refused(&args) {
                    return format!("! [watch] {why}");
                }
                // No command, no prompt marker: refuse to guess, since the
                // two kinds spend differently.
                [
                    "usage: /watch every <when> <name> -- <command>   runs a command with no \
                     model and tells you when it prints",
                    "       /watch schedule every <when> <prompt>    asks the model each time \
                     it fires",
                ]
                .join("\n")
            }
        }
        "rm" | "remove" | "unwatch" | "delete" | "pause" | "resume" | "run" | "runs"
        | "history" => operate(runtime, who, verb, tail),
        "scope" | "memory" => {
            let (id, scope) = split_head(tail);
            match trigger_ops::resolve_for(runtime.store(), id, &who.username) {
                Err(e) => format!("! [watch] {e}"),
                Ok(task) => match TriggerMemoryScope::parse(&scope.to_ascii_lowercase()) {
                    Some(scope) => match trigger_ops::set_scope(runtime.store(), &task, scope) {
                        Ok(()) => {
                            format!(
                                "trigger {} memory scope {}",
                                ka_agent_core::ids::short_id(task.id.as_str()),
                                scope.as_str()
                            )
                        }
                        Err(e) => format!("! [watch] {e}"),
                    },
                    None => "usage: /watch scope <id> automation|creator".to_string(),
                },
            }
        }
        "help" => watch_usage(),
        other => {
            let near = [
                "list", "webhook", "schedule", "every", "rm", "pause", "resume", "run", "runs",
                "scope",
            ]
            .into_iter()
            .find(|v| v.starts_with(&other.chars().take(3).collect::<String>()));
            match near {
                Some(v) if v != other => {
                    format!(
                        "unknown /watch {other:?} — did you mean /watch {v}?\n{}",
                        watch_usage()
                    )
                }
                _ => watch_usage(),
            }
        }
    }
}

/// What a resumed watch says to expect.
fn resumed(what: &'static str, next: Option<i64>, runtime: &Runtime) -> String {
    match next {
        Some(next) => format!("resumed — {what} {}", {
            ka_agent_core::when::describe(next, &runtime.now_zoned())
        }),
        None => format!("resumed — {what}"),
    }
}

/// The first word and the rest.
fn split_head(s: &str) -> (&str, &str) {
    let s = s.trim();
    match s.find(char::is_whitespace) {
        Some(i) => (&s[..i], s[i..].trim_start()),
        None => (s, ""),
    }
}

/// Pull `--name value` (or a valueless `--name`) out of a command's
/// arguments, wherever it stands. A value may be quoted (`'…'` or `"…"`)
/// to carry spaces. Returns the remaining text, trimmed.
pub(super) fn take_flag(
    args: &str,
    name: &str,
    takes_value: bool,
) -> Result<(String, Option<String>), String> {
    let Some(at) = flag_at(args, name) else {
        return Ok((args.trim().to_string(), None));
    };
    let bytes = args.as_bytes();
    let mut value_at = at + name.len();
    let end;
    let value;
    if !takes_value {
        end = value_at;
        value = String::new();
    } else {
        while bytes
            .get(value_at)
            .is_some_and(|b| *b == b' ' || *b == b'\t')
        {
            value_at += 1;
        }
        match bytes.get(value_at) {
            Some(b'"') | Some(b'\'') => {
                let quote = bytes[value_at] as char;
                let close = args[value_at + 1..]
                    .find(quote)
                    .map(|p| value_at + 1 + p)
                    .ok_or_else(|| format!("unterminated quote after {name}"))?;
                value = args[value_at + 1..close].to_string();
                end = close + 1;
            }
            _ => {
                end = args[value_at..]
                    .find(char::is_whitespace)
                    .map_or(args.len(), |p| value_at + p);
                value = args[value_at..end].to_string();
            }
        }
        if value.trim().is_empty() {
            return Err(format!("{name} needs a value"));
        }
    }
    // Rejoin the two sides around one space (one line break, when either
    // side had one): neither keeps the gap the flag left.
    let mut rest = args[..at].trim_end().to_string();
    let after = args[end..].trim_start();
    if !rest.is_empty() && !after.is_empty() {
        let line_break = args[..at].contains(['\n', '\r']) || args[end..].starts_with(['\n', '\r']);
        rest.push(if line_break { '\n' } else { ' ' });
    }
    rest.push_str(after);
    Ok((rest, Some(value)))
}

/// Where `--name` stands as a whole word.
pub(super) fn flag_at(args: &str, name: &str) -> Option<usize> {
    let bytes = args.as_bytes();
    let mut from = 0;
    while let Some(p) = args[from..].find(name) {
        let at = from + p;
        let after = at + name.len();
        let before_ok = at == 0 || bytes[at - 1].is_ascii_whitespace();
        let after_ok = bytes.get(after).is_none_or(|b| b.is_ascii_whitespace());
        if before_ok && after_ok {
            return Some(at);
        }
        from = after;
    }
    None
}

/// A comma-separated list of tool names.
fn tool_list(raw: Option<String>) -> Vec<String> {
    raw.map(|list| {
        list.split(',')
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(String::from)
            .collect()
    })
    .unwrap_or_default()
}

fn list(runtime: &Runtime, who: &ka_agent_core::Principal) -> String {
    let (triggers, watches) = match (
        runtime.list_triggers_for(&who.username),
        runtime.list_shell_watches_for(&who.username),
    ) {
        (Ok(t), Ok(w)) => (t, w),
        (Err(e), _) | (_, Err(e)) => return format!("! [watch] {e}"),
    };
    if triggers.is_empty() && watches.is_empty() {
        return "nothing watched yet — /watch every 5m <name> -- <command> (no model; speaks \
                when it prints) · /watch schedule every <when> <prompt> · /watch webhook <path> \
                <prompt>"
            .to_string();
    }
    let now = runtime.now_zoned();
    let base = trigger_ops::hook_base(runtime.store());
    let mut lines: Vec<String> = watches
        .iter()
        .map(|t| trigger_ops::watcher_line(t, &now))
        .collect();
    lines.extend(
        triggers
            .iter()
            .map(|t| trigger_ops::list_line(t, &now, base.as_deref())),
    );
    lines.join("\n")
}

fn add_webhook(
    runtime: &Runtime,
    source: &str,
    who: &ka_agent_core::Principal,
    tail: &str,
) -> String {
    let webhook_usage = "usage: /watch webhook <path> <what to do with each delivery> \
         [--filter '<regex>'] [--max-body <KiB>] [--tools a,b] [--preflight] [--allow <glob> \
         --forbid <glob> --confirm <tool> --outcome <text>]";
    let (rest, filter) = match take_flag(tail, "--filter", true) {
        Ok(v) => v,
        Err(e) => return format!("! [watch] {e}"),
    };
    let (rest, secret) = match take_flag(&rest, "--secret", true) {
        Ok(v) => v,
        Err(e) => return format!("! [watch] {e}"),
    };
    let (rest, max_body) = match take_flag(&rest, "--max-body", true) {
        Ok(v) => v,
        Err(e) => return format!("! [watch] {e}"),
    };
    let (rest, tools) = match take_flag(&rest, "--tools", true) {
        Ok(v) => v,
        Err(e) => return format!("! [watch] {e}"),
    };
    let (rest, preflight) = match take_flag(&rest, "--preflight", false) {
        Ok(v) => v,
        Err(e) => return format!("! [watch] {e}"),
    };
    let (rest, contract) = match take_contract(&rest) {
        Ok(v) => v,
        Err(e) => return format!("! [watch] {e}"),
    };
    let (path, prompt) = split_head(&rest);
    if path.is_empty() || prompt.is_empty() {
        return webhook_usage.to_string();
    }
    let contract = match contract {
        Some(c) => match c.finished(prompt) {
            Ok(c) => Some(c),
            Err(e) => return format!("! [watch] {e}"),
        },
        None => None,
    };
    let max_body_bytes = match max_body.as_deref().map(str::trim) {
        None => None,
        Some(kib) => match kib.parse::<u64>() {
            Ok(kib) => match trigger_ops::body_cap_kib(Some(kib)) {
                Ok(cap) => cap,
                Err(e) => return format!("! [watch] --max-body: {e}"),
            },
            Err(_) => {
                return "! [watch] --max-body is a size in KiB, e.g. --max-body 32 (16 by \
                        default, 64 at most)"
                    .to_string();
            }
        },
    };
    let reply = add_webhook_trigger(
        runtime,
        source,
        who,
        &WebhookArgs {
            hook_path: path,
            prompt,
            secret: secret.as_deref(),
            filter: filter.as_deref(),
            max_body_bytes,
            tools: tool_list(tools),
            preflight: preflight.is_some(),
            contract: contract.clone(),
        },
    );
    with_contract(reply, contract.as_ref())
}

/// A webhook trigger from fields a surface already holds: the chat command
/// parses its flags into these, the web panel reads its form into them.
/// The reply is the lane's address and the secret still to set, or what is
/// wrong (it starts with `!`).
pub fn add_webhook_trigger(
    runtime: &Runtime,
    source: &str,
    who: &ka_agent_core::Principal,
    args: &WebhookArgs<'_>,
) -> String {
    if let Err(e) = runtime.validate_cron_tools(&who.role, &args.tools) {
        return format!("! [watch] {e}");
    }
    let spec = match trigger_ops::webhook_spec(runtime.store(), source, args) {
        Ok(spec) => spec,
        Err(e) => return format!("! [watch] {e}"),
    };
    match runtime.add_trigger(spec.clone(), None, who) {
        Ok(id) => trigger_ops::webhook_created(runtime.store(), &id, &spec),
        Err(e) => format!("! [watch] {e}"),
    }
}

fn schedule_usage() -> String {
    "usage: /watch schedule <when> <prompt> — in 2h30m · every 1h · every day at 08:00 · every \
     weekday at 9 · every mon,wed,fri at 18:00 · every month on the 1st at 9 — contract flags: \
     --allow <glob> · --forbid <glob> · --confirm <tool> · --outcome <text>"
        .to_string()
}

fn add_schedule(
    runtime: &Runtime,
    source: &str,
    who: &ka_agent_core::Principal,
    tail: &str,
) -> String {
    let (rest, gate) = match take_flag(tail, "--if", true) {
        Ok(v) => v,
        Err(e) => return format!("! [watch] {e}"),
    };
    if gate.is_some() && !gate_allowed(source, who) {
        return gate_refused("watch");
    }
    let (rest, contract) = match take_contract(&rest) {
        Ok(v) => v,
        Err(e) => return format!("! [watch] {e}"),
    };
    let (rest, tools) = match take_flag(&rest, "--tools", true) {
        Ok(v) => v,
        Err(e) => return format!("! [watch] {e}"),
    };
    let tools = tool_list(tools);
    if let Err(e) = runtime.validate_cron_tools(&who.role, &tools) {
        return format!("! [watch] {e}");
    };
    let words: Vec<&str> = rest.split_whitespace().collect();
    let now = runtime.now_zoned();
    let (mut spec, first_at) = match trigger_ops::schedule_spec(&words, source, &now, gate, tools) {
        Ok(v) => v,
        Err(e) if e.starts_with("usage:") => return schedule_usage(),
        Err(e) => return format!("! [watch] {e}"),
    };
    let contract = match contract {
        Some(c) => match c.finished(&spec.text) {
            Ok(c) => Some(c),
            Err(e) => return format!("! [watch] {e}"),
        },
        None => None,
    };
    spec.contract = contract.clone();
    match runtime.add_trigger(spec, Some(first_at), who) {
        Ok(id) => with_contract(
            trigger_ops::schedule_created(&id, first_at, &now, runtime.quiet_hours_hold(first_at)),
            contract.as_ref(),
        ),
        Err(e) => format!("! [watch] {e}"),
    }
}

/// The bare form, `/watch every <when> <name> -- <command> [--wake]`. A
/// watcher is a shell command: the operator's alone, from a local surface.
fn add_shell_watch(
    runtime: &Runtime,
    source: &str,
    who: &ka_agent_core::Principal,
    args: &str,
) -> String {
    let watch_usage = "usage: /watch every <when> <name> -- <command>   (in 2h · every 5m · \
                       every day at 08:00 · every weekday at 9)";
    if who.role != ka_agent_core::ADMIN_ROLE {
        return "! [watch] a watcher runs a shell command on this machine — only the operator \
                can add one"
            .to_string();
    }
    if !ka_agent_core::is_local_source(source) {
        return "! [watch] a watcher runs a shell command on this machine — add it from the \
                terminal, CLI or web panel"
            .to_string();
    }
    let Some((head, command)) = args.split_once(" -- ") else {
        return format!("{watch_usage} — the command follows --");
    };
    // A watcher runs a command, not a model: nothing for a contract.
    if let Some(why) = contract_refused(head) {
        return format!("! [watch] {why}");
    }
    // `--wake` may stand before the separator or as the very last word.
    let (head, wake) = match take_flag(head, "--wake", false) {
        Ok(v) => v,
        Err(e) => return format!("! [watch] {e}"),
    };
    let mut command = command.trim().to_string();
    // `… -- <command> --wake`: the flag may close the command instead.
    let trailing = command
        .trim_end()
        .strip_suffix("--wake")
        .filter(|rest| rest.ends_with(char::is_whitespace))
        .map(|rest| rest.trim_end().to_string());
    let wake = wake.is_some() || trailing.is_some();
    if let Some(rest) = trailing {
        command = rest;
    }
    if command.is_empty() {
        return format!("{watch_usage} — the command follows --");
    }
    let words: Vec<&str> = head.split_whitespace().collect();
    let now = runtime.now_zoned();
    let (spec, name, first_at) =
        match trigger_ops::watcher_spec(&words, source, &command, wake, &now) {
            Ok(v) => v,
            Err(e) if e.starts_with("usage:") => return watch_usage.to_string(),
            Err(e) => return format!("! [watch] {e}"),
        };
    match runtime.add_cron_as(spec.clone(), first_at, who, Some(name.clone())) {
        Ok(id) => trigger_ops::watcher_created(
            &id,
            &name,
            &spec,
            first_at,
            &now,
            runtime.quiet_hours_hold(first_at),
            wake,
        ),
        Err(e) => format!("! [watch] {e}"),
    }
}

/// `/watch rm|pause|resume|run|runs <id>` over a trigger or a shell
/// watcher. `rm` is every removal word, `runs` the history.
fn operate(runtime: &Runtime, who: &ka_agent_core::Principal, verb: &str, tail: &str) -> String {
    let removing = matches!(verb, "rm" | "remove" | "unwatch" | "delete");
    let history = matches!(verb, "runs" | "history");
    // Every removal word is `rm`, the history is `runs`.
    let verb = if removing {
        "rm"
    } else if history {
        "runs"
    } else {
        verb
    };
    let (id, _) = split_head(tail);
    if id.is_empty() {
        return "usage: /watch rm|pause|resume|run|runs <id>".to_string();
    }
    let found: Watch = match trigger_ops::resolve_watch(runtime.store(), id, &who.username) {
        Ok(found) => found,
        Err(e) => return format!("! [watch] {e}"),
    };
    let (noun, short) = (
        found.noun(),
        ka_agent_core::ids::short_id(found.task().id.as_str()),
    );
    if verb == "runs" {
        return match runtime.store().runs_for(found.task().id.as_str(), 20) {
            Ok(runs) if runs.is_empty() => format!("{noun} {short}: no runs yet"),
            Ok(runs) => trigger_ops::runs_text(&runs, &runtime.now_zoned()),
            Err(e) => format!("! [watch] {e}"),
        };
    }
    let store = runtime.store();
    let said = match verb {
        "rm" => trigger_ops::remove_watch(store, &found).map(|()| "removed".to_string()),
        "pause" => trigger_ops::pause_watch(store, &found).map(|()| "paused".to_string()),
        "resume" => trigger_ops::resume_watch(store, &found, &runtime.now_zoned())
            .map(|(what, next)| resumed(what, next, runtime)),
        "run" => trigger_ops::fire_watch(store, &found)
            .map(|()| "armed — fires on the next tick".to_string()),
        _ => return "usage: /watch rm|pause|resume|run|runs <id>".to_string(),
    };
    match said {
        Ok(said) => format!("{noun} {short} {said}"),
        Err(e) => format!("! [watch] {e}"),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::{flag_at, split_head, take_flag};

    #[test]
    fn a_flag_is_found_as_a_whole_word_wherever_it_stands() {
        let (rest, filter) = take_flag(
            "ci/ping tell me --filter '\"status\": \"failed\"' --preflight",
            "--filter",
            true,
        )
        .unwrap();
        assert_eq!(filter.as_deref(), Some("\"status\": \"failed\""));
        assert_eq!(rest, "ci/ping tell me --preflight");
        // Leading, bare, and valueless.
        assert_eq!(
            take_flag("--secret lane", "--secret", true).unwrap(),
            (String::new(), Some("lane".to_string()))
        );
        let (rest, flag) = take_flag("a b --preflight c", "--preflight", false).unwrap();
        assert_eq!((rest.as_str(), flag.as_deref()), ("a b c", Some("")));
        // A value is required, a quote must close, a longer flag is not
        // this one.
        assert_eq!(
            take_flag("x --filter", "--filter", true).unwrap_err(),
            "--filter needs a value"
        );
        assert!(
            take_flag("x --filter 'open", "--filter", true)
                .unwrap_err()
                .contains("unterminated")
        );
        assert_eq!(flag_at("--max-body 3", "--max-body"), Some(0));
        assert_eq!(flag_at("--max-body 3", "--max"), None);
        assert_eq!(split_head("  every 5m  build "), ("every", "5m  build"));
    }
}
