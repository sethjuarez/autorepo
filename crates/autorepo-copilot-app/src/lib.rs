//! Back up, curate, and restore GitHub Copilot app Projects between isolated app homes.
//!
//! An archive is a directory with `manifest.json`, `db/<table>.json` (rows from the
//! app's `data.db`) and `files/<home-relative path>` (session folders, Library items,
//! chats). The layout matches the original Python prototype, so an extracted archive
//! from that tool can be inspected, transformed, and restored too.
//!
//! This crate deliberately has no dependency on autorepo packs or GitHub write code.

pub mod archive;
pub mod backup;
pub mod error;
pub mod home;
pub mod inspect;
pub mod materialize;
pub mod reset;
pub mod restore;
pub mod rewrite;
pub mod sqlite;
pub mod transform;

pub use archive::{Archive, Manifest};
pub use backup::{BackupOptions, BackupReport, backup};
pub use error::{AppError, ErrorKind, codes};
pub use inspect::{Inspection, inspect};
pub use materialize::{MaterializeOptions, WorktreeOutcome, materialize};
pub use reset::{ResetOptions, ResetReport, reset};
pub use restore::{Hooks, RestoreOptions, RestoreReport, restore};
pub use transform::{Rule, RuleSet, Selector, TransformReport, transform};
