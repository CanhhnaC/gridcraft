//! GridCraft's side of real-time co-editing: a Loro CRDT document kept beside the
//! [`gridcraft_model`] workbook, not in its place. A [`Replica`] holds the document and
//! the workbook it last matched; a flush writes what the model changed since, comparing the two
//! snapshots, and an apply takes what other replicas wrote into the model. [`schema`] says where
//! each part of a workbook lives in the document.

pub use loro;

mod axis;
mod cells;
mod fields;
mod formula;
mod presence;
mod replica;
pub mod schema;
mod styles;
mod view;

pub use presence::Presence;
pub use replica::{AXIS_ORIGIN, Applied, Error, LOCAL_ORIGIN, Link, Replica};
pub use schema::SCHEMA;
pub use view::View;
