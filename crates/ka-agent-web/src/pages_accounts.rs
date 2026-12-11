//! Account, group and knowledge-base pages (ADR-0004, M1).
//!
//! Every handler here is admin-only (the router enforces it) and every
//! mutation is a POST validated by the same store APIs the CLI uses, so the
//! panel and `ka-agent user|kb|group` cannot drift.

use crate::{Response, escape_html};
use ka_agent_channels::ops;

/// A parsed `application/x-www-form-urlencoded` body.
pub struct Form {
    pairs: Vec<(String, String)>,
}

impl Form {
    pub fn parse(body: &[u8]) -> Self {
        let text = String::from_utf8_lossy(body);
        let mut pairs = Vec::new();
        for chunk in text.split('&') {
            if chunk.is_empty() {
                continue;
            }
            let (k, v) = chunk.split_once('=').unwrap_or((chunk, ""));
            pairs.push((crate::url_decode(k), crate::url_decode(v)));
        }
        Self { pairs }
    }

    /// The first value for `key`, or `""`.
    pub fn get(&self, key: &str) -> &str {
        self.pairs
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
            .unwrap_or("")
    }

    /// Whether the form carried `key` at all. An empty box is a value
    /// ("none"); `get` alone cannot tell absent from empty.
    pub fn has(&self, key: &str) -> bool {
        self.pairs.iter().any(|(k, _)| k == key)
    }

    /// Every value for `key` (checkbox groups).
    pub fn all(&self, key: &str) -> Vec<String> {
        self.pairs
            .iter()
            .filter(|(k, _)| k == key)
            .map(|(_, v)| v.clone())
            .collect()
    }

    /// A comma/whitespace separated list value (group names, globs).
    pub fn list(&self, key: &str) -> Vec<String> {
        self.get(key)
            .split(|c: char| c == ',' || c.is_whitespace())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect()
    }
}

fn flash(kind: &str, text: &str) -> String {
    format!("<div class=\"flash {kind}\">{}</div>", escape_html(text))
}

fn page(title: &str, subtitle: &str, body: String) -> Response {
    Response::html(format!(
        "<!doctype html><html><head><meta charset=utf-8><meta name=viewport content=\"width=device-width,initial-scale=1\">\
         <title>{t}</title><link rel=\"manifest\" href=\"/manifest.webmanifest\">\
         <link rel=\"icon\" href=\"/icon.svg\" type=\"image/svg+xml\">\
         <meta name=\"theme-color\" content=\"#6a43b0\">\
         <meta name=\"apple-mobile-web-app-capable\" content=\"yes\">\
         <meta name=\"apple-mobile-web-app-title\" content=\"Ka\">\
         <script src=\"/static/ui.js\"></script><style>\
         :root{{--bg:#fbf8f3;--fg:#201e1c;--muted:#5d5954;--border:#e7e2dc;--border-strong:#d3cfc8;--surface:#fff;--accent:#6a43b0;--accent-fg:#fbf8f3;--accent-soft:#ebe4f7;--bad:#b12532;--bad-soft:#fcecee;--shadow:0 1px 2px rgba(17,16,14,.05),0 8px 24px rgba(17,16,14,.06)}}\
         @media(prefers-color-scheme:dark){{:root:not([data-theme=\"light\"]){{--bg:#171615;--fg:#e3e0dc;--muted:#a7a29c;--border:#272523;--border-strong:#3c3935;--surface:#1f1e1c;--accent:#c0a3ff;--accent-fg:#141312;--accent-soft:#2b2636;--bad:#fe8589;--bad-soft:#2d1a1c;--shadow:0 1px 2px rgba(9,8,7,.45),0 8px 24px rgba(9,8,7,.4)}}}}\
         :root[data-theme=\"dark\"]{{--bg:#171615;--fg:#e3e0dc;--muted:#a7a29c;--border:#272523;--border-strong:#3c3935;--surface:#1f1e1c;--accent:#c0a3ff;--accent-fg:#141312;--accent-soft:#2b2636;--bad:#fe8589;--bad-soft:#2d1a1c;--shadow:0 1px 2px rgba(9,8,7,.45),0 8px 24px rgba(9,8,7,.4)}}\
         body{{font:15px/1.5 system-ui,-apple-system,'Segoe UI',sans-serif;background:var(--bg);color:var(--fg);margin:0;display:grid;place-items:center;min-height:100vh}}\
         .card{{background:var(--surface);border:1px solid var(--border);border-radius:14px;padding:1.6rem 1.8rem;width:min(420px,92vw);box-shadow:var(--shadow)}}\
         h1{{font-size:1.25rem;margin:0 0 .2rem}} p.sub{{color:var(--muted);margin:.1rem 0 1rem;font-size:.9rem}}\
         label{{display:block;margin:.7rem 0}} label span{{display:block;font-size:.8rem;color:var(--muted);margin-bottom:.2rem}}\
         input{{width:100%;font:inherit;color:var(--fg);background:var(--surface);padding:.5rem .6rem;border:1px solid var(--border-strong);border-radius:8px;box-sizing:border-box}}\
         input:focus{{border-color:var(--accent);outline:none;box-shadow:0 0 0 3px var(--accent-soft)}}\
         :focus-visible{{outline:2px solid var(--accent);outline-offset:2px}}\
         button{{font:inherit;width:100%;margin-top:1rem;padding:.55rem;border:0;border-radius:8px;background:var(--accent);color:var(--accent-fg);cursor:pointer}}\
         .flash{{border-left:3px solid var(--bad);background:var(--bad-soft);padding:.5rem .7rem;border-radius:8px;margin:.4rem 0;font-size:.9rem}}\
         a{{color:var(--accent)}} small{{color:var(--muted)}}</style></head><body><div class=card>\
         <h1>{t}</h1><p class=sub>{s}</p>{body}</div></body></html>",
        t = escape_html(title),
        s = escape_html(subtitle),
    ))
}

/// `GET /login`.
pub fn login_page(error: Option<&str>) -> Response {
    let flash = error.map(|e| flash("bad", e)).unwrap_or_default();
    page(
        "Sign in",
        "Your account on this ka-agent. No account yet? An admin sends an invite code.",
        format!(
            "{flash}<form method=post action=/login>\
             <label><span>username</span><input name=username autocomplete=username autofocus required></label>\
             <label><span>password</span><input name=password type=password autocomplete=current-password required></label>\
             <button>Sign in</button></form>\
             <p><small>Have an invite code? <a href=\"/invite\">Create your account</a>.</small></p>"
        ),
    )
}

/// `GET /invite`.
pub fn invite_page(error: Option<&str>) -> Response {
    let flash = error.map(|e| flash("bad", e)).unwrap_or_default();
    page(
        "Create your account",
        "Paste the invite code an admin gave you, choose a username and a password.",
        format!(
            "{flash}<form method=post action=/invite>\
             <label><span>invite code</span><input name=code autocomplete=off required></label>\
             <label><span>username</span><input name=username autocomplete=username required></label>\
             <label><span>password (8+ characters)</span><input name=password type=password autocomplete=new-password required></label>\
             <button>Create account</button></form>\
             <p><small>Already have an account? <a href=\"/login\">Sign in</a>.</small></p>"
        ),
    )
}

fn admin_page(title: &str, subtitle: &str, active: &str, body: String) -> Response {
    // Reuse the panel's chrome so the account pages look like the rest.
    crate::pages::admin_shell(active, title, subtitle, body)
}

/// `GET /users`.
pub fn users(ctx: &ops::OpCtx, msg: Option<&str>) -> Response {
    let report = ops::users(ctx);
    let mut rows = String::new();
    for u in &report.users {
        let mut memberships = String::new();
        for g in &report.groups {
            let checked = if u.groups.contains(g) { " checked" } else { "" };
            memberships.push_str(&format!(
                "<label class=small><input type=checkbox name=groups value=\"{}\"{checked}> {}</label> ",
                escape_html(g),
                escape_html(g)
            ));
        }
        let quota = u
            .quota_daily_usd
            .map(|q| format!("${q:.2}"))
            .unwrap_or_else(|| "role/profile".into());
        let state = if u.disabled {
            "<span class=\"bad\">disabled</span>"
        } else {
            "<span class=\"ok\">active</span>"
        };
        let identity_count = u.identity_count;
        rows.push_str(&format!(
            "<tr><td><code>{name}</code><div class=\"small muted\">{display}</div></td>\
             <td>{role}</td><td>{state}</td><td>{identities}</td><td class=nowrap>{quota}</td>\
             <td><form method=post action=/users/save style=display:inline>\
             <input type=hidden name=username value=\"{name}\">\
             <input name=role value=\"{role}\" size=10>\
             <input name=quota value=\"{quota_raw}\" size=6 placeholder=\"usd\">\
             <div>{memberships}</div>\
             <button class=sm>save</button></form></td>\
             <td class=actions nowrap>\
             {toggle}\
             <form method=post action=/users/reset style=display:inline><input type=hidden name=username value=\"{name}\"><button class=sm>reset password</button></form>\
             <form method=post action=/users/export style=display:inline><input type=hidden name=username value=\"{name}\"><button class=sm>export</button></form>\
             <form method=post action=/users/purge style=display:inline><input type=hidden name=username value=\"{name}\"><input name=confirm placeholder=\"type name\" size=8><button class=\"sm danger\">purge</button></form>\
             </td></tr>",
            name = escape_html(&u.username),
            display = escape_html(&u.display_name),
            role = escape_html(&u.role),
            state = state,
            identities = identity_count,
            quota = escape_html(&quota),
            quota_raw = u.quota_daily_usd.map(|q| format!("{q}")).unwrap_or_default(),
            memberships = if memberships.is_empty() {
                "<span class=small muted>no groups</span>".to_string()
            } else {
                memberships
            },
            toggle = if u.disabled {
                format!("<form method=post action=/users/enable style=display:inline><input type=hidden name=username value=\"{}\"><button class=sm>enable</button></form>", escape_html(&u.username))
            } else {
                format!("<form method=post action=/users/disable style=display:inline><input type=hidden name=username value=\"{}\"><button class=sm>disable</button></form>", escape_html(&u.username))
            },
        ));
    }
    if rows.is_empty() {
        rows.push_str("<tr><td colspan=7 class=muted>no accounts yet</td></tr>");
    }
    let flash_line = msg.map(|m| flash("ok", m)).unwrap_or_default();
    let mut invite_rows = String::new();
    for i in &report.invites {
        let used = if i.used { "used" } else { "open" };
        // Shown in the operator's zone, like every other time on the panel.
        let when = ops::local_timestamp(&ctx.runtime, i.expires_ms);
        invite_rows.push_str(&format!(
            "<tr><td>{used}</td><td>{role}</td><td>{groups}</td><td>{when}</td></tr>",
            used = used,
            role = escape_html(&i.role),
            groups = escape_html(&i.groups.join(", ")),
            when = escape_html(&when),
        ));
    }
    if invite_rows.is_empty() {
        invite_rows.push_str("<tr><td colspan=4 class=muted>no invites</td></tr>");
    }
    admin_page(
        "Users",
        "Accounts, roles, groups and quotas. Disabling pauses everything; purge deletes the data trees (export first).",
        "/users",
        format!(
            "{flash_line}\
             <div class=card><h3>Mint an invite</h3>\
             <form method=post action=/users/invite class=formrow>\
             <label class=field><span>role</span><input name=role value=member size=10></label>\
             <label class=field><span>groups</span><input name=groups placeholder=\"dev, ops\" size=18></label>\
             <button class=primary>create code</button></form>\
             <p class=small muted>The code is shown once; the person redeems it at <code>/invite</code> choosing their username and password (24 h).</p></div>\
             <div class=tablewrap><table><thead><tr><th>user</th><th>role</th><th>state</th><th>identities</th><th>quota</th><th>edit</th><th>actions</th></tr></thead><tbody>{rows}</tbody></table></div>\
             <h2>Invites</h2><div class=tablewrap><table><thead><tr><th>state</th><th>role</th><th>groups</th><th>expires</th></tr></thead><tbody>{invite_rows}</tbody></table></div>"
        ),
    )
}

/// `POST /users/invite`: mint a code and show it once.
pub fn users_invite(ctx: &ops::OpCtx, body: &[u8]) -> Response {
    let form = Form::parse(body);
    let made = match ops::invite(ctx, form.get("role"), &form.list("groups")) {
        Ok(made) => made,
        Err(e) => return admin_page("Users", "", "/users", flash("bad", &e)),
    };
    let role = made.role.as_str();
    let groups = made.groups;
    let code = made.code;
    admin_page(
        "Invite code",
        "Show this once. The person opens /invite, pastes it, and chooses a username and password.",
        "/users",
        format!(
            "<div class=card><p>Role <b>{}</b> · groups <b>{}</b> · valid 24 h</p>\
             <pre style=\"font-size:1.1rem\">{}</pre>\
             <p class=small muted>Link a channel identity afterwards: <code>ka-agent identity link telegram &lt;id&gt;</code></p>\
             <p><a href=\"/users\">back to users</a></p></div>",
            escape_html(role),
            escape_html(&if groups.is_empty() {
                "none".to_string()
            } else {
                groups.join(", ")
            }),
            escape_html(&code),
        ),
    )
}

/// `POST /users/save`: role, quota and group membership in one form.
pub fn users_save(ctx: &ops::OpCtx, body: &[u8]) -> Response {
    let form = Form::parse(body);
    match ops::user_edit(
        ctx,
        form.get("username"),
        form.get("role"),
        form.get("quota"),
        &form.all("groups"),
    ) {
        Ok(()) => users(ctx, Some("saved")),
        Err(e) => admin_page("Users", "", "/users", flash("bad", &e)),
    }
}

/// `POST /users/disable|enable` (offboarding, D10).
pub fn users_state(ctx: &ops::OpCtx, body: &[u8], disable: bool) -> Response {
    let form = Form::parse(body);
    match ops::user_state(ctx, form.get("username"), disable) {
        Ok(note) => admin_page("Users", "", "/users", flash("ok", &note)),
        Err(e) => admin_page("Users", "", "/users", flash("bad", &e)),
    }
}

/// `POST /users/reset`: clear the password and mint a new invite.
pub fn users_reset(ctx: &ops::OpCtx, body: &[u8]) -> Response {
    let form = Form::parse(body);
    let username = form.get("username").trim();
    let made = match ops::user_reset(ctx, username) {
        Ok(made) => made,
        Err(e) => return admin_page("Users", "", "/users", flash("bad", &e)),
    };
    let code = made.code;
    admin_page(
        "Password reset",
        "The old password and sessions are gone. Give this code to the person: it only sets a new password for this account.",
        "/users",
        format!(
            "<div class=card><p>reset code for <b>{name}</b> · valid 24 h · single use</p>\
             <pre style=\"font-size:1.1rem\">{code}</pre>\
             <p class=small muted>They open <code>/invite</code>, paste it, and choose a new password.</p>\
             <p><a href=\"/users\">back</a></p></div>",
            name = escape_html(username),
            code = escape_html(&code),
        ),
    )
}

/// `POST /users/export`.
pub fn users_export(ctx: &ops::OpCtx, body: &[u8]) -> Response {
    let form = Form::parse(body);
    match ops::user_export(ctx, form.get("username")) {
        Ok(path) => admin_page(
            "Export",
            "",
            "/users",
            flash("ok", &format!("exported to {path}")),
        ),
        Err(e) => admin_page("Export", "", "/users", flash("bad", &e)),
    }
}

/// `POST /users/purge`: delete the user's data trees (account stays).
pub fn users_purge(ctx: &ops::OpCtx, body: &[u8]) -> Response {
    let form = Form::parse(body);
    match ops::user_purge(ctx, form.get("username"), form.get("confirm")) {
        Ok(note) => admin_page("Purge", "", "/users", flash("ok", &note)),
        Err(e) => admin_page("Purge", "", "/users", flash("bad", &e)),
    }
}

/// `GET /groups`.
pub fn groups(ctx: &ops::OpCtx) -> Response {
    let groups = ops::groups(ctx);
    let mut rows = String::new();
    for g in &groups {
        let members = &g.members;
        let kbs = &g.kbs;
        rows.push_str(&format!(
            "<tr><td><code>{name}</code></td>\
             <td>{members}</td>\
             <td><form method=post action=/groups/save class=formrow>\
             <input type=hidden name=name value=\"{name}\">\
             <input name=models_allow value=\"{allow}\" placeholder=\"anthropic/*, openai/gpt*\" size=26>\
             <input name=models_default value=\"{default}\" placeholder=\"default model\" size=18>\
             <input name=members value=\"{member_list}\" placeholder=\"members\" size=16>\
             <button class=sm>save</button></form></td>\
             <td>{kbs}</td>\
             <td><form method=post action=/groups/delete><input type=hidden name=name value=\"{name}\"><button class=\"sm danger\">delete</button></form></td></tr>",
            name = escape_html(&g.name),
            members = escape_html(&members.join(", ")),
            member_list = escape_html(&members.join(",")),
            allow = escape_html(&g.models_allow.join(", ")),
            default = escape_html(g.models_default.as_deref().unwrap_or("")),
            kbs = escape_html(&kbs.join(", ")),
        ));
    }
    if rows.is_empty() {
        rows.push_str("<tr><td colspan=5 class=muted>no groups yet</td></tr>");
    }
    admin_page(
        "Groups",
        "Membership, model allowlists and default models. A group with no allowlist grants every catalog model.",
        "/groups",
        format!(
            "<div class=card><h3>New group</h3>\
             <form method=post action=/groups/save class=formrow>\
             <label class=field><span>name</span><input name=name placeholder=dev size=12></label>\
             <label class=field><span>models_allow</span><input name=models_allow placeholder=\"anthropic/*\" size=26></label>\
             <label class=field><span>models_default</span><input name=models_default placeholder=\"anthropic/claude\" size=18></label>\
             <button class=primary>create</button></form></div>\
             <div class=tablewrap><table><thead><tr><th>group</th><th>members</th><th>models</th><th>knowledge</th><th></th></tr></thead><tbody>{rows}</tbody></table></div>"
        ),
    )
}

/// `POST /groups/save`: upsert the policy and, when given, the members.
pub fn groups_save(ctx: &ops::OpCtx, body: &[u8]) -> Response {
    let form = Form::parse(body);
    // The members box is the group's whole membership: a name dropped from
    // it leaves the group, and an unknown name is reported, never skipped in
    // silence. A form without the box leaves membership alone.
    let members = form.has("members").then(|| form.list("members"));
    match ops::group_save(
        ctx,
        form.get("name"),
        &form.list("models_allow"),
        form.get("models_default"),
        members.as_deref(),
    ) {
        Ok(None) => admin_page("Groups", "", "/groups", flash("ok", "group saved")),
        Ok(Some(warning)) => admin_page(
            "Groups",
            "",
            "/groups",
            flash("bad", &format!("group saved, but {warning}")),
        ),
        Err(e) => admin_page("Groups", "", "/groups", flash("bad", &e)),
    }
}

/// `POST /groups/delete`.
pub fn groups_delete(ctx: &ops::OpCtx, body: &[u8]) -> Response {
    let form = Form::parse(body);
    let name = form.get("name").trim();
    match ops::group_delete(ctx, name) {
        Ok(true) => admin_page("Groups", "", "/groups", flash("ok", "group deleted")),
        Ok(false) => admin_page(
            "Groups",
            "",
            "/groups",
            flash("bad", &format!("no group named {name}")),
        ),
        Err(e) => admin_page("Groups", "", "/groups", flash("bad", &e)),
    }
}

/// `GET /kb`: knowledge bases with access, documents and the upload form.
pub fn kb_page(ctx: &ops::OpCtx) -> Response {
    let kbs = ops::knowledge(ctx);
    let mut cards = String::new();
    for kb in &kbs {
        let mut doc_rows = String::new();
        for d in &kb.docs {
            doc_rows.push_str(&format!(
                "<tr><td><code>{path}</code></td><td>{title}</td><td>{bytes}B</td><td>{source}</td>\
                 <td><form method=post action=/kb/rm><input type=hidden name=kb value=\"{kb}\"><input type=hidden name=path value=\"{path}\"><button class=\"sm danger\">remove</button></form></td></tr>",
                path = escape_html(&d.path),
                title = escape_html(&d.title),
                bytes = d.bytes,
                source = escape_html(&d.source),
                kb = escape_html(&kb.name),
            ));
        }
        if doc_rows.is_empty() {
            doc_rows.push_str("<tr><td colspan=5 class=muted>no documents</td></tr>");
        }
        cards.push_str(&format!(
            "<div class=card><div class=cardhead><h3>{display} <code>{name}</code></h3><span class=small muted>owner {owner}</span></div>\
             <form method=post action=/kb/access class=formrow><input type=hidden name=kb value=\"{name}\">\
             <label class=field><span>access groups</span><input name=groups value=\"{access}\" size=28></label>\
             <button class=sm>save access</button></form>\
             <form method=post action=/kb/{name}/docs>\
             <div class=formrow>\
             <label class=field><span>document title</span><input name=title placeholder=\"Q3 plan\" size=20></label>\
             <label class=field><span>path</span><input name=path placeholder=\"plan/q3.md\" size=22></label>\
             </div>\
             <label class=field><span>content (.md .txt .csv .json, ≤10 MiB)</span><textarea name=content rows=6 placeholder=\"paste the document text\"></textarea></label>\
             <button class=sm primary>upload</button></form>\
             <div class=tablewrap><table><thead><tr><th>path</th><th>title</th><th>size</th><th>source</th><th></th></tr></thead><tbody>{doc_rows}</tbody></table></div>\
             <form method=post action=/kb/rm><input type=hidden name=kb value=\"{name}\"><button class=\"sm danger\">delete knowledge base</button></form></div>",
            display = escape_html(&kb.display_name),
            name = escape_html(&kb.name),
            owner = escape_html(&kb.owner),
            access = escape_html(&kb.access.join(", ")),
        ));
    }
    if cards.is_empty() {
        cards.push_str("<div class=empty>no knowledge bases yet</div>");
    }
    admin_page(
        "Knowledge",
        "Documents grouped per knowledge base, readable by the listed groups (no per-document ACLs — the KB is the unit of sharing).",
        "/kb",
        format!(
            "<div class=card><h3>New knowledge base</h3>\
             <form method=post action=/kb/create class=formrow>\
             <label class=field><span>name</span><input name=name placeholder=handbook size=14></label>\
             <label class=field><span>display name</span><input name=display_name placeholder=\"Team handbook\" size=22></label>\
             <label class=field><span>groups</span><input name=groups placeholder=\"dev, ops\" size=20></label>\
             <button class=primary>create</button></form></div>{cards}"
        ),
    )
}

/// `POST /kb/create`.
pub fn kb_create(ctx: &ops::OpCtx, body: &[u8]) -> Response {
    let form = Form::parse(body);
    match ops::kb_create(
        ctx,
        form.get("name"),
        form.get("display_name"),
        &form.list("groups"),
    ) {
        Ok(()) => admin_page(
            "Knowledge",
            "",
            "/kb",
            flash("ok", "knowledge base created"),
        ),
        Err(e) => admin_page("Knowledge", "", "/kb", flash("bad", &e)),
    }
}

/// `POST /kb/access`.
pub fn kb_access(ctx: &ops::OpCtx, body: &[u8]) -> Response {
    let form = Form::parse(body);
    ops::kb_access(ctx, form.get("kb"), &form.list("groups"));
    admin_page("Knowledge", "", "/kb", flash("ok", "access saved"))
}

/// `POST /kb/rm` (with a path: one document; without: the whole KB).
pub fn kb_rm(ctx: &ops::OpCtx, body: &[u8]) -> Response {
    let form = Form::parse(body);
    match ops::kb_remove(ctx, form.get("kb"), form.get("path")) {
        Ok(ops::KbRemoval::Kb) => admin_page(
            "Knowledge",
            "",
            "/kb",
            flash("ok", "knowledge base deleted"),
        ),
        Ok(ops::KbRemoval::Doc) => {
            admin_page("Knowledge", "", "/kb", flash("ok", "document removed"))
        }
        Err(e) => admin_page("Knowledge", "", "/kb", flash("bad", &e)),
    }
}

/// `POST /kb/<name>/docs`: one document. Two shapes: a form (`path`,
/// `title`, `content` — the panel's textarea) or a raw body with the
/// `X-Ka-Filename` header (the CLI/JS upload path).
pub fn kb_upload(
    ctx: &ops::OpCtx,
    kb: &str,
    body: &[u8],
    raw_name: Option<&str>,
    raw_title: Option<&str>,
) -> Response {
    let form = Form::parse(body);
    let (content, path, title) = match raw_name {
        Some(name) if !name.trim().is_empty() => {
            let Ok(text) = std::str::from_utf8(body) else {
                return admin_page(
                    "Knowledge",
                    "",
                    "/kb",
                    flash(
                        "bad",
                        "the document is not UTF-8 text (PDF/binary is not supported yet)",
                    ),
                );
            };
            (text, name.trim(), raw_title.unwrap_or(name).trim())
        }
        _ => (
            form.get("content"),
            form.get("path").trim(),
            form.get("title").trim(),
        ),
    };
    match ops::kb_put(ctx, kb, path, title, content) {
        Ok(()) => admin_page("Knowledge", "", "/kb", flash("ok", "document indexed")),
        Err(e) => admin_page("Knowledge", "", "/kb", flash("bad", &e)),
    }
}

/// `GET /agents`: the shared agents this user can see, with their level.
pub fn agents(ctx: &ops::OpCtx) -> Response {
    let views = ops::agents(ctx);
    let mut cards = String::new();
    for a in &views {
        let grants = &a.grants;
        let can_edit = a.can_edit;
        let manage = if a.can_delete {
            format!(
                "<form method=post action=/agents/rm style=display:inline>\
                 <input type=hidden name=name value=\"{name}\"><button class=\"sm danger\">delete</button></form>",
                name = escape_html(&a.name)
            )
        } else {
            String::new()
        };
        cards.push_str(&format!(
            "<div class=card><div class=cardhead><h3>{name}</h3><span class=\"chip\"><b>{level}</b></span></div>\
             <p class=small muted>owner {owner} · model {model} · skills [{skills}] · knowledge [{kbs}]</p>\
             <pre>{persona}</pre>\
             <p class=small>groups: {grants}</p>\
             {edit}\
             <p class=small><code>/agent {name}</code> in a chat runs your conversation as this agent.</p>\
             {manage}</div>",
            name = escape_html(&a.name),
            level = escape_html(&a.level),
            owner = escape_html(&a.owner),
            model = escape_html(a.model.as_deref().unwrap_or("user default")),
            skills = escape_html(&a.skills.join(",")),
            kbs = escape_html(&a.kbs.join(",")),
            persona = escape_html(&a.persona),
            grants = escape_html(&grants.join(", ")),
            edit = if can_edit {
                format!(
                    "<form method=post action=/agents/save>\
                     <input type=hidden name=name value=\"{name}\">\
                     <label class=field><span>persona</span><textarea name=persona rows=4>{persona}</textarea></label>\
                     <div class=formrow>\
                     <label class=field><span>model</span><input name=model value=\"{model_raw}\" size=24></label>\
                     <label class=field><span>skills</span><input name=skills value=\"{skills}\" size=20></label>\
                     <label class=field><span>knowledge bases</span><input name=kbs value=\"{kbs}\" size=20></label>\
                     <button class=sm>save</button></div></form>",
                    name = escape_html(&a.name),
                    persona = escape_html(&a.persona),
                    model_raw = escape_html(a.model.as_deref().unwrap_or("")),
                    skills = escape_html(&a.skills.join(",")),
                    kbs = escape_html(&a.kbs.join(",")),
                )
            } else {
                String::new()
            },
        ));
    }
    if cards.is_empty() {
        cards.push_str("<div class=empty>no shared agents you can see yet</div>");
    }
    admin_page(
        "Shared agents",
        "A definition several people can chat with: persona, skills, knowledge and model. Run state stays per person.",
        "/agents",
        format!(
            "<div class=card><h3>New agent</h3>\
             <form method=post action=/agents/create>\
             <div class=formrow>\
             <label class=field><span>name</span><input name=name placeholder=reviewer size=14></label>\
             <label class=field><span>model</span><input name=model placeholder=\"anthropic/claude\" size=22></label>\
             <label class=field><span>skills</span><input name=skills placeholder=\"review\" size=18></label>\
             <label class=field><span>knowledge bases</span><input name=kbs placeholder=handbook size=18></label>\
             </div>\
             <label class=field><span>persona</span><textarea name=persona rows=4 placeholder=\"You review changes and cite the handbook.\"></textarea></label>\
             <label class=field><span>share with group (viewer | editor | owner)</span><input name=group placeholder=dev size=12></label>\
             <button class=primary>create</button></form></div>{cards}"
        ),
    )
}

/// `POST /agents/create`.
pub fn agents_create(ctx: &ops::OpCtx, body: &[u8]) -> Response {
    let form = Form::parse(body);
    match ops::agent_create(
        ctx,
        form.get("name"),
        form.get("persona"),
        form.get("model"),
        &form.list("skills"),
        &form.list("kbs"),
        form.get("group"),
    ) {
        Ok(()) => admin_page("Shared agents", "", "/agents", flash("ok", "agent created")),
        Err(e) => admin_page("Shared agents", "", "/agents", flash("bad", &e)),
    }
}

/// `POST /agents/save` (editor or owner).
pub fn agents_save(ctx: &ops::OpCtx, body: &[u8]) -> Response {
    let form = Form::parse(body);
    match ops::agent_save(
        ctx,
        form.get("name"),
        form.get("persona"),
        form.get("model"),
        &form.list("skills"),
        &form.list("kbs"),
    ) {
        Ok(()) => admin_page("Shared agents", "", "/agents", flash("ok", "agent saved")),
        Err(e) => admin_page("Shared agents", "", "/agents", flash("bad", &e)),
    }
}

/// `POST /agents/rm` (owner only; the owner account is the admin or the
/// creator).
pub fn agents_rm(ctx: &ops::OpCtx, body: &[u8]) -> Response {
    let form = Form::parse(body);
    match ops::agent_delete(ctx, form.get("name")) {
        Ok(()) => admin_page("Shared agents", "", "/agents", flash("ok", "agent deleted")),
        Err(e) => admin_page("Shared agents", "", "/agents", flash("bad", &e)),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use ka_agent_runtime::{Envelope, Paths, Runtime, surface::Surface};
    use ka_agent_store::{MemoryIndexRow, MemoryVectorRow, Store};
    use std::sync::Arc;

    struct Noop;

    impl Surface for Noop {
        fn emit(&self, _env: &Envelope) {}
    }

    #[test]
    fn purge_deletes_derived_memory_rows() {
        let root = std::env::temp_dir().join(format!(
            "ka-web-purge-{}-{}",
            std::process::id(),
            ka_agent_core::now_ms()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let paths = Paths::new(root.clone());
        paths.ensure_dirs().unwrap();
        paths.ensure_user_dirs("ana").unwrap();
        let store = Arc::new(Store::open(&root.join("state.db")).unwrap());
        store
            .replace_memory_fts_for_user(
                "ana",
                &[MemoryIndexRow {
                    id: "mem_web".into(),
                    file: "facts.md".into(),
                    text: "ana fact".into(),
                    source: "operator".into(),
                    keywords: String::new(),
                    accepted_ms: 1,
                    valid_until: None,
                }],
            )
            .unwrap();
        store
            .replace_memory_vectors_for_user(
                "ana",
                "test-model",
                2,
                &[MemoryVectorRow {
                    ref_id: "mem_web".into(),
                    scope: None,
                    vec: vec![1.0, 0.0],
                    updated_ms: 1,
                }],
            )
            .unwrap();
        let cfg = ka_agent_core::DaemonConfig {
            workspace: root.join("ws"),
            ..ka_agent_core::DaemonConfig::default()
        };
        let rt = Runtime::new(
            cfg,
            paths,
            Arc::clone(&store),
            ka_agent_port::WorkerPort::default(),
            Arc::new(Noop) as Arc<dyn Surface>,
        )
        .unwrap();

        let ctx = ops::OpCtx::new(
            rt,
            Arc::clone(&store),
            Arc::new(ka_agent_runtime::EventBus::new()),
        );
        let resp = users_purge(&ctx, b"username=ana&confirm=ana");
        assert_eq!(resp.status, 200, "{}", resp.body);
        assert_eq!(store.count_memory_fts_for_user("ana").unwrap(), 0);
        assert_eq!(store.count_memory_vectors_for_user("ana").unwrap(), 0);
        let _ = std::fs::remove_dir_all(&root);
    }
}
