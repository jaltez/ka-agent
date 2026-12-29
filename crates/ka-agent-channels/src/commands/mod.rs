//! The shared command router (SEED.md §3.6): every channel parses the same
//! `/commands` and gets the same replies; only the transport differs.
//! Free text is returned as [`Outcome::NotACommand`] for the channel to
//! hand to the runtime as a message.
//!
//! One table drives everything: [`COMMANDS`] lists every command with its
//! aliases, reach, Telegram-menu flag and handler; [`route`], [`help_text`],
//! [`help_for`] and the Telegram `setMyCommands` menu all iterate it, so
//! help, menu and routing can never drift apart. Help, the typo
//! suggestion and terminal completion show a sender only what `route`
//! lets them run ([`commands_for`]).

mod approvals;
mod memory;
mod misc;
mod plans;
mod rules;
mod schedule;
mod session;
mod update;
mod voice;
mod watch;
/// The interactive pickers (`/model`, `/mode`, `/effort`) exported for
/// the surfaces that render them natively (Telegram's keyboards build
/// on the same strings).
pub use session::{EFFORTS, MODES, model_header, model_picker, model_vendor_listing};
mod skills;

pub use misc::{fmt_interval, local_compact};
pub use schedule::{cron_add, cron_list_text};
pub use watch::add_webhook_trigger;

use ka_agent_runtime::Runtime;
use std::pin::Pin;
#[derive(Debug, PartialEq)]
pub enum Outcome {
    /// Send this text back to the sender.
    Reply(String),
    /// Handled, nothing to send (e.g. `/stop` succeeded quietly).
    Silent,
    /// Not a command: the channel forwards it to `Runtime::handle_message`.
    NotACommand,
}

/// The boxed future returned by every command handler.
pub type CmdFuture<'a> = Pin<Box<dyn Future<Output = Outcome> + Send + 'a>>;

/// Everything a handler needs: the runtime, the channel identity and the
/// trimmed text after the command word.
pub struct Ctx<'a> {
    pub runtime: &'a Runtime,
    pub source: &'a str,
    pub args: &'a str,
    /// Who is asking: every stateful command acts on this user.
    pub principal: ka_agent_core::Principal,
}

/// Where a command can be used: everywhere, or only from local surfaces
/// (terminal, CLI, web panel).
pub enum Reach {
    Everywhere,
    Local,
}

/// One command, for `/help`, `/help <name>` and the Telegram command menu.
pub struct CommandSpec {
    pub name: &'static str,
    pub args: &'static str,
    pub summary: &'static str,
    pub example: &'static str,
    /// Listed in Telegram's bot-command menu (fits its 256-char limit).
    pub telegram: bool,
    /// Alternate names (`/start` for `/help`), without the leading slash.
    pub aliases: &'static [&'static str],
    /// Whether the command works from remote channels.
    pub reach: Reach,
    pub run: fn(Ctx<'_>) -> CmdFuture<'_>,
}

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "help",
        args: "[command]",
        summary: "list commands, or explain one",
        example: "/help remind",
        telegram: true,
        aliases: &["start"],
        reach: Reach::Everywhere,
        run: misc::run_help,
    },
    CommandSpec {
        name: "agent",
        args: "[name]",
        summary: "run this conversation as a shared agent (persona, skills, knowledge)",
        example: "/agent reviewer",
        telegram: true,
        aliases: &[],
        reach: Reach::Everywhere,
        run: session::run_agent,
    },
    CommandSpec {
        name: "status",
        args: "",
        summary: "session, model, spend, queue, next task",
        example: "/status",
        telegram: true,
        aliases: &[],
        reach: Reach::Everywhere,
        run: session::run_status,
    },
    CommandSpec {
        name: "diff",
        args: "",
        summary: "the session's cumulative file diff (the whole diff is attached)",
        example: "/diff",
        telegram: true,
        aliases: &[],
        reach: Reach::Everywhere,
        run: session::run_diff,
    },
    CommandSpec {
        name: "context",
        args: "",
        summary: "what fills the context window (system, user, assistant, tools)",
        example: "/context",
        telegram: true,
        aliases: &[],
        reach: Reach::Everywhere,
        run: session::run_context,
    },
    CommandSpec {
        name: "btw",
        args: "<question>",
        summary: "a quick side question on the fast model, off the transcript",
        example: "/btw what changed today?",
        telegram: true,
        aliases: &[],
        reach: Reach::Everywhere,
        run: session::run_btw,
    },
    CommandSpec {
        name: "new",
        args: "[private]",
        summary: "start a fresh session (stops the current worker); `private` = incognito — nothing is remembered",
        example: "/new private",
        telegram: true,
        aliases: &[],
        reach: Reach::Everywhere,
        run: session::run_new,
    },
    CommandSpec {
        name: "stop",
        args: "",
        summary: "abort the running reply",
        example: "/stop",
        telegram: true,
        aliases: &[],
        reach: Reach::Everywhere,
        run: session::run_stop,
    },
    CommandSpec {
        name: "resume",
        args: "",
        summary: "continue after a pause (budget or provider key)",
        example: "/resume",
        telegram: true,
        aliases: &[],
        reach: Reach::Everywhere,
        run: session::run_resume,
    },
    CommandSpec {
        name: "retry",
        args: "",
        summary: "re-send the last failed or interrupted question",
        example: "/retry",
        telegram: true,
        aliases: &[],
        reach: Reach::Everywhere,
        run: session::run_retry,
    },
    CommandSpec {
        name: "cleanup",
        args: "",
        summary: "remove the bot's recent error and status notices",
        example: "/cleanup",
        telegram: true,
        aliases: &[],
        reach: Reach::Everywhere,
        run: misc::run_cleanup,
    },
    CommandSpec {
        name: "update",
        args: "[check]",
        summary: "install the newest release (needs write access to the binary; restarts the daemon)",
        example: "/update",
        telegram: true,
        aliases: &[],
        reach: Reach::Everywhere,
        run: update::run_update,
    },
    CommandSpec {
        name: "model",
        args: "[provider/model]",
        summary: "show or switch the model",
        example: "/model anthropic/claude-sonnet-5",
        telegram: true,
        aliases: &[],
        reach: Reach::Everywhere,
        run: session::run_model,
    },
    CommandSpec {
        name: "mode",
        args: "[ask|accept_edits|allow|readonly]",
        summary: "how much the agent may do without asking",
        example: "/mode readonly",
        telegram: true,
        aliases: &[],
        reach: Reach::Everywhere,
        run: session::run_mode,
    },
    CommandSpec {
        name: "remember",
        args: "<fact>",
        summary: "keep a durable fact",
        example: "/remember I am allergic to shellfish",
        telegram: true,
        aliases: &[],
        reach: Reach::Everywhere,
        run: memory::run_remember,
    },
    CommandSpec {
        name: "forget",
        args: "<id>",
        summary: "remove a remembered fact (see /memory)",
        example: "/forget a1b2c3d4",
        telegram: true,
        aliases: &[],
        reach: Reach::Everywhere,
        run: memory::run_forget,
    },
    CommandSpec {
        name: "memory",
        args: "[files|review|search <q>|index [status|rebuild]|dream|log|undo|accept <id> [supersede <old>]|reject <id>|expire <id> <YYYY-MM-DD|clear>|skill <id>]",
        summary: "what is remembered, search, index, and reviewable dream candidates",
        example: "/memory search deploy",
        telegram: true,
        aliases: &[],
        reach: Reach::Everywhere,
        run: memory::run_memory,
    },
    CommandSpec {
        name: "history",
        args: "[query|show <id>]",
        summary: "past turns of this session",
        example: "/history volcano",
        telegram: true,
        aliases: &[],
        reach: Reach::Everywhere,
        run: memory::run_history,
    },
    CommandSpec {
        name: "remind",
        args: "<when> <text>",
        summary: "remind me at a time (2h30m, 18:30, tomorrow 9am)",
        example: "/remind tomorrow 9am call mom",
        telegram: true,
        aliases: &[],
        reach: Reach::Everywhere,
        run: schedule::run_remind,
    },
    CommandSpec {
        name: "reminders",
        args: "",
        summary: "upcoming reminders and crons",
        example: "/reminders",
        telegram: true,
        aliases: &[],
        reach: Reach::Everywhere,
        run: schedule::run_reminders,
    },
    CommandSpec {
        name: "cron",
        args: "[add|rm] · contract flags: --allow --forbid --confirm --outcome",
        summary: "scheduled prompts (in 10m, every 1h, daily 08:00); a job may carry a contract",
        example: "/cron add every day at 08:00 summarize my inbox",
        telegram: true,
        aliases: &[],
        reach: Reach::Everywhere,
        run: schedule::run_cron,
    },
    CommandSpec {
        name: "watch",
        args: "[list|webhook|schedule|every <when> <name> -- <command>] · schedule/webhook take \
                 --allow --forbid --confirm --outcome",
        summary: "watchers: a command on a schedule (no model), a webhook, or a prompt outside this chat",
        example: "/watch every 5m build -- make test",
        telegram: true,
        aliases: &[],
        reach: Reach::Everywhere,
        run: watch::run_watch,
    },
    CommandSpec {
        name: "calendar",
        args: "add <src>|today",
        summary: "daily calendar digest",
        example: "/calendar add https://…/calendar.ics",
        telegram: true,
        aliases: &[],
        reach: Reach::Everywhere,
        run: schedule::run_calendar,
    },
    CommandSpec {
        name: "plan",
        args: "draft <goal>|list|show <id>|set <id> <markdown>|approve <id>|run <id>|stop <id>",
        summary: "editable plan artifact: approve arms its Verify shell command; run executes with bounded repairs",
        example: "/plan draft migrate the blog to mdx",
        telegram: true,
        aliases: &[],
        reach: Reach::Everywhere,
        run: plans::run_plan,
    },
    CommandSpec {
        name: "skills",
        args: "",
        summary: "enabled skills",
        example: "/skills",
        telegram: true,
        aliases: &[],
        reach: Reach::Everywhere,
        run: skills::run_skills,
    },
    CommandSpec {
        name: "skill",
        args: "<name> <text>",
        summary: "run one turn with a skill loaded",
        example: "/skill review this diff",
        telegram: true,
        aliases: &[],
        reach: Reach::Everywhere,
        run: skills::run_skill,
    },
    CommandSpec {
        name: "skill_doctor",
        args: "",
        summary: "skills: context cost and attach counts",
        example: "/skill_doctor",
        telegram: true,
        aliases: &["skill-doctor"],
        reach: Reach::Everywhere,
        run: skills::run_skill_doctor,
    },
    CommandSpec {
        name: "approvals",
        args: "",
        summary: "pending approvals",
        example: "/approvals",
        telegram: true,
        aliases: &[],
        reach: Reach::Everywhere,
        run: approvals::run_approvals,
    },
    CommandSpec {
        name: "y",
        args: "[id] [session|always]",
        summary: "allow a pending approval (`session`: until /new · `always`: durable rule)",
        example: "/y",
        telegram: true,
        aliases: &[],
        reach: Reach::Everywhere,
        run: approvals::run_y,
    },
    CommandSpec {
        name: "rules",
        args: "[rm <id>]",
        summary: "durable allow-rules (`/y <id> always` adds them)",
        example: "/rules",
        telegram: true,
        aliases: &[],
        reach: Reach::Everywhere,
        run: rules::run_rules,
    },
    CommandSpec {
        name: "n",
        args: "[id]",
        summary: "deny a pending approval",
        example: "/n",
        telegram: true,
        aliases: &[],
        reach: Reach::Everywhere,
        run: approvals::run_n,
    },
    CommandSpec {
        name: "persona",
        args: "",
        summary: "show the assistant's persona",
        example: "/persona",
        telegram: false,
        aliases: &[],
        reach: Reach::Everywhere,
        run: session::run_persona,
    },
    CommandSpec {
        name: "effort",
        args: "[level]",
        summary: "reasoning effort for this session (off|low|medium|high|max)",
        example: "/effort high",
        telegram: false,
        aliases: &[],
        reach: Reach::Everywhere,
        run: session::run_effort,
    },
    CommandSpec {
        name: "voice",
        args: "[out on|off]",
        summary: "voice notes in, spoken replies out (Telegram and Matrix)",
        example: "/voice out on",
        telegram: true,
        aliases: &[],
        reach: Reach::Everywhere,
        run: voice::run_voice,
    },
    CommandSpec {
        name: "undo",
        args: "",
        summary: "revert the last file change of this session",
        example: "/undo",
        telegram: false,
        aliases: &[],
        reach: Reach::Everywhere,
        run: session::run_undo,
    },
    CommandSpec {
        name: "rewind",
        args: "[n]",
        summary: "list checkpoints taken before allowed writes, or restore one (code only; ask-gated writes only — grant-preapproved and accept_edits/allow edits raise no card)",
        example: "/rewind 1",
        telegram: false,
        aliases: &[],
        reach: Reach::Everywhere,
        run: session::run_rewind,
    },
    CommandSpec {
        name: "steer",
        args: "<text>",
        summary: "add a thought to the reply that is running",
        example: "/steer use metric units",
        telegram: true,
        aliases: &[],
        reach: Reach::Everywhere,
        run: session::run_steer,
    },
    CommandSpec {
        name: "queue",
        args: "[clear|rm <n>|edit <n> <text>|top <n>|up <n>|down <n>|now <n>]",
        summary: "list the queued messages, or reorder/edit/remove/jump one",
        example: "/queue now 2",
        telegram: false,
        aliases: &[],
        reach: Reach::Everywhere,
        run: session::run_queue,
    },
    CommandSpec {
        name: "tools",
        args: "",
        summary: "the tools the engine can reach",
        example: "/tools",
        telegram: false,
        aliases: &[],
        reach: Reach::Everywhere,
        run: session::run_tools,
    },
    CommandSpec {
        name: "preset",
        args: "[<1-3>|save <1-3>]",
        summary: "numbered model+mode+effort slots — save the current triple, apply one with one command",
        example: "/preset save 1",
        telegram: false,
        aliases: &[],
        reach: Reach::Everywhere,
        run: session::run_preset,
    },
    CommandSpec {
        name: "archive",
        args: "[list|undo <id-prefix>]",
        summary: "hide this session from the lists (transcript kept), list archived ones, or restore one",
        example: "/archive undo sess_19a3",
        telegram: false,
        aliases: &[],
        reach: Reach::Everywhere,
        run: session::run_archive,
    },
    CommandSpec {
        name: "keys",
        args: "",
        summary: "the terminal client's key bindings",
        example: "/keys",
        telegram: false,
        aliases: &[],
        reach: Reach::Local,
        run: run_keys,
    },
    CommandSpec {
        name: "quit",
        args: "",
        summary: "leave the terminal chat",
        example: "/quit",
        telegram: false,
        aliases: &["q", "exit"],
        reach: Reach::Local,
        run: session::run_quit,
    },
];

/// The terminal key table `/keys` prints — the same rows as
/// `docs/contract/terminal.md`'s key table, so the in-app list and the
/// contract cannot drift apart in spirit (both name every binding).
fn keys_text() -> String {
    [
        "Enter — submit the draft",
        "Shift-Enter / Alt-Enter / Ctrl-J — newline inside the draft (typed newlines fold to a space; pasted text keeps its lines)",
        "←/→, Home/End, Ctrl-A — cursor movement",
        "Alt-b / Alt-f, Ctrl-←/→ — word movement",
        "Backspace / Delete — delete",
        "Ctrl-W — kill the word before the cursor",
        "Ctrl-K / Ctrl-U — kill to end / to start",
        "Ctrl-Y — yank the last kill back",
        "↑/↓ — history (the walk filters by the draft it started with)",
        "Ctrl-R — incremental reverse search (Enter accepts, Esc or Ctrl-G cancels)",
        "Tab — complete /commands and @paths (a single match inserts; several list and Tab cycles through them)",
        "Ctrl-C — clear the draft; on an empty draft stop the running turn; twice on an idle prompt quits",
        "Esc — stop the running turn; idle, dismiss the completions",
        "Ctrl-D — quit on an empty draft",
        "Ctrl-L — clear the screen, keep the live area",
        "Ctrl-O — toggle tool detail rows",
        "Ctrl-T — toggle streamed thinking",
        "Ctrl-E — expand the last tool's call and output",
        "Ctrl-G — edit the draft in $VISUAL/$EDITOR",
    ]
    .join("\n")
}

fn run_keys<'a>(_ctx: Ctx<'a>) -> CmdFuture<'a> {
    Box::pin(async move { Outcome::Reply(keys_text()) })
}

/// The commands one role may use, in table order: the single rule `route`
/// enforces. Admin gets every command; a subject gets its configured list
/// (by name or alias) plus the `help`/`status` floor, and the hard
/// admin-only set stays unreachable whatever the list says. `/help`, the
/// typo suggestion, the Telegram picker gate and terminal completion all
/// read it, so none can offer what routing refuses.
pub fn commands_for<'a>(
    runtime: &'a Runtime,
    role: &str,
) -> impl Iterator<Item = &'static CommandSpec> + use<'a> {
    let spec = (!role_is_admin(role)).then(|| runtime.role_spec(role));
    COMMANDS.iter().filter(move |c| may(spec.as_ref(), c))
}

/// One rule for what a role may run: the operator everything; a role its
/// `commands` list and the floor; a role the config no longer defines —
/// `None` — the floor alone (fail closed: an identity whose role was
/// removed keeps `/help` and `/status` and nothing else).
fn may(spec: Option<&Option<ka_agent_core::config::RoleSpec>>, c: &CommandSpec) -> bool {
    match spec {
        None => true,
        Some(Some(spec)) => permitted(&spec.commands, c),
        Some(None) => FLOOR.contains(&c.name),
    }
}

fn role_is_admin(role: &str) -> bool {
    role == ka_agent_core::ADMIN_ROLE
}

/// `model` is permission-filtered per caller (the group allowlist), so it
/// left the hard admin-only set with the team edition.
const ADMIN_ONLY: &[&str] = &["update", "keys", "quit", "persona", "config"];
const FLOOR: &[&str] = &["help", "status"];

/// A non-admin role's grant list against one command. An empty list means
/// every non-admin-only command.
fn permitted(granted: &[String], spec: &CommandSpec) -> bool {
    !ADMIN_ONLY.contains(&spec.name)
        && (granted.is_empty()
            || granted
                .iter()
                .any(|c| c == spec.name || spec.aliases.contains(&c.as_str()))
            || FLOOR.contains(&spec.name))
}

/// One line per command the sender may use: `/name args — summary`.
pub fn help_text(runtime: &Runtime, role: &str) -> String {
    let mut out = commands_for(runtime, role)
        .map(|c| {
            if c.args.is_empty() {
                format!("/{} — {}", c.name, c.summary)
            } else {
                format!("/{} {} — {}", c.name, c.args, c.summary)
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    out.push_str(
        "\n\nTip: just talk to me — commands are optional. @file or @https://… adds context.",
    );
    out
}

/// `/help <name>`: usage, summary, example. Resolves aliases too. `None`
/// for a command this sender may not use — as unknown as one that does
/// not exist.
pub fn help_for(runtime: &Runtime, role: &str, name: &str) -> Option<String> {
    let c = commands_for(runtime, role).find(|c| c.name == name || c.aliases.contains(&name))?;
    Some(format!(
        "/{} {}\n{}\nexample: {}",
        c.name, c.args, c.summary, c.example
    ))
}

/// Whether one role may use a command by name (or alias).
pub fn allowed_for(runtime: &Runtime, role: &str, name: &str) -> bool {
    let spec = (!role_is_admin(role)).then(|| runtime.role_spec(role));
    COMMANDS
        .iter()
        .find(|c| c.name == name || c.aliases.contains(&name))
        .is_some_and(|c| may(spec.as_ref(), c))
}

/// The command a mistyped word most likely meant: the closest name or
/// alias this role may use, within a typo or two (one for short words,
/// none for the very short). `None` when nothing is close.
fn closest_command(runtime: &Runtime, role: &str, name: &str) -> Option<&'static str> {
    let mut best: Option<(usize, &'static str)> = None;
    for c in commands_for(runtime, role) {
        for candidate in std::iter::once(c.name).chain(c.aliases.iter().copied()) {
            let d = edit_distance(name, candidate);
            let limit = match candidate.len() {
                0..=2 => 0,
                3..=4 => 1,
                _ => 2,
            };
            if d <= limit && best.is_none_or(|(bd, _)| d < bd) {
                best = Some((d, candidate));
            }
        }
    }
    best.map(|(_, candidate)| candidate)
}

/// Levenshtein distance between two words.
fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut next = vec![i + 1];
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != *cb);
            next.push((row[j] + cost).min(row[j + 1] + 1).min(next[j] + 1));
        }
        row = next;
    }
    row[b.len()]
}

/// Route one inbound line. `source` is the channel identity
/// (`telegram:12345`, `matrix:@a:b`) used for provenance.
pub async fn route(runtime: &Runtime, source: &str, text: &str) -> Outcome {
    let Some(word) = text.split_whitespace().next() else {
        return Outcome::NotACommand;
    };
    if !word.starts_with('/') {
        return Outcome::NotACommand;
    }
    // `/status@my_bot`: Telegram appends the bot's name in groups.
    let word = word.split('@').next().unwrap_or(word);
    let Some(typed) = word.strip_prefix('/') else {
        return Outcome::NotACommand;
    };
    // `/Status` is `/status`: a phone capitalizes the first letter, and
    // a command somebody typed should not be called unknown for that.
    let lower = typed.to_ascii_lowercase();
    let name = lower.as_str();
    let Some(spec) = COMMANDS
        .iter()
        .find(|c| c.name == name || c.aliases.contains(&name))
    else {
        // The suggestion offers only what this sender may use (an unlinked
        // identity has no role, so no suggestion).
        let near = runtime
            .role_for_source(source)
            .and_then(|role| closest_command(runtime, &role, name));
        return Outcome::Reply(match near {
            Some(near) => {
                format!("unknown command {word} — did you mean /{near}? (/help lists them all)")
            }
            None => format!("unknown command {word} — /help lists them"),
        });
    };
    if matches!(spec.reach, Reach::Local) && !ka_agent_core::is_local_source(source) {
        return Outcome::Reply(format!(
            "/{} works in the terminal, CLI or web panel",
            spec.name
        ));
    }
    // Roles: a non-admin role's command surface is its configured list
    // plus the help/status floor; a hard admin-only set stays unreachable
    // whatever the list says (config, keys, model and persona are the
    // operator's, not a subject's).
    let Some(principal) = runtime.principal_for_source(source) else {
        // An unlinked identity gets no command surface at all (the channel
        // gate already logged the unauthorized contact).
        return Outcome::Silent;
    };
    let role = principal.role.clone();
    if !allowed_for(runtime, &role, spec.name) {
        return Outcome::Reply(format!(
            "command /{} is not available for role {role}",
            spec.name
        ));
    }
    // Commands act on the requesting user's own state: make sure it exists
    // (a running turn of another user is never disturbed — each has its own).
    if let Err(e) = runtime.ensure_user_state(&principal) {
        return Outcome::Reply(format!("{e}"));
    }
    let args = text
        .split_once(char::is_whitespace)
        .map(|(_, rest)| rest.trim())
        .unwrap_or("");
    // Telegram deep links arrive as `/start <payload>`. The alias never
    // takes a topic, so the payload is ignored and the command list answers
    // (it used to be read as `/help <topic>` and answered "unknown command").
    let args = if spec.name == "help" && name != spec.name {
        ""
    } else {
        args
    };
    (spec.run)(Ctx {
        runtime,
        source,
        args,
        principal,
    })
    .await
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use ka_agent_core::DaemonConfig;
    use ka_agent_port::WorkerPort;
    use ka_agent_runtime::surface::Surface;
    use ka_agent_runtime::{Paths, Runtime};
    use ka_agent_store::Store;
    use std::sync::Arc;

    const ADMIN: &str = ka_agent_core::ADMIN_ROLE;

    struct NullSurface;
    impl Surface for NullSurface {
        fn emit(&self, _env: &ka_agent_runtime::Envelope) {}
    }

    fn test_runtime() -> Runtime {
        test_runtime_with(Vec::new())
    }

    /// A runtime whose config defines `roles`.
    fn test_runtime_with(roles: Vec<ka_agent_core::config::RoleSpec>) -> Runtime {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "ka-cmd-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Arc::new(Store::open(&dir.join("state.db")).unwrap());
        let cfg = DaemonConfig {
            workspace: dir.clone(),
            roles,
            ..DaemonConfig::default()
        };
        Runtime::new(
            cfg,
            Paths::new(dir),
            store,
            WorkerPort::default(),
            Arc::new(NullSurface),
        )
        .unwrap()
    }

    #[test]
    fn names_and_aliases_are_unique_bare_words() {
        let mut seen: Vec<&str> = Vec::new();
        for c in COMMANDS {
            assert!(!c.name.is_empty() && !c.name.contains('/'), "{}", c.name);
            seen.push(c.name);
            for a in c.aliases {
                assert!(!a.is_empty() && !a.contains('/'), "{}", a);
                seen.push(a);
            }
        }
        let total = seen.len();
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), total, "duplicate command name or alias");
    }

    #[tokio::test]
    async fn local_command_from_remote_source_refuses() {
        let runtime = test_runtime();
        for word in ["/quit", "/q", "/exit"] {
            assert_eq!(
                route(&runtime, "telegram:123", word).await,
                Outcome::Reply("/quit works in the terminal, CLI or web panel".into())
            );
        }
        // Local surfaces get the real handler reply.
        assert_eq!(
            route(&runtime, "console", "/quit").await,
            Outcome::Reply("/quit leaves the terminal chat — nothing to quit here".into())
        );
    }

    #[test]
    fn session_context_commands_are_registered() {
        for name in ["diff", "context", "btw"] {
            assert!(
                COMMANDS.iter().any(|c| c.name == name),
                "/{name} is not registered"
            );
        }
        // /btw needs its question; without one it explains the usage.
        assert!(
            help_for(&test_runtime(), ADMIN, "btw")
                .unwrap()
                .contains("/btw <question>")
        );
    }

    #[tokio::test]
    async fn btw_without_a_question_explains_its_usage() {
        let runtime = test_runtime();
        assert_eq!(
            route(&runtime, "console", "/btw").await,
            Outcome::Reply(
                "usage: /btw <question> — asks the fast model without tools, off the transcript"
                    .into()
            )
        );
    }

    #[test]
    fn help_lists_every_command_with_usage() {
        let runtime = test_runtime();
        for c in COMMANDS {
            assert!(
                help_text(&runtime, ADMIN).contains(&format!("/{}", c.name)),
                "/{} missing from help",
                c.name
            );
            assert!(!c.summary.is_empty());
        }
        assert!(help_text(&runtime, ADMIN).contains("Tip: just talk to me"));
        assert!(
            help_for(&runtime, ADMIN, "remind")
                .unwrap()
                .contains("/remind <when>")
        );
        assert!(help_for(&runtime, ADMIN, "nope").is_none());
    }

    #[test]
    fn help_for_resolves_aliases() {
        let runtime = test_runtime();
        assert!(
            help_for(&runtime, ADMIN, "start")
                .unwrap()
                .contains("list commands")
        );
        assert!(
            help_for(&runtime, ADMIN, "exit")
                .unwrap()
                .contains("leave the terminal chat")
        );
    }

    #[test]
    fn skill_doctor_keeps_its_hyphenated_alias_for_role_grants() {
        let runtime = runtime_with_role("dev", &["skill-doctor"]);
        assert!(allowed_for(&runtime, "dev", "skill-doctor"));
        assert!(allowed_for(&runtime, "dev", "skill_doctor"));
    }

    /// A runtime whose config defines one role with exactly `commands`.
    fn runtime_with_role(name: &str, commands: &[&str]) -> Runtime {
        test_runtime_with(vec![ka_agent_core::config::RoleSpec {
            name: name.into(),
            mode: "readonly".into(),
            commands: commands.iter().map(|c| c.to_string()).collect(),
            ..ka_agent_core::config::RoleSpec::default()
        }])
    }

    #[test]
    fn help_shows_a_role_exactly_its_commands_and_the_floor() {
        let runtime = runtime_with_role("dev", &["remind", "history", "skills"]);
        let help = help_text(&runtime, "dev");
        let listed: Vec<&str> = help
            .lines()
            .filter_map(|l| l.strip_prefix('/'))
            .filter_map(|l| l.split_whitespace().next())
            .collect();
        assert_eq!(listed, ["help", "status", "history", "remind", "skills"]);
        // A topic outside the list is as unknown as one that does not exist,
        // whether it is merely unlisted or hard admin-only.
        for topic in ["config", "keys", "model", "nope"] {
            assert!(help_for(&runtime, "dev", topic).is_none(), "{topic}");
        }
        assert!(
            help_for(&runtime, "dev", "skills")
                .unwrap()
                .contains("/skills")
        );
    }

    #[test]
    fn a_role_the_config_no_longer_defines_gets_the_floor_alone() {
        let runtime = runtime_with_role("dev", &["remind", "history", "skills"]);
        // `ghost` is not defined: fail closed — the floor, nothing more.
        let help = help_text(&runtime, "ghost");
        let listed: Vec<&str> = help
            .lines()
            .filter_map(|l| l.strip_prefix('/'))
            .filter_map(|l| l.split_whitespace().next())
            .collect();
        assert_eq!(listed, ["help", "status"]);
        assert!(!allowed_for(&runtime, "ghost", "remind"));
        assert!(!allowed_for(&runtime, "ghost", "mode"));
        assert!(allowed_for(&runtime, "ghost", "status"));
        // A defined role with an empty list keeps every non-admin command.
        let open = runtime_with_role("open", &[]);
        assert!(allowed_for(&open, "open", "remind"));
        assert!(!allowed_for(&open, "open", "config"));
    }

    #[tokio::test]
    async fn a_typo_suggests_only_what_the_sender_may_use() {
        let runtime = runtime_with_role("dev", &["remind"]);
        runtime
            .store()
            .link_identity_as("telegram", "7", "test", "dev")
            .unwrap();
        // `history` is a typo away, but not this role's: no suggestion.
        assert_eq!(
            route(&runtime, "telegram:7", "/historie").await,
            Outcome::Reply("unknown command /historie — /help lists them".into())
        );
        assert_eq!(
            route(&runtime, "telegram:7", "/remnd").await,
            Outcome::Reply(
                "unknown command /remnd — did you mean /remind? (/help lists them all)".into()
            )
        );
        // The floor is suggestible; the operator sees everything.
        assert_eq!(
            route(&runtime, "telegram:7", "/statu").await,
            Outcome::Reply(
                "unknown command /statu — did you mean /status? (/help lists them all)".into()
            )
        );
        assert!(matches!(
            route(&runtime, "console", "/historie").await,
            Outcome::Reply(r) if r.contains("did you mean /history?")
        ));
        // `/help config` names nothing to the subject.
        assert_eq!(
            route(&runtime, "telegram:7", "/help config").await,
            Outcome::Reply("unknown command /config — /help lists them".into())
        );
        assert_eq!(
            route(&runtime, "telegram:7", "/help").await,
            Outcome::Reply(help_text(&runtime, "dev"))
        );
    }

    #[test]
    fn telegram_menu_names_are_ones_telegram_accepts() {
        assert!(COMMANDS.iter().any(|c| c.name == "skill_doctor"));
        // The bot-command menu is per bot: Telegram takes `[a-z0-9_]{1,32}`.
        for c in COMMANDS.iter().filter(|c| c.telegram) {
            assert!(
                !c.name.is_empty()
                    && c.name.len() <= 32
                    && c.name
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
                "{} is not a Telegram command name",
                c.name
            );
        }
    }

    #[tokio::test]
    async fn unknown_command_reply_is_unchanged() {
        let runtime = test_runtime();
        assert_eq!(
            route(&runtime, "console", "/bogus one two").await,
            Outcome::Reply("unknown command /bogus — /help lists them".into())
        );
    }

    #[tokio::test]
    async fn a_capitalized_command_is_the_command_and_a_typo_get_a_suggestion() {
        let runtime = test_runtime();
        // A phone capitalizes the first letter; that is still the command.
        assert_eq!(
            route(&runtime, "console", "/HELP").await,
            Outcome::Reply(help_text(&runtime, ADMIN))
        );
        // A typo names the command it most likely meant.
        assert_eq!(
            route(&runtime, "console", "/statu").await,
            Outcome::Reply(
                "unknown command /statu — did you mean /status? (/help lists them all)".into()
            )
        );
    }

    #[tokio::test]
    async fn start_deep_link_payload_is_ignored() {
        let runtime = test_runtime();
        // The router resolves the sender to a user: link the identity the
        // test speaks as (an unlinked source is refused silently).
        runtime
            .store()
            .link_identity_as("telegram", "1", "test", "admin")
            .unwrap();
        // Telegram deep links append a payload: `/start <payload>` answers
        // the command list like a bare `/start`, never "unknown command".
        assert_eq!(
            route(&runtime, "telegram:1", "/start abc123").await,
            Outcome::Reply(help_text(&runtime, ADMIN))
        );
        assert_eq!(
            route(&runtime, "telegram:1", "/start@my_bot abc123").await,
            Outcome::Reply(help_text(&runtime, ADMIN))
        );
        // `/help <topic>` still resolves the topic.
        assert!(
            matches!(route(&runtime, "telegram:1", "/help remind").await, Outcome::Reply(r) if r.contains("/remind <when>"))
        );
    }

    #[test]
    fn telegram_menu_only_lists_flagged_commands() {
        assert!(COMMANDS.iter().filter(|c| c.telegram).count() >= 10);
        assert!(COMMANDS.iter().all(|c| c.summary.len() <= 256));
    }

    #[tokio::test]
    async fn model_command_is_an_interactive_picker() {
        let runtime = test_runtime();
        // No arguments: the current model plus the numbered providers.
        let Outcome::Reply(listing) = route(&runtime, "console", "/model").await else {
            panic!("expected a reply");
        };
        assert!(listing.contains("model: none"), "{listing}");
        assert!(listing.contains("1. anthropic — "), "{listing}");
        assert!(
            listing.contains("/model <n|provider> lists its models"),
            "{listing}"
        );

        // A provider argument: its models, numbered, recommended first.
        let Outcome::Reply(models) = route(&runtime, "console", "/model anthropic").await else {
            panic!("expected a reply");
        };
        assert!(models.contains("anthropic — "), "{models}");
        assert!(models.contains("1. anthropic/claude-sonnet-5"), "{models}");
        assert!(models.contains("/model anthropic <n> switches"), "{models}");

        // `/model <provider> <n>` switches through the same path as a
        // full selector (needs a config file to write).
        let cfg = std::env::temp_dir().join(format!("ka-cmd-model-{}.toml", std::process::id()));
        let _ = std::fs::remove_file(&cfg);
        runtime.set_config_path(cfg.clone());
        let Outcome::Reply(switch) = route(&runtime, "console", "/model anthropic 1").await else {
            panic!("expected a reply");
        };
        assert!(
            switch.contains("model → anthropic/claude-sonnet-5"),
            "{switch}"
        );
        assert_eq!(
            runtime.config().model.as_deref(),
            Some("anthropic/claude-sonnet-5")
        );

        // Out-of-range numbers are refused, never silently re-listed.
        let Outcome::Reply(oob) = route(&runtime, "console", "/model anthropic 999").await else {
            panic!("expected a reply");
        };
        assert!(oob.starts_with("! [model]"), "{oob}");
        let _ = std::fs::remove_file(&cfg);
    }

    #[tokio::test]
    async fn mode_and_effort_pick_by_number() {
        let runtime = test_runtime();
        let cfg = std::env::temp_dir().join(format!("ka-cmd-mode-{}.toml", std::process::id()));
        let _ = std::fs::remove_file(&cfg);
        runtime.set_config_path(cfg.clone());

        let Outcome::Reply(modes) = route(&runtime, "console", "/mode").await else {
            panic!("expected a reply");
        };
        assert!(modes.contains("mode: ask"), "{modes}");
        assert!(modes.contains("1. ask — asks before acting ←"), "{modes}");
        assert!(modes.contains("4. readonly"), "{modes}");
        let Outcome::Reply(switch) = route(&runtime, "console", "/mode 4").await else {
            panic!("expected a reply");
        };
        assert_eq!(switch, "mode → readonly");
        // Out of range names the bound.
        let Outcome::Reply(oob) = route(&runtime, "console", "/mode 9").await else {
            panic!("expected a reply");
        };
        assert!(oob.contains("no option 9"), "{oob}");

        let Outcome::Reply(levels) = route(&runtime, "console", "/effort").await else {
            panic!("expected a reply");
        };
        assert!(levels.contains("effort: model default"), "{levels}");
        assert!(levels.contains("3. medium"), "{levels}");
        let Outcome::Reply(effort) = route(&runtime, "console", "/effort 3").await else {
            panic!("expected a reply");
        };
        assert_eq!(effort, "effort → medium (this session)");
        let _ = std::fs::remove_file(&cfg);
    }

    #[tokio::test]
    async fn skill_with_no_arguments_lists_the_library() {
        let runtime = test_runtime();
        let Outcome::Reply(reply) = route(&runtime, "console", "/skill").await else {
            panic!("expected a reply");
        };
        assert!(reply.contains("no skills enabled"), "{reply}");
        assert!(
            reply.contains("/skill <name> <text>") || reply.contains("skills enable"),
            "{reply}"
        );
    }

    /// `/watch` through the router; every reply is text.
    async fn watch(runtime: &Runtime, source: &str, text: &str) -> String {
        let Outcome::Reply(reply) = route(runtime, source, text).await else {
            panic!("expected a reply to {text}")
        };
        reply
    }

    /// The short id a listing line starts with, found by what it names.
    fn id_of(list: &str, needle: &str) -> String {
        list.lines()
            .find(|l| l.contains(needle))
            .and_then(|l| l.split('[').nth(1))
            .and_then(|rest| rest.split(']').next())
            .unwrap_or_else(|| panic!("no line with {needle:?} in:\n{list}"))
            .to_string()
    }

    #[tokio::test]
    async fn watch_separates_a_command_a_prompt_and_a_webhook() {
        let runtime = test_runtime();
        // No command and no prompt marker: the two kinds spend differently,
        // so the watch refuses to guess.
        let which = watch(&runtime, "console", "/watch every 5m check the build").await;
        assert!(which.starts_with("usage: /watch every"), "{which}");

        // A shell watcher: no model, heard from only when it prints.
        let made = watch(&runtime, "console", "/watch every 1h build -- printf ok").await;
        assert!(made.starts_with("watching build"), "{made}");
        assert!(
            made.contains("no model") && made.contains("only when it prints"),
            "{made}"
        );
        let made = watch(
            &runtime,
            "console",
            "/watch add every 1h deploy -- printf shipped --wake",
        )
        .await;
        assert!(
            made.contains("asks the model only when the command prints"),
            "{made}"
        );

        // A schedule trigger: the model, outside the chat.
        let made = watch(
            &runtime,
            "console",
            "/watch schedule every day at 9 summarize the inbox",
        )
        .await;
        assert!(
            made.contains("created — schedule") && made.contains("machine memory only"),
            "{made}"
        );

        // A webhook trigger: the lane's address and the secret to set.
        let made = watch(
            &runtime,
            "console",
            r#"/watch webhook ci/ping triage it --filter '"failed"'"#,
        )
        .await;
        assert!(
            made.contains("created — webhook ci/ping")
                && made.contains("/api/hook/ci/ping")
                && made.contains("NOT SET"),
            "{made}"
        );

        // The list shows every kind, one line each.
        let list = watch(&runtime, "console", "/watch").await;
        assert_eq!(list.lines().count(), 4, "{list}");
        assert!(
            list.contains("build") && list.contains("(no model)"),
            "{list}"
        );
        assert!(
            list.contains("deploy") && list.contains("wakes the model"),
            "{list}"
        );
        assert!(
            list.contains("schedule daily 09:00") && list.contains("summarize the inbox"),
            "{list}"
        );
        assert!(
            list.contains("webhook ci/ping") && list.contains("secret trigger.ci-ping (NOT SET"),
            "{list}"
        );
    }

    #[tokio::test]
    async fn watch_operations_cover_triggers_and_watchers() {
        let runtime = test_runtime();
        watch(&runtime, "console", "/watch every 1h build -- printf ok").await;
        watch(&runtime, "console", "/watch webhook ci/ping triage it").await;
        let list = watch(&runtime, "console", "/watch list").await;
        let watcher = id_of(&list, "build");
        let hook = id_of(&list, "ci/ping");

        // Nothing has run yet.
        let said = watch(&runtime, "console", &format!("/watch runs {watcher}")).await;
        assert!(
            said.contains(&format!("watch {watcher}: no runs yet")),
            "{said}"
        );
        let said = watch(&runtime, "console", &format!("/watch runs {hook}")).await;
        assert!(
            said.contains(&format!("trigger {hook}: no runs yet")),
            "{said}"
        );

        // A paused watcher says how to lift the pause; resumed it has a
        // next fire.
        let said = watch(&runtime, "console", &format!("/watch pause {watcher}")).await;
        assert!(said.contains(&format!("watch {watcher} paused")), "{said}");
        let said = watch(&runtime, "console", &format!("/watch run {watcher}")).await;
        assert!(said.contains("is paused — resume it"), "{said}");
        let said = watch(&runtime, "console", &format!("/watch resume {watcher}")).await;
        assert!(said.contains("resumed — next"), "{said}");

        // A webhook fires when something POSTs to it; paused, it waits for
        // deliveries. The memory scope is a webhook's alone.
        let said = watch(&runtime, "console", &format!("/watch run {hook}")).await;
        assert!(
            said.contains("it fires when something POSTs to it"),
            "{said}"
        );
        let said = watch(&runtime, "console", &format!("/watch scope {hook} creator")).await;
        assert!(
            said.contains(&format!("trigger {hook} memory scope creator")),
            "{said}"
        );
        let said = watch(
            &runtime,
            "console",
            &format!("/watch scope {watcher} creator"),
        )
        .await;
        assert!(said.contains("no trigger matches"), "{said}");
        let said = watch(&runtime, "console", &format!("/watch pause {hook}")).await;
        assert!(said.contains(&format!("trigger {hook} paused")), "{said}");
        let said = watch(&runtime, "console", &format!("/watch resume {hook}")).await;
        assert!(said.contains("waiting for the next delivery"), "{said}");

        // Every removal word removes, and then nothing is watched.
        let said = watch(&runtime, "console", &format!("/watch unwatch {watcher}")).await;
        assert!(said.contains(&format!("watch {watcher} removed")), "{said}");
        let said = watch(&runtime, "console", &format!("/watch remove {hook}")).await;
        assert!(said.contains(&format!("trigger {hook} removed")), "{said}");
        let said = watch(&runtime, "console", "/watch").await;
        assert!(said.starts_with("nothing watched yet"), "{said}");
        // Missing and unknown ids say so.
        assert!(
            watch(&runtime, "console", "/watch rm")
                .await
                .contains("usage:")
        );
        let said = watch(&runtime, "console", "/watch rm zzzzzzzz").await;
        assert!(said.contains("nothing watched matches"), "{said}");
    }

    #[tokio::test]
    async fn a_shell_watcher_is_the_operators_and_local_only() {
        // `member` exists and may use `/watch` and `/cron`: what it may
        // not do is add a watcher that runs a shell command — the
        // handler's own rule, not the command list's.
        let runtime = test_runtime_with(vec![ka_agent_core::config::RoleSpec {
            name: "member".into(),
            mode: "readonly".into(),
            commands: ["watch", "cron"].iter().map(|c| c.to_string()).collect(),
            ..ka_agent_core::config::RoleSpec::default()
        }]);
        runtime
            .store()
            .link_identity("telegram", "42", "test")
            .unwrap();
        runtime
            .store()
            .link_identity_to_user("web", "ana", "test", "member", "ana")
            .unwrap();
        // The operator, from the phone: a watcher runs a shell command on
        // the computer.
        let said = watch(
            &runtime,
            "telegram:42",
            "/watch every 1h build -- make test",
        )
        .await;
        assert!(
            said.contains("add it from the terminal, CLI or web panel"),
            "{said}"
        );
        // A member, anywhere: never a watcher, never a gate.
        let said = watch(&runtime, "web:ana", "/watch every 1h build -- make test").await;
        assert!(said.contains("only the operator can add one"), "{said}");
        let said = watch(
            &runtime,
            "web:ana",
            "/watch schedule every day at 9 hi --if 'true'",
        )
        .await;
        assert!(said.contains("only the operator can add"), "{said}");
        // The same rule closes `/cron add --if`: a member's web session is
        // a local surface, and still not the operator's.
        let said = watch(&runtime, "web:ana", "/cron add every 1h hi --if 'true'").await;
        assert!(said.contains("only the operator can add"), "{said}");
        assert!(
            runtime.list_crons().unwrap().iter().all(|t| t
                .payload
                .as_deref()
                .and_then(ka_agent_core::CronSpec::from_payload)
                .is_none_or(|s| s.gate.is_none())),
            "no gate was stored"
        );
        // Their prompts and webhooks are theirs to watch.
        let said = watch(&runtime, "web:ana", "/watch webhook team/ping triage").await;
        assert!(said.contains("created — webhook team/ping"), "{said}");
        // The member sees their own; the operator sees everyone's.
        let own = watch(&runtime, "web:ana", "/watch").await;
        assert!(own.contains("team/ping"), "{own}");
        let all = watch(&runtime, "console", "/watch").await;
        assert!(all.contains("team/ping"), "{all}");
        // And nobody removes anybody's watch: an id resolves among the
        // caller's.
        let id = id_of(&all, "team/ping");
        runtime
            .store()
            .link_identity_to_user("web", "bo", "test", "member", "bo")
            .unwrap();
        let said = watch(&runtime, "web:bo", &format!("/watch rm {id}")).await;
        assert!(said.contains("nothing watched matches"), "{said}");
    }

    #[tokio::test]
    async fn a_mistyped_verb_is_corrected_and_a_broken_watch_says_what_is_missing() {
        let runtime = test_runtime();
        let said = watch(&runtime, "console", "/watch webhok ci/ping x").await;
        assert!(said.contains("did you mean /watch webhook"), "{said}");
        // A missing piece names the usage.
        assert!(
            watch(&runtime, "console", "/watch webhook")
                .await
                .contains("usage:")
        );
        assert!(
            watch(&runtime, "console", "/watch webhook ci/ping")
                .await
                .contains("usage:")
        );
        assert!(
            watch(&runtime, "console", "/watch every 1h build --")
                .await
                .contains("the command follows --")
        );
        let said = watch(
            &runtime,
            "console",
            "/watch webhook ci/ping x --max-body many",
        )
        .await;
        assert!(said.contains("--max-body is a size in KiB"), "{said}");
        // A quoted filter keeps its spaces.
        let said = watch(
            &runtime,
            "console",
            r#"/watch webhook ci/ping triage --filter '"status": "failed"'"#,
        )
        .await;
        assert!(said.contains("created — webhook ci/ping"), "{said}");
        let payload = runtime.store().trigger_tasks().unwrap()[0]
            .payload
            .clone()
            .unwrap();
        assert_eq!(
            ka_agent_core::TriggerSpec::from_payload(&payload)
                .unwrap()
                .filter
                .as_deref(),
            Some(r#""status": "failed""#)
        );
    }

    #[tokio::test]
    async fn schedule_is_always_a_prompt_even_with_a_command_separator_in_it() {
        let runtime = test_runtime();
        // A prompt may carry ` -- ` like any text: it is never read as a
        // command, and nothing is scheduled to run one.
        let made = watch(
            &runtime,
            "console",
            "/watch schedule every 1h summarize -- carefully",
        )
        .await;
        assert!(made.contains("created — schedule"), "{made}");
        let texts: Vec<String> = runtime
            .list_triggers()
            .unwrap()
            .iter()
            .filter_map(|t| ka_agent_core::TriggerSpec::from_payload(t.payload.as_deref()?))
            .map(|s| s.text)
            .collect();
        assert!(
            texts.contains(&"summarize -- carefully".to_string()),
            "{texts:?}"
        );
        assert!(
            runtime
                .list_shell_watches_for(ka_agent_core::OPERATOR_USER)
                .unwrap()
                .is_empty(),
            "no watcher came of a prompt"
        );
    }

    /// A contract rides `/cron add`, `/watch schedule` and `/watch
    /// webhook`: stored with the job, named in the reply, shown in the
    /// list. A reminder or a shell watcher has no model turn to bound.
    #[tokio::test]
    async fn a_contract_rides_cron_schedule_and_webhook() {
        let runtime = test_runtime();
        let made = watch(
            &runtime,
            "console",
            "/cron add every 1h update the changelog --allow CHANGELOG.md --confirm bash",
        )
        .await;
        assert!(
            made.starts_with("cron ") && made.contains("scheduled — "),
            "{made}"
        );
        assert!(
            made.contains("\ncontract: allow CHANGELOG.md · confirm bash"),
            "{made}"
        );
        assert!(!made.contains("not path-checked"), "{made}");
        let stored = runtime.list_crons().unwrap();
        let contract = ka_agent_core::CronSpec::from_payload(stored[0].payload.as_deref().unwrap())
            .unwrap()
            .contract
            .expect("the cron carries its contract");
        assert_eq!(
            contract.outcome, "update the changelog",
            "the outcome defaults to the task's text"
        );

        // Paths without bash confirmed: the reply says the shell is open.
        let made = watch(
            &runtime,
            "console",
            "/watch schedule every 1h tidy src --allow 'src/**' --outcome \"tidy the tree\"",
        )
        .await;
        assert!(made.contains("created — schedule"), "{made}");
        assert!(made.contains("\ncontract: allow src/**"), "{made}");
        assert!(
            made.contains("shell commands are not path-checked — add --confirm bash"),
            "{made}"
        );
        let triggers = runtime.list_triggers().unwrap();
        let contract =
            ka_agent_core::TriggerSpec::from_payload(triggers[0].payload.as_deref().unwrap())
                .unwrap()
                .contract
                .expect("the schedule trigger carries its contract");
        assert_eq!(contract.outcome, "tidy the tree");
        assert_eq!(contract.allowed_paths, vec!["src/**".to_string()]);

        let made = watch(
            &runtime,
            "console",
            "/watch webhook ci/ping triage it --forbid .env* --confirm github__*",
        )
        .await;
        assert!(made.contains("created — webhook ci/ping"), "{made}");
        assert!(
            made.contains("\ncontract: forbid .env* · confirm github__*"),
            "{made}"
        );
        // Another tool confirmed is not bash: the hint stays.
        assert!(made.contains("not path-checked"), "{made}");

        // The listings show what bounds each job.
        let list = watch(&runtime, "console", "/cron").await;
        assert!(
            list.contains("update the changelog") && list.contains("contract=[allow CHANGELOG.md"),
            "{list}"
        );
        let list = watch(&runtime, "console", "/watch").await;
        assert!(list.contains(" · contract=[allow src/**]"), "{list}");
        assert!(list.contains(" · contract=[forbid .env*"), "{list}");

        // A refused contract names its reason and stores nothing.
        let before = runtime.list_triggers().unwrap().len();
        let said = watch(
            &runtime,
            "console",
            "/cron add every 1h hi --allow /etc/passwd",
        )
        .await;
        assert!(
            said.starts_with("! [cron] --allow \"/etc/passwd\": an allowed pattern is relative"),
            "{said}"
        );
        let said = watch(
            &runtime,
            "console",
            "/watch webhook ci/ping triage --outcome only",
        )
        .await;
        assert!(said.contains("needs at least one clause"), "{said}");
        let said = watch(
            &runtime,
            "console",
            "/watch webhook ci/ping triage --allow 'a b'",
        )
        .await;
        assert!(said.starts_with("! [watch]"), "a bad glob: {said}");
        assert_eq!(runtime.list_triggers().unwrap().len(), before);
        assert_eq!(runtime.list_crons().unwrap().len(), 1);

        // No model turn, no contract: a reminder and a shell watcher refuse
        // the flags rather than storing them unenforced.
        let said = watch(
            &runtime,
            "console",
            "/remind in 1h call mom --allow notes.md",
        )
        .await;
        assert!(
            said.starts_with("! [remind] this task runs no model turn"),
            "{said}"
        );
        let said = watch(
            &runtime,
            "console",
            "/watch every 1h build -- make test --confirm bash",
        )
        .await;
        assert!(said.contains("watching build"), "{said}");
        let said = watch(
            &runtime,
            "console",
            "/watch every 1h build --confirm bash -- make test",
        )
        .await;
        assert!(
            said.starts_with("! [watch] this task runs no model turn"),
            "{said}"
        );
        let said = watch(&runtime, "console", "/watch every 1h build --allow a").await;
        assert!(
            said.starts_with("! [watch] this task runs no model turn"),
            "{said}"
        );
        let said = watch(
            &runtime,
            "console",
            "/watch every 1h build --outcome x -- printf ok",
        )
        .await;
        assert!(
            said.starts_with("! [watch] this task runs no model turn"),
            "{said}"
        );
        assert!(
            runtime.list_crons().unwrap().iter().all(|t| t
                .payload
                .as_deref()
                .and_then(ka_agent_core::CronSpec::from_payload)
                .is_some_and(|s| s.contract.is_none() || !s.mode.is_shell_watch())),
            "no watcher carries a contract"
        );

        // `ops::task_add` builds the same commands: the web form's contract
        // line reaches the stored job, and a reminder's is refused.
        let ctx = crate::ops::OpCtx::new(
            runtime.clone(),
            Arc::clone(runtime.store()),
            Arc::new(ka_agent_runtime::EventBus::new()),
        );
        let reply = crate::ops::task_add(
            &ctx,
            "cron",
            "every 2h ship notes",
            "--allow notes/** --outcome \"ship the notes\"",
        )
        .await
        .unwrap();
        assert!(reply.contains("\ncontract: allow notes/**"), "{reply}");
        assert!(
            reply.contains("shell commands are not path-checked"),
            "{reply}"
        );
        let cron = runtime
            .list_crons()
            .unwrap()
            .iter()
            .find(|t| t.title == "ship notes")
            .cloned()
            .expect("stored");
        let contract = ka_agent_core::CronSpec::from_payload(cron.payload.as_deref().unwrap())
            .unwrap()
            .contract
            .expect("a contract");
        assert_eq!(contract.outcome, "ship the notes");
        let reply =
            crate::ops::task_add(&ctx, "schedule", "every 2h check ci", "--confirm github__*")
                .await
                .unwrap();
        assert!(reply.contains("\ncontract: confirm github__*"), "{reply}");
        let reply = crate::ops::task_add(&ctx, "reminder", "in 1h tea", "--allow a").await;
        assert!(
            reply
                .unwrap_err()
                .contains("a reminder or a shell watcher has none"),
            "a reminder's contract is refused by name"
        );
        let reply =
            crate::ops::task_add(&ctx, "watcher", "every 1h x -- true", "--confirm bash").await;
        assert!(reply.is_err());
        let reply = crate::ops::task_add(&ctx, "cron", "every 2h hi", "--forbid ../x").await;
        assert!(
            reply.unwrap_err().contains("no `..`"),
            "a bad contract is refused with its reason"
        );
    }

    #[test]
    fn usage_names_the_contract_flags() {
        for name in ["cron", "watch"] {
            let help = help_for(&test_runtime(), ADMIN, name).unwrap();
            assert!(
                help.contains("--allow") && help.contains("--outcome"),
                "{help}"
            );
        }
    }

    #[tokio::test]
    async fn a_size_cap_outside_its_bounds_is_refused() {
        let runtime = test_runtime();
        let said = watch(
            &runtime,
            "console",
            "/watch webhook ci/ping triage --max-body 8",
        )
        .await;
        assert!(
            said.starts_with("! [watch] --max-body: the size cap is 16–64 KiB, not 8"),
            "{said}"
        );
        assert!(runtime.list_triggers().unwrap().is_empty());
        let said = watch(
            &runtime,
            "console",
            "/watch webhook ci/ping triage --max-body 64",
        )
        .await;
        assert!(said.contains("created — webhook ci/ping"), "{said}");
    }
}
