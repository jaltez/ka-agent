//! WhatsApp e2e against a fake `wacli` (a shell script): a signed
//! self-chat message becomes a turn and the reply is sent; another chat
//! never does; a bad signature is refused; the daemon's own echoed sends
//! are ignored; `logged_out` stops the channel; an abnormal sync exit is
//! restarted with backoff and stop kills the child tree. Messages enter
//! through the ingress exactly as the web route hands them over (the HTTP
//! lane itself: `ka-agent-web/tests/whatsapp_route.rs`).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use ka_agent_channels::whatsapp::{
    LOGGED_OUT, Verdict, WacliIngress, WhatsappChannel, WhatsappConfig, WhatsappSurface,
};
use ka_agent_channels::{Channel, MultiSurface};
use ka_agent_core::{DaemonConfig, Principal};
use ka_agent_port::WorkerPort;
use ka_agent_runtime::surface::Surface;
use ka_agent_runtime::{Envelope, Paths, Runtime};
use ka_agent_store::Store;
use serde_json::json;
use tokio::sync::watch;

const JID: &str = "15551234567@s.whatsapp.net";
static DIR_SEQ: AtomicU32 = AtomicU32::new(0);

#[test]
#[allow(non_snake_case)]
fn mock__worker() {
    if !std::env::args().any(|a| a == "__worker") {
        return;
    }
    let fallback = std::env::var_os("KA_DATA_DIR")
        .map(PathBuf::from)
        .map(|d| d.join("scenario.json"))
        .filter(|p| p.exists());
    let _ = ka_agent_port::run_worker(ka_agent_port::WorkerRun { scenario: fallback });
}

#[cfg(unix)]
fn scripted_port(root: &Path) -> WorkerPort {
    let wrapper = root.join("worker.sh");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nexec '{}' __worker\n",
            std::env::current_exe().unwrap().display()
        ),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    WorkerPort {
        binary: wrapper,
        scenario_override: Some(root.join("ka/scenario.json")),
    }
}

/// The fake wacli: `auth status --json` is linked; `sync --follow …`
/// records the webhook URL and secret, emits `connected`, and sleeps;
/// `send text … --json` appends to `<store>/sent.log` and answers
/// `sent:true` with `id: FAKE_<n>`. Test knobs are files in the store:
/// `crash-once` (the next sync exits 3), `logout` (sync reports
/// `logged_out` and exits).
#[cfg(unix)]
fn write_fake_wacli(dir: &Path) -> PathBuf {
    let path = dir.join("wacli");
    std::fs::write(
        &path,
        r#"#!/bin/sh
STORE="$2"
shift 2
CMD="$1"
shift
case "$CMD" in
  auth)
    if [ "$1" = "status" ]; then
      echo '{"success":true,"data":{"authenticated":true,"linked_jid":"15551234567@s.whatsapp.net","phone":"15551234567"}}'
    else
      echo "Authenticated. Messages stored: 0"
    fi
    ;;
  sync)
    URL=""; SECRET=""
    while [ $# -gt 0 ]; do
      case "$1" in
        --webhook) URL="$2"; shift 2 ;;
        --webhook-secret) SECRET="$2"; shift 2 ;;
        *) shift ;;
      esac
    done
    echo "$URL $SECRET" > "$STORE/fake-webhook"
    echo start >> "$STORE/starts"
    if [ -f "$STORE/crash-once" ]; then rm -f "$STORE/crash-once"; echo "boom" >&2; exit 3; fi
    echo '{"event":"connected","data":null}' >&2
    if [ -f "$STORE/logout" ]; then
      echo '{"event":"logged_out","data":{"reason":"remote logout"}}' >&2
      exit 0
    fi
    echo $$ > "$STORE/sync.pid"
    sleep 600 &
    echo $! > "$STORE/sleep.pid"
    wait
    ;;
  send)
    TO=""; MESSAGE=""
    while [ $# -gt 0 ]; do
      case "$1" in
        --to) TO="$2"; shift 2 ;;
        --message) MESSAGE="$2"; shift 2 ;;
        *) shift ;;
      esac
    done
    N=$(( $(cat "$STORE/sent.count" 2>/dev/null || echo 0) + 1 ))
    echo "$N" > "$STORE/sent.count"
    printf '%s\t%s\n' "$TO" "$MESSAGE" >> "$STORE/sent.log"
    echo "{\"success\":true,\"data\":{\"sent\":true,\"to\":\"$TO\",\"id\":\"FAKE_$N\"}}"
    ;;
  *)
    echo "fake wacli: unsupported command: $CMD" >&2
    exit 1
    ;;
esac
"#,
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    path
}

struct Stack {
    dir: PathBuf,
    wacli_store: PathBuf,
    store: Arc<Store>,
    runtime: Runtime,
    port: u16,
    shutdown: watch::Sender<bool>,
    handle: tokio::task::JoinHandle<()>,
    /// Every envelope the runtime emitted (the fan-out's recorder).
    emitted: Arc<RecSurface>,
    ingress: Arc<WacliIngress>,
}

#[cfg(unix)]
fn stack(tag: &str, knobs: &[&str]) -> Stack {
    let dir = std::env::temp_dir().join(format!(
        "ka-whatsapp-e2e-{tag}-{}-{}",
        std::process::id(),
        DIR_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("workspace")).unwrap();
    std::fs::create_dir_all(dir.join("ka")).unwrap();
    std::fs::write(
        dir.join("ka/scenario.json"),
        r#"{"steps": [{"text": "ok from the engine"}], "stop": "done", "cost_usd": 0.0, "tokens": 10}"#,
    )
    .unwrap();
    let wacli_store = dir.join("data/whatsapp");
    std::fs::create_dir_all(&wacli_store).unwrap();
    for knob in knobs {
        std::fs::write(wacli_store.join(knob), "").unwrap();
    }
    let wacli = write_fake_wacli(&dir);

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);

    let store = Arc::new(Store::open(&dir.join("state.db")).unwrap());
    let mut cfg = DaemonConfig::default();
    cfg.whatsapp.binary = wacli.to_string_lossy().into_owned();
    let ingress = WacliIngress::new();
    let surface = Arc::new(WhatsappSurface::new(
        &cfg.whatsapp.binary,
        &wacli_store,
        ingress.clone(),
    ));
    surface.set_store(Arc::clone(&store));
    let emitted = Arc::new(RecSurface::default());
    let surfaces: Arc<dyn Surface> = Arc::new(MultiSurface::new(vec![
        emitted.clone() as Arc<dyn Surface>,
        surface.clone(),
    ]));
    let runtime = Runtime::new(
        cfg.clone(),
        Paths::new(dir.clone()),
        Arc::clone(&store),
        scripted_port(&dir),
        surfaces,
    )
    .unwrap();
    let (shutdown, _) = watch::channel(false);
    let wcfg = WhatsappConfig {
        binary: cfg.whatsapp.binary.clone(),
        store: wacli_store.clone(),
        download_media: false,
        webhook_url: Some(format!("http://127.0.0.1:{port}/api/whatsapp/wacli")),
        secrets_dir: dir.join("secrets"),
    };
    let channel = WhatsappChannel::new(
        wcfg,
        runtime.clone(),
        Arc::clone(&store),
        surface,
        ingress.clone(),
    );
    let handle = tokio::spawn(channel.run(shutdown.subscribe()));
    Stack {
        dir,
        wacli_store,
        store,
        runtime,
        port,
        shutdown,
        handle,
        emitted,
        ingress,
    }
}

/// Records every envelope the runtime fans out.
#[derive(Default)]
struct RecSurface(std::sync::Mutex<Vec<Envelope>>);

impl Surface for RecSurface {
    fn emit(&self, env: &Envelope) {
        self.0.lock().unwrap().push(env.clone());
    }
}

/// Signal shutdown and wait for the channel task to return.
async fn stop_channel(stack: &mut Stack) {
    let _ = stack.shutdown.send(true);
    let handle = std::mem::replace(&mut stack.handle, tokio::spawn(async {}));
    let _ = tokio::time::timeout(Duration::from_secs(10), handle).await;
}

async fn stop(stack: &mut Stack) {
    stop_channel(stack).await;
    let _ = std::fs::remove_dir_all(&stack.dir);
}

/// The notices the channel put on the bus so far.
fn notices(stack: &Stack) -> Vec<String> {
    stack
        .emitted
        .0
        .lock()
        .unwrap()
        .iter()
        .filter_map(|env| match &env.ev {
            ka_agent_runtime::AgentEvent::Notice { text } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

async fn wait_for<F: FnMut() -> bool>(what: &str, mut f: F) {
    let deadline = Instant::now() + Duration::from_secs(45);
    while Instant::now() < deadline {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for {what}");
}

/// Wait `quiet`, then check nothing happened.
async fn assert_quiet<F: Fn() -> bool>(what: &str, quiet: Duration, f: F) {
    tokio::time::sleep(quiet).await;
    assert!(!f(), "{what}");
}

/// The webhook URL and secret the fake sync child recorded.
async fn webhook(stack: &Stack) -> (String, String) {
    let path = stack.wacli_store.join("fake-webhook");
    wait_for("the sync child to record the webhook", || path.exists()).await;
    let text = std::fs::read_to_string(&path).unwrap();
    let (url, secret) = text.trim().split_once(' ').unwrap();
    (url.to_string(), secret.to_string())
}

/// One webhook POST as the route hands it over: the body and the
/// signature header against the channel's ingress.
fn accept(stack: &Stack, body: &serde_json::Value, header: Option<String>) -> Verdict {
    stack
        .ingress
        .accept(&serde_json::to_vec(body).unwrap(), header.as_deref())
}

fn signed(secret: &str, body: &serde_json::Value) -> Option<String> {
    Some(ka_agent_channels::whatsapp::sign(
        secret,
        &serde_json::to_vec(body).unwrap(),
    ))
}

fn message(id: &str, chat: &str, text: &str, from_me: bool) -> serde_json::Value {
    json!({
        "Chat": chat,
        "ID": id,
        "SenderJID": JID,
        // wacli stamps RFC 3339 UTC; "now" keeps it inside the channel's
        // history cutoff.
        "Timestamp": jiff::Timestamp::now().to_string(),
        "FromMe": from_me,
        "Text": text,
        "ChatName": "Me",
        "Media": null,
        "ReplyToID": ""
    })
}

fn sent(stack: &Stack) -> Vec<String> {
    std::fs::read_to_string(stack.wacli_store.join("sent.log"))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

fn starts(stack: &Stack) -> usize {
    std::fs::read_to_string(stack.wacli_store.join("starts"))
        .unwrap_or_default()
        .lines()
        .count()
}

fn health(stack: &Stack) -> Option<ka_agent_runtime::status::ChannelHealth> {
    stack
        .runtime
        .status_report_for(&Principal::operator())
        .unwrap()
        .channels
        .into_iter()
        .find(|c| c.channel == "whatsapp")
}

#[cfg(unix)]
fn alive(pid_file: &Path) -> bool {
    let Ok(pid) = std::fs::read_to_string(pid_file) else {
        return false;
    };
    std::process::Command::new("/bin/kill")
        .args(["-0", pid.trim()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(unix)]
mod cases {
    use super::*;

    #[tokio::test(flavor = "multi_thread")]
    async fn a_signed_self_chat_message_becomes_a_turn_and_the_reply_is_sent() {
        let mut stack = stack("turn", &[]);
        let (url, secret) = webhook(&stack).await;
        assert_eq!(
            url,
            format!("http://127.0.0.1:{}/api/whatsapp/wacli", stack.port)
        );
        assert_eq!(secret.len(), 64);
        // The secret lives in the secret store, 0600, never in a config.
        let file = stack.dir.join("secrets/wacli.webhook");
        assert_eq!(std::fs::read_to_string(&file).unwrap().trim(), secret);
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                std::fs::metadata(&stack.wacli_store)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
        }
        let msg = message("M1", JID, "hello from my phone", true);
        assert_eq!(
            accept(&stack, &msg, signed(&secret, &msg)),
            Verdict::Accepted
        );
        wait_for("the reply in sent.log", || {
            sent(&stack)
                .iter()
                .any(|l| l.contains("ok from the engine"))
        })
        .await;
        assert!(sent(&stack)[0].starts_with(JID));

        // A media message: caption plus metadata is the turn (the fake
        // keeps no bytes, so the attachment is reported unread).
        let mut media = message("M2", JID, "", false);
        media["Media"] = json!({
            "Type": "image", "Caption": "look at this", "Filename": "cat.png",
            "MimeType": "image/png", "FileLength": 2048
        });
        assert_eq!(
            accept(&stack, &media, signed(&secret, &media)),
            Verdict::Accepted
        );
        wait_for("the second reply", || sent(&stack).len() >= 2).await;
        assert_eq!(health(&stack).unwrap().last_error, None);
        stop(&mut stack).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn another_chat_is_dropped_without_a_turn_or_a_send() {
        let mut stack = stack("other", &[]);
        let (url, secret) = webhook(&stack).await;
        assert!(url.starts_with("http://127.0.0.1:") && url.ends_with("/api/whatsapp/wacli"));
        for (id, chat) in [
            ("X1", "2015550100@s.whatsapp.net"),
            ("X2", "120363000000000000@g.us"),
        ] {
            let msg = message(id, chat, "hi there, stranger", false);
            assert_eq!(
                accept(&stack, &msg, signed(&secret, &msg)),
                Verdict::Dropped
            );
        }
        let before = sent(&stack).len();
        assert_quiet("no send for another chat", Duration::from_secs(3), || {
            sent(&stack).len() > before
        })
        .await;
        // The channel is fine: a self-chat message still turns.
        let msg = message("M3", JID, "and me?", false);
        assert_eq!(
            accept(&stack, &msg, signed(&secret, &msg)),
            Verdict::Accepted
        );
        wait_for("the reply", || {
            sent(&stack)[before..].iter().any(|l| l.contains("engine"))
        })
        .await;
        stop(&mut stack).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_bad_signature_is_refused_and_starts_no_turn() {
        let mut stack = stack("sig", &[]);
        let (url, _) = webhook(&stack).await;
        assert!(url.starts_with("http://127.0.0.1:") && url.ends_with("/api/whatsapp/wacli"));
        let msg = message("M1", JID, "spoofed", false);
        assert_eq!(accept(&stack, &msg, None), Verdict::Unauthorized);
        assert_eq!(
            accept(&stack, &msg, Some("sha256=00".repeat(32))),
            Verdict::Unauthorized
        );
        assert_eq!(
            accept(
                &stack,
                &msg,
                Some(ka_agent_channels::whatsapp::sign(
                    "wrong-secret",
                    &serde_json::to_vec(&msg).unwrap()
                ))
            ),
            Verdict::Unauthorized
        );
        assert_quiet(
            "no turn without a signature",
            Duration::from_secs(3),
            || !sent(&stack).is_empty(),
        )
        .await;
        stop(&mut stack).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn echoed_send_ids_and_duplicates_are_ignored() {
        let mut stack = stack("echo", &[]);
        let (url, secret) = webhook(&stack).await;
        assert!(url.starts_with("http://127.0.0.1:") && url.ends_with("/api/whatsapp/wacli"));
        let msg = message("M1", JID, "first", false);
        assert_eq!(
            accept(&stack, &msg, signed(&secret, &msg)),
            Verdict::Accepted
        );
        wait_for("the reply (FAKE_1)", || {
            sent(&stack).iter().any(|l| l.contains("engine"))
        })
        .await;
        let before = sent(&stack).len();
        // The sync echoes the daemon's own send back as a FromMe message.
        let echo = message("FAKE_1", JID, "ok from the engine", true);
        assert_eq!(
            accept(&stack, &echo, signed(&secret, &echo)),
            Verdict::Duplicate
        );
        // The same inbound id delivered twice is one turn.
        assert_eq!(
            accept(&stack, &msg, signed(&secret, &msg)),
            Verdict::Duplicate
        );
        assert_quiet(
            "no turn for an echo or a duplicate",
            Duration::from_secs(3),
            || sent(&stack).len() > before,
        )
        .await;
        stop(&mut stack).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn logged_out_stops_the_channel_and_sets_the_status() {
        let mut stack = stack("logout", &["logout"]);
        wait_for("the channel to stop after logged_out", || {
            stack.handle.is_finished()
        })
        .await;
        let health = health(&stack).expect("whatsapp health row");
        assert_eq!(health.last_error.as_deref(), Some(LOGGED_OUT));
        wait_for("the logged-out notice", || {
            notices(&stack).iter().any(|n| n.contains(LOGGED_OUT))
        })
        .await;
        assert_eq!(notices(&stack).len(), 1, "exactly one notice");
        assert_eq!(starts(&stack), 1, "logged_out is not restarted");
        assert!(!alive(&stack.wacli_store.join("sync.pid")));
        assert_eq!(
            stack
                .store
                .meta_get("whatsapp.sync_pid")
                .ok()
                .flatten()
                .as_deref(),
            Some("")
        );
        stop(&mut stack).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_sync_child_restarts_with_backoff_and_is_killed_on_stop() {
        let mut stack = stack("restart", &["crash-once"]);
        // The first child exits 3 at once; the second starts after the
        // backoff and reports connected.
        wait_for("the second sync start", || starts(&stack) >= 2).await;
        let (url, secret) = webhook(&stack).await;
        assert!(url.starts_with("http://127.0.0.1:") && url.ends_with("/api/whatsapp/wacli"));
        assert_eq!(health(&stack).unwrap().last_error, None);
        let msg = message("M1", JID, "still there?", false);
        assert_eq!(
            accept(&stack, &msg, signed(&secret, &msg)),
            Verdict::Accepted
        );
        wait_for("the reply after the restart", || {
            sent(&stack).iter().any(|l| l.contains("engine"))
        })
        .await;

        let sync_pid = stack.wacli_store.join("sync.pid");
        let sleep_pid = stack.wacli_store.join("sleep.pid");
        assert!(alive(&sync_pid) && alive(&sleep_pid), "the child tree runs");
        let started = Instant::now();
        stop_channel(&mut stack).await;
        assert!(started.elapsed() < Duration::from_secs(8));
        assert!(!alive(&sync_pid), "the sync child is killed");
        assert!(!alive(&sleep_pid), "its process tree is killed");
        assert_eq!(
            stack
                .store
                .meta_get("whatsapp.sync_pid")
                .ok()
                .flatten()
                .as_deref(),
            Some("")
        );
        // Nothing is accepted once the channel is down.
        assert_eq!(
            accept(&stack, &msg, signed(&secret, &msg)),
            Verdict::NotReady
        );
        let _ = std::fs::remove_dir_all(&stack.dir);
    }
}
