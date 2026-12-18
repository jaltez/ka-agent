//! Setup Telegram, Matrix and WhatsApp pairing sections. Split from
//! setup.rs (moves only).

use super::*;

impl Setup {
    /// `None` = no channel; the channel name that was configured.
    pub(super) async fn step_channels(&mut self) -> Result<Option<&'static str>, PromptError> {
        let wacli_binary = self
            .doc
            .get("whatsapp")
            .and_then(|w| w.get("binary"))
            .and_then(|v| v.as_str())
            .unwrap_or("wacli")
            .to_string();
        let wacli_on_path = ka_agent_channels::whatsapp::binary_on_path(&wacli_binary);
        let mut options = vec!["Telegram".to_string(), "Matrix".to_string()];
        if wacli_on_path {
            options.push("WhatsApp".to_string());
        }
        options.push("Not now".to_string());
        let not_now = options.len() - 1;
        match prompt::choice("Talk to Ka Agent from your phone?", &options, not_now)? {
            0 => {
                self.setup_telegram().await?;
                Ok(Some("telegram"))
            }
            1 => {
                self.setup_matrix().await?;
                Ok(Some("matrix"))
            }
            // WhatsApp: only offered when wacli is on PATH.
            i if wacli_on_path && i == 2 => {
                self.setup_whatsapp()?;
                Ok(Some("whatsapp"))
            }
            _ => Ok(None),
        }
    }

    /// Link the operator's own WhatsApp as a second device: wacli draws
    /// its QR on this terminal. Nothing is stored here but the choice;
    /// the write enables the channel, the greeting goes after it.
    pub(super) fn setup_whatsapp(&mut self) -> Result<(), PromptError> {
        println!(
            "WhatsApp links YOUR account as a second device (like WhatsApp Web). \
             Ka Agent answers only in your self-chat (Message yourself) — \
             every other chat stays yours alone: never answered, never read."
        );
        let cfg = ka_agent_core::DaemonConfig::load(&self.args.config).unwrap_or_default();
        let wacli_binary = self
            .doc
            .get("whatsapp")
            .and_then(|w| w.get("binary"))
            .and_then(|v| v.as_str())
            .unwrap_or("wacli")
            .to_string();
        let store_dir = ka_agent_channels::whatsapp::store_dir(&cfg, self.paths.root());
        println!(
            "wacli keeps a copy of your account's recent history under {} (0700).",
            store_dir.display()
        );
        if !self.args.yes && !prompt::yes_no("Link this device now?", true)? {
            return Ok(());
        }
        match crate::pair::wacli_link(&wacli_binary, &store_dir) {
            Ok(true) => {
                println!("✓ linked");
                self.whatsapp_linked = true;
            }
            Ok(false) => println!("✗ not linked — run `ka-agent pair whatsapp` later"),
            Err(e) => println!("✗ {e} — run `ka-agent pair whatsapp` later"),
        }
        Ok(())
    }

    pub(super) async fn setup_telegram(&mut self) -> Result<(), PromptError> {
        println!("In Telegram, open @BotFather → /newbot → copy the token it gives you.");
        loop {
            let token = prompt::secret("Bot token")?;
            let base = self
                .doc
                .get("telegram")
                .and_then(|t| t.get("api_base"))
                .and_then(|v| v.as_str())
                .unwrap_or("https://api.telegram.org")
                .to_string();
            match ka_agent_channels::telegram::telegram_get_me(&base, &token).await {
                Ok(username) => {
                    println!("✓ connected to @{username}");
                    self.telegram_token = Some(token);
                    self.telegram_user = Some(username);
                    return Ok(());
                }
                Err(e) => println!("✗ {e} — try again"),
            }
        }
    }

    pub(super) async fn setup_matrix(&mut self) -> Result<(), PromptError> {
        loop {
            let homeserver = prompt::text("Homeserver", Some("https://matrix.org"))?;
            let user = prompt::text("Bot account (e.g. @ka-bot:matrix.org)", None)?;
            let password = prompt::secret("Bot password (used once to log in; never stored)")?;
            match ka_agent_channels::matrix::login(&homeserver, &user, &password).await {
                Ok(_token) => {
                    self.matrix = Some((homeserver, user));
                    break;
                }
                Err(e) => {
                    println!("✗ login failed: {e}");
                    let fallback = vec![
                        "Enter the password again".to_string(),
                        "Paste an access token instead".to_string(),
                    ];
                    if prompt::choice("", &fallback, 0)? == 1 {
                        let _token = prompt::secret("Access token")?;
                        self.matrix = Some((homeserver, user));
                        break;
                    }
                }
            }
        }
        let operator = prompt::text("Your own Matrix id (e.g. @you:matrix.org)", None)?;
        self.matrix_operator = Some(operator);
        if let Some((_, bot)) = &self.matrix {
            println!("Invite {bot} to a room or DM it — it joins automatically.");
        }
        Ok(())
    }
}
