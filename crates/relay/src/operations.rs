//! Shared operations state and public API.
//!
//! The submodules separate persistence, policy, admission and request lifecycle.
//! All transitions still use the same Inner mutex so a policy update, queue
//! cancellation or lease settlement cannot race admission. See docs/ARCHITECTURE.md.

use crate::error::Error;
use rusqlite::Connection;
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex, OnceLock},
    time::Instant,
};
use tokio::sync::Notify;
use uuid::Uuid;

mod account_metrics;
mod activation;
mod admission;
mod api_keys;
mod batch;
mod debug_content;
mod history;
pub(crate) mod images;
mod inference;
mod isolation;
mod lease;
pub(crate) mod model_trace;
mod proxy;
mod queue;
pub mod quota;
pub mod quota_reset;
mod rate_limit;
pub(crate) mod request_content;
mod response_state;
mod retention;
pub mod runtime;
mod scheduler;
mod schema;
mod settings;
mod storage;
pub(crate) mod subscription;
mod telemetry;

pub use account_metrics::AccountMetricsQuery;
pub(crate) use activation::NativeChange;
pub use admission::{CompactionTrigger, RoutingRequest};
pub use api_keys::{
    ApiKeyBackup, ApiKeyConcurrency, ApiKeyCreate, ApiKeyCreated, ApiKeyGroup, ApiKeyImport,
    ApiKeyImportResult, ApiKeyUpdate, ApiKeyView, ClientAccess,
};
pub use history::StatsQuery;
pub use queue::QueueQuery;
pub use runtime::{Feature, NativeCapabilities};
pub use scheduler::{RequestClass, SoftAffinity};
pub use settings::{
    AccountInput, AccountPolicy, DEFAULT_ACCOUNT_CONCURRENCY, DEFAULT_GROUP, DESKTOP_ACCOUNT,
    Group, GroupInput, ModelMapping, Settings,
};
pub(crate) use settings::{ConnectionInput, ConsoleView};

use settings::valid_name;
use storage::storage;

struct Active {
    account: Option<Uuid>,
    group: Option<Uuid>,
    // Background reads do not participate in account exclusion.
    slot: Option<admission::Slot>,
    key_id: Option<Uuid>,
    stale_proxy: bool,
}
#[derive(Clone, Copy, Debug)]
enum RouteChange {
    Key(Uuid),
    Account(Uuid),
    Group(Uuid),
    Shutdown,
}
struct Inner {
    debug_epoch: u64,
    debug_enabled: bool,
    runtime: runtime::Runtime,
    proxy_changes: HashMap<Uuid, proxy::Change>,
    db: Connection,
    settings: Settings,
    active: HashMap<Uuid, Active>,
    cursor: HashMap<Uuid, Uuid>,
    storage_healthy: bool,
    pending: VecDeque<Pending>,
    changed: Arc<Notify>,
    // Never wake authorization monitors for queue, usage or quota traffic.
    route_changes: tokio::sync::broadcast::Sender<RouteChange>,
    draining: bool,
    // While changing the native installation only direct upstream accounts run.
    direct_during_switch: Option<Arc<std::collections::HashSet<Uuid>>>,
}
#[derive(Clone)]
struct Pending {
    // The same immutable labels as the initial journal row.
    display: Arc<QueueLabels>,
    wake: Arc<Notify>,
    bytes: usize,
    routing: Option<RoutingRequest>,
    id: Uuid,
    account: Option<Uuid>,
    group: Option<Uuid>,
    client: Option<ClientAccess>,
    slot: admission::Slot,
    deadline: tokio::time::Instant,
    affinity_until: tokio::time::Instant,
    started: Instant,
    cancellation: Arc<OnceLock<Error>>,
}
struct QueueLabels {
    started_at: i64,
    kind: String,
    action: String,
    account: Option<String>,
    group: Option<String>,
}
struct Selection {
    cooldown: Option<admission::Cooldown>,
    recovery_at: Option<tokio::time::Instant>,
    busy_home: bool,
    key_expiry: Option<u64>,
    capacity_blocked: bool,
    key_full: bool,
    account: Option<AccountPolicy>,
    group: Option<Group>,
    rejection: Option<Error>,
    scheduling: Option<scheduler::Decision>,
}
enum Entry {
    Ready(Lease),
    Waiting(Waiter),
}
struct Waiter {
    check_at: tokio::time::Instant,
    wake: Arc<Notify>,
    owner: Arc<Operations>,
    id: Uuid,
    started: Instant,
    deadline: tokio::time::Instant,
    finished: bool,
    cancellation: Arc<OnceLock<Error>>,
}
pub struct Operations {
    pub(crate) locations: Arc<crate::account_location::Manager>,
    inner: Mutex<Inner>,
    history_cleanup: Mutex<()>,
    history_db: Mutex<Connection>,
    history_cache: Mutex<storage::QueryCache>,
    usage_cache: Mutex<quota::usage::WindowCache>,
    quota_db: Mutex<Connection>,
    key_db: Mutex<Connection>,
    history_queries: Arc<tokio::sync::Semaphore>,
    changed: Arc<Notify>,
    idle: Notify,
    _lock: storage::DirectoryLock,
}
pub struct Lease {
    pub group_id: Option<Uuid>,
    model: Option<String>,
    pub(crate) retry_after: Option<codex_http_client::RetryAfter>,
    pub provider: Option<crate::provider::Provider>,
    owner: Arc<Operations>,
    id: Uuid,
    started: Instant,
    pub account_id: Option<Uuid>,
    // Admission can reserve capacity without creating a request history row.
    journaled: bool,
    finished: bool,
}
