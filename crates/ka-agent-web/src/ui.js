// Ka Agent web UI: theme preference. No framework, no external assets.
// "system" follows prefers-color-scheme; light/dark pin the palette through
// `data-theme` (the stylesheet keeps both token sets).
(function () {
  "use strict";
  var KEY = "ka-theme";
  var order = ["system", "light", "dark"];
  var root = document.documentElement;
  var button = document.getElementById("theme-toggle");
  var current = "system";
  try {
    current = localStorage.getItem(KEY) || "system";
  } catch (_) {}
  if (order.indexOf(current) < 0) current = "system";

  function apply(theme) {
    if (theme === "light" || theme === "dark") {
      root.setAttribute("data-theme", theme);
    } else {
      root.removeAttribute("data-theme");
    }
    if (button) button.textContent = "theme: " + theme;
  }

  apply(current);
  if (button) {
    button.addEventListener("click", function () {
      current = order[(order.indexOf(current) + 1) % order.length];
      try {
        localStorage.setItem(KEY, current);
      } catch (_) {}
      apply(current);
    });
  }
})();

// Forms: every mutating POST carries the panel's `X-Ka-Agent: 1` header (the
// server refuses POSTs without it — the second CSRF lock beside
// SameSite=Strict). Plain HTML forms cannot send headers, so their submits are
// intercepted and replayed through fetch; the response replaces the document.
(function () {
  "use strict";

  // A reply that is not a page (a plain-text or JSON refusal) must not
  // blank the panel: it becomes a short page that says what went wrong
  // and offers the way back.
  function showErrorPage(status, text) {
    document.body.textContent = "";
    var title = document.createElement("h1");
    title.textContent = "that did not work" + (status ? " (" + status + ")" : "");
    var detail = document.createElement("pre");
    detail.className = "flash bad";
    detail.style.whiteSpace = "pre-wrap";
    detail.textContent = text || "(no detail)";
    var back = document.createElement("p");
    var link = document.createElement("a");
    link.href = document.referrer || "/";
    link.textContent = "\u2190 back";
    back.appendChild(link);
    document.body.appendChild(title);
    document.body.appendChild(detail);
    document.body.appendChild(back);
  }

  document.addEventListener("submit", function (ev) {
    var form = ev.target;
    if (!form || form.tagName !== "FORM") return;
    var method = (form.getAttribute("method") || "get").toLowerCase();
    if (method !== "post") return;
    ev.preventDefault();
    // The pressed button is part of the form data (which action it chose:
    // allow or deny, accept or reject). `new FormData(form)` alone leaves
    // every button out.
    var data = new FormData(form, ev.submitter);
    // The settings form remembers the value each control was rendered
    // with: one the operator did not touch is left out, so a save writes
    // only real changes.
    var rendered = form.querySelectorAll("[data-initial]");
    for (var i = 0; i < rendered.length; i++) {
      var el = rendered[i];
      if (el.name && el.type !== "hidden" && el.value === el.getAttribute("data-initial")) {
        data.delete(el.name);
      }
    }
    var action = form.getAttribute("action") || location.pathname;
    fetch(action, {
      method: "POST",
      headers: { "X-Ka-Agent": "1" },
      body: new URLSearchParams(data),
      credentials: "same-origin",
      redirect: "follow",
    })
      .then(function (r) {
        if (r.status === 401) {
          location.href = "/login";
          return null;
        }
        return r.text().then(function (body) {
          return {
            html: (r.headers.get("content-type") || "").indexOf("text/html") !== -1,
            status: r.status,
            body: body,
          };
        });
      })
      .then(function (res) {
        if (res === null) return;
        if (res.html) {
          document.open();
          document.write(res.body);
          document.close();
        } else {
          showErrorPage(res.status, res.body);
        }
      })
      .catch(function () {
        alert(
          "could not reach ka-agent — is the daemon running? Check with `ka-agent status`."
        );
      });
  });
})();
