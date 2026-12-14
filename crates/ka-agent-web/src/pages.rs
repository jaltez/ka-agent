//! Server-rendered HTML pages. All user-derived text goes through
//! [`escape_html`](crate::escape_html). Mutations are POST-only.

use crate::{Response, escape_html};
use ka_agent_channels::ops;
use ka_agent_runtime::Runtime;
use ka_agent_store::Store;

/// One sidebar entry: `(path, label, badge count)`.
type NavItem = (&'static str, &'static str, usize);

const STYLE: &str = r#"<style>
/* Essence Light & Dark palette tokens (aligned with ka-harness / Essence). */
:root{
  --bg:#fbf8f3;--fg:#201e1c;--muted:#5d5954;--border:#e7e2dc;--border-strong:#d3cfc8;
  --accent:#6a43b0;--accent-fg:#fbf8f3;--accent-soft:#ebe4f7;--surface:#ffffff;--surface-2:#f3efe9;
  --ok:#417820;--ok-soft:#eef5e7;--bad:#b12532;--bad-soft:#fcecee;--warn:#8a6209;--warn-soft:#f9f2df;
  --user-code-bg:rgba(0,0,0,.18);
  --radius:10px;--radius-lg:14px;--shadow:0 1px 2px rgba(17,16,14,.05),0 8px 24px rgba(17,16,14,.06);
  --mono:ui-monospace,SFMono-Regular,Menlo,Consolas,monospace;
}
@media(prefers-color-scheme:dark){:root:not([data-theme="light"]){
  --bg:#171615;--fg:#e3e0dc;--muted:#a7a29c;--border:#272523;--border-strong:#3c3935;
  --accent:#c0a3ff;--accent-fg:#141312;--accent-soft:#2b2636;--surface:#1f1e1c;--surface-2:#1c1b1a;
  --ok:#9dd677;--ok-soft:#1f281b;--bad:#fe8589;--bad-soft:#2d1a1c;--warn:#ecc865;--warn-soft:#2a2417;
  --user-code-bg:rgba(255,255,255,.22);
  --shadow:0 1px 2px rgba(9,8,7,.45),0 8px 24px rgba(9,8,7,.4);
}}
:root[data-theme="dark"]{
  --bg:#171615;--fg:#e3e0dc;--muted:#a7a29c;--border:#272523;--border-strong:#3c3935;
  --accent:#c0a3ff;--accent-fg:#141312;--accent-soft:#2b2636;--surface:#1f1e1c;--surface-2:#1c1b1a;
  --ok:#9dd677;--ok-soft:#1f281b;--bad:#fe8589;--bad-soft:#2d1a1c;--warn:#ecc865;--warn-soft:#2a2417;
  --user-code-bg:rgba(255,255,255,.22);
  --shadow:0 1px 2px rgba(9,8,7,.45),0 8px 24px rgba(9,8,7,.4);
}
*{box-sizing:border-box}
[hidden]{display:none !important}
html,body{height:100%}
body{margin:0;font:14.5px/1.55 system-ui,-apple-system,'Segoe UI',Roboto,sans-serif;background:var(--bg);color:var(--fg);-webkit-font-smoothing:antialiased}
a{color:var(--accent);text-decoration:none}
a:hover{text-decoration:underline}
.layout{display:flex;min-height:100vh;max-width:1240px;margin:0 auto}
aside{width:224px;flex:none;padding:1rem .7rem 1.4rem;border-right:1px solid var(--border);background:var(--surface);position:sticky;top:0;height:100vh;overflow-y:auto}
aside .brand{display:block;padding:.35rem .65rem 1.1rem;font-weight:700;letter-spacing:.01em}
aside .brand .who{display:block;font-weight:500;color:var(--muted);font-size:.8rem;margin-top:.15rem}
.navlabel{padding:.9rem .65rem .3rem;font-size:.7rem;letter-spacing:.09em;text-transform:uppercase;color:var(--muted)}
.themebtn{width:calc(100% - 1.3rem);justify-content:flex-start;margin:.6rem .65rem 0;font-size:.8rem}
aside a{display:flex;align-items:center;justify-content:space-between;gap:.5rem;padding:.42rem .65rem;margin:.05rem 0;border-radius:8px;color:var(--fg);text-decoration:none;font-size:.93rem}
aside a:hover{background:var(--surface-2);text-decoration:none}
aside a.active{background:var(--accent-soft);color:var(--accent);font-weight:600}
aside a .badge{background:var(--accent);color:var(--accent-fg)}
.badge{display:inline-flex;align-items:center;justify-content:center;min-width:1.35rem;height:1.35rem;padding:0 .4rem;border-radius:99px;background:var(--accent);color:var(--accent-fg);font-size:.72rem;font-weight:600}
main{flex:1;padding:1.6rem 2rem 3rem;min-width:0}
.pagehead{display:flex;align-items:flex-start;justify-content:space-between;gap:1rem;flex-wrap:wrap;margin:0 0 1.2rem}
.pagehead h1{font-size:1.4rem;line-height:1.2;margin:0}
.pagehead .sub{color:var(--muted);margin-top:.25rem;max-width:62ch}
.pagehead .actions{display:flex;gap:.45rem;flex-wrap:wrap}
h2{font-size:1.02rem;margin:1.5rem 0 .6rem;letter-spacing:.01em}
h3{font-size:.92rem;margin:1rem 0 .4rem}
.card{background:var(--surface);border:1px solid var(--border);border-radius:var(--radius-lg);padding:1rem 1.1rem;margin:.75rem 0;box-shadow:var(--shadow)}
.card h2,.card h3{margin-top:0}
.card .cardhead{display:flex;align-items:center;justify-content:space-between;gap:.6rem;margin:-.1rem 0 .7rem}
.card .cardhead .k{color:var(--muted);font-size:.78rem;text-transform:uppercase;letter-spacing:.07em}
button,.btn{font:inherit;font-size:.9rem;display:inline-flex;align-items:center;gap:.35rem;border:1px solid var(--border-strong);background:var(--surface);color:var(--fg);border-radius:8px;padding:.38rem .8rem;cursor:pointer;line-height:1.2;transition:border-color .12s,background .12s}
button:hover,.btn:hover{border-color:var(--accent);text-decoration:none}
button.primary,.btn.primary{background:var(--accent);border-color:var(--accent);color:var(--accent-fg)}
button.primary:hover{filter:brightness(1.06)}
button.ghost,.btn.ghost{border-color:transparent;background:transparent;color:var(--muted)}
button.ghost:hover{background:var(--surface-2);color:var(--fg)}
button.danger{color:var(--bad);border-color:var(--bad)}
button.sm{padding:.22rem .55rem;font-size:.82rem}
button:disabled{opacity:.5;cursor:not-allowed}
:focus-visible{outline:2px solid var(--accent);outline-offset:2px}
input,select,textarea{font:inherit;color:var(--fg);background:var(--surface);border:1px solid var(--border-strong);border-radius:8px;padding:.42rem .6rem;min-height:2.1rem}
input:focus,select:focus,textarea:focus{border-color:var(--accent);outline:none;box-shadow:0 0 0 3px var(--accent-soft)}
textarea{resize:vertical;min-height:4.5rem;width:100%}
label.field{display:block;margin:.55rem 0}
label.field>span{display:block;font-size:.8rem;color:var(--muted);margin-bottom:.22rem}
label.field input,label.field select,label.field textarea{width:100%}
.formrow{display:flex;gap:.5rem;flex-wrap:wrap;align-items:end}
.formrow>*{margin:0}
.muted{color:var(--muted)}
.small{font-size:.85rem}
.mono,code,pre{font-family:var(--mono);font-size:.86em}
code{background:var(--surface-2);border:1px solid var(--border);border-radius:5px;padding:.06rem .32rem}
pre{background:var(--surface-2);border:1px solid var(--border);border-radius:10px;padding:.7rem .9rem;overflow:auto}
pre code{background:none;border:0;padding:0}
table{border-collapse:collapse;width:100%;font-size:.9rem}
th,td{border-bottom:1px solid var(--border);padding:.5rem .55rem;text-align:left;vertical-align:top}
th{color:var(--muted);font-weight:600;font-size:.75rem;text-transform:uppercase;letter-spacing:.06em}
tr:last-child td{border-bottom:0}
tbody tr:hover{background:var(--surface-2)}
.tablewrap{overflow-x:auto;border:1px solid var(--border);border-radius:var(--radius);background:var(--surface)}
.tablewrap table{min-width:100%}
.tablewrap th,.tablewrap td{padding:.55rem .7rem}
.statgrid{display:grid;grid-template-columns:repeat(auto-fit,minmax(200px,1fr));gap:.75rem}
.statgrid .card{margin:0}
.statgrid .k{color:var(--muted);font-size:.75rem;text-transform:uppercase;letter-spacing:.07em}
.statgrid .v{font-size:1.15rem;margin-top:.2rem;font-weight:600}
.grid2{display:grid;grid-template-columns:repeat(auto-fit,minmax(300px,1fr));gap:.75rem;align-items:start}
.chip{display:inline-flex;align-items:center;gap:.3rem;border:1px solid var(--border);border-radius:99px;padding:.12rem .6rem;font-size:.8rem;color:var(--muted);background:var(--surface)}
.chip b{color:var(--fg);font-weight:600}
.chip.warn{border-color:var(--warn);color:var(--warn);background:var(--warn-soft)}
.tag{display:inline-block;border-radius:6px;padding:.08rem .45rem;font-size:.75rem;background:var(--surface-2);border:1px solid var(--border)}
.empty{border:1px dashed var(--border-strong);border-radius:var(--radius);padding:1rem;color:var(--muted);text-align:center}
.flash{border-left:3px solid var(--accent);background:var(--accent-soft);padding:.55rem .8rem;border-radius:8px;margin:.6rem 0}
.flash.bad{border-left-color:var(--bad);background:var(--bad-soft)}
.flash.ok{border-left-color:var(--ok);background:var(--ok-soft)}
.bar{height:.45rem;border-radius:99px;background:var(--border);overflow:hidden}
.bar>i{display:block;height:100%;background:var(--accent)}
.ok{color:var(--ok)}.bad{color:var(--bad)}.warn{color:var(--warn)}
.actions{display:flex;gap:.4rem;flex-wrap:wrap;align-items:center}
.nowrap{white-space:nowrap}
/* chat */
#chat{display:flex;flex-direction:column;height:calc(100vh - 10.5rem)}
#chatbar{display:flex;align-items:center;gap:.4rem;flex-wrap:wrap;padding:.1rem 0 .6rem}
#chatbar .spacer{flex:1}
#log{flex:1;overflow-y:auto;padding:.4rem .2rem;display:flex;flex-direction:column;gap:.1rem}
.bubble{max-width:78%;border-radius:14px;padding:.55rem .9rem;margin:.28rem 0;white-space:pre-wrap;word-wrap:break-word;line-height:1.5}
.bubble.user{align-self:flex-end;background:var(--accent);color:var(--accent-fg);border-bottom-right-radius:4px}
.bubble.user code{background:var(--user-code-bg);border-color:transparent;color:inherit}
.error-line{color:var(--bad)}
.bubble.assistant{align-self:flex-start;background:var(--surface);border:1px solid var(--border);border-bottom-left-radius:4px}
.bubble.system{align-self:center;background:none;color:var(--muted);font-size:.85rem;max-width:100%}
.bubble.approval{align-self:flex-start;background:var(--warn-soft);border:1px solid var(--warn);max-width:100%}
.bubble .tool{font-size:.85rem;color:var(--muted);white-space:pre-wrap}
.bubble .tool.ok{color:var(--ok)}
.bubble .tool.bad{color:var(--bad)}
.bubble details{margin-top:.25rem}
.bubble details summary{cursor:pointer;color:var(--muted);font-size:.82rem}
.bubble img.thumb{max-width:320px;max-height:240px;border-radius:8px;display:block;margin-top:.35rem}
details.card>summary{cursor:pointer;list-style:none;display:flex;align-items:center;gap:.5rem;flex-wrap:wrap}
details.card>summary::-webkit-details-marker{display:none}
details.card>summary:before{content:'▸';color:var(--muted)}
details.card[open]>summary:before{content:'▾'}
.bubble .meta{color:var(--muted);font-size:.75rem;margin-bottom:.15rem}
#chat.streaming #log:after{content:'▍';color:var(--accent);animation:blink 1s steps(2) infinite;align-self:flex-start;margin-left:.3rem}
@keyframes blink{50%{opacity:0}}
form#send{display:flex;gap:.5rem;padding:.65rem 0 0;align-items:flex-end;position:sticky;bottom:0;background:var(--bg);padding-bottom:.4rem}
#text{flex:1;font:inherit;border:1px solid var(--border-strong);border-radius:12px;background:var(--surface);color:var(--fg);padding:.6rem .85rem;min-height:2.6rem;max-height:12rem}
#text:focus{border-color:var(--accent);box-shadow:0 0 0 3px var(--accent-soft);outline:none}
.filebtn{display:inline-flex;align-items:center;justify-content:center;border:1px solid var(--border-strong);border-radius:9px;padding:.42rem .6rem;cursor:pointer;background:var(--surface);min-height:2.6rem}
.filebtn:hover{border-color:var(--accent)}
.kbd{font-family:var(--mono);font-size:.75rem;border:1px solid var(--border-strong);border-bottom-width:2px;border-radius:5px;padding:0 .28rem;background:var(--surface)}
/* mobile */
@media(max-width:820px){
  .layout{flex-direction:column}
  aside{width:auto;height:auto;position:static;border-right:0;border-bottom:1px solid var(--border);padding:.4rem .55rem .6rem;overflow:visible;display:flex;flex-wrap:wrap;align-items:center}
  aside .brand{flex:1 1 100%;display:block;padding:.25rem .5rem}
  aside .brand .who{display:none}
  .navlabel{flex:1 1 100%;padding:.4rem .5rem .1rem}
  aside a{margin:.12rem .1rem;padding:.3rem .55rem}
  form#send{flex-wrap:wrap}
  #text{flex:1 1 100%}
  form#send button.primary{margin-left:auto}
  .navlabel{display:inline-block;padding:.35rem .4rem;font-size:.66rem}
  aside a{display:inline-flex;margin:.1rem .1rem;padding:.32rem .55rem}
  main{padding:1rem .9rem 2.5rem}
  .pagehead{margin-bottom:.8rem}
  #chat{height:auto;min-height:60vh;flex:1}
  .bubble{max-width:92%}
}
</style>"#;

/// The viewport-aware head + sidebar layout (top bar on narrow screens).
/// Both the page title and the persona name are user-derived and escaped.
fn html_page(persona: &str, title: &str, body: String) -> String {
    format!(
        "<!DOCTYPE html>\n<html><head><title>{} — {}</title>\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">{STYLE}\
         <link rel=\"manifest\" href=\"/manifest.webmanifest\">\
         <link rel=\"icon\" href=\"/icon.svg\" type=\"image/svg+xml\">\
         <meta name=\"theme-color\" content=\"#6a43b0\">\
         <meta name=\"apple-mobile-web-app-capable\" content=\"yes\">\
         <meta name=\"apple-mobile-web-app-title\" content=\"Ka\">\
         <script src=\"/static/ui.js\" defer></script></head><body>\
         {body}</body></html>",
        escape_html(title),
        escape_html(persona)
    )
}

/// A page head using the display name of the profile the runtime serves
/// (`ops::chrome` reads `<data root>/memory/persona.md`).
fn runtime_page(runtime: &Runtime, title: &str, body: String) -> String {
    html_page(&ops::chrome(runtime).persona, title, body)
}

/// The panel chrome for the account pages (users, groups, knowledge): the
/// same stylesheet and header, without the live badges (they need a
/// runtime, and these pages are forms).
pub fn admin_shell(active: &str, title: &str, subtitle: &str, body: String) -> Response {
    let nav = [
        ("/users", "Users"),
        ("/groups", "Groups"),
        ("/kb", "Knowledge"),
        ("/agents", "Agents"),
        ("/", "Chat"),
        ("/status", "Status"),
    ];
    let links: String = nav
        .iter()
        .map(|(href, label)| {
            let class = if *href == active { " class=active" } else { "" };
            format!("<a href=\"{href}\"{class}>{}</a>", escape_html(label))
        })
        .collect();
    let body = format!(
        "<div class=\"layout\"><aside><a class=brand href=\"/\">Ka Agent</a>{links}</aside>         <main><div class=\"pagehead\"><div><h1>{}</h1><div class=\"sub\">{}</div></div></div>{}</main></div>",
        escape_html(title),
        escape_html(subtitle),
        body
    );
    Response::html(html_page("Ka Agent", title, body))
}

/// A page with the shared sidebar navigation. Badges: approvals waiting,
/// memory to review, queued messages.
fn nav_page(runtime: &Runtime, active: &str, title: &str, body: String) -> Response {
    nav_page_sub(runtime, active, title, "", body)
}

/// The same with a one-line description under the title (what the page is
/// for) — every page says why it exists, like the CLI help does.
fn nav_page_sub(
    runtime: &Runtime,
    active: &str,
    title: &str,
    subtitle: &str,
    body: String,
) -> Response {
    let chrome = ops::chrome(runtime);
    let approvals = chrome.approvals;
    let review = chrome.review;
    let queued = chrome.queued;
    let groups: [(&str, &[NavItem]); 3] = [
        ("Chat", &[("/", "Chat", 0), ("/queue", "Queue", queued)]),
        (
            "Operator",
            &[
                ("/status", "Status", 0),
                ("/users", "Users", 0),
                ("/groups", "Groups", 0),
                ("/kb", "Knowledge", 0),
                ("/agents", "Agents", 0),
                ("/approvals", "Approvals", approvals),
                ("/memory", "Memory", review),
                ("/skills", "Skills", 0),
                ("/history", "History", 0),
                ("/usage", "Usage", 0),
            ],
        ),
        (
            "System",
            &[
                ("/tasks", "Tasks & cron", 0),
                ("/profiles", "Profiles & roles", 0),
                ("/models", "Models & behavior", 0),
                ("/config", "Config", 0),
                ("/grants", "Grants", 0),
                ("/keys", "Keys & secrets", 0),
                ("/extensions", "Extensions", 0),
                ("/doctor", "Doctor", 0),
                ("/logs", "Logs", 0),
                ("/audit", "Audit", 0),
                ("/intents", "Intents", 0),
                ("/contacts", "Contacts", 0),
            ],
        ),
    ];
    let mut nav = String::new();
    for (group, items) in groups {
        nav.push_str(&format!("<div class=\"navlabel\">{group}</div>"));
        for (href, label, n) in items {
            let badge = if *n > 0 {
                format!("<span class=\"badge\">{n}</span>")
            } else {
                String::new()
            };
            let class = if *href == active { "active" } else { "" };
            // `data-nav` gives chat.js a stable hook for live badge
            // updates (approvals, memory review) without a reload.
            nav.push_str(&format!(
                "<a class=\"{class}\" data-nav=\"{href}\" href=\"{href}\">{label}{badge}</a>"
            ));
        }
    }
    let who = format!(
        "{} · {}",
        escape_html(&chrome.persona),
        escape_html(&ka_agent_core::layout::profile_name())
    );
    let sub = if subtitle.is_empty() {
        String::new()
    } else {
        format!("<div class=\"sub\">{}</div>", escape_html(subtitle))
    };
    Response::html(runtime_page(
        runtime,
        title,
        format!(
            "<div class=\"layout\"><aside><div class=\"brand\">Ka Agent<span class=\"who\">{who}</span></div>\
             <button class=\"ghost themebtn\" id=\"theme-toggle\" type=\"button\">theme: system</button>\
             <form method=post action=/logout><button class=\"ghost\" type=\"submit\">sign out</button></form>{nav}</aside>\
             <main><div class=\"pagehead\"><div><h1>{title}</h1>{sub}</div></div>{body}\
             <script src=\"/static/admin.js\" defer></script></main></div>"
        ),
    ))
}

/// A small result page for an action that produced a message (success or
/// refusal): the operator sees the agent's own words, plus a way back.
fn result_page(
    runtime: &Runtime,
    active: &str,
    title: &str,
    message: &str,
    ok: bool,
) -> crate::Response {
    let class = if ok { "flash ok" } else { "flash bad" };
    nav_page_sub(
        runtime,
        active,
        title,
        "",
        format!(
            "<div class=\"{class}\" style=\"white-space:pre-wrap\">{}</div><p><a href=\"{active}\">back to {title}</a></p>",
            escape_html(message)
        ),
    )
}

/// A JSON refusal with the status a client checks: never an `error` body
/// served as a success.
fn json_error(message: &str) -> crate::Response {
    crate::Response::base(
        400,
        "application/json",
        serde_json::json!({ "error": message }).to_string(),
    )
}

/// The problem as a red line, or nothing.
fn problem_flash(problem: Option<String>) -> String {
    problem
        .map(|p| format!("<p class='bad'>{}</p>", escape_html(&p)))
        .unwrap_or_default()
}

/// `GET /models`: the current model and its key, the mode/effort pickers,
/// the persona editor, and the provider catalog with one-click switching —
/// the TUI's `/model`, `/mode`, `/effort` and `ka-agent persona` in one
/// page.
pub fn models(ctx: &ops::OpCtx) -> crate::Response {
    let view = ops::model(ctx);
    let current = view.model.clone().unwrap_or_else(|| "unset".into());
    let key_line = match &view.key {
        ops::ModelKeyView::Present => "<span class=\"ok\">key present</span>".to_string(),
        ops::ModelKeyView::Missing { env } => format!(
            "<span class=\"bad\">✗ {env} missing — on your computer run <code>ka-agent key set {env}</code></span>",
            env = escape_html(env)
        ),
        ops::ModelKeyView::Keyless => "<span class=\"muted\">no key needed</span>".to_string(),
        ops::ModelKeyView::None => {
            "<span class=\"muted\">no model configured — run ka-agent setup</span>".to_string()
        }
        ops::ModelKeyView::Error { message } => {
            format!("<span class=\"bad\">{}</span>", escape_html(message))
        }
    };
    let mode = view.mode.as_str();
    let modes: String = view
        .modes
        .iter()
        .map(|m| {
            let name = &m.name;
            let class = if name == mode { "primary" } else { "" };
            format!(
                "<form method=post action=/models/mode style=display:inline>\
                 <input type=hidden name=mode value=\"{name}\">\
                 <button class=\"{class}\">{name}</button></form> \
                 <span class=\"muted small\">{}</span>",
                escape_html(&m.description)
            )
        })
        .collect::<Vec<_>>()
        .join("<br>");
    let effort = view
        .effort
        .clone()
        .unwrap_or_else(|| "model default".to_string());
    let efforts: String = view
        .efforts
        .iter()
        .map(|level| {
            let class = if *level == effort { "primary" } else { "" };
            format!(
                "<form method=post action=/models/effort style=display:inline>\
                 <input type=hidden name=level value=\"{level}\">\
                 <button class=\"{class} sm\">{level}</button></form>"
            )
        })
        .collect::<Vec<_>>()
        .join(" ");
    let persona = escape_html(&view.persona);
    let listing_current = view.current.as_deref();
    let mut provider_rows = String::new();
    for p in &view.providers {
        let is_current = p.current;
        let mut rows = String::new();
        // A big catalog is collapsed: the current provider opens, and each
        // list caps at 20 with a pointer to the selector form.
        for m in p.models.iter().take(20) {
            let current_mark = if listing_current == Some(m.as_str()) {
                " <span class=\"tag\">current</span>"
            } else {
                ""
            };
            rows.push_str(&format!(
                "<tr><td><code>{}</code>{current_mark}</td>\
                 <td><form method=post action=/models/set>\
                 <input type=hidden name=selector value=\"{}\"><button class=\"sm\">use</button></form></td></tr>",
                escape_html(m),
                escape_html(m)
            ));
        }
        let more = if p.models.len() > 20 {
            format!(
                "<p class=\"muted small\">{} more — set any selector with the form above.</p>",
                p.models.len() - 20
            )
        } else {
            String::new()
        };
        provider_rows.push_str(&format!(
            "<details class=\"card provider\"{}><summary><b>{}</b> <span class=\"muted small\">{}</span> {}</summary>\
             <div class=\"tablewrap\"><table>{rows}</table></div>{more}</details>",
            if is_current { " open" } else { "" },
            escape_html(&p.name),
            escape_html(&p.note),
            if is_current { "<span class=\"tag\">current provider</span>" } else { "" }
        ));
    }
    if provider_rows.is_empty() {
        provider_rows = "<div class=\"empty\">no model catalog yet — set one by selector below or run <code>ka-agent models refresh</code></div>".into();
    }
    // Every group's model policy, read from the store (the toggles for the
    // catalog itself live on the Groups page, one editor for one concept).
    let groups = &view.groups;
    let group_rows = if groups.is_empty() {
        "<div class=\"empty\">no groups — every user may use every model</div>".to_string()
    } else {
        let rows: String = groups
            .iter()
            .map(|g| {
                let allow = if g.models_allow.is_empty() {
                    "every model".to_string()
                } else {
                    g.models_allow.join(", ")
                };
                format!(
                    "<tr><td><code>{}</code></td><td>{}</td><td>{}</td></tr>",
                    escape_html(&g.name),
                    escape_html(&allow),
                    escape_html(g.models_default.as_deref().unwrap_or("profile default"))
                )
            })
            .collect();
        format!(
            "<div class=\"tablewrap\"><table><tr><th>group</th><th>allowed models</th><th>default</th></tr>{rows}</table></div>"
        )
    };
    let body = format!(
        "<div class=\"grid2\">\
         <div class=\"card\"><div class=\"cardhead\"><span class=\"k\">current model</span><span class=\"tag\">{current}</span></div>\
         <p>{key_line}</p>\
         <form method=post action=/models/set class=formrow>\
         <input name=selector placeholder=\"provider/model[@effort]\" style=\"flex:1\" required>\
         <button class=primary>set model</button></form>\
         <p class=\"muted small\">Applies to the session now and to `model` in the config.</p></div>\
         <div class=\"card\"><div class=\"cardhead\"><span class=\"k\">mode</span><span class=\"tag\">{mode}</span></div>{modes}\
         <p class=\"muted small\">A role's `/mode` is clamped to its own ceiling.</p></div>\
         <div class=\"card\"><div class=\"cardhead\"><span class=\"k\">reasoning effort</span><span class=\"tag\">{effort}</span></div>{efforts}</div>\
         </div>\
         <h2>Persona</h2>\
         <form method=post action=/persona>\
         <label class=field><span>Persona text compiled into IDENTITY.md — the first line must be <code># &lt;Name&gt;</code>, then tone and house rules</span>\
         <textarea name=text rows=7>{persona}</textarea></label>\
         <button class=primary>save persona</button></form>\
         <h2>Per-group model access</h2>{group_rows}\
         <p class=\"muted small\">A user's allowlist is the union of their groups' lists; a group with none grants every catalog model. Editing lives on the <a href=\"/groups\">Groups</a> page.</p>\
         <h2>Provider catalog</h2>{provider_rows}",
        current = escape_html(&current),
    );
    nav_page_sub(
        &ctx.runtime,
        "/models",
        "Models & behavior",
        "The session's model, mode, effort and persona — the TUI's /model, /mode, /effort and the persona editor.",
        body,
    )
}

pub async fn models_set(ctx: &ops::OpCtx, body: &str) -> crate::Response {
    let selector = form_field(body, "selector");
    match ops::model_set(ctx, &selector).await {
        Ok(id) => result_page(
            &ctx.runtime,
            "/models",
            "Models & behavior",
            &format!("model → {id}"),
            true,
        ),
        Err(e) => result_page(&ctx.runtime, "/models", "Models & behavior", &e, false),
    }
}

pub async fn models_mode(ctx: &ops::OpCtx, body: &str) -> crate::Response {
    let mode = form_field(body, "mode");
    match ops::model_mode(ctx, &mode).await {
        Ok(applied) => result_page(
            &ctx.runtime,
            "/models",
            "Models & behavior",
            &format!("mode → {applied}"),
            true,
        ),
        Err(e) => result_page(&ctx.runtime, "/models", "Models & behavior", &e, false),
    }
}

pub async fn models_effort(ctx: &ops::OpCtx, body: &str) -> crate::Response {
    let level = form_field(body, "level");
    match ops::model_effort(ctx, &level).await {
        Ok(reply) => result_page(&ctx.runtime, "/models", "Models & behavior", &reply, true),
        Err(e) => result_page(&ctx.runtime, "/models", "Models & behavior", &e, false),
    }
}

pub fn persona_set(ctx: &ops::OpCtx, body: &str) -> crate::Response {
    let text = form_field(body, "text");
    match ops::persona_set(ctx, &text) {
        Ok(()) => result_page(
            &ctx.runtime,
            "/models",
            "Models & behavior",
            "persona saved (IDENTITY.md recompiled for every role's engine home)",
            true,
        ),
        Err(e) => result_page(&ctx.runtime, "/models", "Models & behavior", &e, false),
    }
}

/// `GET /config`: every registered key (path, kind, apply timing, default,
/// current value) plus the editable web-safe form and the raw file.
pub fn config_page(runtime: &Runtime) -> crate::Response {
    let view = ops::config(runtime);
    let Some(path) = view.path.as_deref() else {
        return nav_page_sub(
            runtime,
            "/config",
            "Config",
            "",
            "<div class=\"empty\">no config file to edit</div>".into(),
        );
    };
    let mut rows = String::new();
    for spec in &view.keys {
        rows.push_str(&format!(
            "<tr><td><code>{}</code><div class=\"muted small\">{}</div></td>\
             <td>{}</td><td>{}</td><td class=\"muted small\">{}</td><td><code>{}</code></td></tr>",
            escape_html(&spec.path),
            escape_html(&spec.doc),
            escape_html(spec.kind.label()),
            escape_html(&spec.apply),
            escape_html(&spec.default),
            escape_html(&spec.current)
        ));
    }
    let raw = escape_html(&view.raw);
    let body = format!(
        "{problem}<p class=\"muted\">file <code>{}</code> · changes apply now, next turn or after a restart (see each row); the form below edits only keys the panel may touch.</p>\
         {}<h2>Every key</h2><div class=\"tablewrap\"><table><tr><th>key</th><th>type</th><th>applies</th><th>default</th><th>current</th></tr>{rows}</table></div>\
         <h2>config.toml</h2><details><summary class=\"muted\">show the raw file</summary><pre><code>{raw}</code></pre></details>",
        escape_html(path),
        settings_form(&view),
        problem = problem_flash(view.problem.clone()),
    );
    nav_page_sub(
        runtime,
        "/config",
        "Config",
        "The profile's configuration: schema, apply timing and the safe editor. The CLI equivalent is `ka-agent config get/set/schema/edit`.",
        body,
    )
}

/// `GET /queue`: messages waiting for the next turn, with remove/clear.
pub fn queue(ctx: &ops::OpCtx) -> crate::Response {
    let items = ops::queue(ctx).unwrap_or_default();
    if items.is_empty() {
        return nav_page_sub(
            &ctx.runtime,
            "/queue",
            "Queue",
            "Messages that arrived mid-turn wait here until the next turn.",
            "<div class=\"empty\">the queue is empty</div>".into(),
        );
    }
    let rows: String = items
        .iter()
        .map(|item| {
            format!(
                "<tr><td><code>{}</code></td><td>{}</td><td>{}</td>\
                 <td><form method=post action=/queue/remove>\
                 <input type=hidden name=id value=\"{}\"><button class=sm>remove</button></form></td></tr>",
                escape_html(ka_agent_core::ids::short_id(&item.id)),
                escape_html(&item.source),
                escape_html(&item.text),
                escape_html(&item.id)
            )
        })
        .collect();
    nav_page_sub(
        &ctx.runtime,
        "/queue",
        "Queue",
        "Messages that arrived mid-turn wait here until the next turn.",
        format!(
            "<div class=\"tablewrap\"><table><tr><th>id</th><th>source</th><th>text</th><th></th></tr>{rows}</table></div>\
             <form method=post action=/queue/clear><button class=danger>clear the queue</button></form>"
        ),
    )
}

pub fn queue_remove(ctx: &ops::OpCtx, body: &str) -> crate::Response {
    let id = form_field(body, "id");
    match ops::queue_remove(ctx, &id) {
        Ok(true) => Response::see_other("/queue"),
        Ok(false) => result_page(
            &ctx.runtime,
            "/queue",
            "Queue",
            "no queued message matches that id",
            false,
        ),
        Err(e) => result_page(&ctx.runtime, "/queue", "Queue", &e, false),
    }
}

pub fn queue_clear(ctx: &ops::OpCtx) -> crate::Response {
    match ops::queue_clear(ctx) {
        Ok(n) => result_page(
            &ctx.runtime,
            "/queue",
            "Queue",
            &format!("cleared {n} queued message(s)"),
            true,
        ),
        Err(e) => result_page(&ctx.runtime, "/queue", "Queue", &e, false),
    }
}

/// `GET /grants`: scoped tool grants (`ka-agent grant add|list|rm`).
pub fn grants(ctx: &ops::OpCtx) -> crate::Response {
    let scopes = ops::grants(ctx);
    let rows: String = scopes
        .iter()
        .map(|scope| {
            format!(
                "<tr><td><code>{}</code></td><td><form method=post action=/grants/rm>\
                 <input type=hidden name=scope value=\"{}\"><button class=\"sm danger\">remove</button></form></td></tr>",
                escape_html(scope),
                escape_html(scope)
            )
        })
        .collect();
    let body = format!(
        "<div class=\"card\"><div class=\"cardhead\"><span class=\"k\">scope grants</span><span class=\"tag\">{} scope(s)</span></div>\
         <p class=\"muted small\">Scoped tools (http_get, GitHub) need a matching grant. Wildcards: <code>http:get:*</code>.</p>\
         <form method=post action=/grants/add class=formrow>\
         <input name=scope placeholder=\"http:get:api.github.com\" style=\"flex:1\" required>\
         <button class=primary>add grant</button></form></div>\
         {}",
        scopes.len(),
        if rows.is_empty() {
            "<div class=\"empty\">no grants</div>".to_string()
        } else {
            format!(
                "<div class=\"tablewrap\"><table><tr><th>scope</th><th></th></tr>{rows}</table></div>"
            )
        }
    );
    nav_page_sub(
        &ctx.runtime,
        "/grants",
        "Grants",
        "Authority for scoped tools, stored in the state store — the CLI's `ka-agent grant`.",
        body,
    )
}

pub fn grants_add(ctx: &ops::OpCtx, body: &str) -> crate::Response {
    match ops::grant_add(ctx, &form_field(body, "scope")) {
        Ok(()) => Response::see_other("/grants"),
        Err(e) => result_page(&ctx.runtime, "/grants", "Grants", &e, false),
    }
}

pub fn grants_rm(ctx: &ops::OpCtx, body: &str) -> crate::Response {
    match ops::grant_rm(ctx, &form_field(body, "scope")) {
        Ok(()) => Response::see_other("/grants"),
        Err(e) => result_page(&ctx.runtime, "/grants", "Grants", &e, false),
    }
}

/// `GET /keys`: which provider keys and channel secrets exist — names
/// only, never values (`ka-agent key list`, `secret list`).
pub fn keys(ctx: &ops::OpCtx) -> crate::Response {
    let view = ops::keys(ctx);
    let provider_rows: String = if view.providers.is_empty() {
        "<tr><td colspan=2 class=\"muted\">no provider keys in the engine .env</td></tr>".into()
    } else {
        view.providers
            .iter()
            .map(|k| {
                format!(
                    "<tr><td><code>{}</code></td><td class=\"ok\">set</td></tr>",
                    escape_html(k)
                )
            })
            .collect()
    };
    let secret_rows: String = if view.secrets.is_empty() {
        "<tr><td colspan=2 class=\"muted\">no channel/connector secrets</td></tr>".into()
    } else {
        view.secrets
            .iter()
            .map(|n| {
                format!(
                    "<tr><td><code>{}</code></td><td class=\"ok\">set</td>\
                     <td><form method=post action=/keys/secret/rm style=display:inline>\
                     <input type=hidden name=name value=\"{}\">\
                     <button class=\"sm danger\">remove</button></form></td></tr>",
                    escape_html(n),
                    escape_html(n)
                )
            })
            .collect()
    };
    let model_line = match (&view.model, &view.model_key) {
        (Some(id), ops::ModelKeyView::Missing { env }) => format!(
            "<div class=\"flash bad\">{} needs <code>{}</code> — on your computer run <code>ka-agent key set {}</code></div>",
            escape_html(id),
            escape_html(env),
            escape_html(env)
        ),
        (Some(id), _) => format!("<div class=\"flash ok\">{} is ready</div>", escape_html(id)),
        _ => "<div class=\"flash\">no model configured</div>".into(),
    };
    let body = format!(
        "{model_line}\
         <div class=\"grid2\">\
         <div class=\"card\"><div class=\"cardhead\"><span class=\"k\">provider keys</span><span class=\"tag\">engine .env</span></div>\
         <div class=\"tablewrap\"><table><tr><th>name</th><th>state</th></tr>{provider_rows}</table></div>\
         <p class=\"muted small\">set: <code>ka-agent key set NAME</code>. Values are never shown here.</p></div>\
         <div class=\"card\"><div class=\"cardhead\"><span class=\"k\">secrets</span><span class=\"tag\">0600 files</span></div>\
         <div class=\"tablewrap\"><table><tr><th>name</th><th>state</th><th></th></tr>{secret_rows}</table></div>\
         <p class=\"muted small\">set: <code>ka-agent secret set NAME</code>. Values are never shown here.</p></div>\
         </div>"
    );
    nav_page_sub(
        &ctx.runtime,
        "/keys",
        "Keys & secrets",
        "Which credentials exist (names only) and whether the current model has its key — `ka-agent key` / `ka-agent secret` parity.",
        body,
    )
}

/// `POST /keys/provider`: write one provider key into the engine `.env`
/// (0600). The value is never rendered or audited.
pub fn keys_provider(ctx: &ops::OpCtx, body: &str) -> crate::Response {
    let name = form_field(body, "name");
    let value = form_field(body, "value");
    match ops::keys_provider(ctx, &name, &value) {
        Ok(reply) => result_page(&ctx.runtime, "/keys", "Keys & secrets", &reply, true),
        Err(e) => result_page(&ctx.runtime, "/keys", "Keys & secrets", &e, false),
    }
}

/// `POST /keys/secret`: write one secret file (0600). Same "never echo"
/// rule as the CLI.
pub fn keys_secret(ctx: &ops::OpCtx, body: &str) -> crate::Response {
    let name = form_field(body, "name");
    let value = form_field(body, "value");
    match ops::keys_secret(ctx, &name, &value) {
        Ok(reply) => result_page(&ctx.runtime, "/keys", "Keys & secrets", &reply, true),
        Err(e) => result_page(&ctx.runtime, "/keys", "Keys & secrets", &e, false),
    }
}

/// `POST /mcp/add`: append one MCP server to `[[mcp]]` and hot-reload.
pub async fn mcp_add(ctx: &ops::OpCtx, body: &str) -> crate::Response {
    let name = form_field(body, "name");
    let kind = form_field(body, "kind");
    let command = form_field(body, "command");
    let url = form_field(body, "url");
    let env = form_field(body, "env");
    match ops::mcp_add(ctx, &name, &kind, &command, &url, &env).await {
        Ok(reply) => result_page(&ctx.runtime, "/extensions", "Extensions", &reply, true),
        Err(e) => result_page(&ctx.runtime, "/extensions", "Extensions", &e, false),
    }
}

/// `POST /mcp/rm`: remove one MCP server by name.
pub async fn mcp_rm(ctx: &ops::OpCtx, body: &str) -> crate::Response {
    let name = form_field(body, "name");
    match ops::mcp_rm(ctx, &name).await {
        Ok(reply) => result_page(&ctx.runtime, "/extensions", "Extensions", &reply, true),
        Err(e) => result_page(&ctx.runtime, "/extensions", "Extensions", &e, false),
    }
}

/// `GET /extensions`: MCP servers, plugins, hooks and the live tool
/// inventory — read-only where the CLI mutates (install/enable is the
/// operator's terminal), visible so the panel covers the surface.
pub fn extensions(ctx: &ops::OpCtx) -> crate::Response {
    let view = ops::extensions(ctx);
    let mcp_rows: String = if view.mcp.is_empty() {
        "<tr><td colspan=4 class=\"muted\">none — add one below or with <code>ka-agent mcp add</code></td></tr>".into()
    } else {
        view.mcp
            .iter()
            .map(|m| {
                let transport = match (m.transport.as_deref(), m.target.as_deref()) {
                    (Some(kind), Some(target)) => {
                        format!("{kind} · <code>{}</code>", escape_html(target))
                    }
                    (Some(kind), None) => escape_html(kind),
                    _ => String::new(),
                };
                format!(
                    "<tr><td><code>{}</code></td><td>{transport}</td><td>{}</td><td>\
                     <form method=post action=/mcp/rm style=display:inline>\
                     <input type=hidden name=name value=\"{}\">\
                     <button class=\"sm danger\">remove</button></form></td></tr>",
                    escape_html(&m.name),
                    escape_html(&m.args),
                    escape_html(&m.name)
                )
            })
            .collect()
    };
    let plugins: String = if !view.plugins_loaded {
        "<tr><td colspan=3 class=\"muted\">no plugin lockfile</td></tr>".into()
    } else if view.plugins.is_empty() {
        "<tr><td colspan=3 class=\"muted\">none — <code>ka-agent plugin install</code></td></tr>"
            .into()
    } else {
        view.plugins
            .iter()
            .map(|p| {
                format!(
                    "<tr><td><code>{}</code></td><td>{}</td><td>{}</td></tr>",
                    escape_html(&p.id),
                    escape_html(&p.version),
                    if p.enabled {
                        "<span class=\"ok\">enabled</span>"
                    } else {
                        "disabled"
                    }
                )
            })
            .collect()
    };
    let hooks: String = if view.hooks.is_empty() {
        "<tr><td colspan=3 class=\"muted\">none — <code>[[hooks]]</code></td></tr>".into()
    } else {
        view.hooks
            .iter()
            .map(|h| {
                format!(
                    "<tr><td><code>{}</code></td><td>{}</td><td><code>{}</code></td></tr>",
                    escape_html(&h.on),
                    escape_html(h.tool.as_deref().unwrap_or("—")),
                    escape_html(&h.command)
                )
            })
            .collect()
    };
    let tools_html = if view.tools.is_empty() {
        "<div class=\"empty\">no live inventory — the worker starts with the next message</div>"
            .to_string()
    } else {
        format!(
            "<div class=\"actions\">{}</div>",
            view.tools
                .iter()
                .map(|t| format!("<span class=\"tag\"><code>{}</code></span>", escape_html(t)))
                .collect::<Vec<_>>()
                .join(" ")
        )
    };
    let body = format!(
        "<div>\
         <div class=\"card\"><div class=\"cardhead\"><span class=\"k\">MCP servers</span><span class=\"tag\">{}</span></div>\
         <div class=\"tablewrap\"><table><tr><th>name</th><th>transport</th><th>args</th></tr>{mcp_rows}</table></div>\
         <p class=\"muted small\">Tools appear as <code>&lt;server&gt;__&lt;tool&gt;</code>. Secrets resolve at worker start.</p></div>\
         <div class=\"card\"><div class=\"cardhead\"><span class=\"k\">plugins</span></div>\
         <div class=\"tablewrap\"><table><tr><th>id</th><th>version</th><th>state</th></tr>{plugins}</table></div>\
         <p class=\"muted small\">Install/enable from the terminal: <code>ka-agent plugin</code>.</p></div>\
         <div class=\"card\"><div class=\"cardhead\"><span class=\"k\">hooks</span><span class=\"tag\">{}</span></div>\
         <div class=\"tablewrap\"><table><tr><th>event</th><th>tool</th><th>command</th></tr>{hooks}</table></div></div>\
         </div>\
         <h2>Live tools</h2>{tools_html}",
        view.mcp.len(),
        view.hooks.len()
    );
    nav_page_sub(
        &ctx.runtime,
        "/extensions",
        "Extensions",
        "What the engine can reach beyond its hands: MCP servers, plugins, hooks and the live tool inventory.",
        body,
    )
}

/// `GET /logs`: the daemon log's tail (the same file `ka-agent logs` reads).
pub fn logs(ctx: &ops::OpCtx) -> crate::Response {
    let view = ops::logs(ctx);
    let body = format!(
        "<p class=\"muted\">{} · last {} of {} line(s)</p>\
         {}",
        escape_html(&view.path),
        view.shown_lines,
        view.total_lines,
        if view.tail.is_empty() {
            "<div class=\"empty\">the log is empty (ka-agent logs -f follows the journal)</div>"
                .to_string()
        } else {
            format!("<pre>{}</pre>", escape_html(&view.tail))
        }
    );
    nav_page_sub(
        &ctx.runtime,
        "/logs",
        "Logs",
        "The daemon log tail — the same file `ka-agent logs` reads.",
        body,
    )
}

/// `POST /doctor/fix`: the binary's safe repairs (0700 roots, 0600 secret
/// files), with the child's own output.
pub async fn doctor_fix(runtime: &Runtime) -> crate::Response {
    match ops::doctor_fix(runtime).await {
        Ok(out) => result_page(
            runtime,
            "/doctor",
            "Doctor",
            if out.text.is_empty() {
                "doctor --fix finished"
            } else {
                &out.text
            },
            out.ok,
        ),
        Err(e) => result_page(runtime, "/doctor", "Doctor", &e, false),
    }
}

/// `POST /keys/secret/rm`: delete one secret file (the CLI's `secret rm`).
pub fn keys_secret_rm(ctx: &ops::OpCtx, body: &str) -> crate::Response {
    let name = form_field(body, "name");
    match ops::keys_secret_rm(ctx, &name) {
        Ok(reply) => result_page(&ctx.runtime, "/keys", "Keys & secrets", &reply, true),
        Err(e) => result_page(&ctx.runtime, "/keys", "Keys & secrets", &e, false),
    }
}

/// `POST /backup`: run the binary's own `backup` (no user path input) and
/// show its output. Restore is destructive and stays in the CLI.
pub async fn backup_now(runtime: &Runtime) -> crate::Response {
    match ops::backup(runtime).await {
        Ok(out) => result_page(
            runtime,
            "/status",
            "Status",
            if out.text.is_empty() {
                "backup done"
            } else {
                &out.text
            },
            out.ok,
        ),
        Err(e) => result_page(runtime, "/status", "Status", &e, false),
    }
}

/// The full doctor's rows (fixed args: the admin page supplies no input).
fn full_doctor_rows(checks: &[ops::DoctorFullCheckView]) -> String {
    let rows: String = checks
        .iter()
        .map(|c| {
            let (mark, class) = match c.level.as_str() {
                "ok" => ("✓", "ok"),
                "warn" => ("!", "warn"),
                "fail" => ("✗", "bad"),
                _ => ("·", "muted"),
            };
            format!(
                "<tr><td class=\"{class}\">{mark}</td><td>{}</td></tr>",
                escape_html(&c.text)
            )
        })
        .collect();
    format!(
        "<div class=\"card\"><div class=\"cardhead\"><span class=\"k\">full doctor</span><span class=\"tag\">ka-agent doctor --json</span></div>\
         <div class=\"tablewrap\"><table><tr><th></th><th>check</th></tr>{rows}</table></div></div>"
    )
}

/// `GET /doctor`: the in-process half of `ka-agent doctor` — config,
/// model key, store, data-root permissions, web publication and channel
/// tokens, each with the remedy.
pub async fn doctor(runtime: &Runtime) -> crate::Response {
    let view = ops::doctor(runtime).await;
    let html: String = view
        .checks
        .iter()
        .map(|c| {
            let mark = if c.ok {
                "<span class=\"ok\">✓</span>"
            } else {
                "<span class=\"bad\">✗</span>"
            };
            format!(
                "<tr><td>{mark}</td><td>{}</td><td>{}</td></tr>",
                escape_html(&c.check),
                escape_html(&c.detail)
            )
        })
        .collect();
    let full = view
        .full
        .as_deref()
        .map(full_doctor_rows)
        .unwrap_or_else(|| {
            "<div class=\"empty\">the full doctor could not run here</div>".to_string()
        });
    nav_page_sub(
        runtime,
        "/doctor",
        "Doctor",
        "The in-process health checks: config, model key, store, data-root permissions, web publication and channel tokens.",
        format!(
            "<div class=\"tablewrap\"><table><tr><th></th><th>check</th><th>detail</th></tr>{html}</table></div>\
             <form method=post action=/doctor/fix style=\"margin:.6rem 0\">\
             <button>apply safe fixes (0700 roots, 0600 secrets)</button></form>\
             <h2>Full doctor</h2>{full}"
        ),
    )
}

/// `GET /status`: the operator report plus the settings with the CLI that
/// changes each.
pub fn status(ctx: &ops::OpCtx) -> crate::Response {
    let view = match ops::status_view(ctx) {
        Ok(v) => v,
        Err(e) => {
            return nav_page(
                &ctx.runtime,
                "/status",
                "Error",
                format!("<p>{}</p>", escape_html(&e)),
            );
        }
    };
    let report = &view.report;
    let channels = view
        .channels
        .iter()
        .map(|n| {
            format!("<li>{n} — <code>ka-agent config set {n}.enabled false</code> to turn off</li>")
        })
        .collect::<Vec<_>>()
        .join("");
    let card = |k: &str, v: String| {
        format!("<div class='card'><div class='k'>{k}</div><div class='v'>{v}</div></div>")
    };
    let usd = match report.limit_usd {
        Some(cap) => format!("${:.4} / ${cap:.2}", report.spent_usd),
        None => format!("${:.4}", report.spent_usd),
    };
    let settings = settings_form(&ops::config(&ctx.runtime));
    let usd_bar = report.limit_usd.map(|cap| {
        let pct = (report.spent_usd / cap * 100.0).clamp(0.0, 100.0);
        format!(
            "<div class=\"bar\"><i style=\"width:{pct:.1}%\"></i></div>\
             <div class=\"muted small\">${:.4} of ${cap:.2} today</div>",
            report.spent_usd
        )
    });
    let token_bar = report.limit_tokens.map(|cap| {
        let pct = (report.spent_tokens as f64 / cap as f64 * 100.0).clamp(0.0, 100.0);
        format!(
            "<div class=\"bar\"><i style=\"width:{pct:.1}%\"></i></div>\
             <div class=\"muted small\">{} of {cap} tokens today</div>",
            report.spent_tokens
        )
    });
    let stderr = &view.worker_stderr;
    let stderr_html = if stderr.is_empty() {
        String::new()
    } else {
        format!(
            "<h2>Worker stderr</h2><details><summary class=\"muted\">last {} line(s)</summary><pre>{}</pre></details>",
            stderr.len(),
            escape_html(&stderr.join("\n"))
        )
    };
    let state = card(
        "state",
        format!(
            "● {}{}",
            escape_html(&report.status.to_lowercase()),
            if report.private { " · private" } else { "" }
        ),
    );
    let model = card(
        "model",
        escape_html(view.model.as_deref().unwrap_or("(none)")),
    );
    let mode = card(
        "mode / effort",
        format!(
            "{} / {}",
            escape_html(&report.mode),
            escape_html(view.effort.as_deref().unwrap_or("default"))
        ),
    );
    let today = card("today", escape_html(&usd));
    let queue = card(
        "queue / approvals",
        format!("{} / {}", report.queue, report.pending_approvals),
    );
    let memory = card(
        "memory",
        report
            .memory
            .as_ref()
            .map(|m| escape_html(&m.line()))
            .unwrap_or_else(|| "—".into()),
    );
    let worker = card(
        "worker",
        if report.worker_running {
            "running".into()
        } else {
            "stopped (starts with your next message)".into()
        },
    );
    let role = card(
        "role / tools",
        format!("{} · {} tools", escape_html(&view.role), view.tools),
    );
    let budget = format!(
        "{}{}",
        usd_bar
            .map(|b| format!(
                "<div class=\"card\"><div class=\"cardhead\"><span class=\"k\">budget (USD)</span></div>{b}</div>"
            ))
            .unwrap_or_default(),
        token_bar
            .map(|b| format!(
                "<div class=\"card\"><div class=\"cardhead\"><span class=\"k\">budget (tokens)</span></div>{b}</div>"
            ))
            .unwrap_or_default()
    );
    let body = format!(
        "<div class='statgrid'>\
         {state}{model}{mode}{today}{queue}{memory}{worker}{role}\
         </div>\
         {budget}\
         <div class=\"card\"><div class=\"cardhead\"><span class=\"k\">backup</span><span class=\"tag\">state.db + memory + notes + config</span></div>\
         <form method=post action=/backup><button class=\"primary\">backup now</button></form>\
         <p class=\"muted small\">Writes <code>&lt;data&gt;/backups/&lt;timestamp&gt;</code> and prunes to the newest 7 — the same snapshot <code>ka-agent backup</code> takes. Restore stays in the CLI.</p></div>\
         <h2>settings</h2>\
         {settings}\
         <h2>channels</h2><ul>{channels}</ul>{stderr_html}"
    );
    nav_page_sub(
        &ctx.runtime,
        "/status",
        "Status",
        "Session, model, spend, queue, worker and channels at a glance.",
        body,
    )
}

/// The settings form: every registered key marked `web`, its control chosen
/// by kind, the current value from the operation's view, and the key's apply
/// timing beside it (one registry, one form).
fn settings_form(view: &ops::ConfigView) -> String {
    if view.path.is_none() {
        return "<p class='muted'>no config file to edit</p>".into();
    }
    let mut rows = String::new();
    for spec in view.keys.iter().filter(|k| k.web) {
        let current = spec.current.as_str();
        let field = spec.path.replace('.', "_");
        let control = match &spec.kind {
            ops::ConfigKind::Bool => format!(
                "<select name='{field}'><option value=''>—</option>{}</select>",
                ["true", "false"]
                    .iter()
                    .map(|v| format!(
                        "<option value='{v}'{}>{v}</option>",
                        if current == *v { " selected" } else { "" }
                    ))
                    .collect::<String>()
            ),
            ops::ConfigKind::Enum { options } => format!(
                "<select name='{field}'><option value=''>—</option>{}</select>",
                options
                    .iter()
                    .map(|v| format!(
                        "<option value='{v}'{}>{v}</option>",
                        if current == v { " selected" } else { "" }
                    ))
                    .collect::<String>()
            ),
            ops::ConfigKind::Int { min, max } => format!(
                "<input name='{field}' type='number' min='{min}' max='{max}' value='{}' placeholder='{}'>",
                escape_html(current),
                escape_html(&spec.default)
            ),
            ops::ConfigKind::Float { min } => format!(
                "<input name='{field}' type='number' step='any' min='{min}' value='{}' placeholder='{}'>",
                escape_html(current),
                escape_html(&spec.default)
            ),
            ops::ConfigKind::List | ops::ConfigKind::Str | ops::ConfigKind::Table => format!(
                "<input name='{field}' value='{}' placeholder='{}'>",
                escape_html(current),
                escape_html(&spec.default)
            ),
        };
        // Each control remembers the value it was rendered with: the
        // page's script leaves an untouched one out of the save.
        let control = match control.split_once(' ') {
            Some((tag, rest)) => {
                format!("{tag} data-initial='{}' {rest}", escape_html(current))
            }
            None => control,
        };
        rows.push_str(&format!(
            "<tr><td><code>{}</code><div class='muted small'>{}</div></td>\
             <td>{control}</td><td class='muted small nowrap'>{}</td></tr>",
            escape_html(&spec.path),
            escape_html(&spec.doc),
            escape_html(&spec.apply)
        ));
    }
    // A file that no longer parses is said here, and the form cannot
    // save anything until it reads again.
    let problem = problem_flash(view.problem.clone());
    let save = if problem.is_empty() {
        "<button class='primary'>save</button>"
    } else {
        "<button class='primary' disabled title='fix the config file first'>save</button>"
    };
    format!(
        "{problem}<div class=\"card\"><div class=\"cardhead\"><span class=\"k\">editable here</span><span class=\"tag\">web-safe keys</span></div>\
         <form method='post' action='/settings'><input type=hidden name=config_stamp value='{}'>\
         <div class=\"tablewrap\"><table>{rows}</table></div>\
         <p>{save} \
         <span class='muted small'>only the keys you change are written; each key shows when it applies</span></p></form></div>",
        escape_html(&view.stamp)
    )
}

/// `GET /profiles`: profiles on disk, the configured roles, and the linked
/// identities with their role (ADR-0002).
pub fn profiles(ctx: &ops::OpCtx) -> crate::Response {
    let view = ops::profiles(ctx);
    let mut profile_rows = String::new();
    for name in &view.profiles {
        let mark = if *name == view.active {
            " <span class=\"tag\">active</span>"
        } else {
            ""
        };
        let mut actions = format!(
            "<form method=post action=/profiles/use style=display:inline>\
             <input type=hidden name=name value=\"{}\"><button class=sm>use</button></form>",
            escape_html(name)
        );
        if *name != view.active {
            actions.push_str(&format!(
                "<form method=post action=/profiles/remove style=display:inline>\
                 <input type=hidden name=name value=\"{}\">\
                 <input name=confirm placeholder=\"type name\" size=8>\
                 <button class=\"sm danger\">remove</button></form>",
                escape_html(name)
            ));
        }
        profile_rows.push_str(&format!(
            "<tr><td><code>{}</code>{mark}</td><td class=\"actions\">{actions}</td></tr>",
            escape_html(name)
        ));
    }
    if profile_rows.is_empty() {
        profile_rows.push_str("<tr><td class='muted' colspan='2'>no profiles on disk</td></tr>");
    }
    let roles: String = view
        .roles
        .iter()
        .map(|r| {
            format!(
                "<tr><td><a href=\"/roles/edit/{}\"><code>{}</code></a></td><td>{}</td><td>{}</td><td class=\"nowrap\">{}</td></tr>",
                escape_html(&r.name),
                escape_html(&r.name),
                escape_html(&r.mode),
                if r.allow.is_empty() {
                    "—".to_string()
                } else {
                    escape_html(&r.allow.join(", "))
                },
                r.budget_daily_usd
                    .map(|u| format!("${u:.2}"))
                    .unwrap_or_else(|| "profile".into())
            )
        })
        .collect();
    let mut role_options = String::new();
    for name in std::iter::once(ka_agent_core::ADMIN_ROLE.to_string())
        .chain(view.roles.iter().map(|r| r.name.clone()))
    {
        role_options.push_str(&format!("<option value='{name}'>{name}</option>"));
    }
    let mut identity_rows = String::new();
    for id in &view.identities {
        // A `web:` identity is an account's panel login: it follows the
        // account's role, and re-rolling or unlinking it here would cut
        // that account off from its own login.
        if id.channel == "web" {
            identity_rows.push_str(&format!(
                "<tr><td><code>{}:{}</code></td><td class='muted'>panel login of {} — follows the account (set its role on the Users page)</td></tr>",
                escape_html(&id.channel),
                escape_html(&id.address),
                escape_html(id.username.as_deref().unwrap_or(&id.address))
            ));
            continue;
        }
        let options: String = std::iter::once(ka_agent_core::ADMIN_ROLE.to_string())
            .chain(view.roles.iter().map(|r| r.name.clone()))
            .map(|name| {
                format!(
                    "<option value='{name}'{}>{name}</option>",
                    if id.role == name { " selected" } else { "" }
                )
            })
            .collect();
        identity_rows.push_str(&format!(
            "<tr><td><code>{}:{}</code></td><td><form method='post' action='/identities/role'>\
             <input type='hidden' name='channel' value='{}'>\
             <input type='hidden' name='address' value='{}'>\
             <select name='role'>{options}</select> <button class=sm>set</button></form>\
             <form method=post action=/identities/unlink style=display:inline>\
             <input type=hidden name=channel value='{}'>\
             <input type=hidden name=address value='{}'>\
             <button class=\"sm danger\">unlink</button></form></td></tr>",
            escape_html(&id.channel),
            escape_html(&id.address),
            escape_html(&id.channel),
            escape_html(&id.address),
            escape_html(&id.channel),
            escape_html(&id.address)
        ));
    }
    if identity_rows.is_empty() {
        identity_rows.push_str("<tr><td class='muted' colspan='2'>no identities linked</td></tr>");
    }
    let body = format!(
        "<div>\
         <div class=\"card\"><div class=\"cardhead\"><span class=\"k\">profiles</span><span class=\"tag\">{count}</span></div>\
         <div class=\"tablewrap\"><table><tr><th>name</th><th>actions</th></tr>{profile_rows}</table></div>\
         <form method=post action=/profiles/create>\
         <label class=field><span>new profile</span><input name=name placeholder=\"work\" required pattern=\"[a-z0-9-]{{1,32}}\"></label>\
         <label class=field><span>copy the config from</span><input name=from placeholder=\"default\"></label>\
         <button class=primary>create profile</button></form>\
         <p class=\"muted small\">A one-time config copy (minus channels) that keeps roles and <code>[tools]</code> and claims a free web port.</p></div>\
         <div class=\"card\"><div class=\"cardhead\"><span class=\"k\">roles (config)</span><span class=\"tag\">{role_count}</span></div>\
         <div class=\"tablewrap\"><table><tr><th>name</th><th>mode</th><th>allow</th><th>budget/day</th></tr>{roles}</table></div>\
         <p class=\"muted small\">Roles are defined in <code>ka-agent.toml</code> (<code>[[role]]</code>); the editor writes that file and the daemon hot-reloads it.</p>\
         <p><a class=\"btn\" href=/roles/new>new role</a></p>\
         <form method=post action=/tools/disable>\
         <label class=field><span>[tools] disable — profile-wide engine baseline (also admin's)</span>\
         <input name=specs value=\"{tools}\" placeholder=\"tool:bash, mcp:github\"></label>\
         <button>save tools baseline</button></form></div>\
         </div>\
         <div class=\"card\"><div class=\"cardhead\"><span class=\"k\">linked identities</span><span class=\"tag\">{identity_count}</span></div>\
         <div class=\"tablewrap\"><table><tr><th>identity</th><th>role</th></tr>{identity_rows}</table></div>\
         <p class=\"muted small\">Link from the terminal with <code>ka-agent identity link &lt;channel&gt; &lt;address&gt; --role &lt;role&gt;</code>, or here:</p>\
         <form method=post action=/identities/link class=formrow>\
         <input name=channel placeholder=telegram size=9 required pattern=\"[a-z0-9-]+\">\
         <input name=address placeholder=\"12345 / @user:domain\" style=\"flex:1\" required>\
         <select name=role>{role_options}</select> <button class=primary>link identity</button></form></div>\
         <div class=\"card\"><div class=\"cardhead\"><span class=\"k\">new web user</span></div>\
         <p class=\"muted small\">Web accounts are made by invite: <a href=\"/users\">Users → mint an invite</a>. The person redeems it at <code>/invite</code> and signs in at <code>/login</code>.</p></div>",
        count = view.profiles.len(),
        role_count = view.roles.len(),
        identity_count = view.identities.len(),
        tools = escape_html(&view.tools_disable.join(", "))
    );
    nav_page_sub(
        &ctx.runtime,
        "/profiles",
        "Profiles & roles",
        "Profiles on disk, the configured roles, and who is linked as which role.",
        body,
    )
}

/// A comma-separated form field into a list (empty entries dropped).
fn csv_list(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// `GET /roles/new` and `GET /roles/edit/<name>`: the role editor. Roles
/// are config (`[[role]]`), so the form writes the same file the CLI edits
/// and the daemon's hot reload applies it.
pub fn role_edit(ctx: &ops::OpCtx, name: Option<&str>) -> crate::Response {
    let view = match ops::role_edit(ctx, name) {
        Ok(v) => v,
        Err(e) => return result_page(&ctx.runtime, "/profiles", "Profiles & roles", &e, false),
    };
    let mode_options: String = view
        .modes
        .iter()
        .map(|m| {
            format!(
                "<option value=\"{}\"{}>{} — {}</option>",
                escape_html(&m.name),
                if view.mode == m.name { " selected" } else { "" },
                escape_html(&m.name),
                escape_html(&m.description)
            )
        })
        .collect();
    let name_field = if view.editing {
        format!(
            "<input name=name value=\"{}\" readonly><input type=hidden name=original value=\"{}\">",
            escape_html(&view.name),
            escape_html(&view.name)
        )
    } else {
        "<input name=name placeholder=\"guest\" required pattern=\"[a-z0-9-]{1,32}\"><input type=hidden name=original value=\"\">".to_string()
    };
    let delete = if view.editing {
        format!(
            "<form method=post action=/roles/delete style=\"margin-top:.6rem\">\
             <input type=hidden name=name value=\"{}\">\
             <label class=field><span>force (a role still bound to identities is refused without it)</span>\
             <input name=force value=\"\" placeholder=\"1\"></label>\
             <button class=\"danger\">delete role</button></form>",
            escape_html(&view.name)
        )
    } else {
        String::new()
    };
    let body = format!(
        "<div class=\"card\" style=\"max-width:42rem\">\
         <form method=post action=/roles/save>\
         <label class=field><span>name</span>{name_field}</label>\
         <label class=field><span>mode (ceiling and default)</span><select name=mode>{mode_options}</select></label>\
         <label class=field><span>allow — exact hand names, comma-separated (or use disable)</span>\
         <input name=allow value=\"{}\" placeholder=\"read, grep, kagent__notes_search\"></label>\
         <label class=field><span>disable — engine feature specs (subtractive; not with allow)</span>\
         <input name=disable value=\"{}\" placeholder=\"tool:bash, mcp:github\"></label>\
         <label class=field><span>workspace (empty = <code>&lt;data&gt;/roles/&lt;name&gt;/workspace</code>)</span>\
         <input name=workspace value=\"{}\" placeholder=\"~/projects/shared\"></label>\
         <label class=field><span>budget per day (USD, empty = the profile budget)</span>\
         <input name=budget type=number step=any min=0 value=\"{}\"></label>\
         <label class=field><span>commands (empty = all the role may reach; help/status always)</span>\
         <input name=commands value=\"{}\" placeholder=\"status, help, mode, skills, history, memory, cron\"></label>\
         <p><button class=primary>save role</button> <a href=\"/profiles\">cancel</a></p></form>\
         {delete}</div>",
        escape_html(&view.allow.join(", ")),
        escape_html(&view.disable.join(", ")),
        escape_html(&view.workspace.clone().unwrap_or_default()),
        view.budget_daily_usd
            .map(|u| u.to_string())
            .unwrap_or_default(),
        escape_html(&view.commands.join(", ")),
    );
    nav_page_sub(
        &ctx.runtime,
        "/profiles",
        if view.editing {
            "Edit role"
        } else {
            "New role"
        },
        "A role is config policy: session, memory, tools, grants, budget and commands. Identities bind to it.",
        body,
    )
}

/// `POST /roles/save`: validate and write `[[role]]` through the core
/// config editor (the whole file is re-validated before it is written).
pub async fn role_save(ctx: &ops::OpCtx, body: &str) -> crate::Response {
    let budget_raw = form_field(body, "budget").trim().to_string();
    let budget = if budget_raw.is_empty() {
        None
    } else {
        match budget_raw.parse::<f64>() {
            Ok(v) => Some(v),
            Err(_) => {
                return result_page(
                    &ctx.runtime,
                    "/profiles",
                    "Profiles & roles",
                    "budget is not a number",
                    false,
                );
            }
        }
    };
    let draft = ops::RoleDraft {
        original: form_field(body, "original"),
        name: form_field(body, "name"),
        mode: form_field(body, "mode"),
        allow: csv_list(&form_field(body, "allow")),
        disable: csv_list(&form_field(body, "disable")),
        workspace: Some(form_field(body, "workspace")),
        budget_daily_usd: budget,
        commands: csv_list(&form_field(body, "commands")),
    };
    match ops::role_save(ctx, draft).await {
        Ok(reply) => result_page(&ctx.runtime, "/profiles", "Profiles & roles", &reply, true),
        Err(e) => result_page(&ctx.runtime, "/profiles", "Profiles & roles", &e, false),
    }
}

/// `POST /roles/delete`: refuse while identities or crons still reference
/// the role unless `force=1`.
pub async fn role_delete(ctx: &ops::OpCtx, body: &str) -> crate::Response {
    let name = form_field(body, "name");
    let force = form_field(body, "force") == "1";
    match ops::role_delete(ctx, &name, force).await {
        Ok(reply) => result_page(&ctx.runtime, "/profiles", "Profiles & roles", &reply, true),
        Err(e) => result_page(&ctx.runtime, "/profiles", "Profiles & roles", &e, false),
    }
}

/// `POST /tools/disable`: the profile-wide engine baseline (also admin's).
pub async fn tools_disable(ctx: &ops::OpCtx, body: &str) -> crate::Response {
    let specs = form_field(body, "specs");
    match ops::tools_disable(ctx, &specs).await {
        Ok(reply) => result_page(&ctx.runtime, "/profiles", "Profiles & roles", &reply, true),
        Err(e) => result_page(&ctx.runtime, "/profiles", "Profiles & roles", &e, false),
    }
}

/// `POST /identities/link`: bind a channel identity to a role (the CLI
/// `ka-agent identity link … --role …`).
pub fn identity_link(ctx: &ops::OpCtx, body: &str) -> crate::Response {
    let channel = form_field(body, "channel");
    let address = form_field(body, "address");
    let role = form_field(body, "role");
    match ops::identity_link(ctx, &channel, &address, &role) {
        Ok(reply) => result_page(&ctx.runtime, "/profiles", "Profiles & roles", &reply, true),
        Err(e) => result_page(&ctx.runtime, "/profiles", "Profiles & roles", &e, false),
    }
}

/// `POST /identities/unlink`: remove one binding (audited).
pub fn identity_unlink(ctx: &ops::OpCtx, body: &str) -> crate::Response {
    let channel = form_field(body, "channel");
    let address = form_field(body, "address");
    match ops::identity_unlink(ctx, &channel, &address) {
        Ok(reply) => result_page(&ctx.runtime, "/profiles", "Profiles & roles", &reply, true),
        Err(e) => result_page(&ctx.runtime, "/profiles", "Profiles & roles", &e, false),
    }
}

/// `POST /identities/role`: reassign one identity's role (audited with the
/// admin role, like the CLI).
pub fn identity_role(ctx: &ops::OpCtx, body: &str) -> crate::Response {
    let channel = form_field(body, "channel");
    let address = form_field(body, "address");
    let role = form_field(body, "role");
    match ops::identity_role(ctx, &channel, &address, &role) {
        Ok(()) => Response::see_other("/profiles"),
        Err(e) => result_page(&ctx.runtime, "/profiles", "Profiles & roles", &e, false),
    }
}

/// `POST /upload`: one file from the chat composer, stored under the
/// caller role's `attachments/`; the reply is the `@attachments/…`
/// reference to paste into the message.
pub fn web_upload(
    runtime: &Runtime,
    role: &str,
    username: &str,
    raw_name: &str,
    bytes: &[u8],
) -> crate::Response {
    let who = ka_agent_core::Principal::new(username, role);
    match ops::store_attachment(runtime, &who, raw_name, bytes) {
        Ok(stored) => Response::json(
            serde_json::json!({
                "ok": true,
                "name": stored.name,
                "ref": format!("@attachments/{}", stored.name),
                "size": stored.size,
            })
            .to_string(),
        ),
        Err(ops::AttachmentError::Empty) => Response::bad_request("empty upload"),
        Err(ops::AttachmentError::TooLarge) => {
            Response::base(413, "text/plain", "file too large (max 8 MiB)\n".into())
        }
        Err(ops::AttachmentError::BadName) => Response::bad_request("bad file name"),
        Err(ops::AttachmentError::Io(e)) => Response::base(500, "text/plain", format!("{e}\n")),
    }
}

/// The content type (and whether a browser may render it inline) for a
/// served attachment.
fn attachment_type(name: &str) -> (&'static str, bool) {
    let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "png" => ("image/png", true),
        "jpg" | "jpeg" => ("image/jpeg", true),
        "webp" => ("image/webp", true),
        "gif" => ("image/gif", true),
        "pdf" => ("application/pdf", false),
        "txt" | "log" => ("text/plain; charset=utf-8", true),
        "md" => ("text/markdown; charset=utf-8", true),
        "json" => ("application/json", true),
        "csv" => ("text/csv; charset=utf-8", false),
        "zip" => ("application/zip", false),
        "mp3" | "ogg" | "opus" | "m4a" => ("audio/mpeg", true),
        "mp4" | "webm" => ("video/mp4", true),
        _ => ("application/octet-stream", false),
    }
}

/// `GET /file/<name>`: one attachment of the caller's role. Only direct
/// children of that role's `attachments/` are served (traversal and
/// symlinks are refused).
pub fn serve_file(runtime: &Runtime, role: &str, username: &str, raw: &str) -> crate::Response {
    let Some(name) = ops::attachment_name(raw) else {
        return Response::bad_request("bad file name");
    };
    // Reject spellings that only normalize to a name (a traversal attempt).
    if name != raw {
        return Response::bad_request("bad file name");
    }
    // A direct child of the role's `attachments/` or of its workspace
    // (where `send_file` may point). Nothing deeper, no symlink escapes.
    let who = ka_agent_core::Principal::new(username, role);
    let Some(path) = ops::attachment_path(runtime, &who, &name) else {
        return Response::not_found();
    };
    let Ok(bytes) = std::fs::read(&path) else {
        return Response::not_found();
    };
    let (content_type, inline) = attachment_type(&name);
    let mut resp = Response::bytes(content_type, bytes);
    resp.extra_headers.push((
        "Content-Disposition",
        format!(
            "{}; filename=\"{}\"",
            if inline { "inline" } else { "attachment" },
            name
        ),
    ));
    resp
}

/// `POST /profiles/create|use`: run the operator CLI (no shell) and report
/// its output. Profiles are a global concept; a pinned data root refuses.
pub async fn profile_action(action: &str, body: &str) -> crate::Response {
    if std::env::var_os("KA_AGENT_DATA_DIR").is_some_and(|v| !v.is_empty()) {
        return Response::forbidden(
            "profiles are managed outside a pinned KA_AGENT_DATA_DIR — use the CLI",
        );
    }
    let name = form_field(body, "name").trim().to_string();
    if !ka_agent_core::layout::valid_profile_name(&name) {
        return Response::bad_request("profile name must be [a-z0-9-], up to 32 chars");
    }
    let exe = std::env::current_exe().unwrap_or_else(|_| "ka-agent".into());
    let mut cmd = tokio::process::Command::new(exe);
    cmd.arg("profile")
        .arg(action)
        .arg(&name)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    if action == "create" {
        let from = form_field(body, "from");
        let from = from.trim();
        if !from.is_empty() {
            cmd.arg("--from").arg(from);
        }
    }
    if action == "remove" {
        // Destructive: the name typed twice (the form asks for it).
        if form_field(body, "confirm").trim() != name {
            return Response::bad_request(
                "removing a profile deletes its data — type the profile name to confirm",
            );
        }
        cmd.arg("--yes");
    }
    let Ok(out) = cmd.output().await else {
        return Response::base(
            500,
            "text/plain",
            "profile command failed to start\n".into(),
        );
    };
    if !out.status.success() {
        let msg = String::from_utf8_lossy(&out.stderr);
        return Response::base(400, "text/plain", format!("{msg}\n"));
    }
    Response::see_other("/profiles")
}

/// The chat page for one user: a shell with their own composer. The
/// transcript, the session chips and everything the user says go through
/// the operations (`/op`); what happens after arrives on `/events`.
pub fn chat_page_user(runtime: &Runtime, who: &ka_agent_core::Principal) -> crate::Response {
    let persona = ops::chrome(runtime).persona;
    let body = chat_markup(runtime, who);
    if who.is_admin() {
        // The operator's panel: full navigation.
        return nav_page(runtime, "/", "Chat", body);
    }
    // A member reaches the conversation only: no operator navigation, just
    // the brand and the chat itself (same chrome the role realm had).
    let shell = format!(
        "<div class=\"layout\"><aside><div class=\"brand\">{}<span class=\"who\">{}</span>\
         <form method=post action=/logout><button class=\"ghost\" type=\"submit\">sign out</button></form></div></aside>\
         <main><div class=\"pagehead\"><div><h1>Chat</h1></div></div>{body}</main></div>",
        escape_html(&persona),
        escape_html(&who.username)
    );
    Response::html(html_page(&persona, "Chat", shell))
}

/// The chat itself: a toolbar, a log the script fills from `history`, and
/// the composer. The script reads the session from `status`, so nothing
/// here comes from the runtime but the brand.
fn chat_markup(runtime: &Runtime, who: &ka_agent_core::Principal) -> String {
    // The approvals chip leads to an operator page a chat-only session
    // has no route to.
    let waiting = if who.is_admin() {
        "<a class='chip warn' id='chip-approvals' href='/approvals' hidden></a>"
    } else {
        ""
    };
    format!(
        "<div id='chatbar'><span class='chip'>{persona} · {role}</span>\
         <span class='chip'>mode <b id='chip-mode'></b></span>\
         <span class='chip' id='chip-model'></span>\
         <span class='chip' id='chip-ctx' hidden>ctx</span>{waiting}\
         <span class='spacer'></span>\
         <button type='button' data-cmd='/new' title='start a fresh session'>new</button>\
         <button type='button' data-cmd='/retry' title='re-send the last failed turn'>retry</button>\
         <button type='button' data-cmd='/stop' title='abort the running reply'>stop</button>\
         <button type='button' data-cmd='/undo' title='revert the last file change of this session'>undo</button></div>\
         <div id='chat'><div id='log' data-source='{source}'></div>\
         <form id='send'><textarea id='text' rows='2' placeholder='talk to ka (Enter sends, Shift+Enter newline)'></textarea>\
         <label class='filebtn' title='attach a file (up to 8 MiB)'>attach<input type='file' id='file' hidden></label>\
         <button type='button' id='private' title='start a private conversation (nothing is remembered)'>private</button><button class='primary'>send</button></form></div>\
         <script src=\"/static/chat.js\" defer></script>",
        persona = escape_html(&ops::chrome(runtime).persona),
        role = escape_html(&who.role),
        waiting = waiting,
        source = escape_html(&format!("web:{}", who.username)),
    )
}

/// Read one field from an urlencoded body WITHOUT decoding (for callers
/// that need the raw value; normal path is [`form_field`]).
fn form_field_url(body: &str, name: &str) -> String {
    for pair in body.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && crate::url_decode(k) == name
        {
            return v.to_string();
        }
    }
    String::new()
}

/// Row forms share one style: inline, tight, no margins of their own.
const INLINE_FORMS: &str = "<style>form.inline{display:inline-flex;gap:.3rem;align-items:center;margin:.1rem}form.inline input{width:auto}form.inline button{margin:0}</style>";

/// The pause/resume toggle a live row carries.
fn pause_toggle(paused: bool) -> &'static str {
    if paused {
        "<input type=hidden name=action value=resume><button class=sm>resume</button>"
    } else {
        "<input type=hidden name=action value=pause><button class=sm>pause</button>"
    }
}

/// A row's title, with the contract's summary as a muted second line
/// when the task has one.
fn title_line(title: &str, contract: Option<&str>) -> String {
    match contract {
        Some(c) => format!(
            "{}<br><span class=\"small muted\">⛨ {}</span>",
            escape_html(title),
            escape_html(c)
        ),
        None => escape_html(title),
    }
}

/// The `contract` input a form that runs a model turn carries, with the
/// one-line help under it.
fn contract_input() -> &'static str {
    "<label class=field><span>Contract (optional): the same flags as <code>/cron add</code>, on one line</span>\
     <input name=contract placeholder=\"--allow CHANGELOG.md --confirm bash\"></label>\
     <p class=\"muted small\">A contract bounds the turn: writes outside <code>--allow</code> ask, and a webhook or schedule fire is denied instead. Path clauses do not bind shell commands — <code>--confirm bash</code> gates them.</p>"
}

/// The triggers table of `/tasks`: one row per webhook or schedule
/// trigger — its lane and cadence, its status and its actions.
fn trigger_rows(triggers: &[ops::TriggerView]) -> String {
    if triggers.is_empty() {
        return "<div class=\"empty\">nothing watched from outside — add a trigger above</div>"
            .to_string();
    }
    let mut table = String::new();
    for t in triggers {
        let detail = match (&t.hook_url, &t.secret) {
            (Some(url), Some(secret)) => format!(
                "<code>{}</code><br>secret <code>{}</code> {}",
                escape_html(url),
                escape_html(secret),
                if t.secret_set {
                    "set"
                } else {
                    "NOT SET — the lane answers 404"
                }
            ),
            _ => t.cadence.as_deref().map(escape_html).unwrap_or_default(),
        };
        let id = escape_html(&t.id);
        let run = if t.kind == "schedule" {
            format!(
                "<form method=post action=/tasks/trigger class=inline>\
                 <input type=hidden name=id value=\"{id}\"><input type=hidden name=action value=trigger>\
                 <button class=sm>run now</button></form>"
            )
        } else {
            String::new()
        };
        let title = title_line(&t.title, t.contract.as_deref());
        table.push_str(&format!(
            "<tr><td><code>{}</code></td><td>{kind}</td><td>{next}</td><td>{detail}</td><td>{}</td><td>{}</td>\
             <td class=\"actions\"><form method=post action=/tasks/trigger class=inline>\
             <input type=hidden name=id value=\"{id}\">{}</form>{run}\
             <form method=post action=/tasks/trigger class=inline>\
             <input type=hidden name=id value=\"{id}\"><input type=hidden name=action value=remove>\
             <button class=\"sm danger\">remove</button></form></td></tr>",
            escape_html(ka_agent_core::ids::short_id(&t.id)),
            title,
            escape_html(&t.status),
            pause_toggle(t.paused),
            kind = escape_html(&t.kind),
            next = escape_html(&t.next),
        ));
    }
    format!(
        "<div class=\"tablewrap\"><table><tr><th>id</th><th>kind</th><th>next</th><th>lane / cadence</th><th>title</th><th>status</th><th></th></tr>{table}</table></div>"
    )
}

/// `GET /tasks`: reminders, crons (shell watchers among them) and the
/// triggers — created with the same grammar the chat uses, and
/// pause/resume/trigger/remove on each row.
pub fn tasks(ctx: &ops::OpCtx) -> crate::Response {
    let contract = contract_input();
    let view = match ops::tasks(ctx) {
        Ok(v) => v,
        Err(e) => {
            return result_page(&ctx.runtime, "/tasks", "Tasks & cron", &e, false);
        }
    };
    let mut table = String::new();
    for t in &view.tasks {
        let tools = if t.tools.is_empty() {
            "—".to_string()
        } else {
            format!("<code>{}</code>", escape_html(&t.tools.join(",")))
        };
        let paused = t.paused;
        let id = escape_html(&t.id);
        let actions = if t.kind == "reminder" {
            format!(
                "<form method=post action=/tasks/snooze class=inline>\
                 <input type=hidden name=id value=\"{id}\">\
                 <input name=when placeholder=30m size=6><button class=sm>snooze</button></form>\
                 <form method=post action=/tasks/cancel class=inline>\
                 <input type=hidden name=id value=\"{id}\"><button class=\"sm danger\">cancel</button></form>"
            )
        } else {
            format!(
                "<form method=post action=/tasks/cron class=inline>\
                 <input type=hidden name=id value=\"{id}\">{}</form>\
                 <form method=post action=/tasks/cron class=inline>\
                 <input type=hidden name=id value=\"{id}\"><input type=hidden name=action value=trigger>\
                 <button class=sm>run now</button></form>\
                 <form method=post action=/tasks/cron class=inline>\
                 <input type=hidden name=id value=\"{id}\"><input type=hidden name=action value=remove>\
                 <button class=\"sm danger\">remove</button></form>",
                pause_toggle(paused)
            )
        };
        let title = title_line(&t.title, t.contract.as_deref());
        table.push_str(&format!(
            "<tr><td><code>{}</code></td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td class=\"actions\">{}</td></tr>",
            escape_html(ka_agent_core::ids::short_id(&t.id)),
            escape_html(&t.label),
            escape_html(&t.role),
            escape_html(&t.next),
            title,
            tools,
            escape_html(&t.status),
            actions
        ));
    }
    let scheduled = if table.is_empty() {
        "<div class=\"empty\">nothing scheduled</div>".to_string()
    } else {
        format!(
            "<div class=\"tablewrap\"><table><tr><th>id</th><th>kind</th><th>role</th><th>next</th><th>title</th><th>tools</th><th>status</th><th></th></tr>{table}</table></div>"
        )
    };
    let body = format!(
        "<div class=\"grid2\">\
         <div class=\"card\"><div class=\"cardhead\"><span class=\"k\">new cron</span></div>\
         <form method=post action=/tasks/add>\
         <input type=hidden name=kind value=cron>\
         <label class=field><span>Schedule + prompt, exactly like <code>/cron add</code></span>\
         <textarea name=args rows=3 placeholder=\"every day at 08:00 summarize my inbox\"></textarea></label>\
         {contract}\
         <button class=primary>schedule cron</button></form>\
         <p class=\"muted small\"><code>every 1h …</code>, <code>in 10m …</code>, <code>every weekday at 9 …</code>; add <code>--tools read,grep</code> to narrow the toolset.</p></div>\
         <div class=\"card\"><div class=\"cardhead\"><span class=\"k\">new reminder</span></div>\
         <form method=post action=/tasks/add>\
         <input type=hidden name=kind value=reminder>\
         <label class=field><span>When + text, exactly like <code>/remind</code></span>\
         <textarea name=args rows=3 placeholder=\"tomorrow 9am call the bank\"></textarea></label>\
         <button class=primary>set reminder</button></form>\
         <p class=\"muted small\">Reminders notify; they never spend a model turn.</p></div>\
         <div class=\"card\"><div class=\"cardhead\"><span class=\"k\">new watcher</span></div>\
         <form method=post action=/tasks/add>\
         <input type=hidden name=kind value=watcher>\
         <label class=field><span>Schedule, a name, then the command — exactly like <code>/watch</code></span>\
         <textarea name=args rows=3 placeholder=\"every 5m build -- make test\"></textarea></label>\
         <button class=primary>start watcher</button></form>\
         <p class=\"muted small\">Runs the command with no model; you hear from it only when it prints. Add <code>--wake</code> to ask the model instead.</p></div>\
         <div class=\"card\"><div class=\"cardhead\"><span class=\"k\">new schedule trigger</span></div>\
         <form method=post action=/tasks/add>\
         <input type=hidden name=kind value=schedule>\
         <label class=field><span>Schedule + prompt, exactly like <code>/watch schedule</code></span>\
         <textarea name=args rows=3 placeholder=\"every weekday at 9 check the build\"></textarea></label>\
         {contract}\
         <button class=primary>start trigger</button></form>\
         <p class=\"muted small\">A prompt that runs in its own session with machine memory only — nothing comes back into the chat.</p></div>\
         <div class=\"card\"><div class=\"cardhead\"><span class=\"k\">new webhook trigger</span></div>\
         <form method=post action=/tasks/webhook>\
         <label class=field><span>Path under <code>/api/hook/</code></span><input name=path placeholder=\"ci/ping\" required></label>\
         <label class=field><span>What to do with each delivery (its body is appended)</span>\
         <textarea name=prompt rows=3 placeholder=\"a CI run finished: summarize it\"></textarea></label>\
         <label class=field><span>Only deliveries whose body matches this regex (optional)</span>\
         <input name=filter placeholder=\"&quot;status&quot;: &quot;failed&quot;\"></label>\
         <label class=field><span>Largest delivery accepted, KiB (16–64; 16 if left empty)</span>\
         <input name=max_body type=number min=16 max=64 placeholder=\"16\"></label>\
         {contract}\
         <button class=primary>start webhook</button></form>\
         <p class=\"muted small\">The lane answers 404 until its secret is set; the reply says which.</p></div>\
         </div>\
         <div class=\"card\"><div class=\"cardhead\"><span class=\"k\">calendar digest</span></div>\
         <form method=post action=/tasks/calendar class=formrow>\
         <input name=args placeholder=\"add https://…/calendar.ics  ·  today\" style=\"flex:1\">\
         <button>run /calendar</button></form>\
         <p class=\"muted small\">The same command as the chat: a daily digest at <code>calendar.digest_time</code>, or render today's.</p></div>\
         <h2>Scheduled</h2>\
         {scheduled}\
         <h2>Triggers</h2>\
         {}{INLINE_FORMS}",
        trigger_rows(&view.triggers)
    );
    nav_page_sub(
        &ctx.runtime,
        "/tasks",
        "Tasks & cron",
        "Scheduled prompts, reminders, shell watchers and triggers — the same grammar as /cron, /remind and /watch — plus pause, resume, trigger and remove.",
        body,
    )
}

/// `POST /tasks/add`: run the router's own `/cron add`, `/remind`,
/// `/watch` or `/watch schedule` so the web and the chat share one parser
/// and one reply.
pub async fn tasks_add(ctx: &ops::OpCtx, body: &str) -> crate::Response {
    let kind = form_field(body, "kind");
    let args = form_field(body, "args");
    match ops::task_add(ctx, &kind, &args, &form_field(body, "contract")).await {
        Ok(reply) => result_page(&ctx.runtime, "/tasks", "Tasks & cron", &reply, true),
        Err(e) => result_page(&ctx.runtime, "/tasks", "Tasks & cron", &e, false),
    }
}

/// `POST /tasks/webhook`: the webhook form's own fields, through the same
/// creation the `/watch webhook` command uses (so a prompt may carry
/// anything, quotes and dashes included).
pub fn tasks_webhook(ctx: &ops::OpCtx, body: &str) -> crate::Response {
    let path = form_field(body, "path");
    let prompt = form_field(body, "prompt");
    let filter = form_field(body, "filter");
    let max_body = form_field(body, "max_body");
    match ops::task_webhook(
        ctx,
        &path,
        &prompt,
        &filter,
        &max_body,
        &form_field(body, "contract"),
    ) {
        Ok(reply) => result_page(&ctx.runtime, "/tasks", "Tasks & cron", &reply, true),
        Err(e) => result_page(&ctx.runtime, "/tasks", "Tasks & cron", &e, false),
    }
}

/// `POST /tasks/trigger`: pause/resume/trigger/remove one trigger — the
/// same `trigger_ops` `/watch` and `ka-agent watch` use.
pub fn tasks_trigger(ctx: &ops::OpCtx, body: &str) -> crate::Response {
    let id = form_field(body, "id");
    let action = form_field(body, "action");
    match ops::task_trigger(ctx, &id, &action) {
        Ok(msg) => result_page(&ctx.runtime, "/tasks", "Tasks & cron", &msg, true),
        Err(e) => result_page(&ctx.runtime, "/tasks", "Tasks & cron", &e, false),
    }
}

/// `POST /tasks/calendar`: the router's `/calendar` (add/today).
pub async fn tasks_calendar(ctx: &ops::OpCtx, body: &str) -> crate::Response {
    match ops::task_calendar(ctx, &form_field(body, "args")).await {
        Ok(reply) => result_page(&ctx.runtime, "/tasks", "Tasks & cron", &reply, true),
        Err(e) => result_page(&ctx.runtime, "/tasks", "Tasks & cron", &e, false),
    }
}

/// `POST /tasks/cron`: pause/resume/trigger/remove one cron (same code as
/// `ka-agent cron`).
pub fn tasks_cron(ctx: &ops::OpCtx, body: &str) -> crate::Response {
    match ops::task_cron(ctx, &form_field(body, "id"), &form_field(body, "action")) {
        Ok(msg) => result_page(&ctx.runtime, "/tasks", "Tasks & cron", &msg, true),
        Err(e) => result_page(&ctx.runtime, "/tasks", "Tasks & cron", &e, false),
    }
}

pub fn tasks_cancel(ctx: &ops::OpCtx, body: &str) -> crate::Response {
    let id = form_field(body, "id");
    match ops::task_cancel(ctx, &id) {
        Ok(ka_agent_runtime::CancelOutcome::Cancelled(_)) => Response::see_other("/tasks"),
        Ok(ka_agent_runtime::CancelOutcome::NotFound) => nav_page(
            &ctx.runtime,
            "/tasks",
            "Tasks",
            format!("<p>no scheduled task matches {}</p>", escape_html(&id)),
        ),
        Ok(ka_agent_runtime::CancelOutcome::Ambiguous(ids)) => nav_page(
            &ctx.runtime,
            "/tasks",
            "Tasks",
            format!(
                "<p>ambiguous — matches: {}</p>",
                escape_html(&ids.join(", "))
            ),
        ),
        Err(e) => nav_page(
            &ctx.runtime,
            "/tasks",
            "Error",
            format!("<p>{}</p>", escape_html(&e)),
        ),
    }
}

/// `POST /tasks/snooze`: move one reminder's next fire (`id` + `when` in
/// the `/remind` grammar: `30m`, `18:30`, `tomorrow 9am`, …). Cron rows
/// keep their own cadence.
pub fn tasks_snooze(ctx: &ops::OpCtx, body: &str) -> crate::Response {
    let id = form_field(body, "id");
    match ops::task_snooze(ctx, &id, &form_field(body, "when")) {
        Ok(ka_agent_runtime::CancelOutcome::Cancelled(_)) => Response::see_other("/tasks"),
        Ok(ka_agent_runtime::CancelOutcome::NotFound) => nav_page(
            &ctx.runtime,
            "/tasks",
            "Tasks",
            format!("<p>no reminder matches {}</p>", escape_html(&id)),
        ),
        Ok(ka_agent_runtime::CancelOutcome::Ambiguous(ids)) => nav_page(
            &ctx.runtime,
            "/tasks",
            "Tasks",
            format!(
                "<p>ambiguous — matches: {}</p>",
                escape_html(&ids.join(", "))
            ),
        ),
        Err(e) => nav_page(
            &ctx.runtime,
            "/tasks",
            "Tasks",
            format!("<p>{}</p>", escape_html(&e)),
        ),
    }
}

/// `GET /skills`: the library and which engine home has each skill — the
/// admin's and every configured role's (`ka-agent skills list/enable --role`).
pub fn skills(ctx: &ops::OpCtx) -> crate::Response {
    let view = ops::skills(ctx);
    if view.rows.is_empty() {
        return nav_page_sub(
            &ctx.runtime,
            "/skills",
            "Skills",
            "Prompt-text capabilities provisioned into each engine home.",
            "<div class=\"empty\">no skills in the library — put them under the profile's <code>skills/</code> or <code>~/.ka-agent/skills</code></div>".into(),
        );
    }
    let mut head = String::from("<th>skill</th>");
    for role in &view.roles {
        head.push_str(&format!("<th>{}</th>", escape_html(role)));
    }
    let mut rows = String::new();
    for row in &view.rows {
        let mut cells = String::new();
        for (i, role) in view.roles.iter().enumerate() {
            let on = row.enabled.get(i).copied().unwrap_or(false);
            let (value, class) = if on { ("0", "sm danger") } else { ("1", "sm") };
            cells.push_str(&format!(
                "<td><form method=post action=/skills/toggle>\
                 <input type=hidden name=name value=\"{}\">\
                 <input type=hidden name=role value=\"{}\">\
                 <input type=hidden name=enable value=\"{value}\">\
                 <button class=\"{class}\">{}</button></form></td>",
                escape_html(&row.name),
                escape_html(role),
                if on { "enabled" } else { "—" }
            ));
        }
        rows.push_str(&format!(
            "<tr><td><b>{}</b>{}</td>{cells}</tr>",
            escape_html(&row.name),
            if row.description.is_empty() {
                String::new()
            } else {
                format!(
                    "<div class=\"muted small\">{}</div>",
                    escape_html(&row.description)
                )
            }
        ));
    }
    let proposals_html = if view.proposals.is_empty() {
        String::new()
    } else {
        let rows: String = view
            .proposals
            .iter()
            .map(|p| {
                format!(
                    "<tr><td><code>{}</code></td><td>{}</td><td>{}</td><td><code>{}</code></td></tr>",
                    escape_html(&p.name),
                    escape_html(&p.description),
                    escape_html(ka_agent_core::ids::short_id(&p.id)),
                    escape_html(&p.id)
                )
            })
            .collect();
        format!(
            "<h2>Proposed skills</h2><p class=\"muted small\">The model proposed these; review them on the admin chat card.</p>\
             <div class=\"tablewrap\"><table><tr><th>name</th><th>description</th><th>id</th><th></th></tr>{rows}</table></div>"
        )
    };
    nav_page_sub(
        &ctx.runtime,
        "/skills",
        "Skills",
        "Prompt-text capabilities. Each engine home has its own provisioning; a role sees only its own.",
        format!(
            "<div class=\"tablewrap\"><table><tr>{head}</tr>{rows}</table></div>\
             <p class=\"muted small\">The library is the profile's <code>skills/</code> first, <code>~/.ka-agent/skills</code> as fallback. Invoke with <code>/skill &lt;name&gt; &lt;text&gt;</code>.</p>{proposals_html}"
        ),
    )
}

pub fn skills_toggle(ctx: &ops::OpCtx, body: &str) -> crate::Response {
    let name = form_field(body, "name");
    let role = form_field(body, "role");
    let enable = form_field(body, "enable") == "1";
    match ops::skill_toggle(ctx, &name, &role, enable) {
        Ok(reply) => result_page(&ctx.runtime, "/skills", "Skills", &reply, true),
        Err(e) => result_page(&ctx.runtime, "/skills", "Skills", &e, false),
    }
}

/// `GET /contacts`: linked identities + strangers that messaged the bot.
pub fn contacts(runtime: &Runtime, store: &Store) -> crate::Response {
    let view = ops::contacts(runtime, store);
    let linked_rows: Vec<String> = view
        .linked
        .iter()
        .map(|r| {
            format!(
                "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
                escape_html(&r.channel),
                escape_html(&r.address),
                escape_html(&r.role),
                escape_html(&r.via)
            )
        })
        .collect();
    let stranger_rows: Vec<String> = view
        .strangers
        .iter()
        .map(|c| {
            format!(
                "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td><code>ka-agent identity link {} {}</code></td></tr>",
                escape_html(&c.channel),
                escape_html(&c.address),
                escape_html(&c.last),
                c.count,
                escape_html(&c.channel),
                escape_html(&c.address)
            )
        })
        .collect();
    let body = format!(
        "<h2>linked</h2>{}\
         <h2>unknown contacts</h2>{}",
        if linked_rows.is_empty() {
            "<p>none — <code>ka-agent pair telegram</code></p>".into()
        } else {
            format!(
                "<table><tr><th>channel</th><th>address</th><th>role</th><th>via</th></tr>{}</table>",
                linked_rows.join("")
            )
        },
        if stranger_rows.is_empty() {
            "<p>no unknown contacts</p>".to_string()
        } else {
            format!(
                "<table><tr><th>channel</th><th>address</th><th>last seen</th><th>attempts</th><th>link</th></tr>{}</table>",
                stranger_rows.join("")
            )
        }
    );
    nav_page_sub(
        runtime,
        "/contacts",
        "Contacts",
        "Linked channel identities (who may talk to this profile) and strangers who tried.",
        body,
    )
}

/// `POST /memory/forget`: remove one accepted entry.
pub fn memory_forget(ctx: &ops::OpCtx, body: &str) -> crate::Response {
    let id = form_field(body, "id");
    match ops::memory_forget(ctx, &id) {
        Ok(true) => Response::see_other("/memory"),
        Ok(false) => nav_page(
            &ctx.runtime,
            "/memory",
            "Memory",
            format!(
                "<p>no memory entry matches {} — it may already be gone</p>\
                 <p><a href=\"/memory\">back</a></p>",
                escape_html(&id)
            ),
        ),
        Err(e) => nav_page(
            &ctx.runtime,
            "/memory",
            "Error",
            format!(
                "<p>forget not applied: {}</p><p><a href=\"/memory\">back</a></p>",
                escape_html(&e)
            ),
        ),
    }
}

/// The fetch path of the approval card buttons (chat.js).
pub async fn approvals_decide_json(ctx: &ops::OpCtx, body: &str) -> crate::Response {
    let id = form_field(body, "id");
    let decision = form_field(body, "decision");
    match ops::approval_decide(ctx, &id, &decision).await {
        Ok(()) => Response::json(serde_json::json!({"ok": true}).to_string()),
        Err(e) => json_error(&e),
    }
}

pub fn history(
    runtime: &Runtime,
    query: Option<&str>,
    who: &ka_agent_core::Principal,
) -> crate::Response {
    let view = ops::history_view(runtime, who, query);
    let form = "<form method=get action=/history class=formrow>\
         <input name=q placeholder='search turns…' style='flex:1'><button class=primary>search</button></form>";
    if let Some(e) = &view.error {
        return nav_page_sub(
            runtime,
            "/history",
            "History",
            "",
            format!("<p class=\"bad\">{}</p>", escape_html(e)),
        );
    }
    if let Some(q) = &view.query {
        if view.hits.is_empty() {
            let body = format!(
                "{form}<p class=\"muted\">no results for {}</p>",
                escape_html(q)
            );
            return nav_page_sub(
                runtime,
                "/history",
                "History",
                "Full-text search over past turns; open a hit for the stored question and answer.",
                body,
            );
        }
        let rows: Vec<String> = view
            .hits
            .iter()
            .map(|h| {
                format!(
                    "<tr><td><a href=\"/history/show/{}\"><code>{}</code></a></td><td>{}</td><td>{}</td></tr>",
                    escape_html(&h.turn),
                    escape_html(ka_agent_core::ids::short_id(&h.turn)),
                    escape_html(&h.role),
                    escape_html(&h.snippet)
                )
            })
            .collect();
        return nav_page_sub(
            runtime,
            "/history",
            "History",
            "Full-text search over past turns; open a hit for the stored question and answer.",
            format!(
                "{form}<div class=\"tablewrap\"><table><tr><th>turn</th><th>role</th><th>snippet</th></tr>{}</table></div>",
                rows.join("")
            ),
        );
    }
    let rows: String = view
        .recent
        .iter()
        .map(|t| {
            let user: String = t.question.chars().take(90).collect();
            let reply: String = t.answer.chars().take(90).collect();
            format!(
                "<tr><td><a href=\"/history/show/{}\"><code>{}</code></a></td><td>{}</td><td>{}</td><td>{}</td></tr>",
                escape_html(&t.id),
                escape_html(ka_agent_core::ids::short_id(&t.id)),
                escape_html(&t.at),
                escape_html(&user),
                escape_html(&reply)
            )
        })
        .collect();
    let recent = if rows.is_empty() {
        "<div class=\"empty\">no turns in this session yet</div>".to_string()
    } else {
        format!(
            "<div class=\"tablewrap\"><table><tr><th>turn</th><th>when</th><th>question</th><th>answer</th></tr>{rows}</table></div>"
        )
    };
    nav_page_sub(
        runtime,
        "/history",
        "History",
        "Full-text search over past turns; open a hit for the stored question and answer.",
        format!("{form}<h2>Recent turns</h2>{recent}"),
    )
}

pub fn history_show(
    runtime: &Runtime,
    store: &Store,
    turn_id: &str,
    _who: &ka_agent_core::Principal,
) -> crate::Response {
    let Some(turn) = ops::history_show(store, turn_id) else {
        return Response::not_found();
    };
    let body = format!(
        "<p><b>inbound:</b></p><pre>{}</pre><p><b>answer:</b></p><pre>{}</pre>",
        escape_html(&turn.inbound),
        escape_html(&turn.answer)
    );
    nav_page(runtime, "/history", "Turn", body)
}

pub fn memory(ctx: &ops::OpCtx) -> crate::Response {
    let view = match ops::memory(ctx) {
        Ok(v) => v,
        Err(_) => {
            return nav_page(
                &ctx.runtime,
                "/memory",
                "Memory",
                "<p>memory error</p>".into(),
            );
        }
    };
    let files: Vec<String> = view
        .files
        .iter()
        .map(|f| format!("<li>{}: {} bytes</li>", escape_html(&f.name), f.bytes))
        .collect();
    let entries = if let Some(e) = &view.entries_error {
        format!("<p>entries error: {}</p>", escape_html(e))
    } else if view.entries.is_empty() {
        "<p>no accepted entries</p>".to_string()
    } else {
        let rows: Vec<String> = view
            .entries
            .iter()
            .take(50)
            .map(|e| {
                format!(
                    "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td>\
                     <td><form method=post action=/memory/forget>\
                     <input type=hidden name=id value=\"{}\"><button>forget</button></form></td></tr>",
                    escape_html(ka_agent_core::ids::short_id(&e.id)),
                    escape_html(&e.file),
                    escape_html(&e.text),
                    escape_html(&e.source),
                    escape_html(&e.id)
                )
            })
            .collect();
        format!(
            "<table><tr><th>id</th><th>file</th><th>text</th><th>source</th><th></th></tr>{}</table>",
            rows.join("")
        )
    };
    let compiled = match (&view.compiled, &view.compiled_error) {
        (Some(text), _) => format!("<pre>{}</pre>", escape_html(text)),
        (None, Some(e)) => format!("<p>compile error: {}</p>", escape_html(e)),
        (None, None) => String::new(),
    };
    let candidates = render_candidates(&view);
    let log = if let Some(e) = &view.log_error {
        format!("<p class=\"muted\">{}</p>", escape_html(e))
    } else if view.log.is_empty() {
        "<p class=\"muted\">no commits yet</p>".to_string()
    } else {
        let lines: String = view
            .log
            .iter()
            .map(|c| {
                format!(
                    "<li><code>{}</code> {} <span class=\"muted small\">{}</span></li>",
                    escape_html(ka_agent_core::ids::short_id(&c.hash)),
                    escape_html(&c.subject),
                    escape_html(&c.at)
                )
            })
            .collect();
        format!("<ul>{lines}</ul>")
    };
    let body = format!(
        "<p>memory: {}B / {}B{}</p><ul>{}</ul>\
         <div class=\"grid2\">\
         <div class=\"card\"><div class=\"cardhead\"><span class=\"k\">remember now</span></div>\
         <form method=post action=/memory/remember>\
         <textarea name=text rows=4 placeholder=\"one durable fact — accepted immediately\"></textarea>\
         <p><button class=primary>remember</button></p></form>\
         <p class=\"muted small\">Writes facts.md, recompiles MEMORY.md for the active role and commits.</p></div>\
         <div class=\"card\"><div class=\"cardhead\"><span class=\"k\">propose for review</span></div>\
         <form method=post action=/memory/edit>\
         <textarea name=text rows=4 placeholder=\"one durable fact — queued for review\"></textarea>\
         <p><button>propose</button></p></form></div>\
         </div>\
         {candidates}\
         <h2>accepted entries</h2>{entries}\
         <h2>history</h2>{log}\
         <form method=post action=/memory/undo>\
         <button class=sm>undo the last commit</button></form>\
         <h2>compiled (injected)</h2>{compiled}",
        view.total_bytes,
        view.budget_bytes,
        if view.truncated { " (truncated)" } else { "" },
        files.join("")
    );
    nav_page_sub(
        &ctx.runtime,
        "/memory",
        "Memory",
        "Durable facts per role: remember, review proposals, inspect the compiled MEMORY.md and undo a commit.",
        body,
    )
}

/// `POST /memory/remember`: accept one fact now (facts.md + commit).
pub fn memory_remember(ctx: &ops::OpCtx, body: &str) -> crate::Response {
    let text = form_field(body, "text");
    match ops::memory_remember(ctx, &text) {
        Ok(reply) => result_page(&ctx.runtime, "/memory", "Memory", &reply, true),
        Err(e) => result_page(&ctx.runtime, "/memory", "Memory", &e, false),
    }
}

/// `POST /memory/undo`: revert the last memory commit.
pub fn memory_undo(ctx: &ops::OpCtx) -> crate::Response {
    match ops::memory_undo(ctx) {
        Ok(reply) => result_page(&ctx.runtime, "/memory", "Memory", &reply, true),
        Err(e) => result_page(&ctx.runtime, "/memory", "Memory", &e, false),
    }
}

pub fn memory_edit(ctx: &ops::OpCtx, body: &str) -> crate::Response {
    let text = form_field(body, "text");
    if text.trim().is_empty() {
        return Response::html(runtime_page(
            &ctx.runtime,
            "Memory",
            "<p>nothing to remember (empty text)</p><p><a href=\"/memory\">back</a></p>".into(),
        ));
    }
    match ops::memory_propose(ctx, &text) {
        Ok(()) => {
            // 303 so a refresh does not re-submit the form.
            let mut resp = Response::redirect("/memory");
            resp.status = 303;
            resp
        }
        Err(e) => Response::html(runtime_page(
            &ctx.runtime,
            "Error",
            format!("<p>{}</p>", escape_html(&e)),
        )),
    }
}

/// The review inbox: each candidate with the diff accepting it would apply
/// to its target file, and accept/reject forms (SEED.md §4.4). Accepting
/// appends `- {text}` plus a provenance comment to facts.md
/// (`MemoryStore::add`); the id/timestamp are generated on accept, so the
/// preview marks them.
fn render_candidates(view: &ops::MemoryView) -> String {
    if view.candidates.is_empty() {
        return "<h2>candidates</h2><p>none awaiting review</p>".into();
    }
    let context: String = view
        .facts_tail
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    let cards: Vec<String> = view
        .candidates
        .iter()
        .map(|c| {
            let diff = format!(
                "{context}+ - {}\n+ <!-- id: …; source: {}; accepted: …; valid_until: - -->\n",
                escape_html(&c.text),
                escape_html(&c.source)
            );
            format!(
                "<div class='card'><p><b>{} (role {})</b> proposes:</p><pre>{diff}</pre>\
                 <form method=post action=/memory/candidate>\
                 <input type=hidden name=id value=\"{}\">\
                 <button name=decision value=y>Accept</button>\
                 <button name=decision value=n>Reject</button></form></div>",
                escape_html(&c.source),
                escape_html(&c.role),
                escape_html(&c.id)
            )
        })
        .collect();
    format!("<h2>candidates</h2>{}", cards.join(""))
}

/// `POST /memory/candidate`: apply a review decision.
pub fn memory_candidate(ctx: &ops::OpCtx, body: &str) -> crate::Response {
    let id = form_field(body, "id");
    let decision = form_field(body, "decision");
    match ops::memory_candidate(ctx, &id, &decision) {
        // Ok(false): unknown or already-settled candidate — say so instead of
        // silently reporting success.
        Ok(true) => {
            let mut resp = Response::redirect("/memory");
            resp.status = 303;
            resp
        }
        Ok(false) => Response::html(runtime_page(
            &ctx.runtime,
            "Memory",
            format!(
                "<p>no pending candidate {}: it may already be settled</p>\
                 <p><a href=\"/memory\">back</a></p>",
                escape_html(&id)
            ),
        )),
        Err(e) if e.starts_with("unknown decision") => Response::html(runtime_page(
            &ctx.runtime,
            "Memory",
            format!(
                "<p>{}</p><p><a href=\"/memory\">back</a></p>",
                escape_html(&e)
            ),
        )),
        Err(e) => Response::html(runtime_page(
            &ctx.runtime,
            "Memory",
            format!(
                "<p>decision not applied: {}</p><p><a href=\"/memory\">back</a></p>",
                escape_html(&e)
            ),
        )),
    }
}

/// Read one field from an `application/x-www-form-urlencoded` body,
/// percent-decoding it. Unknown fields are ignored.
fn form_field(body: &str, name: &str) -> String {
    for pair in body.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && crate::url_decode(k) == name
        {
            return crate::url_decode(&v.replace('+', " "));
        }
    }
    String::new()
}

fn approval_card_html(card: &ops::ApprovalCardView) -> String {
    let q = escape_html(&card.question);
    let d = card
        .detail
        .as_deref()
        .map(|d| {
            let escaped = escape_html(&d.lines().take(20).collect::<Vec<_>>().join("\n"));
            format!("<pre>{escaped}</pre>")
        })
        .unwrap_or_default();
    let expires = ka_agent_core::fmt_interval(card.expires_in_ms);
    format!(
        "<div class='card'><p>{q}</p>{d}<p class='small muted'>{tag} · expires in {expires}</p>\
         <form method=post action=/approvals/decide>\
         <input type=hidden name=id value=\"{id}\">\
         <button class=primary name=decision value=y>Allow</button>\
         <button name=decision value=n>Deny</button>\
         <button name=decision value=session>Allow for this session</button></form></div>",
        tag = if card.escalated {
            "escalated to the admin"
        } else {
            "yours to decide"
        },
        id = escape_html(&card.id),
    )
}

pub fn approvals(ctx: &ops::OpCtx) -> crate::Response {
    let cards = ops::approvals(ctx);
    let body = if cards.is_empty() {
        "<div class=\"empty\">nothing waiting — no engine is blocked on an ask</div>".to_string()
    } else {
        cards.iter().map(approval_card_html).collect()
    };
    nav_page_sub(
        &ctx.runtime,
        "/approvals",
        "Approvals",
        "Cards the engine is blocked on. Within your own grants you decide your own actions; anything shared, over quota or on your role's escalate list goes to the admin (D9).",
        body,
    )
}

pub async fn approvals_decide(ctx: &ops::OpCtx, body: &str) -> crate::Response {
    let id = form_field(body, "id");
    let decision = form_field(body, "decision");
    match ops::approval_decide(ctx, &id, &decision).await {
        Ok(()) => {
            if decision == "session" {
                Response::see_other("/approvals")
            } else {
                Response::redirect("/approvals")
            }
        }
        Err(e) if e.starts_with("unknown decision") => {
            result_page(&ctx.runtime, "/approvals", "Approvals", &e, false)
        }
        Err(e) => Response::html(runtime_page(
            &ctx.runtime,
            "Approvals",
            format!(
                "<p>decision not applied: {}</p><p><a href=\"/approvals\">back</a></p>",
                escape_html(&e)
            ),
        )),
    }
}

pub fn audit(runtime: &Runtime, store: &Store) -> crate::Response {
    let rows = ops::audit(runtime, store);
    if rows.is_empty() {
        return nav_page_sub(
            runtime,
            "/audit",
            "Audit",
            "Append-only, hash-chained record of every operator and subject action.",
            "<p>no audit records</p>".into(),
        );
    }
    let html: Vec<String> = rows
        .iter()
        .map(|r| {
            format!(
                "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
                escape_html(&r.seq),
                escape_html(&r.at),
                escape_html(&r.actor),
                escape_html(&r.username),
                escape_html(&r.role),
                escape_html(&r.action),
                escape_html(&r.subject)
            )
        })
        .collect();
    let body = format!(
        "<div class=\"tablewrap\"><table><tr><th>seq</th><th>at</th><th>actor</th><th>user</th><th>role</th><th>action</th><th>subject</th></tr>{}</table></div>",
        html.join("")
    );
    nav_page_sub(
        runtime,
        "/audit",
        "Audit",
        "Append-only, hash-chained record of every operator and subject action.",
        body,
    )
}

pub fn intents(runtime: &Runtime, store: &Store) -> crate::Response {
    let rows = ops::intents(store);
    let html: Vec<String> = rows
        .iter()
        .map(|i| {
            format!(
                "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
                escape_html(&i.id),
                escape_html(&i.tool),
                escape_html(&i.status),
                escape_html(&i.summary)
            )
        })
        .collect();
    let body = if rows.is_empty() {
        "<div class=\"empty\">no external-write intents yet — a tool that acts outside the \
         workspace records each attempt here</div>"
            .to_string()
    } else {
        format!(
            "<table><tr><th>id</th><th>tool</th><th>status</th><th>summary</th></tr>{}</table>",
            html.join("")
        )
    };
    nav_page_sub(
        runtime,
        "/intents",
        "Intents",
        "External-write intents: what was attempted, and what may have happened.",
        body,
    )
}

/// `GET /usage`: spend per day, model **and user**, CSS bars, today against
/// the budget. `?format=csv` downloads the same rows.
pub fn usage(runtime: &Runtime, store: &Store, format: Option<&str>) -> crate::Response {
    let view = ops::usage(runtime, store);
    if format == Some("csv") {
        let mut r = Response::base(200, "text/csv; charset=utf-8", ops::usage_csv(&view));
        r.extra_headers.push((
            "Content-Disposition",
            "attachment; filename=\"ka-agent-usage.csv\"".to_string(),
        ));
        return r;
    }
    let max = view
        .rows
        .iter()
        .map(|b| b.cost)
        .fold(0.0_f64, f64::max)
        .max(0.01);
    let cap = view.cap_daily_usd;
    let rows_html: String = view
        .rows
        .iter()
        .rev()
        .map(|b| {
            let pct = (b.cost / max * 100.0).clamp(1.0, 100.0);
            let over = cap.is_some_and(|c| b.cost > c);
            format!(
                "<tr><td>{}</td><td><code>{}</code></td><td><code>{}</code></td><td>{}</td><td>{}</td>\
                 <td><span class='bar{}' style='width:{}em'></span> <span class='{}'>${:.4}</span></td></tr>",
                escape_html(&b.day),
                escape_html(&b.user),
                escape_html(&b.model),
                b.turns,
                b.tokens,
                if over { " over" } else { "" },
                (pct / 4.0) as u32,
                if over { "bad" } else { "" },
                b.cost
            )
        })
        .collect();
    let user_rows: String = view
        .users
        .iter()
        .map(|u| {
            let quota = u
                .quota_daily_usd
                .map(|q| format!("${q:.2}/day"))
                .unwrap_or_else(|| "role/profile budget".into());
            format!(
                "<tr><td><code>{}</code></td><td>{}</td><td>${:.4}</td><td>{quota}</td></tr>",
                escape_html(&u.user),
                u.tokens,
                u.cost
            )
        })
        .collect();
    let budget_note = match cap {
        Some(c) => format!("${:.4} of ${c:.2} today", view.today_cost),
        None => format!("${:.4} today (no profile cap set)", view.today_cost),
    };
    let table = if view.rows.is_empty() {
        "<div class=\"empty\">no usage in the last 30 days</div>".to_string()
    } else {
        format!(
            "<h2>By user</h2><div class=\"tablewrap\"><table><tr><th>user</th><th>tokens</th><th>cost</th><th>quota</th></tr>{user_rows}</table></div>\
             <h2>By day</h2><div class=\"tablewrap\"><table><tr><th>day</th><th>user</th><th>model</th><th>turns</th><th>tokens</th><th>cost</th></tr>{rows_html}</table></div>\
             <p><a href=\"/usage?format=csv\">download CSV</a></p>\
             <style>.bar{{display:inline-block;height:0.8em;background:var(--accent);border-radius:3px;vertical-align:middle}}.bar.over{{background:var(--bad)}}</style>"
        )
    };
    let body = format!("<p class='muted'>{budget_note}</p>{table}");
    nav_page_sub(
        runtime,
        "/usage",
        "Usage",
        "Spend and tokens by user, day and model for the last 30 days (the org pays; quotas cap each user).",
        body,
    )
}

/// The status page with a flash paragraph under its heading (the POST answer:
/// a redirect would drop the message).
fn status_with_flash(ctx: &ops::OpCtx, flash: &str) -> crate::Response {
    let mut page = status(ctx);
    if let Some(body_start) = page.body.find("<h1>Status</h1>") {
        let at = body_start + "<h1>Status</h1>".len();
        page.body.insert_str(at, flash);
    }
    page
}

/// `POST /settings`: validate every submitted value against the registry
/// kind, then format-preserving writes and a live apply. Keys that would
/// need a restart are not offered here.
pub async fn settings_apply(ctx: &ops::OpCtx, body: &str) -> crate::Response {
    use std::fmt::Write as _;
    let stamp = crate::url_decode(&form_field_url(body, "config_stamp").replace('+', " "));
    let mut values: Vec<(String, String)> = Vec::new();
    for spec in ka_agent_core::config_keys::KEYS.iter().filter(|k| k.web) {
        let field = spec.path.replace('.', "_");
        let raw = form_field_url(body, &field);
        if raw.trim().is_empty() {
            continue;
        }
        values.push((
            spec.path.to_string(),
            crate::url_decode(&raw.replace('+', " ")).trim().to_string(),
        ));
    }
    let mut flash = String::new();
    match ops::config_set(&ctx.runtime, &values, &stamp).await {
        Err(e) => {
            let _ = write!(flash, "<p class='bad'>{}</p>", escape_html(&e));
        }
        Ok(saved) => {
            if saved.unchanged {
                flash.push_str("<p class='muted'>nothing to save — no value changed</p>");
            }
            if !saved.applied.is_empty() {
                let _ = write!(
                    flash,
                    "<p class='muted'>saved: {}{}</p>",
                    escape_html(&saved.applied.join(", ")),
                    if saved.restart_required.is_empty() {
                        String::new()
                    } else {
                        format!(
                            " — restart needed for: {} — run `ka-agent restart`",
                            escape_html(&saved.restart_required.join(", "))
                        )
                    }
                );
            }
            if !saved.errors.is_empty() {
                let _ = write!(
                    flash,
                    "<p class='bad'>{}</p>",
                    escape_html(&saved.errors.join("; "))
                );
            }
        }
    }
    status_with_flash(ctx, &flash)
}
