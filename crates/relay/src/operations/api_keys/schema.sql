-- api_keys holds the primary; these memberships are tried in priority order.
CREATE TABLE IF NOT EXISTS api_key_fallbacks (
    key_id TEXT NOT NULL, priority INTEGER NOT NULL CHECK(priority BETWEEN 1 AND 63),
    group_id TEXT NOT NULL, PRIMARY KEY(key_id,priority), UNIQUE(key_id,group_id)
);
CREATE INDEX IF NOT EXISTS fallback_group ON api_key_fallbacks(group_id,key_id);
CREATE TRIGGER IF NOT EXISTS fallback_key_delete AFTER DELETE ON api_keys BEGIN
    DELETE FROM api_key_fallbacks WHERE key_id=OLD.id;
END;
