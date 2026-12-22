use super::{Operations, storage};
use crate::{debug_capture::Record, error::Result};
use rusqlite::params;
use serde_json::{Value, json};
use uuid::Uuid;

impl Operations {
    pub(crate) fn debug_settings(&self) -> Value {
        let inner = self.inner.lock().unwrap();
        json!({"enabled":inner.debug_enabled,"revision":inner.debug_epoch})
    }

    pub(crate) fn set_debug(&self, enabled: bool, revision: u64) -> Result<Value> {
        let mut inner = self.inner.lock().unwrap();
        if inner.debug_epoch != revision {
            return Err(crate::error::Error::new(
                "REVISION_CONFLICT",
                "调试设置已变化，请刷新后重试。",
            ));
        }
        if !enabled {
            // Serialized with every writer, including completion of old requests.
            let tx = inner.db.transaction().map_err(storage)?;
            tx.execute("DELETE FROM temp.debug_bodies", [])
                .map_err(storage)?;
            tx.execute(
                "UPDATE requests SET request_content=NULL,response_content=NULL
                 WHERE request_content IS NOT NULL OR response_content IS NOT NULL",
                [],
            )
            .map_err(storage)?;
            tx.commit().map_err(storage)?;
        }
        inner.debug_epoch += 1;
        inner.debug_enabled = enabled;
        Ok(json!({"enabled":enabled,"revision":inner.debug_epoch}))
    }

    pub(crate) fn debug_epoch(&self) -> Option<u64> {
        let inner = self.inner.lock().unwrap();
        inner.debug_enabled.then_some(inner.debug_epoch)
    }

    pub(crate) fn save_debug_content(
        &self,
        id: Uuid,
        epoch: u64,
        request: &Record,
        response: &Record,
    ) {
        let mut inner = self.inner.lock().unwrap();
        if !inner.debug_enabled || inner.debug_epoch != epoch {
            return;
        }
        if write_capture(&mut inner.db, id, request, response).is_err() {
            inner.storage_healthy = false;
        }
    }
}

// SQLite disallows incremental writes on tables with expression indexes.
// Keep the small metadata on the journal row and both raw bodies in the
// connection's temporary database. Readers only see a complete pair.
fn write_capture(
    db: &mut rusqlite::Connection,
    id: Uuid,
    request: &Record,
    response: &Record,
) -> rusqlite::Result<()> {
    let tx = db.transaction()?;
    let id = id.to_string();
    if tx.execute(
        "UPDATE requests SET request_content=?1,response_content=?2 WHERE id=?3",
        params![request.meta, response.meta, id],
    )? == 0
    {
        // Local prewarm and some rejected requests have no journal entry.
        return Ok(());
    }
    tx.execute(
        "INSERT OR REPLACE INTO temp.debug_bodies(request_id,request,response) VALUES(?1,zeroblob(?2),zeroblob(?3))",
        params![id,request.len as i64,response.len as i64],
    )?;
    let rowid = tx.last_insert_rowid();
    for (column, body) in [("request", request), ("response", response)] {
        let mut blob = tx.blob_open("temp", "debug_bodies", column, rowid, false)?;
        let mut offset = 0;
        for chunk in &body.chunks {
            blob.write_at(chunk, offset)?;
            offset += chunk.len();
        }
        blob.close()?;
    }
    tx.commit()
}

pub(super) fn read_body(db: &rusqlite::Connection, rowid: i64, column: &str) -> Result<Vec<u8>> {
    let blob = db
        .blob_open("temp", "debug_bodies", column, rowid, true)
        .map_err(storage)?;
    let mut bytes = vec![0; blob.len()];
    blob.read_at_exact(&mut bytes, 0).map_err(storage)?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::debug_capture::Capture;

    #[test]
    fn disabling_and_deleting_requests_remove_temporary_bodies() {
        let root = tempfile::tempdir().unwrap();
        let ops = Operations::open(root.path()).unwrap();
        let id = Uuid::new_v4();
        let count = || {
            ops.inner
                .lock()
                .unwrap()
                .db
                .query_row("SELECT count(*) FROM temp.debug_bodies", [], |r| {
                    r.get::<_, i64>(0)
                })
                .unwrap()
        };
        ops.set_debug(true, 0).unwrap();
        for clear in [true, false] {
            ops.inner.lock().unwrap().db.execute(
                "INSERT INTO requests(id,started_at,kind,action,status) VALUES(?1,0,'inference','responses','succeeded')",
                [id.to_string()],
            ).unwrap();
            let mut capture = Capture::new(ops.clone(), id, "websocket").unwrap();
            capture.request_frame(&json!({"input":"private"}));
            drop(capture);
            assert_eq!(count(), 1);
            let metadata: String = ops
                .inner
                .lock()
                .unwrap()
                .db
                .query_row(
                    "SELECT request_content FROM requests WHERE id=?1",
                    [id.to_string()],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(!metadata.contains("private"));
            if clear {
                ops.clear_request_history().unwrap();
            } else {
                ops.set_debug(false, 1).unwrap();
            }
            assert_eq!(count(), 0);
        }
    }
}
