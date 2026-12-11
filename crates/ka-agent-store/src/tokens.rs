//! App tokens (stage 3): a per-user credential for a program that is not a
//! browser. Only the SHA-256 of the secret is stored, like a web session; the
//! row keeps the short `token_id` the CLI lists and revokes by.
//!
//! The account's role is not copied into the row: it is read from `users` with
//! every lookup, so a demotion applies to the token's next request, and a
//! revoked token or a disabled account answers `usable() == false` rather
//! than vanishing (the transport says why it is refused, without an oracle).

use super::*;

/// One app token row — never the secret, which only its holder has.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApiTokenRow {
    pub token_hash: String,
    pub token_id: String,
    pub username: String,
    pub label: String,
    pub created_ms: i64,
    pub last_used_ms: Option<i64>,
    pub revoked_ms: Option<i64>,
}

/// Who a presented token acts for, and why it may not act.
#[derive(Debug, Clone, PartialEq)]
pub struct ApiTokenUser {
    pub token_id: String,
    pub username: String,
    /// The account's role, read with the token on every request.
    pub role: String,
    pub disabled: bool,
    pub revoked: bool,
}

impl ApiTokenUser {
    /// Whether the token may act right now.
    pub fn usable(&self) -> bool {
        !self.disabled && !self.revoked
    }
}

fn row_to_api_token(r: &rusqlite::Row<'_>) -> rusqlite::Result<ApiTokenRow> {
    Ok(ApiTokenRow {
        token_hash: r.get(0)?,
        token_id: r.get(1)?,
        username: r.get(2)?,
        label: r.get(3)?,
        created_ms: r.get(4)?,
        last_used_ms: r.get(5)?,
        revoked_ms: r.get(6)?,
    })
}

const API_TOKEN_COLS: &str =
    "token_hash, token_id, username, label, created_ms, last_used_ms, revoked_ms";

impl Store {
    pub fn insert_api_token(&self, row: &ApiTokenRow) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "INSERT INTO api_tokens(token_hash, token_id, username, label, created_ms, \
             last_used_ms, revoked_ms) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                row.token_hash,
                row.token_id,
                row.username,
                row.label,
                row.created_ms,
                row.last_used_ms,
                row.revoked_ms
            ],
        )?;
        Ok(())
    }

    /// The account behind a presented token hash, its role read fresh from the
    /// user row. `None` = no such token; a revoked token or a disabled
    /// account is returned marked, so the caller can refuse it the same way.
    pub fn api_token_user(&self, token_hash: &str) -> Result<Option<ApiTokenUser>> {
        let conn = self.lock();
        conn.query_row(
            "SELECT t.token_id, t.username, u.role, u.disabled, \
                    COALESCE(t.revoked_ms, 0) != 0 \
             FROM api_tokens t JOIN users u ON u.username = t.username \
             WHERE t.token_hash = ?1",
            params![token_hash],
            |r| {
                Ok(ApiTokenUser {
                    token_id: r.get(0)?,
                    username: r.get(1)?,
                    role: r.get(2)?,
                    disabled: r.get::<_, i64>(3)? != 0,
                    revoked: r.get::<_, i64>(4)? != 0,
                })
            },
        )
        .optional()
        .map_err(StoreError::from)
    }

    /// Record that a token was presented (the list shows when it last worked).
    pub fn touch_api_token(&self, token_hash: &str, now_ms: i64) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE api_tokens SET last_used_ms = ?2 WHERE token_hash = ?1",
            params![token_hash, now_ms],
        )?;
        Ok(())
    }

    /// Every token, or one account's, oldest first.
    pub fn list_api_tokens(&self, username: Option<&str>) -> Result<Vec<ApiTokenRow>> {
        let conn = self.lock();
        let sql = format!(
            "SELECT {API_TOKEN_COLS} FROM api_tokens {} ORDER BY username, created_ms",
            if username.is_some() {
                "WHERE username = ?1"
            } else {
                ""
            }
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = match username {
            Some(name) => stmt.query_map(params![name], row_to_api_token)?,
            None => stmt.query_map([], row_to_api_token)?,
        };
        collect_rows(rows)
    }

    /// Revoke one token by its id (`tok_ab12cd34`; the bare hex part or a
    /// unique prefix of either is enough). The row stays: the list still
    /// says when it was revoked.
    pub fn revoke_api_token(&self, id: &str) -> Result<ApiTokenRow> {
        let rows = self.list_api_tokens(None)?;
        let bare = |row: &ApiTokenRow| {
            row.token_id
                .strip_prefix("tok_")
                .unwrap_or(&row.token_id)
                .to_string()
        };
        let exact: Vec<&ApiTokenRow> = rows
            .iter()
            .filter(|r| r.token_id == id || bare(r) == id)
            .collect();
        let found: Vec<&ApiTokenRow> = if exact.is_empty() {
            rows.iter()
                .filter(|r| r.token_id.starts_with(id) || bare(r).starts_with(id))
                .collect()
        } else {
            exact
        };
        let now = ka_agent_core::now_ms();
        match found.as_slice() {
            [] => Err(StoreError::NotFound(format!("token {id:?}"))),
            [one] if one.revoked_ms.is_some() => Err(StoreError::Refused(format!(
                "token {} is already revoked",
                one.token_id
            ))),
            [one] => {
                let conn = self.lock();
                conn.execute(
                    "UPDATE api_tokens SET revoked_ms = ?2 WHERE token_id = ?1",
                    params![one.token_id, now],
                )?;
                let mut revoked = (*one).clone();
                revoked.revoked_ms = Some(now);
                Ok(revoked)
            }
            many => Err(StoreError::Refused(format!(
                "{id:?} matches {} tokens — use more of the id",
                many.len()
            ))),
        }
    }
}
