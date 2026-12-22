//! GridCraft's side of real-time co-editing: a Loro CRDT document kept beside the
//! [`gridcraft_model`] workbook and synced with it by comparing snapshots. For now this crate only
//! links Loro, re-exported as [`loro`] so every crate takes it at the one pinned version; the
//! workbook schema comes later.

pub use loro;
