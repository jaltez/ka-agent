//! Append-only audit log with a SHA-256 hash chain.
//! Split from lib.rs (moves only).

use super::*;
use ka_agent_core::audit::AuditChain;
use sha2::{Digest, Sha256};

/// Canonical audit serialization target. Field order below IS the canonical
/// form; see [`Store::append_audit`].
#[derive(Serialize)]
struct AuditPayload<'a> {
    seq: i64,
    at_ms: i64,
    actor: &'a str,
    action: &'a str,
    subject: &'a str,
    detail: Option<&'a str>,
}

fn audit_hash(prev_hash: &str, canonical_json: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(prev_hash.as_bytes());
    hasher.update(canonical_json.as_bytes());
    hex(&hasher.finalize())
}

fn hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0xf) as usize] as char);
    }
    out
}

/// The chain as last verified, with the hash of its last record (empty
/// for a broken chain or an empty log): what the next append must link to.
pub(crate) type Verified = (AuditChain, String);

impl Store {
    /// Append one audit record to the hash chain.
    ///
    /// Assigns `seq`, sets `prev_hash` to the previous record's `hash`
    /// (empty string for the first record), and computes
    /// `hash = hex(sha256(prev_hash_utf8 || canonical_json))` where
    /// `canonical_json` is `serde_json`'s serialization of
    /// [`AuditPayload`] — a dedicated struct whose *field declaration order*
    /// (`seq, at_ms, actor, action, subject, detail`) is the canonical
    /// form. `serde_json` emits struct fields in declaration order, so the
    /// bytes are stable across builds; [`Store::verify_audit_chain`]
    /// recomputes them exactly this way.
    pub fn append_audit(&self, record: &mut AuditRecord) -> Result<()> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let prev_hash: Option<String> = tx
            .query_row(
                "SELECT hash FROM audit ORDER BY seq DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .optional()?;
        let prev_hash = prev_hash.unwrap_or_default();
        let seq: i64 = tx.query_row("SELECT COALESCE(MAX(seq), 0) + 1 FROM audit", [], |r| {
            r.get(0)
        })?;
        record.seq = seq;
        record.prev_hash = prev_hash.clone();
        let payload = AuditPayload {
            seq,
            at_ms: record.at_ms,
            actor: &record.actor,
            action: &record.action,
            subject: &record.subject,
            detail: record.detail.as_deref(),
        };
        let canonical = serde_json::to_string(&payload).unwrap_or_default();
        let hash = audit_hash(&prev_hash, &canonical);
        // `role` rides beside the chain, not inside the canonical payload:
        // rows written before roles existed keep verifying unchanged.
        tx.execute(
            "INSERT INTO audit(seq, at_ms, actor, action, subject, detail, prev_hash, hash, role, username)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                seq,
                record.at_ms,
                record.actor,
                record.action,
                record.subject,
                record.detail,
                prev_hash,
                hash,
                record.role,
                record.username
            ],
        )?;
        record.hash = hash.clone();
        tx.commit()?;
        // The chain grew by one record: the verified state follows it
        // when it links to the head, and records the break when it does
        // not (a row was removed or inserted outside this store).
        if let Some((state, head)) = self.verified_slot().as_mut()
            && let AuditChain::Intact { records } = state
        {
            if *head == prev_hash {
                *records += 1;
                *head = hash;
            } else {
                *state = AuditChain::Broken {
                    seq,
                    why: "prev_hash does not link to the previous record".into(),
                };
                *head = String::new();
            }
        }
        Ok(())
    }

    /// The chain as this store last verified it (what `/status` shows):
    /// in full the first time it is asked and after every explicit
    /// [`verify`](Self::verify_audit_chain), then record by record as
    /// they are appended.
    pub fn audit_chain(&self) -> Result<AuditChain> {
        let conn = self.lock();
        if let Some((state, _)) = self.verified() {
            return Ok(state);
        }
        match self.verify_locked(&conn) {
            Ok(_) | Err(StoreError::BrokenAuditChain { .. }) => {}
            Err(e) => return Err(e),
        }
        Ok(self
            .verified()
            .map(|(state, _)| state)
            .unwrap_or(AuditChain::Intact { records: 0 }))
    }

    /// Recompute every audit row's hash chain; returns the verified record
    /// count or [`StoreError::BrokenAuditChain`] at the first mismatch.
    /// The outcome is kept as the verified state from then on.
    pub fn verify_audit_chain(&self) -> Result<usize> {
        let conn = self.lock();
        self.verify_locked(&conn)
    }

    /// The scan, under the connection lock. Its outcome replaces the
    /// verified state (an I/O error says nothing about the chain: nothing
    /// is kept).
    fn verify_locked(&self, conn: &Connection) -> Result<usize> {
        let outcome = Self::scan_chain(conn);
        let verified = match &outcome {
            Ok((count, head)) => Some((AuditChain::Intact { records: *count }, head.clone())),
            Err(StoreError::BrokenAuditChain { seq, why }) => Some((
                AuditChain::Broken {
                    seq: *seq,
                    why: (*why).to_string(),
                },
                String::new(),
            )),
            Err(_) => None,
        };
        if let Some(verified) = verified {
            *self.verified_slot() = Some(verified);
        }
        outcome.map(|(count, _)| count)
    }

    fn scan_chain(conn: &Connection) -> Result<(usize, String)> {
        let mut stmt = conn.prepare(
            "SELECT seq, at_ms, actor, action, subject, detail, prev_hash, hash
             FROM audit ORDER BY seq",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, Option<String>>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, String>(7)?,
            ))
        })?;
        let mut expected_prev = String::new();
        let mut count = 0usize;
        for row in rows {
            let (seq, at_ms, actor, action, subject, detail, prev_hash, hash) = row?;
            if prev_hash != expected_prev {
                return Err(StoreError::BrokenAuditChain {
                    seq,
                    why: "prev_hash does not link to the previous record",
                });
            }
            let payload = AuditPayload {
                seq,
                at_ms,
                actor: &actor,
                action: &action,
                subject: &subject,
                detail: detail.as_deref(),
            };
            let canonical = serde_json::to_string(&payload).unwrap_or_default();
            if audit_hash(&expected_prev, &canonical) != hash {
                return Err(StoreError::BrokenAuditChain {
                    seq,
                    why: "hash mismatch",
                });
            }
            expected_prev.clone_from(&hash);
            count += 1;
        }
        Ok((count, expected_prev))
    }

    /// The verified state as last kept.
    fn verified(&self) -> Option<Verified> {
        self.verified_slot().clone()
    }

    fn verified_slot(&self) -> parking_lot::MutexGuard<'_, Option<Verified>> {
        self.audit_chain.lock()
    }

    /// The most recent audit records, newest first (web audit view).
    pub fn recent_audit(&self, limit: usize) -> Result<Vec<AuditRecord>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT seq, at_ms, actor, action, subject, detail, prev_hash, hash, role, username
             FROM audit ORDER BY seq DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map([limit as i64], |r| {
            Ok(AuditRecord {
                seq: r.get(0)?,
                at_ms: r.get(1)?,
                actor: r.get(2)?,
                action: r.get(3)?,
                subject: r.get(4)?,
                detail: r.get(5)?,
                prev_hash: r.get(6)?,
                hash: r.get(7)?,
                role: r.get(8)?,
                username: r.get(9)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn audit_chain_append_verify_tamper() {
        let store = Store::open_in_memory().unwrap();
        for i in 0..3 {
            let mut r = AuditRecord::new("operator", "test.event", &format!("s{i}"), None);
            store.append_audit(&mut r).unwrap();
            assert_eq!(r.seq, i + 1);
            assert_eq!(r.hash.len(), 64);
        }
        assert_eq!(store.verify_audit_chain().unwrap(), 3);
        // The state shows the last verification, and follows each append.
        assert_eq!(
            store.audit_chain().unwrap(),
            AuditChain::Intact { records: 3 }
        );
        let mut r4 = AuditRecord::new("operator", "test.event", "s4", None);
        store.append_audit(&mut r4).unwrap();
        assert_eq!(
            store.audit_chain().unwrap(),
            AuditChain::Intact { records: 4 }
        );

        {
            let conn = store.lock();
            conn.execute("UPDATE audit SET actor = 'mallory' WHERE seq = 2", [])
                .unwrap();
        }
        let err = store.verify_audit_chain().unwrap_err();
        assert!(
            matches!(err, StoreError::BrokenAuditChain { seq: 2, .. }),
            "{err}"
        );
        assert_eq!(
            store.audit_chain().unwrap(),
            AuditChain::Broken {
                seq: 2,
                why: "hash mismatch".into()
            }
        );
    }

    /// A row removed outside the store shows at the next append: its
    /// `prev_hash` is not the verified head.
    #[test]
    fn audit_chain_sees_an_outside_removal_at_the_next_append() {
        let store = Store::open_in_memory().unwrap();
        for i in 0..3 {
            let mut r = AuditRecord::new("operator", "test.event", &format!("s{i}"), None);
            store.append_audit(&mut r).unwrap();
        }
        assert_eq!(
            store.audit_chain().unwrap(),
            AuditChain::Intact { records: 3 }
        );
        {
            let conn = store.lock();
            conn.execute("DELETE FROM audit WHERE seq = 3", []).unwrap();
        }
        // Nothing verified since: the state is what it was.
        assert_eq!(
            store.audit_chain().unwrap(),
            AuditChain::Intact { records: 3 }
        );
        let mut r4 = AuditRecord::new("operator", "test.event", "s4", None);
        store.append_audit(&mut r4).unwrap();
        assert_eq!(r4.seq, 3, "the seq of the removed row is reused");
        assert_eq!(
            store.audit_chain().unwrap(),
            AuditChain::Broken {
                seq: 3,
                why: "prev_hash does not link to the previous record".into()
            }
        );
        // The removal itself left no trace in the chain: the new record
        // links to the one before the removed row, so a full verify sees
        // a linked chain again — which is why the check at append time
        // matters. The state is the latest verification's outcome.
        assert_eq!(store.verify_audit_chain().unwrap(), 3);
        assert_eq!(
            store.audit_chain().unwrap(),
            AuditChain::Intact { records: 3 }
        );
    }
}
