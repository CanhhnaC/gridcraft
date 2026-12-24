//! GridCraft with no window, for a server that seeds rooms from files and exports them.
//!
//! [`import`] opens a workbook file as `file.open` does and writes it into an empty room exactly
//! as a person's seed does (`Session::collab_seed`). The room's `meta.schema` is [`SCHEMA`]. What
//! the reader could not read and what a room can't hold is returned beside the snapshot. The room
//! records the latter too, and everyone who joins it is told.
//!
//! Before a snapshot is returned, it is read back into a workbook and compared with the one that
//! was written (the schema gate). A workbook the room would hold differently is refused.
//!
//! [`export`] reads a room's snapshot as a person joining does and writes an `.xlsx`, or an
//! `.xlsm` when the workbook holds a VBA project.
//!
//! Each call is bounded:
//! - the input size is capped before anything is read;
//! - the reader's own limits bound what a file expands to;
//! - the cell count is capped before a workbook is written into a room;
//! - the whole call runs under a deadline.
//!
//! The caller should still run each call in a process of its own with a memory limit, as
//! collab-server does: a deadline can only abandon a call that does not return, not stop it.
//!
//! Pictures are content hashes in a room, and so are the parts of the file GridCraft doesn't edit;
//! their bytes live in the server's media store.
//! - [`import`] hands back the bytes it took out of the file, by hash, for the server to store
//!   before the room opens.
//! - [`media_refs`] lists the hashes a snapshot refers to.
//! - [`export`] needs the bytes of every one of them. A missing one is an error, never content
//!   left out, and so are file parts that don't read.

use std::sync::{Arc, mpsc};
use std::time::Duration;

use gridcraft_engine::collab::{Link, View};
use gridcraft_engine::model::Workbook;
use gridcraft_engine::{DocState, Session, Trust};
use gridcraft_xlsx::Format;

pub const SCHEMA: u32 = gridcraft_engine::collab::SCHEMA;

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// The most bytes of file or snapshot a call accepts.
    pub max_input: usize,
    /// The most cells, on all sheets, a workbook may hold.
    pub max_cells: usize,
    pub deadline: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Limits { max_input: 64 << 20, max_cells: 5_000_000, deadline: Duration::from_secs(90) }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Error {
    UnknownFormat,
    Read(String),
    TooBig(String),
    Timeout(Duration),
    Room(String),
    /// The room would hold the workbook otherwise than the file does: where they first differ.
    Gate(String),
    MissingMedia(Vec<String>),
    /// The room names parts of its file GridCraft doesn't edit, and their bytes don't read as such.
    FileParts,
    Write(String),
    Panic,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::UnknownFormat => write!(f, "not a workbook file (.xlsx, .xlsm, .xlsb, .ods or .xls)"),
            Error::Read(e) => write!(f, "could not read the file: {e}"),
            Error::TooBig(e) => write!(f, "the workbook is too large: {e}"),
            Error::Timeout(d) => write!(f, "gave up after {d:?}"),
            Error::Room(e) => write!(f, "{e}"),
            Error::Gate(d) => write!(f, "a room would not hold this workbook as the file does ({d})"),
            Error::MissingMedia(h) => write!(f, "the store lacks {} file(s) the room refers to: {}", h.len(), h.join(", ")),
            Error::FileParts => write!(f, "the parts of the file GridCraft doesn't edit can't be read from the store"),
            Error::Write(e) => write!(f, "could not write the file: {e}"),
            Error::Panic => write!(f, "internal error"),
        }
    }
}

impl std::error::Error for Error {}

pub struct Imported {
    pub snapshot: Vec<u8>,
    pub schema: u32,
    /// The bytes of everything the room refers to by hash, by SHA-256.
    pub media: Vec<(String, Arc<Vec<u8>>)>,
    /// What the room leaves out: what the reader could not read, and what the room can't hold.
    pub left_out: Vec<String>,
}

fn check_size(wb: &Workbook, limits: &Limits) -> Result<(), Error> {
    let cells: usize = wb.sheets.iter().map(|s| s.cells.len()).sum();
    if cells > limits.max_cells {
        return Err(Error::TooBig(format!("{cells} cells, more than {}", limits.max_cells)));
    }
    Ok(())
}

fn bounded<T: Send + 'static>(limits: &Limits, work: impl FnOnce() -> Result<T, Error> + Send + 'static) -> Result<T, Error> {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("gridcraft-headless".into())
        .stack_size(64 << 20)
        .spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)).unwrap_or(Err(Error::Panic));
            let _ = tx.send(result);
        })
        .map_err(|e| Error::Room(format!("starting a worker: {e}")))?;
    rx.recv_timeout(limits.deadline).unwrap_or(Err(Error::Timeout(limits.deadline)))
}

fn too_big(bytes: &[u8], limits: &Limits) -> Result<(), Error> {
    if bytes.len() > limits.max_input {
        return Err(Error::TooBig(format!("{} bytes, more than {}", bytes.len(), limits.max_input)));
    }
    Ok(())
}

/// Writes a workbook file (`.xlsx`, `.xlsm`, `.xlsb`, `.ods` or `.xls`, told apart by its bytes)
/// into a new room. A password-protected one is refused: no one is there to give the password.
pub fn import(file: &[u8], limits: &Limits) -> Result<Imported, Error> {
    too_big(file, limits)?;
    match gridcraft_xlsx::sniff(file) {
        Format::Xlsx | Format::Xlsb | Format::Ods | Format::Xls => {}
        Format::Encrypted => return Err(Error::Read("the workbook is password-protected".into())),
        Format::Csv | Format::LegacyBinary | Format::Unknown => return Err(Error::UnknownFormat),
    }
    let (file, limits) = (file.to_vec(), *limits);
    bounded(&limits, move || {
        let name = "Workbook.xlsx".to_string();
        let (wb, mut left_out) = gridcraft_engine::io::open_bytes(&name, &file).map_err(|e| Error::Read(e.to_string()))?;
        drop(file);
        check_size(&wb, &limits)?;
        let mut s = Session::new();
        s.add_document(DocState::new(wb, None, name, Trust::FromFile));
        let link = Link::new();
        left_out.extend(s.collab_seed(link.clone()).map_err(|e| Error::Room(e.to_string()))?);
        let snapshot = link.snapshot().map_err(|e| Error::Room(e.to_string()))?;
        let media = link.take_media();
        let seeded = View::of(&s.doc().map_err(|e| Error::Room(e.to_string()))?.wb);
        let read = open(&snapshot, &media)?;
        if let Some(d) = seeded.difference(&View::of(&read)) {
            return Err(Error::Gate(d));
        }
        Ok(Imported { snapshot, schema: SCHEMA, media, left_out })
    })
}

fn join(snapshot: &[u8], media: &[(String, Arc<Vec<u8>>)]) -> Result<(Session, Link), Error> {
    let link = Link::new();
    link.import(snapshot).map_err(|e| Error::Room(e.to_string()))?;
    for (hash, bytes) in media {
        link.put_media(hash, bytes.as_ref().clone());
    }
    let mut s = Session::new();
    let i = s.collab_join(link.clone(), "Room").map_err(|e| Error::Room(e.to_string()))?;
    let doc = s.documents()[i].uid;
    if let Some(why) = s.collab_stopped(doc) {
        return Err(Error::Room(why.to_string()));
    }
    Ok((s, link))
}

/// The hashes of the bytes a snapshot refers to.
pub fn media_refs(snapshot: &[u8]) -> Result<Vec<String>, Error> {
    let (_, link) = join(snapshot, &[])?;
    let mut refs = link.missing_media();
    refs.sort();
    Ok(refs)
}

/// Reads a room's snapshot into a workbook, given the bytes it refers to.
pub fn open(snapshot: &[u8], media: &[(String, Arc<Vec<u8>>)]) -> Result<Workbook, Error> {
    let (s, link) = join(snapshot, media)?;
    let mut missing = link.missing_media();
    if !missing.is_empty() {
        missing.sort();
        return Err(Error::MissingMedia(missing));
    }
    let doc = s.doc().map_err(|e| Error::Room(e.to_string()))?;
    if s.collab_file_parts_unreadable(doc.uid) {
        return Err(Error::FileParts);
    }
    Ok(Arc::unwrap_or_clone(doc.wb.clone()))
}

/// Writes a room's snapshot as an `.xlsx` (`.xlsm` with a VBA project). Every hash the room
/// refers to must be in `media`.
pub fn export(snapshot: &[u8], media: &[(String, Arc<Vec<u8>>)], limits: &Limits) -> Result<Vec<u8>, Error> {
    too_big(snapshot, limits)?;
    let (snapshot, media, limits) = (snapshot.to_vec(), media.to_vec(), *limits);
    bounded(&limits, move || {
        let wb = open(&snapshot, &media)?;
        check_size(&wb, &limits)?;
        let name = if wb.vba_project.is_some() { "room.xlsm" } else { "room.xlsx" };
        gridcraft_engine::io::save_bytes(&wb, name).map_err(|e| Error::Write(e.to_string()))
    })
}
