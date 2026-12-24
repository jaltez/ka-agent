//! The outbound chunk outbox: crash-safe delivery bookkeeping.
//! Split from lib.rs (moves only).

use super::*;

impl Store {
    /// Insert (or replace, on retry) an outbound chunk keyed by
    /// `(turn, chunk_index)` — a crash mid-send can neither reorder nor
    /// duplicate beyond the chunk in flight.
    pub fn push_chunk(&self, chunk: &OutboxChunk) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "INSERT OR REPLACE INTO outbox(turn, chunk_index, text, status, channel_message_id, created_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                chunk.turn.as_str(),
                chunk.chunk_index as i64,
                chunk.text,
                status_str(&chunk.status),
                chunk.channel_message_id,
                chunk.created_ms
            ],
        )?;
        Ok(())
    }

    /// Every chunk a session still owes a delivery, oldest turn first —
    /// the read a channel drains at startup (SEED §3.7): the durable
    /// copies never handed to the network (`queued`) and the sends the API
    /// refused (`failed`). A row `in_flight` at the crash is not here: it
    /// becomes `unconfirmed` and is never re-sent (a duplicate is worse
    /// than the possible loss).
    pub fn pending_chunks_for_session(
        &self,
        session: &SessionId,
    ) -> Result<Vec<OutboxChunk>, StoreError> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT o.turn, o.chunk_index, o.text, o.status, o.channel_message_id, o.created_ms
             FROM outbox o JOIN turns t ON t.id = o.turn
             WHERE t.session = ?1 AND o.status IN ('queued', 'failed')
             ORDER BY o.created_ms, o.turn, o.chunk_index",
        )?;
        let rows = stmt.query_map(params![session.as_str()], |r| {
            Ok(OutboxChunk {
                turn: TurnId(r.get::<_, String>(0)?),
                chunk_index: r.get::<_, i64>(1)? as u32,
                text: r.get(2)?,
                status: parse_outbox_status(&r.get::<_, String>(3)?)
                    .unwrap_or(OutboxStatus::Failed),
                channel_message_id: r.get(4)?,
                created_ms: r.get(5)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Undelivered chunks of the turns a channel started: `channel` is a
    /// turn origin's prefix (`telegram`, `whatsapp`), the turns'
    /// `source` is `telegram:<chat>`. Every session of theirs — a
    /// member's answer, an older session's — with the source that tells
    /// `deliver` its chat. `with_queued` adds the durable copies never
    /// handed to the network, for a startup drain; a pass that runs while
    /// turns are live reads the refused rows alone. Never an `in_flight`
    /// or `unconfirmed` row: an unanswered send is not re-sent.
    pub fn undelivered_chunks_for_channel(
        &self,
        channel: &str,
        with_queued: bool,
    ) -> Result<Vec<(OutboxChunk, String)>, StoreError> {
        let conn = self.lock();
        let statuses = if with_queued {
            "o.status IN ('queued', 'failed')"
        } else {
            "o.status = 'failed'"
        };
        let sql = format!(
            "SELECT o.turn, o.chunk_index, o.text, o.status, o.channel_message_id, o.created_ms, g.source
             FROM outbox o JOIN turn_origins g ON g.turn_id = o.turn
             WHERE {statuses} AND g.source LIKE ?1 || ':%'
             ORDER BY o.created_ms, o.turn, o.chunk_index"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params![channel], |r| {
            Ok((
                OutboxChunk {
                    turn: TurnId(r.get::<_, String>(0)?),
                    chunk_index: r.get::<_, i64>(1)? as u32,
                    text: r.get(2)?,
                    status: parse_outbox_status(&r.get::<_, String>(3)?)
                        .unwrap_or(OutboxStatus::Failed),
                    channel_message_id: r.get(4)?,
                    created_ms: r.get(5)?,
                },
                r.get::<_, String>(6)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Undelivered chunks of a session whose turn no channel that settles
    /// its own rows started: what a channel that hands its rows off as
    /// sent may drain. A Telegram row in flight at a crash is Telegram's
    /// to deliver, not another channel's to call sent.
    pub fn unowned_chunks_for_session(
        &self,
        session: &SessionId,
        with_queued: bool,
    ) -> Result<Vec<OutboxChunk>, StoreError> {
        let conn = self.lock();
        let statuses = if with_queued {
            "o.status IN ('queued', 'failed')"
        } else {
            "o.status = 'failed'"
        };
        let sql = format!(
            "SELECT o.turn, o.chunk_index, o.text, o.status, o.channel_message_id, o.created_ms
             FROM outbox o JOIN turns t ON t.id = o.turn
             LEFT JOIN turn_origins g ON g.turn_id = o.turn
             WHERE t.session = ?1 AND {statuses}
               AND (g.source IS NULL OR (g.source NOT LIKE 'telegram:%' AND g.source NOT LIKE 'whatsapp:%'))
             ORDER BY o.created_ms, o.turn, o.chunk_index"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params![session.as_str()], |r| {
            Ok(OutboxChunk {
                turn: TurnId(r.get::<_, String>(0)?),
                chunk_index: r.get::<_, i64>(1)? as u32,
                text: r.get(2)?,
                status: parse_outbox_status(&r.get::<_, String>(3)?)
                    .unwrap_or(OutboxStatus::Failed),
                channel_message_id: r.get(4)?,
                created_ms: r.get(5)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Undelivered chunks for one turn (store tests).
    pub fn pending_chunks(&self, turn: &TurnId) -> Result<Vec<OutboxChunk>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT turn, chunk_index, text, status, channel_message_id, created_ms
             FROM outbox WHERE turn = ?1 AND status = 'queued'
             ORDER BY chunk_index",
        )?;
        let rows = stmt.query_map(params![turn.as_str()], |r| {
            Ok(OutboxChunk {
                turn: TurnId(r.get::<_, String>(0)?),
                chunk_index: r.get::<_, i64>(1)? as u32,
                text: r.get(2)?,
                status: parse_outbox_status(&r.get::<_, String>(3)?)
                    .unwrap_or(OutboxStatus::Failed),
                channel_message_id: r.get(4)?,
                created_ms: r.get(5)?,
            })
        })?;
        collect_rows(rows)
    }

    /// Every chunk for a turn (any status), in order — history rendering.
    pub fn chunks_for_turn(&self, turn: &TurnId) -> Result<Vec<OutboxChunk>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT turn, chunk_index, text, status, channel_message_id, created_ms
             FROM outbox WHERE turn = ?1
             ORDER BY chunk_index",
        )?;
        let rows = stmt.query_map(params![turn.as_str()], |r| {
            Ok(OutboxChunk {
                turn: TurnId(r.get::<_, String>(0)?),
                chunk_index: r.get::<_, i64>(1)? as u32,
                text: r.get(2)?,
                status: parse_outbox_status(&r.get::<_, String>(3)?)
                    .unwrap_or(OutboxStatus::Failed),
                channel_message_id: r.get(4)?,
                created_ms: r.get(5)?,
            })
        })?;
        collect_rows(rows)
    }

    /// Mark a chunk delivered with its channel message id — the channel's
    /// own report, after the API took the message. No row changed (a
    /// private session writes no outbox rows) is still success: there was
    /// nothing to settle.
    pub fn mark_sent(
        &self,
        turn: &TurnId,
        chunk_index: u32,
        channel_message_id: i64,
    ) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE outbox SET status = 'sent', channel_message_id = ?3
             WHERE turn = ?1 AND chunk_index = ?2",
            params![turn.as_str(), chunk_index as i64, channel_message_id],
        )?;
        Ok(())
    }

    /// Mark a chunk's send as in flight: from the moment the channel calls
    /// the API until its answer arrives the row says unconfirmed, so a
    /// crash mid-send leaves a row no later drain re-sends (the server may
    /// have posted it). No row changed (a private session) is still
    /// success, as for [`Self::mark_chunk_failed`].
    pub fn mark_in_flight(&self, turn: &TurnId, chunk_index: u32) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE outbox SET status = 'in_flight', channel_message_id = NULL
             WHERE turn = ?1 AND chunk_index = ?2",
            params![turn.as_str(), chunk_index as i64],
        )?;
        Ok(())
    }

    /// The API's answer on a chunk whose send was in flight will never
    /// arrive: the server may or may not have posted it. The row becomes
    /// `unconfirmed` and is never re-sent; the caller names it in the
    /// journal and `/status` counts it.
    pub fn mark_chunk_unconfirmed(&self, turn: &TurnId, chunk_index: u32) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE outbox SET status = 'unconfirmed', channel_message_id = NULL
             WHERE turn = ?1 AND chunk_index = ?2",
            params![turn.as_str(), chunk_index as i64],
        )?;
        Ok(())
    }

    /// Settle every row a previous process left in flight: the send
    /// started and its answer never came, so the row becomes
    /// `unconfirmed` — never re-sent — and is returned for the journal.
    /// Called once at startup, before any channel sends.
    pub fn settle_in_flight_chunks(&self) -> Result<Vec<OutboxChunk>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT turn, chunk_index, text, status, channel_message_id, created_ms
             FROM outbox WHERE status = 'in_flight'
             ORDER BY created_ms, turn, chunk_index",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(OutboxChunk {
                turn: TurnId(r.get::<_, String>(0)?),
                chunk_index: r.get::<_, i64>(1)? as u32,
                text: r.get(2)?,
                status: parse_outbox_status(&r.get::<_, String>(3)?)
                    .unwrap_or(OutboxStatus::Unconfirmed),
                channel_message_id: r.get(4)?,
                created_ms: r.get(5)?,
            })
        })?;
        let rows = collect_rows(rows)?;
        conn.execute(
            "UPDATE outbox SET status = 'unconfirmed', channel_message_id = NULL
             WHERE status = 'in_flight'",
            [],
        )?;
        Ok(rows)
    }

    /// How many chunks a restart left unconfirmed (never re-sent): what
    /// `/status` shows so a possible loss is never silent.
    pub fn unconfirmed_chunk_count(&self) -> Result<usize> {
        let conn = self.lock();
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM outbox WHERE status = 'unconfirmed'",
            [],
            |r| r.get(0),
        )?;
        Ok(n as usize)
    }

    /// Chunk rows whose delivery was attempted and refused, for one
    /// session, oldest first — the in-run retry read the channel's poll
    /// loop drains. Distinct from `queued` on purpose: a queued row is
    /// either not handed to the surfaces yet (the `idle` boundary still
    /// owes it a `FinalChunk`) or in flight on a channel that reports its
    /// sends, so an in-run redelivery here would duplicate it; a failed
    /// row's attempt is over.
    pub fn failed_chunks_for_session(
        &self,
        session: &SessionId,
    ) -> Result<Vec<OutboxChunk>, StoreError> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT o.turn, o.chunk_index, o.text, o.status, o.channel_message_id, o.created_ms
             FROM outbox o JOIN turns t ON t.id = o.turn
             WHERE t.session = ?1 AND o.status = 'failed'
             ORDER BY o.created_ms, o.turn, o.chunk_index",
        )?;
        let rows = stmt.query_map(params![session.as_str()], |r| {
            Ok(OutboxChunk {
                turn: TurnId(r.get::<_, String>(0)?),
                chunk_index: r.get::<_, i64>(1)? as u32,
                text: r.get(2)?,
                status: parse_outbox_status(&r.get::<_, String>(3)?)
                    .unwrap_or(OutboxStatus::Failed),
                channel_message_id: r.get(4)?,
                created_ms: r.get(5)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Mark a chunk whose send was refused back to `failed`, so a
    /// redelivery pass picks it up (the poll-loop worker in-run, the
    /// startup drain after a restart). No row changed (a private session
    /// writes no outbox rows) is still success — there was nothing to
    /// fail.
    pub fn mark_chunk_failed(&self, turn: &TurnId, chunk_index: u32) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE outbox SET status = 'failed', channel_message_id = NULL
             WHERE turn = ?1 AND chunk_index = ?2",
            params![turn.as_str(), chunk_index as i64],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn outbox_ordering_and_mark_sent() {
        let store = Store::open_in_memory().unwrap();
        let turn = TurnId::generate();
        store
            .push_chunk(&OutboxChunk::new(turn.clone(), 1, "b".into()))
            .unwrap();
        store
            .push_chunk(&OutboxChunk::new(turn.clone(), 0, "a".into()))
            .unwrap();
        let pending = store.pending_chunks(&turn).unwrap();
        assert_eq!(pending.len(), 2);
        assert_eq!(pending[0].text, "a");
        assert_eq!(pending[1].text, "b");
        store.mark_sent(&turn, 0, 4242).unwrap();
        let pending = store.pending_chunks(&turn).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].text, "b");
        let sent = store.chunks_for_turn(&turn).unwrap();
        assert_eq!(sent[0].channel_message_id, Some(4242));
        // A private session writes no row: settling one of its chunks
        // changes nothing and is still success, as failing one is.
        store.mark_sent(&turn, 9, 1).unwrap();
        store.mark_in_flight(&turn, 9).unwrap();
        assert_eq!(store.chunks_for_turn(&turn).unwrap().len(), 2);
    }

    fn row(
        store: &Store,
        session: &ka_agent_core::Session,
        source: Option<&str>,
        text: &str,
        failed: bool,
    ) -> OutboxChunk {
        let turn = ka_agent_core::Turn::new(session.id.clone(), "q".into());
        store.insert_turn(&turn).unwrap();
        if let Some(s) = source {
            store.set_turn_origin(&turn.id, s).unwrap();
        }
        let chunk = OutboxChunk::new(turn.id.clone(), 0, text.into());
        store.push_chunk(&chunk).unwrap();
        if failed {
            store.mark_chunk_failed(&turn.id, 0).unwrap();
        }
        chunk
    }

    #[test]
    fn undelivered_chunks_are_scoped_to_their_channel_and_their_chat() {
        let store = Store::open_in_memory().unwrap();
        let dir = std::path::PathBuf::from("/tmp/x");
        let session = || {
            let s = ka_agent_core::Session::new(dir.clone());
            store.insert_session(&s).unwrap();
            s
        };
        let member = session();
        row(&store, &member, Some("telegram:55"), "member", false);
        let operator = session();
        row(&store, &operator, Some("telegram:42"), "older", true);
        let matrix = session();
        row(
            &store,
            &matrix,
            Some("matrix:@u:example.org"),
            "matrix",
            false,
        );
        let console = session();
        row(&store, &console, Some("console"), "console", false);
        let none = session();
        row(&store, &none, None, "none", false);

        // Every telegram turn's rows, whichever session, with their source.
        let all = store
            .undelivered_chunks_for_channel("telegram", true)
            .unwrap();
        let mut named: Vec<(String, String)> = all
            .iter()
            .map(|(c, s)| (c.text.clone(), s.clone()))
            .collect();
        named.sort();
        assert_eq!(
            named,
            vec![
                ("member".to_string(), "telegram:55".to_string()),
                ("older".to_string(), "telegram:42".to_string()),
            ]
        );
        // a pass while turns are live reads the refused rows alone
        let failed = store
            .undelivered_chunks_for_channel("telegram", false)
            .unwrap();
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].0.text, "older");
        let _ = (console, none, matrix, operator, member);
    }

    #[test]
    fn a_settling_channels_rows_are_not_another_channels_to_drain() {
        let store = Store::open_in_memory().unwrap();
        let session = ka_agent_core::Session::new(std::path::PathBuf::from("/tmp/x"));
        store.insert_session(&session).unwrap();
        row(&store, &session, Some("telegram:42"), "telegram", false);
        row(&store, &session, Some("whatsapp:55"), "whatsapp", false);
        row(
            &store,
            &session,
            Some("matrix:@u:example.org"),
            "matrix",
            false,
        );
        row(&store, &session, Some("console"), "console", false);
        row(&store, &session, None, "none", false);
        // What a channel that hands its rows off as sent may take: its
        // own and sourceless turns, never one of a channel that settles
        // its rows itself (its in-flight row is not lost to another).
        let mut unowned: Vec<String> = store
            .unowned_chunks_for_session(&session.id, true)
            .unwrap()
            .into_iter()
            .map(|c| c.text)
            .collect();
        unowned.sort();
        assert_eq!(
            unowned,
            vec![
                "console".to_string(),
                "matrix".to_string(),
                "none".to_string()
            ]
        );
    }

    /// A send in flight is neither pending nor failed, and its answer
    /// ends it: `sent` with the API's message id, or `failed` when the
    /// API refused it.
    #[test]
    fn in_flight_chunk_leaves_pending_and_settles_by_the_api_answer() {
        let store = Store::open_in_memory().unwrap();
        let s = session();
        store.insert_session(&s).unwrap();
        let t = Turn::new(s.id.clone(), "one".into());
        store.insert_turn(&t).unwrap();
        store
            .push_chunk(&OutboxChunk::new(t.id.clone(), 0, "a".into()))
            .unwrap();
        store.mark_sent(&t.id, 0, 7).unwrap();

        store.mark_in_flight(&t.id, 0).unwrap();
        let row = &store.chunks_for_turn(&t.id).unwrap()[0];
        assert_eq!(row.status, OutboxStatus::InFlight, "in flight, not sent");
        assert_eq!(row.channel_message_id, None);
        assert!(
            store.pending_chunks_for_session(&s.id).unwrap().is_empty(),
            "a send in flight is not a durable copy to redeliver"
        );
        assert!(store.failed_chunks_for_session(&s.id).unwrap().is_empty());

        store.mark_sent(&t.id, 0, 9).unwrap();
        assert_eq!(
            store.chunks_for_turn(&t.id).unwrap()[0].status,
            OutboxStatus::Sent
        );
        store.mark_in_flight(&t.id, 0).unwrap();
        store.mark_chunk_failed(&t.id, 0).unwrap();
        assert_eq!(store.failed_chunks_for_session(&s.id).unwrap().len(), 1);
    }

    /// The restart rule: what a crash left in flight becomes
    /// `unconfirmed` — named once for the journal, counted for `/status`,
    /// and never read back as pending or failed by any drain.
    #[test]
    fn a_restart_settles_in_flight_rows_as_unconfirmed_and_never_redelivers_them() {
        let store = Store::open_in_memory().unwrap();
        let s = session();
        store.insert_session(&s).unwrap();
        let t = Turn::new(s.id.clone(), "one".into());
        store.insert_turn(&t).unwrap();
        store.set_turn_origin(&t.id, "telegram:42").unwrap();
        for (i, text) in ["sent", "refused", "queued", "in flight", "in flight two"]
            .iter()
            .enumerate()
        {
            store
                .push_chunk(&OutboxChunk::new(t.id.clone(), i as u32, (*text).into()))
                .unwrap();
        }
        store.mark_sent(&t.id, 0, 1).unwrap();
        store.mark_chunk_failed(&t.id, 1).unwrap();
        store.mark_in_flight(&t.id, 3).unwrap();
        store.mark_in_flight(&t.id, 4).unwrap();
        assert_eq!(store.unconfirmed_chunk_count().unwrap(), 0);

        let lapsed = store.settle_in_flight_chunks().unwrap();
        assert_eq!(
            lapsed
                .iter()
                .map(|c| (c.chunk_index, c.status))
                .collect::<Vec<_>>(),
            vec![(3, OutboxStatus::InFlight), (4, OutboxStatus::InFlight)]
        );
        assert_eq!(store.unconfirmed_chunk_count().unwrap(), 2);
        // the second pass finds nothing: the settle is a one-time report
        assert!(store.settle_in_flight_chunks().unwrap().is_empty());
        // neither a startup drain nor a retry pass ever reads them again
        let rows = store.chunks_for_turn(&t.id).unwrap();
        assert_eq!(
            rows.iter().map(|c| c.status).collect::<Vec<_>>(),
            vec![
                OutboxStatus::Sent,
                OutboxStatus::Failed,
                OutboxStatus::Queued,
                OutboxStatus::Unconfirmed,
                OutboxStatus::Unconfirmed
            ]
        );
        let startup = store.pending_chunks_for_session(&s.id).unwrap();
        assert_eq!(
            startup.iter().map(|c| c.text.as_str()).collect::<Vec<_>>(),
            vec!["refused", "queued"]
        );
        let channel = store
            .undelivered_chunks_for_channel("telegram", true)
            .unwrap();
        assert_eq!(
            channel
                .iter()
                .map(|(c, _)| c.text.as_str())
                .collect::<Vec<_>>(),
            vec!["refused", "queued"]
        );
        let live = store
            .undelivered_chunks_for_channel("telegram", false)
            .unwrap();
        assert_eq!(
            live.iter()
                .map(|(c, _)| c.text.as_str())
                .collect::<Vec<_>>(),
            vec!["refused"]
        );
        let retry = store.failed_chunks_for_session(&s.id).unwrap();
        assert_eq!(
            retry.iter().map(|c| c.text.as_str()).collect::<Vec<_>>(),
            vec!["refused"]
        );
    }

    #[test]
    fn pending_chunks_for_session_orders_and_scopes() {
        let store = Store::open_in_memory().unwrap();
        let s1 = session();
        let s2 = session();
        store.insert_session(&s1).unwrap();
        store.insert_session(&s2).unwrap();
        let mut t1 = Turn::new(s1.id.clone(), "one".into());
        store.insert_turn(&t1).unwrap();
        t1.transition(TurnStatus::Submitted).unwrap();
        store.update_turn(&t1).unwrap();
        t1.transition(TurnStatus::Running).unwrap();
        store.update_turn(&t1).unwrap();
        let mut t2 = Turn::new(s2.id.clone(), "two".into());
        store.insert_turn(&t2).unwrap();
        t2.transition(TurnStatus::Submitted).unwrap();
        store.update_turn(&t2).unwrap();
        // Two queued chunks in s1, one sent; one in s2.
        store
            .push_chunk(&OutboxChunk::new(t1.id.clone(), 0, "a".into()))
            .unwrap();
        store
            .push_chunk(&OutboxChunk::new(t1.id.clone(), 1, "b".into()))
            .unwrap();
        store.mark_sent(&t1.id, 0, 1).unwrap();
        store
            .push_chunk(&OutboxChunk::new(t2.id.clone(), 0, "other".into()))
            .unwrap();
        let mine = store.pending_chunks_for_session(&s1.id).unwrap();
        assert_eq!(mine.len(), 1, "sent chunks are not pending");
        assert_eq!(mine[0].text, "b");
        assert_eq!(mine[0].turn, t1.id);
        let theirs = store.pending_chunks_for_session(&s2.id).unwrap();
        assert_eq!(theirs.len(), 1, "another session's chunks never leak");
        assert_eq!(theirs[0].text, "other");
    }

    /// A failed chunk leaves the pending (startup drain) read and joins
    /// the failed (in-run retry) read; marking it sent clears both.
    #[test]
    fn failed_chunks_retry_read_scopes_and_clears() {
        let store = Store::open_in_memory().unwrap();
        let s = session();
        store.insert_session(&s).unwrap();
        let t = Turn::new(s.id.clone(), "one".into());
        store.insert_turn(&t).unwrap();
        store
            .push_chunk(&OutboxChunk::new(t.id.clone(), 0, "a".into()))
            .unwrap();
        store
            .push_chunk(&OutboxChunk::new(t.id.clone(), 1, "b".into()))
            .unwrap();
        store.mark_chunk_failed(&t.id, 0).unwrap();

        let failed = store.failed_chunks_for_session(&s.id).unwrap();
        assert_eq!(failed.len(), 1, "only the failed chunk is retryable");
        assert_eq!(failed[0].text, "a");

        let pending = store.pending_chunks_for_session(&s.id).unwrap();
        assert_eq!(
            pending.len(),
            2,
            "the startup drain redelivers queued and failed rows"
        );

        store.mark_sent(&t.id, 0, 7).unwrap();
        assert!(
            store.failed_chunks_for_session(&s.id).unwrap().is_empty(),
            "delivered rows leave the retry read"
        );
        // A private session writes no rows: failing nothing stays success.
        store.mark_chunk_failed(&TurnId::generate(), 0).unwrap();
    }
}
