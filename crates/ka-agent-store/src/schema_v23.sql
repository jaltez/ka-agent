-- v23: the tool narrowing a queued message must run with. A cron fire
-- that lands while its session is busy waits in the queue; its `tools`
-- used to be lost on the way (the drain submitted the role's full
-- toolset). NULL = the message never asked to narrow.
ALTER TABLE queue ADD COLUMN tools TEXT;
