CREATE TABLE account_model_trace (
    account_id TEXT PRIMARY KEY,
    document TEXT NOT NULL
);
CREATE TABLE model_trace_bundle (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    payload BLOB NOT NULL,
    digest TEXT NOT NULL
);
CREATE TABLE model_trace_update (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    checked_at INTEGER NOT NULL,
    available TEXT,
    error TEXT
);
