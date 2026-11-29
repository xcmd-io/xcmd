//! Shared container editing primitives.

mod edit;
mod provider;
mod transaction;

pub use edit::{EditPlan, Origin, PlannedEntry};
pub use provider::{run, ArchiveEntry, ContainerArchive, ContainerStaging, Source};
pub use transaction::{EditableArchive, Output, Staging};
