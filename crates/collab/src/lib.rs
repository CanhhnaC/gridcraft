//! GridCraft's side of real-time co-editing: a Loro CRDT document kept beside the
//! [`gridcraft_model`] workbook, not in its place. A [`Replica`] holds the document and
//! the workbook it last matched; a flush writes what the model changed since, comparing the two
//! snapshots, and an apply takes what other replicas wrote into the model. [`schema`] says where
//! each part of a workbook lives in the document.

pub use loro;

mod axis;
mod blocks;
mod cells;
mod conflict;
mod fields;
mod file_parts;
mod formula;
mod media;
mod presence;
mod ranges;
mod replica;
pub mod schema;
mod styles;
mod undo;
mod view;

pub use conflict::Notice;
pub use presence::Presence;
pub use replica::{Applied, Error, HEAL_ORIGIN, LOCAL_ORIGIN, Link, PLAIN_ORIGIN, RECORD_ORIGIN, REPAIR_ORIGIN, Replica, UNDO_ORIGIN};
pub use schema::SCHEMA;
pub use view::View;
