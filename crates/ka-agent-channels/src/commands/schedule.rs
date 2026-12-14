//! Scheduling commands: remind, reminders, cron, calendar — plus the shared
//! rendering helpers they use (`cadence`, `cron_list_text`, `cron_add`).

use super::{CmdFuture, Ctx, Outcome};
use ka_agent_core::TaskContract;
use ka_agent_core::ids::short_id;
use ka_agent_runtime::Runtime;

use super::watch::take_flag;

/// The cadence column of `/reminders`, `/cron list` and `/watch`.
pub(super) fn cadence(spec: Option<&ka_agent_core::CronSpec>) -> String {
    match spec {
        Some(s) if s.at_local.is_some() => {
            format!(
                "↻ {} {}",
                s.day_rule().describe(),
                s.at_local.clone().unwrap_or_default()
            )
        }
        Some(s) if s.recurrence_ms.is_some_and(|r| r > 0) => {
            format!(
                "↻ every {}",
                super::fmt_interval(s.recurrence_ms.unwrap_or(0))
            )
        }
        _ => "⏰".to_string(),
    }
}

/// One line per live task: `[id8] cadence next-fire title`.
pub fn cron_list_text(tasks: &[ka_agent_core::Task], now: &jiff::Zoned) -> String {
    tasks
        .iter()
        .map(|t| {
            let spec = t
                .payload
                .as_deref()
                .and_then(ka_agent_core::CronSpec::from_payload);
            let next = t
                .scheduled_at_ms
                .map(|at| ka_agent_core::when::describe(at, now))
                .unwrap_or_else(|| "-".to_string());
            let paused = if t.status == ka_agent_core::TaskStatus::Interrupted {
                " [paused]"
            } else {
                ""
            };
            let text: String = t.title.chars().take(40).collect();
            let role = spec
                .as_ref()
                .and_then(|s| s.role.clone())
                .unwrap_or_else(|| ka_agent_core::ADMIN_ROLE.to_string());
            let tools = spec
                .as_ref()
                .filter(|s| !s.tools.is_empty())
                .map(|s| format!(" tools=[{}]", s.tools.join(",")))
                .unwrap_or_default();
            // A watcher is a cron by storage, not by nature: say which.
            let kind = if spec.as_ref().is_some_and(|s| s.mode.is_shell_watch()) {
                " watcher (no model)"
            } else if spec.as_ref().is_some_and(|s| s.gate_must_print) {
                " wake-watch"
            } else {
                ""
            };
            // A contracted job shows what bounds it.
            let contract = spec
                .as_ref()
                .and_then(|s| s.contract.as_ref())
                .map(|c| format!(" contract=[{}]", c.summary()))
                .unwrap_or_default();
            format!(
                "[{}] {} {} {} role={}{}{}{}{}",
                short_id(t.id.as_str()),
                cadence(spec.as_ref()),
                next,
                text,
                role,
                kind,
                tools,
                contract,
                paused
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Whether a gate — a shell command — may be created here: only the
/// operator's, and only from a local surface (the web panel is a subject's
/// surface too). Shared by `/cron add` and `/watch schedule`.
pub(super) fn gate_allowed(source: &str, who: &ka_agent_core::Principal) -> bool {
    who.role == ka_agent_core::ADMIN_ROLE && ka_agent_core::is_local_source(source)
}

/// What a refused gate says, in the vocabulary of the command refusing it
/// (`cron`, `watch`). A refusal starts with `!`, so a surface can tell it
/// from a creation.
pub(super) fn gate_refused(area: &str) -> String {
    format!(
        "! [{area}] a gate is a shell command only the operator can add, from the terminal, CLI \
         or web panel"
    )
}

/// The contract flags, as every task-creating surface reads them.
pub(super) const CONTRACT_FLAGS: [&str; 4] = ["--allow", "--forbid", "--confirm", "--outcome"];

/// The contract flags out of a task command's text, wherever they stand
/// before the task's own tail (a value may be quoted to carry spaces).
/// `None` when there was no flag; `Err` is the operator-facing reason.
pub(super) fn take_contract(args: &str) -> Result<(String, Option<TaskContract>), String> {
    let mut rest = args.to_string();
    let (mut allowed, mut forbid, mut confirm, mut outcome): (
        Vec<String>,
        Vec<String>,
        Vec<String>,
        String,
    ) = (Vec::new(), Vec::new(), Vec::new(), String::new());
    let mut seen = false;
    for name in CONTRACT_FLAGS {
        loop {
            let (left, value) = take_flag(&rest, name, true)?;
            rest = left;
            let Some(value) = value else { break };
            seen = true;
            match name {
                "--allow" => allowed.push(value),
                "--forbid" => forbid.push(value),
                "--confirm" => confirm.push(value),
                _ => {
                    if !outcome.is_empty() {
                        return Err("give --outcome once".to_string());
                    }
                    outcome = value;
                }
            }
        }
    }
    if !seen {
        return Ok((rest, None));
    }
    Ok((
        rest,
        // The outcome is filled from the task's own text by `TaskContract::finished`.
        Some(TaskContract::new(outcome, &allowed, &forbid, &confirm)?),
    ))
}

/// Why a task that runs no model turn refuses contract flags, when its
/// text carries any: a reminder or a shell watcher has nothing to bound.
pub(super) fn contract_refused(args: &str) -> Option<&'static str> {
    CONTRACT_FLAGS
        .iter()
        .any(|f| super::watch::flag_at(args, f).is_some())
        .then_some(
            "this task runs no model turn, so a contract has nothing to bound — drop --allow, \
             --forbid, --confirm and --outcome",
        )
}

/// A creation reply naming the contract it was made under, and the shell
/// hint when the contract bounds paths but not `bash`.
pub(super) fn with_contract(reply: String, contract: Option<&TaskContract>) -> String {
    ka_agent_core::reply_with_contract(reply, contract)
}

/// `/cron add …` → reply text, as the terminal's own console asks it.
pub fn cron_add(runtime: &Runtime, args: &str) -> String {
    cron_add_for(
        runtime,
        args,
        "console",
        &ka_agent_core::Principal::operator(),
    )
}

/// Shared by `/cron add` and `ka-agent cron add`. A gate is a shell
/// command: [`gate_allowed`] decides. `who` is the creator: the job fires
/// in that role's session and may narrow (never widen) its toolset.
pub fn cron_add_for(
    runtime: &Runtime,
    args: &str,
    source: &str,
    who: &ka_agent_core::Principal,
) -> String {
    let role = who.role.as_str();
    let now = runtime.now_zoned();
    // `--if '<shell command>'` may appear anywhere; pull it out first so
    // the schedule words parse exactly as before.
    let (args, gate) = match split_gate(args) {
        Ok(v) => v,
        Err(e) => return format!("! [cron] {e}"),
    };
    if gate.is_some() && !gate_allowed(source, who) {
        return gate_refused("cron");
    }
    let (args, contract) = match take_contract(&args) {
        Ok(v) => v,
        Err(e) => return format!("! [cron] {e}"),
    };
    let (args, tools) = match split_tools(&args) {
        Ok(v) => v,
        Err(e) => return format!("! [cron] {e}"),
    };
    let words: Vec<&str> = args.split_whitespace().collect();
    let (mut spec, first_at) = match ka_agent_core::CronSpec::from_words(&words, source, &now) {
        Ok(v) => v,
        Err(e) if e.starts_with("usage:") => return cron_add_usage(),
        Err(e) => return format!("! [cron] {e}"),
    };
    spec.gate = gate;
    let contract = match contract {
        Some(c) => match c.finished(&spec.text) {
            Ok(c) => Some(c),
            Err(e) => return format!("! [cron] {e}"),
        },
        None => None,
    };
    spec.contract = contract.clone();
    if !tools.is_empty() {
        if let Err(e) = runtime.validate_cron_tools(role, &tools) {
            return format!("! [cron] {e}");
        }
        spec.tools = tools;
    }
    if role != ka_agent_core::ADMIN_ROLE {
        spec.role = Some(role.to_string());
    }
    match runtime.add_cron(spec, first_at, who) {
        Ok(id) => {
            let mut reply = format!(
                "cron {} scheduled — {}",
                short_id(id.as_str()),
                ka_agent_core::when::describe(first_at, &now)
            );
            // A first fire inside quiet hours waits for them to end: say
            // so now, not hours later when nothing ran.
            if let Some(until) = runtime.quiet_hours_hold(first_at) {
                reply.push_str(&format!(
                    " — held until {} by quiet hours",
                    ka_agent_core::when::describe(until, &now)
                ));
            }
            with_contract(reply, contract.as_ref())
        }
        Err(e) => format!("! [cron] {e}"),
    }
}

/// Split a `--tools a,b` flag out of the cron arguments: exact hand names
/// the job may use (the role's toolset is the ceiling).
fn split_tools(args: &str) -> Result<(String, Vec<String>), String> {
    let Some(pos) = args.find(" --tools ") else {
        return Ok((args.to_string(), Vec::new()));
    };
    let (head, tail) = args.split_at(pos);
    let tail = tail.trim_start();
    let tail = tail.strip_prefix("--tools").unwrap_or(tail).trim_start();
    let (list, rest) = match tail.split_once(' ') {
        Some((list, rest)) => (list, rest),
        None => (tail, ""),
    };
    let tools: Vec<String> = list
        .split(',')
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .collect();
    if tools.is_empty() {
        return Err("--tools needs a comma-separated list (e.g. --tools read,grep)".into());
    }
    Ok((format!("{head} {}", rest.trim()).trim().to_string(), tools))
}

/// Split a `--if '<command>'` flag out of the cron arguments.
fn split_gate(args: &str) -> Result<(String, Option<String>), String> {
    let Some(pos) = args.find(" --if ") else {
        return Ok((args.to_string(), None));
    };
    let (head, tail) = args.split_at(pos);
    let tail = tail.trim_start();
    let tail = tail.strip_prefix("--if").unwrap_or(tail).trim_start();
    // Quoted or bare: the command runs to the end (it is the last flag
    // before the text in the documented form).
    let (command, rest) = if let Some(q) = tail.chars().next().filter(|c| *c == '\'' || *c == '"') {
        match tail[1..].find(q) {
            Some(end) => (tail[1..1 + end].to_string(), &tail[2 + end..]),
            None => return Err("unterminated --if quote".into()),
        }
    } else {
        match tail.split_once(' ') {
            Some((cmd, rest)) => (cmd.to_string(), rest),
            None => (tail.to_string(), ""),
        }
    };
    if command.trim().is_empty() {
        return Err("--if needs a shell command".into());
    }
    Ok((
        format!("{head} {}", rest.trim()).trim().to_string(),
        Some(command),
    ))
}

fn cron_add_usage() -> String {
    "usage: /cron add in <duration> <text>\n      /cron add every <duration> <text>\n      /cron add every day at 08:00 <text>\n      /cron add every weekday at 9 <text>\n      /cron add every mon,wed,fri at 18:00 <text>\n      /cron add every month on the 1st at 9 <text>\n      contract flags, anywhere before the text: --allow <glob> · --forbid <glob> · --confirm <tool> · --outcome <text>\n      (--allow is workspace-relative: a write outside it asks a person, and a trigger fire, where nobody can answer, is denied; path clauses do not bind shell commands — add --confirm bash)".into()
}

/// Cancel a reminder or cron by prefix; shared by `/remind rm` and
/// `/cron rm`. Scoped to `role`: a subject never cancels the operator's
/// (or another role's) job.
async fn cancel_by_prefix(runtime: &Runtime, username: &str, prefix: &str) -> Outcome {
    match runtime.cancel_scheduled_for(username, prefix.trim()) {
        Ok(ka_agent_runtime::CancelOutcome::Cancelled(title)) => {
            Outcome::Reply(format!("cancelled: {title}"))
        }
        Ok(ka_agent_runtime::CancelOutcome::NotFound) => {
            Outcome::Reply(format!("! [cancel] no scheduled task matches {prefix:?}"))
        }
        Ok(ka_agent_runtime::CancelOutcome::Ambiguous(ids)) => Outcome::Reply(format!(
            "! [cancel] ambiguous — matches: {}",
            ids.join(", ")
        )),
        Err(e) => Outcome::Reply(format!("! [cancel] {e}")),
    }
}

pub(super) fn run_remind<'a>(ctx: Ctx<'a>) -> CmdFuture<'a> {
    Box::pin(async move {
        let runtime = ctx.runtime;
        let rest = ctx.args;
        if rest.is_empty() {
            return Outcome::Reply(remind_usage());
        }
        if let Some(why) = contract_refused(rest) {
            return Outcome::Reply(format!("! [remind] {why}"));
        }
        let words: Vec<&str> = rest.split_whitespace().collect();
        if words.first().is_some_and(|w| *w == "rm") {
            let prefix = words.get(1).copied().unwrap_or("").to_string();
            if prefix.is_empty() {
                return Outcome::Reply("usage: /remind rm <id>".into());
            }
            return cancel_by_prefix(runtime, &ctx.principal.username, &prefix).await;
        }
        if words.first().is_some_and(|w| *w == "every") {
            return Outcome::Reply(
                "! [remind] /remind is for one notification — a repeating job is /cron add every <duration> <text>".into(),
            );
        }
        // Leading `in` is grammar ("in 2h30m"), not part of the text.
        let now = runtime.now_zoned();
        let when = match ka_agent_core::when::parse_when(&words, &now) {
            Some(w) => w,
            None => return Outcome::Reply(remind_usage()),
        };
        let text = words[when.consumed..].join(" ").trim().to_string();
        if text.is_empty() {
            return Outcome::Reply(remind_usage());
        }
        match runtime.add_reminder_at(when.at_ms, &text, &ctx.principal) {
            Ok(id) => Outcome::Reply(format!(
                "⏰ {} — {} · id {}",
                ka_agent_core::when::describe(when.at_ms, &now),
                text,
                short_id(id.as_str())
            )),
            Err(e) => Outcome::Reply(format!("! [remind] {e}")),
        }
    })
}

pub(super) fn run_reminders<'a>(ctx: Ctx<'a>) -> CmdFuture<'a> {
    Box::pin(async move {
        let runtime = ctx.runtime;
        match runtime.scheduled_tasks_for(&ctx.principal.username) {
            Ok(rows) if rows.is_empty() => {
                Outcome::Reply("no reminders or crons — /remind <when> <text> schedules one".into())
            }
            Ok(rows) => {
                let now = runtime.now_zoned();
                let lines: Vec<String> = rows
                    .iter()
                    .map(|t| {
                        let spec = t
                            .payload
                            .as_deref()
                            .and_then(ka_agent_core::CronSpec::from_payload);
                        let next = t
                            .scheduled_at_ms
                            .map(|at| ka_agent_core::when::describe(at, &now))
                            .unwrap_or_else(|| "-".to_string());
                        let text: String = t.title.chars().take(50).collect();
                        // A row left `interrupted` (paused, or a crash
                        // mid-fire) fires again only once it is resumed.
                        let paused = if t.status == ka_agent_core::TaskStatus::Interrupted {
                            " [paused]"
                        } else {
                            ""
                        };
                        // A watcher is a cron by storage, not by nature.
                        let watcher = if t.kind == "cron"
                            && spec
                                .as_ref()
                                .is_some_and(|s| s.mode.is_shell_watch() || s.gate_must_print)
                        {
                            " (watcher)"
                        } else {
                            ""
                        };
                        format!(
                            "[{}] {}{} {} {}{watcher}",
                            short_id(t.id.as_str()),
                            cadence(spec.as_ref()),
                            paused,
                            next,
                            text
                        )
                    })
                    .collect();
                Outcome::Reply(lines.join("\n"))
            }
            Err(e) => Outcome::Reply(format!("! [reminders] {e}")),
        }
    })
}

pub(super) fn run_cron<'a>(ctx: Ctx<'a>) -> CmdFuture<'a> {
    Box::pin(async move {
        let runtime = ctx.runtime;
        let rest = ctx.args;
        let reply = match rest {
            "" | "list" => match runtime.list_crons_for_user(&ctx.principal.username) {
                Ok(rows) if rows.is_empty() => "no crons (use /cron add)".to_string(),
                Ok(rows) => cron_list_text(&rows, &runtime.now_zoned()),
                Err(e) => format!("! [cron] {e}"),
            },
            other => match other.split_once(' ') {
                Some(("add", args)) => cron_add_for(runtime, args, ctx.source, &ctx.principal),
                Some(("rm", id)) => {
                    return cancel_by_prefix(runtime, &ctx.principal.username, id).await;
                }
                _ => cron_add_usage(),
            },
        };
        Outcome::Reply(reply)
    })
}

pub(super) fn run_calendar<'a>(ctx: Ctx<'a>) -> CmdFuture<'a> {
    Box::pin(async move { calendar_command(ctx.runtime, ctx.args, &ctx.principal).await })
}

fn remind_usage() -> String {
    "usage: /remind <when> <text> — when: in 2h30m · at 18:30 · tomorrow 9am · fri 17:00 · 2026-11-03 10:00".into()
}

/// `/calendar add <src>`: an anchored daily digest at the configured local
/// time; `/calendar today`: render now.
async fn calendar_command(
    runtime: &Runtime,
    rest: &str,
    who: &ka_agent_core::Principal,
) -> Outcome {
    let (verb, arg) = match rest.split_once(' ') {
        Some((v, a)) => (v, a.trim()),
        None => (rest, ""),
    };
    let digest_time = runtime.config().calendar.digest_time.clone();
    let tz_name = runtime
        .config()
        .time_zone()
        .iana_name()
        .unwrap_or("UTC")
        .to_string();
    match verb {
        "add" if !arg.is_empty() => {
            // A private conversation may schedule nothing that outlives it.
            if runtime.session_private_for(who) {
                return Outcome::Reply(
                    "! [calendar] this is a private conversation — nothing it schedules may outlive it; /new first".into(),
                );
            }
            // The source is checked before anything is replaced.
            if arg.starts_with("http://") || arg.starts_with("https://") {
                let host = url::Url::parse(arg)
                    .ok()
                    .and_then(|u| u.host_str().map(str::to_string))
                    .unwrap_or_default();
                if host.is_empty() {
                    return Outcome::Reply(format!(
                        "! [calendar] bad url {arg:?} — use a full http(s) address or a file path"
                    ));
                }
                let scope = format!("http:get:{host}");
                let granted = crate::grants::Grants::load(runtime.store())
                    .map(|g| g.check(&scope))
                    .unwrap_or(false);
                if !granted {
                    return Outcome::Reply(format!(
                        "! [calendar] needs a grant first — on your computer run: ka-agent grant \
                         add {scope}"
                    ));
                }
            } else if !std::path::Path::new(arg).exists() {
                return Outcome::Reply(format!(
                    "! [calendar] no such file: {arg} — the digest reads an .ics file or \
                     directory on this machine"
                ));
            }
            let Some((hh, mm)) = ka_agent_core::when::parse_hhmm(&digest_time) else {
                return Outcome::Reply(format!(
                    "! [calendar] calendar.digest_time {digest_time:?} must be HH:MM (24h)"
                ));
            };
            let now = runtime.now_zoned();
            let mut spec = ka_agent_core::CronSpec {
                text: arg.to_string(),
                source: "operator".into(),
                recurrence_ms: Some(86_400_000),
                mode: ka_agent_core::CronMode::NoAgent("calendar".into()),
                at_local: Some(digest_time.clone()),
                weekdays: Vec::new(),
                month_day: None,
                gate: None,
                role: None,
                username: None,
                tools: Vec::new(),
                gate_must_print: false,
                contract: None,
            };
            spec.username = Some(who.username.clone());
            let first_at =
                ka_agent_core::when::next_local(hh, mm, &ka_agent_core::when::DayRule::Daily, &now);
            match runtime.add_cron(spec, first_at, who) {
                Ok(id) => {
                    // One digest at a time: the caller's earlier calendar
                    // cron gives way — only now that the new one exists.
                    if let Ok(rows) = runtime.list_crons_for_user(&who.username) {
                        for t in rows {
                            let is_calendar = t.id != id
                                && t.payload
                                    .as_deref()
                                    .and_then(ka_agent_core::CronSpec::from_payload)
                                    .is_some_and(|s| {
                                        s.mode == ka_agent_core::CronMode::NoAgent("calendar".into())
                                    });
                            if is_calendar {
                                let _ = runtime
                                    .cancel_scheduled_for(&who.username, t.id.as_str());
                            }
                        }
                    }
                    Outcome::Reply(format!(
                        "calendar digest daily at {digest_time} ({tz_name}) — /calendar today renders it now"
                    ))
                }
                Err(e) => Outcome::Reply(format!("! [calendar] {e}")),
            }
        }
        "today" => {
            let configured = runtime.list_crons_for_user(&who.username).ok().and_then(|rows| {
                rows.iter().find_map(|t| {
                    ka_agent_core::CronSpec::from_payload(t.payload.as_deref()?)
                        .filter(|s| s.mode == ka_agent_core::CronMode::NoAgent("calendar".into()))
                })
            });
            match configured {
                Some(spec) => match runtime.run_no_agent("calendar", &spec.text) {
                    Ok(d) => Outcome::Reply(d),
                    Err(e) => Outcome::Reply(format!("! [calendar] {e}")),
                },
                None => Outcome::Reply(
                    "! [calendar] no calendar configured (use /calendar add <url-or-path>)".into(),
                ),
            }
        }
        _ => Outcome::Reply(
            "usage: /calendar add <url-or-path> · /calendar today · /cron rm <id> removes the digest".into(),
        ),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn cadence_renders_anchored_and_intervals() {
        let anchored = ka_agent_core::CronSpec {
            text: "x".into(),
            source: "t".into(),
            recurrence_ms: Some(86_400_000),
            mode: ka_agent_core::CronMode::Agent,
            at_local: Some("08:00".into()),
            weekdays: Vec::new(),
            month_day: None,
            gate: None,
            role: None,
            username: None,
            tools: Vec::new(),
            gate_must_print: false,
            contract: None,
        };
        let weekly = ka_agent_core::CronSpec {
            weekdays: vec![0],
            month_day: None,
            gate: None,
            role: None,
            username: None,
            tools: Vec::new(),
            gate_must_print: false,
            contract: None,
            at_local: Some("09:00".into()),
            ..anchored.clone()
        };
        assert_eq!(cadence(Some(&anchored)), "↻ daily 08:00");
        assert_eq!(cadence(Some(&weekly)), "↻ mon 09:00");
        let interval = ka_agent_core::CronSpec {
            recurrence_ms: Some(3_600_000),
            at_local: None,
            ..anchored
        };
        assert_eq!(cadence(Some(&interval)), "↻ every 1h");
    }
}
