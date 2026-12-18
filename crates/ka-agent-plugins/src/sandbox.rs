//! The sandbox: one plugin tool call = one confined MCP-stdio subprocess
//! (SEED.md §6.4).
//!
//! One contract, two backends, chosen by the host OS:
//!
//! - **Linux — bubblewrap.** `bwrap` builds a mount namespace: read-only
//!   system dirs, tmpfs `/tmp`, the plugin at `/plugin`, `--unshare-net`,
//!   `--die-with-parent`, `--clearenv`.
//! - **macOS — Seatbelt.** `/usr/bin/sandbox-exec -p <profile> -- <argv>`
//!   applies a deny-by-default SBPL profile ([`Sandbox::seatbelt_profile`]):
//!   read-only system dirs and the plugin's own directory, one writable tree
//!   (a private temp dir the host creates per call and wipes afterwards —
//!   `HOME` and `TMPDIR`), no network. Seatbelt cannot mount, so a `/plugin/…`
//!   command or argument is translated to the plugin's real directory
//!   (also `PLUGIN_ROOT`).
//! - **Anywhere else — none.** Plugins are refused. There is no unsandboxed
//!   path on any host: a missing tool, a spawn error or a refused profile is
//!   an error.
//!
//! Both clear the environment: the process sees only `PATH`/`HOME` (macOS
//! adds `TMPDIR`/`PLUGIN_ROOT`) and **its declared secrets**, never other
//! plugins' secrets, the bot token or provider keys. Every call has a
//! wall-clock limit (watchdog `kill -9`, no unsafe) and an output cap.

use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::process::Stdio;
use std::process::{Child, Command};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Wall clock for one plugin tool call, start to answer.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(30);
/// A plugin answer longer than this is truncated (it lands in engine context).
pub const OUTPUT_CAP: usize = 64 * 1024;

/// Where the plugin is mounted read-only on Linux; on macOS, the prefix
/// [`translate_plugin_path`] maps to the plugin's real directory.
const PLUGIN_MOUNT: &str = "/plugin";
/// macOS: the Seatbelt launcher — the only way a plugin starts there.
pub const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";
/// macOS: system trees a binary reads to load and run (loader, dylibs,
/// frameworks, zoneinfo, locale, `/etc`). `/usr/share/zoneinfo` points into
/// `/private/var/db/timezone`; `/lib*` has no macOS counterpart (`/usr/lib`
/// is under `/usr`).
const SYSTEM_READ_TREES: [&str; 8] = [
    "/usr",
    "/bin",
    "/sbin",
    "/System",
    "/Library/Frameworks",
    "/private/etc",
    "/private/var/db/timezone",
    "/private/var/db/dyld",
];
/// macOS: where node and python live outside the system volume — Homebrew
/// (Apple silicon `/opt/homebrew`, Intel `/usr/local`), the official node
/// package, Python.org builds (reached through `/usr/local/bin`).
const INTERPRETER_TREES: [&str; 2] = ["/opt/homebrew", "/usr/local"];
/// macOS: under the interpreter trees, the formulas' configuration and state
/// (data directories, credentials) — not interpreter code.
const INTERPRETER_STATE: [&str; 4] = [
    "/opt/homebrew/etc",
    "/opt/homebrew/var",
    "/usr/local/etc",
    "/usr/local/var",
];
/// macOS: device nodes a console program expects. No tty: stdio is the MCP
/// pipe.
const DEVICES: [&str; 5] = [
    "/dev/null",
    "/dev/zero",
    "/dev/full",
    "/dev/random",
    "/dev/urandom",
];
/// macOS: the `PATH` the plugin sees — both interpreter prefixes, then the
/// system.
const SEATBELT_PATH: &str = "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin";

#[derive(Debug, thiserror::Error)]
pub enum SandboxError {
    #[error("sandbox: bubblewrap not found — install it (apt install bubblewrap)")]
    NoBubblewrap,
    #[error(
        "sandbox: /usr/bin/sandbox-exec not found — it ships with macOS, reinstall it \
         (plugins never run unsandboxed)"
    )]
    NoSandboxExec,
    #[error("sandbox: Seatbelt profile refused — plugins never run unsandboxed; report this: {0}")]
    ProfileRefused(String),
    #[error("sandbox: plugins need Linux (bubblewrap) or macOS (Seatbelt) — this is {0}")]
    UnsupportedPlatform(&'static str),
    #[error("sandbox spawn: {0}")]
    Spawn(String),
    #[error("plugin protocol: {0}")]
    Protocol(String),
    #[error("plugin timed out after {CALL_TIMEOUT:?}")]
    Timeout,
    #[error("plugin failed: {0}")]
    Failed(String),
}

/// A plugin execution request, resolved by the caller (the bridge).
#[derive(Debug, Clone)]
pub struct Sandbox {
    /// The plugin's installed directory (`<data>/plugins/<id>`): mounted
    /// read-only at `/plugin` on Linux, translated to on macOS.
    pub plugin_root: PathBuf,
    /// Entry command as declared (`/plugin/…`).
    pub command: String,
    pub args: Vec<String>,
    /// Only the secrets the manifest declares, already resolved.
    pub secrets: HashMap<String, String>,
}

impl Sandbox {
    /// The daemon's data root — the secret store, `state.db`, every other
    /// plugin — from the install layout `<data>/plugins/<id>`. `None` for a
    /// plugin root outside that layout (the deny-by-default profile covers it
    /// anyway).
    fn data_root(&self) -> Option<&Path> {
        self.plugin_root.parent()?.parent()
    }

    /// The declared secrets as environment pairs, sorted by name: injected
    /// under the conventional env name (dots/dashes → underscores), which is
    /// also the name tiers of `secret::resolve` use. Both backends set them
    /// in this order, so a later duplicate name wins.
    fn secret_env(&self) -> Vec<(String, String)> {
        let mut names: Vec<&String> = self.secrets.keys().collect();
        names.sort();
        names
            .into_iter()
            .map(|name| {
                (
                    name.to_ascii_uppercase().replace(['.', '-'], "_"),
                    self.secrets[name].clone(),
                )
            })
            .collect()
    }

    /// The full bwrap argument vector (public for tests and `doctor`).
    pub fn bwrap_argv(&self) -> Vec<String> {
        let mut argv = vec![
            "--unshare-net".to_string(),
            "--die-with-parent".to_string(),
            // Read-only system: /usr plus the merged-usr symlinks (on
            // merged systems /bin, /lib… are symlinks, and binding a symlink
            // leaves the sandbox without a loader).
            "--ro-bind-try".to_string(),
            "/usr".to_string(),
            "/usr".to_string(),
            "--symlink".to_string(),
            "usr/bin".to_string(),
            "/bin".to_string(),
            "--symlink".to_string(),
            "usr/lib".to_string(),
            "/lib".to_string(),
            "--symlink".to_string(),
            "usr/lib64".to_string(),
            "/lib64".to_string(),
            "--symlink".to_string(),
            "usr/sbin".to_string(),
            "/sbin".to_string(),
            "--proc".to_string(),
            "/proc".to_string(),
            "--dev".to_string(),
            "/dev".to_string(),
            "--tmpfs".to_string(),
            "/tmp".to_string(),
            "--ro-bind".to_string(),
            self.plugin_root.display().to_string(),
            PLUGIN_MOUNT.to_string(),
            "--clearenv".to_string(),
            "--setenv".to_string(),
            "PATH".to_string(),
            "/usr/bin:/bin".to_string(),
            "--setenv".to_string(),
            "HOME".to_string(),
            "/tmp/home".to_string(),
        ];
        for (name, value) in self.secret_env() {
            argv.extend(["--setenv".to_string(), name, value]);
        }
        argv.extend([self.command.clone(), "--".to_string()]);
        argv.extend(self.args.iter().cloned());
        argv
    }

    /// The Seatbelt profile for one call — a PURE function (the profile is
    /// only executed on macOS, so it is built and tested on every OS).
    /// `plugin_root` and `tmp` are canonical paths: Seatbelt matches those
    /// (`/tmp` is `/private/tmp`).
    ///
    /// Deny by default. SBPL is last-match-wins, so every deny precedes the
    /// two trees the plugin gets back — its own directory (read-only) and
    /// the per-call temp dir (the only writable tree).
    pub fn seatbelt_profile(&self, tmp: &Path) -> Result<String, SandboxError> {
        for path in [&self.plugin_root, tmp] {
            if !seatbelt_path_expressible(path) {
                return Err(SandboxError::ProfileRefused(format!(
                    "{} cannot go in a Seatbelt profile (quotes, backslashes, control characters) \
                     — keep the data root and TMPDIR to plain paths",
                    path.display()
                )));
            }
        }
        let subpath = |p: &str| format!("(subpath \"{p}\")");
        let literal = |p: &str| format!("(literal \"{p}\")");
        let rule = |ops: &str, filters: Vec<String>| format!("({ops} {})\n", filters.join(" "));
        let trees = |paths: &[&str]| -> Vec<String> {
            paths.iter().map(|p| subpath(p)).collect::<Vec<_>>()
        };
        let plugin_root = self.plugin_root.display().to_string();
        let tmp = tmp.display().to_string();

        let mut profile = String::from(
            "; ka-agent plugin sandbox - macOS Seatbelt (docs/contract/plugins.md).\n\
             ; Deny by default. SBPL is last-match-wins: every deny precedes the two\n\
             ; trees the plugin gets back - its own directory and the per-call temp dir.\n\
             (version 1)\n\
             (deny default)\n\
             ; System, read-only: loader, dylibs, frameworks, zoneinfo, locale, /etc.\n",
        );
        profile.push_str(&rule("allow file-read*", trees(&SYSTEM_READ_TREES)));
        profile.push_str(
            "; node/python outside the system volume: Homebrew, the official node package, \
             Python.org builds.\n",
        );
        profile.push_str(&rule("allow file-read*", trees(&INTERPRETER_TREES)));
        profile.push_str("; ... but not the formulas' configuration and state.\n");
        profile.push_str(&rule("deny file-read*", trees(&INTERPRETER_STATE)));
        profile.push_str(
            "; Device nodes a console program expects; stdio is the MCP pipe, so no tty.\n",
        );
        profile.push_str(&rule(
            "allow file-read*",
            DEVICES.iter().map(|d| literal(d)).collect(),
        ));
        profile.push_str(&rule("allow file-write-data", vec![literal("/dev/null")]));
        profile.push_str("; No home directory - neither the operator's nor any other account's.\n");
        profile.push_str(&rule("deny file-read*", vec![subpath("/Users")]));
        profile.push_str(&rule("deny file-write*", vec![subpath("/Users")]));
        profile.push_str(
            "; The daemon's data root: the secret store, state.db, every other plugin.\n",
        );
        if let Some(data) = self.data_root() {
            profile.push_str(&rule(
                "deny file-read* file-write*",
                vec![subpath(&data.display().to_string())],
            ));
        }
        profile.push_str(
            "; Path components above the granted trees: metadata only, so an interpreter can \
             resolve its own real path; nothing below them can be listed or read.\n",
        );
        let mut roots: Vec<&Path> = SYSTEM_READ_TREES
            .iter()
            .chain(INTERPRETER_TREES.iter())
            .map(Path::new)
            .collect();
        roots.extend([&self.plugin_root, Path::new(&tmp)]);
        profile.push_str(&rule(
            "allow file-read-metadata",
            metadata_literals(&roots, self.data_root()),
        ));
        // `/bin/sh` is a launcher since macOS 15: it reads the directory
        // `/`, stats the variant selector `/private/var/select/sh` and execs
        // the shell that selector names (`/bin/bash` by default). Denied the
        // listing of `/` it aborts — SIGABRT, nothing on stderr; denied the
        // selector it still runs, after a warning on stderr. The listing is
        // names only (nothing under them opens), and the selector is a
        // root-owned symlink.
        profile.push_str(&rule("allow file-read-data", vec![literal("/")]));
        profile.push_str(&rule(
            "allow file-read-metadata",
            vec![literal("/private/var/select/sh")],
        ));
        profile.push_str("; The plugin's own directory, read-only (Linux: the /plugin mount).\n");
        profile.push_str(&rule("allow file-read*", vec![subpath(&plugin_root)]));
        profile.push_str(
            "; The per-call temp dir: the only writable tree (HOME and TMPDIR); wiped after \
             the call.\n",
        );
        profile.push_str(&rule("allow file-read* file-write*", vec![subpath(&tmp)]));
        profile.push_str(
            "; Execution: the plugin's own files and the interpreters a plugin may legitimately \
             need.\n",
        );
        // `/bin/sh` execs the shell the selector names, so that shell is
        // executable too: the three a Mac's selector can point at.
        profile.push_str(&rule(
            "allow process-exec",
            [
                subpath(&plugin_root),
                literal("/usr/bin/env"),
                literal("/bin/sh"),
                literal("/bin/bash"),
                literal("/bin/zsh"),
                literal("/bin/dash"),
            ]
            .into_iter()
            .chain(trees(&INTERPRETER_TREES))
            .chain([subpath("/Library/Frameworks")])
            .collect(),
        ));
        profile.push_str(&rule(
            "allow file-map-executable",
            [subpath(&plugin_root)]
                .into_iter()
                .chain(trees(&[
                    "/usr",
                    "/bin",
                    "/sbin",
                    "/System",
                    "/Library/Frameworks",
                ]))
                .chain(trees(&INTERPRETER_TREES))
                .collect(),
        ));
        profile.push_str("(allow process-fork)\n");
        profile.push_str(
            "; Kernel facts runtimes read at start. Other processes' arguments and environments \
             (kern.proc*) stay denied: they would expose the daemon's.\n",
        );
        profile.push_str("(allow sysctl-read)\n");
        // The profile is ASCII only (SBPL's reader is undocumented on other
        // bytes) and this deny uses `.*`, so it holds whether SBPL matches a
        // regex by search or in full: `kern.procargs.<pid>` is another
        // process's environment.
        profile.push_str(&rule(
            "deny sysctl-read",
            vec![r#"(sysctl-name #"^kern\.proc.*")"#.to_string()],
        ));
        profile.push_str("; No egress: v1 plugins have no network.\n");
        profile.push_str("(deny network*)\n");
        Ok(profile)
    }

    /// The macOS arguments after the launcher (pure, like
    /// [`Self::bwrap_argv`], which leaves the program to the spawn as
    /// well): `-p <profile> -- <command> <args>`, every `/plugin` path
    /// translated to the plugin's real directory. [`Self::spawn_seatbelt`]
    /// prefixes [`SANDBOX_EXEC`]; a vector that carried it too handed the
    /// launcher its own name as the first option ("Exactly one of -f, -n,
    /// -p must be specified").
    pub fn seatbelt_argv(&self, tmp: &Path) -> Result<Vec<String>, SandboxError> {
        let mut argv = vec![
            "-p".to_string(),
            self.seatbelt_profile(tmp)?,
            "--".to_string(),
        ];
        argv.push(translate_plugin_path(&self.command, &self.plugin_root));
        argv.extend(
            self.args
                .iter()
                .map(|arg| translate_plugin_path(arg, &self.plugin_root)),
        );
        Ok(argv)
    }

    /// The plugin's whole environment on macOS (pure): `PATH`, `HOME` and
    /// `TMPDIR` (both the per-call temp dir), `PLUGIN_ROOT`, then the
    /// declared secrets — the `--clearenv` parity of the bwrap backend.
    pub fn seatbelt_env(&self, tmp: &Path) -> Vec<(String, String)> {
        let tmp = tmp.display().to_string();
        let mut env = vec![
            ("PATH".to_string(), SEATBELT_PATH.to_string()),
            ("HOME".to_string(), tmp.clone()),
            ("TMPDIR".to_string(), tmp),
            (
                "PLUGIN_ROOT".to_string(),
                self.plugin_root.display().to_string(),
            ),
        ];
        env.extend(self.secret_env());
        env
    }

    /// Run one MCP `tools/call` and return the plugin's text answer.
    pub fn call(&self, tool: &str, args: &Value) -> Result<String, SandboxError> {
        let started = Instant::now();
        let mut sandboxed = self.spawn()?;
        let child = &mut sandboxed.child;
        let stdin = child
            .stdin
            .as_mut()
            .ok_or_else(|| SandboxError::Spawn("stdin pipe".into()))?;
        let mut send = |msg: &Value| -> Result<(), SandboxError> {
            let line =
                serde_json::to_string(msg).map_err(|e| SandboxError::Protocol(e.to_string()))?;
            stdin
                .write_all(line.as_bytes())
                .and_then(|_| stdin.write_all(b"\n"))
                .and_then(|_| stdin.flush())
                .map_err(|e| SandboxError::Protocol(format!("write: {e}")))
        };
        send(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "ka-agent", "version": env!("CARGO_PKG_VERSION")}
            }
        }))?;
        send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))?;
        send(&json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {"name": tool, "arguments": args}
        }))?;
        let answer = self.read_answer(child);
        let status = child.wait().ok();
        let stderr_tail = child
            .stderr
            .take()
            .map(|err| {
                use std::io::Read;
                let mut buf = Vec::new();
                let _ = err.take(2048).read_to_end(&mut buf);
                String::from_utf8_lossy(&buf).trim().to_string()
            })
            .unwrap_or_default();
        let answer = match answer {
            Err(SandboxError::Protocol(e)) if e.contains("exited before answering") => {
                // The sandbox never started (tool missing, restricted user
                // namespaces, a refused profile) or the plugin crashed before
                // answering: say which, with the stderr tail that was
                // collected for exactly this case.
                let code = status.map(|s| s.to_string()).unwrap_or_default();
                Err(exited_before_answer(&code, &stderr_tail))
            }
            other => other,
        };
        let answer = answer?;
        let _ = started;
        // The answer's text, capped.
        let mut text = answer;
        if text.len() > OUTPUT_CAP {
            // Char-boundary cut: model output is routinely non-ASCII and a
            // byte cut would panic.
            text.truncate(ka_agent_core::truncate_at_char(&text, OUTPUT_CAP).len());
            text.push_str("… (truncated)");
        }
        Ok(text)
    }

    /// Start the sandboxed subprocess for this host. Fails closed: a host
    /// without a backend refuses, and a backend that cannot start is an
    /// error naming the fix — never a bare run.
    #[cfg(target_os = "linux")]
    fn spawn(&self) -> Result<Spawned, SandboxError> {
        self.spawn_bwrap()
    }

    #[cfg(target_os = "macos")]
    fn spawn(&self) -> Result<Spawned, SandboxError> {
        self.spawn_seatbelt()
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn spawn(&self) -> Result<Spawned, SandboxError> {
        Err(SandboxError::UnsupportedPlatform(std::env::consts::OS))
    }

    /// Linux: `bwrap <argv>`; the child environment is bwrap's `--clearenv`.
    #[cfg(target_os = "linux")]
    fn spawn_bwrap(&self) -> Result<Spawned, SandboxError> {
        let mut cmd = Command::new("bwrap");
        Self::wire_stdio(cmd.args(self.bwrap_argv()));
        cmd.spawn().map(|child| Spawned { child }).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                SandboxError::NoBubblewrap
            } else {
                SandboxError::Spawn(e.to_string())
            }
        })
    }

    /// macOS: `sandbox-exec -p <profile> -- <argv>`. sandbox-exec passes its
    /// own environment through, so the cleared one here is the plugin's
    /// `--clearenv`; the per-call temp dir is already in place behind
    /// `HOME`/`TMPDIR` and is wiped when the call ends.
    #[cfg(target_os = "macos")]
    fn spawn_seatbelt(&self) -> Result<Spawned, SandboxError> {
        // Seatbelt matches canonical paths, so the profile, the environment
        // and the cwd all name the resolved root.
        let plugin_root = std::fs::canonicalize(&self.plugin_root)
            .map_err(|e| SandboxError::Spawn(format!("{}: {e}", self.plugin_root.display())))?;
        let sandbox = Sandbox {
            plugin_root,
            ..self.clone()
        };
        let temp = PrivateTemp::create()?;
        let argv = sandbox.seatbelt_argv(temp.path())?;
        let mut cmd = Command::new(SANDBOX_EXEC);
        Self::wire_stdio(
            cmd.args(argv)
                .env_clear()
                .envs(sandbox.seatbelt_env(temp.path()))
                // The plugin starts in its own directory: that is what a
                // relative path means for a macOS plugin.
                .current_dir(&sandbox.plugin_root),
        );
        match cmd.spawn() {
            Ok(child) => Ok(Spawned { child, _temp: temp }),
            Err(e) => Err(if e.kind() == std::io::ErrorKind::NotFound {
                SandboxError::NoSandboxExec
            } else {
                SandboxError::Spawn(format!(
                    "{e} — {SANDBOX_EXEC} ships with macOS, check it is executable"
                ))
            }),
        }
    }

    /// The MCP-stdio wiring both backends share: JSON-RPC on stdin/stdout;
    /// stderr captured for the failure message (`KAGENT_PLUGIN_DEBUG=1` also
    /// streams it live: authoring and ops).
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn wire_stdio(cmd: &mut Command) {
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(
            if std::env::var("KAGENT_PLUGIN_DEBUG").is_ok() {
                Stdio::inherit()
            } else {
                Stdio::piped()
            },
        );
    }

    /// Read stdout lines until the `tools/call` response (id 2) arrives, the
    /// process dies, or the watchdog kills it at the deadline.
    fn read_answer(&self, child: &mut Child) -> Result<String, SandboxError> {
        let done = Arc::new(AtomicBool::new(false));
        let killed = Arc::new(AtomicBool::new(false));
        let watchdog_done = Arc::clone(&done);
        let watchdog_killed = Arc::clone(&killed);
        let pid = child.id();
        let watchdog = std::thread::spawn(move || {
            let deadline = Instant::now() + CALL_TIMEOUT;
            while Instant::now() < deadline {
                if watchdog_done.load(Ordering::Relaxed) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            // Wall clock exceeded: hard-kill (the read below then sees EOF).
            watchdog_killed.store(true, Ordering::Relaxed);
            let _ = Command::new("kill").arg("-9").arg(pid.to_string()).status();
        });
        let answer = (|| -> Result<String, SandboxError> {
            let stdout = child
                .stdout
                .take()
                .ok_or_else(|| SandboxError::Spawn("stdout pipe".into()))?;
            let reader = BufReader::new(stdout);
            for line in reader.lines() {
                let line = line.map_err(|e| SandboxError::Protocol(format!("read: {e}")))?;
                if line.trim().is_empty() {
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                if msg.get("id").and_then(Value::as_i64) == Some(2) {
                    let result = &msg["result"];
                    if result.get("isError").and_then(Value::as_bool) == Some(true) {
                        let detail = result["content"][0]["text"]
                            .as_str()
                            .unwrap_or("unknown plugin error");
                        return Err(SandboxError::Failed(detail.to_string()));
                    }
                    return result["content"][0]["text"]
                        .as_str()
                        .map(str::to_string)
                        .ok_or_else(|| SandboxError::Protocol("no text in answer".into()));
                }
            }
            Err(SandboxError::Protocol(
                "plugin exited before answering".into(),
            ))
        })();
        let watchdog_killed = killed.load(Ordering::Relaxed);
        done.store(true, Ordering::Relaxed);
        let _ = watchdog.join();
        // A watchdog kill is the timeout; an EOF without it means the
        // sandbox never started or the plugin crashed — the caller has the
        // stderr tail for that case.
        if watchdog_killed {
            return Err(SandboxError::Timeout);
        }
        answer
    }
}

/// A started sandbox: the child, and what the host undoes when the call
/// ends.
struct Spawned {
    child: Child,
    /// The per-call private temp dir, wiped when this drops — the call
    /// returned, failed or timed out.
    #[cfg(target_os = "macos")]
    _temp: PrivateTemp,
}

/// The per-call private temp dir on macOS: created by the host under its
/// `TMPDIR`, mode 0700, canonical (Seatbelt matches real paths), wiped on
/// drop. The only tree a plugin can write; it is also its `HOME`/`TMPDIR`.
#[cfg(target_os = "macos")]
struct PrivateTemp {
    path: PathBuf,
}

#[cfg(target_os = "macos")]
impl PrivateTemp {
    fn create() -> Result<Self, SandboxError> {
        use rand_core::RngCore;
        use std::os::unix::fs::DirBuilderExt;
        let base = std::env::temp_dir();
        // A fresh random name each try: `create` (not `create_dir_all`) fails
        // on an existing entry, so a collision is retried, never reused.
        for _ in 0..8 {
            let mut nonce = [0u8; 16];
            rand_core::OsRng.fill_bytes(&mut nonce);
            let dir = base.join(format!("ka-plugin-{}", hex(&nonce)));
            match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => match std::fs::canonicalize(&dir) {
                    Ok(path) => return Ok(Self { path }),
                    Err(e) => {
                        let _ = std::fs::remove_dir(&dir);
                        return Err(SandboxError::Spawn(format!("{}: {e}", dir.display())));
                    }
                },
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => {
                    return Err(SandboxError::Spawn(format!("{}: {e}", dir.display())));
                }
            }
        }
        Err(SandboxError::Spawn(format!(
            "{}: no free temp dir name",
            base.display()
        )))
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(target_os = "macos")]
impl Drop for PrivateTemp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// `/plugin` on macOS: Seatbelt cannot mount, so a declared command or an
/// argument that IS a `/plugin` path (the whole argument) names the plugin's
/// real directory instead. Anything else — a bare name, a value that merely
/// contains `/plugin/` — passes through untouched.
pub fn translate_plugin_path(arg: &str, plugin_root: &Path) -> String {
    match arg.strip_prefix(PLUGIN_MOUNT) {
        Some("") => plugin_root.display().to_string(),
        Some(rest) if rest.starts_with('/') => {
            format!("{}{rest}", plugin_root.display())
        }
        _ => arg.to_string(),
    }
}

/// Characters a Seatbelt profile string literal carries without risk (the
/// engine's Seatbelt backend uses the same rule). Anything else — a quote
/// could end the literal and inject a directive — refuses the call with a
/// named error instead of being escaped.
fn seatbelt_path_expressible(path: &Path) -> bool {
    path.to_str().is_some_and(|s| {
        s.chars()
            .all(|c| c.is_ascii_alphanumeric() || " /._-+@".contains(c))
    })
}

/// The path components above `roots` that no read rule already covers, as
/// SBPL literals: stat-able only, so an interpreter can resolve its own real
/// path. Ancestors inside the daemon's data root are left out — that tree is
/// denied wholesale. Sorted and deduplicated, so the profile is stable.
fn metadata_literals(roots: &[&Path], data_root: Option<&Path>) -> Vec<String> {
    let readable: Vec<&Path> = SYSTEM_READ_TREES
        .iter()
        .chain(INTERPRETER_TREES.iter())
        .map(Path::new)
        .collect();
    let mut out: Vec<&Path> = Vec::new();
    for root in roots {
        for ancestor in root.ancestors().skip(1) {
            let covered = readable.iter().any(|t| ancestor.starts_with(t));
            let in_data_root = data_root.is_some_and(|d| ancestor.starts_with(d));
            if !covered && !in_data_root {
                out.push(ancestor);
            }
        }
    }
    out.sort_unstable();
    out.dedup();
    out.iter()
        .map(|p| format!("(literal \"{}\")", p.display()))
        .collect()
}

/// The failure for a sandbox that died before answering: the exit status and
/// the stderr tail say which — the sandbox never started (tool missing,
/// restricted user namespaces, a refused profile) or the plugin crashed.
fn exited_before_answer(code: &str, stderr_tail: &str) -> SandboxError {
    if cfg!(target_os = "macos")
        && let Some(refused) = seatbelt_refusal(stderr_tail)
    {
        return refused;
    }
    if stderr_tail.is_empty() {
        SandboxError::Failed(format!("plugin exited before answering ({code})"))
    } else {
        SandboxError::Failed(format!(
            "plugin exited before answering ({code}): {stderr_tail}"
        ))
    }
}

/// `sandbox-exec`'s own diagnostic on stderr means the profile was refused
/// and nothing ran: say that, with the fix, instead of blaming the plugin.
/// Pure, so the classification is testable on every OS.
fn seatbelt_refusal(stderr_tail: &str) -> Option<SandboxError> {
    stderr_tail
        .starts_with("sandbox-exec")
        .then(|| SandboxError::ProfileRefused(stderr_tail.to_string()))
}

/// Lowercase hex, for the temp dir name.
#[cfg(target_os = "macos")]
fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut out, b| {
            let _ = write!(out, "{b:02x}");
            out
        })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    fn sandbox() -> Sandbox {
        Sandbox {
            plugin_root: PathBuf::from("/data/plugins/probe"),
            command: "/plugin/bin/probe".into(),
            args: vec![],
            secrets: [("probe.token".to_string(), "s3cr3t".to_string())]
                .into_iter()
                .collect(),
        }
    }

    /// Live run against a POSIX-sh MCP plugin: requires bubblewrap (CI
    /// installs it; the README documents it).
    #[test]
    #[cfg(target_os = "linux")] // bubblewrap is Linux-only
    fn runs_a_script_plugin_and_sees_only_the_sandbox_view() {
        if !bwrap_present() {
            panic!("bubblewrap is required for the sandbox tests: apt install bubblewrap");
        }
        let dir = std::env::temp_dir().join("ka-sandbox-smoke");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        std::fs::write(
            dir.join("bin/probe"),
            "#!/bin/sh\nwhile IFS= read -r line; do\n  case \"$line\" in\n    *'\"method\":\"initialize\"'*) printf '{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"protocolVersion\":\"2025-06-18\",\"capabilities\":{},\"serverInfo\":{\"name\":\"smoke\"}}}\n';;\n    *'\"id\":2'*) printf '{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"PATH=%s HOME=%s\"}]}}\n' \"$PATH\" \"$HOME\";;\n  esac\ndone\n",
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            dir.join("bin/probe"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        let sandbox = Sandbox {
            plugin_root: dir.clone(),
            command: "/plugin/bin/probe".into(),
            args: vec![],
            secrets: [("smoke.token".to_string(), "s3cr3t".to_string())]
                .into_iter()
                .collect(),
        };
        let answer = sandbox
            .call("smoke.echo", &serde_json::json!({}))
            .expect("sandbox call");
        assert!(
            answer.contains("PATH=/usr/bin:/bin") && answer.contains("HOME=/tmp/home"),
            "sandbox view wrong: {answer}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The same plugin, declared the same way, under Seatbelt: the command
    /// is translated, `HOME` is the writable per-call temp dir, the plugin
    /// directory is read-only, `/Users` cannot be listed, and the temp dir is
    /// gone once the call returns. Builtins only: no other binary may run.
    #[test]
    #[cfg(target_os = "macos")] // Seatbelt is macOS-only
    fn runs_a_script_plugin_under_seatbelt_and_sees_only_the_sandbox_view() {
        let dir =
            std::env::temp_dir().join(format!("ka-sandbox-smoke-macos-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        std::fs::write(
            dir.join("bin/probe"),
            r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-06-18","capabilities":{},"serverInfo":{"name":"smoke"}}}\n' ;;
    *'"id":2'*)
      if ( : > "$HOME/x" ) 2>/dev/null; then home_write=ok; else home_write=FAILED; fi
      if ( : > "$PLUGIN_ROOT/escape" ) 2>/dev/null; then plugin_write=FAILED; else plugin_write=blocked; fi
      printf '{"jsonrpc":"2.0","id":2,"result":{"content":[{"type":"text","text":"PATH=%s HOME=%s TMPDIR=%s ROOT=%s home_write=%s plugin_write=%s users=%s"}]}}\n' "$PATH" "$HOME" "$TMPDIR" "$PLUGIN_ROOT" "$home_write" "$plugin_write" /Users/*
      ;;
  esac
done
"#,
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            dir.join("bin/probe"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        let sandbox = Sandbox {
            plugin_root: dir.clone(),
            command: "/plugin/bin/probe".into(),
            args: vec![],
            secrets: [("smoke.token".to_string(), "s3cr3t".to_string())]
                .into_iter()
                .collect(),
        };
        let answer = sandbox
            .call("smoke.echo", &serde_json::json!({}))
            .expect("sandbox call");
        let root = std::fs::canonicalize(&dir).unwrap().display().to_string();
        for expected in [
            format!("PATH={SEATBELT_PATH}"),
            format!("ROOT={root}"),
            "home_write=ok".to_string(),
            "plugin_write=blocked".to_string(),
            // The glob stays literal when /Users cannot be listed.
            "users=/Users/*".to_string(),
        ] {
            assert!(
                answer.contains(&expected),
                "{expected} missing from: {answer}"
            );
        }
        let home = answer
            .split(' ')
            .find_map(|word| word.strip_prefix("HOME="))
            .expect("HOME in the answer");
        assert!(
            answer.contains(&format!("TMPDIR={home}")),
            "TMPDIR is HOME: {answer}"
        );
        assert!(!Path::new(home).exists(), "temp dir wiped: {home}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")] // its only caller is the Linux-gated test
    fn bwrap_present() -> bool {
        std::process::Command::new("bwrap")
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok()
    }

    #[test]
    fn argv_unshares_net_clears_env_and_mounts_the_plugin_ro() {
        let argv = sandbox().bwrap_argv().join(" ");
        assert!(argv.contains("--unshare-net"), "{argv}");
        assert!(argv.contains("--clearenv"), "{argv}");
        assert!(argv.contains("--tmpfs /tmp"), "{argv}");
        assert!(argv.contains("/data/plugins/probe /plugin"), "{argv}");
        assert!(argv.contains("PROBE_TOKEN s3cr3t"), "{argv}");
        // The dotted secret name is never used as an env var name.
        assert!(!argv.contains("probe.token"), "{argv}");
        // The instance's own environment never leaks in: only PATH/HOME and
        // the declared secret are set.
        assert!(!argv.contains("KA_AGENT"), "{argv}");
        assert!(!argv.contains("TELEGRAM"), "{argv}");
    }

    #[test]
    fn seatbelt_profile_denies_by_default_and_gives_back_only_the_plugin_and_temp_trees() {
        let tmp = Path::new("/private/var/folders/nw/abc/T/ka-plugin-0");
        let profile = sandbox().seatbelt_profile(tmp).unwrap();
        let lines: Vec<&str> = profile.lines().collect();
        let line = |needle: &str| -> usize {
            lines
                .iter()
                .position(|l| l.contains(needle))
                .unwrap_or_else(|| panic!("{needle} missing from:\n{profile}"))
        };

        // Deny by default, and never an unscoped allow.
        let version = line("(version 1)");
        assert_eq!(lines[version + 1], "(deny default)");
        assert!(!profile.contains("(allow default)"), "{profile}");
        // No egress, and it is the last word.
        assert_eq!(lines.last(), Some(&"(deny network*)"));
        // System read-only, on every tree the contract names.
        for tree in SYSTEM_READ_TREES {
            assert!(
                profile.contains(&format!("(subpath \"{tree}\")")),
                "{tree}: {profile}"
            );
        }
        // The only writes anywhere: the per-call temp dir and /dev/null.
        let writes: Vec<&str> = lines
            .iter()
            .copied()
            .filter(|l| l.starts_with("(allow ") && l.contains("file-write"))
            .collect();
        assert_eq!(
            writes,
            [
                "(allow file-write-data (literal \"/dev/null\"))",
                "(allow file-read* file-write* (subpath \"/private/var/folders/nw/abc/T/ka-plugin-0\"))",
            ],
            "{profile}"
        );
        // No home directory, neither read nor write; the daemon's data root
        // (secret store, state.db, other plugins) neither.
        for denied in [
            "(deny file-read* (subpath \"/Users\"))",
            "(deny file-write* (subpath \"/Users\"))",
            "(deny file-read* file-write* (subpath \"/data\"))",
        ] {
            assert!(lines.contains(&denied), "{denied} missing from:\n{profile}");
        }
        // SBPL is last-match-wins: every deny precedes the two allows that
        // carve the plugin's trees back out of them.
        let plugin_allow = line("(allow file-read* (subpath \"/data/plugins/probe\"))");
        let temp_allow = line("(allow file-read* file-write*");
        for preceding in [
            line("(deny file-read* (subpath \"/Users\"))"),
            line("(deny file-write* (subpath \"/Users\"))"),
            line("(deny file-read* file-write* (subpath \"/data\"))"),
            line("(deny file-read* (subpath \"/opt/homebrew/etc\")"),
        ] {
            assert!(preceding < plugin_allow, "{profile}");
        }
        assert!(plugin_allow < temp_allow, "{profile}");
        // Metadata only on the path components above the granted trees, and
        // never inside the data root.
        let metadata = lines
            .iter()
            .find(|l| l.starts_with("(allow file-read-metadata"))
            .unwrap();
        for component in [
            "(literal \"/\")",
            "(literal \"/opt\")",
            "(literal \"/Library\")",
            "(literal \"/private\")",
            "(literal \"/private/var/folders/nw/abc/T\")",
        ] {
            assert!(
                metadata.contains(component),
                "{component} missing from: {metadata}"
            );
        }
        assert!(!metadata.contains("/data"), "{metadata}");
        // Execution: the plugin's own files, env, the `sh` launcher and the
        // shells it can exec, the interpreter trees — the whole list.
        let exec = lines
            .iter()
            .find(|l| l.starts_with("(allow process-exec"))
            .unwrap();
        assert_eq!(
            *exec,
            "(allow process-exec (subpath \"/data/plugins/probe\") (literal \"/usr/bin/env\") \
             (literal \"/bin/sh\") (literal \"/bin/bash\") (literal \"/bin/zsh\") \
             (literal \"/bin/dash\") (subpath \"/opt/homebrew\") (subpath \"/usr/local\") \
             (subpath \"/Library/Frameworks\"))",
            "{profile}"
        );
        // What the `sh` launcher needs before it can exec anything (the
        // macOS CI runner showed each denial): the listing of `/`, and the
        // variant selector. Data on `/` and on nothing else above the trees.
        assert!(
            lines.contains(&"(allow file-read-data (literal \"/\"))"),
            "{profile}"
        );
        assert!(
            lines.contains(&"(allow file-read-metadata (literal \"/private/var/select/sh\"))"),
            "{profile}"
        );
        let data_roots: Vec<&str> = lines
            .iter()
            .copied()
            .filter(|l| l.starts_with("(allow file-read-data"))
            .collect();
        assert_eq!(
            data_roots,
            ["(allow file-read-data (literal \"/\"))"],
            "{profile}"
        );
        // Other processes' environments stay unreadable, after the allow.
        assert!(
            line("(allow sysctl-read)")
                < line("(deny sysctl-read (sysctl-name #\"^kern\\.proc.*\"))"),
            "{profile}"
        );
    }

    #[test]
    fn seatbelt_profile_refuses_a_path_it_cannot_quote() {
        // A quote could end the SBPL literal and inject a directive: the call
        // is refused before anything runs, and the error says why.
        let hostile = Sandbox {
            plugin_root: PathBuf::from("/data/x\" (allow default) y"),
            ..sandbox()
        };
        let err = hostile
            .seatbelt_argv(Path::new("/private/tmp/ka-plugin-0"))
            .unwrap_err();
        assert!(matches!(&err, SandboxError::ProfileRefused(_)), "{err}");
        assert!(err.to_string().contains("never run unsandboxed"), "{err}");
        assert!(err.to_string().contains("plain paths"), "{err}");
        let err = sandbox()
            .seatbelt_argv(Path::new("/private/tmp/ka\\plugin"))
            .unwrap_err();
        assert!(matches!(&err, SandboxError::ProfileRefused(_)), "{err}");
        // Non-ASCII is refused as well; a space is fine.
        assert!(
            sandbox()
                .seatbelt_argv(Path::new("/private/tmp/plugín"))
                .is_err()
        );
        assert!(
            Sandbox {
                plugin_root: PathBuf::from(
                    "/Users/mia/Library/Application Support/ka-agent/plugins/probe"
                ),
                ..sandbox()
            }
            .seatbelt_argv(Path::new("/private/tmp/ka-plugin-0"))
            .is_ok()
        );
    }

    #[test]
    fn seatbelt_argv_translates_plugin_paths_and_passes_only_its_own_environment() {
        let sandbox = Sandbox {
            command: "/usr/bin/env".into(),
            args: vec![
                "node".into(),
                "/plugin/server.js".into(),
                "--config=/plugin/x.toml".into(),
                "/plugin".into(),
                "/plugins".into(),
            ],
            ..sandbox()
        };
        let tmp = Path::new("/private/var/folders/nw/abc/T/ka-plugin-1");
        let argv = sandbox.seatbelt_argv(tmp).unwrap();
        // The launcher is the spawn's, never the vector's: carrying it too
        // handed sandbox-exec its own name as the first option.
        assert_eq!(argv[0], "-p");
        assert_eq!(argv[1], sandbox.seatbelt_profile(tmp).unwrap());
        assert_eq!(argv[2], "--");
        // Only an argument that IS a /plugin path moves; a bare name and a
        // value merely containing one are the plugin's to interpret.
        assert_eq!(
            &argv[3..],
            [
                "/usr/bin/env",
                "node",
                "/data/plugins/probe/server.js",
                "--config=/plugin/x.toml",
                "/data/plugins/probe",
                "/plugins",
            ]
        );
        // --clearenv parity: PATH, HOME and TMPDIR (the temp dir),
        // PLUGIN_ROOT and the declared secret — nothing else.
        assert_eq!(
            sandbox.seatbelt_env(tmp),
            vec![
                ("PATH".to_string(), SEATBELT_PATH.to_string()),
                ("HOME".to_string(), tmp.display().to_string()),
                ("TMPDIR".to_string(), tmp.display().to_string()),
                ("PLUGIN_ROOT".to_string(), "/data/plugins/probe".to_string()),
                ("PROBE_TOKEN".to_string(), "s3cr3t".to_string()),
            ]
        );
    }

    #[test]
    fn a_sandbox_that_dies_before_answering_names_the_culprit() {
        let err = exited_before_answer("exit status: 101", "panic: boom");
        assert!(
            matches!(&err, SandboxError::Failed(m) if m == "plugin exited before answering (exit status: 101): panic: boom")
        );
        let err = exited_before_answer("signal: 9", "");
        assert!(
            matches!(&err, SandboxError::Failed(m) if m == "plugin exited before answering (signal: 9)")
        );
        // sandbox-exec's own diagnostic: nothing ran, and the error says so
        // rather than blame the plugin. A plugin's stderr is not mistaken
        // for it.
        let refused = seatbelt_refusal("sandbox-exec: sandbox_apply: Operation not permitted")
            .expect("a refusal");
        assert!(
            matches!(&refused, SandboxError::ProfileRefused(m) if m.contains("sandbox_apply")),
            "{refused}"
        );
        assert!(
            refused.to_string().contains("never run unsandboxed"),
            "{refused}"
        );
        assert!(seatbelt_refusal("env: node: Operation not permitted").is_none());
        assert!(seatbelt_refusal("").is_none());
    }
}
