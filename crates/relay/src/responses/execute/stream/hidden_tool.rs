//! app-server may consume function argument deltas without emitting any RPC
//! until the entire call is available. Only consult its private diagnostics
//! during a long gap. They never supply a call, a result or a usage event.
use super::{Instant, Phase, TOOL_IDLE_SECS};
use rusqlite::{Connection, OpenFlags};
use std::{path::Path, time::Duration};
use uuid::Uuid;

const CHECK: Duration = Duration::from_secs(TOOL_IDLE_SECS / 2);
const LIMIT: Duration = Duration::from_secs(TOOL_IDLE_SECS);

// Select the latest event *before* testing its shape. A subsequent ToolCall,
// reasoning item, new sampling request or shutdown supersedes the marker.
// Return only the timestamp and row number, never log text or arguments.
fn latest(dir: &Path, thread: Uuid, turn: Uuid, start_ms: u64) -> Option<(i64, i64)> {
    // macOS exposes the system temporary directory through /var -> /private/var.
    if !dir.symlink_metadata().ok()?.is_dir() {
        return None;
    }
    let path = dir.canonicalize().ok()?.join("logs_2.sqlite");
    if !path.symlink_metadata().ok()?.is_file() {
        return None;
    }
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .ok()?;
    db.busy_timeout(Duration::ZERO).ok()?;
    let start_ms = i64::try_from(start_ms).ok()?;
    let marker = format!(
        r#"*:try_run_sampling_request{{turn_id={turn} model=*}}: Output item item_type="function_call" item_id="*""#
    );
    db.query_row(
        "SELECT id,ts*1000+ts_nanos/1000000 FROM (
            SELECT id,ts,ts_nanos,level,target,feedback_log_body FROM logs
            WHERE thread_id=?1 AND ts>=?2 ORDER BY ts DESC,ts_nanos DESC,id DESC LIMIT 1
         ) WHERE level='DEBUG' AND target='codex_core::stream_events_utils'
           AND ts*1000+ts_nanos/1000000>=?3 AND feedback_log_body GLOB ?4",
        rusqlite::params![thread.to_string(), start_ms / 1000, start_ms, marker],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .ok()
}

pub(super) struct Probe<'a> {
    dir: &'a Path,
    thread: Uuid,
    turn: Uuid,
    start_ms: u64,
    next: Instant,
    observed: Option<(i64, Instant, Instant)>,
}

impl<'a> Probe<'a> {
    pub(super) fn new(
        dir: Option<&'a Path>,
        thread: &str,
        turn: &str,
        start_ms: u64,
    ) -> Option<Self> {
        Some(Self {
            dir: dir?,
            thread: thread.parse().ok()?,
            turn: turn.parse().ok()?,
            start_ms,
            next: Instant::now() + CHECK,
            observed: None,
        })
    }

    pub(super) fn wake(&self, phase: &Phase, progress: Instant) -> Option<Instant> {
        matches!(
            phase,
            Phase::Initial
                | Phase::Reasoning(_)
                | Phase::AfterReasoning { .. }
                | Phase::AfterInterimMessage
        )
        .then(|| self.next.max(progress + CHECK))
    }

    pub(super) async fn check(&mut self, progress: Instant, request_id: Option<Uuid>) -> bool {
        // A notification can win the select while the blocking read is in flight.
        self.next = Instant::now() + CHECK;
        let (dir, thread, turn, start) =
            (self.dir.to_owned(), self.thread, self.turn, self.start_ms);
        let read = tokio::task::spawn_blocking(move || latest(&dir, thread, turn, start));
        let row = tokio::time::timeout(Duration::from_millis(150), read)
            .await
            .ok()
            .and_then(Result::ok)
            .flatten();
        self.observe(row, progress, request_id)
    }

    fn observe(
        &mut self,
        row: Option<(i64, i64)>,
        progress: Instant,
        request_id: Option<Uuid>,
    ) -> bool {
        let now = Instant::now();
        self.next = now + CHECK;
        let Some((id, age)) = row.and_then(|(id, ts)| {
            let age = crate::now_ms().checked_sub(ts.try_into().ok()?)?;
            Some((id, Duration::from_millis(age)))
        }) else {
            self.observed = None;
            return false;
        };
        // Cap the initial age and require a second, independent observation.
        // A clock adjustment cannot abruptly expire a healthy turn.
        if let Some((old, previous, deadline)) = self.observed
            && old == id
            && previous == progress
        {
            return now >= deadline && now.duration_since(progress) >= LIMIT;
        }
        if let Some(request_id) = request_id {
            crate::service_log::event!(
                "{}",
                serde_json::json!({"event":"native_function_call_pending","requestId":request_id,"ageMs":age.as_millis()})
            );
        }
        self.next = now + (LIMIT - age.min(CHECK));
        self.observed = Some((id, progress, self.next));
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_latest_marker_for_this_thread_turn_and_request_counts() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let path = dir.join("logs_2.sqlite");
        let thread = Uuid::new_v4();
        let turn = Uuid::new_v4();
        let other = Uuid::new_v4();
        assert_eq!(latest(dir, thread, turn, 0), None);
        assert!(!path.exists());
        let db = Connection::open(&path).unwrap();
        assert_eq!(latest(dir, thread, turn, 0), None);
        db.execute_batch(
            "PRAGMA journal_mode=WAL;
            CREATE TABLE logs(id INTEGER PRIMARY KEY,thread_id TEXT,ts INTEGER,ts_nanos INTEGER,
                level TEXT,target TEXT,feedback_log_body TEXT);",
        )
        .unwrap();
        let insert = |th: Uuid, body: &str| {
            db.execute("INSERT INTO logs VALUES(NULL,?1,1000,734576000,'DEBUG','codex_core::stream_events_utils',?2)",
                rusqlite::params![th.to_string(),body]).unwrap();
        };
        let marker = format!(
            r#"session_loop:try_run_sampling_request{{turn_id={turn} model=m}}: Output item item_type="function_call" item_id="fc_test""#
        );
        insert(thread, &marker);
        insert(other, "unrelated");
        assert_eq!(latest(dir, thread, turn, 1_000_733), Some((1, 1_000_734)));
        assert_eq!(latest(dir, other, turn, 0), None);
        assert_eq!(latest(dir, thread, other, 0), None);
        assert_eq!(latest(dir, thread, turn, 1_000_735), None);
        for later in [
            "handle_output_item_done: ToolCall: exec",
            &marker.replace("function_call", "reasoning"),
            "shutdown",
        ] {
            insert(thread, &marker);
            insert(thread, later);
            assert_eq!(latest(dir, thread, turn, 0), None);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn two_observations_require_the_same_row_and_uninterrupted_gap() {
        let thread = Uuid::new_v4().to_string();
        let turn = Uuid::new_v4().to_string();
        let mut probe = Probe::new(Some(Path::new(".")), &thread, &turn, 1).unwrap();
        let start = Instant::now();
        assert_eq!(probe.wake(&Phase::ToolReply, start), None);
        assert_eq!(probe.wake(&Phase::Finishing, start), None);
        assert_eq!(probe.wake(&Phase::Initial, start), Some(start + CHECK));
        let old = Some((1, 1));
        tokio::time::advance(CHECK).await;
        assert!(!probe.observe(old, start, None));
        assert_eq!(
            probe.wake(&Phase::Reasoning(None), start),
            Some(start + LIMIT)
        );
        assert!(!probe.observe(old, start, None));
        tokio::time::advance(CHECK).await;
        assert!(probe.observe(old, start, None));
        assert!(!probe.observe(None, start, None));
        assert!(!probe.observe(old, start, None));
        tokio::time::advance(CHECK).await;
        assert!(!probe.observe(Some((2, 1)), start, None));
        tokio::time::advance(CHECK).await;
        assert!(!probe.observe(Some((2, 1)), Instant::now(), None));
    }
}
