//! Git mirrors (RFC 0056 §5.4, §6.3): the storage layout, the snapshot
//! document, the packs held in memory, the process-wide limits and, on
//! Postgres, the head, the mirror itself and its sweep.

pub mod budget;
#[cfg(feature = "db-postgres")]
mod fetch;
#[cfg(feature = "db-postgres")]
pub mod head;
pub mod layout;
#[cfg(feature = "db-postgres")]
mod mirror;
pub mod packs;
pub mod snapshot;
#[cfg(feature = "db-postgres")]
pub mod sweep;
#[cfg(feature = "db-postgres")]
mod warm;

pub use budget::{BudgetPermit, GitLimits};
#[cfg(feature = "db-postgres")]
pub use head::{GitHead, HeadLease, PgGitHeads};
#[cfg(feature = "db-postgres")]
pub use mirror::{GitCredential, GixMirror, GixMirrorOptions, FIRST_FETCHES_PER_HOUR};
#[cfg(feature = "db-postgres")]
pub use warm::PgGitWarmJobs;
