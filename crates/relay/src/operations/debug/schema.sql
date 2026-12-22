-- Session-only payloads. The bundled SQLite defaults to memory-backed
-- temporary storage, so allow pages to spill to a private temporary file.
PRAGMA temp_store=FILE;
CREATE TEMP TABLE debug_bodies (
    request_id TEXT PRIMARY KEY,
    request BLOB NOT NULL,
    response BLOB NOT NULL
);
CREATE TEMP TRIGGER debug_body_delete AFTER DELETE ON main.requests BEGIN
    DELETE FROM debug_bodies WHERE request_id=OLD.id;
END;
