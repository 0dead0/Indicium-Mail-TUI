//! imt-sync: bridges `imt-net` (protocol I/O) and `imt-store` (persistence),
//! emitting `SyncEvent`s for the TUI to consume.

pub mod account_task;
pub mod backfill;
pub mod engine;
pub mod error;
pub mod imap_ops;
pub mod jobs;
pub mod password;
pub mod purge;
pub mod reconcile;
pub mod snippet;
pub mod uid_window;

pub use engine::{SyncEngine, SyncFolderOutcome};
pub use error::{Result, SyncError};
pub use snippet::make_snippet;
