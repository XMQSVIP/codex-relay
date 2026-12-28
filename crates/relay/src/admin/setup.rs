//! Single-account inspections may overlap work on other isolated homes.
//! Mutations still serialize with each other. Batch edits, native (shared
//! home) reads and source changes take the exclusive barrier.
use std::{
    collections::HashMap,
    sync::{Arc, Weak},
};
use tokio::sync::{Mutex, RwLock};
use uuid::Uuid;

#[derive(Default)]
pub(super) struct Setup {
    barrier: RwLock<()>,
    edits: Mutex<()>,
    accounts: std::sync::Mutex<HashMap<Uuid, Weak<Mutex<()>>>>,
}
impl Setup {
    pub(super) async fn lock(&self) -> impl Send + '_ {
        self.barrier.write().await
    }
    // Backups read saved files only. Exclude edits and bulk changes, but let
    // isolated quota and subscription inspections continue in parallel.
    pub(super) async fn backup(&self) -> impl Send + '_ {
        (self.barrier.read().await, self.edits.lock().await)
    }
    async fn scoped(&self, id: Uuid) -> impl Send + '_ {
        let slot = {
            let mut accounts = self.accounts.lock().unwrap();
            accounts.retain(|_, slot| slot.strong_count() != 0);
            accounts
                .get(&id)
                .and_then(Weak::upgrade)
                .unwrap_or_else(|| {
                    let slot = Arc::new(Mutex::new(()));
                    accounts.insert(id, Arc::downgrade(&slot));
                    slot
                })
        };
        // Never hold a global guard waiting for a slow inspection of this id.
        let account = slot.lock_owned().await;
        (account, self.barrier.read().await)
    }
    pub(super) async fn edit(&self, id: Uuid) -> impl Send + '_ {
        let account = self.scoped(id).await;
        (account, self.edits.lock().await)
    }
}
impl super::AdminState {
    pub(super) async fn inspection_guard(&self, id: Uuid) -> crate::error::Result<impl Send + '_> {
        let guard = self.account_setup.scoped(id).await;
        if self.profiles.is_oauth(id).await? {
            Ok((Some(guard), None))
        } else {
            drop(guard);
            Ok((None, Some(self.account_setup.lock().await)))
        }
    }
}

#[tokio::test]
async fn isolated_inspection_excludes_same_home_and_bulk_changes() {
    use futures_util::FutureExt;
    let setup = Setup::default();
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    let read = setup.scoped(a).await;
    let backup = setup.backup().now_or_never().unwrap();
    assert!(setup.edit(b).now_or_never().is_none());
    assert!(setup.lock().now_or_never().is_none());
    drop(backup);
    assert!(setup.edit(a).now_or_never().is_none());
    assert!(setup.lock().now_or_never().is_none());
    let edit = setup.edit(b).now_or_never().unwrap();
    assert!(setup.edit(Uuid::new_v4()).now_or_never().is_none());
    drop((read, edit));
    assert!(setup.lock().now_or_never().is_some());
}
