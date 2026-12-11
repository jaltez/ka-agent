-- App tokens (stage 3): a per-user credential for a program that is not a
-- browser — a desktop shell, a phone app, a script. Only the SHA-256 of the
-- secret is stored, like a web session; `token_id` is the short name the
-- CLI lists and revokes by, and `revoked_ms` keeps the row (and its history)
-- after the secret stops working.
CREATE TABLE api_tokens (
    token_hash   TEXT PRIMARY KEY,
    token_id     TEXT NOT NULL UNIQUE,
    username     TEXT NOT NULL REFERENCES users(username),
    label        TEXT NOT NULL DEFAULT '',
    created_ms   INTEGER NOT NULL,
    last_used_ms INTEGER,
    revoked_ms   INTEGER
);
CREATE INDEX idx_api_tokens_user ON api_tokens(username);
