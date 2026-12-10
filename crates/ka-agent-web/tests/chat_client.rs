//! The web chat script on a browser-less document. The page's HTML carries
//! no transcript any more: `chat.js` draws it from the `history` operation
//! and from the event stream, so the escaping that the panel's pages once
//! proved in their bytes is proved here, against what the script does.
//!
//! The document keeps every node the script makes and serializes it the way
//! a browser lays it out, records every text and every `href`/`src`, and
//! refuses anything that would read text as markup.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use boa_engine::{Context, Source};
use serde_json::{Value, json};

/// The script under test, as the daemon serves it.
const CHAT_JS: &str = include_str!("../src/chat.js");

/// A document, `fetch` and `EventSource` for a script to run against.
const HARNESS: &str = r##"
var __h = {
  sinks: [], texts: [], urls: [], requests: [], replies: [], deferred: [],
  stream: null, docHandlers: {}, root: null,
};

function __sink(what) {
  __h.sinks.push(what);
  throw new Error("read text as markup: " + what);
}

function __esc(text) {
  return String(text)
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;");
}

function __detach(node) {
  var parent = node.parentNode;
  if (!parent) return;
  var at = parent.children.indexOf(node);
  if (at >= 0) parent.children.splice(at, 1);
  node.parentNode = null;
}

function Text(data) {
  this.nodeType = 3;
  this.data = String(data);
  this.parentNode = null;
}
Text.prototype.remove = function () {
  __detach(this);
};
Text.prototype.serialize = function () {
  return __esc(this.data);
};

function ClassList(element) {
  this.element = element;
}
ClassList.prototype.add = function (name) {
  var names = this.element.className.split(/\s+/);
  if (names.indexOf(name) < 0) names.push(name);
  this.element.className = names.join(" ").replace(/^\s+/, "");
};
ClassList.prototype.remove = function (name) {
  var names = this.element.className.split(/\s+/).filter(function (n) {
    return n !== name;
  });
  this.element.className = names.join(" ");
};
ClassList.prototype.contains = function (name) {
  return this.element.className.split(/\s+/).indexOf(name) >= 0;
};

function Element(tag) {
  this.nodeType = 1;
  this.tagName = tag.toUpperCase();
  this.children = [];
  this.attrs = {};
  this.handlers = {};
  this.parentNode = null;
  this.className = "";
  this.value = "";
  this.disabled = false;
  this.hidden = false;
  this.scrollTop = 0;
  this.scrollHeight = 240;
  this.clientHeight = 240;
  this.files = null;
  this.style = {};
  this.classList = new ClassList(this);
}
Element.prototype.appendChild = function (child) {
  __detach(child);
  child.parentNode = this;
  this.children.push(child);
  return child;
};
Element.prototype.insertBefore = function (child, before) {
  __detach(child);
  child.parentNode = this;
  var at = before ? this.children.indexOf(before) : -1;
  if (at < 0) this.children.push(child);
  else this.children.splice(at, 0, child);
  return child;
};
Element.prototype.removeChild = function (child) {
  __detach(child);
  return child;
};
Element.prototype.remove = function () {
  __detach(this);
};
Object.defineProperty(Element.prototype, "firstChild", {
  get: function () {
    return this.children[0] || null;
  },
});
Object.defineProperty(Element.prototype, "lastChild", {
  get: function () {
    return this.children[this.children.length - 1] || null;
  },
});
Object.defineProperty(Element.prototype, "nextSibling", {
  get: function () {
    if (!this.parentNode) return null;
    var at = this.parentNode.children.indexOf(this);
    return this.parentNode.children[at + 1] || null;
  },
});
Object.defineProperty(Element.prototype, "textContent", {
  get: function () {
    return this.children
      .map(function (c) {
        return c.nodeType === 3 ? c.data : c.textContent;
      })
      .join("");
  },
  set: function (value) {
    this.children = [];
    if (value === "" || value === null || value === undefined) return;
    var text = new Text(value);
    text.parentNode = this;
    this.children.push(text);
    __h.texts.push(String(value));
  },
});
Element.prototype.setAttribute = function (name, value) {
  name = String(name).toLowerCase();
  if (/^on/.test(name)) return __sink("handler attribute " + name);
  if (name === "style") return __sink("style attribute");
  this.attrs[name] = String(value);
  if (name === "href" || name === "src") __h.urls.push(String(value));
};
Element.prototype.getAttribute = function (name) {
  return this.attrs[String(name).toLowerCase()];
};
Element.prototype.addEventListener = function (type, handler) {
  (this.handlers[type] = this.handlers[type] || []).push(handler);
};
// One event, as the browser would deliver it.
Element.prototype.fire = function (type, init) {
  var event = {
    preventDefault: function () {},
    key: "",
    shiftKey: false,
    metaKey: false,
    ctrlKey: false,
    target: this,
  };
  var extra = init || {};
  for (var k in extra) event[k] = extra[k];
  var handlers = (this.handlers[type] || []).slice();
  var element = this;
  handlers.forEach(function (handler) {
    handler.call(element, event);
  });
};
Element.prototype.focus = function () {};
Element.prototype.querySelectorAll = function (selector) {
  return __select(this, selector);
};
Element.prototype.querySelector = function (selector) {
  return __select(this, selector)[0] || null;
};
["href", "src", "id", "target", "rel", "alt", "type", "title", "name"].forEach(function (
  prop
) {
  Object.defineProperty(Element.prototype, prop, {
    get: function () {
      return this.attrs[prop];
    },
    set: function (value) {
      this.attrs[prop] = String(value);
      if (prop === "href" || prop === "src") __h.urls.push(String(value));
    },
  });
});
Object.defineProperty(Element.prototype, "innerHTML", {
  set: function () {
    __sink("innerHTML");
  },
});
Object.defineProperty(Element.prototype, "outerHTML", {
  set: function () {
    __sink("outerHTML");
  },
});
Element.prototype.insertAdjacentHTML = function () {
  __sink("insertAdjacentHTML");
};
Element.prototype.serialize = function (inner) {
  var tag = this.tagName.toLowerCase();
  var names = Object.keys(this.attrs);
  if (this.className && !("class" in this.attrs)) names.push("class");
  names.sort();
  var attrs = "";
  for (var i = 0; i < names.length; i++) {
    var value = names[i] === "class" ? this.className : this.attrs[names[i]];
    attrs += " " + names[i] + '="' + __esc(value) + '"';
  }
  if (this.hidden) attrs += " hidden";
  if (this.disabled) attrs += " disabled";
  var open = "<" + tag + attrs + ">";
  if (inner) return open;
  return (
    open +
    this.children
      .map(function (c) {
        return c.serialize();
      })
      .join("") +
    "</" +
    tag +
    ">"
  );
};

// The selectors the script uses: a tag, classes, ids and attributes.
function __parse(selector) {
  var m = /^([a-zA-Z][\w-]*)?((?:[.#][\w-]+|\[[^\]]+\])*)$/.exec(selector);
  if (!m) throw new Error("unsupported selector: " + selector);
  var simple = { tag: m[1] ? m[1].toUpperCase() : null, parts: [] };
  var re = /([.#])([\w-]+)|\[([\w-]+)(?:='([^']*)')?\]/g;
  var t;
  while ((t = re.exec(m[2]))) {
    if (t[3]) {
      simple.parts.push({ kind: "attr", name: t[3], value: t[4] === undefined ? null : t[4] });
    } else {
      simple.parts.push({ kind: t[1] === "." ? "class" : "id", value: t[2] });
    }
  }
  return simple;
}
function __matches(element, simple) {
  if (element.nodeType !== 1) return false;
  if (simple.tag && element.tagName !== simple.tag) return false;
  var classes = element.className.split(/\s+/);
  for (var i = 0; i < simple.parts.length; i++) {
    var part = simple.parts[i];
    if (part.kind === "class" && classes.indexOf(part.value) < 0) return false;
    if (part.kind === "id" && element.attrs.id !== part.value) return false;
    if (part.kind === "attr") {
      if (!(part.name in element.attrs)) return false;
      if (part.value !== null && element.attrs[part.name] !== part.value) return false;
    }
  }
  return true;
}
function __walk(node, simple, out) {
  if (!node || node.nodeType !== 1) return out;
  for (var i = 0; i < node.children.length; i++) {
    var child = node.children[i];
    if (__matches(child, simple)) out.push(child);
    __walk(child, simple, out);
  }
  return out;
}
function __select(root, selector) {
  return __walk(root, __parse(selector), []);
}
function __byId(id) {
  var found = [];
  (function walk(node) {
    for (var i = 0; i < node.children.length; i++) {
      var child = node.children[i];
      if (child.nodeType !== 1) continue;
      if (child.attrs.id === id) found.push(child);
      walk(child);
    }
  })(__h.root);
  return found[0] || null;
}

var document = {
  createElement: function (tag) {
    return new Element(tag);
  },
  createTextNode: function (data) {
    __h.texts.push(String(data));
    return new Text(data);
  },
  getElementById: __byId,
  querySelector: function (selector) {
    return __select(__h.root, selector)[0] || null;
  },
  querySelectorAll: function (selector) {
    return __select(__h.root, selector);
  },
  addEventListener: function (type, handler) {
    (__h.docHandlers[type] = __h.docHandlers[type] || []).push(handler);
  },
  write: function () {
    __sink("document.write");
  },
};
var location = { href: "", pathname: "/", search: "" };
var localStorage = {
  getItem: function () {
    return null;
  },
  setItem: function () {},
};

// A settled-in-order stand-in for a promise chain: what a browser would do
// on a later tick happens before the next statement, and what has not
// arrived yet waits for its turn.
function __future(run) {
  var state = 0; // 0 pending, 1 kept, 2 failed
  var value, error, waiting = [];
  function settle(next, with_) {
    if (state) return;
    state = next;
    if (next === 1) value = with_;
    else error = with_;
    var ready = waiting;
    waiting = [];
    ready.forEach(function (fn) {
      fn();
    });
  }
  run(
    function (v) {
      settle(1, v);
    },
    function (e) {
      settle(2, e);
    }
  );
  function then(ok, fail) {
    return __future(function (ok2, fail2) {
      function go() {
        var next;
        if (state === 1) {
          try {
            next = ok ? ok(value) : value;
          } catch (e) {
            return fail2(e);
          }
          if (next && typeof next.then === "function") next.then(ok2, fail2);
          else ok2(next);
        } else if (state === 2) {
          if (!fail) return fail2(error);
          try {
            next = fail(error);
          } catch (e) {
            return fail2(e);
          }
          if (next && typeof next.then === "function") next.then(ok2, fail2);
          else ok2(next);
        } else {
          waiting.push(go);
        }
      }
      go();
    });
  }
  return {
    then: then,
    catch: function (fail) {
      return then(null, fail);
    },
  };
}
var Promise = {
  resolve: function (value) {
    return __future(function (ok) {
      ok(value);
    });
  },
};

function __answer(reply, ok, fail) {
  if (reply.fail) return fail(new Error("network"));
  ok({
    status: reply.status,
    text: function () {
      return __future(function (ok2) {
        ok2(reply.body);
      });
    },
  });
}
function fetch(url, init) {
  init = init || {};
  __h.requests.push({
    url: String(url),
    method: init.method || "GET",
    headers: init.headers || {},
    body: init.body === undefined ? null : String(init.body),
  });
  var reply = __h.replies.shift() || { fail: true };
  return __future(function (ok, fail) {
    if (reply.defer) __h.deferred.push(function () { __answer(reply, ok, fail); });
    else __answer(reply, ok, fail);
  });
}
function EventSource(url) {
  __h.stream = { url: String(url), readyState: 1, onmessage: null, onerror: null };
  return __h.stream;
}
function setTimeout(handler) {
  if (typeof handler === "string") __sink("setTimeout(string)");
  return 0;
}
function setInterval(handler) {
  if (typeof handler === "string") __sink("setInterval(string)");
  return 0;
}
globalThis.eval = function () {
  __sink("eval");
};
globalThis.Function = function () {
  __sink("Function");
};

// The chat page's own elements, by the ids its markup gives them.
__h.shell = function (source) {
  var root = (__h.root = new Element("html"));
  var chat = new Element("div");
  chat.attrs.id = "chat";
  root.appendChild(chat);
  var log = new Element("div");
  log.attrs.id = "log";
  log.attrs["data-source"] = source;
  chat.appendChild(log);
  var bar = new Element("div");
  bar.attrs.id = "chatbar";
  chat.appendChild(bar);
  function chip(id, tag) {
    var element = new Element(tag);
    element.attrs.id = id;
    bar.appendChild(element);
    return element;
  }
  chip("chip-mode", "b");
  chip("chip-model", "span");
  // The markup hides these until the session says otherwise.
  chip("chip-ctx", "span").hidden = true;
  chip("chip-approvals", "a").hidden = true;
  ["/new", "/retry", "/stop", "/undo"].forEach(function (cmd) {
    var button = new Element("button");
    button.attrs["data-cmd"] = cmd;
    bar.appendChild(button);
  });
  var form = new Element("form");
  form.attrs.id = "send";
  chat.appendChild(form);
  var draft = new Element("textarea");
  draft.attrs.id = "text";
  form.appendChild(draft);
  var file = new Element("input");
  file.attrs.id = "file";
  file.attrs.type = "file";
  form.appendChild(file);
  var priv = new Element("button");
  priv.attrs.id = "private";
  form.appendChild(priv);
  var send = new Element("button");
  send.className = "primary";
  form.appendChild(send);
  ["/approvals", "/memory", "/queue"].forEach(function (href) {
    var link = new Element("a");
    link.attrs["data-nav"] = href;
    var badge = new Element("span");
    badge.className = "badge";
    link.appendChild(badge);
    badge.remove();
    root.appendChild(link);
  });
};
__h.shell("web:ana");

// One event off the stream, as the browser hands `onmessage`.
__h.deliver = function (envelope) {
  __h.stream.onmessage({ data: JSON.stringify(envelope) });
};
__h.flush = function () {
  var waiting = __h.deferred;
  __h.deferred = [];
  waiting.forEach(function (fn) {
    fn();
  });
};
__h.report = function () {
  function text(id) {
    var element = __byId(id);
    return element ? element.textContent : null;
  }
  var ctx = __byId("chip-ctx");
  var waiting = __byId("chip-approvals");
  return {
    log: __byId("log").serialize(),
    chips: {
      mode: text("chip-mode"),
      model: text("chip-model"),
      ctx: text("chip-ctx"),
      ctxHidden: ctx.hidden,
      waiting: text("chip-approvals"),
      waitingHidden: waiting.hidden,
    },
    draft: __byId("text").value,
    streaming: __byId("chat").classList.contains("streaming"),
    sinks: __h.sinks,
    texts: __h.texts,
    urls: __h.urls,
    requests: __h.requests,
    streamUrl: __h.stream ? __h.stream.url : null,
  };
};
"##;

/// A page with the chat script on it.
struct Client {
    context: Context,
}

impl Client {
    fn new() -> Self {
        let mut context = Context::default();
        context
            .eval(Source::from_bytes(HARNESS))
            .expect("the document script runs");
        Self { context }
    }

    /// Run a statement; a script error is the test's failure.
    fn run(&mut self, statement: &str) {
        if let Err(e) = self.context.eval(Source::from_bytes(statement)) {
            panic!("the document script failed: {e}\n  {statement}");
        }
    }

    /// Queue what the next operation answers.
    fn answers(mut self, body: &str) -> Self {
        self.run(&format!(
            "__h.replies.push({{status: 200, body: {}}})",
            Value::String(body.to_string())
        ));
        self
    }

    /// Queue an operation the daemon never answers (its process is gone).
    fn drops(mut self) -> Self {
        self.run("__h.replies.push({fail: true})");
        self
    }

    /// Queue an operation whose answer waits for `flush`.
    fn answers_later(mut self, body: &str) -> Self {
        self.run(&format!(
            "__h.replies.push({{defer: true, status: 200, body: {}}})",
            Value::String(body.to_string())
        ));
        self
    }

    /// The page's script starts, on a page that is already loaded.
    fn load(mut self) -> Self {
        if let Err(e) = self.context.eval(Source::from_bytes(CHAT_JS)) {
            panic!("the chat script failed: {e}");
        }
        self
    }

    fn event(&mut self, envelope: Value) -> &mut Self {
        self.run(&format!("__h.deliver({envelope})"));
        self
    }

    fn flush(&mut self) -> &mut Self {
        self.run("__h.flush()");
        self
    }

    /// The operator submits a draft.
    fn submit(&mut self, draft: &str) -> &mut Self {
        self.run(&format!(
            "document.getElementById('text').value = {}; \
             document.getElementById('send').fire('submit')",
            Value::String(draft.to_string())
        ));
        self
    }

    /// The operator presses one of the toolbar's command buttons.
    fn press(&mut self, command: &str) -> &mut Self {
        self.run(&format!(
            "document.querySelector(\"[data-cmd='{command}']\").fire('click')",
            command = command
        ));
        self
    }

    fn press_id(&mut self, id: &str) -> &mut Self {
        self.run(&format!(
            "document.getElementById({id}).fire('click')",
            id = Value::String(id.to_string())
        ));
        self
    }

    /// What the script has done to the page.
    fn report(&mut self) -> Value {
        let shown = self
            .context
            .eval(Source::from_bytes("JSON.stringify(__h.report())"))
            .expect("the report is written");
        let shown = shown.to_string(&mut self.context).expect("it is a string");
        serde_json::from_str(&shown.to_std_string_escaped()).expect("it is JSON")
    }
}

impl Default for Client {
    fn default() -> Self {
        Self::new()
    }
}

fn string(report: &Value, at: &str) -> String {
    report[at].as_str().unwrap_or_default().to_string()
}

fn text(value: &Value, name: &str) -> String {
    value[name].as_str().unwrap_or_default().to_string()
}

/// A session with two approvals waiting, as `status` reports it.
const STATUS: &str = r#"{"ok":true,"report":{"persona":"Ka","mode":"ask","model":"zai/glm","pending_approvals":2,"queue":0}}"#;
const NOTHING_YET: &str = r#"{"ok":true,"turns":[]}"#;

fn turn(id: &str, inbound: &str, answer: &str) -> Value {
    json!({"id": id, "inbound": inbound, "answer": answer, "created_ms": 0, "stop": "done"})
}

/// What one request asked, as the operation it names.
fn body(request: &Value) -> Value {
    serde_json::from_str(request["body"].as_str().unwrap_or_default()).expect("a JSON body")
}

#[test]
fn the_transcript_is_drawn_from_history_as_text_never_as_markup() {
    let history = json!({"ok": true, "turns": [
        turn(
            "turn_00000000aaaa1111",
            "hello <script>alert('pwned')</script>",
            "**bold** and `code` and <script>alert(1)</script>"
        ),
        turn(
            "turn_00000000aaaa2222",
            "[x](javascript:alert(1))",
            "[x](javascript:alert(1)) and <img src=x onerror=alert(1)>"
        ),
        // A private turn's usage-only row.
        turn("turn_00000000aaaa3333", "", ""),
    ]})
    .to_string();
    let mut page = Client::new().answers(STATUS).answers(&history).load();
    let shown = page.report();
    let log = string(&shown, "log");

    // The answer is the client's own Markdown: its tags alone appear.
    assert!(log.contains("<b>bold</b>"), "{log}");
    assert!(log.contains("<code>code</code>"), "{log}");
    // The operator's words and everything the model wrote that is not
    // Markdown is text, whatever it looks like.
    assert!(
        log.contains("hello &lt;script&gt;alert('pwned')&lt;/script&gt;"),
        "{log}"
    );
    assert!(!log.contains("<script"), "{log}");
    assert!(!log.contains("<img"), "{log}");
    // A link is a link only over http(s): anything else stays the words.
    assert!(log.contains("[x](javascript:alert(1))"), "{log}");
    assert!(!log.contains("<a "), "{log}");
    // Each answer under its time (the browser's own clock, whatever its
    // zone) and the tail of its id; the row without text draws nothing.
    let stamp = log
        .split("<div class=\"muted\">")
        .nth(1)
        .and_then(|rest| rest.split("</div>").next())
        .unwrap_or_default();
    assert!(
        stamp.strip_suffix(" \u{b7} aaaa1111").is_some_and(|clock| {
            clock.len() == 5
                && clock.bytes().enumerate().all(|(at, byte)| {
                    if at == 2 {
                        byte == b':'
                    } else {
                        byte.is_ascii_digit()
                    }
                })
        }),
        "{log}"
    );
    assert_eq!(log.matches("class=\"bubble user\"").count(), 2, "{log}");
    assert!(
        shown["sinks"].as_array().is_some_and(Vec::is_empty),
        "{shown}"
    );

    // The chips describe the session, as `status` reported it.
    let chips = &shown["chips"];
    assert_eq!(text(chips, "mode"), "ask");
    assert_eq!(text(chips, "model"), "zai/glm");
    assert_eq!(text(chips, "waiting"), "2 approval(s) waiting");
    assert_eq!(chips["waitingHidden"], json!(false));
    assert_eq!(chips["ctxHidden"], json!(true));
}

#[test]
fn what_the_stream_carries_is_drawn_as_text_and_links_stay_http() {
    let mut page = Client::new().answers(STATUS).answers(NOTHING_YET).load();
    let own = "web:ana";
    for envelope in [
        // The daemon opens a turn with an empty plan.
        json!({"ev": "plan", "source": own, "items": []}),
        json!({"ev": "inbound", "source": "cli", "text": "<b>from the terminal</b>"}),
        json!({"ev": "turn_started", "source": own}),
        json!({"ev": "delta", "source": own, "text": "<script>x</script>"}),
        json!({"ev": "tool_started", "source": own, "tool": "bash", "detail": "echo <i>x</i>"}),
    ] {
        page.event(envelope);
    }
    // While the call runs: whose turn it is, the text so far, the call's row.
    let running = string(&page.report(), "log");
    assert!(
        running.contains("cli: &lt;b&gt;from the terminal&lt;/b&gt;"),
        "{running}"
    );
    assert!(
        running.contains("&lt;script&gt;x&lt;/script&gt;"),
        "{running}"
    );
    assert!(
        running.contains("\u{25b8} bash echo &lt;i&gt;x&lt;/i&gt;"),
        "{running}"
    );
    page.event(
        json!({"ev": "tool_finished", "source": own, "tool": "bash", "ok": true, "ms": 3,
                      "output": "<img src=x onerror=alert(1)>\nline 2"}),
    );
    // The call's row settles, and its output is text inside its drawer.
    let called = string(&page.report(), "log");
    assert!(
        called.contains("<div class=\"tool ok\">\u{2713} bash 3ms</div>"),
        "{called}"
    );
    assert!(!called.contains("\u{25b8} bash"), "{called}");
    assert!(
        called.contains("<pre>&lt;img src=x onerror=alert(1)&gt;\nline 2</pre>"),
        "{called}"
    );
    // The turn settles, then its whole answer arrives: the daemon's order.
    for envelope in [
        json!({"ev": "turn_finished", "source": own, "stop": "done", "cost_usd": 0.0012, "tokens": 8}),
        json!({"ev": "final_chunk", "source": own, "index": 1,
               "text": "see [link](https://example.com/a?b=1&c=2) and [bad](javascript:alert(1))"}),
        json!({"ev": "approval", "id": "ask_1", "question": "run <b>rm -rf</b>?", "detail": "<script>"}),
        json!({"ev": "file", "name": "shot\"><script>.png", "caption": "<x>"}),
        json!({"ev": "notice", "text": "<u>notice</u>"}),
        json!({"ev": "plan", "source": own, "items": [{"text": "<b>step</b>", "state": "done"}]}),
        json!({"ev": "error", "source": own, "class": "network", "message": "<i>down</i>", "retryable": true}),
        json!({"ev": "context", "source": own, "used": 25, "window": 100}),
    ] {
        page.event(envelope);
    }
    let shown = page.report();
    let log = string(&shown, "log");

    for raw in [
        "<script",
        "<img src=x",
        "<b>from",
        "<i>x</i>",
        "<b>rm -rf</b>",
        "<u>notice</u>",
        "<i>down</i>",
        "<b>step</b>",
        "<x>",
    ] {
        assert!(!log.contains(raw), "{raw} became markup: {log}");
    }
    // One link over https, and one file of the operator's own.
    assert!(
        log.contains(r#"<a href="https://example.com/a?b=1&amp;c=2""#),
        "{log}"
    );
    assert!(log.contains("[bad](javascript:alert(1))"), "{log}");
    // The turn's empty opening plan drew nothing; the plan with a step did.
    assert_eq!(
        log.matches("<div class=\"bubble assistant plan\">").count(),
        1,
        "{log}"
    );
    let urls: Vec<String> = shown["urls"]
        .as_array()
        .expect("urls")
        .iter()
        .map(|u| u.as_str().unwrap_or_default().to_string())
        .collect();
    // Every address the script wrote: the link, once the settled answer
    // replaces the stream, and the file's link and its thumbnail. Nothing
    // else.
    assert_eq!(
        urls,
        [
            "https://example.com/a?b=1&c=2",
            "/file/shot%22%3E%3Cscript%3E.png",
            "/file/shot%22%3E%3Cscript%3E.png",
        ]
    );
    assert!(
        shown["sinks"].as_array().is_some_and(Vec::is_empty),
        "{shown}"
    );
    assert_eq!(shown["chips"]["ctx"], json!("ctx 25%"), "{shown}");
    assert_eq!(shown["chips"]["ctxHidden"], json!(false), "{shown}");
    assert_eq!(shown["streamUrl"], json!("/events"), "{shown}");
    // A retryable error offers the retry.
    assert!(log.contains("\u{21bb} retry"), "{log}");
}

/// The daemon's order at the end of a turn: `turn_finished`, then the whole
/// answer (`final_chunk`) at its delivery boundary. The answer is one
/// bubble, once.
#[test]
fn a_streamed_answer_lands_once_in_its_own_bubble() {
    let mut page = Client::new().answers(STATUS).answers(NOTHING_YET).load();
    let own = "web:ana";
    for envelope in [
        json!({"ev": "turn_started", "source": own, "turn": "turn_1"}),
        json!({"ev": "delta", "source": own, "text": "Hel"}),
        json!({"ev": "delta", "source": own, "text": "lo"}),
        json!({"ev": "turn_finished", "source": own, "stop": "done", "cost_usd": 0.0012, "tokens": 8, "text": "Hello"}),
        json!({"ev": "session", "status": "Idle"}),
        json!({"ev": "final_chunk", "source": own, "index": 1, "turn": "turn_1", "text": "Hello"}),
    ] {
        page.event(envelope);
    }
    let log = string(&page.report(), "log");
    assert_eq!(
        log.matches("<div class=\"bubble assistant\">").count(),
        1,
        "one bubble for the whole turn: {log}"
    );
    assert_eq!(log.matches("Hello").count(), 1, "{log}");
    // The turn's footer comes after its answer.
    let answer = log.find("Hello").expect("the answer");
    let footer = log
        .find("\u{b7} done \u{b7} $0.0012 \u{b7} 8 tokens")
        .expect("the footer");
    assert!(answer < footer, "{log}");

    // A turn that failed after saying something keeps its bubble too, and
    // the turn after it gets one of its own.
    for envelope in [
        json!({"ev": "turn_started", "source": own, "turn": "turn_2"}),
        json!({"ev": "turn_finished", "source": own, "stop": "error", "cost_usd": 0.0, "tokens": 0, "text": "partial"}),
        json!({"ev": "final_chunk", "source": own, "index": 1, "turn": "turn_2", "text": "partial"}),
        json!({"ev": "turn_started", "source": own, "turn": "turn_3"}),
        json!({"ev": "delta", "source": own, "text": "third"}),
        json!({"ev": "final_chunk", "source": own, "index": 1, "turn": "turn_3", "text": "third"}),
    ] {
        page.event(envelope);
    }
    let log = string(&page.report(), "log");
    assert_eq!(
        log.matches("<div class=\"bubble assistant\">").count(),
        3,
        "{log}"
    );
    for said in ["Hello", "partial", "third"] {
        assert_eq!(log.matches(said).count(), 1, "{said}: {log}");
    }
}

#[test]
fn an_empty_history_says_hi() {
    let mut page = Client::new().answers(STATUS).answers(NOTHING_YET).load();
    let log = string(&page.report(), "log");
    assert!(
        log.contains("Ka is ready \u{2014} say hi; commands start with /"),
        "{log}"
    );
}

#[test]
fn what_the_operator_types_leaves_as_a_say_operation() {
    let mut page = Client::new()
        .answers(STATUS)
        .answers(NOTHING_YET)
        .answers(r#"{"error":"no model configured"}"#)
        .answers(r#"{"ok":true,"reply":"fresh session"}"#)
        .answers(r#"{"ok":true}"#)
        .load();
    page.submit("  hi there  ").press("/new");
    let shown = page.report();
    let requests = shown["requests"].as_array().expect("requests").clone();
    let texts: Vec<String> = requests.iter().map(|r| text(&body(r), "text")).collect();
    assert_eq!(texts[2..], ["hi there", "/new"], "{requests:?}");
    for request in &requests {
        assert_eq!(request["url"], json!("/op"), "{request}");
        assert_eq!(request["method"], json!("POST"), "{request}");
        assert_eq!(request["headers"]["X-Ka-Agent"], json!("1"), "{request}");
    }
    assert_eq!(
        body(&requests[2]),
        json!({"op": "say", "text": "hi there"}),
        "{requests:?}"
    );
    let log = string(&shown, "log");
    // A refusal is said; a router command's reply is shown.
    assert!(log.contains("! no model configured"), "{log}");
    assert!(log.contains("fresh session"), "{log}");
    // What was typed is the operator's bubble, once, as text.
    assert!(log.contains(">hi there<"), "{log}");

    // A private conversation starts without spending the draft.
    page.run("document.getElementById('text').value = 'keep me'");
    page.press_id("private");
    let shown = page.report();
    let requests = shown["requests"].as_array().expect("requests").clone();
    let last = requests.last().expect("the private start").clone();
    assert_eq!(
        body(&last),
        json!({"op": "say", "text": "/new private"}),
        "{last}"
    );
    assert_eq!(shown["draft"], json!("keep me"), "{shown}");
}

#[test]
fn an_approval_is_answered_with_the_router_command() {
    let mut page = Client::new()
        .answers(STATUS)
        .answers(NOTHING_YET)
        .answers(r#"{"ok":true,"reply":""}"#)
        .answers(r#"{"ok":true,"reply":"no pending approval"}"#)
        .load();
    page.event(json!({"ev": "approval", "id": "ask_'1", "question": "run it?"}))
        .event(json!({"ev": "approval", "id": "ask_2", "question": "run that?"}));
    // Allow the first, deny the second.
    page.run(
        "var cards = document.querySelectorAll('.approval'); \
         cards[0].querySelectorAll('button')[0].fire('click'); \
         cards[1].querySelectorAll('button')[1].fire('click')",
    );
    let shown = page.report();
    let requests = shown["requests"].as_array().expect("requests").clone();
    assert_eq!(
        body(&requests[2]),
        json!({"op": "say", "text": "/y ask_'1"})
    );
    assert_eq!(body(&requests[3]), json!({"op": "say", "text": "/n ask_2"}));
    let log = string(&shown, "log");
    // The decision that landed says nothing and keeps the buttons grey.
    assert!(log.contains(r#"<button disabled>Allow</button>"#), "{log}");
    assert!(!log.contains("ask_'1 \u{2192}"), "{log}");
    // The one that did not land says why, and the buttons come back.
    assert!(log.contains("! no pending approval"), "{log}");
    assert!(
        log.contains(r#"<button>Allow</button><button>Deny</button>"#),
        "{log}"
    );
}

#[test]
fn the_stream_waits_for_the_transcript() {
    let history =
        json!({"ok": true, "turns": [turn("turn_00000000aaaa4444", "HIST", "later")]}).to_string();
    let mut page = Client::new().answers(STATUS).answers_later(&history).load();
    page.event(json!({"ev": "notice", "text": "EARLY"}));
    let before = string(&page.report(), "log");
    assert!(
        !before.contains("EARLY"),
        "drawn above the transcript: {before}"
    );
    assert!(!before.contains("HIST"), "{before}");
    page.flush();
    let after = string(&page.report(), "log");
    assert!(
        after.find("HIST") < after.find("EARLY"),
        "the transcript first, then the stream: {after}"
    );
}

#[test]
fn a_daemon_that_does_not_answer_is_said_and_the_stream_goes_on() {
    let mut page = Client::new().answers(STATUS).drops().load();
    let log = string(&page.report(), "log");
    assert!(log.contains("could not reach ka-agent"), "{log}");
    page.event(json!({"ev": "notice", "text": "still here"}));
    let log = string(&page.report(), "log");
    assert!(log.contains("still here"), "{log}");
}

#[test]
fn a_closed_stream_is_said_in_the_log() {
    let mut page = Client::new().answers(STATUS).answers(NOTHING_YET).load();
    page.run("__h.stream.readyState = 2; __h.stream.onerror()");
    let log = string(&page.report(), "log");
    assert!(log.contains("the live connection closed"), "{log}");
    assert_eq!(page.report()["streaming"], json!(false));
}
