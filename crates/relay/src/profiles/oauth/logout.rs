//! Only the selected isolated home may be passed to native account/logout.
use super::Profiles;
use crate::{
    backend::Backend,
    error::{Error, Result},
    installation, oauth,
    profiles::{RemoteLogout, warm},
};
use serde_json::Value;
use std::sync::Arc;
use uuid::Uuid;

#[cfg(all(test, any(unix, windows)))]
mod tests;

impl Profiles {
    /// Local removal is also used for migrations and desktop unlinking.
    pub async fn logout_credentials(&self, id: Uuid) -> Result<()> {
        self.require_source(id, "isolated").await?;
        let _stopping = self.stop_for_maintenance(id).await?;
        let slot = self.slot(id).await?;
        let _worker = slot.lock().await;
        self.clear_login_files(id).await
    }

    async fn clear_login_files(&self, id: Uuid) -> Result<()> {
        self.forget_login(id);
        self.invalidate_subscription(id);
        // Attempt every removal, even if a cache or another file is unreadable.
        let mut result = self.remove_auth_file(id, "auth.json").await;
        for name in ["bridge-token.json", "bridge-auth.json"] {
            result = result.and(self.remove_auth_file(id, name).await);
        }
        result.and(crate::native_catalog::invalidate(&self.home(id)).await)
    }

    pub(crate) async fn check_native_logout(&self, id: Uuid) -> Result<()> {
        self.require_source(id, "isolated").await?;
        let invalid = || {
            Error::new(
                "INVALID_INPUT",
                "仅独立原生登录和可续期的托管凭据支持登出。",
            )
        };
        let directory = self.root.join(id.to_string());
        let home = self.home(id);
        for path in [&directory, &home] {
            if !tokio::fs::symlink_metadata(path).await?.is_dir() {
                return Err(invalid());
            }
        }
        let binding = self.binding(id).await?;
        if binding.as_ref().is_some_and(|b| b.mode != "managed") {
            return Err(invalid());
        }
        let path = home.join("auth.json");
        if !tokio::fs::symlink_metadata(&path)
            .await
            .is_ok_and(|m| m.is_file())
        {
            return Err(invalid());
        }
        let document = oauth::load(&path).await?;
        if !document["auth_mode"].is_null() && document["auth_mode"] != "chatgpt" {
            return Err(invalid());
        }
        let credential = oauth::parse(&document)?;
        if credential.refresh_token.is_none() {
            return Err(invalid());
        }
        if let Some(binding) = binding {
            oauth::check_identity(&binding.identity, &credential.identity)?;
        }
        Ok(())
    }

    pub(crate) async fn logout_native(&self, id: Uuid) -> Result<RemoteLogout> {
        self.logout_with_backend(id, async {
            // No prepare_auth, external token injection or desktop fallback.
            let install = installation::read_with_refresh().await?;
            installation::validate(&install).await?;
            Backend::start_with_proxy(
                &install,
                &self.root.join(id.to_string()).join("workspace"),
                Some(&self.home(id)),
                true,
                &self.account_proxy(id),
            )
            .await
        })
        .await
    }

    async fn logout_with_backend(
        &self,
        id: Uuid,
        start: impl Future<Output = Result<Backend>>,
    ) -> Result<RemoteLogout> {
        let _stopping = self.stop_for_maintenance(id).await?;
        let slot = self.slot(id).await?;
        let mut worker = slot.lock().await;
        // Recheck after draining writers. Never revoke a different binding.
        self.check_native_logout(id).await?;
        let remote = match start.await {
            Ok(backend) => {
                let backend = Arc::new(backend);
                self.track_client(id, &backend);
                *worker = Some(backend.clone());
                let reply = backend.rpc.request("account/logout", Value::Null).await;
                warm::stop_owned(&mut worker).await?;
                // A successful RPC does not confirm upstream token revocation.
                if reply.is_ok() {
                    RemoteLogout::NativeAccepted
                } else {
                    RemoteLogout::NativeFailed
                }
            }
            Err(_) => RemoteLogout::NativeUnavailable,
        };
        self.clear_login_files(id).await?;
        Ok(remote)
    }
}
