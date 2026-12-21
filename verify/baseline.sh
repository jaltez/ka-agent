#!/usr/bin/env bash
# Read-only baseline of the real ka-agent instance on this machine.
#
#   verify/baseline.sh [evidence-dir]
#
# Collects what the verification starts from — service state, effective
# config (secrets redacted), the store as the binary sees it (immutable
# reads only: nothing is created in the data root, not even -wal/-shm),
# offsets, approvals, the queue, the journal, the lock dir — into
# <evidence-dir>/baseline/. Every command here only reads.
set -u
OUT="${1:-/tmp/ka-verify/baseline-$(date +%Y%m%d-%H%M%S)}"
mkdir -p "$OUT"
BASE="${KA_AGENT_HOME:-$HOME/.ka-agent}"
DATA="${KA_AGENT_DATA_DIR:-$BASE/profiles/default}"
CFG="${KA_AGENT_CONFIG:-$BASE/config.toml}"
BIN="${KA_VERIFY_BIN:-/root/.local/bin/ka-agent}"
redact() { sed -E 's/[0-9]{6,12}:[A-Za-z0-9_-]{20,}/<REDACTED_BOT_TOKEN>/g; s/^((token|secret|key|password)[A-Za-z_]*[[:space:]]*=[[:space:]]*").*/\1<REDACTED>"/I'; }
q() { sqlite3 "file:$DATA/state.db?immutable=1" "$1" 2>&1; }

{
  echo "# ka-agent baseline · $(date --iso-8601=seconds)"
  echo "bin: $BIN"; echo "base: $BASE"; echo "data: $DATA"; echo "config: $CFG"
} > "$OUT/summary.txt"

# --- service
systemctl --user cat ka-agent.service ka-agent-backup.service ka-agent-backup.timer 2>&1 > "$OUT/systemd-units.txt"
systemctl --user status ka-agent.service ka-agent-backup.service --no-pager -l 2>&1 | head -60 > "$OUT/systemd-status.txt"
systemctl --user is-active ka-agent.service ka-agent-backup.service ka-agent-backup.timer > "$OUT/systemd-active.txt" 2>&1
systemctl --user show ka-agent.service -p NRestarts -p ActiveState -p SubState -p Result -p ExecMainStatus -p ActiveEnterTimestamp -p InactiveEnterTimestamp >> "$OUT/systemd-status.txt" 2>&1
journalctl _SYSTEMD_USER_UNIT=ka-agent.service _SYSTEMD_USER_UNIT=ka-agent-backup.service --no-pager -o short-iso -n 400 2>&1 \
  | sed -E 's/[0-9]{6,12}:[A-Za-z0-9_-]{20,}/<REDACTED_BOT_TOKEN>/g' > "$OUT/journal.txt"

# --- binary + config
{ stat -c '%n mtime=%y ctime=%z owner=%U:%G mode=%a size=%s' "$BIN"; file "$BIN"; "$BIN" --version 2>&1; sha256sum "$BIN"; } > "$OUT/binary.txt" 2>&1
redact < "$CFG" > "$OUT/config.effective.redacted.toml"
for p in "$BASE" "$DATA"; do
  find "$p" -maxdepth 2 -not -path '*/backups/*' -not -path '*/.git/*' -printf '%M %u %TY-%Tm-%Td %p\n' 2>/dev/null
done > "$OUT/tree-depth2.txt"
du -sh "$DATA"/* 2>/dev/null > "$OUT/du.txt"

# --- store (immutable reads: no -wal/-shm is created)
{
  echo "user_version: $(q 'PRAGMA user_version;')"
  echo "header journal mode bytes (18,19): $(od -A n -t u1 -j 18 -N 2 "$DATA/state.db")"
  ls -la --time-style=full-iso "$DATA"/state.db*
  echo; echo "## tables and row counts"
  for t in $(q "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name"); do
    printf '%-22s %s\n' "$t" "$(q "SELECT count(*) FROM \"$t\"")"
  done
  echo; echo "## meta (operational keys)"
  q "SELECT key, substr(value,1,160) FROM meta WHERE key NOT LIKE 'turnctx:%' ORDER BY key"
  echo; echo "## identities / users / grant rules / roles"
  q "SELECT 'identity', channel, address, via, role, username FROM identities"
  q "SELECT 'user', username, role, disabled, pw_hash IS NOT NULL FROM users"
  q "SELECT 'grant_rule', subject, kind, pattern, mode FROM grant_rules"
  echo; echo "## offsets"
  q "SELECT 'telegram.offset', value FROM meta WHERE key='telegram.offset'"
  q "SELECT 'telegram.chat_id', value FROM meta WHERE key='telegram.chat_id'"
  echo; echo "## approvals by status"
  q "SELECT status, count(*), datetime(max(created_ms)/1000,'unixepoch','localtime') FROM approvals GROUP BY status"
  q "SELECT 'pending', substr(id,1,8), datetime(expires_at_ms/1000,'unixepoch','localtime'), substr(kind_json,1,120) FROM approvals WHERE status='pending'"
  echo; echo "## queue (unturned = will be processed on the next start)"
  q "SELECT (turned IS NULL) AS unturned, source, count(*), datetime(min(enqueued_ms)/1000,'unixepoch','localtime'), datetime(max(enqueued_ms)/1000,'unixepoch','localtime') FROM queue GROUP BY 1,2"
  q "SELECT substr(id,1,8), source, substr(replace(text, char(10), ' '),1,100) FROM queue WHERE turned IS NULL ORDER BY enqueued_ms"
  echo; echo "## outbox by status"
  q "SELECT status, count(*), sum(channel_message_id IS NULL) FROM outbox GROUP BY status"
  echo; echo "## turns by status / sessions"
  q "SELECT status, stop, count(*), datetime(max(created_ms)/1000,'unixepoch','localtime') FROM turns GROUP BY 1,2"
  q "SELECT substr(id,1,20), status, role, username, private, archived, strand_id IS NOT NULL, strand_path IS NOT NULL, datetime(updated_ms/1000,'unixepoch','localtime') FROM sessions"
  echo; echo "## audit (last 15) + chain shape"
  q "SELECT seq, datetime(at_ms/1000,'unixepoch','localtime'), actor, action, substr(subject,1,30), substr(detail,1,80) FROM audit ORDER BY seq DESC LIMIT 15"
  q "SELECT 'max_seq', max(seq), 'rows', count(*) FROM audit"
} > "$OUT/store.txt" 2>&1

# --- locks (one file per distinct token ever seen; never deleted)
{
  echo "locks dir: $BASE/locks"
  echo "files: $(ls "$BASE/locks" 2>/dev/null | wc -l)"
  ls "$BASE/locks" 2>/dev/null | sed -E 's/-.*//' | sort | uniq -c
  echo "by month:"; ls -l --time-style=+%Y-%m "$BASE/locks" 2>/dev/null | awk 'NR>1{print $6}' | sort | uniq -c
  echo "oldest/newest:"; ls -lt --time-style=long-iso "$BASE/locks" 2>/dev/null | sed -n '2p;$p'
} > "$OUT/locks.txt" 2>&1

# --- engine/user-visible files
{ ls -la "$DATA/workspace/attachments" "$DATA/attachments" "$DATA/notes" "$DATA/logs" 2>&1; } > "$OUT/files.txt"
echo "baseline written to $OUT"
