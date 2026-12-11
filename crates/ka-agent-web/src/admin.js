// Ka Agent admin chrome: live sidebar badges and the list pages that a
// decision taken elsewhere changes. One EventSource, no polling; the badge
// counts are absolute (`badges` operation), so the chat script's own event
// deltas cannot double-count them.
(function () {
  "use strict";
  if (typeof EventSource === "undefined") return;
  var path = location.pathname;
  // The chat page carries chat.js and its own stream; it keeps its badges
  // from that stream's deltas. No second connection there.
  if (path === "/") return;
  // The nav exists only on the operator's pages; a member's page has none.
  if (!document.querySelector("a[data-nav]")) return;

  function setBadge(href, n) {
    var link = document.querySelector("a[data-nav='" + href + "']");
    if (!link) return;
    var badge = link.querySelector(".badge");
    n = n > 0 ? n : 0;
    if (n === 0) {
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

  var pending = false;
  function refresh() {
    pending = false;
    fetch("/op", {
      method: "POST",
      headers: { "Content-Type": "application/json", "X-Ka-Agent": "1" },
      body: JSON.stringify({ op: "badges" }),
    })
      .then(function (r) {
        return r.json();
      })
      .then(function (d) {
        if (!d || !d.ok || !d.badges) return;
        setBadge("/approvals", d.badges.approvals);
        setBadge("/memory", d.badges.review);
        setBadge("/queue", d.badges.queued);
      })
      .catch(function () {});
  }
  function schedule() {
    if (pending) return;
    pending = true;
    setTimeout(refresh, 300);
  }

  // Only these events change a badge; everything else (turn deltas,
  // finals, session churn) must not cost an operation call.
  var notify = {
    approval: 1,
    approval_settled: 1,
    memory_proposal: 1,
    queue: 1,
    reminder: 1,
  };

  // A reload must never throw away a draft: while a form field has focus,
  // the badges still update and the table stays a little stale.
  function busy() {
    var el = document.activeElement;
    return !!el && /^(INPUT|TEXTAREA|SELECT)$/.test(el.tagName);
  }

  // The one page a kind of event changes: reload it so the cards/tables are
  // the daemon's, not a stale copy. Throttled so a burst of events (a
  // decision, then its settled event) reloads once.
  var page =
    path === "/approvals"
      ? "approvals"
      : path === "/memory"
        ? "memory"
        : path === "/tasks"
          ? "tasks"
          : null;
  var last = 0;
  var source = new EventSource("/events");
  source.onmessage = function (m) {
    var ev;
    try {
      ev = JSON.parse(m.data);
    } catch (_) {
      return;
    }
    // Deltas are the chat's; they never move an admin surface.
    if (!ev || ev.ev === "delta") return;
    if (notify[ev.ev]) schedule();
    if (!page) return;
    var hit =
      (page === "approvals" &&
        (ev.ev === "approval" || ev.ev === "approval_settled")) ||
      (page === "memory" && ev.ev === "memory_proposal") ||
      (page === "tasks" && ev.ev === "reminder");
    var now = Date.now();
    if (hit && !busy() && (last === 0 || now - last > 1500)) {
      last = now;
      location.reload();
    }
  };
})();
