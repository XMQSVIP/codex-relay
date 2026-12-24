//! The active payload and update status commit together. No network, subprocess,
//! serialization of the bank, or JS execution runs under the admission lock.
use super::*;
use crate::model_trace::{
    BUILTIN,
    update::{self, Outcome},
};
use rusqlite::{OptionalExtension, params};

const DAY: u64 = 86_400_000;

#[derive(Default)]
struct Status {
    checked_at: Option<u64>,
    available: Option<String>,
    error: Option<String>,
}
pub(super) struct State {
    pub(super) active: Arc<Bundle>,
    status: Status,
    running: Option<&'static str>,
}
impl Default for State {
    fn default() -> Self {
        Self {
            active: BUILTIN.clone(),
            status: Status::default(),
            running: None,
        }
    }
}
impl State {
    pub(super) fn load(db: &Connection) -> Result<Self> {
        let status = db
            .query_row(
                "SELECT checked_at,available,error FROM model_trace_update WHERE id=1",
                [],
                |r| {
                    Ok(Status {
                        checked_at: Some(r.get::<_, i64>(0)?.max(0) as u64),
                        available: r.get(1)?,
                        error: r.get(2)?,
                    })
                },
            )
            .optional()
            .map_err(storage)?
            .unwrap_or_default();
        let mut state = Self {
            status,
            ..Self::default()
        };
        let cached = db.query_row(
            "SELECT CASE WHEN length(payload)<=?1 THEN payload END,digest FROM model_trace_bundle WHERE id=1",
            [update::MAX_CACHE as i64],
            |r| {
                let raw = r.get_ref(0)?.as_blob().unwrap_or_default();
                Ok(update::cached(raw,r.get_ref(1)?.as_str().unwrap_or_default()))
            },
        ).optional().map_err(storage)?;
        match cached {
            Some(Ok(bundle)) => state.active = bundle,
            Some(Err(_)) => {
                state.status = Status {
                    error: Some("本地更新包无效，已使用内置版本。".into()),
                    ..Status::default()
                };
            }
            None => {}
        }
        Ok(state)
    }
    fn due(&self, now: u64) -> bool {
        self.status
            .checked_at
            .is_none_or(|at| at > now || now - at >= DAY)
    }
}

pub(in crate::operations) fn settings_view(inner: &Inner) -> Value {
    let updates = &inner.runtime.model_trace.updates;
    let active = &updates.active;
    let status = &updates.status;
    json!({"schedule":inner.settings.model_trace,"autoUpdate":inner.settings.model_trace_auto_update,
        "skipDegraded":inner.settings.model_trace_skip_degraded,
        "models":active.models,"revision":active.revision(),"builtAt":active.built_at,
        "builtin":Arc::ptr_eq(active,&BUILTIN),"checkedAt":status.checked_at,
        "availableRevision":status.available,"updateError":status.error,"updating":updates.running,
        "builtinHasTarget":BUILTIN.models.contains(&inner.settings.model_trace.model)})
}

fn guard(inner: &Inner, revision: Option<u64>) -> Result<()> {
    if inner.draining || !inner.storage_healthy {
        return Err(Error::new("SERVICE_DRAINING", "服务正在退出或存储不可用。"));
    }
    if revision.is_some_and(|v| v != inner.settings.revision) {
        return Err(Error::new("CONFIG_CONFLICT", "配置已更新，请刷新后重试。"));
    }
    if inner.runtime.model_trace.updates.running.is_some() {
        return Err(Error::new("BUSY", "正在检查或更新 ModelTrace。"));
    }
    Ok(())
}
impl Operations {
    pub(crate) fn begin_trace_update(
        self: &Arc<Self>,
        revision: Option<u64>,
        install: bool,
    ) -> Result<Option<Update>> {
        let mut inner = self.inner.lock().unwrap();
        guard(&inner, revision)?;
        let automatic = revision.is_none();
        if automatic
            && (!inner.settings.model_trace_auto_update
                || !inner.runtime.model_trace.updates.due(now_ms()))
        {
            return Ok(None);
        }
        let updates = &mut inner.runtime.model_trace.updates;
        updates.running = Some(if install { "update" } else { "check" });
        Ok(Some(Update {
            ops: self.clone(),
            current: updates.active.clone(),
            automatic,
            install,
        }))
    }
    pub(crate) fn restore_trace(&self, revision: u64) -> Result<()> {
        let mut inner = self.inner.lock().unwrap();
        guard(&inner, Some(revision))?;
        let mut next = inner.settings.clone();
        next.model_trace_auto_update = false;
        if !BUILTIN.models.contains(&next.model_trace.model) {
            next.model_trace = Schedule {
                enabled: false,
                ..Schedule::default()
            };
        }
        Self::save_with_cleanup(&mut inner, next, revision, |db| {
            db.execute("DELETE FROM model_trace_bundle WHERE id=1", [])
                .map_err(storage)?;
            db.execute("DELETE FROM model_trace_update WHERE id=1", [])
                .map_err(storage)?;
            Ok(())
        })?;
        inner.runtime.model_trace.updates = State::default();
        Ok(())
    }
}

pub(crate) struct Update {
    ops: Arc<Operations>,
    current: Arc<Bundle>,
    automatic: bool,
    install: bool,
}
impl Drop for Update {
    fn drop(&mut self) {
        self.ops
            .inner
            .lock()
            .unwrap()
            .runtime
            .model_trace
            .updates
            .running = None;
    }
}
impl Update {
    pub(crate) async fn run(self) -> Result<()> {
        let result = update::fetch(&self.current, self.install).await;
        tokio::task::spawn_blocking(move || self.finish(result))
            .await
            .map_err(|_| Error::new("MODEL_TRACE_UPDATE", "无法保存更新结果。"))?
    }
    pub(super) fn finish(&self, result: Result<Outcome>) -> Result<()> {
        let mut inner = self.ops.inner.lock().unwrap();
        if inner.draining || (self.automatic && !inner.settings.model_trace_auto_update) {
            return Ok(());
        }
        let mut status = Status {
            checked_at: Some(now_ms()),
            ..Status::default()
        };
        let mut candidate = None;
        match result {
            Ok(Outcome::Current) => {}
            Ok(Outcome::Available(id)) => status.available = Some(id),
            Ok(Outcome::Install(prepared)) => {
                if prepared
                    .bundle
                    .models
                    .contains(&inner.settings.model_trace.model)
                {
                    candidate = Some(prepared);
                } else {
                    status.error = Some("新版指纹库缺少当前定时检测模型，已保留现有版本。".into());
                }
            }
            Err(e) => status.error = Some(e.message),
        }
        if let Err(error) = status.persist(&mut inner.db, candidate.as_ref()) {
            // Even with a read-only/full database, show the failed attempt and
            // apply the normal daily interval instead of retrying every minute.
            status.available = None;
            status.error = Some("更新结果保存失败，请检查运行目录的写入权限和可用空间。".into());
            inner.runtime.model_trace.updates.status = status;
            return Err(error);
        }
        let updates = &mut inner.runtime.model_trace.updates;
        if let Some(prepared) = candidate {
            updates.active = prepared.bundle;
        }
        updates.status = status;
        Ok(())
    }
}

impl Status {
    fn persist(&self, db: &mut Connection, candidate: Option<&update::Prepared>) -> Result<()> {
        let tx = db.transaction().map_err(storage)?;
        if let Some(bundle) = candidate {
            tx.execute(
                "INSERT OR REPLACE INTO model_trace_bundle(id,payload,digest) VALUES(1,?1,?2)",
                params![bundle.bytes, bundle.digest],
            )
            .map_err(storage)?;
        }
        tx.execute(
            "INSERT OR REPLACE INTO model_trace_update(id,checked_at,available,error) VALUES(1,?1,?2,?3)",
            params![self.checked_at.map(|t|t as i64),self.available,self.error],
        ).map_err(storage)?;
        tx.commit().map_err(storage)
    }
}
