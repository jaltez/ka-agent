-- v26: the outbox tells a send in flight from a durable copy never sent.
-- A row an in-flight send leaves behind is `unconfirmed` after a restart
-- and is never re-sent (a duplicate is worse than the possible loss); the
-- CHECK admits the two states, and the rebuild keeps every row.
CREATE TABLE outbox_v26 (
    turn               TEXT NOT NULL,
    chunk_index        INTEGER NOT NULL,
    text               TEXT NOT NULL,
    status             TEXT NOT NULL DEFAULT 'queued' CHECK(status IN ('queued','in_flight','sent','failed','unconfirmed')),
    channel_message_id INTEGER,
    created_ms         INTEGER NOT NULL,
    PRIMARY KEY(turn, chunk_index)
);
INSERT INTO outbox_v26 (turn, chunk_index, text, status, channel_message_id, created_ms)
    SELECT turn, chunk_index, text, status, channel_message_id, created_ms FROM outbox;
DROP TABLE outbox;
ALTER TABLE outbox_v26 RENAME TO outbox;
