//! Shared container editing primitives.

mod edit;
mod provider;
mod transaction;

pub use edit::{EditPlan, MetaChange, Origin, PlannedEntry};
pub use provider::{props_decls, run, ArchiveEntry, ContainerArchive, ContainerStaging, OwnedArchiveEntry, Source};
pub use transaction::{EditableArchive, Output, Staging};
