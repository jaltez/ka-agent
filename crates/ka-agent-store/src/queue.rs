//! The durable inbound message queue (gap G4).
//! Split from lib.rs (moves only).

use super::*;

impl Store {
    /// Enqueue a durable inbound message (gap G4).
    pub fn enqueue(&self, item: &QueueItem) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "INSERT INTO queue(id, session, text, source, enqueued_ms, turned, tools, contract)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                item.id.as_str(),
                item.session.as_str(),
                item.text,
                item.source,
                item.enqueued_ms,
                item.turned.as_ref().map(|t| t.as_str()),
                tools_json(&item.tools),
                contract_json(item.contract.as_ref())
            ],
        )?;
        Ok(())
    }

    /// Oldest not-yet-turned queue item for the session (FIFO).
    pub fn next_queued(&self, session: &SessionId) -> Result<Option<QueueItem>> {
        let conn = self.lock();
        conn.query_row(
            "SELECT id, session, text, source, enqueued_ms, turned, tools, contract
             FROM queue WHERE session = ?1 AND turned IS NULL
             ORDER BY enqueued_ms, id LIMIT 1",
            params![session.as_str()],
            |r| {
                Ok(QueueItem {
                    id: QueueId(r.get::<_, String>(0)?),
                    session: SessionId(r.get::<_, String>(1)?),
                    text: r.get(2)?,
                    source: r.get(3)?,
                    enqueued_ms: r.get(4)?,
                    turned: r.get::<_, Option<String>>(5)?.map(TurnId),
                    tools: queue_tools(r.get(6)?),
                    contract: queue_contract(r.get(7)?),
                })
            },
        )
        .optional()
        .map_err(StoreError::from)
    }

    /// Every not-yet-turned queue item for the session, oldest first
    /// (what `handle_message` must not overtake, and `/status` shows).
    pub fn queued_items(&self, session: &SessionId) -> Result<Vec<QueueItem>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, session, text, source, enqueued_ms, turned, tools, contract
             FROM queue WHERE session = ?1 AND turned IS NULL
             ORDER BY enqueued_ms, id",
        )?;
        let rows = stmt.query_map(params![session.as_str()], |r| {
            Ok(QueueItem {
                id: QueueId(r.get::<_, String>(0)?),
                session: SessionId(r.get::<_, String>(1)?),
                text: r.get(2)?,
                source: r.get(3)?,
                enqueued_ms: r.get(4)?,
                turned: r.get::<_, Option<String>>(5)?.map(TurnId),
                tools: queue_tools(r.get(6)?),
                contract: queue_contract(r.get(7)?),
            })
        })?;
        collect_rows(rows)
    }

    /// Remove one queued item by exact id (`/queue` per-item removal):
    /// `true` when a row went away, `false` when nothing matched.
    pub fn queue_remove(&self, id: &QueueId) -> Result<bool> {
        let conn = self.lock();
        Ok(conn.execute("DELETE FROM queue WHERE id = ?1", params![id.as_str()])? > 0)
    }

    /// Enqueue at the FRONT of the session's pending queue (A2 `/queue
    /// top`/`now`): the new row stamps `head_ms - 1` so it sorts before
    /// the current head (`enqueued_ms, id` order). No schema change.
    pub fn enqueue_front(&self, item: &QueueItem) -> Result<()> {
        let conn = self.lock();
        let head: Option<i64> = conn
            .query_row(
                "SELECT MIN(enqueued_ms) FROM queue WHERE session = ?1 AND turned IS NULL",
                params![item.session.as_str()],
                |r| r.get(0),
            )
            .optional()
            .map_err(StoreError::from)?
            .flatten();
        let mut stamped = item.clone();
        stamped.enqueued_ms = head.unwrap_or_else(ka_agent_core::now_ms) - 1;
        conn.execute(
            "INSERT INTO queue(id, session, text, source, enqueued_ms, turned, tools, contract)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                stamped.id.as_str(),
                stamped.session.as_str(),
                stamped.text,
                stamped.source,
                stamped.enqueued_ms,
                stamped.turned.as_ref().map(|t| t.as_str()),
                tools_json(&stamped.tools),
                contract_json(stamped.contract.as_ref())
            ],
        )?;
        Ok(())
    }

    /// Rewrite one pending item's text (A2 `/queue edit`). Pending rows
    /// only — a turned item's text is history and must not change.
    /// `Ok(false)` when the id is unknown or already turned.
    pub fn queue_set_text(&self, id: &QueueId, text: &str) -> Result<bool> {
        let conn = self.lock();
        let n = conn.execute(
            "UPDATE queue SET text = ?2 WHERE id = ?1 AND turned IS NULL",
            params![id.as_str(), text],
        )?;
        Ok(n > 0)
    }

    /// Reorder the session's pending block so the named item lands at
    /// 1-based position `to_pos` (A2 `/queue top|up|down`): the pending
    /// rows' `enqueued_ms` are rewritten oldest-first in the new order
    /// inside one transaction. `Ok(false)` when `id` is not a pending row
    /// of this session or `to_pos` is out of range.
    pub fn queue_reorder(&self, session: &SessionId, id: &QueueId, to_pos: usize) -> Result<bool> {
        let conn = self.lock();
        let mut pending: Vec<(QueueId, i64)> = {
            let mut stmt = conn.prepare(
                "SELECT id, enqueued_ms FROM queue
                 WHERE session = ?1 AND turned IS NULL
                 ORDER BY enqueued_ms, id",
            )?;
            let rows = stmt.query_map(params![session.as_str()], |r| {
                Ok((QueueId(r.get::<_, String>(0)?), r.get(1)?))
            })?;
            rows.collect::<std::result::Result<Vec<_>, _>>()?
        };
        let Some(from) = pending.iter().position(|(qid, _)| qid == id) else {
            return Ok(false);
        };
        let to = to_pos.saturating_sub(1).min(pending.len() - 1);
        let moved = pending.remove(from);
        let to = to.min(pending.len());
        pending.insert(to, moved);
        let tx = conn.unchecked_transaction()?;
        for (pos, (qid, _)) in pending.iter().enumerate() {
            tx.execute(
                "UPDATE queue SET enqueued_ms = ?2 WHERE id = ?1",
                params![qid.as_str(), pos as i64],
            )?;
        }
        tx.commit()?;
        Ok(true)
    }

    /// Record that a queue item became a turn.
    pub fn mark_turned(&self, id: &QueueId, turn: &TurnId) -> Result<()> {
        let conn = self.lock();
        let changed = conn.execute(
            "UPDATE queue SET turned = ?2 WHERE id = ?1",
            params![id.as_str(), turn.as_str()],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("queue item {}", id)));
        }
        Ok(())
    }

    /// Number of not-yet-turned queue items for the session.
    pub fn queue_len(&self, session: &SessionId) -> Result<usize> {
        let conn = self.lock();
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM queue WHERE session = ?1 AND turned IS NULL",
            params![session.as_str()],
            |r| r.get(0),
        )?;
        Ok(n as usize)
    }
}

/// The stored form of a queued message's tool narrowing. An empty list is
/// stored as such: it is a real narrowing (no tools at all).
fn tools_json(tools: &Option<Vec<String>>) -> Option<String> {
    tools
        .as_ref()
        .and_then(|tools| serde_json::to_string(tools).ok())
}

/// A queued message's tool narrowing, as stored. NULL — how every row
/// written before the column existed reads — means the message never
/// asked to narrow; an unreadable list allows nothing: a narrowing that
/// cannot be understood never widens.
fn queue_tools(raw: Option<String>) -> Option<Vec<String>> {
    let raw = raw?;
    Some(serde_json::from_str::<Vec<String>>(&raw).unwrap_or_default())
}

/// The stored form of a queued message's task contract.
fn contract_json(contract: Option<&TaskContract>) -> Option<String> {
    contract.and_then(|c| serde_json::to_string(c).ok())
}

/// A queued message's task contract, as stored. NULL — every row written
/// before the column existed — carries none. A contract that cannot be
/// read back is not dropped: the message then runs under one that permits
/// nothing, because a bound that cannot be understood never widens.
fn queue_contract(raw: Option<String>) -> Option<TaskContract> {
    let raw = raw?;
    serde_json::from_str::<TaskContract>(&raw).ok().or_else(|| {
        Some(TaskContract {
            outcome: "the stored task contract could not be read — nothing may run".into(),
            allowed_paths: Vec::new(),
            forbidden_paths: vec!["**".into()],
            require_human_approval: vec!["*".into()],
        })
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn queue_fifo_and_mark_turned() {
        let store = Store::open_in_memory().unwrap();
        let s = session();
        store.insert_session(&s).unwrap();
        let a = QueueItem::new(s.id.clone(), "first".into(), "telegram:1");
        let mut b = QueueItem::new(s.id.clone(), "second".into(), "telegram:1");
        b.enqueued_ms += 10; // deterministic order regardless of clock granularity
        store.enqueue(&a).unwrap();
        store.enqueue(&b).unwrap();
        assert_eq!(store.queue_len(&s.id).unwrap(), 2);
        let next = store.next_queued(&s.id).unwrap().unwrap();
        assert_eq!(next.text, "first");
        let t = TurnId::generate();
        store.mark_turned(&next.id, &t).unwrap();
        assert_eq!(store.queue_len(&s.id).unwrap(), 1);
        let next = store.next_queued(&s.id).unwrap().unwrap();
        assert_eq!(next.text, "second");
        assert_eq!(next.turned, None);
    }

    #[test]
    fn a_queued_narrowing_survives_the_round_trip() {
        let store = Store::open_in_memory().unwrap();
        // A queued message belongs to a session that exists.
        let session = ka_agent_core::Session::new_for_user(
            std::env::temp_dir(),
            "kagent",
            ka_agent_core::ADMIN_ROLE,
        );
        store.insert_session(&session).unwrap();
        let sid = session.id.clone();
        let item =
            QueueItem::new(sid.clone(), "x".into(), "cron").narrowed(Some(vec!["read".into()]));
        store.enqueue(&item).unwrap();
        let next = store.next_queued(&sid).unwrap().unwrap();
        assert_eq!(next.tools, Some(vec!["read".to_string()]));
        // An unreadable narrowing allows nothing; no narrowing stays none.
        assert_eq!(queue_tools(Some("not json".into())), Some(Vec::new()));
        assert_eq!(queue_tools(Some("[]".into())), Some(Vec::new()));
        assert_eq!(queue_tools(None), None);
    }

    #[test]
    fn a_queued_contract_survives_the_round_trip() {
        let store = Store::open_in_memory().unwrap();
        let session = ka_agent_core::Session::new_for_user(
            std::env::temp_dir(),
            "kagent",
            ka_agent_core::ADMIN_ROLE,
        );
        store.insert_session(&session).unwrap();
        let sid = session.id.clone();
        let contract = TaskContract::new(
            "changelog only",
            &["CHANGELOG.md".to_string()],
            &[],
            &["bash".to_string()],
        )
        .unwrap();
        let item = QueueItem::new(sid.clone(), "x".into(), "cron").confined(Some(contract.clone()));
        store.enqueue(&item).unwrap();
        let next = store.next_queued(&sid).unwrap().unwrap();
        assert_eq!(next.contract, Some(contract));
        store
            .mark_turned(&item.id, &ka_agent_core::TurnId::generate())
            .unwrap();
        // No contract stays none; one that cannot be read back permits nothing.
        let plain = QueueItem::new(sid.clone(), "y".into(), "cron");
        store.enqueue(&plain).unwrap();
        assert_eq!(store.next_queued(&sid).unwrap().unwrap().contract, None);
        assert!(queue_contract(None).is_none());
        let unreadable = queue_contract(Some("not json".into())).unwrap();
        assert_eq!(unreadable.forbidden_paths, ["**"]);
        assert_eq!(unreadable.require_human_approval, ["*"]);
    }
}
