//! Routing and cancellation shared by the execution paths.
use crate::{
    error::Result,
    operations::{ClientAccess, Operations},
    provider::Provider,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[cfg(feature = "guard-diagnostics")]
mod guarded;
#[cfg(feature = "guard-diagnostics")]
pub use guarded::{TextJob, TextRequest, start};

pub struct RequestJob {
    pub(crate) request_id: Uuid,
    pub account: Uuid,
    pub access: ClientAccess,
    pub provider: Provider,
    pub model: String,
}
impl RequestJob {
    pub(crate) fn check_route(
        &self,
        ops: &Operations,
        provider: &Provider,
        model: &str,
    ) -> Result<()> {
        ops.check_active_inference_route(
            self.request_id,
            self.account,
            &self.access,
            provider,
            model,
        )
    }

    pub(crate) fn revalidate(&self, ops: &Operations) -> Result<()> {
        self.check_route(ops, &self.provider, &self.model)
    }
}

pub struct CancelOnDrop(pub CancellationToken);
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}
