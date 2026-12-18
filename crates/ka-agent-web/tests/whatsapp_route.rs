//! The wacli webhook lane of the web server (`POST /api/whatsapp/wacli`):
//! a signed self-chat message reaches the ingress; a bad or missing
//! `X-Wacli-Signature` is 403 and reaches nothing; the lane answers 503
//! while the channel is down and 404 when it is off.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::time::Duration;

use ka_agent_channels::MultiSurface;
use ka_agent_channels::whatsapp::{Verdict, WEBHOOK_PATH, WacliIngress};
use ka_agent_core::DaemonConfig;
use ka_agent_port::WorkerPort;
use ka_agent_runtime::Paths;
use ka_agent_runtime::surface::Surface;
use ka_agent_runtime::{Envelope, Runtime};
use ka_agent_store::Store;
use serde_json::json;
use tokio::sync::mpsc;

const JID: &str = "15551234567@s.whatsapp.net";
const SECRET: &str = "test-secret";

struct Null;
impl Surface for Null {
    fn emit(&self, _env: &Envelope) {}
}

/// A web server on a free loopback port over a bare runtime, with the
/// ingress `with_ingress` handed to it. Returns the port and the server task.
async fn serve(with_ingress: bool) -> (u16, Arc<WacliIngress>, tokio::task::JoinHandle<()>) {
    static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "ka-wacli-route-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let store = Arc::new(Store::open(&dir.join("state.db")).unwrap());
    let cfg = DaemonConfig {
        workspace: dir.join("workspace"),
        sandbox: "off".into(),
        ..DaemonConfig::default()
    };
    std::fs::create_dir_all(&cfg.workspace).unwrap();
    let surface: Arc<dyn Surface> = Arc::new(MultiSurface::new(vec![Arc::new(Null)]));
    let runtime = Runtime::new(
        cfg,
        Paths::new(dir.clone()),
        Arc::clone(&store),
        WorkerPort::default(),
        surface,
    )
    .unwrap();
    let ingress = WacliIngress::new();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let mut web = ka_agent_web::WebServer::new(
        port,
        "127.0.0.1".into(),
        None,
        runtime,
        store,
        Arc::new(ka_agent_runtime::EventBus::new()),
    );
    if with_ingress {
        web = web.with_wacli(Arc::clone(&ingress));
    }
    let task = tokio::spawn(async move {
        let (_tx, rx) = tokio::sync::watch::channel(false);
        let _ = web.run(rx).await;
    });
    // The listener binds inside the task: wait for the port.
    for _ in 0..100 {
        if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    (port, ingress, task)
}

async fn post(port: u16, body: &serde_json::Value, header: Option<String>) -> u16 {
    let body = serde_json::to_vec(body).unwrap();
    let mut req = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{port}{WEBHOOK_PATH}"))
        .body(body.clone());
    if let Some(h) = header {
        req = req.header("X-Wacli-Signature", h);
    }
    req.send().await.unwrap().status().as_u16()
}

fn message(id: &str, chat: &str, text: &str) -> serde_json::Value {
    json!({"Chat": chat, "ID": id, "SenderJID": JID, "FromMe": false, "Text": text,
           "Timestamp": jiff::Timestamp::now().to_string(), "Media": null})
}

#[tokio::test(flavor = "multi_thread")]
async fn the_lane_verifies_the_signature_and_only_takes_the_self_chat() {
    let (port, ingress, task) = serve(true).await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    ingress.open(SECRET, JID, tx, 0);

    let msg = message("M1", JID, "hello");
    let header = ka_agent_channels::whatsapp::sign(SECRET, &serde_json::to_vec(&msg).unwrap());
    let status = post(port, &msg, Some(header)).await;
    assert_eq!(status, 200);
    let got = rx.recv().await.unwrap();
    assert_eq!((got.id.as_str(), got.text.as_str()), ("M1", "hello"));

    // Another chat: 200, and nothing reaches the channel.
    let other = message("X1", "2015550100@s.whatsapp.net", "private");
    let header = ka_agent_channels::whatsapp::sign(SECRET, &serde_json::to_vec(&other).unwrap());
    let status = post(port, &other, Some(header)).await;
    assert_eq!(status, 200);
    assert!(rx.try_recv().is_err());

    // A duplicate id is a 200 too (wacli never retries) and not a turn.
    let dup = message("M1", JID, "hello");
    let header = ka_agent_channels::whatsapp::sign(SECRET, &serde_json::to_vec(&dup).unwrap());
    let status = post(port, &dup, Some(header)).await;
    assert_eq!(status, 200);
    assert!(rx.try_recv().is_err());

    // Bad, missing and malformed signatures are 403.
    let spoof = message("M2", JID, "spoof");
    let wrong = ka_agent_channels::whatsapp::sign("other", &serde_json::to_vec(&spoof).unwrap());
    for header in [None, Some("sha256=00".repeat(32)), Some(wrong)] {
        let body = spoof.clone();
        let status = post(port, &body, header.clone()).await;
        assert_eq!(status, 403, "header {header:?}");
    }
    assert!(rx.try_recv().is_err());

    // Not a POST.
    let status = reqwest::Client::new()
        .get(format!("http://127.0.0.1:{port}{WEBHOOK_PATH}"))
        .send()
        .await
        .unwrap()
        .status()
        .as_u16();
    assert_eq!(status, 405);

    ingress.close();
    let status = post(port, &spoof, None).await;
    assert_eq!(status, 503, "channel down: not ready");
    task.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn without_the_channel_the_path_does_not_exist() {
    let (port, _ingress, task) = serve(false).await;
    let msg = message("M1", JID, "hello");
    let header = ka_agent_channels::whatsapp::sign(SECRET, &serde_json::to_vec(&msg).unwrap());
    let status = post(port, &msg, Some(header)).await;
    assert_eq!(status, 404);
    task.abort();
}

#[test]
fn the_ingress_alone_gates_the_same_way() {
    let ingress = WacliIngress::new();
    let body = serde_json::to_vec(&message("M1", JID, "hello")).unwrap();
    assert_eq!(ingress.accept(&body, None), Verdict::NotReady);
    let (tx, _rx) = mpsc::unbounded_channel();
    ingress.open(SECRET, JID, tx, 0);
    let good = ka_agent_channels::whatsapp::sign(SECRET, &body);
    assert_eq!(ingress.accept(&body, Some(&good)), Verdict::Accepted);
    assert_eq!(ingress.accept(&body, Some(&good)), Verdict::Duplicate);
    assert_eq!(
        ingress.accept(&body, Some("sha256=nope")),
        Verdict::Unauthorized
    );
    // Not a message body at all.
    assert_eq!(
        ingress.accept(
            b"{}",
            Some(&ka_agent_channels::whatsapp::sign(SECRET, b"{}"))
        ),
        Verdict::Dropped
    );
    ingress.close();
    assert_eq!(ingress.accept(&body, Some(&good)), Verdict::NotReady);
}
