-- Derived from the validated journal and binding rows. Initialize once in
-- the same transaction as the triggers, including for populated databases.
CREATE TABLE response_affinity_usage (
    id INTEGER PRIMARY KEY CHECK(id=1),
    entries INTEGER NOT NULL CHECK(entries>=0),
    bytes INTEGER NOT NULL CHECK(bytes>=0)
);
INSERT INTO response_affinity_usage
    SELECT 1,COUNT(*),COALESCE(SUM(length(binding)+length(fingerprint)+160),0)
    FROM response_affinities;
CREATE TRIGGER affinity_insert AFTER INSERT ON response_affinities BEGIN
    UPDATE response_affinity_usage SET entries=entries+1,
        bytes=bytes+length(NEW.binding)+length(NEW.fingerprint)+160 WHERE id=1;
END;
CREATE TRIGGER affinity_delete AFTER DELETE ON response_affinities BEGIN
    UPDATE response_affinity_usage SET entries=entries-1,
        bytes=bytes-length(OLD.binding)-length(OLD.fingerprint)-160 WHERE id=1;
END;
CREATE TRIGGER affinity_update AFTER UPDATE OF binding,fingerprint ON response_affinities
    WHEN NEW.binding!=OLD.binding OR NEW.fingerprint!=OLD.fingerprint BEGIN
    UPDATE response_affinity_usage SET bytes=bytes+length(NEW.binding)+length(NEW.fingerprint)
        -length(OLD.binding)-length(OLD.fingerprint) WHERE id=1;
END;
CREATE INDEX response_affinity_lookup ON response_affinities(owner,group_id,fingerprint);
CREATE INDEX request_inference_usage ON requests(account_id,started_at,action,input_tokens,output_tokens)
    WHERE kind='inference' AND account_id IS NOT NULL;
CREATE INDEX request_inference_recent ON requests(account_id,
    CASE WHEN status IN ('running','queued') THEN 9223372036854775807 ELSE COALESCE(finished_at,started_at) END)
    WHERE kind='inference' AND account_id IS NOT NULL;
