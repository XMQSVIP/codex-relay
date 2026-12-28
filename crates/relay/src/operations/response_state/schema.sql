-- The same fingerprint can belong to only one route within an authorized scope.
CREATE TABLE response_scopes (
    id INTEGER PRIMARY KEY, owner TEXT NOT NULL, group_id TEXT NOT NULL, model TEXT NOT NULL,
    UNIQUE(owner,group_id,model)
);
CREATE TABLE response_routes (
    id INTEGER PRIMARY KEY, account TEXT NOT NULL, provider BLOB NOT NULL
        CHECK(typeof(provider)='blob' AND length(provider)=32), UNIQUE(account,provider)
);
CREATE TABLE response_history (
    scope INTEGER NOT NULL REFERENCES response_scopes(id),
    fingerprint BLOB NOT NULL CHECK(typeof(fingerprint)='blob' AND length(fingerprint)=33
        AND substr(fingerprint,1,1) IN (x'01',x'02',x'03')),
    route INTEGER NOT NULL REFERENCES response_routes(id), expires INTEGER NOT NULL,
    PRIMARY KEY(scope,fingerprint)
);
CREATE INDEX history_expiry ON response_history(expires);
CREATE INDEX history_route ON response_history(route);
CREATE TABLE response_history_usage (
    id INTEGER PRIMARY KEY CHECK(id=1), entries INTEGER NOT NULL CHECK(entries>=0),
    bytes INTEGER NOT NULL CHECK(bytes>=0)
);
INSERT INTO response_history_usage VALUES(1,0,0);
-- Charge the two shared records once. History stores 33 bytes and three integers.
CREATE TRIGGER scope_insert AFTER INSERT ON response_scopes BEGIN
    UPDATE response_history_usage SET bytes=bytes+80+length(CAST(NEW.model AS BLOB)) WHERE id=1;
END;
CREATE TRIGGER scope_delete AFTER DELETE ON response_scopes BEGIN
    UPDATE response_history_usage SET bytes=bytes-80-length(CAST(OLD.model AS BLOB)) WHERE id=1;
END;
CREATE TRIGGER route_insert AFTER INSERT ON response_routes BEGIN
    UPDATE response_history_usage SET bytes=bytes+76 WHERE id=1;
END;
CREATE TRIGGER route_delete AFTER DELETE ON response_routes BEGIN
    UPDATE response_history_usage SET bytes=bytes-76 WHERE id=1;
END;
CREATE TRIGGER history_insert AFTER INSERT ON response_history BEGIN
    UPDATE response_history_usage SET entries=entries+1,bytes=bytes+57 WHERE id=1;
END;
CREATE TRIGGER history_delete AFTER DELETE ON response_history BEGIN
    UPDATE response_history_usage SET entries=entries-1,bytes=bytes-57 WHERE id=1;
    DELETE FROM response_scopes WHERE id=OLD.scope AND NOT EXISTS
        (SELECT 1 FROM response_history WHERE scope=OLD.scope);
    DELETE FROM response_routes WHERE id=OLD.route AND NOT EXISTS
        (SELECT 1 FROM response_history WHERE route=OLD.route);
END;
CREATE TRIGGER history_replace AFTER UPDATE OF route ON response_history WHEN OLD.route!=NEW.route BEGIN
    DELETE FROM response_routes WHERE id=OLD.route AND NOT EXISTS
        (SELECT 1 FROM response_history WHERE route=OLD.route);
END;
CREATE TRIGGER history_key_delete AFTER DELETE ON api_keys BEGIN
    DELETE FROM response_history WHERE scope IN (SELECT id FROM response_scopes WHERE owner=OLD.id);
END;
CREATE TRIGGER history_key_revoke AFTER UPDATE OF state ON api_keys WHEN NEW.state='revoked' BEGIN
    DELETE FROM response_history WHERE scope IN (SELECT id FROM response_scopes WHERE owner=OLD.id);
END;
PRAGMA user_version=8;
