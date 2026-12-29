//! Telegram channel e2e against the in-process fake Bot API server. The
//! full engine path (WorkerPort) is covered by app-level e2e; here only
//! routing + surface behavior is exercised.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use ka_agent_channels::fake::{FakeBotServer, FakeSpeechServer};
use ka_agent_channels::telegram::AuthFailure;
use ka_agent_channels::{TelegramChannel, TelegramConfig, TelegramSurface};
use ka_agent_core::DaemonConfig;
use ka_agent_core::config::Telegram as TelegramSettings;
use ka_agent_port::WorkerPort;
use ka_agent_runtime::Envelope;
use ka_agent_runtime::event::AgentEvent;
use ka_agent_runtime::surface::Surface;
use serde_json::json;

/// A numbered envelope (seqs only matter to the bus, not the surface).
fn env(seq: u64, ev: AgentEvent) -> Envelope {
    Envelope::new(seq, ev)
}

fn finished(seq: u64) -> Envelope {
    env(
        seq,
        AgentEvent::TurnFinished {
            stop: "done".into(),
            cost_usd: 0.0,
            tokens: 0,
            ms: 0,
            text: String::new(),
        },
    )
}
use ka_agent_runtime::{Paths, Runtime};
use ka_agent_store::Store;
use tokio::sync::watch;

static DIR_SEQ: AtomicU32 = AtomicU32::new(0);

fn temp_dir() -> std::path::PathBuf {
    std::env::temp_dir().join(format!(
        "ka-ch-tg-{}-{}",
        std::process::id(),
        DIR_SEQ.fetch_add(1, Ordering::Relaxed)
    ))
}

struct Stack {
    server: FakeBotServer,
    db_path: std::path::PathBuf,
    store: Arc<Store>,
    runtime: Runtime,
    /// The surface the runtime holds — emitting here reaches the same
    /// tracked-message state the channel's `/cleanup` drains.
    surface: Arc<TelegramSurface>,
    shutdown: watch::Sender<bool>,
    handle: tokio::task::JoinHandle<Result<(), AuthFailure>>,
}

async fn spawn_channel(allow: Vec<i64>, token: &str) -> Stack {
    let (server, base) = FakeBotServer::spawn();
    let dir = temp_dir();
    let db_path = dir.join("state.db");
    std::fs::create_dir_all(&dir).unwrap();
    let store = Arc::new(Store::open(&db_path).unwrap());
    // The gate reads the identities table (§8.1): link what the caller
    // allows, exactly as the CLI would.
    for uid in &allow {
        store
            .link_identity("telegram", &uid.to_string(), "test")
            .unwrap();
    }
    spawn_on(server, base, db_path, store, allow, token, None)
}

/// Channel + runtime over an existing store and fake server; the surface
/// starts from `initial_chat` exactly as the daemon passes the meta value.
fn spawn_on(
    server: FakeBotServer,
    base: String,
    db_path: std::path::PathBuf,
    store: Arc<Store>,
    allow: Vec<i64>,
    token: &str,
    initial_chat: Option<i64>,
) -> Stack {
    let dir = db_path.parent().unwrap().to_path_buf();
    let surface = Arc::new(TelegramSurface::new(
        base.clone(),
        token.to_string(),
        initial_chat,
        None,
    ));
    let cfg = DaemonConfig {
        workspace: dir.clone(),
        telegram: TelegramSettings {
            enabled: true,
            token_secret: None,
            allow_user_ids: allow,
            api_base: Some(base),
            ..TelegramSettings::default()
        },
        ..DaemonConfig::default()
    };
    let runtime = Runtime::new(
        cfg.clone(),
        Paths::new(dir),
        Arc::clone(&store),
        WorkerPort::default(),
        Arc::clone(&surface) as Arc<dyn Surface>,
    )
    .unwrap();
    let channel = TelegramChannel::new(
        TelegramConfig::from_config(&cfg, token.to_string()),
        runtime.clone(),
        Arc::clone(&store),
    );
    let (shutdown, rx) = watch::channel(false);
    let handle = tokio::spawn(channel.run(rx));
    Stack {
        server,
        db_path,
        store,
        runtime,
        surface,
        shutdown,
        handle,
    }
}

async fn stop(stack: &mut Stack) {
    stack.shutdown.send(true).unwrap();
    let handle = std::mem::replace(&mut stack.handle, tokio::spawn(async { Ok(()) }));
    let stopped = tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .unwrap()
        .unwrap();
    assert!(
        stopped.is_ok(),
        "the poller stopped on its own: {stopped:?}"
    );
}

fn audit_actions(db_path: &std::path::Path) -> Vec<(String, String)> {
    let conn = rusqlite::Connection::open(db_path).unwrap();
    let mut stmt = conn.prepare("SELECT action, actor FROM audit").unwrap();
    stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn allowlist_rejects_and_audits() {
    let mut stack = spawn_channel(vec![42], "tok-allow").await;
    // unauthorized user: no reply, but an audit row
    stack
        .server
        .push_text_message(1, 7, 43, "hello there general");
    // authorized user follows up
    stack.server.push_text_message(2, 7, 42, "/status");
    let status = stack
        .server
        .await_capture(
            |c| {
                c.method == "sendMessage"
                    && c.body["text"].as_str().unwrap_or("").contains("session")
            },
            Duration::from_secs(5),
        )
        .expect("status message sent");
    assert_eq!(status.body["chat_id"].as_i64(), Some(7));
    let leaked = stack.server.captured().into_iter().any(|c| {
        c.method == "sendMessage" && c.body["text"].as_str().unwrap_or("").contains("hello")
    });
    assert!(!leaked, "unauthorized text must never be echoed");
    let rows = audit_actions(&stack.db_path);
    assert!(
        rows.iter()
            .any(|(action, actor)| action == "telegram.unauthorized" && actor == "telegram:43"),
        "audit must record the unauthorized attempt, got {rows:?}"
    );
    stop(&mut stack).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn commands_route_locally() {
    let mut stack = spawn_channel(vec![42], "tok-cmd").await;
    stack.server.push_text_message(1, 5, 42, "/help");
    stack.server.push_text_message(2, 5, 42, "/status");
    stack.server.push_text_message(3, 5, 42, "/frobnicate");
    let help = stack
        .server
        .await_capture(
            |c| {
                c.method == "sendMessage" && c.body["text"].as_str().unwrap_or("").contains("/help")
            },
            Duration::from_secs(5),
        )
        .expect("help sent");
    assert!(help.body["text"].as_str().unwrap_or("").contains("/status"));
    let unknown = stack
        .server
        .await_capture(
            |c| {
                c.method == "sendMessage"
                    && c.body["text"]
                        .as_str()
                        .unwrap_or("")
                        .starts_with("unknown command /frobnicate")
            },
            Duration::from_secs(5),
        )
        .expect("unknown command answered locally");
    assert!(unknown.body["text"].as_str().is_some());
    tokio::time::sleep(Duration::from_millis(300)).await;
    let session = stack.runtime.session_id_for(&op()).unwrap();
    assert!(
        stack
            .store
            .latest_turns_for_session(&session, 1, 0)
            .unwrap()
            .is_empty()
    );
    assert_eq!(stack.store.queue_len(&session).unwrap(), 0);
    stop(&mut stack).await;
}

/// M7: a Telegram deep link (`/start <payload>`) answers the command list,
/// never `unknown command /<payload>`.
#[tokio::test(flavor = "multi_thread")]
async fn start_deep_link_lists_commands() {
    let mut stack = spawn_channel(vec![42], "tok-start").await;
    stack.server.push_text_message(1, 7, 42, "/start abc123");
    stack
        .server
        .await_capture(
            |c| {
                c.method == "sendMessage"
                    && c.body["text"]
                        .as_str()
                        .unwrap_or("")
                        .contains("Tip: just talk to me")
            },
            Duration::from_secs(5),
        )
        .expect("the command list answers a deep link");
    tokio::time::sleep(Duration::from_millis(200)).await;
    let unknown = stack.server.captured().into_iter().any(|c| {
        c.method == "sendMessage"
            && c.body["text"]
                .as_str()
                .unwrap_or("")
                .starts_with("unknown command /abc123")
    });
    assert!(!unknown, "the payload is not treated as a help topic");
    stop(&mut stack).await;
}

/// `/watch` on the phone: a webhook trigger is created from chat — the
/// reply is the lane's address and the secret still to set, and the list
/// shows it. A shell watcher is refused there: it runs a command on the
/// computer.
#[tokio::test(flavor = "multi_thread")]
async fn watch_creates_a_webhook_from_the_phone_but_never_a_shell_watcher() {
    let mut stack = spawn_channel(vec![42], "tok-watch").await;
    stack
        .server
        .push_text_message(1, 7, 42, "/watch webhook ci/deploy triage it");
    let made = stack
        .server
        .await_capture(
            |c| {
                c.method == "sendMessage"
                    && c.body["text"]
                        .as_str()
                        .is_some_and(|t| t.contains("created — webhook ci/deploy"))
            },
            Duration::from_secs(30),
        )
        .expect("the webhook trigger's report");
    let text = made.body["text"].as_str().unwrap();
    assert!(
        text.contains("/api/hook/ci/deploy")
            && text.contains("ka-agent secret set trigger.ci-deploy"),
        "{text}"
    );

    stack
        .server
        .push_text_message(2, 7, 42, "/watch every 1h build -- make test");
    stack
        .server
        .await_capture(
            |c| {
                c.method == "sendMessage"
                    && c.body["text"]
                        .as_str()
                        .is_some_and(|t| t.contains("add it from the terminal"))
            },
            Duration::from_secs(30),
        )
        .expect("a shell watcher is refused from the phone");

    stack.server.push_text_message(3, 7, 42, "/watch");
    stack
        .server
        .await_capture(
            |c| {
                c.method == "sendMessage"
                    && c.body["text"]
                        .as_str()
                        .is_some_and(|t| t.contains("webhook ci/deploy"))
            },
            Duration::from_secs(30),
        )
        .expect("the list shows the webhook");
    stop(&mut stack).await;
}

/// File inbox (SEED.md §5.4): a photo is downloaded into the workspace's
/// attachments dir and answered with a usable `@attachments/…` reference;
/// the bytes on disk are exactly what the fake served.
#[tokio::test(flavor = "multi_thread")]
async fn photo_lands_in_attachments_with_ref() {
    let mut stack = spawn_channel(vec![42], "tok-file").await;
    let payload = b"JPEGBYTES-etc".to_vec();
    stack
        .server
        .push_file("f-photo-1", "photos/f-photo-1.jpg", &payload);
    stack.server.push_photo_message(1, 5, 42, "f-photo-1");
    let reply = stack
        .server
        .await_capture(
            |c| {
                c.method == "sendMessage"
                    && c.body["text"]
                        .as_str()
                        .unwrap_or("")
                        .contains("@attachments/")
            },
            Duration::from_secs(5),
        )
        .expect("attachment ack with @ref");
    let text = reply.body["text"].as_str().unwrap_or("");
    assert!(text.contains("saved attachments/"), "reply: {text}");
    let dir = stack.runtime.workspace_for(&op()).join("attachments");
    let saved = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|e| e == "jpg"))
        .expect("one jpg on disk");
    assert_eq!(std::fs::read(&saved).unwrap(), payload, "bytes verbatim");
    stop(&mut stack).await;
}

/// A document with a hostile name is sanitized; a download failure is
/// reported to the operator instead of silently dropped.
#[tokio::test(flavor = "multi_thread")]
async fn document_name_sanitized_and_missing_file_reported() {
    let mut stack = spawn_channel(vec![42], "tok-doc").await;
    stack
        .server
        .push_file("f-doc-1", "docs/notes.txt", b"notes payload\n");
    stack
        .server
        .push_document_message(1, 5, 42, "f-doc-1", "../../my notes!!.txt");
    let reply = stack
        .server
        .await_capture(
            |c| {
                c.method == "sendMessage"
                    && c.body["text"]
                        .as_str()
                        .unwrap_or("")
                        .contains("saved attachments/")
            },
            Duration::from_secs(5),
        )
        .expect("document ack");
    let text = reply.body["text"].as_str().unwrap_or("");
    assert!(!text.contains(".."), "sanitized: {text}");
    let dir = stack.runtime.workspace_for(&op()).join("attachments");
    let names: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, vec!["_._my_notes__.txt".to_string()], "{names:?}");

    // A file_id the server cannot resolve surfaces as an error reply.
    stack
        .server
        .push_document_message(2, 5, 42, "f-ghost", "gone.txt");
    let err = stack
        .server
        .await_capture(
            |c| {
                c.method == "sendMessage"
                    && c.body["text"]
                        .as_str()
                        .unwrap_or("")
                        .contains("! [attachment]")
            },
            Duration::from_secs(5),
        )
        .expect("download failure reported");
    assert!(
        err.body["text"]
            .as_str()
            .unwrap_or("")
            .contains("no file_path"),
        "visible failure: {}",
        err.body["text"]
    );
    stop(&mut stack).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn offset_persists_and_dedupes() {
    let mut stack = spawn_channel(vec![42], "tok-off").await;
    stack.server.push_text_message(1, 3, 42, "/status");
    let first = stack
        .server
        .await_capture(
            |c| {
                c.method == "sendMessage"
                    && c.body["text"].as_str().unwrap_or("").contains("session")
            },
            Duration::from_secs(5),
        )
        .expect("first status sent");
    assert!(first.body["text"].as_str().unwrap_or("").contains("strand"));
    // The next poll must carry the persisted offset (update_id 1 → 2);
    // wait for it explicitly instead of racing the loop.
    let deadline = Instant::now() + Duration::from_secs(5);
    while stack.server.last_offset() < Some(2) {
        assert!(
            Instant::now() < deadline,
            "the channel never re-polled with offset 2"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        stack.store.meta_get("telegram.offset").unwrap().as_deref(),
        Some("2")
    );
    // Replay the same update_id WHILE the channel is live: exactly one more
    // reply may appear (the fresh id), never a second for the replayed one.
    let before = stack.server.captured().len();
    stack.server.push_text_message(9, 3, 42, "/memory");
    stack
        .server
        .await_capture(
            |c| {
                c.method == "sendMessage"
                    && c.body["text"].as_str().unwrap_or("").contains("remembered")
            },
            Duration::from_secs(5),
        )
        .expect("the fresh update must be answered");
    stack.server.push_text_message(1, 3, 42, "/status");
    tokio::time::sleep(Duration::from_millis(600)).await;
    let status_sends = stack.server.captured()[before..]
        .iter()
        .filter(|c| {
            c.method == "sendMessage" && c.body["text"].as_str().unwrap_or("").contains("session")
        })
        .count();
    assert_eq!(
        status_sends, 0,
        "duplicate update_id must be deduped by offset while live"
    );
    stop(&mut stack).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn approval_card_and_callback_settle() {
    let (server, base) = FakeBotServer::spawn();
    let surface = TelegramSurface::new(base.clone(), "tok-appr".to_string(), None, None);
    let full_id = "appr_0123456789abcdef";
    let card = AgentEvent::Approval {
        id: full_id.to_string(),
        question: "run `rm -rf /tmp/x`?".to_string(),
        detail: None,
        options: vec!["allow".into(), "deny".into()],
        expires_at_ms: 1_799_999_999_000,
    };
    surface.emit(&env(1, card.clone()));
    // no chat yet: must no-op
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        server
            .captured()
            .iter()
            .all(|c| !c.path.contains("/bottok-appr/")),
        "surface must no-op before set_chat, got {:?}",
        server.captured()
    );
    // learn the chat, render the card
    surface.set_chat(9);
    surface.emit(&env(2, card));
    let sent = server
        .await_capture(
            |c| c.method == "sendMessage" && c.body["reply_markup"].is_object(),
            Duration::from_secs(5),
        )
        .expect("approval card sent");
    let data_y = sent.body["reply_markup"]["inline_keyboard"][0][0]["callback_data"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(data_y, format!("a:{}:y", &full_id[full_id.len() - 12..]));
    assert!(data_y.len() <= 64, "callback_data must fit 64 bytes");
    assert!(sent.body["text"].as_str().unwrap_or("").contains("rm -rf"));
    tokio::time::sleep(Duration::from_millis(200)).await;

    // wire a channel on the same surface state and answer the card. No
    // live worker exists, so `decide` fails with `UnknownApproval` and the
    // card settles as `[Expired]` (the documented fallback path); the live
    // decide flow is covered by app-level e2e.
    let dir = temp_dir();
    let db_path = dir.join("state.db");
    std::fs::create_dir_all(&dir).unwrap();
    let store = Arc::new(Store::open(&db_path).unwrap());
    store.link_identity("telegram", "42", "test").unwrap();
    let cfg = DaemonConfig {
        workspace: dir.clone(),
        telegram: TelegramSettings {
            enabled: true,
            token_secret: None,
            allow_user_ids: vec![42],
            api_base: Some(base),
            ..TelegramSettings::default()
        },
        ..DaemonConfig::default()
    };
    let runtime = Runtime::new(
        cfg.clone(),
        Paths::new(dir),
        Arc::clone(&store),
        WorkerPort::default(),
        Arc::new(TelegramSurface::new(
            String::new(),
            "unused-token".to_string(),
            None,
            None,
        )) as Arc<dyn Surface>,
    )
    .unwrap();
    let channel = TelegramChannel::new(
        TelegramConfig::from_config(&cfg, "tok-appr".to_string()),
        runtime,
        Arc::clone(&store),
    );
    let (shutdown, rx) = watch::channel(false);
    let handle = tokio::spawn(channel.run(rx));
    // regression: an authorized message (update 1) advances the offset to 2;
    // the callback (update 2) must still dispatch in the next poll
    server.push_text_message(1, 9, 42, "/help");
    server.push_callback(2, 9, 42, &data_y);
    let answered = server
        .await_capture(
            |c| c.method == "answerCallbackQuery",
            Duration::from_secs(5),
        )
        .expect("callback answered");
    assert!(answered.body["callback_query_id"].as_str().is_some());
    let settled = server
        .await_capture(
            |c| {
                c.method == "editMessageText"
                    && c.body["text"]
                        .as_str()
                        .unwrap_or("")
                        .starts_with("[Expired]")
            },
            Duration::from_secs(5),
        )
        .expect("card settled");
    assert!(
        settled.body["reply_markup"]["inline_keyboard"]
            .as_array()
            .is_some()
    );
    shutdown.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .unwrap()
        .unwrap()
        .expect("the poller stops on shutdown");
}

/// An approval card as the runtime raises it, with its decision.
fn approval(id: &str, question: &str) -> AgentEvent {
    AgentEvent::Approval {
        id: id.to_string(),
        question: question.to_string(),
        detail: None,
        options: vec!["allow".into(), "deny".into()],
        expires_at_ms: 1_799_999_999_000,
    }
}

/// The phone shows a card the moment the server has it, and a decision can
/// reach it before the Bot API's answer to the post does. The settle then
/// waits for the post, and the card is edited exactly once.
#[tokio::test(flavor = "multi_thread")]
async fn a_decision_before_the_card_is_posted_settles_it_once() {
    let (server, base) = FakeBotServer::spawn();
    let surface = TelegramSurface::new(base, "tok-early".to_string(), Some(9), None);
    // No await between the two emits: the decision lands while the post
    // is still in flight.
    surface.emit(&env(
        1,
        approval("appr_000000000000early", "run `touch a`?"),
    ));
    surface.emit(&env(
        2,
        AgentEvent::ApprovalSettled {
            id: "appr_000000000000early".to_string(),
            status: "Approved".to_string(),
        },
    ));
    let settled = server
        .await_capture(|c| c.method == "editMessageText", Duration::from_secs(5))
        .expect("the card settles once its post answered");
    assert_eq!(
        settled.body["text"].as_str(),
        Some("[Approved] run `touch a`?")
    );
    assert!(keyboard_is_gone(&settled));
    assert_eq!(settled.body["message_id"].as_i64(), Some(1));
    tokio::time::sleep(Duration::from_millis(300)).await;
    let edits = server
        .captured()
        .iter()
        .filter(|c| c.method == "editMessageText")
        .count();
    assert_eq!(edits, 1, "one edit, by the post that was in flight");
}

/// A restart loses the in-memory cards, never their place: a card left
/// pending by a crash is found in the store and settles when the next
/// process hears the decision.
#[tokio::test(flavor = "multi_thread")]
async fn a_card_pending_across_a_restart_settles_from_the_store() {
    let (server, base) = FakeBotServer::spawn();
    let dir = temp_dir();
    std::fs::create_dir_all(&dir).unwrap();
    let store = Arc::new(Store::open(&dir.join("state.db")).unwrap());
    let id = "appr_000000000000crash";
    let key = format!("telegram.approval_card.{id}");
    let before = TelegramSurface::new(
        base.clone(),
        "tok-crash-a".to_string(),
        Some(9),
        Some(Arc::clone(&store)),
    );
    before.emit(&env(1, approval(id, "run `touch b`?")));
    // The record is written before the post leaves and takes the message
    // once the Bot API answers it.
    wait_until("the posted card's record", Duration::from_secs(5), || {
        store
            .meta_get(&key)
            .ok()
            .flatten()
            .and_then(|value| serde_json::from_str::<serde_json::Value>(&value).ok())
            .is_some_and(|kept| kept["message_id"].is_i64())
    })
    .await;

    // The next process: nothing in memory, the same store.
    let after = TelegramSurface::new(
        base,
        "tok-crash-b".to_string(),
        Some(9),
        Some(Arc::clone(&store)),
    );
    after.emit(&env(
        1,
        AgentEvent::ApprovalSettled {
            id: id.to_string(),
            status: "Expired".to_string(),
        },
    ));
    let settled = server
        .await_capture(|c| c.method == "editMessageText", Duration::from_secs(5))
        .expect("the leftover card settles");
    assert_eq!(
        settled.body["text"].as_str(),
        Some("[Expired] run `touch b`?")
    );
    assert!(keyboard_is_gone(&settled));
    assert_eq!(settled.body["message_id"].as_i64(), Some(1));
    assert_eq!(
        store.meta_get(&key).unwrap(),
        None,
        "a settled card is nothing a restart needs to find"
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// A daemon that died before the Bot API answered a card's post never
/// learned its message: there is nothing to edit, so the settle reaches
/// the chat as a settled card of its own, and the record goes with it.
#[tokio::test(flavor = "multi_thread")]
async fn a_card_whose_message_was_never_learned_is_answered_with_a_settled_card() {
    let (server, base) = FakeBotServer::spawn();
    let dir = temp_dir();
    std::fs::create_dir_all(&dir).unwrap();
    let store = Arc::new(Store::open(&dir.join("state.db")).unwrap());
    let id = "appr_0000000000unheard";
    let key = format!("telegram.approval_card.{id}");
    // What the previous process wrote before its post left.
    store
        .meta_set(
            &key,
            r#"{"chat":9,"message_id":null,"first_line":"run `touch c`?"}"#,
        )
        .unwrap();
    let surface = TelegramSurface::new(
        base,
        "tok-unheard".to_string(),
        Some(9),
        Some(Arc::clone(&store)),
    );
    surface.emit(&env(
        1,
        AgentEvent::ApprovalSettled {
            id: id.to_string(),
            status: "Cancelled".to_string(),
        },
    ));
    let settled = server
        .await_capture(|c| c.method == "sendMessage", Duration::from_secs(5))
        .expect("the chat is told");
    assert_eq!(
        settled.body["text"].as_str(),
        Some("[Cancelled] run `touch c`?")
    );
    assert!(settled.body.get("reply_markup").is_none());
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        server
            .captured()
            .iter()
            .filter(|c| c.method == "editMessageText")
            .count(),
        0,
        "there is no message to edit"
    );
    assert_eq!(store.meta_get(&key).unwrap(), None);
    std::fs::remove_dir_all(&dir).ok();
}

/// A refused bot token (401 on `getMe`) ends the poller — the daemon
/// exits on it — after one `! [auth]` notice to the known chat; it never
/// polls.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_token_stops_the_channel() {
    let (server, base) = FakeBotServer::spawn();
    let dir = temp_dir();
    let db_path = dir.join("state.db");
    std::fs::create_dir_all(&dir).unwrap();
    let store = Arc::new(Store::open(&db_path).unwrap());
    store.link_identity("telegram", "42", "test").unwrap();
    server.fail_method("getMe", 401, None, 1);
    let mut stack = spawn_on(server, base, db_path, store, vec![42], "tok-bad", Some(7));
    let stopped = tokio::time::timeout(
        Duration::from_secs(5),
        std::mem::replace(&mut stack.handle, tokio::spawn(async { Ok(()) })),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(stopped, Err(AuthFailure), "the poller did not stop");
    let notice = stack
        .server
        .await_capture(|c| c.method == "sendMessage", Duration::from_secs(5))
        .expect("the known chat is told");
    assert_eq!(notice.body["chat_id"].as_i64(), Some(7));
    assert!(
        notice.body["text"]
            .as_str()
            .unwrap_or("")
            .starts_with("! [auth]"),
        "{notice:?}"
    );
    assert!(
        !stack
            .server
            .captured()
            .iter()
            .any(|c| c.method == "getUpdates"),
        "a refused token never polls"
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// The same update twice in one `getUpdates` batch is one delivery: the
/// second copy dispatches nothing.
#[tokio::test(flavor = "multi_thread")]
async fn the_same_update_twice_in_one_batch_dispatches_once() {
    let mut stack = spawn_channel(vec![42], "tok-dup").await;
    // Both copies are queued before the poller's first poll.
    stack.server.push_text_message(1, 7, 42, "/status");
    stack.server.push_text_message(1, 7, 42, "/status");
    stack
        .server
        .await_capture(
            |c| {
                c.method == "sendMessage"
                    && c.body["text"].as_str().unwrap_or("").contains("session")
            },
            Duration::from_secs(5),
        )
        .expect("status reply");
    tokio::time::sleep(Duration::from_millis(600)).await;
    let replies = stack
        .server
        .captured()
        .iter()
        .filter(|c| {
            c.method == "sendMessage" && c.body["text"].as_str().unwrap_or("").contains("session")
        })
        .count();
    assert_eq!(replies, 1, "the duplicate in the batch was dispatched");
    stop(&mut stack).await;
}

/// B2 for every kind: a dice, a poll and a kind this build never heard of
/// are refused out loud too, never dropped in silence.
#[tokio::test(flavor = "multi_thread")]
async fn dice_poll_and_an_unknown_kind_get_the_unsupported_reply() {
    let mut stack = spawn_channel(vec![42], "tok-kinds").await;
    for (update_id, kind) in [(1, "dice"), (2, "poll"), (3, "hologram")] {
        let mut message = serde_json::Map::new();
        message.insert("message_id".into(), json!(update_id));
        message.insert("from".into(), json!({ "id": 42, "is_bot": false }));
        message.insert("chat".into(), json!({ "id": 7, "type": "private" }));
        message.insert("date".into(), json!(0));
        message.insert(kind.into(), json!({ "value": 1 }));
        stack
            .server
            .push_update(json!({ "update_id": update_id, "message": message }));
        let reply = stack
            .server
            .await_capture(
                |c| {
                    c.method == "sendMessage"
                        && c.body["text"].as_str().unwrap_or("").contains(kind)
                },
                Duration::from_secs(5),
            )
            .unwrap_or_else(|| panic!("no refusal for {kind}"));
        assert_eq!(
            reply.body["text"].as_str(),
            Some(format!("! [media] {kind} isn't supported yet").as_str())
        );
    }
    stop(&mut stack).await;
}

/// M3: every callback query is answered exactly once. Data this build does
/// not understand closes the spinner with an empty answer and changes
/// nothing (no card edit, no other traffic).
#[tokio::test(flavor = "multi_thread")]
async fn unknown_callback_prefix_is_answered_once_and_changes_nothing() {
    let mut stack = spawn_channel(vec![42], "tok-cb").await;
    // Learn the chat first so the callback takes the normal dispatch path.
    stack.server.push_text_message(1, 7, 42, "/status");
    stack
        .server
        .await_capture(|c| c.method == "sendMessage", Duration::from_secs(5))
        .expect("status reply");
    let before = stack.server.captured().len();
    stack.server.push_callback(2, 7, 42, "zz:bogus:data");
    let answered = stack
        .server
        .await_capture(
            |c| c.method == "answerCallbackQuery",
            Duration::from_secs(5),
        )
        .expect("callback answered");
    assert_eq!(
        answered.body["text"].as_str(),
        Some(""),
        "an empty answer still closes the spinner"
    );
    tokio::time::sleep(Duration::from_millis(400)).await;
    let after: Vec<_> = stack.server.captured()[before..].to_vec();
    assert_eq!(
        after
            .iter()
            .filter(|c| c.method == "answerCallbackQuery")
            .count(),
        1,
        "answered exactly once: {after:?}"
    );
    assert!(
        after.iter().all(|c| c.method != "editMessageText"),
        "no card is touched: {after:?}"
    );
    stop(&mut stack).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn surface_noops_until_chat_is_known() {
    let (server, base) = FakeBotServer::spawn();
    let surface = TelegramSurface::new(base, "tok-nochat".to_string(), None, None);
    surface.emit(&env(
        1,
        AgentEvent::FinalChunk {
            index: 0,
            turn: "turn_test".into(),
            text: "chunk".into(),
            last: true,
        },
    ));
    surface.emit(&env(
        2,
        AgentEvent::Error {
            class: "test".into(),
            message: "boom".into(),
            retryable: true,
        },
    ));
    surface.emit(&finished(3));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        server
            .captured()
            .iter()
            .all(|c| !c.path.contains("/bottok-nochat/")),
        "no outbound traffic from this bot before set_chat, got {:?}",
        server.captured()
    );
}

/// D1: a streamed reply shows as a Bot API draft (throttled, growing),
/// then arrives as the finished message.
#[tokio::test(flavor = "multi_thread")]
async fn streamed_reply_uses_drafts_then_sends_the_final_message() {
    let (server, base) = FakeBotServer::spawn();
    let surface = TelegramSurface::new(base, "tok-draft".to_string(), Some(7), None);
    surface.emit(&env(
        1,
        AgentEvent::TurnStarted {
            turn: String::new(),
            source: String::new(),
        },
    ));
    let chunk = "word ".repeat(12); // 60 chars per delta
    // Five deltas ~1.2 s apart: the throttle window is 1 s, and extra
    // deltas give margin when the test box is loaded (each draft send is
    // an HTTP round-trip to the fake).
    for i in 0..5 {
        surface.emit(&env(
            2 + i as u64,
            AgentEvent::Delta {
                text: chunk.clone(),
            },
        ));
        tokio::time::sleep(Duration::from_millis(1200)).await;
    }
    surface.emit(&env(
        5,
        AgentEvent::FinalChunk {
            index: 1,
            turn: "turn_test".into(),
            text: chunk.repeat(3),
            last: true,
        },
    ));
    surface.emit(&finished(6));
    let final_msg = server
        .await_capture(|c| c.method == "sendMessage", Duration::from_secs(5))
        .expect("final message");
    let drafts: Vec<_> = server
        .captured()
        .into_iter()
        .filter(|c| c.method == "sendMessageDraft")
        .collect();
    assert!(drafts.len() >= 2, "throttled drafts: {}", drafts.len());
    let id = drafts[0].body["draft_id"].as_i64().unwrap();
    assert!(
        id != 0
            && drafts
                .iter()
                .all(|d| d.body["draft_id"].as_i64() == Some(id))
    );
    let lens: Vec<usize> = drafts
        .iter()
        .map(|d| d.body["text"].as_str().unwrap().len())
        .collect();
    assert!(
        lens.windows(2).all(|w| w[0] < w[1]),
        "drafts grow: {lens:?}"
    );
    assert!(final_msg.body["text"].as_str().unwrap().contains("word"));
}

/// D1 fallback: a Bot API server without drafts — the first 404 refusal
/// turns streaming off once and the answer still arrives as a normal
/// message.
#[tokio::test(flavor = "multi_thread")]
async fn refused_drafts_fall_back_to_the_finished_message() {
    let (server, base) = FakeBotServer::spawn();
    server.set_reject_drafts(true);
    let surface = TelegramSurface::new(base, "tok-nodraft".to_string(), Some(7), None);
    surface.emit(&env(
        1,
        AgentEvent::TurnStarted {
            turn: String::new(),
            source: String::new(),
        },
    ));
    let chunk = "word ".repeat(12);
    for i in 0..3 {
        surface.emit(&env(
            2 + i as u64,
            AgentEvent::Delta {
                text: chunk.clone(),
            },
        ));
        tokio::time::sleep(Duration::from_millis(1100)).await;
    }
    surface.emit(&env(
        5,
        AgentEvent::FinalChunk {
            index: 1,
            turn: "turn_test".into(),
            text: "the whole answer".into(),
            last: true,
        },
    ));
    surface.emit(&finished(6));
    server
        .await_capture(
            |c| c.method == "sendMessage" && c.body["text"].as_str() == Some("the whole answer"),
            Duration::from_secs(5),
        )
        .expect("final message despite refused drafts");
    let drafts = server
        .captured()
        .into_iter()
        .filter(|c| c.method == "sendMessageDraft")
        .count();
    assert_eq!(drafts, 1, "one refusal, then streaming stays off");
}

/// M1: a 429 is flood control, not a server without drafts. The surface
/// waits `retry_after` and keeps streaming (only 400/404 disable it).
#[tokio::test(flavor = "multi_thread")]
async fn flood_control_keeps_drafts_streaming() {
    let (server, base) = FakeBotServer::spawn();
    server.fail_method("sendMessageDraft", 429, Some(1), 1);
    let surface = TelegramSurface::new(base, "tok-429".to_string(), Some(7), None);
    surface.emit(&env(
        1,
        AgentEvent::TurnStarted {
            turn: String::new(),
            source: String::new(),
        },
    ));
    let chunk = "word ".repeat(12); // 60 chars
    surface.emit(&env(
        2,
        AgentEvent::Delta {
            text: chunk.clone(),
        },
    ));
    server
        .await_capture(|c| c.method == "sendMessageDraft", Duration::from_secs(30))
        .expect("first draft attempted (and refused with 429)");
    // Wait out `retry_after` (1 s) plus the 1 s draft spacing, then grow
    // the text: a second draft proves streaming was never turned off.
    tokio::time::sleep(Duration::from_millis(1300)).await;
    surface.emit(&env(
        3,
        AgentEvent::Delta {
            text: chunk.repeat(2),
        },
    ));
    let retried = server
        .await_capture(
            |c| {
                c.method == "sendMessageDraft"
                    && c.body["text"].as_str().is_some_and(|t| t.len() > 60)
            },
            Duration::from_secs(30),
        )
        .expect("draft retried after retry_after; streaming stayed on");
    assert_eq!(
        retried.body["text"].as_str().unwrap().chars().count(),
        180,
        "the refused text was not shown, so it is resent whole"
    );
    // The flag is still on: the turn ends with the final message as usual.
    surface.emit(&env(
        4,
        AgentEvent::FinalChunk {
            index: 1,
            turn: "turn_test".into(),
            text: "done".into(),
            last: true,
        },
    ));
    surface.emit(&finished(5));
    server
        .await_capture(
            |c| c.method == "sendMessage" && c.body["text"].as_str() == Some("done"),
            Duration::from_secs(30),
        )
        .expect("final message");
}

/// M2: the throttle compares the truncated draft (4095 chars), so text
/// growing only past the cap never re-sends an identical draft.
#[tokio::test(flavor = "multi_thread")]
async fn draft_throttle_ignores_growth_past_the_cap() {
    let (server, base) = FakeBotServer::spawn();
    let surface = TelegramSurface::new(base, "tok-cap".to_string(), Some(7), None);
    surface.emit(&env(
        1,
        AgentEvent::TurnStarted {
            turn: String::new(),
            source: String::new(),
        },
    ));
    surface.emit(&env(
        2,
        AgentEvent::Delta {
            text: "a".repeat(5000),
        },
    ));
    let first = server
        .await_capture(|c| c.method == "sendMessageDraft", Duration::from_secs(30))
        .expect("first draft");
    assert_eq!(
        first.body["text"].as_str().unwrap().chars().count(),
        4095,
        "the draft carries the capped prefix"
    );
    tokio::time::sleep(Duration::from_millis(1200)).await;
    // Only content beyond the cap grows: the draft text is identical, so
    // the throttle must not fire.
    surface.emit(&env(
        3,
        AgentEvent::Delta {
            text: "b".repeat(300),
        },
    ));
    tokio::time::sleep(Duration::from_millis(500)).await;
    let drafts = server
        .captured()
        .iter()
        .filter(|c| c.method == "sendMessageDraft")
        .count();
    assert_eq!(drafts, 1, "no re-send of an identical truncated draft");
    surface.emit(&finished(4));
}

/// D3: an accepted free-text message gets a 👀 receipt; commands and
/// strangers do not.
#[tokio::test(flavor = "multi_thread")]
async fn accepted_message_gets_a_receipt_reaction() {
    let mut stack = spawn_channel(vec![42], "tok-react").await;
    stack.server.push_text_message(1, 7, 43, "stranger says hi");
    stack.server.push_text_message(2, 7, 42, "/status");
    stack
        .server
        .push_text_message(3, 7, 42, "please look into this");
    let reaction = stack
        .server
        .await_capture(
            |c| c.method == "setMessageReaction",
            Duration::from_secs(30),
        )
        .expect("receipt reaction");
    assert_eq!(reaction.body["chat_id"].as_i64(), Some(7));
    assert_eq!(reaction.body["reaction"][0]["emoji"].as_str(), Some("👀"));
    tokio::time::sleep(Duration::from_millis(300)).await;
    let count = stack
        .server
        .captured()
        .iter()
        .filter(|c| c.method == "setMessageReaction")
        .count();
    assert_eq!(count, 1, "only the operator's free text is acknowledged");
    stop(&mut stack).await;
}

/// D4: a model memory proposal reaches the phone as a card; ✅ makes it
/// stable memory (the operator still decides — one tap instead of
/// `/memory review`), and the card turns into its outcome.
#[tokio::test(flavor = "multi_thread")]
async fn memory_proposal_card_accepts_with_one_tap() {
    let mut stack = spawn_channel(vec![42], "tok-mem").await;
    // The operator's chat is known once they wrote.
    stack.server.push_text_message(1, 7, 42, "/status");
    stack
        .server
        .await_capture(|c| c.method == "sendMessage", Duration::from_secs(30))
        .expect("status reply");
    let id = ka_agent_core::ids::MemoryId::generate();
    stack
        .store
        .add_candidate(&id, "kagent", "Prefers short answers", Some("turn x"))
        .unwrap();
    assert_eq!(stack.runtime.announce_memory_proposals().unwrap(), 1);
    // Announced once: the next tick finds nothing new.
    assert_eq!(stack.runtime.announce_memory_proposals().unwrap(), 0);
    let card = stack
        .server
        .await_capture(
            |c| {
                c.method == "sendMessage"
                    && c.body["text"]
                        .as_str()
                        .unwrap_or("")
                        .contains("Remember this?")
            },
            Duration::from_secs(30),
        )
        .expect("memory card");
    let short = ka_agent_core::ids::short_id(id.as_str()).to_string();
    let data = card.body["reply_markup"]["inline_keyboard"][0][0]["callback_data"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(data, format!("m:{short}:y"));
    stack.server.push_callback(2, 7, 42, &data);
    let edited = stack
        .server
        .await_capture(|c| c.method == "editMessageText", Duration::from_secs(30))
        .expect("card settled");
    assert!(
        edited.body["text"]
            .as_str()
            .unwrap()
            .starts_with("✅ Remembered"),
        "{:?}",
        edited.body
    );
    assert!(stack.store.pending_candidates_full().unwrap().is_empty());
    let facts =
        std::fs::read_to_string(stack.db_path.parent().unwrap().join("memory/facts.md")).unwrap();
    assert!(facts.contains("Prefers short answers"), "{facts}");
    stop(&mut stack).await;
}

/// H1: from the phone the mode only gets stricter.
#[tokio::test(flavor = "multi_thread")]
async fn phone_can_tighten_but_not_loosen_the_mode() {
    let mut stack = spawn_channel(vec![42], "tok-mode").await;
    let cfg_path = stack.db_path.parent().unwrap().join("ka-agent.toml");
    std::fs::write(&cfg_path, "mode = \"guarded\"\n").unwrap();
    stack.runtime.set_config_path(cfg_path.clone());
    stack.server.push_text_message(1, 7, 42, "/mode free");
    stack
        .server
        .await_capture(
            |c| {
                c.method == "sendMessage"
                    && c.body["text"]
                        .as_str()
                        .unwrap_or("")
                        .contains("only get stricter")
            },
            Duration::from_secs(30),
        )
        .expect("loosening refused");
    stack.server.push_text_message(2, 7, 42, "/mode plan");
    stack
        .server
        .await_capture(
            |c| {
                c.method == "sendMessage"
                    && c.body["text"]
                        .as_str()
                        .unwrap_or("")
                        .contains("mode → readonly")
            },
            Duration::from_secs(30),
        )
        .expect("tightening allowed");
    assert!(
        std::fs::read_to_string(&cfg_path)
            .unwrap()
            .contains("mode = \"readonly\"")
    );
    stop(&mut stack).await;
}

/// H2: allow-for-session is not offered from the phone.
#[tokio::test(flavor = "multi_thread")]
async fn phone_cannot_allow_for_the_session() {
    let mut stack = spawn_channel(vec![42], "tok-sess").await;
    stack.server.push_text_message(1, 7, 42, "/y session");
    stack
        .server
        .await_capture(
            |c| {
                c.method == "sendMessage"
                    && c.body["text"]
                        .as_str()
                        .unwrap_or("")
                        .contains("only offered in the terminal")
            },
            Duration::from_secs(30),
        )
        .expect("refused on the phone");
    stop(&mut stack).await;
}

// ---------------------------------------------------------------------------
// Native pickers: bare `/model` `/mode` `/effort` render as inline
// keyboards instead of the router's text listing.
// ---------------------------------------------------------------------------

/// Every `(text, callback_data)` pair on a captured keyboard, row-major.
fn keyboard_buttons(req: &ka_agent_channels::fake::CapturedRequest) -> Vec<(String, String)> {
    req.body["reply_markup"]["inline_keyboard"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter_map(|r| r.as_array())
                .flatten()
                .filter_map(|b| {
                    Some((
                        b["text"].as_str()?.to_string(),
                        b["callback_data"].as_str()?.to_string(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Every `callback_data` on a captured keyboard, row-major.
fn keyboard_datas(req: &ka_agent_channels::fake::CapturedRequest) -> Vec<String> {
    keyboard_buttons(req).into_iter().map(|(_, d)| d).collect()
}

/// Whether a captured edit removed the keyboard (settled card).
fn keyboard_is_gone(req: &ka_agent_channels::fake::CapturedRequest) -> bool {
    req.body["reply_markup"]["inline_keyboard"]
        .as_array()
        .is_some_and(|rows| rows.iter().all(|r| r.as_array().is_some_and(Vec::is_empty)))
}

/// A bare `/model` (the `@botname` spelling included) answers with the
/// shared header plus a provider keyboard; argument forms still answer
/// through the shared router, with no keyboard.
#[tokio::test(flavor = "multi_thread")]
async fn bare_model_sends_the_provider_keyboard() {
    let mut stack = spawn_channel(vec![42], "tok-pick0").await;
    stack.server.push_text_message(1, 7, 42, "/model");
    let sent = stack
        .server
        .await_capture(
            |c| c.method == "sendMessage" && c.body["reply_markup"].is_object(),
            Duration::from_secs(5),
        )
        .expect("picker card sent");
    let text = sent.body["text"].as_str().unwrap_or("");
    assert!(text.contains("model:"), "header first: {text}");
    assert!(text.contains("pick a provider:"), "{text}");
    let datas = keyboard_datas(&sent);
    assert!(
        datas.contains(&"mp:anthropic".to_string()),
        "a provider button: {datas:?}"
    );
    assert!(datas.contains(&"mx".to_string()), "the ✕ button: {datas:?}");
    assert!(
        datas.iter().all(|d| d.len() <= 64),
        "callback data fits 64 bytes: {datas:?}"
    );
    // `/model@bot` is the same bare command.
    stack
        .server
        .push_text_message(2, 7, 42, "/mode@ka_agent_bot");
    let mode_card = stack
        .server
        .await_capture(
            |c| {
                c.method == "sendMessage"
                    && c.body["text"].as_str().unwrap_or("").starts_with("mode:")
            },
            Duration::from_secs(5),
        )
        .expect("@botname spelling opens the /mode picker");
    assert!(mode_card.body["reply_markup"].is_object());
    // `/model <provider>` keeps routing through the shared router.
    stack.server.push_text_message(3, 7, 42, "/model anthropic");
    let routed = stack
        .server
        .await_capture(
            |c| {
                c.method == "sendMessage"
                    && c.body["text"].as_str().unwrap_or("").contains("anthropic")
                    && c.body["reply_markup"].is_null()
            },
            Duration::from_secs(5),
        )
        .expect("argument forms stay with the router");
    assert!(
        routed.body["text"]
            .as_str()
            .unwrap_or("")
            .contains("anthropic — 1 model"),
        "the router's vendor listing: {:?}",
        routed.body["text"]
    );
    stop(&mut stack).await;
}

/// `mp:<vendor>` swaps the card to that provider's models; a model
/// button switches the config model and settles the card keyboard-free
/// with the router's own switch reply.
#[tokio::test(flavor = "multi_thread")]
async fn model_picker_opens_a_vendor_and_switches_the_model() {
    let mut stack = spawn_channel(vec![42], "tok-pick1").await;
    // set_model writes the config file: give the runtime one.
    let cfg_path = stack.db_path.parent().unwrap().join("ka-agent.toml");
    std::fs::write(&cfg_path, "model = \"openai/gpt-5.1\"\n").unwrap();
    stack.runtime.set_config_path(cfg_path.clone());

    stack.server.push_text_message(1, 7, 42, "/model");
    stack
        .server
        .await_capture(
            |c| c.method == "sendMessage" && c.body["reply_markup"].is_object(),
            Duration::from_secs(5),
        )
        .expect("picker card sent");
    stack.server.push_callback(2, 7, 42, "mp:anthropic");
    let page = stack
        .server
        .await_capture(
            |c| c.method == "editMessageText" && c.body["reply_markup"].is_object(),
            Duration::from_secs(5),
        )
        .expect("vendor page edited in");
    assert!(
        page.body["text"]
            .as_str()
            .unwrap_or("")
            .contains("anthropic"),
        "vendor listing text"
    );
    let sonnet = keyboard_buttons(&page)
        .into_iter()
        .find(|(t, _)| t.contains("claude-sonnet-5"))
        .expect("claude-sonnet-5 on a button");
    assert_eq!(sonnet.1, "mm:anthropic:0");

    stack.server.push_callback(3, 7, 42, &sonnet.1);
    let answered = stack
        .server
        .await_capture(
            |c| {
                c.method == "answerCallbackQuery"
                    && c.body["text"].as_str().unwrap_or("").contains("model →")
            },
            Duration::from_secs(5),
        )
        .expect("press answered with a toast");
    assert!(
        answered.body["text"]
            .as_str()
            .unwrap_or("")
            .contains("anthropic/claude-sonnet-5")
    );
    let settled = stack
        .server
        .await_capture(
            |c| {
                c.method == "editMessageText"
                    && c.body["text"]
                        .as_str()
                        .unwrap_or("")
                        .contains("model → anthropic/claude-sonnet-5")
            },
            Duration::from_secs(5),
        )
        .expect("card settles to the switch reply");
    assert!(keyboard_is_gone(&settled), "keyboard removed on settle");
    assert!(
        std::fs::read_to_string(&cfg_path)
            .unwrap()
            .contains("model = \"anthropic/claude-sonnet-5\""),
        "config model switched"
    );
    stop(&mut stack).await;
}

/// A vendor with more than 12 models pages: `more ›` edits in the next
/// window, `‹ prev` walks back, `‹ providers` returns to the grid.
#[tokio::test(flavor = "multi_thread")]
async fn model_picker_pages_a_big_vendor() {
    let mut stack = spawn_channel(vec![42], "tok-pick2").await;
    stack.server.push_callback(1, 7, 42, "mp:openrouter");
    let page1 = stack
        .server
        .await_capture(
            |c| c.method == "editMessageText" && c.body["reply_markup"].is_object(),
            Duration::from_secs(5),
        )
        .expect("first page");
    let datas = keyboard_datas(&page1);
    assert!(
        datas.contains(&"mm:openrouter:0".to_string()),
        "models from index 0: {datas:?}"
    );
    assert!(
        datas.contains(&"mp:openrouter:12".to_string()),
        "a more button: {datas:?}"
    );
    assert!(
        datas.contains(&"mp:0".to_string()),
        "back to the providers: {datas:?}"
    );
    stack.server.push_callback(2, 7, 42, "mp:openrouter:12");
    let page2 = stack
        .server
        .await_capture(
            |c| {
                c.method == "editMessageText"
                    && keyboard_datas(c).contains(&"mm:openrouter:12".to_string())
            },
            Duration::from_secs(5),
        )
        .expect("second page");
    let datas2 = keyboard_datas(&page2);
    assert!(
        datas2.contains(&"mp:openrouter:0".to_string())
            && datas2.contains(&"mp:openrouter:24".to_string()),
        "prev and more walk the list: {datas2:?}"
    );
    stop(&mut stack).await;
}

/// The bare `/mode` keyboard tightens (`mo:readonly`) and refuses to
/// loosen from the phone (`mo:allow`) with the same text as `/mode`.
#[tokio::test(flavor = "multi_thread")]
async fn mode_picker_tightens_and_refuses_to_loosen() {
    let mut stack = spawn_channel(vec![42], "tok-pick3").await;
    let cfg_path = stack.db_path.parent().unwrap().join("ka-agent.toml");
    std::fs::write(&cfg_path, "mode = \"ask\"\n").unwrap();
    stack.runtime.set_config_path(cfg_path.clone());
    stack.server.push_text_message(1, 7, 42, "/mode");
    let sent = stack
        .server
        .await_capture(
            |c| c.method == "sendMessage" && c.body["reply_markup"].is_object(),
            Duration::from_secs(5),
        )
        .expect("mode card sent");
    assert!(
        sent.body["text"]
            .as_str()
            .unwrap_or("")
            .starts_with("mode:"),
        "current mode first"
    );
    let buttons = keyboard_buttons(&sent);
    for name in ["ask", "accept_edits", "allow", "readonly"] {
        assert!(
            buttons.iter().any(|(_, d)| *d == format!("mo:{name}")),
            "the {name} button: {buttons:?}"
        );
    }
    assert!(
        buttons
            .iter()
            .any(|(t, d)| d == "mo:ask" && t.starts_with("· ")),
        "the current mode is dotted: {buttons:?}"
    );

    stack.server.push_callback(2, 7, 42, "mo:readonly");
    let settled = stack
        .server
        .await_capture(
            |c| {
                c.method == "editMessageText"
                    && c.body["text"]
                        .as_str()
                        .unwrap_or("")
                        .contains("mode → readonly")
            },
            Duration::from_secs(5),
        )
        .expect("tightening settles the card");
    assert!(keyboard_is_gone(&settled));
    assert!(
        std::fs::read_to_string(&cfg_path)
            .unwrap()
            .contains("mode = \"readonly\"")
    );

    // The phone may only tighten: allow is refused, card shows why.
    stack.server.push_callback(3, 7, 42, "mo:allow");
    let refused = stack
        .server
        .await_capture(
            |c| {
                c.method == "answerCallbackQuery"
                    && c.body["text"].as_str().unwrap_or("").contains("stricter")
            },
            Duration::from_secs(5),
        )
        .expect("refusal toast");
    assert_eq!(refused.body["callback_query_id"].as_str(), Some("cq3"));
    let card = stack
        .server
        .await_capture(
            |c| {
                c.method == "editMessageText"
                    && c.body["text"]
                        .as_str()
                        .unwrap_or("")
                        .starts_with("! [mode]")
            },
            Duration::from_secs(5),
        )
        .expect("refusal on the card");
    assert!(
        card.body["text"]
            .as_str()
            .unwrap_or("")
            .contains("stricter")
    );
    assert!(
        std::fs::read_to_string(&cfg_path)
            .unwrap()
            .contains("mode = \"readonly\""),
        "the mode is unchanged"
    );
    stop(&mut stack).await;
}

/// The bare `/effort` keyboard: `ef:high` answers, settles the card and
/// sets the session effort.
#[tokio::test(flavor = "multi_thread")]
async fn effort_picker_sets_the_level() {
    let mut stack = spawn_channel(vec![42], "tok-pick4").await;
    stack.server.push_text_message(1, 7, 42, "/effort");
    let sent = stack
        .server
        .await_capture(
            |c| c.method == "sendMessage" && c.body["reply_markup"].is_object(),
            Duration::from_secs(5),
        )
        .expect("effort card sent");
    assert!(
        sent.body["text"]
            .as_str()
            .unwrap_or("")
            .starts_with("effort:"),
        "current effort first"
    );
    let datas = keyboard_datas(&sent);
    for level in ["off", "low", "medium", "high", "max"] {
        assert!(
            datas.contains(&format!("ef:{level}")),
            "the {level} button: {datas:?}"
        );
    }
    stack.server.push_callback(2, 7, 42, "ef:high");
    let settled = stack
        .server
        .await_capture(
            |c| {
                c.method == "editMessageText"
                    && c.body["text"]
                        .as_str()
                        .unwrap_or("")
                        .contains("effort → high (this session)")
            },
            Duration::from_secs(5),
        )
        .expect("level settles the card");
    assert!(keyboard_is_gone(&settled));
    assert_eq!(stack.runtime.effort(&op()), Some("high".to_string()));
    stop(&mut stack).await;
}

/// Picker callback data naming something unknown (`mm:nope:1`) is
/// answered exactly once and changes nothing — same as any other
/// unknown prefix.
#[tokio::test(flavor = "multi_thread")]
async fn unknown_picker_callback_is_answered_once_and_changes_nothing() {
    let mut stack = spawn_channel(vec![42], "tok-pick5").await;
    // Learn the chat first so the callback takes the normal dispatch path.
    stack.server.push_text_message(1, 7, 42, "/status");
    stack
        .server
        .await_capture(|c| c.method == "sendMessage", Duration::from_secs(5))
        .expect("status reply");
    let before = stack.server.captured().len();
    stack.server.push_callback(2, 7, 42, "mm:nope:1");
    let answered = stack
        .server
        .await_capture(
            |c| c.method == "answerCallbackQuery",
            Duration::from_secs(5),
        )
        .expect("callback answered");
    assert_eq!(
        answered.body["text"].as_str(),
        Some(""),
        "an empty answer still closes the spinner"
    );
    tokio::time::sleep(Duration::from_millis(400)).await;
    let after: Vec<_> = stack.server.captured()[before..].to_vec();
    assert_eq!(
        after
            .iter()
            .filter(|c| c.method == "answerCallbackQuery")
            .count(),
        1,
        "answered exactly once: {after:?}"
    );
    assert!(
        after.iter().all(|c| c.method != "editMessageText"),
        "no card is touched: {after:?}"
    );
    stop(&mut stack).await;
}

/// 3.3: files leave as `sendPhoto` (jpg/jpeg/png/webp ≤ 10 MB) or
/// `sendDocument`, with the caption; a file that cannot be sent falls back
/// to a notice carrying the absolute path.
#[tokio::test(flavor = "multi_thread")]
async fn files_go_out_as_photo_or_document_with_caption() {
    let (server, base) = FakeBotServer::spawn();
    let surface = TelegramSurface::new(base, "tok-files".to_string(), Some(7), None);
    let dir = temp_dir();
    std::fs::create_dir_all(&dir).unwrap();

    let png_path = dir.join("pixel.png");
    std::fs::write(&png_path, b"\x89PNG\r\n\x1a\nfake image").unwrap();
    surface.emit(&env(
        1,
        AgentEvent::File {
            path: png_path.to_string_lossy().into_owned(),
            name: "pixel.png".into(),
            caption: "the chart".into(),
        },
    ));
    let photo = server
        .await_capture(|c| c.method == "sendPhoto", Duration::from_secs(30))
        .expect("image uploaded as a photo");
    let raw = photo.raw.as_deref().unwrap_or("");
    assert!(
        raw.contains("name=\"photo\"; filename=\"pixel.png\""),
        "multipart carries the photo filename: {raw}"
    );
    assert!(raw.contains("the chart"), "caption rides along: {raw}");
    assert!(raw.contains("image/png"), "photo content type: {raw}");

    let txt_path = dir.join("notes.txt");
    std::fs::write(&txt_path, b"plain words").unwrap();
    surface.emit(&env(
        2,
        AgentEvent::File {
            path: txt_path.to_string_lossy().into_owned(),
            name: "notes.txt".into(),
            caption: String::new(),
        },
    ));
    let doc = server
        .await_capture(|c| c.method == "sendDocument", Duration::from_secs(30))
        .expect("non-image uploaded as a document");
    let raw = doc.raw.as_deref().unwrap_or("");
    assert!(
        raw.contains("name=\"document\"; filename=\"notes.txt\""),
        "multipart carries the document filename: {raw}"
    );
    assert!(
        !raw.contains("name=\"caption\""),
        "no empty caption field: {raw}"
    );

    // A vanished file must not disappear silently: a notice carries the
    // absolute path.
    let ghost = dir.join("ghost.bin");
    surface.emit(&env(
        3,
        AgentEvent::File {
            path: ghost.to_string_lossy().into_owned(),
            name: "ghost.bin".into(),
            caption: String::new(),
        },
    ));
    let notice = server
        .await_capture(
            |c| {
                c.method == "sendMessage"
                    && c.body["text"].as_str().unwrap_or("").contains("! [file]")
            },
            Duration::from_secs(30),
        )
        .expect("failure notice");
    let text = notice.body["text"].as_str().unwrap_or("");
    assert!(
        text.contains(&ghost.to_string_lossy().into_owned()),
        "absolute path in the notice: {text}"
    );
}

/// M5: Telegram caps captions at 1024 characters; a longer one is
/// truncated (with `…`) before the request and the file still goes out.
#[tokio::test(flavor = "multi_thread")]
async fn over_long_caption_is_capped_and_the_file_still_goes_out() {
    let (server, base) = FakeBotServer::spawn();
    let surface = TelegramSurface::new(base, "tok-caption".to_string(), Some(7), None);
    let dir = temp_dir();
    std::fs::create_dir_all(&dir).unwrap();
    let png = dir.join("chart.png");
    std::fs::write(&png, b"\x89PNG\r\n\x1a\nfake").unwrap();
    surface.emit(&env(
        1,
        AgentEvent::File {
            path: png.to_string_lossy().into_owned(),
            name: "chart.png".into(),
            caption: "c".repeat(3000),
        },
    ));
    let photo = server
        .await_capture(|c| c.method == "sendPhoto", Duration::from_secs(30))
        .expect("the file still goes out");
    let raw = photo.raw.as_deref().unwrap_or("");
    let marker = "name=\"caption\"\r\n\r\n";
    let start = raw.find(marker).expect("caption field present") + marker.len();
    let rest = &raw[start..];
    let end = rest.find("\r\n--").expect("caption field terminator");
    let caption = &rest[..end];
    assert_eq!(
        caption.chars().count(),
        1024,
        "capped at Telegram's caption limit"
    );
    assert!(caption.ends_with('…'), "ellipsis marks the truncation");
}

/// 3.3: while tools run and no answer text has streamed, the draft shows
/// `⋯ tool label`; scheduled turns (cron/briefing) never open a draft.
#[tokio::test(flavor = "multi_thread")]
async fn draft_shows_tool_progress_and_skips_scheduled_turns() {
    let (server, base) = FakeBotServer::spawn();
    let surface = TelegramSurface::new(base, "tok-activity".to_string(), Some(7), None);
    surface.emit(&env(
        1,
        AgentEvent::TurnStarted {
            turn: String::new(),
            source: "telegram:42".into(),
        },
    ));
    surface.emit(&env(
        2,
        AgentEvent::ToolStarted {
            id: "t1".into(),
            tool: "bash".into(),
            detail: "ls".into(),
        },
    ));
    let first = server
        .await_capture(|c| c.method == "sendMessageDraft", Duration::from_secs(30))
        .expect("activity draft");
    assert_eq!(first.body["text"].as_str(), Some("⋯ running a command"));
    let draft_id = first.body["draft_id"].as_i64().unwrap();

    // ToolFinished clears the label; the newest tool replaces it under the
    // same draft id once the throttle window elapsed.
    surface.emit(&env(
        3,
        AgentEvent::ToolFinished {
            id: "t1".into(),
            tool: "bash".into(),
            ok: true,
            ms: 3,
            error: None,
            output: None,
        },
    ));
    tokio::time::sleep(Duration::from_millis(1100)).await;
    surface.emit(&env(
        4,
        AgentEvent::ToolStarted {
            id: "t2".into(),
            tool: "web_search".into(),
            detail: "rust news".into(),
        },
    ));
    let next = server
        .await_capture(
            |c| {
                c.method == "sendMessageDraft"
                    && c.body["text"].as_str() == Some("⋯ searching the web")
            },
            Duration::from_secs(30),
        )
        .expect("newest tool label");
    assert_eq!(next.body["draft_id"].as_i64(), Some(draft_id));

    // Scheduled turns: no draft for tool progress or streamed text.
    let (cron_server, cron_base) = FakeBotServer::spawn();
    let cron = TelegramSurface::new(cron_base, "tok-cron".to_string(), Some(7), None);
    cron.emit(&env(
        1,
        AgentEvent::TurnStarted {
            turn: String::new(),
            source: "cron:task_1".into(),
        },
    ));
    cron.emit(&env(
        2,
        AgentEvent::ToolStarted {
            id: "t1".into(),
            tool: "bash".into(),
            detail: "ls".into(),
        },
    ));
    cron.emit(&env(
        3,
        AgentEvent::Delta {
            text: "scheduled text ".repeat(6),
        },
    ));
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(
        cron_server
            .captured()
            .iter()
            .all(|c| c.method != "sendMessageDraft"),
        "no drafts for scheduled turns: {:?}",
        cron_server.captured()
    );
}

/// 3.3: the skill-proposal card's Accept runs the same path as
/// `/skills accept <id>` — the SKILL.md lands under
/// `$KA_AGENT_HOME/skills/<name>/` and the store row turns accepted.
/// `std::env::set_var` is unsafe (forbidden crate-wide), so the body
/// re-executes this test with `KA_AGENT_HOME` pointed at a temp dir.
#[tokio::test(flavor = "multi_thread")]
async fn skill_proposal_card_accepts_and_installs() {
    if std::env::var_os("KA_TG_SKILL_CHILD").is_some() {
        skill_proposal_accept_body().await;
        return;
    }
    let home = temp_dir();
    std::fs::create_dir_all(&home).unwrap();
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "skill_proposal_card_accepts_and_installs",
            "--nocapture",
        ])
        .env("KA_TG_SKILL_CHILD", "1")
        .env("KA_AGENT_HOME", &home)
        .env("XDG_CONFIG_HOME", home.join("xdg"))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "child failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let installed = home.join("skills/review-helper/SKILL.md");
    let body = std::fs::read_to_string(&installed)
        .unwrap_or_else(|e| panic!("{} must exist after accept: {e}", installed.display()));
    assert!(body.contains("name: review-helper"), "{body}");
    assert!(body.contains("Read the diff first."), "{body}");
}

async fn skill_proposal_accept_body() {
    let mut stack = spawn_channel(vec![42], "tok-skill").await;
    // The operator's chat is known once they wrote.
    stack.server.push_text_message(1, 7, 42, "/status");
    stack
        .server
        .await_capture(|c| c.method == "sendMessage", Duration::from_secs(30))
        .expect("status reply");

    let id = "skill_ab12cd34";
    stack
        .store
        .add_skill_candidate(
            id,
            "review-helper",
            "Helps with code review",
            "Read the diff first.",
        )
        .unwrap();
    stack.runtime.emit(AgentEvent::SkillProposal {
        id: id.into(),
        name: "review-helper".into(),
        description: "Helps with code review".into(),
    });
    let card = stack
        .server
        .await_capture(
            |c| {
                c.method == "sendMessage"
                    && c.body["text"]
                        .as_str()
                        .unwrap_or("")
                        .contains("Proposed skill: review-helper")
            },
            Duration::from_secs(30),
        )
        .expect("skill card");
    let keyboard = &card.body["reply_markup"]["inline_keyboard"][0];
    let accept = keyboard[0]["callback_data"].as_str().unwrap().to_string();
    let reject = keyboard[1]["callback_data"].as_str().unwrap().to_string();
    assert_eq!(accept, format!("sk:a:{id}"));
    assert_eq!(reject, format!("sk:r:{id}"));
    assert!(accept.len() <= 64 && reject.len() <= 64);

    stack.server.push_callback(2, 7, 42, &accept);
    let answered = stack
        .server
        .await_capture(
            |c| c.method == "answerCallbackQuery",
            Duration::from_secs(30),
        )
        .expect("callback answered");
    assert_eq!(answered.body["text"].as_str(), Some("accepted"));
    let edited = stack
        .server
        .await_capture(|c| c.method == "editMessageText", Duration::from_secs(30))
        .expect("card outcome");
    let text = edited.body["text"].as_str().unwrap_or("");
    assert!(
        text.contains("installed and enabled skill review-helper"),
        "outcome text: {text}"
    );
    // The store row is accepted (no longer pending).
    assert!(stack.store.pending_skill_candidates().unwrap().is_empty());
    let conn = rusqlite::Connection::open(&stack.db_path).unwrap();
    let status: String = conn
        .query_row(
            "SELECT status FROM skill_candidates WHERE id = ?1",
            [id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(status, "accepted");

    // M4: a double tap is a no-op — the second press answers "already
    // installed" instead of rewriting the card's installed outcome.
    stack.server.push_callback(3, 7, 42, &accept);
    let second = stack
        .server
        .await_capture(
            |c| {
                c.method == "answerCallbackQuery"
                    && c.body["text"].as_str() == Some("already installed")
            },
            Duration::from_secs(30),
        )
        .expect("second press answered as already installed");
    assert!(second.body["callback_query_id"].as_str().is_some());
    tokio::time::sleep(Duration::from_millis(400)).await;
    let edits = stack
        .server
        .captured()
        .iter()
        .filter(|c| c.method == "editMessageText")
        .count();
    assert_eq!(edits, 1, "the card keeps its installed outcome");
    let accepted: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM skill_candidates WHERE status = 'accepted'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(accepted, 1, "one install, not two");
    stop(&mut stack).await;
}

/// `/skills accept <id>` refuses a proposal whose body carries `!`command``
/// lines: nothing lands in the library, the row stays pending.
#[tokio::test(flavor = "multi_thread")]
async fn skill_proposal_with_shell_lines_is_refused() {
    if std::env::var_os("KA_TG_SKILLLINE_CHILD").is_some() {
        skill_proposal_shell_lines_body().await;
        return;
    }
    let home = temp_dir();
    std::fs::create_dir_all(&home).unwrap();
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "skill_proposal_with_shell_lines_is_refused",
            "--nocapture",
        ])
        .env("KA_TG_SKILLLINE_CHILD", "1")
        .env("KA_AGENT_HOME", &home)
        .env("XDG_CONFIG_HOME", home.join("xdg"))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "child failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !home.join("skills/deploy-now").exists(),
        "a refused proposal never lands in the library"
    );
}

async fn skill_proposal_shell_lines_body() {
    let mut stack = spawn_channel(vec![42], "tok-skillline").await;
    stack.server.push_text_message(1, 7, 42, "/status");
    stack
        .server
        .await_capture(|c| c.method == "sendMessage", Duration::from_secs(30))
        .expect("status reply");
    stack
        .store
        .add_skill_candidate(
            "skill_line99",
            "deploy-now",
            "Deploys fast",
            "Tag, then:\n! `git push --force`\n",
        )
        .unwrap();
    stack
        .server
        .push_text_message(2, 7, 42, "/skills accept skill_line99");
    let reply = stack
        .server
        .await_capture(
            |c| {
                c.method == "sendMessage"
                    && c.body["text"]
                        .as_str()
                        .unwrap_or("")
                        .contains("runs shell commands without approval")
            },
            Duration::from_secs(30),
        )
        .expect("refusal reply");
    let text = reply.body["text"].as_str().unwrap_or("");
    assert!(text.contains("(lines 2)"), "{text}");
    assert!(
        stack
            .store
            .pending_skill_candidates()
            .unwrap()
            .iter()
            .any(|c| c.id == "skill_line99"),
        "the refused proposal stays pending"
    );
    assert!(
        !ka_agent_core::layout::base_dir()
            .join("skills/deploy-now")
            .exists(),
        "nothing installed"
    );
    stop(&mut stack).await;
}

// ---------------------------------------------------------------------------
// v2 B1–B7: captions, albums, unsupported media, deep-link pairing,
// upload actions, inline video, bot profile.
// ---------------------------------------------------------------------------

/// A private photo message with an optional caption and media group, as
/// the Bot API shapes it (size-ascending variants).
fn push_photo_message(
    server: &FakeBotServer,
    update_id: i64,
    chat_id: i64,
    user_id: i64,
    file_id: &str,
    caption: Option<&str>,
    media_group_id: Option<&str>,
) {
    let mut message = json!({
        "message_id": update_id,
        "from": { "id": user_id, "is_bot": false },
        "chat": { "id": chat_id, "type": "private" },
        "date": 0,
        "photo": [
            { "file_id": format!("{file_id}-small"), "width": 90, "height": 90 },
            { "file_id": file_id, "width": 1280, "height": 720 },
        ],
    });
    if let Some(caption) = caption {
        message["caption"] = json!(caption);
    }
    if let Some(group) = media_group_id {
        message["media_group_id"] = json!(group);
    }
    server.push_update(json!({ "update_id": update_id, "message": message }));
}

/// B5: startup sets the bot profile beside the command menu — the
/// empty-chat "What can this bot do?" text and the chat-list blurb.
#[tokio::test(flavor = "multi_thread")]
async fn startup_sets_the_bot_profile_descriptions() {
    let mut stack = spawn_channel(vec![42], "tok-profile").await;
    // The command menu: Telegram rejects the whole call (`BOT_COMMAND_INVALID`)
    // unless every name is `[a-z0-9_]{1,32}` and there are 1–100 of them.
    let menu = stack
        .server
        .await_capture(|c| c.method == "setMyCommands", Duration::from_secs(5))
        .expect("setMyCommands at startup");
    let names: Vec<&str> = menu.body["commands"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["command"].as_str().unwrap())
        .collect();
    assert!(!names.is_empty() && names.len() <= 100, "{menu:?}");
    for name in &names {
        assert!(
            !name.is_empty()
                && name.len() <= 32
                && name
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
            "{name} is not a command name Telegram accepts"
        );
    }
    assert!(names.contains(&"skill_doctor"), "{names:?}");
    let description = stack
        .server
        .await_capture(|c| c.method == "setMyDescription", Duration::from_secs(5))
        .expect("setMyDescription at startup");
    assert!(
        !description.body["description"]
            .as_str()
            .unwrap_or("")
            .is_empty(),
        "non-empty description: {:?}",
        description.body
    );
    let short = stack
        .server
        .await_capture(
            |c| c.method == "setMyShortDescription",
            Duration::from_secs(5),
        )
        .expect("setMyShortDescription at startup");
    let blurb = short.body["description"].as_str().unwrap_or("");
    assert!(!blurb.is_empty(), "non-empty blurb: {blurb:?}");
    assert!(blurb.chars().count() <= 120, "blurb over the 120 cap");
    stop(&mut stack).await;
}

/// B2: a video note is refused with a visible `! [media] …` reply — no
/// turn, no 👀 receipt, never a silent drop.
#[tokio::test(flavor = "multi_thread")]
async fn video_note_gets_an_unsupported_reply_and_no_turn() {
    let mut stack = spawn_channel(vec![42], "tok-vnote").await;
    stack.server.push_update(json!({
        "update_id": 1,
        "message": {
            "message_id": 1,
            "from": { "id": 42, "is_bot": false },
            "chat": { "id": 7, "type": "private" },
            "date": 0,
            "video_note": { "file_id": "vn-1", "duration": 8, "length": 240 },
        }
    }));
    let reply = stack
        .server
        .await_capture(
            |c| {
                c.method == "sendMessage"
                    && c.body["text"].as_str().unwrap_or("").contains("video note")
            },
            Duration::from_secs(5),
        )
        .expect("unsupported media refusal");
    assert_eq!(
        reply.body["text"].as_str(),
        Some("! [media] video note isn't supported yet")
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    let reacted = stack
        .server
        .captured()
        .iter()
        .any(|c| c.method == "setMessageReaction");
    assert!(!reacted, "no 👀 receipt for unsupported media");
    stop(&mut stack).await;
}

/// B1: a captioned photo is the operator's message — 👀 receipt and a
/// submitted turn — not a bare "saved" ack. (The engine turn itself is
/// asserted app-level; here the submission path is.)
#[tokio::test(flavor = "multi_thread")]
async fn captioned_photo_is_submitted_not_acked() {
    let mut stack = spawn_channel(vec![42], "tok-cap").await;
    stack
        .server
        .push_file("f-cap-1", "photos/f-cap-1.jpg", b"jpegbytes");
    push_photo_message(
        &stack.server,
        1,
        7,
        42,
        "f-cap-1",
        Some("what is this?"),
        None,
    );
    let reaction = stack
        .server
        .await_capture(|c| c.method == "setMessageReaction", Duration::from_secs(5))
        .expect("👀 on the captioned photo");
    assert_eq!(reaction.body["message_id"].as_i64(), Some(1));
    tokio::time::sleep(Duration::from_millis(400)).await;
    let acked = stack.server.captured().into_iter().any(|c| {
        c.method == "sendMessage"
            && c.body["text"]
                .as_str()
                .unwrap_or("")
                .contains("saved attachments/")
    });
    assert!(!acked, "a captioned photo is not answered with a bare ack");
    stop(&mut stack).await;
}

/// B7: a three-photo album (one `media_group_id`) is saved in full and
/// answered once, naming every `@attachments/…` ref.
#[tokio::test(flavor = "multi_thread")]
async fn album_of_three_photos_gets_one_ack_naming_every_ref() {
    let mut stack = spawn_channel(vec![42], "tok-album").await;
    for i in 1..=3 {
        stack.server.push_file(
            &format!("f-alb-{i}"),
            &format!("photos/alb{i}.jpg"),
            b"jpeg",
        );
    }
    for i in 1..=3 {
        push_photo_message(
            &stack.server,
            i,
            7,
            42,
            &format!("f-alb-{i}"),
            None,
            Some("mg-1"),
        );
    }
    let ack = stack
        .server
        .await_capture(
            |c| {
                c.method == "sendMessage"
                    && c.body["text"]
                        .as_str()
                        .unwrap_or("")
                        .starts_with("saved 3 files")
            },
            Duration::from_secs(5),
        )
        .expect("one ack for the whole album");
    let text = ack.body["text"].as_str().unwrap_or("");
    assert_eq!(
        text.matches("attachments/photo-").count(),
        3,
        "names every ref: {text}"
    );
    // The debounce must fold the whole album into that one reply.
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let acks = stack
        .server
        .captured()
        .into_iter()
        .filter(|c| {
            c.method == "sendMessage" && c.body["text"].as_str().unwrap_or("").contains("saved")
        })
        .count();
    assert_eq!(acks, 1, "exactly one ack for the album");
    let dir = stack.runtime.workspace_for(&op()).join("attachments");
    let files = std::fs::read_dir(&dir).unwrap().flatten().count();
    assert_eq!(files, 3, "every album member lands on disk");
    stop(&mut stack).await;
}

/// B7+B1: a caption on any album member turns the single flush into one
/// caption turn (one 👀 on the captioned member) — never per-photo acks.
#[tokio::test(flavor = "multi_thread")]
async fn album_with_caption_submits_one_turn_not_per_photo_acks() {
    let mut stack = spawn_channel(vec![42], "tok-alb-cap").await;
    for i in 1..=3 {
        stack
            .server
            .push_file(&format!("f-ac-{i}"), &format!("photos/ac{i}.jpg"), b"jpeg");
    }
    push_photo_message(&stack.server, 1, 7, 42, "f-ac-1", None, Some("mg-2"));
    push_photo_message(
        &stack.server,
        2,
        7,
        42,
        "f-ac-2",
        Some("look at these three"),
        Some("mg-2"),
    );
    push_photo_message(&stack.server, 3, 7, 42, "f-ac-3", None, Some("mg-2"));
    let reaction = stack
        .server
        .await_capture(|c| c.method == "setMessageReaction", Duration::from_secs(5))
        .expect("one 👀 for the album's caption");
    // The receipt lands on the captioned member, not the first one.
    assert_eq!(reaction.body["message_id"].as_i64(), Some(2));
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let reactions = stack
        .server
        .captured()
        .iter()
        .filter(|c| c.method == "setMessageReaction")
        .count();
    assert_eq!(reactions, 1, "the album is one turn, not three");
    let acks = stack.server.captured().into_iter().any(|c| {
        c.method == "sendMessage" && c.body["text"].as_str().unwrap_or("").contains("saved")
    });
    assert!(!acks, "a captioned album is not answered with acks");
    let dir = stack.runtime.workspace_for(&op()).join("attachments");
    let files = std::fs::read_dir(&dir).unwrap().flatten().count();
    assert_eq!(files, 3, "every album member lands on disk");
    stop(&mut stack).await;
}

/// B3: a `t.me/<bot>?start=<code>` deep link pairs the sender — no
/// `/pair` typing needed.
#[tokio::test(flavor = "multi_thread")]
async fn start_deep_link_pairs_the_sender() {
    let mut stack = spawn_channel(vec![], "tok-deep-ok").await;
    let code = ka_agent_channels::pairing::issue(&stack.store, "telegram").unwrap();
    stack
        .server
        .push_text_message(1, 7, 55, &format!("/start {code}"));
    let welcome = stack
        .server
        .await_capture(
            |c| {
                c.method == "sendMessage"
                    && c.body["text"].as_str().unwrap_or("").contains("✓ Paired")
            },
            Duration::from_secs(5),
        )
        .expect("the deep link pairs and welcomes");
    assert_eq!(welcome.body["chat_id"].as_i64(), Some(7));
    assert!(stack.store.is_linked("telegram", "55").unwrap());
    stop(&mut stack).await;
}

/// B3: a wrong deep-link payload burns an attempt exactly like a wrong
/// `/pair` — no welcome, never the hourly owner hint — and the code
/// still redeems afterwards.
#[tokio::test(flavor = "multi_thread")]
async fn start_deep_link_wrong_payload_burns_an_attempt() {
    let mut stack = spawn_channel(vec![], "tok-deep-bad").await;
    let code = ka_agent_channels::pairing::issue(&stack.store, "telegram").unwrap();
    stack
        .server
        .push_text_message(1, 7, 56, "/start WRONGWRONG");
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(
        !stack.store.is_linked("telegram", "56").unwrap(),
        "a wrong payload never links"
    );
    let raw = stack
        .store
        .meta_get(ka_agent_channels::pairing::PAIRING_KEY)
        .unwrap()
        .unwrap_or_default();
    assert!(
        raw.contains("\"attempts\":1"),
        "the wrong payload burned one attempt: {raw}"
    );
    let answered = stack.server.captured().into_iter().any(|c| {
        c.method == "sendMessage"
            && c.body["text"]
                .as_str()
                .is_some_and(|t| t.contains("✓ Paired") || t.contains("private assistant"))
    });
    assert!(
        !answered,
        "neither the welcome nor the hourly START_REPLY answers a failed deep link"
    );
    // One burned attempt leaves four: the right code still pairs.
    stack
        .server
        .push_text_message(2, 7, 56, &format!("/start {code}"));
    stack
        .server
        .await_capture(
            |c| {
                c.method == "sendMessage"
                    && c.body["text"].as_str().unwrap_or("").contains("✓ Paired")
            },
            Duration::from_secs(5),
        )
        .expect("the code still redeems after a burned attempt");
    assert!(stack.store.is_linked("telegram", "56").unwrap());
    stop(&mut stack).await;
}

/// B4: outgoing files fire the matching `upload_*` chat action once,
/// before the send — the phone shows an upload instead of "typing…".
#[tokio::test(flavor = "multi_thread")]
async fn file_event_fires_the_upload_action_before_the_send() {
    let (server, base) = FakeBotServer::spawn();
    let surface = TelegramSurface::new(base, "tok-upload".to_string(), Some(7), None);
    let dir = temp_dir();
    std::fs::create_dir_all(&dir).unwrap();

    let png = dir.join("pixel.png");
    std::fs::write(&png, b"\x89PNG fake").unwrap();
    surface.emit(&env(
        1,
        AgentEvent::File {
            path: png.to_string_lossy().into_owned(),
            name: "pixel.png".into(),
            caption: String::new(),
        },
    ));
    server
        .await_capture(
            |c| c.method == "sendChatAction" && c.body["action"].as_str() == Some("upload_photo"),
            Duration::from_secs(30),
        )
        .expect("upload_photo action");
    server
        .await_capture(|c| c.method == "sendPhoto", Duration::from_secs(30))
        .expect("photo goes out");
    let positions = server.captured();
    let action = positions
        .iter()
        .position(|c| {
            c.method == "sendChatAction" && c.body["action"].as_str() == Some("upload_photo")
        })
        .unwrap();
    let sent = positions
        .iter()
        .position(|c| c.method == "sendPhoto")
        .unwrap();
    assert!(action < sent, "upload_photo precedes sendPhoto");

    let txt = dir.join("notes.txt");
    std::fs::write(&txt, b"words").unwrap();
    surface.emit(&env(
        2,
        AgentEvent::File {
            path: txt.to_string_lossy().into_owned(),
            name: "notes.txt".into(),
            caption: String::new(),
        },
    ));
    server
        .await_capture(
            |c| {
                c.method == "sendChatAction" && c.body["action"].as_str() == Some("upload_document")
            },
            Duration::from_secs(30),
        )
        .expect("upload_document action");
    let doc = server
        .await_capture(|c| c.method == "sendDocument", Duration::from_secs(30))
        .expect("document goes out");
    let raw = doc.raw.as_deref().unwrap_or("");
    assert!(
        raw.contains("name=\"document\"; filename=\"notes.txt\""),
        "{raw}"
    );
}

/// B6: videos and GIFs go out inline (`sendVideo` / `sendAnimation`) with
/// their captions; a refused inline send falls back to a document, so the
/// file is never lost.
#[tokio::test(flavor = "multi_thread")]
async fn video_and_gif_go_out_inline_with_document_fallback() {
    let (server, base) = FakeBotServer::spawn();
    let surface = TelegramSurface::new(base, "tok-video".to_string(), Some(7), None);
    let dir = temp_dir();
    std::fs::create_dir_all(&dir).unwrap();

    let mp4 = dir.join("clip.mp4");
    std::fs::write(&mp4, b"\0\0\0\x18ftypmp42fake").unwrap();
    surface.emit(&env(
        1,
        AgentEvent::File {
            path: mp4.to_string_lossy().into_owned(),
            name: "clip.mp4".into(),
            caption: "the recording".into(),
        },
    ));
    let video = server
        .await_capture(|c| c.method == "sendVideo", Duration::from_secs(30))
        .expect("mp4 goes out via sendVideo");
    let raw = video.raw.as_deref().unwrap_or("");
    assert!(
        raw.contains("name=\"video\"; filename=\"clip.mp4\""),
        "video part: {raw}"
    );
    assert!(raw.contains("video/mp4"), "video content type: {raw}");
    assert!(raw.contains("the recording"), "caption rides along: {raw}");

    let gif = dir.join("loop.gif");
    std::fs::write(&gif, b"GIF89a fake").unwrap();
    surface.emit(&env(
        2,
        AgentEvent::File {
            path: gif.to_string_lossy().into_owned(),
            name: "loop.gif".into(),
            caption: String::new(),
        },
    ));
    let animation = server
        .await_capture(|c| c.method == "sendAnimation", Duration::from_secs(30))
        .expect("gif goes out via sendAnimation");
    let raw = animation.raw.as_deref().unwrap_or("");
    assert!(
        raw.contains("name=\"animation\"; filename=\"loop.gif\""),
        "animation part: {raw}"
    );

    // A refused sendVideo must not lose the file: the document fallback.
    server.fail_method("sendVideo", 400, None, 1);
    let mp4b = dir.join("clip2.mp4");
    std::fs::write(&mp4b, b"\0\0\0\x18ftypmp42fake").unwrap();
    surface.emit(&env(
        3,
        AgentEvent::File {
            path: mp4b.to_string_lossy().into_owned(),
            name: "clip2.mp4".into(),
            caption: String::new(),
        },
    ));
    let doc = server
        .await_capture(
            |c| {
                c.method == "sendDocument"
                    && c.raw.as_deref().is_some_and(|r| r.contains("clip2.mp4"))
            },
            Duration::from_secs(30),
        )
        .expect("refused sendVideo falls back to a document");
    let raw = doc.raw.as_deref().unwrap_or("");
    assert!(
        raw.contains("name=\"document\"; filename=\"clip2.mp4\""),
        "{raw}"
    );
}

// ---------------------------------------------------------------------------
// Error cards, cleanup tracking, 429 send retry, new pickers
// ---------------------------------------------------------------------------

/// A retryable rate-limit error renders as a structured HTML card with
/// the ↻ Retry keyboard.
#[tokio::test(flavor = "multi_thread")]
async fn rate_limit_error_renders_card_with_retry_button() {
    let (server, base) = FakeBotServer::spawn();
    let surface = TelegramSurface::new(base, "tok-card".to_string(), Some(7), None);
    surface.emit(&env(
        1,
        AgentEvent::Error {
            class: "rate_limit".into(),
            message: "provider says slow down <batch 42>".into(),
            retryable: true,
        },
    ));
    let card = server
        .await_capture(
            |c| c.method == "sendMessage" && c.body["parse_mode"].as_str() == Some("HTML"),
            Duration::from_secs(5),
        )
        .expect("error card sent as HTML");
    let text = card.body["text"].as_str().unwrap_or("");
    assert!(text.contains("<b>⏳ Rate limited</b>"), "{text}");
    assert!(
        text.contains("&lt;batch 42&gt;"),
        "detail is escaped: {text}"
    );
    assert!(
        text.contains("<code>"),
        "detail rides in a code block: {text}"
    );
    assert_eq!(
        card.body["reply_markup"]["inline_keyboard"][0][0]["callback_data"],
        json!("retry:last")
    );
}

/// A non-retryable error (auth) renders the card without any keyboard.
#[tokio::test(flavor = "multi_thread")]
async fn auth_error_card_has_no_retry_button() {
    let (server, base) = FakeBotServer::spawn();
    let surface = TelegramSurface::new(base, "tok-auth".to_string(), Some(7), None);
    surface.emit(&env(
        1,
        AgentEvent::Error {
            class: "auth".into(),
            message: "401 from provider".into(),
            retryable: false,
        },
    ));
    let card = server
        .await_capture(
            |c| {
                c.method == "sendMessage"
                    && c.body["text"]
                        .as_str()
                        .is_some_and(|t| t.contains("Provider rejected"))
            },
            Duration::from_secs(5),
        )
        .expect("auth card sent");
    assert!(
        card.body["reply_markup"].is_null(),
        "no keyboard on a non-retryable card"
    );
}

/// A successful turn deletes the error/notice cards recorded before it.
#[tokio::test(flavor = "multi_thread")]
async fn successful_turn_auto_deletes_stale_cards() {
    let (server, base) = FakeBotServer::spawn();
    let surface = TelegramSurface::new(base, "tok-auto".to_string(), Some(7), None);
    surface.emit(&env(
        1,
        AgentEvent::Error {
            class: "network".into(),
            message: "connection reset".into(),
            retryable: true,
        },
    ));
    server
        .await_capture(
            |c| c.method == "sendMessage" && !c.body["parse_mode"].is_null(),
            Duration::from_secs(5),
        )
        .expect("error card sent");
    // The boundary is the turn's start clock: let it move past the
    // card's event-time stamp with margin (the ring entry is stamped at
    // emit time, but the send may still be completing).
    tokio::time::sleep(Duration::from_millis(300)).await;
    surface.emit(&env(
        2,
        AgentEvent::TurnStarted {
            turn: "turn_x".into(),
            source: "telegram:7".into(),
        },
    ));
    surface.emit(&finished(3));
    server
        .await_capture(|c| c.method == "deleteMessage", Duration::from_secs(5))
        .expect("the stale error card was deleted after the successful turn");
}

/// `/cleanup` deletes every tracked card and reports the count.
#[tokio::test(flavor = "multi_thread")]
async fn cleanup_command_deletes_tracked_messages() {
    let mut stack = spawn_channel(vec![42], "tok-clean").await;
    // Learn the chat with a harmless command first: a surface with no
    // chat yet cannot send (or track) anything.
    stack.server.push_text_message(1, 7, 42, "/status");
    stack
        .server
        .await_capture(
            |c| c.method == "sendMessage" && c.body["chat_id"].as_i64() == Some(7),
            Duration::from_secs(10),
        )
        .expect("chat learned");
    // One error card through the runtime's own surface: the channel's
    // `/cleanup` drains exactly this tracked message.
    stack.surface.emit(&env(
        1,
        AgentEvent::Error {
            class: "network".into(),
            message: "connection reset".into(),
            retryable: true,
        },
    ));
    stack
        .server
        .await_capture(
            |c| {
                c.method == "sendMessage"
                    && c.body["text"]
                        .as_str()
                        .is_some_and(|t| t.contains("Can't reach"))
            },
            Duration::from_secs(10),
        )
        .expect("error card sent");
    stack.server.push_text_message(2, 7, 42, "/cleanup");
    stack
        .server
        .await_capture(|c| c.method == "deleteMessage", Duration::from_secs(10))
        .expect("cleanup deleted the tracked card");
    let reply = stack
        .server
        .await_capture(
            |c| {
                c.method == "sendMessage"
                    && c.body["text"]
                        .as_str()
                        .is_some_and(|t| t.starts_with("removed "))
            },
            Duration::from_secs(10),
        )
        .expect("cleanup reported what it removed");
    assert!(
        reply.body["text"]
            .as_str()
            .unwrap()
            .contains("1 message(s)"),
        "{:?}",
        reply.body["text"]
    );
    stop(&mut stack).await;
}

/// A 429 on a send waits what the answer asks and retries exactly once:
/// the capture holds both the refused request and the successful retry.
#[tokio::test(flavor = "multi_thread")]
async fn send_retries_once_on_flood_control() {
    let (server, base) = FakeBotServer::spawn();
    let surface = TelegramSurface::new(base, "tok-429b".to_string(), Some(7), None);
    server.fail_method("sendMessage", 429, Some(1), 1);
    surface.emit(&env(
        1,
        AgentEvent::Notice {
            text: "must arrive".into(),
        },
    ));
    // The refused request carries the same body as the retry, so wait
    // for both to land in the capture rather than matching on text.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let sends = server
            .captured()
            .iter()
            .filter(|c| c.method == "sendMessage" && c.body["text"].as_str() == Some("must arrive"))
            .count();
        if sends >= 2 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "refused request and retry never both appeared: {:?}",
            server.captured()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// `/queue` renders a card whose ✕ removes exactly that queued message.
#[tokio::test(flavor = "multi_thread")]
async fn queue_picker_removes_one_item() {
    let mut stack = spawn_channel(vec![42], "tok-qp").await;
    let sid = stack.runtime.session_id_for(&op()).unwrap();
    let item = ka_agent_core::QueueItem::new(sid.clone(), "queued question".into(), "telegram:42");
    stack.store.enqueue(&item).unwrap();
    stack.server.push_text_message(1, 7, 42, "/queue");
    let card = stack
        .server
        .await_capture(
            |c| {
                c.method == "sendMessage"
                    && c.body["text"]
                        .as_str()
                        .is_some_and(|t| t.contains("queued question"))
            },
            Duration::from_secs(10),
        )
        .expect("queue card sent");
    let data = card.body["reply_markup"]["inline_keyboard"][0][0]["callback_data"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(data.starts_with("qx:"), "{data}");
    assert!(data.len() <= 64);
    stack.server.push_callback(2, 7, 42, &data);
    stack
        .server
        .await_capture(
            |c| c.method == "answerCallbackQuery" && c.body["text"].as_str() == Some("removed"),
            Duration::from_secs(10),
        )
        .expect("removal toasted");
    assert_eq!(
        stack.store.queue_len(&sid).unwrap(),
        0,
        "queue is empty now"
    );
    stop(&mut stack).await;
}

/// `/queue` renders a card whose `↑` promotes one queued message: the card
/// re-renders with the reordered list and the store's head is the promoted
/// item (`qu:` callback, beside `queue_picker_removes_one_item`).
#[tokio::test(flavor = "multi_thread")]
async fn queue_card_promotes_one_item() {
    let mut stack = spawn_channel(vec![42], "tok-qup").await;
    let sid = stack.runtime.session_id_for(&op()).unwrap();
    let first = ka_agent_core::QueueItem::new(sid.clone(), "first queued".into(), "telegram:42");
    let mut second =
        ka_agent_core::QueueItem::new(sid.clone(), "second queued".into(), "telegram:42");
    second.enqueued_ms += 10; // deterministic order regardless of clock granularity
    stack.store.enqueue(&first).unwrap();
    stack.store.enqueue(&second).unwrap();
    stack.server.push_text_message(1, 7, 42, "/queue");
    let card = stack
        .server
        .await_capture(
            |c| {
                c.method == "sendMessage"
                    && c.body["text"]
                        .as_str()
                        .is_some_and(|t| t.contains("second queued"))
            },
            Duration::from_secs(10),
        )
        .expect("queue card sent");
    // Each row is a [✕ `qx:…`, ↑ `qu:…`] pair; take row 2's promote button.
    let rows = card.body["reply_markup"]["inline_keyboard"]
        .as_array()
        .unwrap();
    let up = rows[1]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|b| b["callback_data"].as_str())
        .find(|d| d.starts_with("qu:"))
        .expect("no promote (qu:) button")
        .to_string();
    assert!(up.len() <= 64, "callback data cap");
    stack.server.push_callback(2, 7, 42, &up);
    // The card re-renders with the promoted item first.
    let edited = stack
        .server
        .await_capture(
            |c| {
                c.method == "editMessageText"
                    && c.body["text"]
                        .as_str()
                        .is_some_and(|t| t.contains("second queued"))
            },
            Duration::from_secs(10),
        )
        .expect("card did not re-render with the reordered list");
    let text = edited.body["text"].as_str().unwrap();
    let first_pos = text.find("first queued").expect("first line kept");
    let second_pos = text.find("second queued").expect("promoted line kept");
    assert!(
        second_pos < first_pos,
        "the promoted item must list first: {text}"
    );
    // And the store's head is the promoted item (the next drain submits it).
    let next = stack.store.next_queued(&sid).unwrap().unwrap();
    assert_eq!(next.text, "second queued");
    stop(&mut stack).await;
}

/// `/forget` renders the remembered facts with a ✖ that forgets one.
#[tokio::test(flavor = "multi_thread")]
async fn forget_picker_forgets_one_memory() {
    let mut stack = spawn_channel(vec![42], "tok-fp").await;
    stack
        .runtime
        .remember("allergic to shellfish", "telegram:42", &op())
        .unwrap();
    // Remembering installed the fact into the data-dir mirror; a report
    // compiles without rewriting it.
    stack.runtime.memory_report_for(&op()).unwrap();
    let mirror = ka_agent_runtime::Paths::new(stack.db_path.parent().unwrap().to_path_buf())
        .user_memory(ka_agent_core::OPERATOR_USER)
        .join("MEMORY.md");
    assert!(
        std::fs::read_to_string(&mirror)
            .unwrap()
            .contains("allergic to shellfish")
    );
    stack.server.push_text_message(1, 7, 42, "/forget");
    let card = stack
        .server
        .await_capture(
            |c| {
                c.method == "sendMessage"
                    && c.body["text"]
                        .as_str()
                        .is_some_and(|t| t.contains("allergic"))
            },
            Duration::from_secs(10),
        )
        .expect("forget card sent");
    let data = card.body["reply_markup"]["inline_keyboard"][0][0]["callback_data"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(data.starts_with("fx:"), "{data}");
    stack.server.push_callback(2, 7, 42, &data);
    stack
        .server
        .await_capture(
            |c| {
                c.method == "answerCallbackQuery"
                    && c.body["text"]
                        .as_str()
                        .is_some_and(|t| t.starts_with("forgot "))
            },
            Duration::from_secs(10),
        )
        .expect("forget toasted");
    assert!(
        stack.runtime.memory_entries(&op()).unwrap().is_empty(),
        "the memory is gone"
    );
    // Both copies of the compiled memory are over it.
    let mirrored = std::fs::read_to_string(&mirror).unwrap();
    assert!(
        !mirrored.contains("allergic to shellfish"),
        "the mirrored compile still has it:\n{mirrored}"
    );
    stop(&mut stack).await;
}

/// `/skills` with pending proposals renders the existing sk: buttons.
#[tokio::test(flavor = "multi_thread")]
async fn skills_picker_lists_pending_proposals() {
    let mut stack = spawn_channel(vec![42], "tok-sp").await;
    stack
        .store
        .add_skill_candidate("skill_ab12", "reviewer", "reviews diffs", "body")
        .unwrap();
    stack.server.push_text_message(1, 7, 42, "/skills");
    let card = stack
        .server
        .await_capture(
            |c| {
                c.method == "sendMessage"
                    && c.body["text"]
                        .as_str()
                        .is_some_and(|t| t.contains("reviewer"))
            },
            Duration::from_secs(10),
        )
        .expect("skills card sent");
    let flat: Vec<&str> = card.body["reply_markup"]["inline_keyboard"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|r| r.as_array().unwrap())
        .filter_map(|b| b["callback_data"].as_str())
        .collect();
    assert!(flat.contains(&"sk:a:skill_ab12"), "{flat:?}");
    assert!(flat.contains(&"sk:r:skill_ab12"), "{flat:?}");
    stop(&mut stack).await;
}

/// M3b: a refused final send marks the outbox row `failed` — the retry
/// pass's input — instead of dropping it. No chat is known here on
/// purpose either: before the fix a chunk with no known chat was
/// silently discarded and never retried.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_final_chunk_marks_the_outbox_row_failed() {
    let (server, base) = FakeBotServer::spawn();
    server.fail_method("sendMessage", 500, None, 30);
    let dir = temp_dir();
    let store = Arc::new(Store::open(&dir.join("state.db")).unwrap());
    let session = ka_agent_core::Session::new(dir.clone());
    store.insert_session(&session).unwrap();
    let turn = ka_agent_core::Turn::new(session.id.clone(), "q".into());
    store.insert_turn(&turn).unwrap();
    store
        .push_chunk(&ka_agent_core::OutboxChunk::new(
            turn.id.clone(),
            0,
            "the answer".into(),
        ))
        .unwrap();
    let surface = TelegramSurface::new(
        base,
        "tok-fail".to_string(),
        Some(7),
        Some(Arc::clone(&store)),
    );
    surface.emit(&env(
        1,
        AgentEvent::TurnStarted {
            turn: String::new(),
            source: String::new(),
        },
    ));
    surface.emit(&env(
        2,
        AgentEvent::FinalChunk {
            index: 1,
            turn: turn.id.to_string(),
            text: "the answer".into(),
            last: true,
        },
    ));
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let chunks = store.chunks_for_turn(&turn.id).unwrap();
        let status = chunks[0].status;
        if status == ka_agent_core::OutboxStatus::Failed {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "row never went failed (still {status:?})"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// A send whose answer never came (the connection died after the call
/// went out) is `unconfirmed`: the server may have posted it, so no pass
/// ever re-sends it — a duplicate is worse than the possible loss — and
/// the journal names it.
#[tokio::test(flavor = "multi_thread")]
async fn a_send_with_no_answer_is_unconfirmed_and_never_resent() {
    let (server, base) = FakeBotServer::spawn();
    server.drop_method("sendMessage", 1);
    let dir = temp_dir();
    let store = Arc::new(Store::open(&dir.join("state.db")).unwrap());
    let session = ka_agent_core::Session::new(dir.clone());
    store.insert_session(&session).unwrap();
    let turn = ka_agent_core::Turn::new(session.id.clone(), "q".into());
    store.insert_turn(&turn).unwrap();
    store.set_turn_origin(&turn.id, "telegram:7").unwrap();
    store
        .push_chunk(&ka_agent_core::OutboxChunk::new(
            turn.id.clone(),
            0,
            "the answer".into(),
        ))
        .unwrap();
    let surface = TelegramSurface::new(
        base,
        "tok-drop".to_string(),
        Some(7),
        Some(Arc::clone(&store)),
    );
    surface.emit(&env(
        1,
        AgentEvent::TurnStarted {
            turn: String::new(),
            source: String::new(),
        },
    ));
    surface.emit(&env(
        2,
        AgentEvent::FinalChunk {
            index: 1,
            turn: turn.id.to_string(),
            text: "the answer".into(),
            last: true,
        },
    ));
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let chunks = store.chunks_for_turn(&turn.id).unwrap();
        let status = chunks[0].status;
        if status == ka_agent_core::OutboxStatus::Unconfirmed {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "row never went unconfirmed (still {status:?})"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(store.unconfirmed_chunk_count().unwrap(), 1);
    // no drain and no retry pass reads it back: a second look finds nothing
    assert!(
        store
            .pending_chunks_for_session(&session.id)
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .undelivered_chunks_for_channel("telegram", true)
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .failed_chunks_for_session(&session.id)
            .unwrap()
            .is_empty()
    );
    assert!(store.settle_in_flight_chunks().unwrap().is_empty());
    assert_eq!(
        store.chunks_for_turn(&turn.id).unwrap()[0].status,
        ka_agent_core::OutboxStatus::Unconfirmed
    );
}

/// P6: a final chunk the API takes settles its own outbox row — `sent`,
/// with the API's message id. The runtime's handoff leaves the row
/// `queued` for exactly this report: until it lands, the row is what the
/// next start's drain delivers, so a daemon killed while the send is in
/// flight loses nothing — and a sent one leaves nothing to redeliver.
/// Before the fix the surface never wrote `sent`.
#[tokio::test(flavor = "multi_thread")]
async fn a_delivered_final_chunk_settles_its_outbox_row() {
    let (server, base) = FakeBotServer::spawn();
    let dir = temp_dir();
    let store = Arc::new(Store::open(&dir.join("state.db")).unwrap());
    let session = ka_agent_core::Session::new(dir.clone());
    store.insert_session(&session).unwrap();
    let turn = ka_agent_core::Turn::new(session.id.clone(), "q".into());
    store.insert_turn(&turn).unwrap();
    store
        .push_chunk(&ka_agent_core::OutboxChunk::new(
            turn.id.clone(),
            0,
            "the answer".into(),
        ))
        .unwrap();
    let surface = TelegramSurface::new(
        base,
        "tok-settle".to_string(),
        Some(7),
        Some(Arc::clone(&store)),
    );
    surface.emit(&env(
        1,
        AgentEvent::FinalChunk {
            index: 1,
            turn: turn.id.to_string(),
            text: "the answer".into(),
            last: true,
        },
    ));
    server
        .await_capture(
            |c| {
                c.method == "sendMessage"
                    && c.body["text"]
                        .as_str()
                        .is_some_and(|t| t.contains("the answer"))
            },
            Duration::from_secs(10),
        )
        .expect("answer sent");
    wait_until("the row settles", Duration::from_secs(10), || {
        store.chunks_for_turn(&turn.id).unwrap()[0].status == ka_agent_core::OutboxStatus::Sent
    })
    .await;
    let row = &store.chunks_for_turn(&turn.id).unwrap()[0];
    assert_eq!(
        row.channel_message_id,
        Some(1),
        "the row carries the message the API answered with"
    );
    assert!(
        store
            .pending_chunks_for_session(&session.id)
            .unwrap()
            .is_empty(),
        "a confirmed send leaves nothing for the next start's drain"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// The startup check gates the crash-recovery drain: a `getMe` that fails
/// leaves queued answers untouched until a poll succeeds, then recovers
/// before any new traffic.
#[tokio::test(flavor = "multi_thread")]
async fn the_startup_drain_waits_for_a_reachable_api() {
    let (server, base) = FakeBotServer::spawn();
    let dir = temp_dir();
    let db_path = dir.join("state.db");
    std::fs::create_dir_all(&dir).unwrap();
    let store = Arc::new(Store::open(&db_path).unwrap());
    let session = ka_agent_core::Session::new(dir.clone());
    store.insert_session(&session).unwrap();
    let turn = ka_agent_core::Turn::new(session.id.clone(), "q".into());
    store.insert_turn(&turn).unwrap();
    store
        .push_chunk(&ka_agent_core::OutboxChunk::new(
            turn.id.clone(),
            0,
            "the queued answer".into(),
        ))
        .unwrap();
    server.fail_method("getMe", 500, None, 1);
    let mut stack = spawn_on(
        server,
        base,
        db_path,
        Arc::clone(&store),
        vec![42],
        "tok-defer",
        Some(7),
    );
    wait_until(
        "the deferred recovery sends the queued answer",
        Duration::from_secs(15),
        || !texts_with(&stack.server, "the queued answer").is_empty(),
    )
    .await;
    let calls = stack.server.captured();
    let first_send = calls
        .iter()
        .position(|c| c.method == "sendMessage")
        .expect("a send was captured");
    let first_poll = calls
        .iter()
        .position(|c| c.method == "getUpdates")
        .expect("a poll was captured");
    assert!(
        first_poll < first_send,
        "recovery ran before a successful poll: {calls:?}"
    );
    wait_until("the recovered row settles", Duration::from_secs(10), || {
        store.chunks_for_turn(&turn.id).unwrap()[0].status == ka_agent_core::OutboxStatus::Sent
    })
    .await;
    stop(&mut stack).await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// A recovered send says `in_flight` while the Bot API is answering: a
/// crash after the request left leaves a row the next start settles
/// `unconfirmed` instead of re-sending a possible duplicate.
#[tokio::test(flavor = "multi_thread")]
async fn a_recovered_send_is_in_flight_until_the_api_answers() {
    let (server, base) = FakeBotServer::spawn();
    server.delay_method("sendMessage", 600, 1);
    let dir = temp_dir();
    let db_path = dir.join("state.db");
    std::fs::create_dir_all(&dir).unwrap();
    let store = Arc::new(Store::open(&db_path).unwrap());
    let session = ka_agent_core::Session::new(dir.clone());
    store.insert_session(&session).unwrap();
    let turn = ka_agent_core::Turn::new(session.id.clone(), "q".into());
    store.insert_turn(&turn).unwrap();
    store
        .push_chunk(&ka_agent_core::OutboxChunk::new(
            turn.id.clone(),
            0,
            "the slow answer".into(),
        ))
        .unwrap();
    let mut stack = spawn_on(
        server,
        base,
        db_path,
        Arc::clone(&store),
        vec![42],
        "tok-inflight",
        Some(7),
    );
    wait_until(
        "the recovery send is in flight",
        Duration::from_secs(5),
        || {
            store.chunks_for_turn(&turn.id).unwrap()[0].status
                == ka_agent_core::OutboxStatus::InFlight
        },
    )
    .await;
    wait_until(
        "the API answer settles the row",
        Duration::from_secs(10),
        || store.chunks_for_turn(&turn.id).unwrap()[0].status == ka_agent_core::OutboxStatus::Sent,
    )
    .await;
    stop(&mut stack).await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// P6: the startup drain's refusal is not where a recovered chunk waits
/// for the next start. Its row goes to `failed`, and the poll loop's
/// retry pass redelivers it within a cycle. Before the fix a `queued` row
/// the drain could not send stayed `queued` — pending for a drain that
/// only ever runs at startup.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_startup_drain_is_retried_on_the_poll_loop() {
    let (server, base) = FakeBotServer::spawn();
    let dir = temp_dir();
    let db_path = dir.join("state.db");
    std::fs::create_dir_all(&dir).unwrap();
    let store = Arc::new(Store::open(&db_path).unwrap());
    // The operator's latest session carries an answer no channel
    // confirmed before the last run died.
    let session = ka_agent_core::Session::new(dir.clone());
    store.insert_session(&session).unwrap();
    let turn = ka_agent_core::Turn::new(session.id.clone(), "q".into());
    store.insert_turn(&turn).unwrap();
    store
        .push_chunk(&ka_agent_core::OutboxChunk::new(
            turn.id.clone(),
            0,
            "the interrupted answer".into(),
        ))
        .unwrap();
    // The API refuses the startup drain's attempt, and only that one.
    server.fail_method("sendMessage", 500, None, 1);
    let mut stack = spawn_on(
        server,
        base,
        db_path,
        Arc::clone(&store),
        vec![42],
        "tok-drain",
        Some(7),
    );
    wait_until(
        "the retry pass redelivers it",
        Duration::from_secs(15),
        || texts_with(&stack.server, "the interrupted answer").len() == 2,
    )
    .await;
    wait_until(
        "the redelivery settles the row",
        Duration::from_secs(10),
        || store.chunks_for_turn(&turn.id).unwrap()[0].status == ka_agent_core::OutboxStatus::Sent,
    )
    .await;
    let row = &store.chunks_for_turn(&turn.id).unwrap()[0];
    assert_eq!(row.status, ka_agent_core::OutboxStatus::Sent);
    assert_eq!(
        row.channel_message_id,
        Some(1),
        "the refused attempt spent no message id"
    );
    stop(&mut stack).await;

    let _ = std::fs::remove_dir_all(&dir);
}

/// M3c: the poll loop's retry pass redelivers a `failed` chunk within a
/// poll cycle — the in-run counterpart of the startup drain (SEED §3.7),
/// so a transient refusal costs one poll interval instead of silence
/// until the next restart. The row appears after startup on purpose: the
/// startup drain would otherwise be the one delivering it.
#[tokio::test(flavor = "multi_thread")]
async fn failed_chunks_redeliver_on_the_poll_loop() {
    let mut stack = spawn_channel(vec![42], "tok-retry").await;
    // Adopt the chat first: the retry pass needs a known destination.
    stack.server.push_text_message(1, 7, 42, "/help");
    stack
        .server
        .await_capture(
            |c| {
                c.method == "sendMessage" && c.body["text"].as_str().unwrap_or("").contains("/help")
            },
            Duration::from_secs(10),
        )
        .expect("help sent");

    // The operator's latest session carries a chunk whose send was
    // refused (runtime marked it sent, the surface refused it).
    let session = ka_agent_core::Session::new(stack.db_path.parent().unwrap().to_path_buf());
    stack.store.insert_session(&session).unwrap();
    let turn = ka_agent_core::Turn::new(session.id.clone(), "q".into());
    stack.store.insert_turn(&turn).unwrap();
    stack
        .store
        .push_chunk(&ka_agent_core::OutboxChunk::new(
            turn.id.clone(),
            0,
            "the lost answer".into(),
        ))
        .unwrap();
    stack.store.mark_chunk_failed(&turn.id, 0).unwrap();

    let redelivered = stack
        .server
        .await_capture(
            |c| {
                c.method == "sendMessage"
                    && c.body["text"]
                        .as_str()
                        .is_some_and(|t| t.contains("the lost answer"))
            },
            Duration::from_secs(10),
        )
        .expect("retry pass redelivered the failed chunk");
    assert_eq!(redelivered.body["chat_id"].as_i64(), Some(7));
    let chunks = stack.store.chunks_for_turn(&turn.id).unwrap();
    assert_eq!(
        chunks[0].status,
        ka_agent_core::OutboxStatus::Sent,
        "delivery marks the row sent"
    );
    stop(&mut stack).await;
}

/// A member's answer left in flight at a crash is drained to the member's
/// own chat at the next start: the startup drain reads every session of
/// the channel's turns, not only the operator's latest.
#[tokio::test(flavor = "multi_thread")]
async fn a_members_queued_chunk_is_drained_to_the_members_chat() {
    let (server, base) = FakeBotServer::spawn();
    let dir = temp_dir();
    let db_path = dir.join("state.db");
    std::fs::create_dir_all(&dir).unwrap();
    let store = Arc::new(Store::open(&db_path).unwrap());
    store.link_identity("telegram", "42", "test").unwrap();
    store.link_identity("telegram", "55", "member").unwrap();
    let session = ka_agent_core::Session::new_for_user(dir.clone(), "member", "member");
    store.insert_session(&session).unwrap();
    let turn = ka_agent_core::Turn::new(session.id.clone(), "q".into());
    store.insert_turn(&turn).unwrap();
    store.set_turn_origin(&turn.id, "telegram:55").unwrap();
    store
        .push_chunk(&ka_agent_core::OutboxChunk::new(
            turn.id.clone(),
            0,
            "the member's answer".into(),
        ))
        .unwrap();
    let mut stack = spawn_on(
        server,
        base,
        db_path,
        store,
        vec![42],
        "tok-member-drain",
        None,
    );
    let sent = stack
        .server
        .await_capture(
            |c| {
                c.method == "sendMessage"
                    && c.body["text"]
                        .as_str()
                        .is_some_and(|t| t.contains("the member's answer"))
            },
            Duration::from_secs(10),
        )
        .expect("the member's chunk is drained");
    assert_eq!(
        sent.body["chat_id"].as_i64(),
        Some(55),
        "to the member's own chat"
    );
    assert_eq!(
        stack.store.chunks_for_turn(&turn.id).unwrap()[0].status,
        ka_agent_core::OutboxStatus::Sent
    );
    stop(&mut stack).await;
}

/// `/history` renders the recent turns; ▸ opens one turn's detail.
#[tokio::test(flavor = "multi_thread")]
async fn history_picker_shows_turn_detail() {
    let mut stack = spawn_channel(vec![42], "tok-hp").await;
    let sid = stack.runtime.session_id_for(&op()).unwrap();
    let turn = ka_agent_core::Turn::new(sid.clone(), "what about volcanoes".into());
    stack.store.insert_turn(&turn).unwrap();
    stack
        .store
        .push_chunk(&ka_agent_core::OutboxChunk::new(
            turn.id.clone(),
            0,
            "magma is the answer".into(),
        ))
        .unwrap();
    stack.server.push_text_message(1, 7, 42, "/history");
    let card = stack
        .server
        .await_capture(
            |c| {
                c.method == "sendMessage"
                    && c.body["text"]
                        .as_str()
                        .is_some_and(|t| t.contains("volcanoes"))
            },
            Duration::from_secs(10),
        )
        .expect("history card sent");
    let detail = card.body["reply_markup"]["inline_keyboard"][0][0]["callback_data"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(detail.starts_with("hv:0:"), "{detail}");
    assert!(detail.len() <= 64);
    stack.server.push_callback(2, 7, 42, &detail);
    let shown = stack
        .server
        .await_capture(
            |c| {
                c.method == "editMessageText"
                    && c.body["text"]
                        .as_str()
                        .is_some_and(|t| t.starts_with("> what about"))
            },
            Duration::from_secs(10),
        )
        .expect("the turn detail replaced the card");
    assert!(
        shown.body["text"].as_str().unwrap().contains("magma"),
        "{:?}",
        shown.body["text"]
    );
    stop(&mut stack).await;
}

/// `/approvals` renders pending approvals; with no live worker behind
/// them the decision toasts `expired` (the honest dead-worker path).
#[tokio::test(flavor = "multi_thread")]
async fn approvals_picker_renders_and_answers() {
    let mut stack = spawn_channel(vec![42], "tok-ap").await;
    let sid = stack.runtime.session_id_for(&op()).unwrap();
    let approval = ka_agent_core::Approval::new(
        sid.clone(),
        ka_agent_core::TurnId::generate(),
        ka_agent_core::ApprovalKind::KaAsk {
            ask_id: "ask_1".into(),
            question: "run `rm -rf /tmp/x`?".into(),
            detail: None,
            options: vec!["allow".into(), "deny".into()],
        },
        300,
    );
    stack.store.insert_approval(&approval).unwrap();
    stack.server.push_text_message(1, 7, 42, "/approvals");
    let card = stack
        .server
        .await_capture(
            |c| {
                c.method == "sendMessage"
                    && c.body["text"]
                        .as_str()
                        .is_some_and(|t| t.contains("rm -rf"))
            },
            Duration::from_secs(10),
        )
        .expect("approvals card sent");
    let data = card.body["reply_markup"]["inline_keyboard"][0][0]["callback_data"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(data.starts_with("ap:") && data.ends_with(":y"), "{data}");
    assert!(data.len() <= 64);
    stack.server.push_callback(2, 7, 42, &data);
    stack
        .server
        .await_capture(
            |c| c.method == "answerCallbackQuery" && c.body["text"].as_str() == Some("expired"),
            Duration::from_secs(10),
        )
        .expect("dead-worker decision toasts expired, answered exactly once");
    stop(&mut stack).await;
}

/// `/update`: without a host hook it refuses with the manual remedy;
/// with one, the reply flows verbatim (the hook owns the permission
/// gate and release machinery).
/// The operator: the principal every local surface acts as.
fn op() -> ka_agent_core::Principal {
    ka_agent_core::Principal::operator()
}

#[tokio::test(flavor = "multi_thread")]
async fn update_command_refuses_without_hook_and_dispatches_with_one() {
    let mut stack = spawn_channel(vec![42], "tok-upd").await;
    // No hook registered (this harness builds a bare runtime): /update
    // must name the manual path, never attempt anything.
    stack.server.push_text_message(1, 5, 42, "/update");
    stack
        .server
        .await_capture(
            |c| {
                c.method == "sendMessage"
                    && c.body["text"]
                        .as_str()
                        .is_some_and(|t| t.starts_with("! [update] self-update is not available"))
            },
            Duration::from_secs(5),
        )
        .expect("no-hook refusal names the manual path");
    stack
        .server
        .push_text_message(2, 5, 42, "/update frobnicate");
    stack
        .server
        .await_capture(
            |c| {
                c.method == "sendMessage"
                    && c.body["text"].as_str() == Some("usage: /update [check]")
            },
            Duration::from_secs(5),
        )
        .expect("usage form answered");
    // Registered hook: check and install replies reach the phone.
    stack.runtime.set_updater(Arc::new(|check_only| {
        if check_only {
            Ok("0.1.0 → 9.9.0 available — /update installs it".into())
        } else {
            Ok("0.1.0 → 9.9.0 installed — restarting".into())
        }
    }));
    stack.server.push_text_message(3, 5, 42, "/update check");
    stack
        .server
        .await_capture(
            |c| {
                c.method == "sendMessage"
                    && c.body["text"]
                        .as_str()
                        .is_some_and(|t| t.contains("9.9.0 available"))
            },
            Duration::from_secs(5),
        )
        .expect("check reply flows");
    stack.server.push_text_message(4, 5, 42, "/update");
    stack
        .server
        .await_capture(
            |c| {
                c.method == "sendMessage"
                    && c.body["text"]
                        .as_str()
                        .is_some_and(|t| t.contains("9.9.0 installed"))
            },
            Duration::from_secs(5),
        )
        .expect("install reply flows");
    stop(&mut stack).await;
}

// ---------------------------------------------------------------------------
// Voice out: with `voice.out` on, a settled answer on Telegram is spoken
// as one voice note instead of the text message (docs/contract/telegram.md).
// ---------------------------------------------------------------------------

/// The voice tests share one process-wide switch (`voice::Out::global()`):
/// each holds this for its whole run.
static VOICE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// `[voice]` on a local server at `tts_base`, voice out on.
fn voice_config(tts_base: &str) -> ka_agent_core::Voice {
    ka_agent_core::Voice {
        provider: "local".into(),
        base_url: Some(tts_base.to_string()),
        model: Some("whisper-1".into()),
        out: true,
        out_model: Some("tts-x".into()),
        out_voice: Some("Ann".into()),
    }
}

/// Arm voice out for this process exactly as the daemon does at start.
fn arm_voice_out(voice: &ka_agent_core::Voice) {
    ka_agent_channels::voice::Transcriber::from_config(voice, &std::collections::BTreeMap::new())
        .unwrap();
}

fn final_chunk(seq: u64, index: u32, turn: &str, text: &str) -> Envelope {
    env(
        seq,
        AgentEvent::FinalChunk {
            index,
            turn: turn.into(),
            text: text.into(),
            last: index == 2,
        },
    )
}

/// Text messages whose text contains `needle`.
fn texts_with(server: &FakeBotServer, needle: &str) -> Vec<String> {
    server
        .captured()
        .iter()
        .filter(|c| c.method == "sendMessage")
        .filter_map(|c| c.body["text"].as_str())
        .filter(|t| t.contains(needle))
        .map(str::to_string)
        .collect()
}

async fn wait_until(what: &str, timeout: Duration, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    while !f() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Voice out on: the answer is one `sendVoice` carrying the provider's
/// bytes and no text message; the fixture down: today's text plus exactly
/// one Notice (a second failure adds none); back: voice again.
#[tokio::test(flavor = "multi_thread")]
async fn voice_out_speaks_the_answer_and_falls_back_to_text_once() {
    let _voice = VOICE_LOCK.lock().await;
    let (tts, tts_base) = FakeSpeechServer::spawn(b"OggS-fixture-reply-bytes");
    arm_voice_out(&voice_config(&tts_base));
    let mut stack = spawn_channel(vec![42], "tok-voice").await;
    stack.surface.set_chat(7);
    stack.surface.set_voice_out();

    stack
        .surface
        .emit(&final_chunk(1, 1, "turn_1", "**Spoken** reply with `code`"));
    let note = stack
        .server
        .await_capture(|c| c.method == "sendVoice", Duration::from_secs(10))
        .expect("the answer as one voice note");
    let raw = note.raw.as_deref().unwrap();
    assert_eq!(note.path, "/bottok-voice/sendVoice");
    assert!(raw.contains("OggS-fixture-reply-bytes"), "{raw}");
    assert!(
        raw.contains("name=\"voice\"; filename=\"reply.ogg\""),
        "{raw}"
    );
    assert!(raw.contains("Content-Type: audio/ogg"), "{raw}");
    // The provider got the reply as plain text, in the shape it expects.
    let req = tts.requests();
    assert_eq!(req.len(), 1);
    assert_eq!(
        req[0].body,
        json!({
            "model": "tts-x",
            "voice": "Ann",
            "input": "Spoken reply with code",
            "response_format": "opus",
        })
    );
    assert!(
        req[0].head.starts_with("POST /v1/audio/speech "),
        "{}",
        req[0].head
    );
    assert!(
        texts_with(&stack.server, "Spoken reply").is_empty(),
        "the answer must not also arrive as text"
    );

    // The fixture goes down: today's text answer, and one Notice.
    tts.set_down(true);
    stack
        .surface
        .emit(&final_chunk(2, 1, "turn_2", "second reply"));
    wait_until(
        "the text answer while the fixture is down",
        Duration::from_secs(10),
        || !texts_with(&stack.server, "second reply").is_empty(),
    )
    .await;
    let notices = |server: &FakeBotServer| texts_with(server, "voice out unavailable: ");
    wait_until("one notice", Duration::from_secs(10), || {
        notices(&stack.server).len() == 1
    })
    .await;
    assert!(
        notices(&stack.server)[0].starts_with("voice out unavailable: speech: ")
            && notices(&stack.server)[0].ends_with(" — replying in text"),
        "{:?}",
        notices(&stack.server)
    );
    // A second failure adds no Notice.
    stack
        .surface
        .emit(&final_chunk(3, 1, "turn_3", "third reply"));
    wait_until("third reply as text", Duration::from_secs(10), || {
        !texts_with(&stack.server, "third reply").is_empty()
    })
    .await;
    // Longer than the send spacing: a Notice queued behind the text
    // would have landed.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(notices(&stack.server).len(), 1, "one Notice per run");

    // Back: voice again.
    tts.set_down(false);
    stack
        .surface
        .emit(&final_chunk(4, 1, "turn_4", "fourth reply"));
    wait_until("the second voice note", Duration::from_secs(10), || {
        stack
            .server
            .captured()
            .iter()
            .filter(|c| c.method == "sendVoice")
            .count()
            == 2
    })
    .await;
    assert!(texts_with(&stack.server, "fourth reply").is_empty());
    stop(&mut stack).await;
}

/// `/voice out off` flips the live switch through `config set`: the next
/// answer is text, the poller is the same one, and the file says so.
#[tokio::test(flavor = "multi_thread")]
async fn voice_out_off_is_text_at_once_without_a_restart() {
    let _voice = VOICE_LOCK.lock().await;
    let (_tts, tts_base) = FakeSpeechServer::spawn(b"OggS-fixture");
    let voice = voice_config(&tts_base);
    arm_voice_out(&voice);
    let mut stack = spawn_channel(vec![42], "tok-voice-off").await;
    stack.surface.set_chat(7);
    stack.surface.set_voice_out();
    // The daemon's config: `[voice]` in a file the router can edit.
    let cfg_path = stack.db_path.parent().unwrap().join("ka-agent.toml");
    let file_voice = format!(
        "[voice]\nprovider = \"local\"\nbase_url = {base:?}\nmodel = \"whisper-1\"\nout = true\nout_model = \"tts-x\"\nout_voice = \"Ann\"\n",
        base = voice.base()
    );
    std::fs::write(&cfg_path, &file_voice).unwrap();
    stack.runtime.set_config_path(cfg_path.clone());
    let mut cfg = (*stack.runtime.config()).clone();
    cfg.voice = Some(voice.clone());
    stack.runtime.reload_config(cfg, false).await;

    stack
        .surface
        .emit(&final_chunk(1, 1, "turn_1", "spoken while on"));
    stack
        .server
        .await_capture(|c| c.method == "sendVoice", Duration::from_secs(10))
        .expect("spoken while on");

    // Bare `/voice` shows the state; `out off` writes it.
    stack.server.push_text_message(1, 7, 42, "/voice");
    stack
        .server
        .await_capture(
            |c| {
                c.method == "sendMessage"
                    && c.body["text"]
                        .as_str()
                        .is_some_and(|t| t.contains("voice out: on"))
            },
            Duration::from_secs(10),
        )
        .expect("the voice state");
    stack.server.push_text_message(2, 7, 42, "/voice out off");
    stack
        .server
        .await_capture(
            |c| {
                c.method == "sendMessage"
                    && c.body["text"]
                        .as_str()
                        .is_some_and(|t| t.starts_with("voice out off —"))
            },
            Duration::from_secs(10),
        )
        .expect("the toggle's reply");
    assert!(
        std::fs::read_to_string(&cfg_path)
            .unwrap()
            .contains("out = false"),
        "config set voice.out false"
    );
    assert!(!stack.runtime.config().voice.clone().unwrap().out);
    assert!(!ka_agent_channels::voice::Out::global().is_on());
    // The next answer is text, on the same poller.
    stack
        .surface
        .emit(&final_chunk(2, 1, "turn_2", "plain while off"));
    wait_until("text while off", Duration::from_secs(10), || {
        !texts_with(&stack.server, "plain while off").is_empty()
    })
    .await;
    assert_eq!(
        stack
            .server
            .captured()
            .iter()
            .filter(|c| c.method == "sendVoice")
            .count(),
        1,
        "no new voice note"
    );
    assert!(!stack.handle.is_finished(), "the channel was not restarted");

    // And back on, the same way.
    stack.server.push_text_message(3, 7, 42, "/voice out on");
    stack
        .server
        .await_capture(
            |c| {
                c.method == "sendMessage"
                    && c.body["text"]
                        .as_str()
                        .is_some_and(|t| t.starts_with("voice out on —"))
            },
            Duration::from_secs(10),
        )
        .expect("the toggle's reply");
    assert!(ka_agent_channels::voice::Out::global().is_on());
    assert!(
        std::fs::read_to_string(&cfg_path)
            .unwrap()
            .contains("out = true"),
        "config set voice.out true"
    );
    stack
        .surface
        .emit(&final_chunk(3, 1, "turn_3", "spoken again"));
    wait_until("voice again", Duration::from_secs(10), || {
        stack
            .server
            .captured()
            .iter()
            .filter(|c| c.method == "sendVoice")
            .count()
            == 2
    })
    .await;
    assert!(texts_with(&stack.server, "spoken again").is_empty());
    stop(&mut stack).await;
}

/// An answer the runtime splits into several messages (over the 3800
/// chunk cap) is text: both chunks, no voice note.
#[tokio::test(flavor = "multi_thread")]
async fn a_split_answer_is_text_even_with_voice_out_on() {
    let _voice = VOICE_LOCK.lock().await;
    let (tts, tts_base) = FakeSpeechServer::spawn(b"OggS-fixture");
    arm_voice_out(&voice_config(&tts_base));
    let mut stack = spawn_channel(vec![42], "tok-voice-split").await;
    stack.surface.set_chat(7);
    stack.surface.set_voice_out();
    let long = "a".repeat(3800);
    let tail = format!("{}{}", "b".repeat(1190), " the end");
    stack.surface.emit(&final_chunk(1, 1, "turn_long", &long));
    stack.surface.emit(&final_chunk(2, 2, "turn_long", &tail));
    // The two sends race each other: on a loaded runner the second chunk
    // is captured first, so wait for both.
    wait_until("both chunks as text", Duration::from_secs(15), || {
        !texts_with(&stack.server, "the end").is_empty()
            && !texts_with(&stack.server, long.as_str()).is_empty()
    })
    .await;
    assert!(
        stack
            .server
            .captured()
            .iter()
            .all(|c| c.method != "sendVoice"),
        "a split answer is never spoken"
    );
    assert!(
        tts.requests().is_empty(),
        "nothing was sent to the speech provider"
    );
    stop(&mut stack).await;
}

/// Without `[voice]`, `/voice out on` is refused and names the setup.
#[tokio::test(flavor = "multi_thread")]
async fn voice_out_needs_the_voice_provider() {
    let mut stack = spawn_channel(vec![42], "tok-voice-none").await;
    stack.server.push_text_message(1, 7, 42, "/voice out on");
    let reply = stack
        .server
        .await_capture(
            |c| {
                c.method == "sendMessage"
                    && c.body["text"]
                        .as_str()
                        .is_some_and(|t| t.contains("ka-agent setup voice"))
            },
            Duration::from_secs(10),
        )
        .expect("the refusal");
    assert!(
        reply.body["text"]
            .as_str()
            .unwrap()
            .starts_with("voice out needs")
    );
    stack.server.push_text_message(2, 7, 42, "/voice");
    stack
        .server
        .await_capture(
            |c| {
                c.method == "sendMessage"
                    && c.body["text"]
                        .as_str()
                        .is_some_and(|t| t.starts_with("voice is not set up"))
            },
            Duration::from_secs(10),
        )
        .expect("the state names the setup too");
    stop(&mut stack).await;
}
