//! M7 e2e: the web UI over the real binary — loopback bind, single-use login
//! token, session cookie flags, every page reachable, POST-only mutations,
//! and HTML escaping of user-derived text. A raw `TcpStream` client keeps the
//! test dependency-free and lets it assert raw headers (Set-Cookie flags).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// The policy every HTML response carries, pinned whole. A substring check
/// on `script-src 'self'` stays green when `'wasm-unsafe-eval'` or
/// `'unsafe-inline'` is appended, and an admin session is one POST away from
/// a command the next worker starts (`POST /mcp/add`). A deliberate change
/// to `ka_agent_web::CSP` edits this string too.
const EXPECTED_CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'";

fn temp_root(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("ka-agent-web-e2e-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A port that was free when checked and is unlikely to be handed out
/// again: the tests run in parallel, so binding :0 and releasing it (the
/// usual trick) can give two of them the same port before either daemon
/// binds. Each call takes a unique slot: within one test binary the
/// candidate ports never repeat (`slot * 11`), and the per-process base
/// (20 apart) keeps adjacent processes' 10-port check windows disjoint.
fn free_port() -> u16 {
    use std::sync::atomic::{AtomicU16, Ordering};
    static NEXT: AtomicU16 = AtomicU16::new(0);
    let slot = NEXT.fetch_add(1, Ordering::Relaxed) as u32;
    let base = 20_000 + (std::process::id() % 400) * 20;
    let candidate = (base + slot * 11) as u16;
    for i in 0..10 {
        let port = candidate + i;
        if std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
    panic!("no free port in the test range");
}

struct Daemon {
    child: Child,
    data: std::path::PathBuf,
    port: u16,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Daemon {
    fn env(&self) -> [(String, std::path::PathBuf); 1] {
        [("KA_AGENT_DATA_DIR".to_string(), self.data.clone())]
    }

    /// `ka-agent dashboard --no-open` → the one-shot login URL.
    fn web_token(&self) -> String {
        // The dashboard needs the daemon's admin socket; wait for it.
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            if !self.data.join("admin.sock").exists() {
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
            break;
        }
        // The web listener binds shortly after the admin socket; retry
        // while the daemon is still publishing `web.url` (a plain
        // "web UI is off" here is a startup race, not a verdict).
        let deadline = Instant::now() + Duration::from_secs(15);
        let out = loop {
            let out = Command::new(env!("CARGO_BIN_EXE_ka-agent"))
                .args(["dashboard", "--no-open"])
                .envs(self.env())
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&out.stderr).to_string();
            if out.status.success() {
                break out;
            }
            // Both wordings mean "the URL is not published yet": the old
            // "off" one (web.enabled false) and the C4 one (enabled but the
            // listener has not bound). A real bind failure keeps the same
            // C4 wording and fails after the deadline.
            assert!(
                (stderr.contains("web UI is off") || stderr.contains("web UI failed to start"))
                    && Instant::now() < deadline,
                "dashboard exited {:?} stderr={stderr}",
                out.status
            );
            std::thread::sleep(Duration::from_millis(100));
        };
        let stdout = String::from_utf8_lossy(&out.stdout);
        let line = stdout
            .lines()
            .find(|l| l.starts_with("open: "))
            .expect("login URL on stdout");
        line["open: ".len()..].trim().to_string()
    }
}

fn spawn_daemon(root: &std::path::Path, port: u16) -> Daemon {
    spawn_daemon_extra(root, port, "")
}

/// The same daemon with extra config text (roles, tools) appended.
fn spawn_daemon_extra(root: &std::path::Path, port: u16, extra: &str) -> Daemon {
    let ws = root.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let cfg = root.join("ka-agent.toml");
    std::fs::write(
        &cfg,
        format!(
            "workspace = {:?}\nmode = \"guarded\"\nturn_grace_secs = 5\n{extra}",
            ws.display().to_string()
        ),
    )
    .unwrap();
    let data = root.join("data");
    // A scripted speaker: web chat turns must stream answers without keys.
    let sc = root.join("web.json");
    std::fs::write(
        &sc,
        // The scripted speaker drains every remaining step on the first
        // model request, so only the first turn ever streams text; the live
        // SSE assertions below therefore watch the new turn's own events.
        r#"{ "steps": [ {"text": "web-hello"} ], "stop": "done", "cost_usd": 0.0001, "tokens": 3 }"#,
    )
    .unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_ka-agent"))
        .arg("run")
        .arg("--config")
        .arg(&cfg)
        .arg("--web-port")
        .arg(port.to_string())
        .arg("--scenario")
        .arg(&sc)
        .env("KA_AGENT_DATA_DIR", &data)
        .env_remove("KA_MODEL")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    Daemon { child, data, port }
}

/// `ka-agent user invite --role <role>` against the daemon's data dir.
fn mint_invite(daemon: &Daemon, role: &str) -> String {
    let config = daemon
        .data
        .parent()
        .expect("data root has a parent")
        .join("ka-agent.toml");
    let out = Command::new(env!("CARGO_BIN_EXE_ka-agent"))
        .args(["user", "invite", "--role", role])
        .arg("--config")
        .arg(&config)
        .envs(daemon.env())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "user invite: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    stdout
        .lines()
        .find_map(|l| l.strip_prefix("invite code: "))
        .expect("invite code on stdout")
        .trim()
        .to_string()
}

/// Redeem an invite in the panel and return the session cookie.
fn redeem(port: u16, code: &str, username: &str, password: &str) -> Http {
    let body = format!(
        "code={}&username={}&password={}",
        code.replace('-', "%2D"),
        username,
        password
    );
    request(port, "POST", "/invite", None, &body)
}

/// ADR-0004: a member account reaches the chat only; the operator sees the
/// whole panel. The invite is minted by the real CLI and redeemed at
/// `/invite`, so the account path itself is under test.
#[test]
fn member_realm_is_chat_only() {
    let root = temp_root("role");
    let port = free_port();
    // The invite is minted before the daemon takes the store (an admin
    // would do this with the daemon stopped, or through the panel's Users
    // page while it runs).
    let cfg = root.join("ka-agent.toml");
    std::fs::write(
        &cfg,
        format!(
            "workspace = {:?}\n[[role]]\nname = \"member\"\nmode = \"readonly\"\nallow = [\"read\"]\n",
            root.join("ws").display()
        ),
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_ka-agent"))
        .args(["user", "invite", "--role", "member", "--config"])
        .arg(&cfg)
        .env("KA_AGENT_DATA_DIR", root.join("data"))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "user invite: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let code = String::from_utf8_lossy(&out.stdout)
        .lines()
        .find_map(|l| l.strip_prefix("invite code: "))
        .expect("invite code")
        .trim()
        .to_string();
    let mut daemon = spawn_daemon_extra(
        &root,
        port,
        "[[role]]\nname = \"member\"\nmode = \"readonly\"\nallow = [\"read\"]\n",
    );
    wait_web(port, Duration::from_secs(30));
    let resp = redeem(port, &code, "ana", "longpassword");
    assert_eq!(
        resp.status, 303,
        "invite redemption redirects: {}",
        resp.body
    );
    let set = resp.header("set-cookie").expect("Set-Cookie on invite");
    assert!(set.contains("HttpOnly"), "cookie not HttpOnly: {set}");
    assert!(set.contains("SameSite=Strict"), "cookie not Strict: {set}");
    let cookie = resp.cookie();

    // The member's chat page renders without admin navigation.
    let page = request(port, "GET", "/", Some(&cookie), "");
    assert_eq!(page.status, 200);
    assert!(
        !page.body.contains("href=\"/approvals\""),
        "no admin navigation on a member page"
    );
    // Every admin surface is refused.
    for path in [
        "/status",
        "/approvals",
        "/audit",
        "/memory",
        "/contacts",
        "/users",
        "/kb",
    ] {
        let resp = request(port, "GET", path, Some(&cookie), "");
        assert_eq!(resp.status, 403, "{path} must be admin-only: {}", resp.body);
    }
    let resp = request(port, "POST", "/settings", Some(&cookie), "mode=allow");
    assert_eq!(resp.status, 403, "a member cannot mutate settings");
    // A chat post routes as `web:ana`, so the role gates apply server-side.
    // `/model` is a member command now (filtered by the group allowlist;
    // this account has no groups, so the full catalog lists).
    let resp = say(port, &cookie, "/model");
    assert_eq!(resp.status, 200);
    assert!(!resp.body.contains("not available"), "{}", resp.body);
    assert!(resp.body.contains("/model"), "{}", resp.body);
    // The member's status and transcript are theirs to read; the
    // operator's commands are not theirs to run.
    for body in [r#"{"op":"status"}"#, r#"{"op":"history"}"#] {
        let resp = request(port, "POST", "/op", Some(&cookie), body);
        assert_eq!(resp.status, 200, "{body}: {}", resp.body);
        assert!(resp.body.contains("\"ok\":true"), "{body}: {}", resp.body);
    }
    let command = request(
        port,
        "POST",
        "/op",
        Some(&cookie),
        r#"{"op":"command","text":"/help"}"#,
    );
    assert_eq!(command.status, 404, "{}", command.body);

    // The operator's session is unaffected and sees the users page.
    let admin = login(&daemon);
    let status = request(port, "GET", "/status", Some(&admin), "");
    assert_eq!(status.status, 200);
    let users = request(port, "GET", "/users", Some(&admin), "");
    assert_eq!(users.status, 200);
    assert!(users.body.contains("ana"), "{}", users.body);
    assert!(users.body.contains("Accounts"), "{}", users.body);
    // A disabled account stops resolving (the cookie is refused).
    let disable = request(port, "POST", "/users/disable", Some(&admin), "username=ana");
    assert_eq!(disable.status, 200);
    let after = request(port, "GET", "/", Some(&cookie), "");
    assert_eq!(after.status, 401, "a disabled user's cookie is refused");
    daemon.child.kill().ok();
    daemon.child.wait().ok();
}

/// Uploads and downloads: the web chat's Telegram-parity file path, scoped
/// to the caller's own partition.
#[test]
fn web_uploads_files_in_the_users_partition() {
    let root = temp_root("webup");
    let port = free_port();
    let mut daemon = spawn_daemon_extra(
        &root,
        port,
        "[[role]]\nname = \"guest\"\nmode = \"readonly\"\nallow = [\"read\"]\n",
    );
    let admin = login(&daemon);
    let code = mint_invite(&daemon, "guest");
    let redeemed = redeem(port, &code, "ana", "longpassword");
    assert_eq!(redeemed.status, 303, "{}", redeemed.body);
    let guest = redeemed.cookie();

    // The member uploads one file; it lands under their own partition.
    let up = request_h(
        port,
        "POST",
        "/upload",
        Some(&guest),
        "hello from the web",
        &[("X-Ka-Agent", "1"), ("X-Ka-Filename", "note.txt")],
    );
    assert_eq!(up.status, 200, "{}", up.body);
    let name = up
        .body
        .split("\"name\":\"")
        .nth(1)
        .and_then(|r| r.split('"').next())
        .expect("upload name")
        .to_string();
    assert!(name.contains("note.txt"), "{name}");
    let user_attachments = daemon.data.join("users/ana/workspace/attachments");
    assert!(
        user_attachments.join(&name).is_file(),
        "stored under the user's partition: {}",
        user_attachments.display()
    );
    assert!(
        !daemon
            .data
            .join("roles/guest/workspace/attachments")
            .join(&name)
            .exists(),
        "never the role tree"
    );

    // The guest can download its own file, but no traversal, and never a
    // file the operator uploaded.
    let file = request(port, "GET", &format!("/file/{name}"), Some(&guest), "");
    assert_eq!(file.status, 200);
    assert_eq!(file.body, "hello from the web");
    let trav = request(port, "GET", "/file/..%2Fconfig.toml", Some(&guest), "");
    assert_eq!(trav.status, 400, "{}", trav.body);
    let admin_up = request_h(
        port,
        "POST",
        "/upload",
        Some(&admin),
        "operator secret",
        &[("X-Ka-Agent", "1"), ("X-Ka-Filename", "op.txt")],
    );
    assert_eq!(admin_up.status, 200);
    let admin_name = admin_up
        .body
        .split("\"name\":\"")
        .nth(1)
        .and_then(|r| r.split('"').next())
        .unwrap()
        .to_string();
    let denied = request(
        port,
        "GET",
        &format!("/file/{admin_name}"),
        Some(&guest),
        "",
    );
    assert_eq!(
        denied.status, 404,
        "a role never reads the operator's files"
    );

    // Profile lifecycle is refused under a pinned data root (the e2e's
    // shape): the page says so instead of spawning the CLI.
    for (path, body) in [
        ("/profiles/create", "name=other"),
        ("/profiles/remove", "name=default&confirm=default"),
    ] {
        let resp = request(port, "POST", path, Some(&admin), body);
        assert_eq!(resp.status, 403, "{path}: {}", resp.body);
        assert!(resp.body.contains("pinned"), "{}", resp.body);
    }

    // The uploaded @ref is a normal reference for the chat.
    let chat = say(port, &guest, &format!("what is in @attachments/{name}?"));
    assert_eq!(chat.status, 200, "{}", chat.body);
    daemon.child.kill().ok();
    daemon.child.wait().ok();
}

/// The admin surface added for TUI/CLI parity: models/mode/effort/persona,
/// config, queue, grants, keys, tasks (create + cron actions), per-role
/// skills, memory remember/undo — every page renders and every action
/// answers.
#[test]
fn admin_pages_cover_the_cli_surface() {
    let root = temp_root("adminpages");
    let port = free_port();
    let mut daemon = spawn_daemon_extra(
        &root,
        port,
        "[[role]]\nname = \"guest\"\nmode = \"readonly\"\nallow = [\"read\"]\n",
    );
    // A skill in the profile library (enable/disable targets).
    let skill = daemon.data.join("skills/demo/SKILL.md");
    std::fs::create_dir_all(skill.parent().unwrap()).unwrap();
    std::fs::write(
        &skill,
        "---\nname: demo\ndescription: demo skill\n---\nbody\n",
    )
    .unwrap();
    let admin = login(&daemon);

    for (path, marker) in [
        ("/models", "Provider catalog"),
        ("/config", "Every key"),
        ("/users", "Accounts"),
        ("/groups", "Membership"),
        ("/kb", "knowledge bases"),
        ("/agents", "Shared agents"),
        ("/queue", "queue is empty"),
        ("/grants", "scope grants"),
        ("/keys", "provider keys"),
        ("/tasks", "new cron"),
        ("/skills", "demo"),
        ("/extensions", "Live tools"),
        ("/doctor", "data root"),
        ("/logs", "daemon log tail"),
    ] {
        let page = request(port, "GET", path, Some(&admin), "");
        assert_eq!(page.status, 200, "{path}");
        assert!(
            page.body.contains(marker),
            "{path} misses {marker:?}: {}",
            page.body
        );
    }
    // A member account still cannot see any of it.
    let guest = {
        let code = mint_invite(&daemon, "guest");
        let redeemed = redeem(port, &code, "guest", "longpassword");
        assert_eq!(redeemed.status, 303, "{}", redeemed.body);
        redeemed.cookie()
    };
    let denied = request(port, "GET", "/models", Some(&guest), "");
    assert_eq!(denied.status, 403);

    // Mode/effort/model switches answer with the applied value.
    let mode = request(port, "POST", "/models/mode", Some(&admin), "mode=readonly");
    assert_eq!(mode.status, 200);
    assert!(mode.body.contains("mode → readonly"), "{}", mode.body);
    let effort = request(port, "POST", "/models/effort", Some(&admin), "level=low");
    assert_eq!(effort.status, 200);
    assert!(effort.body.contains("effort"), "{}", effort.body);

    // Grants add/remove round-trip.
    let add = request(
        port,
        "POST",
        "/grants/add",
        Some(&admin),
        "scope=http%3Aget%3Aexample.com",
    );
    assert_eq!(add.status, 303);
    let grants = request(port, "GET", "/grants", Some(&admin), "");
    assert!(grants.body.contains("http:get:example.com"));
    let rm = request(
        port,
        "POST",
        "/grants/rm",
        Some(&admin),
        "scope=http%3Aget%3Aexample.com",
    );
    assert_eq!(rm.status, 303);

    // Reminder creation through the shared router, then the list shows it.
    let add = request(
        port,
        "POST",
        "/tasks/add",
        Some(&admin),
        "kind=reminder&args=in%202h%20web%20test%20reminder",
    );
    assert_eq!(add.status, 200, "{}", add.body);
    let tasks = request(port, "GET", "/tasks", Some(&admin), "");
    assert!(tasks.body.contains("web test reminder"), "{}", tasks.body);

    // Memory: remember now, then the fact is listed.
    let remember = request(
        port,
        "POST",
        "/memory/remember",
        Some(&admin),
        "text=the%20web%20remembers",
    );
    assert_eq!(remember.status, 200, "{}", remember.body);
    let memory = request(port, "GET", "/memory", Some(&admin), "");
    assert!(memory.body.contains("the web remembers"), "{}", memory.body);

    // Per-role skills: enable demo for guest only.
    let toggle = request(
        port,
        "POST",
        "/skills/toggle",
        Some(&admin),
        "name=demo&role=guest&enable=1",
    );
    assert_eq!(toggle.status, 200, "{}", toggle.body);
    assert!(
        daemon
            .data
            .join("roles/guest/engine-home/.config/ka/skills/demo/SKILL.md")
            .is_file(),
        "skill provisioned into the role's engine home"
    );

    // Provider keys and secrets can be set from the panel; values never echo.
    let key = request(
        port,
        "POST",
        "/keys/provider",
        Some(&admin),
        "name=DEMO_KEY&value=sk-test-value",
    );
    assert_eq!(key.status, 200, "{}", key.body);
    assert!(
        !key.body.contains("sk-test-value"),
        "the value is never rendered"
    );
    let env = std::fs::read_to_string(daemon.data.join("engine-home/.config/ka/.env"))
        .unwrap_or_default();
    assert!(env.contains("DEMO_KEY=sk-test-value"), "{env}");
    let secret = request(
        port,
        "POST",
        "/keys/secret",
        Some(&admin),
        "name=demo.token&value=abc123",
    );
    assert_eq!(secret.status, 200, "{}", secret.body);
    assert!(!secret.body.contains("abc123"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let path = daemon.data.join("secrets/demo.token");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "secret file is 0600");
    }

    // Roles: create, edit page, delete (config `[[role]]`).
    let role = request(
        port,
        "POST",
        "/roles/save",
        Some(&admin),
        "original=&name=editor&mode=ask&allow=read%2Cgrep&disable=&workspace=&budget=&commands=status%2Chelp",
    );
    assert_eq!(role.status, 200, "{}", role.body);
    let profiles = request(port, "GET", "/profiles", Some(&admin), "");
    assert!(profiles.body.contains("editor"), "{}", profiles.body);
    let edit = request(port, "GET", "/roles/edit/editor", Some(&admin), "");
    assert_eq!(edit.status, 200);
    assert!(edit.body.contains("editor"), "{}", edit.body);
    let deleted = request(
        port,
        "POST",
        "/roles/delete",
        Some(&admin),
        "name=editor&force=1",
    );
    assert_eq!(deleted.status, 200, "{}", deleted.body);
    let profiles = request(port, "GET", "/profiles", Some(&admin), "");
    assert!(!profiles.body.contains(">editor<"), "role removed");

    // Profile-wide tool baseline.
    let tools = request(
        port,
        "POST",
        "/tools/disable",
        Some(&admin),
        "specs=tool%3Abash",
    );
    assert_eq!(tools.status, 200, "{}", tools.body);
    let cfg_text = std::fs::read_to_string(root.join("ka-agent.toml")).unwrap();
    assert!(cfg_text.contains("tool:bash"), "{cfg_text}");
    let tools = request(port, "POST", "/tools/disable", Some(&admin), "specs=");
    assert_eq!(tools.status, 200);

    // Identity link/unlink from the panel.
    let linked = request(
        port,
        "POST",
        "/identities/link",
        Some(&admin),
        "channel=matrix&address=%40web%3Aexample.org&role=guest",
    );
    assert_eq!(linked.status, 200, "{}", linked.body);
    let profiles = request(port, "GET", "/profiles", Some(&admin), "");
    assert!(
        profiles.body.contains("@web:example.org"),
        "{}",
        profiles.body
    );
    let unlinked = request(
        port,
        "POST",
        "/identities/unlink",
        Some(&admin),
        "channel=matrix&address=%40web%3Aexample.org",
    );
    assert_eq!(unlinked.status, 200, "{}", unlinked.body);

    // MCP add/remove through the config.
    let mcp = request(
        port,
        "POST",
        "/mcp/add",
        Some(&admin),
        "name=demo&kind=http&url=http%3A%2F%2F127.0.0.1%3A9%2Fmcp&command=&env=",
    );
    assert_eq!(mcp.status, 200, "{}", mcp.body);
    let ext = request(port, "GET", "/extensions", Some(&admin), "");
    assert!(ext.body.contains("demo"), "{}", ext.body);
    let mcp_rm = request(port, "POST", "/mcp/rm", Some(&admin), "name=demo");
    assert_eq!(mcp_rm.status, 200, "{}", mcp_rm.body);

    // Theme toggle ships on every page.
    let chat = request(port, "GET", "/", Some(&admin), "");
    assert!(chat.body.contains("theme-toggle"), "{}", chat.body);
    assert!(chat.body.contains("/static/ui.js"), "{}", chat.body);
    let ui = request(port, "GET", "/static/ui.js", None, "");
    assert_eq!(ui.status, 200);
    assert!(ui.body.contains("ka-theme"), "{}", ui.body);

    // Doctor --fix runs (exit code may be non-zero with no model; the page
    // still answers with the child's report).
    let fix = request(port, "POST", "/doctor/fix", Some(&admin), "");
    assert_eq!(fix.status, 200, "{}", fix.body);

    // Secret removal.
    let rm = request(
        port,
        "POST",
        "/keys/secret/rm",
        Some(&admin),
        "name=demo.token",
    );
    assert_eq!(rm.status, 200, "{}", rm.body);
    assert!(!daemon.data.join("secrets/demo.token").exists());

    // The full doctor runs the binary's own checks beside the in-process ones.
    let doctor_page = request(port, "GET", "/doctor", Some(&admin), "");
    assert!(
        doctor_page.body.contains("full doctor"),
        "{}",
        doctor_page.body
    );

    // Backup now writes a restorable snapshot under <data>/backups.
    let backup = request(port, "POST", "/backup", Some(&admin), "");
    assert_eq!(backup.status, 200, "{}", backup.body);
    assert!(
        backup.body.contains("backups") || backup.body.contains("backup"),
        "{}",
        backup.body
    );
    let backups = std::fs::read_dir(daemon.data.join("backups"))
        .map(|d| d.flatten().count())
        .unwrap_or(0);
    assert!(backups >= 1, "a backup directory exists");

    // Accounts: a group round-trips through the panel, and the invite form
    // mints a code that is shown once.
    let group = request(
        port,
        "POST",
        "/groups/save",
        Some(&admin),
        "name=dev&models_allow=anthropic%2F*&models_default=anthropic%2Fclaude&members=",
    );
    assert_eq!(group.status, 200, "{}", group.body);
    let groups = request(port, "GET", "/groups", Some(&admin), "");
    assert!(groups.body.contains("dev"), "{}", groups.body);
    let minted = request(
        port,
        "POST",
        "/users/invite",
        Some(&admin),
        "role=member&groups=dev",
    );
    assert_eq!(minted.status, 200, "{}", minted.body);
    assert!(
        minted.body.contains("valid 24 h") || minted.body.contains("Invite code"),
        "{}",
        minted.body
    );

    // Persona edit recompiles IDENTITY.md.
    let persona = request(
        port,
        "POST",
        "/persona",
        Some(&admin),
        "text=%23%20Test%20Bot%0Acalm%20and%20clear",
    );
    assert_eq!(persona.status, 200, "{}", persona.body);
    let models = request(port, "GET", "/models", Some(&admin), "");
    assert!(models.body.contains("Test Bot"), "{}", models.body);
    daemon.child.kill().ok();
    daemon.child.wait().ok();
}

// ---------------------------------------------------------------------------
// Minimal HTTP/1.1 client (raw sockets: exact status line + headers)
// ---------------------------------------------------------------------------

struct Http {
    status: u16,
    headers: Vec<String>,
    body: String,
}

impl Http {
    fn header(&self, name: &str) -> Option<&str> {
        let prefix = format!("{}: ", name.to_ascii_lowercase());
        self.headers
            .iter()
            .find(|h| h.to_ascii_lowercase().starts_with(&prefix))
            .map(|h| h[prefix.len()..].trim())
    }

    fn cookie(&self) -> String {
        let set = self.header("set-cookie").expect("Set-Cookie header");
        set.split(';').next().unwrap().trim().to_string()
    }
}

fn request(port: u16, method: &str, path: &str, cookie: Option<&str>, body: &str) -> Http {
    // The panel's own JS submits every form with this header; the raw
    // `request_h` is what proves a POST without it is refused.
    if method == "POST" {
        request_h(port, method, path, cookie, body, &[("X-Ka-Agent", "1")])
    } else {
        request_h(port, method, path, cookie, body, &[])
    }
}

fn request_h(
    port: u16,
    method: &str,
    path: &str,
    cookie: Option<&str>,
    body: &str,
    extra: &[(&str, &str)],
) -> Http {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n");
    if let Some(c) = cookie {
        req.push_str(&format!("Cookie: {c}\r\n"));
    }
    for (name, value) in extra {
        req.push_str(&format!("{name}: {value}\r\n"));
    }
    if !body.is_empty() {
        req.push_str("Content-Type: application/x-www-form-urlencoded\r\n");
        req.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    req.push_str("\r\n");
    req.push_str(body);
    stream.write_all(req.as_bytes()).unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).unwrap();
    let split = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("response head terminator");
    let head = String::from_utf8_lossy(&buf[..split]).into_owned();
    let mut lines = head.lines();
    let status_line = lines.next().expect("status line");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse()
        .expect("numeric status");
    Http {
        status,
        headers: lines.map(str::to_string).collect(),
        body: String::from_utf8_lossy(&buf[split + 4..]).into_owned(),
    }
}

fn wait_web(port: u16, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("web UI did not start on port {port} within {timeout:?}");
}

/// Insert a session row so turns/approvals can reference it (FK).
fn seed_session(store: &ka_agent_store::Store, id: &str, workspace: &std::path::Path) {
    store
        .insert_session(&ka_agent_core::Session {
            id: ka_agent_core::SessionId(id.to_string()),
            workspace: workspace.to_path_buf(),
            strand_id: None,
            strand_path: None,
            status: ka_agent_core::SessionStatus::Idle,
            username: ka_agent_core::OPERATOR_USER.to_string(),
            role: ka_agent_core::ADMIN_ROLE.to_string(),
            private: false,
            archived: false,
            created_ms: ka_agent_core::now_ms(),
            updated_ms: ka_agent_core::now_ms(),
        })
        .unwrap();
}

/// Log in and return the session cookie value.
fn login(daemon: &Daemon) -> String {
    let url = daemon.web_token();
    let path = url.split("127.0.0.1").nth(1).expect("URL host");
    let path = path.trim_start_matches(|c: char| c.is_ascii_digit() || c == ':');
    let resp = request(daemon.port, "GET", path, None, "");
    assert_eq!(resp.status, 303, "login should redirect: {url}");
    assert_eq!(resp.header("location"), Some("/"));
    let set = resp.header("set-cookie").expect("Set-Cookie on login");
    assert!(set.contains("HttpOnly"), "cookie not HttpOnly: {set}");
    assert!(set.contains("SameSite=Strict"), "cookie not Strict: {set}");
    resp.cookie()
}

/// The listening socket for `port` in `/proc/net/tcp`, as (address, port).
/// Linux-specific: proves the bind address, which a connect test cannot.
#[cfg(target_os = "linux")]
fn listening_addr(port: u16) -> Option<String> {
    let table = std::fs::read_to_string("/proc/net/tcp").ok()?;
    for line in table.lines().skip(1) {
        let mut cols = line.split_whitespace();
        let _sl = cols.next()?;
        let local = cols.next()?;
        let (addr, p) = local.split_once(':')?;
        let state = cols.nth(1)?;
        if state == "0A" && u16::from_str_radix(p, 16) == Ok(port) {
            return Some(addr.to_string());
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn auth_flow_gates_every_page_and_token_is_single_use() {
    let root = temp_root("auth");
    let port = free_port();
    let daemon = spawn_daemon(&root, port);
    wait_web(port, Duration::from_secs(30));

    // Exit criterion: the listener is loopback-only (127.0.0.1) — /proc/net/tcp
    // reports addresses little-endian in hex. (Linux-only probe.)
    #[cfg(target_os = "linux")]
    match listening_addr(port) {
        Some(addr) => assert_eq!(
            addr.to_ascii_uppercase(),
            "0100007F",
            "web UI must bind 127.0.0.1 only, found {addr}"
        ),
        None => panic!("no LISTEN socket for port {port} in /proc/net/tcp"),
    }

    // Unauthenticated: every page refuses.
    for path in [
        "/",
        "/history",
        "/memory",
        "/approvals",
        "/audit",
        "/intents",
    ] {
        let resp = request(port, "GET", path, None, "");
        assert_eq!(
            resp.status, 401,
            "unauthenticated {path} was {}",
            resp.status
        );
    }

    let cookie = login(&daemon);

    // The token is single-use: replaying the URL must not mint a new session.
    let url = daemon.web_token();
    let path = url.split("127.0.0.1").nth(1).unwrap();
    let path = path.trim_start_matches(|c: char| c.is_ascii_digit() || c == ':');
    let replay = request(port, "GET", path, None, "");
    assert_eq!(replay.status, 303, "fresh token should log in");
    let replay = request(port, "GET", path, None, "");
    assert_eq!(
        replay.status, 401,
        "consumed token must not authenticate again"
    );

    // A session reaches every page. The chat page loads our one JS file
    // under a strict CSP.
    let chat = request(port, "GET", "/", Some(&cookie), "");
    assert_eq!(chat.status, 200);
    assert!(
        chat.body.contains("script src=\"/static/chat.js\""),
        "chat page body: {}",
        chat.body
    );
    assert!(
        chat.body.contains("id='private'"),
        "the composer carries the private-conversation toggle: {}",
        chat.body
    );
    let csp = chat
        .header("content-security-policy")
        .expect("CSP on HTML responses");
    assert_eq!(csp, EXPECTED_CSP, "CSP on the chat page");
    let js = request(port, "GET", "/static/chat.js", Some(&cookie), "");
    assert_eq!(js.status, 200);
    assert!(js.body.contains("EventSource"), "chat.js served");

    // The status page (the old dashboard) renders the operator report.
    let dashboard = request(port, "GET", "/status", Some(&cookie), "");
    assert_eq!(dashboard.status, 200);
    // The redesign renders the report as stat cards (today's spend, the
    // worker state) instead of one <pre>.
    assert!(
        dashboard.body.contains("today") && dashboard.body.contains("$"),
        "status shows spend: {}",
        dashboard.body
    );
    assert!(
        dashboard.body.contains("stopped") || dashboard.body.contains("running"),
        "status shows worker: {}",
        dashboard.body
    );

    for (path, needle) in [
        ("/memory", "Memory"),
        ("/history", "History"),
        ("/approvals", "Approvals"),
        ("/audit", "Audit"),
        ("/intents", "Intents"),
        ("/tasks", "Tasks"),
        ("/contacts", "Contacts"),
        ("/skills", "Skills"),
        ("/history?q=anything", "History"),
    ] {
        let resp = request(port, "GET", path, Some(&cookie), "");
        assert_eq!(resp.status, 200, "{path} was {}", resp.status);
        assert!(resp.body.contains(needle), "{path} missing {needle:?}");
    }

    // Mutations are POST-only: no GET route may perform one.
    let get_decide = request(
        port,
        "GET",
        "/approvals/decide?id=x&decision=y",
        Some(&cookie),
        "",
    );
    assert_eq!(
        get_decide.status, 404,
        "GET /approvals/decide must not exist"
    );
    let get_edit = request(port, "GET", "/memory/edit", Some(&cookie), "");
    assert_eq!(get_edit.status, 404, "GET /memory/edit must not exist");

    // The memory editor accepts a proposal and redirects (POST mutation).
    let edited = request(
        port,
        "POST",
        "/memory/edit",
        Some(&cookie),
        "text=A+durable+fact",
    );
    assert_eq!(
        edited.status, 303,
        "memory edit should redirect, got {}",
        edited.status
    );
    assert_eq!(edited.header("location"), Some("/memory"));
    let page = request(port, "GET", "/memory", Some(&cookie), "");
    assert!(
        page.body.contains("A durable fact"),
        "accepted entry must render on /memory"
    );

    // An empty proposal is rejected without touching the store.
    let empty = request(port, "POST", "/memory/edit", Some(&cookie), "text=");
    assert_eq!(empty.status, 200, "empty edit renders a page");

    // Unknown paths 404 rather than fall through to a page.
    assert_eq!(
        request(port, "GET", "/../etc/passwd", Some(&cookie), "").status,
        404
    );

    // The operations route is CSRF-guarded: no header, no service.
    let no_header = request_h(
        port,
        "POST",
        "/op",
        Some(&cookie),
        r#"{"op":"say","text":"hi"}"#,
        &[],
    );
    assert_eq!(no_header.status, 403, "missing X-Ka-Agent must be refused");
    assert!(no_header.body.contains("X-Ka-Agent"));

    // A command answers as JSON.
    let cmd = say(port, &cookie, "/status");
    assert_eq!(cmd.status, 200);
    assert!(
        cmd.header("content-type")
            .is_some_and(|ct| ct.starts_with("application/json")),
        "say replies JSON"
    );
    // (The reply body carries the rendered status; the queue line proves it.)
    assert!(cmd.body.contains("queue"), "status JSON: {}", cmd.body);

    // The private toggle's command path: `/new private` answers with the
    // incognito notice, `/status` reports it, and `/new` returns to a
    // normal conversation before the turn tests below.
    let priv_new = say(port, &cookie, "/new private");
    assert_eq!(priv_new.status, 200);
    assert!(
        priv_new.body.contains("private session"),
        "private reply: {}",
        priv_new.body
    );
    let priv_status = say(port, &cookie, "/status");
    assert!(
        priv_status.body.contains("private"),
        "status reports the private conversation: {}",
        priv_status.body
    );
    let back = say(port, &cookie, "/new");
    assert!(
        back.body.contains("new session"),
        "back to normal: {}",
        back.body
    );

    // Non-ASCII input arrives intact.
    let accented = say(port, &cookie, "\u{e9}");
    assert_eq!(accented.status, 200, "accented send: {}", accented.body);

    // Live stream: an open /events socket sees the new message's inbound
    // echo and its turn's start/finish. Wait for idle first — a message
    // that arrives while a turn runs is folded into it ("added while
    // working") and emits no events of its own. The delta is not asserted
    // here: the scripted speaker drains all steps on the first request, so
    // the second turn's answer is empty; streaming text over SSE is the
    // same broadcast the console path exercises.
    wait_until_idle(port, &cookie);
    let (events, ready) = open_events(port, &cookie);
    let sent = say(port, &cookie, "hello stream");
    assert_eq!(sent.status, 200);
    let stream = read_events_until(
        events,
        ready,
        &[
            "\"ev\":\"inbound\"",
            "\"ev\":\"turn_started\"",
            "\"ev\":\"turn_finished\"",
        ],
        Duration::from_secs(120),
    );
    assert!(stream.contains("\"ev\":\"inbound\""), "stream: {stream}");
    assert!(
        stream.contains("\"ev\":\"turn_started\""),
        "stream: {stream}"
    );
    assert!(
        stream.contains("\"ev\":\"turn_finished\""),
        "stream: {stream}"
    );
}

/// Poll `/status` until the session reports idle (bounded), so the next
/// message starts its own turn instead of folding into a running one.
fn wait_until_idle(port: u16, cookie: &str) {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let page = request(port, "GET", "/status", Some(cookie), "");
        if page.body.contains("● idle") {
            return;
        }
        assert!(Instant::now() < deadline, "session never went idle");
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Open a raw SSE connection and wait for the response head: the server
/// subscribes before it flushes the head, so once the head is read no event
/// can be missed by a later POST (read timeout 60 s).
fn open_events(port: u16, cookie: &str) -> (std::net::TcpStream, String) {
    open_events_with(port, cookie, "")
}

/// [`open_events`] with one more request header. A browser's `EventSource`
/// reconnects on its own with `Last-Event-ID`, so `resume` is where a test
/// puts it.
fn open_events_with(port: u16, cookie: &str, resume: &str) -> (std::net::TcpStream, String) {
    use std::io::Read as _;
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(60)))
        .unwrap();
    let req = format!(
        "GET /events HTTP/1.1\r\nHost: 127.0.0.1\r\nCookie: {cookie}\r\n{resume}Connection: close\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).unwrap();
    let mut buf = Vec::new();
    let mut tmp = [0u8; 1024];
    while !String::from_utf8_lossy(&buf).contains("\r\n\r\n") {
        match stream.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
            Err(_) => break,
        }
    }
    (stream, String::from_utf8_lossy(&buf).into_owned())
}

/// Open `/v1/events` with an app token, optionally resuming from `seq`.
fn open_token_events(port: u16, token: &str, since: Option<u64>) -> (std::net::TcpStream, String) {
    use std::io::Read as _;
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(60)))
        .unwrap();
    let resume = since
        .map(|s| format!("Last-Event-ID: {s}\r\n"))
        .unwrap_or_default();
    let req = format!(
        "GET /v1/events HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\n\
         {resume}Connection: close\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).unwrap();
    let mut buf = Vec::new();
    let mut tmp = [0u8; 1024];
    while !String::from_utf8_lossy(&buf).contains("\r\n\r\n") {
        match stream.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
            Err(_) => break,
        }
    }
    (stream, String::from_utf8_lossy(&buf).into_owned())
}

/// Read the SSE stream until every marker is seen (or `timeout` passes);
/// returns everything received.
fn read_events_until(
    stream: std::net::TcpStream,
    seen: String,
    markers: &[&str],
    timeout: Duration,
) -> String {
    read_stream_until(stream, seen, markers, timeout).1
}

/// [`read_events_until`] that hands the stream back, for a test that must
/// watch what arrives after the markers.
fn read_stream_until(
    mut stream: std::net::TcpStream,
    seen: String,
    markers: &[&str],
    timeout: Duration,
) -> (std::net::TcpStream, String) {
    use std::io::Read as _;
    let deadline = Instant::now() + timeout;
    let mut buf: Vec<u8> = seen.into_bytes();
    let mut tmp = [0u8; 4096];
    loop {
        let text = String::from_utf8_lossy(&buf).into_owned();
        if markers.iter().all(|m| text.contains(m)) || Instant::now() >= deadline {
            return (stream, text);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        stream
            .set_read_timeout(Some(remaining.min(Duration::from_millis(500))))
            .ok();
        match stream.read(&mut tmp) {
            Ok(0) => return (stream, text),
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
            Err(_) if Instant::now() < deadline => continue,
            Err(_) => return (stream, text),
        }
    }
}

#[test]
fn memory_editor_stages_diffs_and_applies_decisions() {
    let root = temp_root("editor");
    let port = free_port();
    let daemon = spawn_daemon(&root, port);
    wait_web(port, Duration::from_secs(30));
    let cookie = login(&daemon);

    // A proposal is staged for review, not written.
    let staged = request(
        port,
        "POST",
        "/memory/edit",
        Some(&cookie),
        "text=Facts+stay+<i>escaped</i>",
    );
    assert_eq!(staged.status, 303, "proposal should redirect");
    let page = request(port, "GET", "/memory", Some(&cookie), "");
    assert_eq!(page.status, 200);
    assert!(
        page.body.contains("proposes:"),
        "the review inbox must list the proposal"
    );
    // The diff preview carries the added line, escaped.
    assert!(
        page.body
            .contains("+ - Facts stay &lt;i&gt;escaped&lt;/i&gt;"),
        "diff must show the escaped addition"
    );
    assert!(
        !page.body.contains("<i>escaped</i>"),
        "raw markup leaked into the diff"
    );
    let id = page
        .body
        .split("name=id value=\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .expect("candidate id in the form")
        .to_string();

    // Accept: the entry lands and the queue empties.
    let accepted = request(
        port,
        "POST",
        "/memory/candidate",
        Some(&cookie),
        &format!("id={id}&decision=y"),
    );
    assert_eq!(accepted.status, 303, "accept should redirect");
    let after = request(port, "GET", "/memory", Some(&cookie), "");
    assert!(
        after.body.contains("none awaiting review"),
        "review queue must drain: {}",
        after.body
    );
    assert!(
        after.body.contains("&lt;i&gt;escaped&lt;/i&gt;"),
        "accepted entry must render"
    );
    let facts = std::fs::read_to_string(daemon.data.join("memory/facts.md")).unwrap_or_default();
    assert!(
        facts.contains("Facts stay <i>escaped</i>"),
        "facts.md must carry the entry: {facts}"
    );

    // Reject: staged and dropped without touching the file.
    request(
        port,
        "POST",
        "/memory/edit",
        Some(&cookie),
        "text=Rejected+proposal",
    );
    let page = request(port, "GET", "/memory", Some(&cookie), "");
    let id = page
        .body
        .split("name=id value=\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .expect("second candidate id")
        .to_string();
    let rejected = request(
        port,
        "POST",
        "/memory/candidate",
        Some(&cookie),
        &format!("id={id}&decision=n"),
    );
    assert_eq!(rejected.status, 303, "reject should redirect");
    // An unknown id is reported escaped — it is operator input, and the
    // crate's invariant is that every user-derived string is escaped.
    let reflected = request(
        port,
        "POST",
        "/memory/candidate",
        Some(&cookie),
        "id=<img src=x onerror=alert(1)>&decision=n",
    );
    assert_eq!(reflected.status, 200, "unknown id renders a page");
    assert!(
        reflected.body.contains("&lt;img"),
        "reflected id must be escaped: {}",
        reflected.body
    );
    assert!(
        !reflected.body.contains("<img "),
        "raw markup leaked through the unknown-id path"
    );
    let facts = std::fs::read_to_string(daemon.data.join("memory/facts.md")).unwrap_or_default();
    assert!(
        !facts.contains("Rejected proposal"),
        "a rejected candidate must not touch facts.md: {facts}"
    );
}

#[test]
fn malformed_requests_do_not_kill_the_server() {
    let root = temp_root("malformed");
    let port = free_port();
    // Held for the lifetime of the test: dropping it kills the server.
    let _daemon_holder = spawn_daemon(&root, port);
    wait_web(port, Duration::from_secs(30));

    // A header flood plus a cookie flood, built once and borrowed below.
    let mut flood = b"GET / HTTP/1.1\r\n".to_vec();
    for _ in 0..2000 {
        flood.extend_from_slice(b"X-Pad: 0\r\n");
    }
    flood.extend_from_slice(b"Cookie: ");
    for _ in 0..500 {
        flood.extend_from_slice(b"a=1; ");
    }
    flood.extend_from_slice(b"ka_session=x\r\nConnection: close\r\n\r\n");

    let cases: Vec<&[u8]> = vec![
        // Not HTTP at all.
        b"\x00\x01garbage\x00\xff\xfe",
        // Request line with NULs and no terminator shape.
        b"GET /\x00 HTTP/1.1\r\n\r\n",
        // Headers only, no request line.
        b"Host: x\r\n\r\n",
        // Absolute-form target (must not match a route → 404, no bypass).
        b"GET http://127.0.0.1/ HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
        // Path normalization attempts.
        b"GET /history/../ HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
        b"GET //memory HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
        // Header flood (many small headers) and a cookie flood.
        &flood,
        // POST without Content-Length (empty body) and with a lying one.
        b"POST /memory/edit HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
        b"POST /memory/edit HTTP/1.1\r\nHost: x\r\nContent-Length: 5\r\nConnection: close\r\n\r\nab",
        // Chunked encoding is not supported: no Content-Length → empty body.
        b"POST /memory/edit HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\nhello\r\n0\r\n\r\n",
        // usize::MAX in Content-Length: must be refused before any
        // arithmetic (overflow → panic), not just as "too large".
        b"POST /x HTTP/1.1\r\nHost: x\r\nContent-Length: 18446744073709551615\r\nConnection: close\r\n\r\n",
        // Two declarations of Content-Length (request smuggling shape).
        b"POST /memory/edit HTTP/1.1\r\nHost: x\r\nContent-Length: 5\r\nContent-Length: 0\r\nConnection: close\r\n\r\nhello",
    ];
    for (i, raw) in cases.iter().enumerate() {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream.write_all(raw).unwrap();
        // Done writing: EOF lets the parser settle a short body immediately
        // instead of holding the connection to its deadline.
        use std::net::Shutdown;
        let _ = stream.shutdown(Shutdown::Write);
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).unwrap();
        // Whatever comes back (a response or a closed connection), the server
        // must survive: check liveness after each case.
        let alive = request(port, "GET", "/healthz", None, "");
        assert_eq!(alive.status, 200, "server died after case {i}");
        if !buf.is_empty() {
            let head = String::from_utf8_lossy(&buf[..buf.len().min(40)]).into_owned();
            assert!(
                head.starts_with("HTTP/1.1 "),
                "case {i}: unexpected bytes {head:?}"
            );
        }
    }
}

#[test]
fn oversized_body_is_refused_without_buffering() {
    let root = temp_root("oversize");
    let port = free_port();
    // Held for the lifetime of the test: dropping it kills the server.
    let _daemon = spawn_daemon(&root, port);
    wait_web(port, Duration::from_secs(30));

    // A declared Content-Length beyond the cap must not be buffered: the
    // server drops the connection instead of reading gigabytes.
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .write_all(
            b"POST /memory/edit HTTP/1.1\r\nHost: 127.0.0.1\r\n\
              Content-Length: 400000000\r\nConnection: close\r\n\r\n",
        )
        .unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).unwrap();
    assert!(
        buf.is_empty(),
        "server should close without a response, got {} bytes",
        buf.len()
    );
}

#[test]
fn user_derived_text_is_html_escaped() {
    let root = temp_root("xss");
    let port = free_port();
    let daemon = spawn_daemon(&root, port);
    wait_web(port, Duration::from_secs(30));
    let cookie = login(&daemon);

    // Seed a turn whose inbound text carries script tags, straight into the
    // store the daemon is reading (WAL: one writer, concurrent readers).
    let store = ka_agent_store::Store::open(&daemon.data.join("state.db")).unwrap();
    seed_session(&store, "web-xss", &root.join("ws"));
    let session = ka_agent_core::SessionId("web-xss".to_string());
    let turn = ka_agent_core::Turn {
        id: ka_agent_core::TurnId("t-xss".to_string()),
        session: session.clone(),
        inbound_text: "hello <script>alert('pwned')</script>".to_string(),
        status: ka_agent_core::TurnStatus::Done,
        stop: Some("done".to_string()),
        error_class: None,
        error_message: None,
        cost_usd: 0.0,
        tokens: 0,
        model: None,
        created_ms: ka_agent_core::now_ms(),
        updated_ms: ka_agent_core::now_ms(),
    };
    store.insert_turn(&turn).unwrap();
    let chunk = ka_agent_core::OutboxChunk {
        turn: turn.id.clone(),
        chunk_index: 0,
        text: "<img src=x onerror=alert(1)>".to_string(),
        status: ka_agent_core::OutboxStatus::Sent,
        channel_message_id: None,
        created_ms: ka_agent_core::now_ms(),
    };
    store.push_chunk(&chunk).unwrap();

    let resp = request(port, "GET", "/history/show/t-xss", Some(&cookie), "");
    assert_eq!(resp.status, 200, "turn view status");
    assert!(
        resp.body.contains("&lt;script&gt;"),
        "script tag must be escaped: {}",
        resp.body
    );
    assert!(
        !resp.body.contains("<script>alert"),
        "raw script tag leaked into the page"
    );
    assert!(resp.body.contains("&lt;img"), "img tag must be escaped");
    assert!(
        !resp.body.contains("onerror=alert(1)>"),
        "raw event handler leaked into the page"
    );

    // Unknown turn → 404, not a page.
    assert_eq!(
        request(port, "GET", "/history/show/nope", Some(&cookie), "").status,
        404
    );
}

#[test]
fn approvals_card_renders_escaped_and_only_live_asks_decide() {
    let root = temp_root("approvals");
    let port = free_port();
    let daemon = spawn_daemon(&root, port);
    wait_web(port, Duration::from_secs(30));
    let cookie = login(&daemon);

    // The approvals inbox lists the live session's asks, so seed into the
    // session the daemon actually runs (adopted = newest row in the store).
    let session_id: String = {
        let db = rusqlite::Connection::open(daemon.data.join("state.db")).unwrap();
        db.query_row(
            "SELECT id FROM sessions ORDER BY created_ms DESC, rowid DESC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap()
    };
    assert!(!session_id.is_empty(), "session id read from the store");

    let store = ka_agent_store::Store::open(&daemon.data.join("state.db")).unwrap();
    let session = ka_agent_core::SessionId(session_id);
    let turn = ka_agent_core::TurnId("t-ask".to_string());
    store
        .insert_turn(&ka_agent_core::Turn {
            id: turn.clone(),
            session: session.clone(),
            inbound_text: "write the file".to_string(),
            status: ka_agent_core::TurnStatus::Running,
            stop: None,
            error_class: None,
            error_message: None,
            cost_usd: 0.0,
            tokens: 0,
            model: None,
            created_ms: ka_agent_core::now_ms(),
            updated_ms: ka_agent_core::now_ms(),
        })
        .unwrap();
    let approval = ka_agent_core::Approval::new(
        session.clone(),
        turn.clone(),
        ka_agent_core::ApprovalKind::KaAsk {
            ask_id: "ask-1".to_string(),
            question: "write <b>bold.txt</b>?".to_string(),
            detail: Some("diff <script>x</script>".to_string()),
            options: vec!["allow".to_string(), "deny".to_string()],
        },
        300,
    );
    let id = approval.id.as_str().to_string();
    store.insert_approval(&approval).unwrap();

    let page = request(port, "GET", "/approvals", Some(&cookie), "");
    assert_eq!(page.status, 200);
    assert!(
        page.body.contains("write &lt;b&gt;bold.txt&lt;/b&gt;?"),
        "question must be escaped: {}",
        page.body
    );
    assert!(
        !page.body.contains("<b>bold.txt</b>"),
        "raw question markup leaked"
    );
    assert!(page.body.contains("diff &lt;script&gt;"), "detail escaped");
    assert!(
        page.body.contains("expires "),
        "card shows expiry (parity with Telegram)"
    );
    assert!(
        page.body.contains("Allow") && page.body.contains("Deny"),
        "buttons"
    );
    assert!(page.body.contains(&id), "card carries the approval id");

    // The engine has no such live ask, so the decision must not be applied —
    // and must not 500 either.
    let decide = request(
        port,
        "POST",
        "/approvals/decide",
        Some(&cookie),
        &format!("id={id}&decision=y"),
    );
    assert_eq!(decide.status, 200, "decide must render, not 500");
    assert!(
        decide.body.contains("decision not applied"),
        "undeliverable decision is reported"
    );
    let row = store
        .pending_approvals(&session)
        .unwrap()
        .into_iter()
        .find(|a| a.id.as_str() == id)
        .expect("seeded ask still pending");
    assert_eq!(
        row.status,
        ka_agent_core::ApprovalStatus::Pending,
        "an undeliverable decision must not settle the ask"
    );
}

/// The chat page is a shell: the server draws no turn. A conversation goes
/// through the operations — `history` is empty on a fresh root, `say`
/// starts a turn that `/events` streams, and `history` lists the turn
/// afterwards — and the page itself carries none of it, under the strict
/// CSP. Drawing the transcript and the live turn is the script's work
/// (`crates/ka-agent-web/tests/chat_client.rs` runs it).
#[test]
fn a_chat_goes_through_the_operations_and_the_page_draws_no_turn() {
    let root = temp_root("chat-ops");
    let port = free_port();
    let ws = root.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let cfg = root.join("ka-agent.toml");
    std::fs::write(
        &cfg,
        format!(
            "workspace = {:?}\nmode = \"guarded\"\nturn_grace_secs = 5\n",
            ws.display().to_string()
        ),
    )
    .unwrap();
    // The scripted answer carries markup a renderer must never read as
    // markup.
    let sc = root.join("md.json");
    std::fs::write(
        &sc,
        r#"{ "steps": [ {"text": "**bold** and `code` and <script>alert(1)</script>"} ], "stop": "done", "cost_usd": 0.0001, "tokens": 3 }"#,
    )
    .unwrap();
    let data = root.join("data");
    let child = Command::new(env!("CARGO_BIN_EXE_ka-agent"))
        .arg("run")
        .arg("--config")
        .arg(&cfg)
        .arg("--web-port")
        .arg(port.to_string())
        .arg("--scenario")
        .arg(&sc)
        .env("KA_AGENT_DATA_DIR", &data)
        .env_remove("KA_MODEL")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut daemon = Daemon { child, data, port };
    wait_web(port, Duration::from_secs(30));
    let cookie = login(&daemon);

    // Nothing has been said: the transcript is empty, and the page has an
    // empty log for the script to fill.
    let fresh = request(port, "POST", "/op", Some(&cookie), r#"{"op":"history"}"#);
    assert_eq!(fresh.status, 200, "{}", fresh.body);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&fresh.body).unwrap()["turns"],
        serde_json::json!([]),
        "{}",
        fresh.body
    );
    let page = request(port, "GET", "/", Some(&cookie), "");
    assert_eq!(page.status, 200);
    assert!(page.body.contains("<style>"), "stylesheet embedded");
    assert!(page.body.contains("class=\"layout\""), "sidebar layout");
    let chat = page
        .body
        .split("<div id='chat'>")
        .nth(1)
        .unwrap_or_default();
    assert!(
        chat.starts_with("<div id='log' data-source='web:")
            && chat.contains("'></div><form id='send'>"),
        "the log is the script's to fill: {chat}"
    );
    assert_eq!(
        page.header("Content-Security-Policy"),
        Some(EXPECTED_CSP),
        "CSP on the chat page"
    );

    // Say something: the turn runs, and the stream carries it.
    let (events, ready) = open_events(port, &cookie);
    let sent = say(port, &cookie, "render please");
    assert_eq!(sent.status, 200, "{}", sent.body);
    let stream = read_events_until(
        events,
        ready,
        &[
            "\"ev\":\"inbound\"",
            "\"ev\":\"final_chunk\"",
            "\"ev\":\"turn_finished\"",
        ],
        Duration::from_secs(120),
    );
    assert!(
        stream.contains("\"ev\":\"final_chunk\""),
        "the turn's text rides the stream: {stream}"
    );

    // The transcript holds the turn exactly as it was said and answered…
    let history = request(port, "POST", "/op", Some(&cookie), r#"{"op":"history"}"#);
    assert_eq!(history.status, 200, "{}", history.body);
    let v: serde_json::Value = serde_json::from_str(&history.body).unwrap();
    let last = v["turns"].as_array().and_then(|t| t.last()).unwrap();
    assert_eq!(last["inbound"], serde_json::json!("render please"), "{v}");
    assert_eq!(
        last["answer"],
        serde_json::json!("**bold** and `code` and <script>alert(1)</script>"),
        "{v}"
    );
    // …and the page still draws none of it: neither as markup nor as text.
    let page = request(port, "GET", "/", Some(&cookie), "");
    for drawn in [
        "render please",
        "<strong>bold</strong>",
        "<script>alert",
        "alert(1)",
    ] {
        assert!(
            !page.body.contains(drawn),
            "{drawn} drawn by the server: {}",
            page.body
        );
    }
    daemon.child.kill().ok();
    daemon.child.wait().ok();
    let _ = std::fs::remove_dir_all(&root);
}

/// I2/I3: the settings form writes valid config and applies it live; the
/// usage page lists seeded days.
#[test]
fn settings_form_and_usage_page() {
    let root = temp_root("settings");
    let port = free_port();
    let mut daemon = spawn_daemon(&root, port);
    wait_web(port, Duration::from_secs(30));
    let cookie = login(&daemon);
    // Seed two days of spend straight into the store.
    {
        let store = ka_agent_store::Store::open(&daemon.data.join("state.db")).unwrap();
        let now = ka_agent_core::now_ms();
        let session = ka_agent_core::Session::new(root.join("ws"));
        store.insert_session(&session).unwrap();
        for (i, cost) in [0.0123_f64, 0.0456].into_iter().enumerate() {
            let mut t = ka_agent_core::Turn::new(session.id.clone(), "q".into());
            t.cost_usd = cost;
            t.created_ms = now - i as i64 * 86_400_000;
            // insert_turn then a raw update of created/cost is store-level;
            // reuse usage accounting via a direct row.
            store.insert_turn(&t).unwrap();
            let conn = rusqlite::Connection::open(daemon.data.join("state.db")).unwrap();
            conn.execute(
                "UPDATE turns SET cost_usd = ?2 WHERE id = ?1",
                rusqlite::params![t.id.as_str(), cost],
            )
            .unwrap();
        }
    }
    // Save a budget through the form.
    let resp = request_h(
        port,
        "POST",
        "/settings",
        Some(&cookie),
        "budgets_daily_usd=3",
        &[("X-Ka-Agent", "1")],
    );
    assert_eq!(resp.status, 200, "{}", resp.body);
    let cfg = std::fs::read_to_string(root.join("ka-agent.toml")).unwrap();
    assert!(cfg.contains("daily_usd = 3"), "{cfg}");
    // The POST answers the rendered status page with the confirmation.
    assert!(
        resp.body.contains("saved: budgets.daily_usd = 3"),
        "flash: {}",
        resp.body
    );
    // An invalid value is refused and nothing is written.
    request_h(
        port,
        "POST",
        "/settings",
        Some(&cookie),
        "mode=nonsense",
        &[("X-Ka-Agent", "1")],
    );
    assert!(
        !std::fs::read_to_string(root.join("ka-agent.toml"))
            .unwrap()
            .contains("nonsense")
    );
    // Registry bounds are enforced server-side, not just by HTML: the
    // registry declares approval_ttl_secs max 86_400, so 999_999 is
    // refused — and the valid key submitted alongside it is not written
    // either. (min is 1 since the registry was widened; the old `=1`
    // refusal case moved with it.)
    let refused = request_h(
        port,
        "POST",
        "/settings",
        Some(&cookie),
        "approval_ttl_secs=999999&budgets_daily_usd=9",
        &[("X-Ka-Agent", "1")],
    );
    assert_eq!(refused.status, 200, "{}", refused.body);
    assert!(
        refused.body.contains("nothing was written"),
        "refusal must say nothing was written: {}",
        refused.body
    );
    assert!(
        refused.body.contains("approval_ttl_secs"),
        "refusal must name the key: {}",
        refused.body
    );
    let cfg = std::fs::read_to_string(root.join("ka-agent.toml")).unwrap();
    assert!(
        !cfg.contains("approval_ttl_secs = 999999"),
        "out-of-range value written: {cfg}"
    );
    assert!(
        cfg.contains("daily_usd = 3") && !cfg.contains("daily_usd = 9"),
        "a refused form must not write its other fields: {cfg}"
    );
    // Model selectors are checked against the catalog, like the CLI's
    // `config set`; an unknown vendor/model is refused before any write.
    let bad_model = request_h(
        port,
        "POST",
        "/settings",
        Some(&cookie),
        "model=nope/zzz",
        &[("X-Ka-Agent", "1")],
    );
    assert_eq!(bad_model.status, 200, "{}", bad_model.body);
    assert!(
        bad_model.body.contains("nothing was written") && bad_model.body.contains("model"),
        "selector refusal: {}",
        bad_model.body
    );
    assert!(
        !std::fs::read_to_string(root.join("ka-agent.toml"))
            .unwrap()
            .contains("nope/zzz"),
        "an unknown selector must not be persisted"
    );
    // The persona name in the page title is user-influenced and escaped.
    std::fs::create_dir_all(daemon.data.join("memory")).unwrap();
    std::fs::write(
        daemon.data.join("memory/persona.md"),
        "# Ka <b>bold</b>\nbody\n",
    )
    .unwrap();
    let titled = request(port, "GET", "/", Some(&cookie), "");
    assert_eq!(titled.status, 200);
    assert!(
        titled
            .body
            .contains("<title>Chat — Ka &lt;b&gt;bold&lt;/b&gt;</title>"),
        "persona title must be escaped: {}",
        titled.body
    );
    assert!(
        !titled.body.contains("<title>Chat — Ka <b>bold</b></title>"),
        "raw persona markup leaked into the title: {}",
        titled.body
    );
    // The form is built from the key registry: a web-editable key the old
    // hand-written form never offered is present, with its apply timing.
    let page = request(port, "GET", "/status", Some(&cookie), "");
    for key in [
        "search.provider",
        "notify.quiet_hours",
        "approvals.auto_review",
    ] {
        assert!(page.body.contains(key), "form missing {key}");
    }
    assert!(
        page.body.contains("name='notify_quiet_hours'"),
        "field name: {}",
        page.body
    );
    // A POST of such a registry key writes it (string → quoted TOML).
    let resp = request_h(
        port,
        "POST",
        "/settings",
        Some(&cookie),
        "search_provider=brave",
        &[("X-Ka-Agent", "1")],
    );
    assert_eq!(resp.status, 200, "{}", resp.body);
    let cfg = std::fs::read_to_string(root.join("ka-agent.toml")).unwrap();
    assert!(cfg.contains("provider = \"brave\""), "{cfg}");
    // A key outside the registry is ignored, not written.
    request_h(
        port,
        "POST",
        "/settings",
        Some(&cookie),
        "not_a_key=1",
        &[("X-Ka-Agent", "1")],
    );
    assert!(
        !std::fs::read_to_string(root.join("ka-agent.toml"))
            .unwrap()
            .contains("not_a_key")
    );
    // Usage page lists both days.
    let usage = request(port, "GET", "/usage", Some(&cookie), "");
    assert!(usage.body.contains("0.0456"), "usage: {}", usage.body);
    daemon.child.kill().ok();
    daemon.child.wait().ok();
    let _ = std::fs::remove_dir_all(&root);
}

/// 2.7 loopback API: /api/notify and /api/ask answer only with the right
/// bearer token — 404 while `web.api_token` is unset, 401 for a wrong
/// token, 200 (empty ok) for the right one. No cookie involved.
#[test]
fn api_requires_the_bearer_token() {
    let root = temp_root("api");
    let port = free_port();
    let daemon = spawn_daemon(&root, port);
    wait_web(port, Duration::from_secs(15));
    let body = "{\"text\":\"ping\"}";

    // No token configured: the API does not exist.
    let r = request_h(port, "POST", "/api/notify", None, body, &[]);
    assert_eq!(r.status, 404, "unset api_token must 404: {}", r.body);

    // Configure one (written where the daemon reads secrets).
    let secrets = daemon.data.join("secrets");
    std::fs::create_dir_all(&secrets).unwrap();
    std::fs::write(secrets.join("web.api_token"), "test-token-123").unwrap();

    let r = request_h(port, "POST", "/api/notify", None, body, &[]);
    assert_eq!(r.status, 401, "{}", r.body);
    let r = request_h(
        port,
        "POST",
        "/api/notify",
        None,
        body,
        &[("Authorization", "Bearer wrong-token")],
    );
    assert_eq!(r.status, 401, "{}", r.body);
    let r = request_h(
        port,
        "POST",
        "/api/notify",
        None,
        body,
        &[("Authorization", "Bearer test-token-123")],
    );
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(r.body.contains("\"ok\":true"), "{}", r.body);
    // Dropping the daemon kills it.
    drop(daemon);
    std::fs::remove_dir_all(&root).ok();
}

/// E2/E3: every page renders inside the sidebar — including the four that
/// used to dead-end — and the Intents page is linked from the nav.
#[test]
fn every_page_keeps_the_sidebar_and_intents_is_linked() {
    let root = temp_root("nav");
    let port = free_port();
    let mut daemon = spawn_daemon(&root, port);
    wait_web(port, Duration::from_secs(30));
    let cookie = login(&daemon);

    // Seed one turn + episode so /history has a row to render.
    {
        let store = ka_agent_store::Store::open(&daemon.data.join("state.db")).unwrap();
        seed_session(&store, "web-nav", &root.join("ws"));
        let turn = ka_agent_core::Turn::new(
            ka_agent_core::SessionId("web-nav".to_string()),
            "nav seed".into(),
        );
        store.insert_turn(&turn).unwrap();
        store
            .index_episode(
                &ka_agent_core::SessionId("web-nav".to_string()),
                &turn.id,
                "user",
                "nav seed turn",
            )
            .unwrap();
    }

    for path in [
        "/",
        "/status",
        "/tasks",
        "/memory",
        "/skills",
        "/approvals",
        "/history",
        "/usage",
        "/contacts",
        "/audit",
        "/intents",
    ] {
        let resp = request(port, "GET", path, Some(&cookie), "");
        assert_eq!(resp.status, 200, "{path}");
        assert_eq!(
            resp.body.matches("<aside>").count(),
            1,
            "{path} must render the sidebar exactly once"
        );
    }

    // E3: the intents page is reachable from the nav on the chat page.
    let chat = request(port, "GET", "/", Some(&cookie), "");
    assert_eq!(
        chat.body.matches("href=\"/intents\"").count(),
        1,
        "intents link: {}",
        chat.body
    );
    daemon.child.kill().ok();
    daemon.child.wait().ok();
    let _ = std::fs::remove_dir_all(&root);
}

/// E4: two keywords that only appear together non-contiguously in one
/// message match; a missing term finds nothing.
#[test]
fn history_search_ands_keywords() {
    let root = temp_root("search");
    let port = free_port();
    let mut daemon = spawn_daemon(&root, port);
    wait_web(port, Duration::from_secs(30));
    let cookie = login(&daemon);

    {
        let store = ka_agent_store::Store::open(&daemon.data.join("state.db")).unwrap();
        seed_session(&store, "web-search", &root.join("ws"));
        let sid = ka_agent_core::SessionId("web-search".to_string());
        let turn = ka_agent_core::Turn::new(sid.clone(), "deploy please".into());
        store.insert_turn(&turn).unwrap();
        store
            .index_episode(&sid, &turn.id, "user", "please deploy nginx to staging")
            .unwrap();
        store
            .index_episode(
                &sid,
                &turn.id,
                "assistant",
                "the cache is warm — safe to deploy now",
            )
            .unwrap();
    }

    // Two words, one message, not contiguous: both must be required.
    let both = request(port, "GET", "/history?q=deploy+cache", Some(&cookie), "");
    assert_eq!(both.status, 200);
    assert!(
        both.body.contains("/history/show/"),
        "deploy+cache must hit the turn that mentions both: {}",
        both.body
    );
    // A word that appears nowhere narrows to the no-results copy.
    let none = request(port, "GET", "/history?q=deploy+postgres", Some(&cookie), "");
    assert!(
        none.body.contains("no results"),
        "a missing term must find nothing: {}",
        none.body
    );
    daemon.child.kill().ok();
    daemon.child.wait().ok();
    let _ = std::fs::remove_dir_all(&root);
}

/// E5: usage splits per model — two seeded turns under different models
/// render as two rows on the same day.
#[test]
fn usage_page_splits_spend_per_model() {
    let root = temp_root("usage-models");
    let port = free_port();
    let mut daemon = spawn_daemon(&root, port);
    wait_web(port, Duration::from_secs(30));
    let cookie = login(&daemon);
    {
        let store = ka_agent_store::Store::open(&daemon.data.join("state.db")).unwrap();
        let session = ka_agent_core::Session::new(root.join("ws"));
        store.insert_session(&session).unwrap();
        for (model, cost) in [
            ("anthropic/claude-sonnet-4-5", 0.0123_f64),
            ("google/gemini-2.5-flash", 0.0456_f64),
        ] {
            let mut t = ka_agent_core::Turn::new(session.id.clone(), "q".into());
            t.model = Some(model.to_string());
            t.cost_usd = cost;
            store.insert_turn(&t).unwrap();
        }
    }
    let usage = request(port, "GET", "/usage", Some(&cookie), "");
    assert_eq!(usage.status, 200);
    assert!(
        usage.body.contains("anthropic/claude-sonnet-4-5"),
        "usage page must list the model: {}",
        usage.body
    );
    assert!(
        usage.body.contains("google/gemini-2.5-flash"),
        "usage page must split per model: {}",
        usage.body
    );
    assert!(
        usage.body.contains("0.0123") && usage.body.contains("0.0456"),
        "each model's cost stands on its own row: {}",
        usage.body
    );
    // The per-user split and the CSV export share the same rows.
    assert!(usage.body.contains("By user"), "{}", usage.body);
    let csv = request(port, "GET", "/usage?format=csv", Some(&cookie), "");
    assert_eq!(csv.status, 200);
    assert_eq!(
        csv.header("content-type").unwrap_or("").split(';').next(),
        Some("text/csv"),
        "csv content type"
    );
    assert!(csv.body.starts_with("day,user,model,turns,tokens,cost_usd"));
    assert!(
        csv.body.contains("anthropic/claude-sonnet-4-5"),
        "{}",
        csv.body
    );
    assert!(csv.body.contains("operator"), "{}", csv.body);
    daemon.child.kill().ok();
    daemon.child.wait().ok();
    let _ = std::fs::remove_dir_all(&root);
}

/// E7: forgetting an unknown id reports the failure instead of a silent
/// redirect.
#[test]
fn memory_forget_unknown_id_says_so() {
    let root = temp_root("forget");
    let port = free_port();
    let mut daemon = spawn_daemon(&root, port);
    wait_web(port, Duration::from_secs(30));
    let cookie = login(&daemon);

    let resp = request(port, "POST", "/memory/forget", Some(&cookie), "id=bogus123");
    assert_eq!(resp.status, 200, "an error page, not a bare 303");
    assert_ne!(resp.status, 303);
    assert!(
        resp.body.contains("no memory entry matches bogus123"),
        "the failure must be spelled out: {}",
        resp.body
    );
    daemon.child.kill().ok();
    daemon.child.wait().ok();
    let _ = std::fs::remove_dir_all(&root);
}

/// E11: a reminder can be postponed from the tasks page — the snooze form
/// posts a when expression and the next column shows the new time.
#[test]
fn reminder_snooze_moves_the_next_fire() {
    let root = temp_root("snooze");
    let port = free_port();
    let mut daemon = spawn_daemon(&root, port);
    wait_web(port, Duration::from_secs(30));
    let cookie = login(&daemon);

    // Schedule through the same /remind command path the operator uses.
    let resp = say(port, &cookie, "/remind in 1h stretch");
    assert_eq!(resp.status, 200, "{}", resp.body);
    assert!(
        resp.body.contains("id "),
        "the reply carries the reminder id: {}",
        resp.body
    );
    // "⏰ <when> — stretch · id abc12345" → take the id after "· id ".
    let id = resp
        .body
        .rsplit("· id ")
        .next()
        .and_then(|rest| rest.split('"').next().map(str::to_string))
        .unwrap_or_default()
        .trim()
        .to_string();
    assert!(!id.is_empty(), "reminder id from /remind reply");

    // The tasks page renders the snooze form for the reminder row.
    let tasks = request(port, "GET", "/tasks", Some(&cookie), "");
    assert!(
        tasks.body.contains("action=/tasks/snooze"),
        "snooze form on the row: {}",
        tasks.body
    );

    // Snooze it by 30 minutes and read the new time back.
    let snoozed = request_h(
        port,
        "POST",
        "/tasks/snooze",
        Some(&cookie),
        &format!("id={id}&when=30m"),
        &[("X-Ka-Agent", "1")],
    );
    assert_eq!(
        snoozed.status, 303,
        "snooze redirects back: {}",
        snoozed.body
    );
    let after = request(port, "GET", "/tasks", Some(&cookie), "");
    assert!(
        after.body.contains("(in 29m)") || after.body.contains("(in 30m)"),
        "the next column must show the snoozed time: {}",
        after.body
    );

    // An unparseable expression is refused with help, not a redirect.
    let bad = request_h(
        port,
        "POST",
        "/tasks/snooze",
        Some(&cookie),
        &format!("id={id}&when=sometime"),
        &[("X-Ka-Agent", "1")],
    );
    assert_eq!(bad.status, 200);
    assert!(
        bad.body.contains("could not read"),
        "bad when expression: {}",
        bad.body
    );
    daemon.child.kill().ok();
    daemon.child.wait().ok();
    let _ = std::fs::remove_dir_all(&root);
}

/// E9: the settled answer rides the stream as `final_chunk` — the event
/// chat.js now consumes so a reconnect that missed the deltas still ends
/// with the full text.
#[test]
fn events_stream_carries_the_final_chunk() {
    let root = temp_root("final-chunk");
    let port = free_port();
    let mut daemon = spawn_daemon(&root, port);
    wait_web(port, Duration::from_secs(30));
    let cookie = login(&daemon);

    // First turn against the scripted speaker streams real text.
    let (events, ready) = open_events(port, &cookie);
    let sent = say(port, &cookie, "hello settled");
    assert_eq!(sent.status, 200);
    let stream = read_events_until(
        events,
        ready,
        &["\"ev\":\"final_chunk\"", "\"ev\":\"turn_finished\""],
        Duration::from_secs(120),
    );
    assert!(
        stream.contains("\"ev\":\"final_chunk\""),
        "the settled text must ride the stream: {stream}"
    );
    // The final chunk carries the scripted answer whole.
    let chunk_line = stream
        .lines()
        .find(|l| l.contains("\"ev\":\"final_chunk\""))
        .unwrap_or_default();
    assert!(
        chunk_line.contains("web-hello"),
        "final_chunk carries the full answer: {chunk_line}"
    );
    assert!(
        stream.contains("\"ev\":\"turn_finished\""),
        "the turn settles: {stream}"
    );
    daemon.child.kill().ok();
    daemon.child.wait().ok();
    let _ = std::fs::remove_dir_all(&root);
}

/// A browser reconnects after a daemon restart with the seq it saved
/// (`Last-Event-ID`). That seq belongs to the earlier start, so the stream
/// opens with one `(missed events)` notice instead of silence or a replay of
/// envelopes the new start emitted.
#[test]
fn events_stream_tells_a_last_event_id_from_before_a_restart_that_it_missed_events() {
    let root = temp_root("stale-events");
    let port = free_port();
    let mut daemon = spawn_daemon(&root, port);
    wait_web(port, Duration::from_secs(30));
    let cookie = login(&daemon);

    let (events, ready) = open_events(port, &cookie);
    let sent = say(port, &cookie, "before the restart");
    assert_eq!(sent.status, 200);
    let stream = read_events_until(
        events,
        ready,
        &["\"ev\":\"final_chunk\""],
        Duration::from_secs(120),
    );
    let last_id = stream
        .lines()
        .filter_map(|l| l.strip_prefix("id: "))
        .next_back()
        .unwrap()
        .to_string();
    daemon.child.kill().ok();
    daemon.child.wait().ok();

    // The restart. The saved session outlives it; the saved seq does not
    // name anything the new start holds.
    let mut daemon = spawn_daemon(&root, port);
    wait_web(port, Duration::from_secs(30));
    let (events, ready) = open_events_with(port, &cookie, &format!("Last-Event-ID: {last_id}\r\n"));
    let stream = read_events_until(
        events,
        ready,
        &["\"text\":\"(missed events)\""],
        Duration::from_secs(10),
    );
    let first_id = stream
        .lines()
        .find(|l| l.starts_with("id: "))
        .unwrap_or("no id line");
    assert_eq!(
        first_id, "id: 0",
        "the stream must open with the notice: {stream}"
    );
    assert!(
        stream.contains("\"text\":\"(missed events)\""),
        "the stream must say that events were missed: {stream}"
    );
    daemon.child.kill().ok();
    daemon.child.wait().ok();
    let _ = std::fs::remove_dir_all(&root);
}

/// `POST /op` runs an operator operation for a session, with the request and
/// reply JSON the local endpoint speaks. Every session asks for its own
/// `status`, `say` and `history`; an admin session adds `command`. Every
/// other name is unknown here, and the CSRF header is required.
#[test]
fn op_route_serves_each_session_its_operations_and_nothing_else() {
    let root = temp_root("op-route");
    let port = free_port();
    let mut daemon = spawn_daemon_extra(
        &root,
        port,
        "[[role]]\nname = \"guest\"\nmode = \"readonly\"\nallow = [\"read\"]\n",
    );
    wait_web(port, Duration::from_secs(30));
    let admin = login(&daemon);

    let status = request(port, "POST", "/op", Some(&admin), r#"{"op":"status"}"#);
    assert_eq!(status.status, 200, "{}", status.body);
    let v: serde_json::Value = serde_json::from_str(&status.body).unwrap();
    assert_eq!(v["ok"], serde_json::json!(true), "{v}");
    assert!(v["report"]["status"].is_string(), "{v}");

    let help = request(
        port,
        "POST",
        "/op",
        Some(&admin),
        r#"{"op":"command","text":"/help"}"#,
    );
    assert_eq!(help.status, 200, "{}", help.body);
    let v: serde_json::Value = serde_json::from_str(&help.body).unwrap();
    assert_eq!(v["ok"], serde_json::json!(true), "{v}");
    assert!(!v["reply"].as_str().unwrap_or("").is_empty(), "{v}");

    // The chat page's operations, as for any session.
    let said = request(
        port,
        "POST",
        "/op",
        Some(&admin),
        r#"{"op":"say","text":"/status"}"#,
    );
    assert_eq!(said.status, 200, "{}", said.body);
    let v: serde_json::Value = serde_json::from_str(&said.body).unwrap();
    assert_eq!(v["ok"], serde_json::json!(true), "{v}");
    assert!(!v["reply"].as_str().unwrap_or("").is_empty(), "{v}");
    let history = request(
        port,
        "POST",
        "/op",
        Some(&admin),
        r#"{"op":"history","limit":20}"#,
    );
    assert_eq!(history.status, 200, "{}", history.body);
    let v: serde_json::Value = serde_json::from_str(&history.body).unwrap();
    assert_eq!(v["ok"], serde_json::json!(true), "{v}");
    assert!(v["turns"].is_array(), "{v}");

    // A refusal by the operation itself is its reply, not a transport error.
    let plain = request(
        port,
        "POST",
        "/op",
        Some(&admin),
        r#"{"op":"command","text":"not a command"}"#,
    );
    assert_eq!(plain.status, 200, "{}", plain.body);
    let v: serde_json::Value = serde_json::from_str(&plain.body).unwrap();
    assert_eq!(v, serde_json::json!({"error": "not a command"}));

    // What the local endpoint has and a panel client does not need is as
    // unknown here as a name that was never an operation.
    for body in [
        r#"{"op":"shutdown"}"#,
        r#"{"op":"reload"}"#,
        r#"{"op":"notify","text":"hi"}"#,
        r#"{"op":"tool_call","name":"read","args":{}}"#,
        r#"{"op":"attach","since":0}"#,
        r#"{"op":"nope"}"#,
    ] {
        let r = request(port, "POST", "/op", Some(&admin), body);
        assert_eq!(r.status, 404, "{body}: {} {}", r.status, r.body);
    }
    assert_eq!(
        request(port, "POST", "/op", Some(&admin), "not json").status,
        400
    );
    // A link never runs one, the CSRF header is required as on every POST,
    // and without a session there is nobody to run it for.
    assert_eq!(request(port, "GET", "/op", Some(&admin), "").status, 404);
    assert_eq!(
        request_h(port, "POST", "/op", Some(&admin), r#"{"op":"status"}"#, &[]).status,
        403
    );
    assert_eq!(
        request_h(
            port,
            "POST",
            "/op",
            None,
            r#"{"op":"status"}"#,
            &[("X-Ka-Agent", "1")]
        )
        .status,
        401
    );

    // A member session asks for the chat page's operations — status, say,
    // history — and never for the operator's commands.
    let code = mint_invite(&daemon, "guest");
    let redeemed = redeem(port, &code, "ana", "longpassword");
    assert_eq!(redeemed.status, 303, "{}", redeemed.body);
    let guest = redeemed.cookie();
    for body in [
        r#"{"op":"status"}"#,
        r#"{"op":"say","text":"/model"}"#,
        r#"{"op":"history"}"#,
    ] {
        let resp = request(port, "POST", "/op", Some(&guest), body);
        assert_eq!(resp.status, 200, "{body}: {}", resp.body);
        assert!(resp.body.contains("\"ok\":true"), "{body}: {}", resp.body);
    }
    let command = request(
        port,
        "POST",
        "/op",
        Some(&guest),
        r#"{"op":"command","text":"/help"}"#,
    );
    assert_eq!(command.status, 404, "{}", command.body);
    daemon.child.kill().ok();
    daemon.child.wait().ok();
    let _ = std::fs::remove_dir_all(&root);
}

// ---------------------------------------------------------------------------
// Webhook triggers (ADR-0005): the hook lane, its ordering against the
// shared bearer gate, dedupe by event id, and the caps/filter.
// ---------------------------------------------------------------------------

/// Seed one webhook trigger (plus its lineage session) into the store
/// before the daemon boots, and drop its per-trigger secret file when
/// `secret` is given. Returns (lineage session id, task id).
fn seed_webhook_trigger(
    root: &std::path::Path,
    hook: &str,
    secret: Option<&str>,
    filter: Option<&str>,
    preflight: bool,
) -> (String, String) {
    let data = root.join("data");
    let store = ka_agent_store::Store::open(&data.join("state.db")).unwrap();
    let session = ka_agent_core::Session::new_for_user(
        root.join("ws"),
        ka_agent_core::OPERATOR_USER,
        ka_agent_core::ADMIN_ROLE,
    );
    store.insert_session(&session).unwrap();
    let spec = ka_agent_core::TriggerSpec {
        kind: ka_agent_core::TriggerKind::Webhook,
        text: "triage the CI event".into(),
        source: "operator".into(),
        session_id: session.id.0.clone(),
        role: None,
        username: None,
        tools: Vec::new(),
        error_streak: 0,
        recurrence_ms: None,
        at_local: None,
        weekdays: Vec::new(),
        month_day: None,
        gate: None,
        hook_path: Some(hook.into()),
        secret: None,
        filter: filter.map(str::to_string),
        max_body_bytes: None,
        preflight,
        memory_scope: ka_agent_core::TriggerMemoryScope::Automation,
        contract: None,
    };
    let mut task = ka_agent_core::Task::new(format!("hook {hook}"), "trigger", false);
    task.session = Some(session.id.clone());
    task.payload = Some(spec.to_payload());
    store.insert_task(&task).unwrap();
    drop(store);
    if let Some(secret) = secret {
        let dir = data.join("secrets");
        std::fs::create_dir_all(&dir).unwrap();
        // The lane's default ref flattens path separators (a secret ref
        // is a flat `secrets/` filename).
        let flat = hook.replace(['/', ':'], "-");
        let path = dir.join(format!("trigger.{flat}"));
        std::fs::write(&path, format!("{secret}\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
    }
    (session.id.0, task.id.0)
}

/// POST one hook delivery with arbitrary headers.
fn hook_post(port: u16, hook: &str, headers: &[(&str, &str)], body: &str) -> Http {
    request_h(
        port,
        "POST",
        &format!("/api/hook/{hook}"),
        None,
        body,
        headers,
    )
}

fn lineage_turns(daemon: &Daemon, lineage: &str) -> i64 {
    let conn = rusqlite::Connection::open(daemon.data.join("state.db")).unwrap();
    conn.query_row(
        "SELECT COUNT(*) FROM turns WHERE session = ?1",
        rusqlite::params![lineage],
        |r| r.get(0),
    )
    .unwrap()
}

fn lineage_queue(daemon: &Daemon, lineage: &str) -> i64 {
    let conn = rusqlite::Connection::open(daemon.data.join("state.db")).unwrap();
    conn.query_row(
        "SELECT COUNT(*) FROM queue WHERE session = ?1",
        rusqlite::params![lineage],
        |r| r.get(0),
    )
    .unwrap()
}

fn wait_for_turns(daemon: &Daemon, lineage: &str, want: i64) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while lineage_turns(daemon, lineage) < want {
        assert!(
            Instant::now() < deadline,
            "lineage {lineage} never reached {want} turns (has {})",
            lineage_turns(daemon, lineage)
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Same `X-Event-ID` twice → one armed fire, second answer is `dup`.
#[test]
fn webhook_dedupes_by_event_id_and_queues_one_turn() {
    let root = temp_root("hook-dedupe");
    let (lineage, _task) = seed_webhook_trigger(&root, "ci/ping", Some("s3cret"), None, false);
    let port = free_port();
    let mut daemon = spawn_daemon(&root, port);
    wait_web(port, Duration::from_secs(30));

    let body = r#"{"status":"passed","id":"run-42"}"#;
    let first = hook_post(
        port,
        "ci/ping",
        &[("Authorization", "Bearer s3cret"), ("X-Event-ID", "run-42")],
        body,
    );
    assert_eq!(first.status, 200, "{}", first.body);
    assert!(first.body.contains("\"queued\":true"), "{}", first.body);
    let second = hook_post(
        port,
        "ci/ping",
        &[("Authorization", "Bearer s3cret"), ("X-Event-ID", "run-42")],
        body,
    );
    assert_eq!(second.status, 200, "{}", second.body);
    assert!(second.body.contains("\"dup\":true"), "{}", second.body);

    // At-least-once above the dedupe: exactly one turn lands on the
    // lineage session, carrying the fenced payload.
    wait_for_turns(&daemon, &lineage, 1);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(lineage_turns(&daemon, &lineage), 1, "no second fire");
    let conn = rusqlite::Connection::open(daemon.data.join("state.db")).unwrap();
    let text: String = conn
        .query_row(
            "SELECT inbound_text FROM turns WHERE session = ?1",
            rusqlite::params![lineage],
            |r| r.get(0),
        )
        .unwrap();
    assert!(text.contains("<event-payload>"), "{text}");
    assert!(text.contains("passed"), "{text}");

    daemon.child.kill().ok();
    daemon.child.wait().ok();
    let _ = std::fs::remove_dir_all(&root);
}

/// The whole webhook workflow from the shell: `watch add` names the lane
/// and the secret still to set, an early POST is 404, `secret set` (the ref
/// the report named) turns the lane on, the delivery runs as a turn of the
/// trigger's own session, and `runs` / `rm` close it out.
#[test]
fn a_webhook_trigger_lives_its_whole_life_from_the_cli() {
    let root = temp_root("hook-cli");
    let data = root.join("data");
    let port = free_port();
    let mut daemon = spawn_daemon(&root, port);
    wait_web(port, Duration::from_secs(30));
    let cli = |args: &[&str]| {
        let o = Command::new(env!("CARGO_BIN_EXE_ka-agent"))
            .args(args)
            .env("KA_AGENT_DATA_DIR", &data)
            .env("KA_AGENT_CONFIG", root.join("ka-agent.toml"))
            .output()
            .unwrap();
        (
            o.status.success(),
            String::from_utf8_lossy(&o.stdout).into_owned() + &String::from_utf8_lossy(&o.stderr),
        )
    };
    let post = || {
        hook_post(
            port,
            "ci/ping",
            &[("Authorization", "Bearer s3cret"), ("X-Event-ID", "run-7")],
            r#"{"status":"passed","id":"run-7"}"#,
        )
    };

    // Created: the lane's address, and the secret that is missing.
    let (ok, out) = cli(&["watch", "add", "webhook", "ci/ping", "triage the CI event"]);
    assert!(ok, "{out}");
    assert!(
        out.contains("/api/hook/ci/ping")
            && out.contains("POST http")
            && out.contains("ka-agent secret set trigger.ci-ping"),
        "{out}"
    );
    assert!(out.contains("NOT SET"), "{out}");
    let id = out.split_whitespace().nth(1).unwrap().to_string();

    // Until that secret exists the lane is off, whoever asks.
    let early = post();
    assert_eq!(early.status, 404, "{}", early.body);
    let (ok, out) = cli(&["watch", "list"]);
    assert!(
        ok && out.contains("secret trigger.ci-ping (NOT SET"),
        "{out}"
    );
    let (ok, out) = cli(&["secret", "set", "trigger.ci-ping", "s3cret"]);
    assert!(ok, "{out}");
    let (ok, out) = cli(&["watch", "list"]);
    assert!(ok && out.contains("secret trigger.ci-ping (set)"), "{out}");

    // The delivery runs as one turn of the trigger's own session.
    let accepted = post();
    assert_eq!(accepted.status, 200, "{}", accepted.body);
    assert!(
        accepted.body.contains("\"queued\":true"),
        "{}",
        accepted.body
    );
    let conn = rusqlite::Connection::open(daemon.data.join("state.db")).unwrap();
    let lineage: String = conn
        .query_row(
            "SELECT session FROM tasks WHERE kind = 'trigger'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    wait_for_turns(&daemon, &lineage, 1);
    // The runner owns the run row; it lands as the turn settles.
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let (ok, runs) = cli(&["watch", "runs", &id]);
        assert!(ok, "{runs}");
        if !runs.contains("no runs yet") {
            assert!(runs.contains("fired") || runs.contains("done"), "{runs}");
            break;
        }
        assert!(Instant::now() < deadline, "no run row for {id}: {runs}");
        std::thread::sleep(Duration::from_millis(200));
    }

    // Removing it closes the lane.
    let (ok, out) = cli(&["watch", "rm", &id]);
    assert!(ok && out.contains("removed"), "{out}");
    let closed = post();
    assert_eq!(closed.status, 404, "{}", closed.body);
    let (ok, out) = cli(&["watch", "list"]);
    assert!(ok && out.contains("no live watches"), "{out}");
    // A path that cannot be an address is refused with the rule.
    let (ok, out) = cli(&["watch", "add", "webhook", "bad path!", "x"]);
    assert!(!ok && out.contains("1–3 segments"), "{out}");

    daemon.child.kill().ok();
    daemon.child.wait().ok();
    let _ = std::fs::remove_dir_all(&root);
}

/// One command through the panel's chat, as the signed-in operator; the
/// router's reply.
fn chat_command(port: u16, cookie: &str, text: &str) -> String {
    let resp = say(port, cookie, text);
    assert_eq!(resp.status, 200, "{}", resp.body);
    let v: serde_json::Value =
        serde_json::from_str(&resp.body).unwrap_or_else(|e| panic!("{e}: {}", resp.body));
    v["reply"].as_str().unwrap_or("").to_string()
}

/// A chat message or command as the panel's script sends it: the session's
/// `say` operation.
fn say(port: u16, cookie: &str, text: &str) -> Http {
    let body = serde_json::json!({"op": "say", "text": text}).to_string();
    request_h(
        port,
        "POST",
        "/op",
        Some(cookie),
        &body,
        &[("X-Ka-Agent", "1")],
    )
}

/// The short id a creation reply names in parentheses.
fn id_in_parens(said: &str) -> String {
    said.split('(')
        .nth(1)
        .and_then(|rest| rest.split(')').next())
        .unwrap_or_else(|| panic!("no id in: {said}"))
        .to_string()
}

/// Wait until `sql` (one `?1`, bound to `arg`) counts `want`.
fn wait_count(daemon: &Daemon, sql: &str, arg: &str, want: i64, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let conn = rusqlite::Connection::open(daemon.data.join("state.db")).unwrap();
        let got: i64 = conn
            .query_row(sql, rusqlite::params![arg], |r| r.get(0))
            .unwrap();
        if got == want {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{what}: counted {got}, wanted {want}"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// `/watch <when> <name> -- <command> --wake` from the panel's chat: the
/// command runs as the job's gate, and the model is woken only when it
/// prints — with the output inside `<gate-output>`.
#[test]
fn a_wake_watch_wakes_the_model_only_when_its_command_prints() {
    let root = temp_root("watch-wake");
    let port = free_port();
    let mut daemon = spawn_daemon(&root, port);
    wait_web(port, Duration::from_secs(30));
    let cookie = login(&daemon);

    let made = chat_command(
        port,
        &cookie,
        "/watch every 1h CI -- printf 'build 42 failed' --wake",
    );
    assert!(
        made.contains("watching CI")
            && made.contains("asks the model only when the command prints"),
        "{made}"
    );
    let loud = id_in_parens(&made);
    let made = chat_command(port, &cookie, "/watch every 1h quiet -- true --wake");
    assert!(made.contains("watching quiet"), "{made}");
    let quiet = id_in_parens(&made);

    // Run both now: the printing one wakes the model with its output; the
    // silent one records nothing and asks nothing.
    assert!(
        chat_command(port, &cookie, &format!("/watch run {loud}")).contains("armed"),
        "the printing watcher runs"
    );
    assert!(
        chat_command(port, &cookie, &format!("/watch run {quiet}")).contains("armed"),
        "the silent watcher runs"
    );
    wait_count(
        &daemon,
        "SELECT COUNT(*) FROM turns WHERE inbound_text LIKE '%' || ?1 || '%' \
         AND inbound_text LIKE '%gate-output%'",
        "build 42 failed",
        1,
        "the printing watcher woke the model",
    );
    wait_count(
        &daemon,
        "SELECT COUNT(*) FROM runs r JOIN tasks t ON t.id = r.ref_id \
         WHERE t.id LIKE '%' || ?1 AND r.status = 'fired'",
        &loud,
        1,
        "the waking fire is recorded",
    );
    std::thread::sleep(Duration::from_secs(4));
    let conn = rusqlite::Connection::open(daemon.data.join("state.db")).unwrap();
    let asked: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM turns WHERE inbound_text LIKE '%' || ?1 || '%'",
            rusqlite::params![r#""quiet" watcher"#],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(asked, 0, "a silent command never wakes the model");
    let silent_runs: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM runs r JOIN tasks t ON t.id = r.ref_id \
             WHERE t.id LIKE '%' || ?1",
            rusqlite::params![quiet],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(silent_runs, 0, "silence records no run");

    daemon.child.kill().ok();
    daemon.child.wait().ok();
    let _ = std::fs::remove_dir_all(&root);
}

/// `/watch <when> <name> -- <command>`: no model at all — the command runs
/// on its schedule, only its output is news, and a run row records it.
#[test]
fn a_shell_watcher_runs_its_command_with_no_model() {
    let root = temp_root("watch-shell");
    let port = free_port();
    let mut daemon = spawn_daemon(&root, port);
    wait_web(port, Duration::from_secs(30));
    let cookie = login(&daemon);

    let made = chat_command(
        port,
        &cookie,
        "/watch in 2s deploy -- printf 'shipped to prod'",
    );
    assert!(
        made.contains("watching deploy") && made.contains("no model"),
        "{made}"
    );
    let id = id_in_parens(&made);
    wait_count(
        &daemon,
        "SELECT COUNT(*) FROM runs r JOIN tasks t ON t.id = r.ref_id \
         WHERE t.id LIKE '%' || ?1 AND r.status = 'fired'",
        &id,
        1,
        "the watcher ran its command",
    );
    let conn = rusqlite::Connection::open(daemon.data.join("state.db")).unwrap();
    let turns: i64 = conn
        .query_row("SELECT COUNT(*) FROM turns", [], |r| r.get(0))
        .unwrap();
    assert_eq!(turns, 0, "a shell watcher asks no model");
    let status: String = conn
        .query_row(
            "SELECT status FROM tasks WHERE id LIKE '%' || ?1",
            rusqlite::params![id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(status, "succeeded", "a one-shot watcher settles");

    daemon.child.kill().ok();
    daemon.child.wait().ok();
    let _ = std::fs::remove_dir_all(&root);
}

/// The tasks page covers `/watch`: every kind can be created there, each
/// row says what it is, and the row actions manage it.
#[test]
fn tasks_page_creates_and_manages_watchers_and_triggers() {
    let root = temp_root("tasks-watch");
    let port = free_port();
    let mut daemon = spawn_daemon(&root, port);
    wait_web(port, Duration::from_secs(30));
    let cookie = login(&daemon);

    // Every kind has its form, and nothing is watched yet.
    let page = request(port, "GET", "/tasks", Some(&cookie), "");
    for marker in [
        "new watcher",
        "new schedule trigger",
        "new webhook trigger",
        "action=/tasks/webhook",
        "nothing watched from outside",
    ] {
        assert!(page.body.contains(marker), "the page misses {marker:?}");
    }

    // A watcher, a schedule trigger, and a webhook whose prompt carries
    // dashes and quotes of its own.
    let made = request(
        port,
        "POST",
        "/tasks/add",
        Some(&cookie),
        "kind=watcher&args=every%201h%20build%20--%20printf%20ok",
    );
    assert!(
        made.body.contains("watching build") && made.body.contains("no model"),
        "{}",
        made.body
    );
    let made = request(
        port,
        "POST",
        "/tasks/add",
        Some(&cookie),
        "kind=schedule&args=every%20day%20at%209%20check%20the%20build",
    );
    assert!(made.body.contains("created — schedule"), "{}", made.body);
    let made = request(
        port,
        "POST",
        "/tasks/webhook",
        Some(&cookie),
        "path=ci/ping&prompt=triage%20it%20carefully%20--%20and%20say%20%22why%22\
         &filter=%22status%22%3A%20%22failed%22&max_body=32",
    );
    assert!(
        made.body.contains("/api/hook/ci/ping")
            && made.body.contains("secret trigger.ci-ping: NOT SET"),
        "{}",
        made.body
    );

    // A broken one is refused with the rule.
    let bad = request(
        port,
        "POST",
        "/tasks/webhook",
        Some(&cookie),
        "path=bad%20path!&prompt=x",
    );
    assert!(bad.body.contains("1–3 segments"), "{}", bad.body);
    let bad = request(
        port,
        "POST",
        "/tasks/webhook",
        Some(&cookie),
        "path=x/y&prompt=x&max_body=many",
    );
    assert!(bad.body.contains("a number of KiB"), "{}", bad.body);

    // The stored webhook kept its prompt, its filter and its cap whole.
    let conn = rusqlite::Connection::open(daemon.data.join("state.db")).unwrap();
    let payload: String = conn
        .query_row(
            "SELECT payload FROM tasks WHERE title = 'hook ci/ping'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let spec = ka_agent_core::TriggerSpec::from_payload(&payload).unwrap();
    assert_eq!(spec.text, "triage it carefully -- and say \"why\"");
    assert_eq!(spec.filter.as_deref(), Some(r#""status": "failed""#));
    assert_eq!(spec.body_cap(), 32 * 1024);
    let triggers: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM tasks WHERE kind = 'trigger'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(triggers, 2, "the refused webhook stored nothing");
    let short_of = |needle: &str| -> String {
        let id: String = conn
            .query_row(
                "SELECT id FROM tasks WHERE title LIKE '%' || ?1 || '%'",
                rusqlite::params![needle],
                |r| r.get(0),
            )
            .unwrap();
        ka_agent_core::ids::short_id(&id).to_string()
    };
    let (hook, schedule) = (short_of("hook ci/ping"), short_of("check the build"));

    // The page lists the watcher as what it is, and both triggers with
    // what matters about them.
    let page = request(port, "GET", "/tasks", Some(&cookie), "");
    assert!(page.body.contains("cron · watcher"), "{}", page.body);
    // Each trigger row carries its actions.
    assert!(page.body.contains("action=/tasks/trigger"), "{}", page.body);
    assert!(
        page.body.contains("hook ci/ping")
            && page.body.contains("/api/hook/ci/ping")
            && page.body.contains("NOT SET"),
        "{}",
        page.body
    );
    assert!(
        page.body.contains("check the build") && page.body.contains("daily 09:00"),
        "{}",
        page.body
    );

    // The row actions manage a trigger: a webhook does not "run" — it
    // pauses and resumes for its next delivery — and a schedule runs on
    // demand.
    let act = |id: &str, action: &str| {
        request(
            port,
            "POST",
            "/tasks/trigger",
            Some(&cookie),
            &format!("id={id}&action={action}"),
        )
    };
    let said = act(&hook, "trigger");
    assert!(
        said.body.contains("it fires when something POSTs to it"),
        "{}",
        said.body
    );
    assert!(act(&hook, "pause").body.contains("paused"));
    let said = act(&hook, "resume");
    assert!(
        said.body
            .contains("resumed — waiting for the next delivery"),
        "{}",
        said.body
    );
    assert!(
        act(&schedule, "trigger")
            .body
            .contains("armed for the next tick")
    );
    // An unknown id is said, not ignored.
    let said = act("zzzzzzzz", "remove");
    assert!(said.body.contains("no trigger matches"), "{}", said.body);
    assert!(act(&hook, "remove").body.contains("removed"));
    let page = request(port, "GET", "/tasks", Some(&cookie), "");
    assert!(!page.body.contains("hook ci/ping"), "{}", page.body);

    daemon.child.kill().ok();
    daemon.child.wait().ok();
    let _ = std::fs::remove_dir_all(&root);
}

/// The forms that run a model turn take a one-line contract, and every
/// surface shows it; a reminder has no turn to bound, so its form has no
/// input and the op refuses one.
#[test]
fn tasks_page_stores_and_shows_a_contract() {
    let root = temp_root("tasks-contract");
    let port = free_port();
    let mut daemon = spawn_daemon(&root, port);
    wait_web(port, Duration::from_secs(30));
    let cookie = login(&daemon);

    // Only the forms with a model turn carry the input.
    let page = request(port, "GET", "/tasks", Some(&cookie), "");
    assert_eq!(
        page.body.matches("name=contract").count(),
        3,
        "{}",
        page.body
    );
    let cron_form = page
        .body
        .split("new cron</span>")
        .nth(1)
        .and_then(|rest| rest.split("new reminder</span>").next())
        .expect("the cron form");
    assert!(cron_form.contains("name=contract"), "{cron_form}");
    assert!(cron_form.contains("--allow CHANGELOG.md --confirm bash"));
    let reminder_form = page
        .body
        .split("new reminder</span>")
        .nth(1)
        .and_then(|rest| rest.split("new watcher</span>").next())
        .expect("the reminder form");
    assert!(!reminder_form.contains("name=contract"), "{reminder_form}");

    // A cron: the contract is stored on the spec and summed up on the page.
    let made = request(
        port,
        "POST",
        "/tasks/add",
        Some(&cookie),
        "kind=cron&contract=--allow%20a.rs%20--confirm%20bash\
         &args=every%201d%20touch%20a.rs",
    );
    assert!(made.body.contains("scheduled —"), "{}", made.body);
    let made = request(
        port,
        "POST",
        "/tasks/webhook",
        Some(&cookie),
        "path=ci/ship&prompt=ship%20it&contract=--allow%20b.rs",
    );
    assert!(made.body.contains("/api/hook/ci/ship"), "{}", made.body);

    // A reminder has no turn to bound: refused with the reason, stored nowhere.
    let refused = request(
        port,
        "POST",
        "/tasks/add",
        Some(&cookie),
        "kind=reminder&contract=--allow%20a.rs&args=30m%20call%20the%20bank",
    );
    assert!(
        refused
            .body
            .contains("a reminder or a shell watcher has none"),
        "{}",
        refused.body
    );
    // A malformed clause names the rule too.
    let bad = request(
        port,
        "POST",
        "/tasks/add",
        Some(&cookie),
        "kind=cron&contract=--allow%20..%2Fsecret&args=every%201d%20x",
    );
    assert!(!bad.body.contains("created"), "{}", bad.body);

    let conn = rusqlite::Connection::open(daemon.data.join("state.db")).unwrap();
    let payload: String = conn
        .query_row("SELECT payload FROM tasks WHERE kind = 'cron'", [], |r| {
            r.get(0)
        })
        .unwrap();
    let cron = ka_agent_core::CronSpec::from_payload(&payload).unwrap();
    let contract = cron.contract.as_ref().expect("the cron keeps its contract");
    assert_eq!(contract.allowed_paths, ["a.rs"]);
    assert_eq!(contract.require_human_approval, ["bash"]);
    assert_eq!(contract.outcome, "touch a.rs");
    let payload: String = conn
        .query_row(
            "SELECT payload FROM tasks WHERE title = 'hook ci/ship'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let spec = ka_agent_core::TriggerSpec::from_payload(&payload).unwrap();
    assert_eq!(
        spec.contract.as_ref().map(|c| c.allowed_paths.clone()),
        Some(vec!["b.rs".to_string()])
    );
    let reminders: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM tasks WHERE kind = 'reminder'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(reminders, 0, "the refused reminder stored nothing");
    let crons: i64 = conn
        .query_row("SELECT COUNT(*) FROM tasks WHERE kind = 'cron'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(crons, 1, "the malformed contract stored nothing");

    // Both tables show the summary, and only where there is a contract.
    let page = request(port, "GET", "/tasks", Some(&cookie), "");
    assert!(
        page.body.contains("⛨ allow a.rs · confirm bash"),
        "{}",
        page.body
    );
    assert!(page.body.contains("⛨ allow b.rs"), "{}", page.body);
    assert_eq!(page.body.matches("⛨").count(), 2, "{}", page.body);

    daemon.child.kill().ok();
    daemon.child.wait().ok();
    let _ = std::fs::remove_dir_all(&root);
}

/// The trigger's secret is unconfigured → 404 even with the global token
/// present (and the global token itself still works on /api/notify, so
/// the 404 is the hook lane's verdict, not a broken token).
#[test]
fn webhook_without_secret_is_404() {
    let root = temp_root("hook-nosecret");
    let data = root.join("data");
    std::fs::create_dir_all(data.join("secrets")).unwrap();
    std::fs::write(data.join("secrets/web.api_token"), "global-token\n").unwrap();
    // The trigger's secret ref is left unresolved: `None` writes no
    // secret file, so the lane sees the hook as off.
    let (_lineage, _task) = seed_webhook_trigger(&root, "ci/missing", None, None, false);
    let port = free_port();
    let mut daemon = spawn_daemon(&root, port);
    wait_web(port, Duration::from_secs(30));

    let hook = hook_post(
        port,
        "ci/missing",
        &[
            ("Authorization", "Bearer global-token"),
            ("X-Event-ID", "e1"),
        ],
        "{}",
    );
    assert_eq!(hook.status, 404, "{}", hook.body);
    let notify = request_h(
        port,
        "POST",
        "/api/notify",
        None,
        r#"{"text":"hi"}"#,
        &[("Authorization", "Bearer global-token")],
    );
    assert_eq!(
        notify.status, 200,
        "the global token itself works: {}",
        notify.body
    );

    daemon.child.kill().ok();
    daemon.child.wait().ok();
    let _ = std::fs::remove_dir_all(&root);
}

/// No `web.api_token` configured at all: the hook lane still queues with
/// the per-trigger secret; the shared token is not the hook lane's auth
/// (presented but wrong per-trigger secret → 401, unknown path → 404),
/// and the bearer lane itself stays off.
#[test]
fn webhook_lane_ignores_the_global_bearer_gate() {
    let root = temp_root("hook-ordering");
    let (lineage, _task) =
        seed_webhook_trigger(&root, "ci/order", Some("hook-secret"), None, false);
    let port = free_port();
    let mut daemon = spawn_daemon(&root, port);
    wait_web(port, Duration::from_secs(30));

    // (a) valid per-trigger secret, no global token anywhere → queued.
    let ok = hook_post(
        port,
        "ci/order",
        &[
            ("Authorization", "Bearer hook-secret"),
            ("X-Event-ID", "ord-1"),
        ],
        r#"{"status":"passed"}"#,
    );
    assert_eq!(ok.status, 200, "{}", ok.body);
    assert!(ok.body.contains("\"queued\":true"), "{}", ok.body);
    // The bearer lane is off (404) while the hook lane just worked.
    let notify = request_h(
        port,
        "POST",
        "/api/notify",
        None,
        r#"{"text":"hi"}"#,
        &[("Authorization", "Bearer whatever")],
    );
    assert_eq!(notify.status, 404, "{}", notify.body);
    // (b) a global-shaped bearer presented with a WRONG per-trigger
    // secret → 401, never accepted as the global token.
    let wrong = hook_post(
        port,
        "ci/order",
        &[
            ("Authorization", "Bearer whatever"),
            ("X-Event-ID", "ord-2"),
        ],
        "{}",
    );
    assert_eq!(wrong.status, 401, "{}", wrong.body);
    // (c) no auth at all → 401.
    let anon = hook_post(port, "ci/order", &[("X-Event-ID", "ord-3")], "{}");
    assert_eq!(anon.status, 401, "{}", anon.body);
    // (d) an unknown hook path → 404, regardless of any bearer.
    let unknown = hook_post(
        port,
        "ci/nope",
        &[
            ("Authorization", "Bearer hook-secret"),
            ("X-Event-ID", "ord-4"),
        ],
        "{}",
    );
    assert_eq!(unknown.status, 404, "{}", unknown.body);

    // Exactly one of the four deliveries (the first) queues a fire.
    wait_for_turns(&daemon, &lineage, 1);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(lineage_turns(&daemon, &lineage), 1);

    daemon.child.kill().ok();
    daemon.child.wait().ok();
    let _ = std::fs::remove_dir_all(&root);
}

/// Oversized bodies are 413; a body the filter does not match is
/// `200 {"ok":true,"filtered":true}` with no fire.
#[test]
fn webhook_rejects_oversized_and_unfiltered_bodies() {
    let root = temp_root("hook-caps");
    let (lineage, _task) = seed_webhook_trigger(
        &root,
        "ci/caps",
        Some("s3cret"),
        Some(r#""status":"failed""#),
        false,
    );
    let port = free_port();
    let mut daemon = spawn_daemon(&root, port);
    wait_web(port, Duration::from_secs(30));

    let oversized = format!(r#"{{"pad":"{}"}}"#, "x".repeat(17 * 1024));
    let big = hook_post(
        port,
        "ci/caps",
        &[("Authorization", "Bearer s3cret"), ("X-Event-ID", "cap-1")],
        &oversized,
    );
    assert_eq!(big.status, 413, "{}", big.body);
    let filtered = hook_post(
        port,
        "ci/caps",
        &[("Authorization", "Bearer s3cret"), ("X-Event-ID", "cap-2")],
        r#"{"status":"passed"}"#,
    );
    assert_eq!(filtered.status, 200, "{}", filtered.body);
    assert!(
        filtered.body.contains("\"filtered\":true"),
        "{}",
        filtered.body
    );
    // Neither delivery armed a fire: no queue item, no turn.
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(lineage_queue(&daemon, &lineage), 0, "no queued event");
    assert_eq!(lineage_turns(&daemon, &lineage), 0, "no fire");

    daemon.child.kill().ok();
    daemon.child.wait().ok();
    let _ = std::fs::remove_dir_all(&root);
}

// ---------------------------------------------------------------------------
// App tokens (stage 3): the per-user credential a program that is not a
// browser presents to `/v1/*`. The account's role decides what the token may
// ask, read fresh on every request, so revocation and demotion land at once.
// ---------------------------------------------------------------------------

/// One request carrying an app token.
fn request_bearer(port: u16, method: &str, path: &str, token: &str, body: &str) -> Http {
    let auth = format!("Bearer {token}");
    request_h(
        port,
        method,
        path,
        None,
        body,
        &[("Authorization", auth.as_str())],
    )
}

/// Run the token CLI against the daemon's data root, as an operator would.
fn token_cli(daemon: &Daemon, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_ka-agent"))
        .arg("user")
        .arg("token")
        .args(args)
        .envs(daemon.env())
        .output()
        .unwrap()
}

/// Mint one token through the CLI; `(id, secret)` as printed.
fn mint_token(daemon: &Daemon, user: &str, label: &str) -> (String, String) {
    let out = token_cli(daemon, &["create", "--user", user, "--label", label]);
    assert!(
        out.status.success(),
        "user token create: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let secret = stdout
        .lines()
        .find_map(|l| l.strip_prefix("secret: "))
        .expect("the secret line")
        .trim()
        .to_string();
    let id = stdout
        .lines()
        .find_map(|l| l.strip_prefix("token "))
        .and_then(|rest| rest.split_whitespace().next())
        .expect("the token id")
        .to_string();
    (id, secret)
}

#[test]
fn an_app_token_acts_for_its_account_until_revoked() {
    let root = temp_root("token");
    let port = free_port();
    let mut daemon = spawn_daemon(&root, port);
    wait_web(port, Duration::from_secs(30));

    let (id, secret) = mint_token(&daemon, "operator", "phone");
    // The identity is the account's, speaking as a program — not the panel.
    let who = request_bearer(port, "GET", "/v1/whoami", &secret, "");
    assert_eq!(who.status, 200, "{}", who.body);
    let v: serde_json::Value = serde_json::from_str(&who.body).unwrap();
    assert_eq!(v["user"], serde_json::json!("operator"), "{v}");
    assert_eq!(v["role"], serde_json::json!("admin"), "{v}");
    assert_eq!(v["source"], serde_json::json!("app:operator"), "{v}");

    // The operations answer exactly as they do on the panel's lane.
    let status = request_bearer(port, "POST", "/v1/op", &secret, r#"{"op":"status"}"#);
    assert_eq!(status.status, 200, "{}", status.body);
    let v: serde_json::Value = serde_json::from_str(&status.body).unwrap();
    assert_eq!(v["ok"], serde_json::json!(true), "{v}");
    assert!(v["report"]["status"].is_string(), "{v}");
    let said = request_bearer(
        port,
        "POST",
        "/v1/op",
        &secret,
        r#"{"op":"say","text":"/status"}"#,
    );
    assert_eq!(said.status, 200, "{}", said.body);
    assert!(said.body.contains("queue"), "{}", said.body);

    // The two credentials never mix: a token is no panel session, and the
    // panel lane ignores the header.
    assert_eq!(request(port, "GET", "/", None, "").status, 401);
    let auth = format!("Bearer {secret}");
    let as_cookie_lane = request_h(
        port,
        "POST",
        "/op",
        None,
        r#"{"op":"status"}"#,
        &[("Authorization", auth.as_str())],
    );
    assert_eq!(as_cookie_lane.status, 401, "{}", as_cookie_lane.body);
    assert_eq!(
        request(port, "GET", "/v1/whoami", None, "").status,
        401,
        "no bearer, no lane"
    );

    // Revoked through the CLI, refused on the next request — and an unknown
    // secret gets the same answer, so the refusal names nothing.
    let out = token_cli(&daemon, &["revoke", &id]);
    assert!(
        out.status.success(),
        "revoke: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let after = request_bearer(port, "GET", "/v1/whoami", &secret, "");
    assert_eq!(after.status, 401, "{}", after.body);
    assert_eq!(
        request_bearer(port, "POST", "/v1/op", &secret, r#"{"op":"status"}"#).status,
        401
    );
    let unknown = request_bearer(port, "GET", "/v1/whoami", "ka_0000", "");
    assert_eq!(unknown.status, 401);
    assert_eq!(unknown.body, after.body, "no oracle");

    // A revoked token is listed as such, and the panel's own session is
    // untouched throughout.
    let list = token_cli(&daemon, &["list"]);
    let listing = String::from_utf8_lossy(&list.stdout);
    assert!(listing.contains(&id), "{listing}");
    assert!(listing.contains("revoked"), "{listing}");
    let cookie = login(&daemon);
    assert_eq!(request(port, "GET", "/", Some(&cookie), "").status, 200);

    daemon.child.kill().ok();
    daemon.child.wait().ok();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_demoted_admin_token_loses_the_operator_operations() {
    let root = temp_root("demote");
    let port = free_port();
    let mut daemon = spawn_daemon_extra(
        &root,
        port,
        "[[role]]\nname = \"member\"\nmode = \"readonly\"\nallow = [\"read\"]\n",
    );
    wait_web(port, Duration::from_secs(30));

    // A second admin account, made the way an operator would: invite + redeem.
    let code = mint_invite(&daemon, "admin");
    let redeemed = redeem(port, &code, "ana", "longpassword");
    assert_eq!(redeemed.status, 303, "{}", redeemed.body);
    let ana_cookie = redeemed.cookie();
    let (_, secret) = mint_token(&daemon, "ana", "desk");

    let who = request_bearer(port, "GET", "/v1/whoami", &secret, "");
    assert_eq!(who.status, 200, "{}", who.body);
    let v: serde_json::Value = serde_json::from_str(&who.body).unwrap();
    assert_eq!(v["role"], serde_json::json!("admin"), "{v}");
    let help = request_bearer(
        port,
        "POST",
        "/v1/op",
        &secret,
        r#"{"op":"command","text":"/help"}"#,
    );
    assert_eq!(help.status, 200, "{}", help.body);
    assert!(help.body.contains("\"reply\""), "{}", help.body);

    // Demoted in the store under the running daemon: the very next request
    // carries the new role (it is never trusted from the token).
    let store = ka_agent_store::Store::open(&daemon.data.join("state.db")).unwrap();
    assert!(store.set_user_role("ana", "member").unwrap());
    let v: serde_json::Value =
        serde_json::from_str(&request_bearer(port, "GET", "/v1/whoami", &secret, "").body).unwrap();
    assert_eq!(v["role"], serde_json::json!("member"), "{v}");
    let command = request_bearer(
        port,
        "POST",
        "/v1/op",
        &secret,
        r#"{"op":"command","text":"/help"}"#,
    );
    assert_eq!(command.status, 404, "{}", command.body);
    // The chat operations stay: a demotion narrows the token, it does not
    // kill the conversation.
    assert_eq!(
        request_bearer(port, "POST", "/v1/op", &secret, r#"{"op":"status"}"#).status,
        200
    );
    // The panel session of the same account narrows with it.
    assert_eq!(
        request(port, "GET", "/status", Some(&ana_cookie), "").status,
        403
    );

    // A disabled account stops resolving for both credentials.
    assert!(store.set_user_disabled("ana", true).unwrap());
    assert_eq!(
        request_bearer(port, "GET", "/v1/whoami", &secret, "").status,
        401
    );
    assert_eq!(request(port, "GET", "/", Some(&ana_cookie), "").status, 401);

    daemon.child.kill().ok();
    daemon.child.wait().ok();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_token_is_never_a_local_source() {
    let root = temp_root("token-source");
    let port = free_port();
    let mut daemon = spawn_daemon(&root, port);
    wait_web(port, Duration::from_secs(30));
    let (_, secret) = mint_token(&daemon, "operator", "");

    // The account is the operator (admin), yet a watcher runs a shell on this
    // machine: the source decides, and a program never is one.
    let line = r#"{"op":"say","text":"/watch every 1h build -- printf ok"}"#;
    let said = request_bearer(port, "POST", "/v1/op", &secret, line);
    assert_eq!(said.status, 200, "{}", said.body);
    assert!(
        said.body
            .contains("add it from the terminal, CLI or web panel"),
        "{}",
        said.body
    );
    // The panel's own session is a local source and is not refused this way.
    let cookie = login(&daemon);
    let said = request_h(
        port,
        "POST",
        "/op",
        Some(&cookie),
        line,
        &[("X-Ka-Agent", "1")],
    );
    assert_eq!(said.status, 200, "{}", said.body);
    assert!(
        !said
            .body
            .contains("add it from the terminal, CLI or web panel"),
        "{}",
        said.body
    );

    daemon.child.kill().ok();
    daemon.child.wait().ok();
    let _ = std::fs::remove_dir_all(&root);
}

/// A stream that ends when it should: `(closed, everything received)`.
fn read_until_closed(
    mut stream: std::net::TcpStream,
    mut seen: String,
    timeout: Duration,
) -> (bool, String) {
    use std::io::Read as _;
    let deadline = Instant::now() + timeout;
    let mut tmp = [0u8; 4096];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return (false, seen);
        }
        stream
            .set_read_timeout(Some(remaining.min(Duration::from_millis(500))))
            .ok();
        match stream.read(&mut tmp) {
            Ok(0) => return (true, seen),
            Ok(n) => seen.push_str(&String::from_utf8_lossy(&tmp[..n])),
            Err(_) => continue,
        }
    }
}

#[test]
fn an_app_token_stream_carries_its_turns_and_ends_on_revoke() {
    let root = temp_root("token-stream");
    let port = free_port();
    let mut daemon = spawn_daemon_extra(
        &root,
        port,
        "[[role]]\nname = \"member\"\nmode = \"readonly\"\nallow = [\"read\"]\n",
    );
    wait_web(port, Duration::from_secs(30));
    let (id, secret) = mint_token(&daemon, "operator", "stream");
    let cookie = login(&daemon);

    // The stream carries this program's own turn, with resumable ids.
    let (events, head) = open_token_events(port, &secret, None);
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    let said = request_bearer(
        port,
        "POST",
        "/v1/op",
        &secret,
        r#"{"op":"say","text":"hello from an app"}"#,
    );
    assert_eq!(said.status, 200, "{}", said.body);
    let (events, stream) = read_stream_until(
        events,
        head,
        &[
            "\"ev\":\"inbound\"",
            "\"ev\":\"final_chunk\"",
            "\"ev\":\"turn_finished\"",
        ],
        Duration::from_secs(60),
    );
    assert!(stream.contains("hello from an app"), "{stream}");
    assert!(stream.contains("\"source\":\"app:operator\""), "{stream}");
    assert!(stream.contains("id: "), "frames carry a seq: {stream}");

    // A reconnect names a seq and replays from there — the same rule the
    // panel's stream follows.
    let first_seq: u64 = stream
        .lines()
        .filter_map(|l| l.strip_prefix("id: "))
        .filter_map(|v| v.parse::<u64>().ok())
        .min()
        .expect("a seq");
    let (_, fresh) = mint_token(&daemon, "operator", "resume");
    let (resumed, head) = open_token_events(port, &fresh, Some(first_seq));
    let replayed = read_events_until(
        resumed,
        head,
        &["\"ev\":\"final_chunk\""],
        Duration::from_secs(15),
    );
    assert!(replayed.contains("web-hello"), "{replayed}");
    let replayed_seq: u64 = replayed
        .lines()
        .filter_map(|l| l.strip_prefix("id: "))
        .filter_map(|v| v.parse::<u64>().ok())
        .min()
        .expect("a seq");
    assert!(replayed_seq > first_seq, "{replayed}");

    // A member's stream sees its own turns only, never the operator's.
    let code = mint_invite(&daemon, "member");
    assert_eq!(redeem(port, &code, "ana", "longpassword").status, 303);
    let (_, ana) = mint_token(&daemon, "ana", "phone");
    let (ana_events, head) = open_token_events(port, &ana, None);
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    let for_operator = request_h(
        port,
        "POST",
        "/op",
        Some(&cookie),
        r#"{"op":"say","text":"for the operator only"}"#,
        &[("X-Ka-Agent", "1")],
    );
    assert_eq!(for_operator.status, 200, "{}", for_operator.body);
    let (_, seen) = read_stream_until(
        ana_events,
        head,
        &["\"ev\":\"final_chunk\""],
        Duration::from_secs(5),
    );
    assert!(!seen.contains("for the operator only"), "{seen}");

    // Revoked under the open stream: what it would have received next closes
    // it instead (the recheck runs at most once a second).
    std::thread::sleep(Duration::from_millis(1100));
    let revoked = token_cli(&daemon, &["revoke", &id]);
    assert!(
        revoked.status.success(),
        "revoke: {}",
        String::from_utf8_lossy(&revoked.stderr)
    );
    let after = request_h(
        port,
        "POST",
        "/op",
        Some(&cookie),
        r#"{"op":"say","text":"after the revoke"}"#,
        &[("X-Ka-Agent", "1")],
    );
    assert_eq!(after.status, 200, "{}", after.body);
    let (closed, rest) = read_until_closed(events, stream, Duration::from_secs(20));
    assert!(closed, "the revoked stream must close: {rest}");
    assert!(!rest.contains("after the revoke"), "{rest}");

    // And the reconnect is refused at the door.
    let (dead, head) = open_token_events(port, &secret, None);
    drop(dead);
    assert!(head.starts_with("HTTP/1.1 401"), "{head}");

    daemon.child.kill().ok();
    daemon.child.wait().ok();
    let _ = std::fs::remove_dir_all(&root);
}

/// The panel installs on a phone or a desktop: a manifest and an icon, both
/// served by the daemon, naming no external asset.
#[test]
fn the_panel_is_installable_and_names_no_external_asset() {
    let root = temp_root("pwa");
    let port = free_port();
    let mut daemon = spawn_daemon(&root, port);
    wait_web(port, Duration::from_secs(30));

    // Public, like the login page: a browser fetches the manifest before
    // anyone signs in.
    let manifest = request(port, "GET", "/manifest.webmanifest", None, "");
    assert_eq!(manifest.status, 200, "{}", manifest.body);
    assert!(
        manifest
            .header("content-type")
            .is_some_and(|ct| ct.contains("manifest")),
        "{:?}",
        manifest.header("content-type")
    );
    let v: serde_json::Value = serde_json::from_str(&manifest.body).unwrap();
    assert_eq!(v["name"], serde_json::json!("Ka Agent"), "{v}");
    assert_eq!(v["display"], serde_json::json!("standalone"), "{v}");
    assert_eq!(v["start_url"], serde_json::json!("/"), "{v}");
    let icons = v["icons"].as_array().expect("icons");
    assert!(!icons.is_empty(), "{v}");
    for icon in icons {
        let src = icon["src"].as_str().unwrap_or("");
        assert!(src.starts_with('/'), "same origin only: {src}");
    }
    assert!(
        !manifest.body.contains("http://") && !manifest.body.contains("https://"),
        "no external asset: {}",
        manifest.body
    );

    let icon = request(port, "GET", "/icon.svg", None, "");
    assert_eq!(icon.status, 200, "{}", icon.body);
    assert!(
        icon.header("content-type")
            .is_some_and(|ct| ct.contains("image/svg+xml")),
        "{:?}",
        icon.header("content-type")
    );
    assert!(icon.body.starts_with("<svg"), "{}", icon.body);

    // Every page (the public login one included) links the manifest.
    let login = request(port, "GET", "/login", None, "");
    assert_eq!(login.status, 200, "{}", login.body);
    assert!(
        login
            .body
            .contains("rel=\"manifest\" href=\"/manifest.webmanifest\""),
        "{}",
        login.body
    );
    assert!(
        login
            .body
            .contains("<meta name=\"theme-color\" content=\"#6a43b0\">"),
        "{}",
        login.body
    );

    daemon.child.kill().ok();
    daemon.child.wait().ok();
    let _ = std::fs::remove_dir_all(&root);
}

/// The accounts surface on the protocol: an admin token does everything the
/// `/users` and `/groups` pages do, and the panel reads the same operations.
#[test]
fn an_admin_token_administers_accounts() {
    let root = temp_root("token-accounts");
    let port = free_port();
    let mut daemon = spawn_daemon_extra(
        &root,
        port,
        "[[role]]\nname = \"member\"\nmode = \"readonly\"\nallow = [\"read\"]\n",
    );
    wait_web(port, Duration::from_secs(30));
    let cookie = login(&daemon);
    let (_, secret) = mint_token(&daemon, "operator", "admin");
    let op = |body: &str| -> serde_json::Value {
        let resp = request_bearer(port, "POST", "/v1/op", &secret, body);
        assert_eq!(resp.status, 200, "{body}: {}", resp.body);
        serde_json::from_str(&resp.body).unwrap_or_else(|e| panic!("{e}: {}", resp.body))
    };

    // A group, then an invite into it.
    let v = op(r#"{"op":"groups"}"#);
    assert_eq!(v["ok"], serde_json::json!(true), "{v}");
    assert_eq!(v["groups"], serde_json::json!([]), "{v}");
    let v = op(
        r#"{"op":"group_save","name":"dev","models_allow":["anthropic/*"],"models_default":"","members":[]}"#,
    );
    assert_eq!(v["ok"], serde_json::json!(true), "{v}");
    let v = op(r#"{"op":"groups"}"#);
    assert_eq!(v["groups"][0]["name"], serde_json::json!("dev"), "{v}");
    assert_eq!(
        v["groups"][0]["models_allow"],
        serde_json::json!(["anthropic/*"]),
        "{v}"
    );

    let v = op(r#"{"op":"user_invite","role":"member","groups":["dev"]}"#);
    assert_eq!(v["ok"], serde_json::json!(true), "{v}");
    let code = v["invite"]["code"].as_str().expect("the invite code");
    assert_eq!(v["invite"]["role"], serde_json::json!("member"), "{v}");
    assert_eq!(v["invite"]["groups"], serde_json::json!(["dev"]), "{v}");
    let redeemed = redeem(port, code, "ana", "longpassword");
    assert_eq!(redeemed.status, 303, "{}", redeemed.body);

    // The report the page renders from.
    let v = op(r#"{"op":"users"}"#);
    let users = v["report"]["users"].as_array().expect("users");
    let ana = users
        .iter()
        .find(|u| u["username"] == "ana")
        .unwrap_or_else(|| panic!("ana in {v}"));
    assert_eq!(ana["role"], serde_json::json!("member"), "{ana}");
    assert_eq!(ana["groups"], serde_json::json!(["dev"]), "{ana}");
    assert_eq!(ana["disabled"], serde_json::json!(false), "{ana}");
    assert_eq!(ana["password"], serde_json::json!(true), "{ana}");
    assert!(
        v["report"]["invites"]
            .as_array()
            .is_some_and(|i| i.iter().any(|i| i["used"] == serde_json::json!(true))),
        "{v}"
    );

    // Quota and membership through the same operation the page posts to.
    let v = op(r#"{"op":"user_edit","username":"ana","role":"","quota":"2.5","groups":["dev"]}"#);
    assert_eq!(v["ok"], serde_json::json!(true), "{v}");
    let v = op(r#"{"op":"users"}"#);
    let ana = v["report"]["users"]
        .as_array()
        .and_then(|u| u.iter().find(|u| u["username"] == "ana"))
        .expect("ana");
    assert_eq!(ana["quota_daily_usd"], serde_json::json!(2.5), "{ana}");

    // Disable, enable; the account's own session follows.
    let ana_cookie = redeemed.cookie();
    let v = op(r#"{"op":"user_disable","username":"ana"}"#);
    assert_eq!(v["ok"], serde_json::json!(true), "{v}");
    assert!(
        v["note"].as_str().is_some_and(|n| n.contains("disabled")),
        "{v}"
    );
    assert_eq!(request(port, "GET", "/", Some(&ana_cookie), "").status, 401);
    let v = op(r#"{"op":"user_enable","username":"ana"}"#);
    assert_eq!(v["ok"], serde_json::json!(true), "{v}");
    assert!(
        v["note"].as_str().is_some_and(|n| n.contains("enabled")),
        "{v}"
    );

    // A reset code: the old password is gone, the code reopens the account.
    let v = op(r#"{"op":"user_reset","username":"ana"}"#);
    assert_eq!(v["ok"], serde_json::json!(true), "{v}");
    let reset = v["invite"]["code"].as_str().expect("the reset code");
    let old = request_h(
        port,
        "POST",
        "/login",
        None,
        "username=ana&password=longpassword",
        &[("X-Ka-Agent", "1")],
    );
    assert_eq!(old.status, 200, "the old password must not sign in");
    let fresh = redeem(port, reset, "ana", "newpassword");
    assert_eq!(fresh.status, 303, "{}", fresh.body);

    // Export, purge (with the typed confirmation), and a missing group.
    // A fresh account gets its data tree on first use; the test stands in
    // for that use, so the export has something to archive.
    std::fs::create_dir_all(daemon.data.join("users/ana")).unwrap();
    let v = op(r#"{"op":"user_export","username":"ana"}"#);
    assert_eq!(v["ok"], serde_json::json!(true), "{v}");
    assert!(v["path"].as_str().is_some_and(|p| p.contains("ana")), "{v}");
    let v = op(r#"{"op":"user_purge","username":"ana","confirm":"nope"}"#);
    assert_eq!(
        v["error"],
        serde_json::json!("type the username to confirm"),
        "{v}"
    );
    let v = op(r#"{"op":"user_purge","username":"ana","confirm":"ana"}"#);
    assert_eq!(v["ok"], serde_json::json!(true), "{v}");
    let v = op(r#"{"op":"group_delete","name":"dev"}"#);
    assert_eq!(v["ok"], serde_json::json!(true), "{v}");
    let v = op(r#"{"op":"group_delete","name":"dev"}"#);
    assert_eq!(v["error"], serde_json::json!("no group named dev"), "{v}");

    // A member's session asks none of it; the panel shows what the token did.
    let member = fresh.cookie();
    assert_eq!(
        request_h(
            port,
            "POST",
            "/op",
            Some(&member),
            r#"{"op":"users"}"#,
            &[("X-Ka-Agent", "1")]
        )
        .status,
        404
    );
    let page = request(port, "GET", "/users", Some(&cookie), "");
    assert_eq!(page.status, 200, "{}", page.body);
    assert!(page.body.contains("ana"), "{}", page.body);

    daemon.child.kill().ok();
    daemon.child.wait().ok();
    let _ = std::fs::remove_dir_all(&root);
}

/// One `/v1/op` call with an admin token, asserted and parsed.
fn bearer_op(port: u16, secret: &str, body: &str) -> serde_json::Value {
    let resp = request_bearer(port, "POST", "/v1/op", secret, body);
    assert_eq!(resp.status, 200, "{body}: {}", resp.body);
    serde_json::from_str(&resp.body).unwrap_or_else(|e| panic!("{e}: {}", resp.body))
}

/// Knowledge and shared agents on the protocol: an admin token does what the
/// `/kb` and `/agents` pages do, and both pages show the same rows.
#[test]
fn an_admin_token_manages_knowledge_and_agents() {
    let root = temp_root("token-kb");
    let port = free_port();
    let mut daemon = spawn_daemon_extra(
        &root,
        port,
        "[[role]]\nname = \"member\"\nmode = \"readonly\"\nallow = [\"read\"]\n",
    );
    wait_web(port, Duration::from_secs(30));
    let cookie = login(&daemon);
    let (_, secret) = mint_token(&daemon, "operator", "admin");

    // The sharing group must exist before a KB names it.
    let v = bearer_op(
        port,
        &secret,
        r#"{"op":"group_save","name":"dev","models_allow":[],"models_default":"","members":[]}"#,
    );
    assert_eq!(v["ok"], serde_json::json!(true), "{v}");

    let v = bearer_op(
        port,
        &secret,
        r#"{"op":"kb_create","name":"handbook","display_name":"Team handbook","groups":["dev"]}"#,
    );
    assert_eq!(v["ok"], serde_json::json!(true), "{v}");
    let v = bearer_op(
        port,
        &secret,
        r##"{"op":"kb_put","kb":"handbook","path":"plan/q3.md","title":"Q3 plan","content":"# Q3\nplan text"}"##,
    );
    assert_eq!(v["ok"], serde_json::json!(true), "{v}");

    // What the knowledge page renders from.
    let v = bearer_op(port, &secret, r#"{"op":"knowledge"}"#);
    let kb = v["kbs"]
        .as_array()
        .and_then(|k| k.iter().find(|k| k["name"] == "handbook"))
        .unwrap_or_else(|| panic!("handbook in {v}"));
    assert_eq!(
        kb["display_name"],
        serde_json::json!("Team handbook"),
        "{kb}"
    );
    assert_eq!(kb["owner"], serde_json::json!("operator"), "{kb}");
    assert_eq!(kb["access"], serde_json::json!(["dev"]), "{kb}");
    assert_eq!(
        kb["docs"][0]["path"],
        serde_json::json!("plan/q3.md"),
        "{kb}"
    );
    assert_eq!(kb["docs"][0]["title"], serde_json::json!("Q3 plan"), "{kb}");
    assert_eq!(kb["docs"][0]["source"], serde_json::json!("upload"), "{kb}");
    let page = request(port, "GET", "/kb", Some(&cookie), "");
    assert_eq!(page.status, 200, "{}", page.body);
    assert!(page.body.contains("handbook"), "{}", page.body);
    assert!(page.body.contains("plan/q3.md"), "{}", page.body);

    let v = bearer_op(
        port,
        &secret,
        r#"{"op":"kb_access","kb":"handbook","groups":["dev","ops"]}"#,
    );
    assert_eq!(v["ok"], serde_json::json!(true), "{v}");
    let v = bearer_op(port, &secret, r#"{"op":"knowledge"}"#);
    assert_eq!(
        v["kbs"][0]["access"],
        serde_json::json!(["dev", "ops"]),
        "{v}"
    );

    // A shared agent: created, read, edited, deleted.
    let v = bearer_op(
        port,
        &secret,
        r#"{"op":"agent_create","name":"reviewer","persona":"You review.","model":"","skills":["review"],"kbs":["handbook"],"group":"dev"}"#,
    );
    assert_eq!(v["ok"], serde_json::json!(true), "{v}");
    let v = bearer_op(port, &secret, r#"{"op":"agents"}"#);
    let agent = v["agents"]
        .as_array()
        .and_then(|a| a.iter().find(|a| a["name"] == "reviewer"))
        .unwrap_or_else(|| panic!("reviewer in {v}"));
    assert_eq!(agent["level"], serde_json::json!("owner"), "{agent}");
    assert_eq!(
        agent["grants"],
        serde_json::json!(["dev=viewer"]),
        "{agent}"
    );
    assert_eq!(agent["can_edit"], serde_json::json!(true), "{agent}");
    assert_eq!(agent["can_delete"], serde_json::json!(true), "{agent}");
    let page = request(port, "GET", "/agents", Some(&cookie), "");
    assert_eq!(page.status, 200, "{}", page.body);
    assert!(page.body.contains("reviewer"), "{}", page.body);

    let v = bearer_op(
        port,
        &secret,
        r#"{"op":"agent_save","name":"reviewer","persona":"You review carefully.","model":"","skills":["review"],"kbs":[]}"#,
    );
    assert_eq!(v["ok"], serde_json::json!(true), "{v}");
    let v = bearer_op(port, &secret, r#"{"op":"agents"}"#);
    assert_eq!(
        v["agents"][0]["persona"],
        serde_json::json!("You review carefully."),
        "{v}"
    );
    let v = bearer_op(port, &secret, r#"{"op":"agent_delete","name":"reviewer"}"#);
    assert_eq!(v["ok"], serde_json::json!(true), "{v}");
    let v = bearer_op(port, &secret, r#"{"op":"agent_delete","name":"reviewer"}"#);
    assert_eq!(
        v["error"],
        serde_json::json!("only an owner can delete an agent"),
        "{v}"
    );

    // Documents and the KB itself.
    let v = bearer_op(
        port,
        &secret,
        r#"{"op":"kb_remove","kb":"handbook","path":"plan/q3.md"}"#,
    );
    assert_eq!(v["removed"], serde_json::json!("doc"), "{v}");
    let v = bearer_op(port, &secret, r#"{"op":"kb_remove","kb":"handbook"}"#);
    assert_eq!(v["removed"], serde_json::json!("kb"), "{v}");
    // The errors keep the page's wording.
    let v = bearer_op(
        port,
        &secret,
        r#"{"op":"kb_create","name":"Bad Name","groups":[]}"#,
    );
    assert_eq!(
        v["error"],
        serde_json::json!("kb name: lowercase word"),
        "{v}"
    );
    let v = bearer_op(
        port,
        &secret,
        r#"{"op":"kb_put","kb":"handbook","path":"","content":"x"}"#,
    );
    assert_eq!(
        v["error"],
        serde_json::json!("a document needs a path"),
        "{v}"
    );

    // A member's session asks none of it.
    let code = mint_invite(&daemon, "member");
    let redeemed = redeem(port, &code, "ana", "longpassword");
    assert_eq!(redeemed.status, 303, "{}", redeemed.body);
    let ana = redeemed.cookie();
    assert_eq!(
        request_h(
            port,
            "POST",
            "/op",
            Some(&ana),
            r#"{"op":"knowledge"}"#,
            &[("X-Ka-Agent", "1")]
        )
        .status,
        404
    );

    daemon.child.kill().ok();
    daemon.child.wait().ok();
    let _ = std::fs::remove_dir_all(&root);
}

/// The configuration on the protocol: an admin token reads the registry
/// view and saves validated values, and the panel shows the same file.
#[test]
fn an_admin_token_reads_and_writes_config() {
    let root = temp_root("token-config");
    let port = free_port();
    let mut daemon = spawn_daemon_extra(
        &root,
        port,
        "[[role]]\nname = \"member\"\nmode = \"readonly\"\nallow = [\"read\"]\n",
    );
    wait_web(port, Duration::from_secs(30));
    let cookie = login(&daemon);
    let (_, secret) = mint_token(&daemon, "operator", "admin");

    // The view the pages render from: every registered key, the raw file,
    // and the stamp a save must carry.
    let v = bearer_op(port, &secret, r#"{"op":"config"}"#);
    assert_eq!(v["ok"], serde_json::json!(true), "{v}");
    let cfg = &v["config"];
    let stamp = cfg["stamp"].as_str().expect("the stamp").to_string();
    let keys = cfg["keys"].as_array().expect("keys");
    let budget = keys
        .iter()
        .find(|k| k["path"] == "budgets.daily_usd")
        .unwrap_or_else(|| panic!("the budget key in {v}"));
    assert_eq!(
        budget["kind"],
        serde_json::json!({"kind": "float", "min": 0.0}),
        "{budget}"
    );
    assert_eq!(budget["web"], serde_json::json!(true), "{budget}");
    assert_eq!(budget["current"], serde_json::json!("—"), "{budget}");
    assert!(
        cfg["raw"].as_str().is_some_and(|r| r.contains("mode")),
        "{cfg}"
    );

    // A save through the token: validated, written, reloaded, reported.
    let set = serde_json::json!({
        "op": "config_set",
        "stamp": stamp,
        "values": {"budgets.daily_usd": 1.5},
    });
    let v = bearer_op(port, &secret, &set.to_string());
    assert_eq!(v["ok"], serde_json::json!(true), "{v}");
    assert_eq!(
        v["saved"]["applied"],
        serde_json::json!(["budgets.daily_usd = 1.5"]),
        "{v}"
    );
    assert_eq!(v["saved"]["unchanged"], serde_json::json!(false), "{v}");
    let current = |v: &serde_json::Value| {
        v["config"]["keys"]
            .as_array()
            .and_then(|k| k.iter().find(|k| k["path"] == "budgets.daily_usd"))
            .map(|k| k["current"].clone())
    };
    let v = bearer_op(port, &secret, r#"{"op":"config"}"#);
    assert_eq!(current(&v), Some(serde_json::json!("1.5")), "{v}");

    // Sending the same value back is not a change.
    let v = bearer_op(
        port,
        &secret,
        r#"{"op":"config_set","values":{"budgets.daily_usd":"1.5"}}"#,
    );
    assert_eq!(v["saved"]["unchanged"], serde_json::json!(true), "{v}");

    // A refused value writes nothing; a stale stamp writes nothing either.
    let v = bearer_op(
        port,
        &secret,
        r#"{"op":"config_set","values":{"budgets.daily_usd":"nope"}}"#,
    );
    assert_eq!(
        v["error"],
        serde_json::json!("refused, nothing was written: budgets.daily_usd: must be a number >= 0"),
        "{v}"
    );
    let v = bearer_op(
        port,
        &secret,
        r#"{"op":"config_set","stamp":"stale","values":{"budgets.daily_usd":"2"}}"#,
    );
    assert!(
        v["error"]
            .as_str()
            .is_some_and(|e| e.contains("the config changed since this page was loaded")),
        "{v}"
    );
    let v = bearer_op(
        port,
        &secret,
        r#"{"op":"config_set","values":{"nope":"x"}}"#,
    );
    assert_eq!(
        v["error"],
        serde_json::json!("refused, nothing was written: nope: not an editable key"),
        "{v}"
    );
    let v = bearer_op(port, &secret, r#"{"op":"config"}"#);
    assert_eq!(current(&v), Some(serde_json::json!("1.5")), "{v}");

    // The panel's own config page renders the same file.
    let page = request(port, "GET", "/config", Some(&cookie), "");
    assert_eq!(page.status, 200, "{}", page.body);
    assert!(page.body.contains("budgets.daily_usd"), "{}", page.body);

    // A member's session asks none of it.
    let code = mint_invite(&daemon, "member");
    let redeemed = redeem(port, &code, "ana", "longpassword");
    let ana = redeemed.cookie();
    assert_eq!(
        request_h(
            port,
            "POST",
            "/op",
            Some(&ana),
            r#"{"op":"config"}"#,
            &[("X-Ka-Agent", "1")]
        )
        .status,
        404
    );

    daemon.child.kill().ok();
    daemon.child.wait().ok();
    let _ = std::fs::remove_dir_all(&root);
}

/// The status and model surfaces a token reaches: the report the `/status`
/// page renders from, the registry view of `/models`, and the switches.
#[test]
fn an_admin_token_reads_status_and_switches_the_model() {
    let root = temp_root("token-models");
    let port = free_port();
    let mut daemon = spawn_daemon_extra(
        &root,
        port,
        "[[role]]\nname = \"member\"\nmode = \"readonly\"\nallow = [\"read\"]\n",
    );
    wait_web(port, Duration::from_secs(30));
    let cookie = login(&daemon);
    let (_, secret) = mint_token(&daemon, "operator", "admin");

    // The status view: the report plus the cards' extras.
    let v = bearer_op(port, &secret, r#"{"op":"status_view"}"#);
    assert_eq!(v["ok"], serde_json::json!(true), "{v}");
    let st = &v["status"];
    assert!(st["report"]["status"].is_string(), "{v}");
    assert!(st["role"].is_string(), "{v}");
    assert!(st["tools"].as_u64().is_some(), "{v}");
    assert!(st["channels"].is_array(), "{v}");
    assert!(st["worker_stderr"].is_array(), "{v}");
    assert!(st["model"].is_null() || st["model"].is_string(), "{v}");

    // The models view: what the page's pickers and catalog render from.
    let v = bearer_op(port, &secret, r#"{"op":"model"}"#);
    assert_eq!(v["ok"], serde_json::json!(true), "{v}");
    let m = &v["model"];
    let modes = m["modes"].as_array().expect("the mode choices");
    assert!(modes.iter().any(|m| m["name"] == "readonly"), "{v}");
    assert!(modes.iter().all(|m| m["description"].is_string()), "{v}");
    assert!(
        m["efforts"].as_array().is_some_and(|a| !a.is_empty()),
        "{v}"
    );
    assert!(m["key"]["state"].is_string(), "{v}");
    assert!(m["providers"].is_array(), "{v}");
    assert!(m["groups"].is_array(), "{v}");
    let persona = m["persona"].as_str().expect("the persona").to_string();

    // Switches apply to the session and show in the next read.
    let v = bearer_op(port, &secret, r#"{"op":"model_mode","mode":"readonly"}"#);
    assert_eq!(v["mode"], serde_json::json!("readonly"), "{v}");
    let v = bearer_op(port, &secret, r#"{"op":"status_view"}"#);
    assert_eq!(
        v["status"]["report"]["mode"],
        serde_json::json!("readonly"),
        "{v}"
    );
    let v = bearer_op(port, &secret, r#"{"op":"model_mode","mode":"allow"}"#);
    assert!(v["mode"].is_string(), "{v}");

    let v = bearer_op(port, &secret, r#"{"op":"model_effort","level":"low"}"#);
    assert!(
        v["ok"] == serde_json::json!(true) && v["reply"].is_string(),
        "{v}"
    );
    let v = bearer_op(port, &secret, r#"{"op":"model_effort","level":""}"#);
    assert_eq!(v["ok"], serde_json::json!(true), "{v}");

    // A model from the catalog switches the session and the config; a
    // selector the catalog does not know is refused.
    let v = bearer_op(
        port,
        &secret,
        r#"{"op":"model_set","selector":"anthropic/claude-sonnet-5"}"#,
    );
    assert_eq!(
        v["id"],
        serde_json::json!("anthropic/claude-sonnet-5"),
        "{v}"
    );
    let v = bearer_op(port, &secret, r#"{"op":"model"}"#);
    assert_eq!(
        v["model"]["model"],
        serde_json::json!("anthropic/claude-sonnet-5"),
        "{v}"
    );
    assert!(
        v["model"]["providers"].as_array().is_some_and(|ps| ps
            .iter()
            .any(|p| { p["name"] == "anthropic" && p["current"] == serde_json::json!(true) })),
        "{v}"
    );
    let v = bearer_op(
        port,
        &secret,
        r#"{"op":"model_set","selector":"nope/nope"}"#,
    );
    assert!(v["error"].is_string(), "{v}");

    // The persona round-trips and goes back.
    let v = bearer_op(
        port,
        &secret,
        r##"{"op":"persona_set","text":"# Token Bot\nBe exact."}"##,
    );
    assert_eq!(v["ok"], serde_json::json!(true), "{v}");
    let v = bearer_op(port, &secret, r#"{"op":"model"}"#);
    assert!(
        v["model"]["persona"]
            .as_str()
            .is_some_and(|p| p.contains("Token Bot")),
        "{v}"
    );
    let restore = serde_json::json!({"op": "persona_set", "text": persona});
    let v = bearer_op(port, &secret, &restore.to_string());
    assert_eq!(v["ok"], serde_json::json!(true), "{v}");

    // The panel's pages render the same values.
    let page = request(port, "GET", "/status", Some(&cookie), "");
    assert_eq!(page.status, 200, "{}", page.body);
    assert!(page.body.contains("role / tools"), "{}", page.body);
    let page = request(port, "GET", "/models", Some(&cookie), "");
    assert_eq!(page.status, 200, "{}", page.body);
    assert!(page.body.contains("Provider catalog"), "{}", page.body);

    daemon.child.kill().ok();
    daemon.child.wait().ok();
    let _ = std::fs::remove_dir_all(&root);
}

/// The live operator surfaces a token reaches: the queue, scheduled tasks
/// and approval cards.
#[test]
fn an_admin_token_works_the_queue_tasks_and_approvals() {
    let root = temp_root("token-live");
    let port = free_port();
    let mut daemon = spawn_daemon_extra(
        &root,
        port,
        "[[role]]\nname = \"member\"\nmode = \"readonly\"\nallow = [\"read\"]\n",
    );
    wait_web(port, Duration::from_secs(30));
    let cookie = login(&daemon);
    let (_, secret) = mint_token(&daemon, "operator", "admin");

    // The queue starts empty; clearing and removing are no-ops.
    let v = bearer_op(port, &secret, r#"{"op":"queue"}"#);
    assert!(v["queue"].as_array().is_some_and(|q| q.is_empty()), "{v}");
    let v = bearer_op(port, &secret, r#"{"op":"queue_clear"}"#);
    assert_eq!(v["cleared"], serde_json::json!(0), "{v}");
    let v = bearer_op(port, &secret, r#"{"op":"queue_remove","id":"nope"}"#);
    assert_eq!(v["removed"], serde_json::json!(false), "{v}");

    // A reminder through the chat's own parser, then snoozed and cancelled.
    let v = bearer_op(
        port,
        &secret,
        r#"{"op":"task_add","kind":"reminder","args":"30m call the bank"}"#,
    );
    assert_eq!(v["ok"], serde_json::json!(true), "{v}");
    let v = bearer_op(port, &secret, r#"{"op":"tasks"}"#);
    let row = v["tasks"]
        .as_array()
        .and_then(|tasks| {
            tasks.iter().find(|t| {
                t["title"]
                    .as_str()
                    .is_some_and(|t| t.contains("call the bank"))
            })
        })
        .unwrap_or_else(|| panic!("the reminder in {v}"));
    assert_eq!(row["kind"], serde_json::json!("reminder"), "{v}");
    assert_eq!(row["paused"], serde_json::json!(false), "{v}");
    let id = row["id"].as_str().expect("the reminder id").to_string();

    let snooze = serde_json::json!({"op": "task_snooze", "id": id, "when": "10m"});
    let v = bearer_op(port, &secret, &snooze.to_string());
    assert_eq!(v["outcome"], serde_json::json!("cancelled"), "{v}");
    let cancel = serde_json::json!({"op": "task_cancel", "id": id});
    let v = bearer_op(port, &secret, &cancel.to_string());
    assert_eq!(v["outcome"], serde_json::json!("cancelled"), "{v}");
    let v = bearer_op(port, &secret, r#"{"op":"tasks"}"#);
    assert!(
        v["tasks"]
            .as_array()
            .is_some_and(|tasks| tasks.iter().all(|t| t["id"] != serde_json::json!(id))),
        "{v}"
    );

    // No engine is blocked; an unknown ask and an unknown decision are
    // refused — nothing defaults to a denial.
    let v = bearer_op(port, &secret, r#"{"op":"approvals"}"#);
    assert!(
        v["approvals"].as_array().is_some_and(|a| a.is_empty()),
        "{v}"
    );
    let v = bearer_op(
        port,
        &secret,
        r#"{"op":"approval_decide","id":"nope","decision":"y"}"#,
    );
    assert!(v["error"].is_string(), "{v}");
    let v = bearer_op(
        port,
        &secret,
        r#"{"op":"approval_decide","id":"nope","decision":"maybe"}"#,
    );
    assert!(
        v["error"]
            .as_str()
            .is_some_and(|e| e.contains("use y, n or session")),
        "{v}"
    );

    // The panel's pages render the same tables.
    let page = request(port, "GET", "/tasks", Some(&cookie), "");
    assert_eq!(page.status, 200, "{}", page.body);
    assert!(page.body.contains("Scheduled"), "{}", page.body);
    for path in ["/queue", "/approvals"] {
        let page = request(port, "GET", path, Some(&cookie), "");
        assert_eq!(page.status, 200, "{path}: {}", page.body);
    }

    daemon.child.kill().ok();
    daemon.child.wait().ok();
    let _ = std::fs::remove_dir_all(&root);
}

/// The memory surfaces a token reaches: accept, propose, review, forget and
/// undo, all against the same store the panel shows.
#[test]
fn an_admin_token_reads_and_writes_memory() {
    let root = temp_root("token-memory");
    let port = free_port();
    let mut daemon = spawn_daemon_extra(
        &root,
        port,
        "[[role]]\nname = \"member\"\nmode = \"readonly\"\nallow = [\"read\"]\n",
    );
    wait_web(port, Duration::from_secs(30));
    let cookie = login(&daemon);
    let (_, secret) = mint_token(&daemon, "operator", "admin");

    let v = bearer_op(port, &secret, r#"{"op":"memory"}"#);
    assert_eq!(v["ok"], serde_json::json!(true), "{v}");
    assert!(
        v["memory"]["entries"]
            .as_array()
            .is_some_and(|e| e.is_empty()),
        "{v}"
    );

    // Accept one fact now; it is listed and compiled.
    let v = bearer_op(
        port,
        &secret,
        r#"{"op":"memory_remember","text":"the token remembers this fact"}"#,
    );
    assert_eq!(v["ok"], serde_json::json!(true), "{v}");
    assert!(
        v["reply"]
            .as_str()
            .is_some_and(|r| r.starts_with("remembered ")),
        "{v}"
    );
    let v = bearer_op(port, &secret, r#"{"op":"memory"}"#);
    let entry = v["memory"]["entries"]
        .as_array()
        .and_then(|entries| {
            entries
                .iter()
                .find(|e| e["text"] == serde_json::json!("the token remembers this fact"))
        })
        .unwrap_or_else(|| panic!("the accepted entry in {v}"));
    let entry_id = entry["id"].as_str().expect("the entry id").to_string();
    assert!(
        v["memory"]["compiled"]
            .as_str()
            .is_some_and(|c| c.contains("the token remembers this fact")),
        "{v}"
    );

    // Propose one: it lands in the review inbox, not in the entries.
    let v = bearer_op(
        port,
        &secret,
        r#"{"op":"memory_propose","text":"the token proposes this fact"}"#,
    );
    assert_eq!(v["ok"], serde_json::json!(true), "{v}");
    let v = bearer_op(port, &secret, r#"{"op":"memory"}"#);
    let candidate = v["memory"]["candidates"]
        .as_array()
        .and_then(|c| {
            c.iter()
                .find(|c| c["text"] == serde_json::json!("the token proposes this fact"))
        })
        .unwrap_or_else(|| panic!("the candidate in {v}"));
    let candidate_id = candidate["id"]
        .as_str()
        .expect("the candidate id")
        .to_string();

    // An unknown decision changes nothing; a rejection settles it.
    let bad =
        serde_json::json!({"op": "memory_candidate", "id": candidate_id, "decision": "maybe"});
    let v = bearer_op(port, &secret, &bad.to_string());
    assert!(
        v["error"]
            .as_str()
            .is_some_and(|e| e.contains("nothing was changed")),
        "{v}"
    );
    let reject = serde_json::json!({"op": "memory_candidate", "id": candidate_id, "decision": "n"});
    let v = bearer_op(port, &secret, &reject.to_string());
    assert_eq!(v["applied"], serde_json::json!(true), "{v}");
    let v = bearer_op(port, &secret, r#"{"op":"memory"}"#);
    assert!(
        v["memory"]["candidates"]
            .as_array()
            .is_some_and(|c| c.is_empty()),
        "{v}"
    );

    // Forgetting removes the entry; undoing the commit brings it back.
    let forget = serde_json::json!({"op": "memory_forget", "id": entry_id});
    let v = bearer_op(port, &secret, &forget.to_string());
    assert_eq!(v["removed"], serde_json::json!(true), "{v}");
    let v = bearer_op(port, &secret, r#"{"op":"memory"}"#);
    assert!(
        v["memory"]["entries"]
            .as_array()
            .is_some_and(|entries| entries.is_empty()),
        "{v}"
    );
    let v = bearer_op(port, &secret, r#"{"op":"memory_undo"}"#);
    assert!(
        v["reply"]
            .as_str()
            .is_some_and(|r| r.starts_with("reverted: ")),
        "{v}"
    );
    let v = bearer_op(port, &secret, r#"{"op":"memory"}"#);
    assert!(
        v["memory"]["entries"]
            .as_array()
            .is_some_and(|entries| entries
                .iter()
                .any(|e| e["text"] == serde_json::json!("the token remembers this fact"))),
        "{v}"
    );

    // The panel's page renders the same entries.
    let page = request(port, "GET", "/memory", Some(&cookie), "");
    assert_eq!(page.status, 200, "{}", page.body);
    assert!(
        page.body.contains("the token remembers this fact"),
        "{}",
        page.body
    );

    daemon.child.kill().ok();
    daemon.child.wait().ok();
    let _ = std::fs::remove_dir_all(&root);
}

/// The credentials and extension surfaces a token reaches: provider keys and
/// secrets (names only), MCP servers, the log tail and the skill library.
#[test]
fn an_admin_token_manages_credentials_and_extensions() {
    let root = temp_root("token-ext");
    let port = free_port();
    let mut daemon = spawn_daemon_extra(
        &root,
        port,
        "[[role]]\nname = \"member\"\nmode = \"readonly\"\nallow = [\"read\"]\n",
    );
    wait_web(port, Duration::from_secs(30));
    let cookie = login(&daemon);
    let (_, secret) = mint_token(&daemon, "operator", "admin");

    // Names only: no value ever comes back.
    let v = bearer_op(port, &secret, r#"{"op":"keys"}"#);
    assert_eq!(v["ok"], serde_json::json!(true), "{v}");
    assert!(v["keys"]["providers"].is_array(), "{v}");
    assert!(v["keys"]["secrets"].is_array(), "{v}");
    assert!(v["keys"]["model_key"]["state"].is_string(), "{v}");

    // A secret round-trips; bad names are refused.
    let v = bearer_op(
        port,
        &secret,
        r#"{"op":"keys_secret","name":"token-secret","value":"s3cret"}"#,
    );
    assert_eq!(
        v["reply"],
        serde_json::json!("secret token-secret set (0600)"),
        "{v}"
    );
    let v = bearer_op(port, &secret, r#"{"op":"keys"}"#);
    assert!(
        v["keys"]["secrets"]
            .as_array()
            .is_some_and(|s| s.iter().any(|n| n == "token-secret")),
        "{v}"
    );
    let v = bearer_op(
        port,
        &secret,
        r#"{"op":"keys_secret_rm","name":"token-secret"}"#,
    );
    assert_eq!(
        v["reply"],
        serde_json::json!("secret token-secret removed"),
        "{v}"
    );
    let v = bearer_op(
        port,
        &secret,
        r#"{"op":"keys_secret","name":"..","value":"x"}"#,
    );
    assert_eq!(v["error"], serde_json::json!("bad secret name"), "{v}");
    let v = bearer_op(
        port,
        &secret,
        r#"{"op":"keys_provider","name":"bad-name","value":"x"}"#,
    );
    assert_eq!(
        v["error"],
        serde_json::json!("bad key name (A-Z, 0-9, _)"),
        "{v}"
    );
    let v = bearer_op(
        port,
        &secret,
        r#"{"op":"keys_provider","name":"TOKEN_TEST_KEY","value":"abc"}"#,
    );
    assert_eq!(v["ok"], serde_json::json!(true), "{v}");
    let v = bearer_op(port, &secret, r#"{"op":"keys"}"#);
    assert!(
        v["keys"]["providers"]
            .as_array()
            .is_some_and(|p| p.iter().any(|n| n == "TOKEN_TEST_KEY")),
        "{v}"
    );

    // An MCP server round-trips through the config.
    let v = bearer_op(
        port,
        &secret,
        r#"{"op":"mcp_add","name":"token-mcp","kind":"stdio","command":"cat","env":"K=V"}"#,
    );
    assert_eq!(v["ok"], serde_json::json!(true), "{v}");
    let v = bearer_op(port, &secret, r#"{"op":"extensions"}"#);
    assert!(
        v["extensions"]["mcp"].as_array().is_some_and(|m| m
            .iter()
            .any(|m| m["name"] == "token-mcp" && m["transport"] == "stdio")),
        "{v}"
    );
    let v = bearer_op(port, &secret, r#"{"op":"mcp_rm","name":"token-mcp"}"#);
    assert_eq!(
        v["reply"],
        serde_json::json!("MCP server token-mcp removed"),
        "{v}"
    );

    // The log tail and the skill library.
    let v = bearer_op(port, &secret, r#"{"op":"logs"}"#);
    assert_eq!(v["ok"], serde_json::json!(true), "{v}");
    assert!(
        v["logs"]["path"]
            .as_str()
            .is_some_and(|p| p.ends_with("daemon.log")),
        "{v}"
    );
    assert!(v["logs"]["tail"].is_string(), "{v}");
    let v = bearer_op(port, &secret, r#"{"op":"skills"}"#);
    assert_eq!(v["ok"], serde_json::json!(true), "{v}");
    assert_eq!(v["skills"]["roles"][0], serde_json::json!("admin"), "{v}");
    assert!(v["skills"]["rows"].is_array(), "{v}");
    let v = bearer_op(
        port,
        &secret,
        r#"{"op":"skill_toggle","name":"nope","role":"ghost","enable":"1"}"#,
    );
    assert_eq!(v["error"], serde_json::json!("unknown role"), "{v}");

    // The baseline writes and clears through the config.
    let v = bearer_op(
        port,
        &secret,
        r#"{"op":"tools_disable","specs":"web,debug"}"#,
    );
    assert_eq!(
        v["reply"],
        serde_json::json!("tools.disable has 2 spec(s)"),
        "{v}"
    );
    let v = bearer_op(port, &secret, r#"{"op":"tools_disable","specs":""}"#);
    assert_eq!(
        v["reply"],
        serde_json::json!("tools.disable has 0 spec(s)"),
        "{v}"
    );

    // The panel's pages render the same tables.
    for (path, marker) in [
        ("/keys", "Keys &amp; secrets"),
        ("/extensions", "MCP servers"),
        ("/logs", "line(s)"),
        ("/skills", "Skills"),
    ] {
        let page = request(port, "GET", path, Some(&cookie), "");
        assert_eq!(page.status, 200, "{path}: {}", page.body);
        assert!(page.body.contains(marker), "{path}: {}", page.body);
    }

    daemon.child.kill().ok();
    daemon.child.wait().ok();
    let _ = std::fs::remove_dir_all(&root);
}

/// The authority surfaces a token reaches: scope grants, config roles and
/// linked identities.
#[test]
fn an_admin_token_manages_grants_roles_and_identities() {
    let root = temp_root("token-auth");
    let port = free_port();
    let mut daemon = spawn_daemon_extra(
        &root,
        port,
        "[[role]]\nname = \"member\"\nmode = \"readonly\"\nallow = [\"read\"]\n",
    );
    wait_web(port, Duration::from_secs(30));
    let cookie = login(&daemon);
    let (_, secret) = mint_token(&daemon, "operator", "admin");

    // A grant round-trips.
    let v = bearer_op(port, &secret, r#"{"op":"grants"}"#);
    assert!(v["grants"].as_array().is_some_and(|g| g.is_empty()), "{v}");
    let v = bearer_op(
        port,
        &secret,
        r#"{"op":"grant_add","scope":"http:get:example.com"}"#,
    );
    assert_eq!(v["ok"], serde_json::json!(true), "{v}");
    let v = bearer_op(port, &secret, r#"{"op":"grants"}"#);
    assert_eq!(
        v["grants"],
        serde_json::json!(["http:get:example.com"]),
        "{v}"
    );
    let v = bearer_op(
        port,
        &secret,
        r#"{"op":"grant_rm","scope":"http:get:example.com"}"#,
    );
    assert_eq!(v["ok"], serde_json::json!(true), "{v}");
    let v = bearer_op(port, &secret, r#"{"op":"grants"}"#);
    assert!(v["grants"].as_array().is_some_and(|g| g.is_empty()), "{v}");

    // A blank draft, then a role created from it.
    let v = bearer_op(port, &secret, r#"{"op":"role_edit"}"#);
    assert_eq!(v["role"]["editing"], serde_json::json!(false), "{v}");
    assert!(
        v["role"]["modes"].as_array().is_some_and(|m| !m.is_empty()),
        "{v}"
    );
    let v = bearer_op(
        port,
        &secret,
        r#"{"op":"role_save","name":"tokenrole","mode":"readonly","allow":"read","commands":"status"}"#,
    );
    assert!(
        v["reply"]
            .as_str()
            .is_some_and(|r| r.contains("role tokenrole saved")),
        "{v}"
    );
    let v = bearer_op(port, &secret, r#"{"op":"profiles"}"#);
    let role = v["profiles"]["roles"]
        .as_array()
        .and_then(|roles| roles.iter().find(|r| r["name"] == "tokenrole"))
        .unwrap_or_else(|| panic!("the role in {v}"));
    assert_eq!(role["mode"], serde_json::json!("readonly"), "{v}");
    assert_eq!(role["allow"], serde_json::json!(["read"]), "{v}");
    let v = bearer_op(port, &secret, r#"{"op":"role_edit","name":"tokenrole"}"#);
    assert_eq!(v["role"]["editing"], serde_json::json!(true), "{v}");
    assert_eq!(v["role"]["allow"], serde_json::json!(["read"]), "{v}");
    let v = bearer_op(
        port,
        &secret,
        r#"{"op":"role_save","original":"tokenrole","name":"tokenrole2"}"#,
    );
    assert!(
        v["error"]
            .as_str()
            .is_some_and(|e| e.contains("renaming a role is not supported")),
        "{v}"
    );

    // An identity links, changes role and unlinks; bad targets are refused.
    let v = bearer_op(
        port,
        &secret,
        r#"{"op":"identity_link","channel":"telegram","address":"12345","role":"member"}"#,
    );
    assert_eq!(
        v["reply"],
        serde_json::json!("linked telegram:12345 as role member"),
        "{v}"
    );
    let v = bearer_op(port, &secret, r#"{"op":"profiles"}"#);
    assert!(
        v["profiles"]["identities"].as_array().is_some_and(|ids| ids
            .iter()
            .any(|i| i["channel"] == "telegram" && i["address"] == "12345")),
        "{v}"
    );
    let v = bearer_op(
        port,
        &secret,
        r#"{"op":"identity_role","channel":"telegram","address":"12345","role":"admin"}"#,
    );
    assert_eq!(v["ok"], serde_json::json!(true), "{v}");
    let v = bearer_op(
        port,
        &secret,
        r#"{"op":"identity_link","channel":"telegram","address":"999","role":"ghost"}"#,
    );
    assert_eq!(
        v["error"],
        serde_json::json!("role is not defined in the config"),
        "{v}"
    );
    let v = bearer_op(
        port,
        &secret,
        r#"{"op":"identity_unlink","channel":"web","address":"operator"}"#,
    );
    assert!(
        v["error"]
            .as_str()
            .is_some_and(|e| e.contains("panel login")),
        "{v}"
    );
    let v = bearer_op(
        port,
        &secret,
        r#"{"op":"identity_unlink","channel":"telegram","address":"12345"}"#,
    );
    assert_eq!(
        v["reply"],
        serde_json::json!("unlinked telegram:12345"),
        "{v}"
    );
    let v = bearer_op(
        port,
        &secret,
        r#"{"op":"identity_unlink","channel":"telegram","address":"12345"}"#,
    );
    assert_eq!(v["error"], serde_json::json!("no such identity"), "{v}");

    // The role deletes once nothing references it.
    let v = bearer_op(port, &secret, r#"{"op":"role_delete","name":"tokenrole"}"#);
    assert_eq!(
        v["reply"],
        serde_json::json!("role tokenrole deleted"),
        "{v}"
    );
    let v = bearer_op(port, &secret, r#"{"op":"profiles"}"#);
    assert!(
        v["profiles"]["roles"]
            .as_array()
            .is_some_and(|roles| roles.iter().all(|r| r["name"] != "tokenrole")),
        "{v}"
    );

    // The panel's pages render the same tables.
    for (path, marker) in [
        ("/profiles", "linked identities"),
        ("/grants", "scope grants"),
    ] {
        let page = request(port, "GET", path, Some(&cookie), "");
        assert_eq!(page.status, 200, "{path}: {}", page.body);
        assert!(page.body.contains(marker), "{path}: {}", page.body);
    }

    daemon.child.kill().ok();
    daemon.child.wait().ok();
    let _ = std::fs::remove_dir_all(&root);
}

/// The panel's read views a token reaches: history (recent or searched),
/// usage, audit, intents, contacts and the live badge counts.
#[test]
fn an_admin_token_reads_the_panel_views() {
    let root = temp_root("token-views");
    let port = free_port();
    let mut daemon = spawn_daemon_extra(
        &root,
        port,
        "[[role]]\nname = \"member\"\nmode = \"readonly\"\nallow = [\"read\"]\n",
    );
    wait_web(port, Duration::from_secs(30));
    let cookie = login(&daemon);
    let (_, secret) = mint_token(&daemon, "operator", "admin");

    // An audited action, so `/audit` has a row to prove.
    let v = bearer_op(
        port,
        &secret,
        r#"{"op":"keys_secret","name":"viewsecret","value":"x"}"#,
    );
    assert_eq!(v["ok"], serde_json::json!(true), "{v}");
    let v = bearer_op(port, &secret, r#"{"op":"audit"}"#);
    let row = v["audit"]
        .as_array()
        .and_then(|rows| rows.iter().find(|r| r["subject"] == "viewsecret"))
        .unwrap_or_else(|| panic!("the audit row in {v}"));
    assert_eq!(row["action"], serde_json::json!("secret.set"), "{v}");
    assert!(row["seq"].is_string() && row["at"].is_string(), "{v}");

    let v = bearer_op(port, &secret, r#"{"op":"usage"}"#);
    assert_eq!(v["ok"], serde_json::json!(true), "{v}");
    assert!(
        v["usage"]["rows"].is_array() && v["usage"]["users"].is_array(),
        "{v}"
    );
    assert!(v["usage"]["today"].is_string(), "{v}");

    let v = bearer_op(port, &secret, r#"{"op":"intents"}"#);
    assert!(v["intents"].is_array(), "{v}");

    let v = bearer_op(port, &secret, r#"{"op":"contacts"}"#);
    assert!(
        v["contacts"]["linked"].is_array() && v["contacts"]["strangers"].is_array(),
        "{v}"
    );

    // No query: the recent turns; a query: the hits.
    let v = bearer_op(port, &secret, r#"{"op":"history_view"}"#);
    assert_eq!(v["history"]["query"], serde_json::Value::Null, "{v}");
    assert!(v["history"]["recent"].is_array(), "{v}");
    let v = bearer_op(
        port,
        &secret,
        r#"{"op":"history_view","q":"nothing-matches"}"#,
    );
    assert_eq!(
        v["history"]["query"],
        serde_json::json!("nothing-matches"),
        "{v}"
    );
    assert!(
        v["history"]["hits"]
            .as_array()
            .is_some_and(|h| h.is_empty()),
        "{v}"
    );

    let v = bearer_op(port, &secret, r#"{"op":"badges"}"#);
    assert!(v["badges"]["approvals"].is_number(), "{v}");
    assert!(v["badges"]["review"].is_number(), "{v}");
    assert!(v["badges"]["queued"].is_number(), "{v}");

    // The panel's read pages render the same data.
    for path in ["/usage", "/audit", "/intents", "/contacts", "/history"] {
        let page = request(port, "GET", path, Some(&cookie), "");
        assert_eq!(page.status, 200, "{path}: {}", page.body);
    }

    daemon.child.kill().ok();
    daemon.child.wait().ok();
    let _ = std::fs::remove_dir_all(&root);
}
