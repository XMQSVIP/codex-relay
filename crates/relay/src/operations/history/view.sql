CREATE TEMP VIEW retained_requests AS
SELECT * FROM main.requests
WHERE started_at >= COALESCE(
    (SELECT json_extract(document,'$.pendingHistoryCutoff') FROM main.settings WHERE id=1),
    -9223372036854775808
) OR status IN ('running','queued');
