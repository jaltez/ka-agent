-- v25: the task contract a queued message's turn runs under, as JSON. A
-- cron fire with a contract that lands while its session is busy waits in
-- the queue; without this column its bounds were lost on the way and the
-- turn ran unconfined. NULL = the message carries no contract.
ALTER TABLE queue ADD COLUMN contract TEXT;
