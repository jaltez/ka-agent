//! The admin chrome script on a browser-less document: the sidebar badges
//! follow the event stream with absolute counts, and the list pages that a
//! decision taken elsewhere changes reload once per burst - never the chat.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use boa_engine::{Context, Source};
use serde_json::{Value, json};

/// The script under test, as the daemon serves it.
const ADMIN_JS: &str = include_str!("../src/admin.js");

/// A document, `fetch`, `EventSource`, timers and a clock for the script.
const HARNESS: &str = r##"
var __h = { requests: [], reloads: 0, streams: [], replies: [], now: 1000 };
var __member = false;

Date.now = function () { return __h.now; };
function setTimeout(fn, _ms) { fn(); return 1; }

function Promise_(value, failed) { this.value = value; this.failed = !!failed; }
Promise_.prototype.then = function (fn) {
  if (this.failed) return this;
  try { return new Promise_(fn(this.value)); } catch (e) { return new Promise_(e, true); }
};
Promise_.prototype.catch = function (fn) {
  if (this.failed) { try { fn(this.value); } catch (e) {} }
  return this;
};

function fetch(url, opts) {
  __h.requests.push({
    url: url,
    method: opts && opts.method,
    headers: (opts && opts.headers) || {},
    body: (opts && opts.body) || "",
  });
  var reply = __h.replies.length ? __h.replies.shift() : {};
  var text = reply.body === undefined ? "{}" : JSON.stringify(reply.body);
  return new Promise_({ json: function () { return JSON.parse(text); } });
}

function EventSource(url) {
  this.url = url;
  this.onmessage = null;
  this.readyState = 1;
  __h.streams.push(this);
}
__h.deliver = function (ev) {
  for (var i = 0; i < __h.streams.length; i++) {
    if (__h.streams[i].onmessage) __h.streams[i].onmessage({ data: JSON.stringify(ev) });
  }
};

function Node(tag) {
  this.tagName = String(tag).toUpperCase();
  this.children = [];
  this.parentNode = null;
  this.className = "";
  this.textContent = "";
}
Node.prototype.appendChild = function (child) {
  child.parentNode = this;
  this.children.push(child);
  return child;
};
Node.prototype.remove = function () {
  var p = this.parentNode;
  if (!p) return;
  var at = p.children.indexOf(this);
  if (at >= 0) p.children.splice(at, 1);
  this.parentNode = null;
};
Node.prototype.querySelector = function (sel) {
  var m = /^\.([\w-]+)$/.exec(sel);
  if (!m) return null;
  for (var i = 0; i < this.children.length; i++) {
    var names = String(this.children[i].className).split(" ");
    if (names.indexOf(m[1]) >= 0) return this.children[i];
  }
  return null;
};
function Nav(href) { Node.call(this, "a"); this.href = href; }
Nav.prototype = Object.create(Node.prototype);
Nav.prototype.constructor = Nav;

var __h_navs = {
  "/": new Nav("/"),
  "/approvals": new Nav("/approvals"),
  "/memory": new Nav("/memory"),
  "/queue": new Nav("/queue"),
};
var __web = { path: "/status" };
var location = { reload: function () { __h.reloads += 1; } };
Object.defineProperty(location, "pathname", {
  get: function () { return __web.path; },
});
var document = {
  querySelector: function (sel) {
    if (__member) return null;
    if (sel === "a[data-nav]") {
      for (var k in __h_navs) if (__h_navs.hasOwnProperty(k)) return __h_navs[k];
      return null;
    }
    var m = /^a\[data-nav='([^']+)'\]$/.exec(sel);
    if (m) return __h_navs.hasOwnProperty(m[1]) ? __h_navs[m[1]] : null;
    return null;
  },
  createElement: function (tag) { return new Node(tag); },
};

__h.report = function () {
  function badge(href) {
    var nav = __h_navs[href];
    if (!nav) return null;
    var b = nav.querySelector(".badge");
    return b ? b.textContent : null;
  }
  return {
    requests: __h.requests.length,
    bodies: __h.requests.map(function (r) { return r.body; }),
    reloads: __h.reloads,
    streams: __h.streams.length,
    approvals: badge("/approvals"),
    memory: badge("/memory"),
    queue: badge("/queue"),
  };
};
"##;

/// The page the script runs on.
struct Page {
    context: Context,
}

impl Page {
    fn new() -> Self {
        let mut context = Context::default();
        context
            .eval(Source::from_bytes(HARNESS))
            .expect("the document script runs");
        Self { context }
    }

    fn run(&mut self, statement: &str) {
        if let Err(e) = self.context.eval(Source::from_bytes(statement)) {
            panic!("the document script failed: {e}\n  {statement}");
        }
    }

    fn path(mut self, path: &str) -> Self {
        self.run(&format!("__web.path = {}", Value::String(path.into())));
        self
    }

    fn member(mut self) -> Self {
        self.run("__member = true");
        self
    }

    fn reply(mut self, body: Value) -> Self {
        self.run(&format!("__h.replies.push({{ body: {body} }})"));
        self
    }

    fn load(mut self) -> Self {
        self.run(ADMIN_JS);
        self
    }

    fn deliver(&mut self, envelope: Value) {
        self.run(&format!("__h.deliver({envelope})"));
    }

    fn advance(&mut self, ms: u64) {
        self.run(&format!("__h.now += {ms}"));
    }

    fn report(&mut self) -> Value {
        let shown = self
            .context
            .eval(Source::from_bytes("JSON.stringify(__h.report())"))
            .expect("the report is written");
        let shown = shown.to_string(&mut self.context).expect("it is a string");
        serde_json::from_str(&shown.to_std_string_escaped()).expect("it is JSON")
    }
}

/// The badges reply the `badges` operation gives.
fn counts(approvals: u64, review: u64, queued: u64) -> Value {
    json!({"ok": true, "badges": {"approvals": approvals, "review": review, "queued": queued}})
}

#[test]
fn the_badges_follow_the_stream_with_absolute_counts() {
    let mut page = Page::new().path("/status").reply(counts(3, 2, 1)).load();
    page.deliver(json!({"ev": "approval", "id": "approval_1"}));
    let report = page.report();
    assert_eq!(report["streams"], 1, "{report}");
    assert_eq!(report["requests"], 1, "{report}");
    let body: Value = serde_json::from_str(report["bodies"][0].as_str().unwrap()).unwrap();
    assert_eq!(body["op"], "badges", "{report}");
    assert_eq!(report["approvals"], "3", "{report}");
    assert_eq!(report["memory"], "2", "{report}");
    assert_eq!(report["queue"], "1", "{report}");
}

#[test]
fn a_zero_count_drops_the_badge() {
    let mut page = Page::new()
        .path("/status")
        .reply(counts(1, 0, 0))
        .reply(counts(0, 0, 0))
        .load();
    page.deliver(json!({"ev": "approval"}));
    assert_eq!(page.report()["approvals"], "1");
    page.deliver(json!({"ev": "approval_settled", "status": "allowed"}));
    let report = page.report();
    assert_eq!(report["approvals"], serde_json::Value::Null, "{report}");
}

#[test]
fn an_approval_page_reloads_once_per_burst_and_never_the_chat() {
    let mut approvals = Page::new()
        .path("/approvals")
        .reply(counts(1, 0, 0))
        .reply(counts(0, 0, 0))
        .load();
    approvals.deliver(json!({"ev": "approval"}));
    assert_eq!(approvals.report()["reloads"], 1);
    // The settled event of the same burst is throttled.
    approvals.deliver(json!({"ev": "approval_settled", "status": "allowed"}));
    assert_eq!(approvals.report()["reloads"], 1);
    // A later decision reloads again.
    approvals.advance(2000);
    approvals.deliver(json!({"ev": "approval"}));
    assert_eq!(approvals.report()["reloads"], 2);

    // The chat page opens no second stream and never reloads.
    let mut chat = Page::new().path("/").load();
    chat.deliver(json!({"ev": "approval"}));
    let report = chat.report();
    assert_eq!(report["streams"], 0, "{report}");
    assert_eq!(report["reloads"], 0, "{report}");
}

#[test]
fn a_member_page_and_a_delta_touch_nothing() {
    let mut member = Page::new().member().path("/status").load();
    member.deliver(json!({"ev": "approval"}));
    let report = member.report();
    assert_eq!(report["streams"], 0, "{report}");
    assert_eq!(report["requests"], 0, "{report}");

    let mut page = Page::new().path("/approvals").load();
    page.deliver(json!({"ev": "delta", "text": "hi"}));
    page.deliver(json!({"ev": "turn_finished", "stop": "done"}));
    let report = page.report();
    assert_eq!(report["requests"], 0, "{report}");
    assert_eq!(report["reloads"], 0, "{report}");
}

#[test]
fn a_typed_draft_is_not_thrown_away_by_a_reload() {
    let mut page = Page::new().path("/memory").reply(counts(1, 1, 0)).load();
    page.run("document.activeElement = new Node('textarea')");
    page.deliver(json!({"ev": "memory_proposal"}));
    let report = page.report();
    assert_eq!(report["reloads"], 0, "{report}");
    // The badges still move while the field has focus.
    assert_eq!(report["requests"], 1, "{report}");
    assert_eq!(report["memory"], "1", "{report}");

    page.run("document.activeElement = null");
    page.advance(2000);
    page.deliver(json!({"ev": "memory_proposal"}));
    assert_eq!(page.report()["reloads"], 1);
}
