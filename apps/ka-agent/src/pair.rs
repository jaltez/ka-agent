//! `ka-agent pair <telegram|matrix|whatsapp>`: issue a one-time pairing
//! code and wait for the operator's message from their phone; WhatsApp
//! links the device through wacli's own QR instead (no code, one
//! identity: the operator's self-chat).

use std::path::PathBuf;
use std::time::Duration;

use ka_agent_runtime::paths::Paths;
use ka_agent_store::Store;

use crate::admin;

#[derive(Debug, thiserror::Error)]
pub enum PairError {
    #[error("unknown channel {0:?} — use telegram, matrix or whatsapp")]
    UnknownChannel(String),
    #[error("{0} is not enabled — run `ka-agent setup {0}` first")]
    NotEnabled(String),
    #[error("start the daemon first (`ka-agent service install` or `ka-agent run`)")]
    NoDaemon,
    #[error("{0}")]
    Other(String),
}

/// `ka-agent pair whatsapp`: run `wacli auth` on the terminal (wacli
/// draws its QR; the operator scans it under Linked devices), ask before
/// writing `whatsapp.enabled = true`, then greet the self-chat.
fn pair_whatsapp(
    config: PathBuf,
    role: Option<String>,
) -> Result<std::process::ExitCode, PairError> {
    if role
        .as_deref()
        .is_some_and(|r| r != ka_agent_core::ADMIN_ROLE)
    {
        return Err(PairError::Other(format!(
            "whatsapp has one identity, the operator — --role {role:?} does not apply"
        )));
    }
    let cfg = ka_agent_core::DaemonConfig::load(&config)
        .map_err(|e| PairError::Other(format!("{}: {e}", config.display())))?;
    let paths = Paths::new(Paths::default_root());
    let store_dir = ka_agent_channels::whatsapp::store_dir(&cfg, paths.root());
    let linked = match wacli_link(&cfg.whatsapp.binary, &store_dir) {
        Ok(linked) => linked,
        Err(e) => return Err(PairError::Other(e)),
    };
    if !linked {
        println!("linking did not complete — run `ka-agent pair whatsapp` again");
        return Ok(std::process::ExitCode::FAILURE);
    }
    if !cfg.whatsapp.enabled {
        println!();
        println!(
            "Ka Agent answers only in your own self-chat (Message yourself); \
             every other chat stays unread."
        );
        if !confirm("Enable the WhatsApp channel (whatsapp.enabled = true)?")? {
            println!(
                "nothing was written — `ka-agent config set whatsapp.enabled true` turns it on later"
            );
            return Ok(std::process::ExitCode::SUCCESS);
        }
        ka_agent_core::config_file::set(&config, "whatsapp.enabled", "true")
            .map_err(|e| PairError::Other(e.to_string()))?;
    }
    let greeted = wacli_greet(&cfg.whatsapp.binary, &store_dir);
    match greeted {
        Ok(jid) => println!("✓ linked as {jid} — Ka Agent said hello in your self-chat"),
        Err(e) => println!("✓ linked, but the greeting did not go out: {e}"),
    }
    println!("restart the agent to start the channel: ka-agent service restart");
    Ok(std::process::ExitCode::SUCCESS)
}

/// Run `wacli --store DIR auth` with the terminal passed through (wacli
/// draws its own QR; the operator scans it under Linked devices) and wait
/// for it. `Ok(false)`: it exited without linking (the operator may have
/// closed the QR). A missing binary names the install.
pub(crate) fn wacli_link(binary: &str, store_dir: &std::path::Path) -> Result<bool, String> {
    let mut cmd = std::process::Command::new(binary);
    cmd.arg("--store")
        .arg(store_dir)
        .arg("auth")
        .stdin(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::inherit())
        .stderr(std::process::Stdio::inherit());
    println!(
        "On your phone: WhatsApp → Settings → Linked devices → Link a device, \
         then scan the QR code wacli draws here."
    );
    let mut child = cmd.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            format!(
                "{binary} not found — install it: {} (or set whatsapp.binary)",
                ka_agent_channels::whatsapp::INSTALL_URL
            )
        } else {
            format!("cannot start {binary}: {e}")
        }
    })?;
    let status = child
        .wait()
        .map_err(|e| format!("waiting for wacli auth: {e}"))?;
    if !status.success() {
        println!("wacli auth exited {status}");
    }
    Ok(status.success())
}

/// One greeting to the self-chat, so the operator sees where the
/// assistant lives. `Ok(jid)` once sent.
pub(crate) fn wacli_greet(binary: &str, store_dir: &std::path::Path) -> Result<String, String> {
    let client = ka_agent_channels::whatsapp::WacliClient::new(binary, store_dir);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    rt.block_on(async {
        let status = client.auth_status().await?;
        let jid = status
            .linked_jid
            .filter(|_| status.authenticated)
            .ok_or_else(|| ka_agent_channels::whatsapp::NOT_LINKED.to_string())?;
        client
            .send_text(&jid, ka_agent_channels::whatsapp::GREETING)
            .await?;
        Ok(jid)
    })
}

/// A yes/no question on the terminal; Enter is yes.
fn confirm(question: &str) -> Result<bool, PairError> {
    println!("{question} [Y/n]");
    let mut line = String::new();
    match std::io::stdin().read_line(&mut line) {
        Ok(0) | Err(_) => Ok(true),
        Ok(_) => {
            let v = line.trim().to_ascii_lowercase();
            Ok(!(v == "n" || v == "no"))
        }
    }
}

pub fn pair(channel: String, config: PathBuf, role: Option<String>) -> std::process::ExitCode {
    match run(channel, config, role) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("ka-agent: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}

fn run(
    channel: String,
    config: PathBuf,
    role: Option<String>,
) -> Result<std::process::ExitCode, PairError> {
    if channel == "whatsapp" {
        return pair_whatsapp(config, role);
    }
    if !matches!(channel.as_str(), "telegram" | "matrix") {
        return Err(PairError::UnknownChannel(channel));
    }
    let cfg = ka_agent_core::DaemonConfig::load(&config)
        .map_err(|_| PairError::NotEnabled(channel.clone()))?;
    let role = role.unwrap_or_else(|| ka_agent_core::ADMIN_ROLE.to_string());
    if role != ka_agent_core::ADMIN_ROLE && !cfg.roles.iter().any(|r| r.name == role) {
        return Err(PairError::UnknownChannel(format!(
            "role {role:?} (define [[role]] name = {role:?} in {} first)",
            config.display()
        )));
    }
    let enabled = match channel.as_str() {
        "telegram" => cfg.telegram.enabled,
        _ => cfg.matrix.enabled,
    };
    if !enabled {
        return Err(PairError::NotEnabled(channel.clone()));
    }
    let paths = Paths::new(Paths::default_root());
    let store = Store::open(&paths.state_db()).map_err(|_| PairError::NoDaemon)?;
    let code = ka_agent_channels::pairing::issue_for_role(&store, &channel, Some(&role))
        .map_err(|e| PairError::NotEnabled(format!("{channel} ({e})")))?;
    let telegram_link = if channel == "telegram" {
        telegram_deep_link(&cfg, &paths, &code)
    } else {
        None
    };
    if channel == "telegram" && !admin::is_running(&paths) {
        // Standalone wait: talk to Bot API directly, no daemon needed.
        let base = cfg.telegram.api_base().to_string();
        let token = ka_agent_core::secret::resolve(
            cfg.telegram
                .token_secret
                .as_deref()
                .unwrap_or("telegram.bot_token"),
            &paths.root().join("secrets"),
        )
        .map_err(|_| PairError::NotEnabled("telegram (no bot token resolved)".into()))?;
        print_pair_instructions(&code, telegram_link.as_deref());
        match standalone_wait(&base, &token, &store) {
            Ok((uid, name)) => {
                println!("✓ paired {uid}:{name}");
                return Ok(std::process::ExitCode::SUCCESS);
            }
            Err(e) => {
                println!("code expired — run `ka-agent pair telegram` again ({e})");
                return Ok(std::process::ExitCode::FAILURE);
            }
        }
    }
    if !admin::is_running(&paths) {
        return Err(PairError::NoDaemon);
    }
    print_pair_instructions(&code, telegram_link.as_deref());
    // The running daemon redeems the code; watch for the new identity row.
    let deadline = std::time::Instant::now() + Duration::from_secs(600);
    while std::time::Instant::now() < deadline {
        if let Ok(rows) = store.list_identities()
            && rows.iter().any(|r| r.channel == channel)
        {
            let address = rows
                .iter()
                .find(|r| r.channel == channel)
                .map(|r| r.address.clone())
                .unwrap_or_default();
            println!("✓ paired {channel}:{address}");
            return Ok(std::process::ExitCode::SUCCESS);
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    println!("code expired — run `ka-agent pair {channel}` again");
    Ok(std::process::ExitCode::FAILURE)
}

/// The `t.me/<bot>?start=<code>` deep link, when the bot's username can
/// be resolved: pairing from the phone is one tap instead of a copied
/// code. `None` (token or `getMe` unavailable) just omits the link.
fn telegram_deep_link(
    cfg: &ka_agent_core::DaemonConfig,
    paths: &Paths,
    code: &str,
) -> Option<String> {
    let base = cfg.telegram.api_base().to_string();
    let token = ka_agent_core::secret::resolve(
        cfg.telegram
            .token_secret
            .as_deref()
            .unwrap_or("telegram.bot_token"),
        &paths.root().join("secrets"),
    )
    .ok()?;
    let user = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?
        .block_on(ka_agent_channels::telegram::telegram_get_me(&base, &token))
        .ok()?;
    Some(format!("https://t.me/{user}?start={code}"))
}

fn print_pair_instructions(code: &str, deep_link: Option<&str>) {
    println!("Send this to your bot within 10 minutes:  /pair {code}");
    if let Some(link) = deep_link {
        println!("Or tap the deep link:  {link}");
    }
}

/// The standalone telegram wait on the caller's runtime (main runs `pair`
/// on a current-thread runtime when the daemon is not running).
fn standalone_wait(base: &str, token: &str, store: &Store) -> Result<(i64, String), String> {
    // Called from `run`, which may be sync; run on a tiny throwaway runtime.
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?
        .block_on(ka_agent_channels::pairing::wait_telegram_standalone(
            base,
            token,
            store,
            Duration::from_secs(600),
        ))
}
