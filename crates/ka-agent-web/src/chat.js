// Ka Agent web chat: one vanilla file, no framework, no build step.
// A client of the operator protocol: the transcript, the session chips and
// every line the user types go through POST /op, and /events carries what
// happens after. Every user-derived string goes through textContent —
// never innerHTML.

(function () {
  "use strict";

  var log = document.getElementById("log");
  var form = document.getElementById("send");
  var input = document.getElementById("text");
  if (!log || !form || !input) return;

  // This page's own source (`web:<user>`): what the runtime stamps the
  // turns started here with. The operator's panel also shows everyone
  // else's turns, so every reply is kept apart by the source it carries.
  var ownSource = log.getAttribute("data-source") || "web";
  var UPLOAD_MAX = 8 * 1024 * 1024;

  function bubble(cls) {
    var card = document.createElement("div");
    card.className = "bubble " + (cls || "");
    log.appendChild(card);
    return card;
  }

  function line(parent, text, cls) {
    var div = document.createElement("div");
    if (cls) div.className = cls;
    div.textContent = text;
    parent.appendChild(div);
    return div;
  }

  // How a foreign source is named above its reply.
  function sourceLabel(key) {
    var known = {
      console: "terminal",
      cli: "cli",
      "cli-bg": "cli (background)",
      api: "api",
      "api-bg": "api (background)",
      cron: "scheduled job",
      briefing: "daily briefing",
      retry: "retry",
    };
    if (known[key]) return known[key];
    if (key.indexOf("plan:") === 0) return "plan";
    return key;
  }

  // The same Markdown subset the other surfaces render (bold, `code`,
  // [links](http…), bullets, headings, fences) — built from nodes, never
  // innerHTML, so nothing is ever interpreted as markup.
  function md(parent, text) {
    var lines = String(text).split("\n");
    var i = 0;
    while (i < lines.length) {
      var l = lines[i];
      if (/^```/.test(l.trim())) {
        var pre = document.createElement("pre");
        var code = document.createElement("code");
        pre.appendChild(code);
        i++;
        while (i < lines.length && lines[i].trim() !== "```") {
          code.appendChild(document.createTextNode(lines[i]));
          code.appendChild(document.createTextNode("\n"));
          i++;
        }
        i++; // closing fence
        parent.appendChild(pre);
        continue;
      }
      parent.appendChild(mdLine(l));
      i++;
    }
  }

  function mdLine(l) {
    var h = /^(#{1,6}) (.*)$/.exec(l);
    if (h) {
      var b = document.createElement("b");
      mdInline(b, h[2]);
      return b;
    }
    var m = /^(\s*)[-*+] (.*)$/.exec(l);
    if (m) {
      var out = document.createElement("span");
      out.appendChild(document.createTextNode(m[1] + "• "));
      mdInline(out, m[2]);
      out.appendChild(document.createElement("br"));
      return out;
    }
    var p = document.createElement("span");
    mdInline(p, l);
    p.appendChild(document.createElement("br"));
    return p;
  }

  function mdInline(parent, s) {
    var rest = s;
    for (;;) {
      var code = /`([^`]+)`/.exec(rest);
      var bold = /\*\*(.+?)\*\*|__(.+?)__/.exec(rest);
      var link = /\[([^\]]+)\]\((https?:\/\/[^)\s]+)\)/.exec(rest);
      var first = null;
      if (code) first = code;
      if (bold && (!first || bold.index < first.index)) first = bold;
      if (link && (!first || link.index < first.index)) first = link;
      if (!first) break;
      parent.appendChild(document.createTextNode(rest.slice(0, first.index)));
      if (first === code) {
        var c = document.createElement("code");
        c.textContent = code[1];
        parent.appendChild(c);
        rest = rest.slice(first.index + first[0].length);
      } else if (first === link) {
        var a = document.createElement("a");
        a.href = link[2];
        a.target = "_blank";
        a.rel = "noopener noreferrer";
        a.textContent = link[1];
        parent.appendChild(a);
        rest = rest.slice(first.index + first[0].length);
      } else {
        var b = document.createElement("b");
        mdInline(b, bold[1] || bold[2]);
        parent.appendChild(b);
        rest = rest.slice(first.index + first[0].length);
      }
    }
    parent.appendChild(document.createTextNode(rest));
  }

  // One reply in flight per source. Turn events carry the source they
  // belong to; several users' and scheduled turns run at the same time on
  // the operator's panel, and their text must never mix in one bubble.
  var streams = {};

  function foreign(key) {
    return key !== ownSource;
  }

  function stream(key) {
    var s = streams[key];
    if (!s) {
      s = streams[key] = {
        card: bubble("assistant" + (foreign(key) ? " foreign" : "")),
        text: "",
        notes: [],
        pending: null,
      };
      if (foreign(key)) line(s.card, sourceLabel(key), "muted source");
    }
    return s;
  }

  // The reply streaming for `key`. One that settled is closed to new
  // content: only its whole answer (`final_chunk`) may still land in it,
  // so anything that streams now is a new reply.
  function liveStream(key) {
    if (streams[key] && streams[key].settled) delete streams[key];
    return stream(key);
  }

  // What a reply holds, rendered: its text as Markdown, the engine's
  // notes under it. Drawing again replaces the last drawing.
  function drawStream(key, s) {
    if (s.pending) {
      s.pending.remove();
      s.pending = null;
    }
    if (s.text) {
      while (s.card.firstChild) s.card.removeChild(s.card.firstChild);
      if (foreign(key)) line(s.card, sourceLabel(key), "muted source");
      md(s.card, s.text);
      s.notesDrawn = false;
    }
    if (s.notes.length && !s.notesDrawn) {
      line(s.card, s.notes.join("\n"), "muted");
      s.notesDrawn = true;
    }
  }

  // A reply is abandoned — another one starts, or the stream closes for
  // good: render what streamed, then forget it.
  function finishStream(key) {
    var s = streams[key];
    if (!s) return;
    delete streams[key];
    drawStream(key, s);
  }

  function finishAll() {
    Object.keys(streams).forEach(finishStream);
  }

  // The turn is over: it settled or it failed. The daemon delivers the
  // whole answer right after `turn_finished` (`final_chunk`, at its
  // delivery boundary), so the reply is rendered and its bubble kept for
  // that answer: it lands there, not in a second bubble.
  function settleStream(key) {
    var s = streams[key];
    if (s && !s.settled) {
      drawStream(key, s);
      s.settled = true;
    }
    if (!foreign(key)) document.getElementById("chat").classList.remove("streaming");
  }

  // Keep a sidebar badge (approvals, memory review) in step with the
  // live stream, so the persistent "N waiting" signal does not go stale
  // until the next reload. `data-nav` comes from the server-rendered nav.
  function bumpBadge(href, delta) {
    var link = document.querySelector("a[data-nav='" + href + "']");
    if (!link) return;
    var badge = link.querySelector(".badge");
    var n = (badge ? parseInt(badge.textContent, 10) || 0 : 0) + delta;
    if (n <= 0) {
      if (badge) badge.remove();
      return;
    }
    if (!badge) {
      badge = document.createElement("span");
      badge.className = "badge";
      link.appendChild(badge);
    }
    badge.textContent = String(n);
  }

  // Keep the transcript pinned to the newest message unless the operator
  // scrolled up to read something.
  function atBottom() {
    return log.scrollTop + log.clientHeight >= log.scrollHeight - 48;
  }
  function scrollBottom(force) {
    if (force || atBottom()) log.scrollTop = log.scrollHeight;
  }

  // Set a sidebar badge to an absolute count (the queue reports depth).
  function setBadge(href, n) {
    var link = document.querySelector("a[data-nav='" + href + "']");
    if (!link) return;
    var badge = link.querySelector(".badge");
    if (n <= 0) {
      if (badge) badge.remove();
      return;
    }
    if (!badge) {
      badge = document.createElement("span");
      badge.className = "badge";
      link.appendChild(badge);
    }
    badge.textContent = String(n);
  }

  // A system line; a foreign source's notices say whose they are.
  function system(text, cls, key) {
    var card = bubble("system");
    var prefix = key && foreign(key) ? sourceLabel(key) + " · " : "";
    var row = line(card, prefix + text, cls || "muted");
    if (!cls) row.style.textAlign = "center";
    return card;
  }

  function handleEvent(ev) {
    // Turn-scoped events carry their source; unstamped ones are the
    // operator's own or for everyone.
    var key = ev.source || ownSource;
    switch (ev.ev) {
      case "inbound":
        // This page's own sends are drawn the moment they leave; the echo
        // of one would show it twice.
        if (key === ownSource) break;
        line(bubble("user"), sourceLabel(key) + ": " + ev.text);
        break;
      case "turn_started": {
        finishStream(key);
        if (!foreign(key)) document.getElementById("chat").classList.add("streaming");
        var s0 = stream(key);
        s0.pending = line(s0.card, "thinking…", "pending muted");
        scrollBottom(true);
        break;
      }
      case "delta": {
        var s = liveStream(key);
        if (s.pending) {
          s.pending.remove();
          s.pending = null;
        }
        s.text += ev.text;
        s.card.appendChild(document.createTextNode(ev.text));
        scrollBottom();
        break;
      }
      case "tool_started": {
        var st = liveStream(key);
        if (st.pending) {
          st.pending.remove();
          st.pending = null;
        }
        line(st.card, "\u25b8 " + ev.tool + " " + (ev.detail || ""), "tool muted");
        break;
      }
      case "tool_finished": {
        var sf = liveStream(key);
        // Replace this tool's running row (same tool name, last one).
        var rows = sf.card.querySelectorAll(".tool");
        var row = null;
        for (var k = rows.length - 1; k >= 0; k--) {
          if (rows[k].textContent.indexOf("\u25b8 " + ev.tool + " ") === 0) {
            row = rows[k];
            break;
          }
        }
        var done = ev.ok
          ? "\u2713 " + ev.tool + " " + (ev.ms || 0) + "ms"
          : "\u2717 " + ev.tool + " " + (ev.error || "failed");
        var status = row || line(sf.card, done, "tool muted");
        status.textContent = done;
        status.className = "tool " + (ev.ok ? "ok" : "bad");
        if (ev.output) {
          // The engine's tool output on demand (dim, bounded server-side).
          var det = document.createElement("details");
          var sum = document.createElement("summary");
          sum.textContent = "output";
          var pre = document.createElement("pre");
          pre.textContent = ev.output;
          det.appendChild(sum);
          det.appendChild(pre);
          status.parentNode.insertBefore(det, status.nextSibling);
        }
        scrollBottom();
        break;
      }
      case "note": {
        var sn = liveStream(key);
        sn.notes.push(ev.text);
        if (sn.pending) sn.pending.textContent = sn.notes.join("\n");
        break;
      }
      case "notice":
        system(ev.text, "muted", ev.source);
        break;
      case "reminder":
        // A fired reminder is its own message; without this it was lost on
        // the panel entirely.
        system("\u23f0 " + ev.text, "muted", ev.source);
        break;
      case "approval": {
        bumpBadge("/approvals", 1);
        var ac = bubble("approval");
        ac.setAttribute("data-approval", ev.id);
        line(ac, "approval " + ev.id);
        line(ac, ev.question);
        var actions = document.createElement("div");
        var allow = document.createElement("button");
        allow.textContent = "Allow";
        var deny = document.createElement("button");
        deny.textContent = "Deny";
        allow.addEventListener("click", function () {
          decide(ev.id, "y", actions);
        });
        deny.addEventListener("click", function () {
          decide(ev.id, "n", actions);
        });
        actions.appendChild(allow);
        actions.appendChild(deny);
        ac.appendChild(actions);
        break;
      }
      case "approval_settled": {
        bumpBadge("/approvals", -1);
        // Only the card that was decided; another ask still pending keeps
        // its buttons.
        var card = log.querySelector(".approval[data-approval='" + cssEscape(ev.id) + "']");
        if (!card) break;
        var buttons = card.querySelectorAll("button");
        for (var i = 0; i < buttons.length; i++) buttons[i].disabled = true;
        if (!card.querySelector(".settled")) {
          line(card, "approval " + ev.id + " \u2192 " + ev.status, "settled muted");
        }
        break;
      }
      case "skill_proposal": {
        var sp = bubble("approval");
        line(sp, "\ud83e\udde9 proposed skill: " + ev.name);
        line(sp, ev.description, "muted");
        var sa = document.createElement("div");
        var accept = document.createElement("button");
        accept.textContent = "Accept";
        var reject = document.createElement("button");
        reject.textContent = "Reject";
        accept.addEventListener("click", function () {
          send("/skills accept " + ev.id);
          disableAll(sa);
        });
        reject.addEventListener("click", function () {
          send("/skills reject " + ev.id);
          disableAll(sa);
        });
        sa.appendChild(accept);
        sa.appendChild(reject);
        sp.appendChild(sa);
        break;
      }
      case "final_chunk": {
        // The whole answer, delivered once the turn has settled. It lands
        // in the turn's own bubble — or in a new one when that is gone (a
        // connection that missed the turn) or already holds an answer —
        // and replaces whatever streamed. Chunks after the first append.
        var index = ev.index || 1;
        var sc = stream(key);
        if (index <= 1 && sc.delivered) {
          delete streams[key];
          sc = stream(key);
        }
        sc.text = index <= 1 ? ev.text || "" : sc.text + (ev.text || "");
        drawStream(key, sc);
        sc.settled = true;
        sc.delivered = true;
        scrollBottom();
        break;
      }
      case "file": {
        var fb = bubble("assistant");
        var fname = String(ev.name || "file").split(/[\\/]/).pop();
        var href = "/file/" + encodeURIComponent(fname);
        var link = document.createElement("a");
        link.href = href;
        link.target = "_blank";
        link.rel = "noopener noreferrer";
        link.textContent = "\ud83c\udfce " + (ev.name || "file");
        fb.appendChild(link);
        if (/\.(png|jpe?g|webp|gif)$/i.test(fname)) {
          var img = document.createElement("img");
          img.className = "thumb";
          img.src = href;
          img.alt = ev.name || "image";
          fb.appendChild(img);
        }
        if (ev.caption) line(fb, ev.caption, "muted");
        break;
      }
      case "plan": {
        // A turn opens with an empty plan: nothing to show for it.
        if (!ev.items || !ev.items.length) break;
        var pb = bubble(foreign(key) ? "assistant plan foreign" : "assistant plan");
        if (foreign(key)) line(pb, sourceLabel(key), "muted source");
        (ev.items || []).forEach(function (item) {
          var done = /done|complete|checked/i.test(item.state || "");
          line(pb, (done ? "\u2611 " : "\u2610 ") + item.text, done ? "ok" : "muted");
        });
        break;
      }
      case "settings": {
        // The chips describe this session; another user's model is not
        // this page's.
        if (foreign(key)) break;
        var m = document.getElementById("chip-mode");
        if (m && ev.mode) m.textContent = ev.mode;
        var mm = document.getElementById("chip-model");
        if (mm && ev.model) mm.textContent = ev.model;
        break;
      }
      case "context": {
        if (foreign(key)) break;
        var c = document.getElementById("chip-ctx");
        if (c && ev.window) {
          c.hidden = false;
          c.textContent =
            "ctx " + Math.round((ev.used / ev.window) * 100) + "%";
        }
        break;
      }
      case "queue":
        // The queue badge is this session's; another user's depth is not
        // its business.
        if (foreign(key)) break;
        setBadge("/queue", ev.depth || 0);
        break;
      case "memory_proposal":
        // The review inbox grows; the Memory badge says so live.
        bumpBadge("/memory", 1);
        break;
      case "session":
        if (ev.status === "Idle") document.getElementById("chat").classList.remove("streaming");
        break;
      case "turn_finished": {
        settleStream(key);
        system(
          "\u00b7 " +
            (ev.stop || "") +
            " \u00b7 $" +
            Number(ev.cost_usd || 0).toFixed(4) +
            " \u00b7 " +
            (ev.tokens || 0) +
            " tokens",
          "muted",
          ev.source
        );
        break;
      }
      case "error": {
        settleStream(key);
        var err = system("! [" + ev["class"] + "] " + ev.message, "error-line", ev.source);
        err.lastChild.style.color = "var(--bad)";
        if (ev.retryable) {
          var retry = document.createElement("button");
          retry.className = "sm";
          retry.textContent = "\u21bb retry";
          retry.addEventListener("click", function () {
            send("/retry");
          });
          err.appendChild(retry);
        }
        break;
      }
      default:
        break;
    }
    scrollBottom();
  }

  // An id inside a CSS attribute selector.
  function cssEscape(text) {
    return String(text).replace(/["\\]/g, "\\$&");
  }

  function disableAll(container) {
    var buttons = container.querySelectorAll("button");
    for (var i = 0; i < buttons.length; i++) buttons[i].disabled = true;
  }

  function enableAll(container) {
    var buttons = container.querySelectorAll("button");
    for (var i = 0; i < buttons.length; i++) buttons[i].disabled = false;
  }

  // The panel's JSON answer, or an error object: never a thrown parse
  // error, never a silent failure.
  function readJson(r) {
    if (r.status === 401) {
      location.href = "/login";
      return Promise.resolve(null);
    }
    return r.text().then(function (body) {
      try {
        return JSON.parse(body);
      } catch (_) {
        return { error: "the panel answered with an error (" + r.status + ")" };
      }
    });
  }

  // One operator operation (`docs/contract/admin-socket.md`). `done` gets
  // the reply, or an error object: never a thrown parse error, never a
  // silent failure.
  function op(body, done) {
    fetch("/op", {
      method: "POST",
      headers: {
        "X-Ka-Agent": "1",
        "Accept": "application/json",
        "Content-Type": "application/json",
      },
      body: JSON.stringify(body),
    })
      .then(readJson)
      .then(function (data) {
        if (data !== null) done(data || {});
      })
      .catch(function () {
        done({ error: "could not reach ka-agent — is it running? (`ka-agent status`)" });
      });
  }

  function decide(id, decision, actions) {
    disableAll(actions);
    // The router command the terminal types. It says nothing once the
    // decision landed; otherwise its reply says why, and the buttons come
    // back rather than greying out.
    var command = (decision === "y" ? "/y " : "/n ") + id;
    op({ op: "say", text: command }, function (data) {
      var why = data.error || data.reply;
      if (!why) return;
      enableAll(actions);
      line(actions.parentNode, "! " + why, "error-line");
    });
  }

  function send(text) {
    var v = (typeof text === "string" ? text : input.value).trim();
    if (!v) return;
    if (typeof text !== "string") input.value = "";
    // The user's bubble goes above a reply that is still streaming: it
    // never cuts that reply in two.
    var mine = streams[ownSource];
    var card = document.createElement("div");
    card.className = "bubble user";
    card.textContent = v;
    if (mine) log.insertBefore(card, mine.card);
    else log.appendChild(card);
    scrollBottom(true);
    // A router command answers here; a message answers on the stream.
    op({ op: "say", text: v }, function (data) {
      if (data.error) system("! " + data.error, "error-line");
      else if (data.reply) system(data.reply, "muted");
    });
  }

  form.addEventListener("submit", function (e) {
    e.preventDefault();
    send();
  });
  // Header actions: the same commands the router knows, sent as messages.
  var actions = document.querySelectorAll("[data-cmd]");
  for (var a = 0; a < actions.length; a++) {
    actions[a].addEventListener("click", function () {
      send(this.getAttribute("data-cmd"));
    });
  }
  // Attachments: one file per request lands under the caller role's
  // attachments/ and the @ref is appended to the draft (the engine expands
  // it like any other reference).
  var fileInput = document.getElementById("file");
  function upload(file) {
    system("uploading " + file.name + "\u2026", "muted");
    if (file.size > UPLOAD_MAX) {
      system("! " + file.name + " is over 8 MiB — the panel cannot attach it", "error-line");
      return;
    }
    var name = String(file.name || "file").split(/[\\/]/).pop();
    fetch("/upload", {
      method: "POST",
      headers: {
        "X-Ka-Agent": "1",
        "X-Ka-Filename": name,
        "Content-Type": file.type || "application/octet-stream",
      },
      body: file,
    })
      .then(readJson)
      .then(function (data) {
        if (data === null) return;
        if (data.ref) {
          input.value = (input.value ? input.value.replace(/\s*$/, " ") : "") + data.ref + " ";
          input.focus();
          system("attached " + data.name, "muted");
        } else {
          system("! " + ((data && data.error) || "upload failed"), "error-line");
        }
      })
      .catch(function () {
        system("! upload failed — is ka-agent running?", "error-line");
      });
  }
  if (fileInput)
    fileInput.addEventListener("change", function () {
      var file = fileInput.files && fileInput.files[0];
      if (file) upload(file);
      fileInput.value = "";
    });
  var privateBtn = document.getElementById("private");
  if (privateBtn)
    privateBtn.addEventListener("click", function () {
      // Send the command without spending the operator's draft.
      var draft = input.value;
      input.value = "/new private";
      send();
      input.value = draft;
    });
  input.addEventListener("keydown", function (e) {
    if (e.key === "Enter" && !e.shiftKey) {
      e.preventDefault();
      send();
    }
  });

  // Start at the newest message of a server-rendered transcript.
  log.scrollTop = log.scrollHeight;
  // `/` focuses the composer unless the operator is already typing.
  document.addEventListener("keydown", function (e) {
    if (
      e.key === "/" &&
      !e.metaKey &&
      !e.ctrlKey &&
      e.target !== input &&
      !(e.target && /^(INPUT|TEXTAREA|SELECT)$/.test(e.target.tagName))
    ) {
      e.preventDefault();
      input.focus();
    }
  });

  // The transcript on arrival: the user's words verbatim, the answer as
  // the same Markdown the stream renders, under its time and id. A private
  // turn's usage-only row carries no text and draws nothing.
  function two(n) {
    return (n < 10 ? "0" : "") + n;
  }

  function showHistory(data) {
    var turns = data.turns || [];
    for (var i = 0; i < turns.length; i++) {
      var t = turns[i];
      var answer = t.answer || "";
      if (!t.inbound && !answer) continue;
      line(bubble("user"), t.inbound || "");
      var card = bubble("assistant");
      var when = new Date(t.created_ms || 0);
      line(
        card,
        two(when.getHours()) +
          ":" +
          two(when.getMinutes()) +
          " \u00b7 " +
          String(t.id || "").slice(-8),
        "muted"
      );
      md(card, answer);
    }
    if (data.error) system("! " + data.error, "error-line");
    else if (!turns.length)
      system("Ka is ready — say hi; commands start with /");
  }

  // The chips describe this session, as `status` reports it.
  function showStatus(data) {
    var report = data.report || {};
    var mode = document.getElementById("chip-mode");
    if (mode && report.mode) mode.textContent = report.mode;
    var model = document.getElementById("chip-model");
    if (model) model.textContent = report.model || "no model";
    var waiting = document.getElementById("chip-approvals");
    if (waiting) {
      var n = report.pending_approvals || 0;
      waiting.hidden = n <= 0;
      waiting.textContent = n + " approval(s) waiting";
    }
  }

  // The live stream. EventSource retries a dropped connection by itself;
  // it closes for good when the daemon refuses it (the session ended), and
  // a stream that dies in silence would leave a reply streaming forever.
  var drawn = false;
  var early = [];
  var saidReconnecting = false;
  try {
    var source = new EventSource("/events");
    source.onmessage = function (m) {
      saidReconnecting = false;
      var ev;
      try {
        ev = JSON.parse(m.data);
      } catch (_) {
        return;
      }
      // What arrives before the transcript is drawn waits for it, so
      // nothing lands above a turn that already happened.
      if (drawn) handleEvent(ev);
      else early.push(ev);
    };
    source.onerror = function () {
      if (source.readyState === 2) {
        finishAll();
        document.getElementById("chat").classList.remove("streaming");
        var end = bubble("system");
        line(
          end,
          "the live connection closed — the session ended or the daemon restarted.",
          "muted"
        );
        var again = document.createElement("a");
        again.href = location.pathname;
        again.textContent = "reload";
        end.appendChild(again);
        var signin = document.createElement("a");
        signin.href = "/login";
        signin.textContent = " · sign in again";
        end.appendChild(signin);
      } else if (!saidReconnecting) {
        saidReconnecting = true;
        system("connection lost — reconnecting\u2026", "muted");
      }
    };
  } catch (_) {}

  // The session, then the transcript; only then does the stream speak.
  op({ op: "status" }, showStatus);
  op({ op: "history", limit: 20 }, function (data) {
    showHistory(data);
    drawn = true;
    early.forEach(handleEvent);
    early = [];
    scrollBottom(true);
  });
})();
