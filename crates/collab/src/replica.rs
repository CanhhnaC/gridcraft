//! A workbook's replica: the Loro document and the "synced" workbook, the model as it was when the
//! document last matched it. A flush writes what the model changed since then; an apply reads what
//! imports changed and edits the model.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use gridcraft_core::{CellRef, MAX_COLS, MAX_ROWS, RangeRef, Value};
use gridcraft_formula::adjust::{Axis as EditAxis, Edit};
use gridcraft_model::{Cell, LineInfo, Sheet, Style, StyleId, StyleTable, Workbook};
use loro::event::{Diff, DiffEvent};
use loro::{ContainerID, EventTriggerKind, ExportMode, LoroDoc, LoroMap, LoroMovableList, LoroValue, ValueOrContainer};
use serde_json::Value as Json;

use crate::axis::{self, Axis, Line};
use crate::blocks::{self, Blocks, Entry, ListKeys, map_string};
use crate::cells;
use crate::conflict::{Notice, Pending, Tracker};
use crate::fields::{self, Fields, NAMES_FIELD, SHEET_ATTACHED, SHEET_LISTS, SHEET_REST, WORKBOOK_REST};
use crate::file_parts::{FileParts, Held};
use crate::formula::{self, Book, SheetLines};
use crate::media::{self, Media};
use crate::ranges::{self, Dir, Walk};
use crate::schema::{self, FILE_PARTS_KEY, LEFT_OUT_KEY, NAME_KEY, NORMAL_KEY, Root, SCHEMA, SCHEMA_KEY};
use crate::styles::{self, Styles};
use crate::undo::{self, Journal, ListOp, Step, Write};

/// The origin of the commit a flush makes for an undo step the engine recorded: one per step.
pub const LOCAL_ORIGIN: &str = "local";

/// The origin of the commit a flush makes for a change the engine recorded no undo step for: an
/// undo passes over it as over another replica's.
pub const PLAIN_ORIGIN: &str = "plain";

/// The origin of the commits that write records nothing removes, apart from the rest of a flush:
/// inserted lines, styles by content and the tiles a sheet has cells in. Another replica's cells
/// may use them, so an undo leaves them alone.
pub const RECORD_ORIGIN: &str = "record";

/// The origin of the commits that write back the ids and table names an apply gave entries two
/// replicas added at once with the same: an undo leaves them alone, as no one made them.
pub const REPAIR_ORIGIN: &str = "repair";

pub const UNDO_ORIGIN: &str = "undo";

pub const HEAL_ORIGIN: &str = "heal";

/// Past this many changed cells in pending imports (a room's first load), an apply reads every
/// sheet again instead of the cells one by one.
const RELOAD_ABOVE: usize = 50_000;

#[derive(Debug)]
pub enum Error {
    /// Loro refused an operation or an update.
    Loro(String),
    /// Loro panicked on an update: the document can no longer be used.
    Panic,
    /// The room's document has another schema.
    Schema(i64),
    /// Seeding needs an empty document.
    NotEmpty,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Loro(e) => write!(f, "the co-editing document refused a change: {e}"),
            Error::Panic => write!(f, "the co-editing document broke on an update"),
            Error::Schema(s) => write!(f, "the room's workbook has schema {s}, and this GridCraft reads schema {SCHEMA}"),
            Error::NotEmpty => write!(f, "the room already holds a workbook"),
        }
    }
}

impl std::error::Error for Error {}

fn loro<T>(r: Result<T, loro::LoroError>) -> Result<T, Error> {
    r.map_err(|e| Error::Loro(e.to_string()))
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The byte side of a replica, which a host can hold apart from the model: the document, how much
/// of this replica's own history it has already handed out, and the bytes that travel apart from
/// the document ([`crate::media`]). Clones share all three.
#[derive(Clone)]
pub struct Link {
    doc: LoroDoc,
    taken: Arc<AtomicI32>,
    media: Arc<Mutex<Media>>,
}

impl Default for Link {
    fn default() -> Self {
        Link::new()
    }
}

impl Link {
    /// A new empty document. Loro gives it a random peer id, so no two sessions share one.
    pub fn new() -> Link {
        Link { doc: LoroDoc::new(), taken: Arc::new(AtomicI32::new(0)), media: Arc::default() }
    }

    /// The bytes this replica wrote a hash for since the last call, by that sha256 in hex:
    /// for the host to put in the room's media store, before the update that names them is sent.
    pub fn take_media(&self) -> Vec<(String, Arc<Vec<u8>>)> {
        lock(&self.media).take_outbox()
    }

    /// The hashes the document names whose bytes this replica lacks: for the host to fetch from the
    /// room's media store and hand to [`Link::put_media`]. Until then pictures show empty, and a
    /// file saved from here lacks the parts GridCraft doesn't edit.
    pub fn missing_media(&self) -> Vec<String> {
        lock(&self.media).missing()
    }

    /// Takes `bytes` as the bytes `sha256` names; the next apply gives them to what lacked them.
    /// Returns `false`, taking nothing, when they aren't its bytes.
    pub fn put_media(&self, sha256: &str, bytes: Vec<u8>) -> bool {
        lock(&self.media).put(sha256, bytes)
    }

    pub fn peer(&self) -> u64 {
        self.doc.peer_id()
    }

    /// The encoded version vector; empty for a document with no history.
    pub fn version(&self) -> Vec<u8> {
        let vv = self.doc.oplog_vv();
        if vv.is_empty() { Vec::new() } else { vv.encode() }
    }

    /// Imports an update or snapshot from another replica. A replica attached to this document
    /// takes it into its model at its next apply.
    pub fn import(&self, bytes: &[u8]) -> Result<(), Error> {
        match catch_unwind(AssertUnwindSafe(|| self.doc.import(bytes))) {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(e)) => Err(Error::Loro(e.to_string())),
            Err(_) => Err(Error::Panic),
        }
    }

    fn own_end(&self) -> i32 {
        self.doc.oplog_vv().get(&self.doc.peer_id()).copied().unwrap_or(0)
    }

    /// Whether [`Link::take_local`] would return something.
    pub fn has_local(&self) -> bool {
        self.own_end() > self.taken.load(Ordering::Relaxed)
    }

    /// This replica's changes not taken yet, as one update.
    pub fn take_local(&self) -> Option<Vec<u8>> {
        self.doc.commit();
        let peer = self.doc.peer_id();
        let mut from = self.doc.oplog_vv();
        let end = from.get(&peer).copied().unwrap_or(0);
        let taken = self.taken.load(Ordering::Relaxed);
        if end <= taken {
            return None;
        }
        if taken == 0 {
            from.remove(&peer);
        } else {
            from.insert(peer, taken);
        }
        let bytes = self.doc.export(ExportMode::updates(&from)).ok()?;
        self.taken.store(end, Ordering::Relaxed);
        Some(bytes)
    }

    /// The whole document as a snapshot.
    pub fn snapshot(&self) -> Result<Vec<u8>, Error> {
        self.doc.export(ExportMode::Snapshot).map_err(|e| Error::Loro(e.to_string()))
    }

    pub fn doc(&self) -> &LoroDoc {
        &self.doc
    }
}

#[derive(Default)]
struct Inbox {
    reload: bool,
    meta: bool,
    sheets: bool,
    workbook: BTreeSet<String>,
    sheet_keys: BTreeMap<String, BTreeSet<String>>,
    axes: BTreeSet<String>,
    formats: BTreeMap<(String, bool), BTreeSet<String>>,
    cells: BTreeMap<(String, (u32, u32)), BTreeSet<String>>,
    cell_count: usize,
    entries: BTreeMap<String, BTreeSet<&'static str>>,
    names: bool,
    changed: Vec<(String, String)>,
    ledger: Vec<String>,
    local: bool,
}

impl Inbox {
    fn is_empty(&self) -> bool {
        !self.reload
            && !self.meta
            && !self.sheets
            && self.workbook.is_empty()
            && self.sheet_keys.is_empty()
            && self.axes.is_empty()
            && self.formats.is_empty()
            && self.cells.is_empty()
            && self.entries.is_empty()
            && self.ledger.is_empty()
            && !self.names
    }

    fn take(&mut self, e: &DiffEvent<'_>) {
        if (e.triggered_by != EventTriggerKind::Import && !self.local) || self.reload {
            return;
        }
        for c in &e.events {
            let ContainerID::Root { name, .. } = c.target else { continue };
            let Some(root) = schema::parse_root(name) else { continue };
            let keys = || -> Vec<String> {
                match &c.diff {
                    Diff::Map(m) => m.updated.keys().map(|k| k.to_string()).collect(),
                    _ => Vec::new(),
                }
            };
            let tracked = |inbox: &mut Inbox, keys: &[String]| inbox.changed.extend(keys.iter().map(|k| (name.to_string(), k.clone())));
            match root {
                Root::Meta => self.meta = true,
                Root::Sheets => self.sheets = true,
                Root::Workbook => {
                    let keys = keys();
                    tracked(self, &keys);
                    self.workbook.extend(keys);
                }
                Root::Styles | Root::Tiles(_) => {}
                Root::Undone => self.ledger.extend(keys()),
                Root::Names => {
                    tracked(self, &keys());
                    self.names = true;
                }
                Root::Objects(id) | Root::Attached(id) => {
                    let keys = keys();
                    tracked(self, &keys);
                    let all: &[&'static str] = if matches!(root, Root::Objects(_)) { SHEET_LISTS } else { SHEET_ATTACHED };
                    let fields = keys.iter().filter_map(|k| all.iter().copied().find(|f| k.split_once('/').is_some_and(|(x, _)| x == *f)));
                    self.entries.entry(id.to_string()).or_default().extend(fields);
                }
                Root::Sheet(id) => {
                    let keys = keys();
                    tracked(self, &keys);
                    self.sheet_keys.entry(id.to_string()).or_default().extend(keys);
                }
                Root::Axis(id, _, _) => {
                    self.axes.insert(id.to_string());
                }
                Root::Format(id, rows) => self.formats.entry((id.to_string(), rows)).or_default().extend(keys()),
                Root::Cells(id, tile) => {
                    let keys = keys();
                    self.cell_count = self.cell_count.saturating_add(keys.len());
                    self.cells.entry((id.to_string(), tile)).or_default().extend(keys);
                }
            }
        }
        if self.cell_count > RELOAD_ABOVE {
            *self = Inbox { reload: true, ..Inbox::default() };
        }
    }
}

/// What an apply changed, for recalculation and for what the engine keeps by position.
#[derive(Debug, Default)]
pub struct Applied {
    /// Cells whose content changed, by sheet index in the new model.
    pub cells: Vec<(usize, CellRef)>,
    /// Sheets, names or other workbook-wide parts changed: recalculate everything.
    pub structure: bool,
    /// Macros arrived as JSON entries (`Workbook::macros_read`) for the engine to load.
    pub macros: bool,
    /// Rows and columns other replicas inserted or deleted, by sheet index in the new model, as
    /// the edits that made them here: selections and other positions follow them.
    pub edits: Vec<(usize, Vec<Edit>)>,
    /// Formulas the engine's edit left other than the document reads them now; each was set to
    /// what the document gives.
    pub redecoded: usize,
    pub notices: BTreeSet<Notice>,
}

type Moved = HashMap<String, (Lines, Vec<Edit>)>;

type Fragile = HashMap<String, HashSet<(Line, Line)>>;

fn note(fragile: &mut Fragile, id: &str, at: (&Line, &Line), is: bool) {
    if is {
        fragile.entry(id.to_string()).or_default().insert((at.0.clone(), at.1.clone()));
    } else if let Some(set) = fragile.get_mut(id) {
        set.remove(&(at.0.clone(), at.1.clone()));
    }
}

#[derive(Clone, Debug)]
struct Lines {
    rows: Axis,
    cols: Axis,
}

impl Lines {
    fn plain() -> Lines {
        Lines { rows: Axis::new(MAX_ROWS), cols: Axis::new(MAX_COLS) }
    }

    fn read(doc: &LoroDoc, id: &str) -> Lines {
        Lines { rows: axis::Maps::of(doc, id, true).read(MAX_ROWS), cols: axis::Maps::of(doc, id, false).read(MAX_COLS) }
    }

    fn axis(&self, rows: bool) -> &Axis {
        if rows { &self.rows } else { &self.cols }
    }
}

fn sheet_names(ids: &HashMap<u64, String>, wb: &Workbook) -> Vec<(String, String)> {
    wb.sheets.iter().filter_map(|s| Some((ids.get(&s.uid.get())?.clone(), s.name.clone()))).collect()
}

fn model_ids(ids: &HashMap<u64, String>, wb: &Workbook) -> Vec<String> {
    wb.sheets.iter().map(|s| ids.get(&s.uid.get()).cloned().unwrap_or_default()).collect()
}

fn book<'a>(names: &'a [(String, String)], lines: impl Fn(&str) -> Option<&'a Lines>) -> Book<'a> {
    let sheets = names
        .iter()
        .filter_map(|(id, name)| {
            let l = lines(id)?;
            Some(SheetLines { id, name, rows: &l.rows, cols: &l.cols })
        })
        .collect();
    Book { sheets }
}

fn cell_text(styles: &mut Styles, table: &StyleTable, cell: &Cell, id: &str, book: &Book<'_>) -> String {
    let style = styles.name(table, cell.style);
    let host = book.sheets.iter().find(|s| s.id == id);
    cells::encode(cell, style.as_ref().map(|n| n.key.as_str()), |f| f.with_expr(|e| formula::encode(&f.text, Some(e), host?, book)).flatten())
}

fn line_edit(e: &Edit) -> Option<(bool, u32, u32, bool)> {
    match e {
        Edit::Insert { axis, at, count } => Some((*axis == EditAxis::Rows, *at, *count, true)),
        Edit::Delete { axis, at, count } => Some((*axis == EditAxis::Rows, *at, *count, false)),
        _ => None,
    }
}

fn with_line(at: CellRef, rows: bool, v: u32) -> CellRef {
    if rows { CellRef::new(v, at.col) } else { CellRef::new(at.row, v) }
}

fn forward(at: CellRef, edits: &[Edit]) -> Option<CellRef> {
    let mut at = at;
    for (rows, start, count, insert) in edits.iter().filter_map(line_edit) {
        let v = if rows { at.row } else { at.col };
        let moved = if v < start {
            v
        } else if insert {
            v.checked_add(count)?
        } else if v - start < count {
            return None;
        } else {
            v - count
        };
        at = with_line(at, rows, moved);
        if !at.is_valid() {
            return None;
        }
    }
    Some(at)
}

fn backward(at: CellRef, edits: &[Edit]) -> Option<CellRef> {
    let mut at = at;
    for (rows, start, count, insert) in edits.iter().rev().filter_map(line_edit) {
        let v = if rows { at.row } else { at.col };
        let was = if v < start {
            v
        } else if !insert {
            v.checked_add(count)?
        } else if v - start < count {
            return None;
        } else {
            v - count
        };
        at = with_line(at, rows, was);
    }
    Some(at)
}

struct CanMemo {
    version: loro::VersionVector,
    undo_len: usize,
    redo_len: usize,
    undo: bool,
    redo: bool,
}

/// A workbook's replica in a room.
pub struct Replica {
    link: Link,
    synced: Arc<Workbook>,
    ids: HashMap<u64, String>,
    next_sheet: u64,
    next_line: u64,
    styles: Styles,
    written_styles: HashSet<String>,
    lines: HashMap<String, Lines>,
    fragile: Fragile,
    keys: HashMap<String, ListKeys>,
    /// Places in each sheet's objects the document keeps as positions or sizes ([`ranges`]).
    kept: HashMap<String, usize>,
    name_keys: Vec<Entry>,
    file_parts: Held,
    next_entry: u64,
    restate: Vec<Restate>,
    new_tiles: Vec<(String, String)>,
    journal: Journal,
    undo_stack: Vec<Step>,
    redo_stack: Vec<Step>,
    can: std::cell::RefCell<Option<CanMemo>>,
    mend: bool,
    tracker: Tracker,
    pending: Pending,
    inbox: Arc<Mutex<Inbox>>,
    events: Option<loro::Subscription>,
}

struct Restate {
    sheet: String,
    field: &'static str,
    key: String,
    was: String,
}

impl Replica {
    fn new(link: Link, synced: Arc<Workbook>) -> Replica {
        Replica {
            journal: Journal::default(),
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            can: std::cell::RefCell::new(None),
            mend: true,
            new_tiles: Vec::new(),
            link,
            synced,
            ids: HashMap::new(),
            next_sheet: 0,
            next_line: 0,
            styles: Styles::default(),
            written_styles: HashSet::new(),
            lines: HashMap::new(),
            fragile: Fragile::new(),
            keys: HashMap::new(),
            kept: HashMap::new(),
            name_keys: Vec::new(),
            file_parts: Held::default(),
            next_entry: 0,
            restate: Vec::new(),
            tracker: Tracker::default(),
            pending: Pending::default(),
            inbox: Arc::new(Mutex::new(Inbox::default())),
            events: None,
        }
    }

    /// Starts collecting what imports change. Loro builds an event for every container a commit
    /// touches once anything listens, so seeding listens only after its writes.
    fn listen(&mut self) {
        let sink = self.inbox.clone();
        self.events = Some(self.link.doc.subscribe_root(Arc::new(move |e: DiffEvent<'_>| lock(&sink).take(&e))));
    }

    /// Starts a room from `wb`: writes all of it to the empty document. Only one replica of a room
    /// ever seeds; a second seed of the same file would give every sheet and cell twice.
    /// Returns what co-editors will not get, for the person to be told.
    pub fn seed(link: Link, wb: Arc<Workbook>) -> Result<(Replica, Vec<String>), Error> {
        if !link.doc.oplog_vv().is_empty() {
            return Err(Error::NotEmpty);
        }
        let mut r = Replica::new(link, wb.clone());
        let meta = r.link.doc.get_map(schema::META);
        loro(meta.insert(SCHEMA_KEY, i64::from(SCHEMA)))?;
        let blank = Workbook { sheets: Vec::new(), ..Workbook::new() };
        r.write(&blank, &wb, (&[], &[]), None, true)?;
        let mut left_out = left_out(&wb);
        let parts = FileParts::of(&wb, &r.ids);
        if !parts.is_empty() {
            match parts.pack() {
                Some(blob) => {
                    let hash = lock(&r.link.media).keep_blob(blob);
                    loro(meta.insert(FILE_PARTS_KEY, hash))?;
                }
                None => left_out.push(FILE_PARTS_LEFT_OUT.to_string()),
            }
        }
        r.file_parts = Held::Here(parts);
        if !left_out.is_empty() {
            loro(meta.insert(LEFT_OUT_KEY, left_out.join("\n")))?;
        }
        r.link.doc.set_next_commit_origin(PLAIN_ORIGIN);
        r.link.doc.commit();
        r.tracker.reset(&r.link.doc);
        r.listen();
        Ok((r, left_out))
    }

    /// Joins a room: reads the model from what the document holds (nothing yet, for a room whose
    /// first update hasn't arrived: then a placeholder sheet, written only once it is edited or
    /// another sheet is added beside it). `finish` prepares the model as the engine prepares a
    /// workbook read from a file.
    pub fn join(link: Link, finish: impl FnOnce(&mut Workbook)) -> Result<(Replica, Arc<Workbook>), Error> {
        if let Some(s) = room_schema(&link.doc)
            && s != i64::from(SCHEMA)
        {
            return Err(Error::Schema(s));
        }
        let mut r = Replica::new(link, Arc::new(Workbook::new()));
        r.listen();
        let mut wb = (*r.synced).clone();
        r.reload(&mut wb);
        r.receive_file_parts(&mut wb);
        r.tracker.reset(&r.link.doc);
        finish(&mut wb);
        r.synced = Arc::new(wb);
        let synced = r.synced.clone();
        Ok((r, synced))
    }

    pub fn link(&self) -> &Link {
        &self.link
    }

    /// What the workbook this room was seeded from held that the room doesn't, as its seed said
    /// it, or that this replica can't read: everyone who joins is told, not only the person who
    /// seeded it.
    pub fn left_out(&self) -> Vec<String> {
        let said = map_string(&self.link.doc.get_map(schema::META), LEFT_OUT_KEY).unwrap_or_default();
        let mut left_out: Vec<String> = said.lines().map(str::to_string).collect();
        if self.file_parts_unreadable() {
            left_out.push(FILE_PARTS_LEFT_OUT.to_string());
        }
        left_out
    }

    /// Whether the room names parts of its file that can't be used, so a save from here lacks them.
    pub fn file_parts_unreadable(&self) -> bool {
        matches!(self.file_parts, Held::Unreadable)
    }

    /// Gives `wb` the parts of the room's file once the document names them and their bytes are
    /// here; until then their hash is among [`Link::missing_media`]. Returns whether that changed
    /// what this replica holds.
    fn receive_file_parts(&mut self, wb: &mut Workbook) -> bool {
        if !matches!(self.file_parts, Held::Waiting) {
            return false;
        }
        let Some(hash) = map_string(&self.link.doc.get_map(schema::META), FILE_PARTS_KEY) else { return false };
        self.file_parts = if media::is_hash(&hash) {
            let Some(blob) = lock(&self.link.media).blob(&hash) else { return false };
            FileParts::unpack(&blob).map_or(Held::Unreadable, Held::Here)
        } else {
            Held::Unreadable
        };
        if let Held::Here(parts) = &self.file_parts {
            parts.attach(wb, &self.ids);
        }
        true
    }

    /// The sheet to read the room's sheet `id` into when the model has none for it.
    fn unread_sheet(&self, id: &str, name: &str) -> Sheet {
        let preserved = if let Held::Here(parts) = &self.file_parts { parts.sheet(id) } else { None };
        Sheet { preserved, ..Sheet::new(name) }
    }

    /// The model the document last matched.
    pub fn synced(&self) -> &Arc<Workbook> {
        &self.synced
    }

    /// Whether imports changed the document, or bytes it lacked arrived, since the last apply.
    pub fn pending(&self) -> bool {
        !lock(&self.inbox).is_empty() || lock(&self.link.media).has_arrived()
    }

    /// Writes what `model` changed since the last flush or apply, as one commit with origin
    /// [`LOCAL_ORIGIN`]. `edits` are the rows and columns inserted and deleted since, by sheet uid,
    /// in the order they were made (other edits among them are skipped): they are written as what
    /// they are, so the cells they move keep their keys. `moved` are the sheets, by uid, whose
    /// cells were sorted or moved by position since: the commit says so, for whoever typed there
    /// at the same time to be told. Returns whether the model had changed.
    pub fn flush(&mut self, model: &Arc<Workbook>, edits: &[(u64, Edit)], moved: &[u64], step: Option<&str>) -> Result<bool, Error> {
        self.write_back()?;
        if Arc::ptr_eq(model, &self.synced) {
            return Ok(false);
        }
        let old = self.synced.clone();
        let names = self.write(&old, model, (edits, moved), step, false)?;
        self.synced = model.clone();
        if names && self.names_differ(model) {
            lock(&self.inbox).sheets = true;
        }
        Ok(true)
    }

    /// Whether undo would change anything now: some step of this replica's whose entries still
    /// hold what it wrote.
    pub fn can_undo(&self) -> bool {
        self.can(false)
    }

    pub fn can_redo(&self) -> bool {
        self.can(true)
    }

    fn can(&self, redo: bool) -> bool {
        let (vv, undo_len, redo_len) = (self.link.doc.oplog_vv(), self.undo_stack.len(), self.redo_stack.len());
        let mut memo = self.can.borrow_mut();
        if let Some(m) = &*memo
            && m.version == vv
            && (m.undo_len, m.redo_len) == (undo_len, redo_len)
        {
            return if redo { m.redo } else { m.undo };
        }
        let (a, b) = (self.first_effective(false).is_some(), self.first_effective(true).is_some());
        *memo = Some(CanMemo { version: vv, undo_len, redo_len, undo: a, redo: b });
        if redo { b } else { a }
    }

    fn first_effective(&self, redo: bool) -> Option<usize> {
        let doc = &self.link.doc;
        let normal = read_normal(doc);
        let mut styles = Styles::default();
        let mut cx = undo::Ctx::new(doc, &mut styles, &normal);
        let stack = if redo { &self.redo_stack } else { &self.undo_stack };
        let list = doc.get_movable_list(schema::SHEETS);
        stack.iter().rposition(|step| {
            undo::plan(&mut cx, step, "probe", true).effective || lists_apply(&list, &step.lists, true).is_ok_and(|(_, effective)| effective)
        })
    }

    /// Undoes this replica's last step that still has an effect (`redo`: redoes the last one
    /// undone), leaving what other replicas changed since, and takes the result into `model` as
    /// [`Replica::apply`] takes an import. Flush and apply first. Returns the new model and the
    /// step's label; `None` when no step with an effect was left.
    pub fn undo(
        &mut self,
        model: &Arc<Workbook>,
        redo: bool,
        structural: impl FnMut(&mut Workbook, usize, &[Edit]) -> bool,
        finish: impl FnOnce(&mut Workbook, &Applied),
    ) -> Result<Option<(Arc<Workbook>, String)>, Error> {
        lock(&self.inbox).local = true;
        let done = self.undo_steps(redo);
        let inbox = std::mem::take(&mut *lock(&self.inbox));
        let Some(label) = done? else { return Ok(None) };
        let mut wb = (**model).clone();
        let applied = if inbox.reload { self.reload(&mut wb) } else { self.apply_changes(&mut wb, &inbox, structural) };
        let doc = self.link.doc.clone();
        if inbox.reload {
            self.tracker.reset(&doc);
        } else {
            self.tracker.committed(&doc, Pending { writes: inbox.changed, ..Pending::default() });
        }
        finish(&mut wb, &applied);
        self.synced = Arc::new(wb);
        Ok(Some((self.synced.clone(), label)))
    }

    fn undo_steps(&mut self, redo: bool) -> Result<Option<String>, Error> {
        let Some(at) = self.first_effective(redo) else { return Ok(None) };
        let doc = self.link.doc.clone();
        let normal = read_normal(&doc);
        let peer = self.link.peer();
        let list = doc.get_movable_list(schema::SHEETS);
        let mut label = None;
        let mut made: Vec<Step> = Vec::new();
        let mut entries: Vec<Write> = Vec::new();
        let mut plans = Vec::new();
        while (if redo { self.redo_stack.len() } else { self.undo_stack.len() }) > at {
            let step = if redo { self.redo_stack.pop() } else { self.undo_stack.pop() }.expect("a step above the effective one");
            let id = self.journal.fresh(peer);
            let mut cx = undo::Ctx::new(&doc, &mut self.styles, &normal);
            let mut plan = undo::plan(&mut cx, &step, &id, false);
            let last = (if redo { self.redo_stack.len() } else { self.undo_stack.len() }) == at;
            plan.inverse.lists = lists_apply(&list, &step.lists, !last)?.0;
            if last {
                label = Some(step.label.clone());
                entries.append(&mut plan.writes);
            } else {
                plan.writes.clear();
            }
            plans.push(plan);
        }
        self.write_records(&doc)?;
        for plan in &plans {
            loro(undo::put_ledger(&doc, plan))?;
        }
        loro(undo::write_entries(&doc, &entries))?;
        doc.set_next_commit_origin(UNDO_ORIGIN);
        doc.commit();
        for plan in plans {
            made.push(plan.inverse);
        }
        let other = if redo { &mut self.undo_stack } else { &mut self.redo_stack };
        other.extend(made);
        Ok(label)
    }

    fn write_back(&mut self) -> Result<(), Error> {
        if self.restate.is_empty() {
            return Ok(());
        }
        let doc = self.link.doc.clone();
        let synced = self.synced.clone();
        let mut written = Vec::new();
        for r in std::mem::take(&mut self.restate) {
            let Some(si) = self.index_of(&synced, &r.sheet) else { continue };
            let Some((at, entry)) = self.keys.get(&r.sheet).and_then(|k| k.get(r.field)?.iter().enumerate().find(|(_, e)| e.key == r.key)) else {
                continue;
            };
            let json = sheet_json(&self.link.media, &synced.sheets[si], true);
            let Some(v) = json.get(r.field).and_then(|l| l.get(at)) else { continue };
            let sheets = sheet_names(&self.ids, &synced);
            let lines = &self.lines;
            let book = book(&sheets, |id| lines.get(id));
            let host = book.sheets.iter().find(|s| s.id == r.sheet.as_str());
            let v = host.map_or_else(|| v.clone(), |h| ranges::list(r.field, &Json::Array(vec![v.clone()]), h, &book).0[0].clone());
            let mut w = Blocks::new(&doc, &self.link.media, schema::objects_root(&r.sheet), &mut written, None);
            loro(blocks::restate(&mut w, r.field, &r.key, (entry.z, &v), &r.was))?;
        }
        if !written.is_empty() {
            doc.set_next_commit_origin(REPAIR_ORIGIN);
            doc.commit();
        }
        Ok(())
    }

    fn repair(&mut self, wb: &mut Workbook) -> bool {
        let changed = blocks::repair_ids(wb);
        let doc = &self.link.doc;
        let mut restate: Vec<Restate> = Vec::new();
        for (si, field, at) in changed.iter().copied() {
            let Some(sheet) = self.ids.get(&wb.sheets[si].uid.get()) else { continue };
            let Some(key) = self.keys.get(sheet).and_then(|k| k.get(field)?.get(at)).map(|e| e.key.clone()) else { continue };
            let Some(was) = map_string(&doc.get_map(&*schema::objects_root(sheet)), &format!("{field}/{key}")) else { continue };
            if !restate.iter().any(|r| r.sheet == *sheet && r.field == field && r.key == key) {
                restate.push(Restate { sheet: sheet.clone(), field, key, was });
            }
        }
        self.restate = restate;
        !changed.is_empty()
    }

    /// Whether a sheet of `model` shows another name than the document gives it: a name this
    /// replica wrote that another replica's sheet also has. The next apply renames it.
    fn names_differ(&self, model: &Workbook) -> bool {
        let doc = &self.link.doc;
        let ids = sheet_ids(doc);
        let names = display_names(&ids.iter().map(|id| sheet_name(doc, id)).collect::<Vec<_>>());
        let shown: HashMap<&String, &String> = ids.iter().zip(&names).collect();
        model.sheets.iter().any(|s| self.ids.get(&s.uid.get()).and_then(|id| shown.get(id)).is_some_and(|name| **name != s.name))
    }

    /// Takes what imports changed into `model`. Flush first: a change still only in the model
    /// would be overwritten. Rows and columns other replicas inserted or deleted are made with
    /// `structural`, the engine's own edit (on the sheet at that index: it moves the cells and
    /// everything else placed on the sheet and rewrites the references); `false` when it refused,
    /// and the workbook is read again. `finish` recalculates and prepares the new model as the
    /// engine does after an edit. `None` when nothing arrived.
    pub fn apply(
        &mut self,
        model: &Arc<Workbook>,
        structural: impl FnMut(&mut Workbook, usize, &[Edit]) -> bool,
        finish: impl FnOnce(&mut Workbook, &Applied),
    ) -> Result<Option<Arc<Workbook>>, Error> {
        self.heal_imports()?;
        let mut inbox = std::mem::take(&mut *lock(&self.inbox));
        let arrived = lock(&self.link.media).take_arrived();
        let bytes_arrived = arrived.is_some();
        for (sheet, field) in arrived.into_iter().flatten() {
            inbox.entries.entry(sheet).or_default().insert(field);
        }
        if inbox.is_empty() && !bytes_arrived {
            return Ok(None);
        }
        if let Some(s) = room_schema(&self.link.doc)
            && s != i64::from(SCHEMA)
        {
            return Err(Error::Schema(s));
        }
        let mut wb = (**model).clone();
        let normal_changed = inbox.meta && read_normal(&self.link.doc) != *wb.styles.get(StyleId::DEFAULT);
        let mut applied = if inbox.reload || normal_changed {
            let applied = self.reload(&mut wb);
            self.tracker.reset(&self.link.doc);
            applied
        } else {
            let mut applied = self.apply_changes(&mut wb, &inbox, structural);
            applied.notices = self.tracker.notices(
                &self.link.doc,
                &inbox.changed,
                |sheet| self.kept.get(sheet).is_some_and(|n| *n > 0),
                |sheet, rows| self.lines.get(sheet).map(|l| l.axis(rows)),
            );
            for (id, keys) in &self.keys {
                let differing = keys.get(blocks::SHADOWED).into_iter().flatten().filter(|e| !e.enc.is_null());
                let merges: Vec<String> = differing.map(|e| format!("merges/{}", e.key)).collect();
                if self.tracker.hidden(&schema::objects_root(id), merges.iter().map(String::as_str)) {
                    applied.notices.insert(Notice::ObjectReplaced);
                }
            }
            applied
        };
        if self.receive_file_parts(&mut wb) && self.file_parts_unreadable() {
            applied.notices.insert(Notice::FilePartsUnreadable);
        }
        finish(&mut wb, &applied);
        self.synced = Arc::new(wb);
        Ok(Some(self.synced.clone()))
    }

    /// Whether this replica may write to the document without being asked: an apply puts back
    /// entries that hold a write its author undid. Off for a session that only reads.
    pub fn set_mend(&mut self, on: bool) {
        self.mend = on;
    }

    fn heal_imports(&mut self) -> Result<(), Error> {
        let doc = self.link.doc.clone();
        if !self.mend || doc.get_map(undo::LEDGER).is_empty() {
            return Ok(());
        }
        let mut found: BTreeSet<(String, String)> = BTreeSet::new();
        {
            let inbox = lock(&self.inbox);
            if inbox.reload {
                return Ok(());
            }
            found.extend(inbox.changed.iter().cloned());
            for ((id, tile), keys) in &inbox.cells {
                let root = schema::cells_root(id, *tile);
                found.extend(keys.iter().map(|k| (root.clone(), k.clone())));
            }
            for ((id, rows), keys) in &inbox.formats {
                let root = schema::format_root(id, *rows);
                found.extend(keys.iter().map(|k| (root.clone(), k.clone())));
            }
            for k in &inbox.ledger {
                if let Some((_, root, key)) = undo::parse_entry(k) {
                    found.insert((root.to_string(), key.to_string()));
                }
            }
        }
        let normal = read_normal(&doc);
        let mut cx = undo::Ctx::new(&doc, &mut self.styles, &normal);
        let writes: Vec<Write> =
            found.into_iter().filter_map(|(root, key)| Some(Write { raw: undo::heal(&mut cx, &root, &key)?, root, key })).collect();
        if writes.is_empty() {
            return Ok(());
        }
        self.write_records(&doc)?;
        lock(&self.inbox).local = true;
        let done = loro(undo::write_entries(&doc, &writes));
        doc.set_next_commit_origin(HEAL_ORIGIN);
        doc.commit();
        lock(&self.inbox).local = false;
        done?;
        let written = writes
            .into_iter()
            .filter(|w| !matches!(schema::parse_root(&w.root), Some(Root::Cells(..) | Root::Format(..))))
            .map(|w| (w.root, w.key))
            .collect();
        self.tracker.committed(&doc, Pending { writes: written, ..Pending::default() });
        Ok(())
    }

    /// A model read fresh from the document, sharing nothing with this replica's: what the main
    /// check compares the replica's model with.
    pub fn materialize(&self) -> Workbook {
        let doc = &self.link.doc;
        let mut styles = Styles::default();
        let mut wb = Workbook { sheets: Vec::new(), styles: StyleTable::with_default(read_normal(doc)), ..Workbook::new() };
        let names = room_names(doc);
        let ids: Vec<String> = names.iter().map(|(id, _)| id.clone()).collect();
        let lines: HashMap<String, Lines> = names.iter().map(|(id, _)| (id.clone(), Lines::read(doc, id))).collect();
        let book = book(&names, |id| lines.get(id));
        wb = fields::workbook_from(&wb, WORKBOOK_REST, &workbook_fields(doc, &ids, &book).0);
        for host in &book.sheets {
            let (sheet, _, _, _) = read_sheet((doc, &self.link.media), host, &book, &Sheet::new(host.name), &mut wb.styles, &mut styles);
            wb.sheets.push(Arc::new(sheet));
        }
        if wb.sheets.is_empty() {
            wb.sheets.push(Arc::new(Sheet::new("Sheet1")));
        }
        blocks::repair_ids(&mut wb);
        wb
    }

    /// The id the room knows `sheet` by, once it is written.
    pub fn sheet_id(&self, sheet: &Sheet) -> Option<&str> {
        self.ids.get(&sheet.uid.get()).map(String::as_str)
    }

    fn index_of(&self, wb: &Workbook, id: &str) -> Option<usize> {
        wb.sheets.iter().position(|s| self.ids.get(&s.uid.get()).is_some_and(|x| x == id))
    }

    /// Reads every sheet, the workbook's fields and its Normal style again, keeping each known
    /// sheet's identity and view state.
    fn reload(&mut self, wb: &mut Workbook) -> Applied {
        let doc = self.link.doc.clone();
        let active = wb.sheets.get(wb.active_sheet()).map(|s| s.uid.get());
        let local: HashMap<String, Arc<Sheet>> = wb.sheets.iter().filter_map(|s| Some((self.ids.get(&s.uid.get())?.clone(), s.clone()))).collect();
        let fresh = Workbook { sheets: Vec::new(), styles: StyleTable::with_default(read_normal(&doc)), ..wb.clone() };
        let names = room_names(&doc);
        let ids: Vec<String> = names.iter().map(|(id, _)| id.clone()).collect();
        for (id, _) in &names {
            self.lines.insert(id.clone(), Lines::read(&doc, id));
        }
        self.fragile.clear();
        self.keys.clear();
        let book = book(&names, |id| self.lines.get(id));
        let (crdt, name_keys) = workbook_fields(&doc, &ids, &book);
        *wb = fields::workbook_from(&fresh, WORKBOOK_REST, &crdt);
        self.name_keys = name_keys;
        for host in &book.sheets {
            let base = match local.get(host.id) {
                Some(s) => Sheet { name: host.name.to_string(), cells: Default::default(), ..(**s).clone() },
                None => self.unread_sheet(host.id, host.name),
            };
            let (sheet, fragile, keys, kept) = read_sheet((&doc, &self.link.media), host, &book, &base, &mut wb.styles, &mut self.styles);
            self.fragile.insert(host.id.to_string(), fragile);
            self.kept.insert(host.id.to_string(), kept);
            self.keys.insert(host.id.to_string(), keys);
            self.ids.insert(sheet.uid.get(), host.id.to_string());
            wb.sheets.push(Arc::new(sheet));
        }
        if wb.sheets.is_empty() {
            wb.sheets.push(Arc::new(Sheet::new("Sheet1")));
        }
        self.repair(wb);
        wb.set_active_sheet(active.and_then(|uid| wb.sheets.iter().position(|s| s.uid.get() == uid)).unwrap_or(0));
        Applied { structure: true, macros: !wb.macros_read.is_empty(), ..Applied::default() }
    }

    fn apply_changes(&mut self, wb: &mut Workbook, inbox: &Inbox, structural: impl FnMut(&mut Workbook, usize, &[Edit]) -> bool) -> Applied {
        let doc = self.link.doc.clone();
        let mut applied = Applied::default();
        let mut loaded: HashSet<String> = HashSet::new();
        let renamed = inbox.sheet_keys.values().any(|keys| keys.contains(NAME_KEY));
        let before = (wb.clone(), sheet_names(&self.ids, wb));
        if inbox.sheets || renamed {
            if self.sheet_returned(&doc, wb, inbox) {
                return self.reload(wb);
            }
            applied.structure = true;
            self.apply_sheet_list(&doc, wb, &mut loaded);
        }
        let Some(moved) = self.apply_lines(&doc, wb, inbox, &loaded, structural, &mut applied) else {
            return self.reload(wb);
        };
        if inbox.sheets || renamed || !moved.is_empty() {
            applied.redecoded = self.redecode(&doc, &before, wb, &moved);
        }
        if (inbox.sheets || renamed) && moved.is_empty() {
            let names = sheet_names(&self.ids, wb);
            let book_now = book(&names, |id| self.lines.get(id));
            applied.macros |=
                fields_from_doc((&doc, &self.link.media), wb, (&self.ids, &book_now), (&mut self.keys, &mut self.name_keys, &mut self.kept));
            applied.structure = true;
        }
        let read_whole: HashSet<&String> = loaded.iter().chain(moved.keys()).collect();
        for ((id, rows), keys) in &inbox.formats {
            if !read_whole.contains(id) {
                applied.structure |= self.apply_formats(&doc, wb, id, *rows, keys);
            }
        }
        let names = sheet_names(&self.ids, wb);
        let book = book(&names, |id| self.lines.get(id));
        for (id, keys) in &inbox.sheet_keys {
            let rest: Vec<&str> = SHEET_REST.iter().copied().filter(|k| keys.contains(*k) && fields::kept_whole(k)).collect();
            if rest.is_empty() || read_whole.contains(id) {
                continue;
            }
            let Some(si) = self.index_of(wb, id) else { continue };
            let Some(host) = book.sheets.iter().find(|s| s.id == id.as_str()) else { continue };
            let (crdt, _, kept) = sheet_fields(&doc, &self.link.media, (host, &book));
            self.kept.insert(id.clone(), kept);
            wb.sheets[si] = Arc::new(sheet_from(&self.link.media, &wb.sheets[si], &rest, &crdt));
            applied.structure = true;
        }
        let keys: Vec<&str> = WORKBOOK_REST.iter().copied().filter(|k| inbox.workbook.contains(*k) && *k != NAMES_FIELD).collect();
        if !keys.is_empty() {
            *wb = fields::workbook_from(wb, &keys, &read_fields(&doc.get_map(schema::WORKBOOK)));
            applied.structure = true;
            applied.macros = keys.contains(&"macros");
        }
        if inbox.names || inbox.sheets || renamed {
            let (crdt, name_keys) = workbook_fields(&doc, &model_ids(&self.ids, wb), &book);
            *wb = fields::workbook_from(wb, &[NAMES_FIELD], &crdt);
            self.name_keys = name_keys;
            applied.structure = true;
        }
        let mut entries = inbox.entries.clone();
        for r in &self.restate {
            entries.entry(r.sheet.clone()).or_default().insert(r.field);
        }
        for (id, changed) in &entries {
            if read_whole.contains(id) {
                continue;
            }
            let (Some(si), Some(host)) = (self.index_of(wb, id), book.sheets.iter().find(|s| s.id == id.as_str())) else { continue };
            let (crdt, keys, kept) = sheet_fields(&doc, &self.link.media, (host, &book));
            self.kept.insert(id.clone(), kept);
            let take: Vec<&str> = changed.iter().copied().collect();
            wb.sheets[si] = Arc::new(sheet_from(&self.link.media, &wb.sheets[si], &take, &crdt));
            self.keys.insert(id.clone(), keys);
            applied.structure |= inbox.entries.contains_key(id);
        }
        let styles_map = doc.get_map(schema::STYLES);
        let mut interned: HashMap<String, StyleId> = HashMap::new();
        for ((id, tile), keys) in &inbox.cells {
            if loaded.contains(id) {
                continue;
            }
            let (Some(si), Some(host)) = (self.index_of(wb, id), book.sheets.iter().find(|s| s.id == id.as_str())) else { continue };
            let map = doc.get_map(&*schema::cells_root(id, *tile));
            let sheet = Arc::make_mut(&mut wb.sheets[si]);
            for key in keys {
                let (Some(at), Some((row, col))) = (located(host, key, *tile), schema::parse_cell_key(key)) else { continue };
                let (cell, fragile) = map_string(&map, key).map_or((None, false), |text| {
                    let cache = &mut self.styles;
                    cell_from(&text, (at, Some(host)), &book, &mut wb.styles, &mut interned, |k| cache.style(k, || map_string(&styles_map, k)))
                });
                note(&mut self.fragile, id, (&row, &col), fragile && cell.is_some());
                match cell {
                    Some(cell) => sheet.cells.set(at, cell),
                    None => {
                        sheet.cells.remove(at);
                    }
                }
                applied.cells.push((si, at));
            }
        }
        applied.structure |= self.repair(wb);
        applied
    }

    fn apply_formats(&mut self, doc: &LoroDoc, wb: &mut Workbook, id: &str, rows: bool, keys: &BTreeSet<String>) -> bool {
        let (Some(si), Some(lines)) = (self.index_of(wb, id), self.lines.get(id)) else { return false };
        let axis = lines.axis(rows);
        let map = doc.get_map(&*schema::format_root(id, rows));
        let styles_map = doc.get_map(schema::STYLES);
        let sheet = Arc::make_mut(&mut wb.sheets[si]);
        for key in keys {
            let Some(i) = Line::parse(key).and_then(|l| axis.index_of(&l)) else { continue };
            let cache = &mut self.styles;
            let info = map_string(&map, key).and_then(|t| fields::line_from(&t, &mut wb.styles, |k| cache.style(k, || map_string(&styles_map, k))));
            let target = if rows { &mut sheet.rows } else { &mut sheet.cols };
            match info {
                Some(info) => target.insert(i, info),
                None => target.remove(&i),
            };
        }
        true
    }

    fn sheet_returned(&self, doc: &LoroDoc, wb: &Workbook, inbox: &Inbox) -> bool {
        let here: HashSet<&String> = wb.sheets.iter().filter_map(|s| self.ids.get(&s.uid.get())).collect();
        let named = |id: &String| inbox.sheet_keys.get(id).is_some_and(|keys| keys.contains(NAME_KEY));
        sheet_ids(doc).iter().any(|id| !here.contains(id) && (self.lines.contains_key(id) || !named(id)))
    }

    fn apply_sheet_list(&mut self, doc: &LoroDoc, wb: &mut Workbook, loaded: &mut HashSet<String>) {
        let active = wb.sheets.get(wb.active_sheet()).map(|s| (s.uid.get(), wb.active_sheet()));
        let by_id: HashMap<String, Arc<Sheet>> = wb.sheets.iter().filter_map(|s| Some((self.ids.get(&s.uid.get())?.clone(), s.clone()))).collect();
        let names = room_names(doc);
        for (id, _) in &names {
            if !by_id.contains_key(id) {
                self.lines.insert(id.clone(), Lines::read(doc, id));
            }
        }
        let book = book(&names, |id| self.lines.get(id));
        let mut sheets = Vec::with_capacity(names.len());
        for (id, name) in &names {
            let sheet = match by_id.get(id) {
                Some(s) if s.name == *name => s.clone(),
                Some(s) => Arc::new(Sheet { name: name.clone(), ..(**s).clone() }),
                None => {
                    let Some(host) = book.sheets.iter().find(|s| s.id == id.as_str()) else { continue };
                    let (sheet, fragile, keys, kept) =
                        read_sheet((doc, &self.link.media), host, &book, &self.unread_sheet(id, name), &mut wb.styles, &mut self.styles);
                    self.fragile.insert(id.clone(), fragile);
                    self.kept.insert(id.clone(), kept);
                    self.keys.insert(id.clone(), keys);
                    self.ids.insert(sheet.uid.get(), id.clone());
                    loaded.insert(id.clone());
                    Arc::new(sheet)
                }
            };
            sheets.push(sheet);
        }
        if sheets.is_empty() {
            let placeholder = wb.sheets.iter().find(|s| !self.ids.contains_key(&s.uid.get())).cloned();
            sheets.push(placeholder.unwrap_or_else(|| Arc::new(Sheet::new("Sheet1"))));
        }
        wb.sheets = sheets;
        let at = active.map_or(0, |(uid, i)| wb.sheets.iter().position(|s| s.uid.get() == uid).unwrap_or(i.min(wb.sheets.len() - 1)));
        wb.set_active_sheet(at);
    }

    fn apply_lines(
        &mut self,
        doc: &LoroDoc,
        wb: &mut Workbook,
        inbox: &Inbox,
        loaded: &HashSet<String>,
        mut structural: impl FnMut(&mut Workbook, usize, &[Edit]) -> bool,
        applied: &mut Applied,
    ) -> Option<Moved> {
        let mut moved: Moved = HashMap::new();
        for id in inbox.axes.iter().filter(|id| !loaded.contains(*id)) {
            let new = Lines::read(doc, id);
            let old = self.lines.insert(id.clone(), new.clone()).unwrap_or_else(Lines::plain);
            let mut edits = old.rows.edits_to(&new.rows, EditAxis::Rows);
            edits.extend(old.cols.edits_to(&new.cols, EditAxis::Cols));
            if !edits.is_empty() && self.index_of(wb, id).is_some() {
                moved.insert(id.clone(), (old, edits));
            }
        }
        if moved.is_empty() {
            return Some(moved);
        }
        applied.structure = true;
        let before = wb.clone();
        for (si, sheet) in before.sheets.iter().enumerate() {
            let Some((_, edits)) = self.ids.get(&sheet.uid.get()).and_then(|id| moved.get(id)) else { continue };
            if !structural(wb, si, edits) {
                return None;
            }
            applied.edits.push((si, edits.clone()));
        }
        let names = sheet_names(&self.ids, wb);
        let book_now = book(&names, |id| self.lines.get(id));
        applied.macros |= fields_from_doc((doc, &self.link.media), wb, (&self.ids, &book_now), (&mut self.keys, &mut self.name_keys, &mut self.kept));
        for (id, (old, _)) in &moved {
            let (Some(si), Some(host)) = (self.index_of(wb, id), book_now.sheets.iter().find(|s| s.id == id.as_str())) else { continue };
            let mut sheet = (*wb.sheets[si]).clone();
            sheet.rows = read_formats(doc, id, true, host.rows, &mut wb.styles, &mut self.styles);
            sheet.cols = read_formats(doc, id, false, host.cols, &mut wb.styles, &mut self.styles);
            let back = (host.rows.returned(&old.rows), host.cols.returned(&old.cols));
            if !back.0.is_empty() || !back.1.is_empty() {
                read_returned(doc, (host, &book_now), back, &mut sheet, (&mut wb.styles, &mut self.styles), &mut self.fragile);
            }
            wb.sheets[si] = Arc::new(sheet);
        }
        Some(moved)
    }

    fn redecode(&mut self, doc: &LoroDoc, (was, old_names): &(Workbook, Vec<(String, String)>), wb: &mut Workbook, moved: &Moved) -> usize {
        let names = sheet_names(&self.ids, wb);
        let lines = &self.lines;
        let old = book(old_names, |id| moved.get(id).map(|(l, _)| l).or_else(|| lines.get(id)));
        let now = book(&names, |id| lines.get(id));
        let mut stale: Vec<(usize, CellRef)> = Vec::new();
        for sheet in &was.sheets {
            let Some(id) = self.ids.get(&sheet.uid.get()) else { continue };
            let Some(si) = wb.sheets.iter().position(|s| s.uid.get() == sheet.uid.get()) else { continue };
            let (Some(host_old), Some(host_now)) = (old.sheets.iter().find(|s| s.id == id.as_str()), now.sheets.iter().find(|s| s.id == id.as_str()))
            else {
                continue;
            };
            let edits: &[Edit] = moved.get(id).map_or(&[], |(_, e)| e);
            for (q, cell) in sheet.cells.iter() {
                if cell.formula.is_none() && cell.py.is_none() {
                    continue;
                }
                let Some(at) = forward(q, edits) else { continue };
                let after = wb.sheets[si].cells.get(at);
                let reads = || {
                    let f = cell.formula.as_deref()?;
                    f.with_expr(|e| formula::encode(&f.text, Some(e), host_old, &old))
                        .flatten()
                        .and_then(|form| formula::decode(&form, Some(host_now), &now))
                        .map(|(text, _)| text)
                };
                let text = after.and_then(|c| c.formula.as_deref()).map(|f| f.text.as_str());
                if !same_cell(after, Some(cell)) || reads().is_some_and(|t| Some(t.as_str()) != text) {
                    stale.push((si, at));
                }
            }
        }
        for (id, cells) in &mut self.fragile {
            let (Some(si), Some(host)) =
                (wb.sheets.iter().position(|s| self.ids.get(&s.uid.get()) == Some(id)), now.sheets.iter().find(|s| s.id == id.as_str()))
            else {
                cells.clear();
                continue;
            };
            cells.retain(|(row, col)| match (host.rows.index_of(row), host.cols.index_of(col)) {
                (Some(r), Some(c)) => {
                    stale.push((si, CellRef::new(r, c)));
                    true
                }
                _ => false,
            });
        }
        stale.sort_unstable();
        stale.dedup();
        let styles_map = doc.get_map(schema::STYLES);
        let mut interned: HashMap<String, StyleId> = HashMap::new();
        let mut changed = 0;
        for (si, at) in stale {
            let Some(host) = self.ids.get(&wb.sheets[si].uid.get()).and_then(|id| now.sheets.iter().find(|s| s.id == id.as_str())) else { continue };
            let (Some(row), Some(col)) = (host.rows.line_at(at.row), host.cols.line_at(at.col)) else { continue };
            let tile = schema::tile_of((host.rows.root(&row), host.cols.root(&col)));
            let text = map_string(&doc.get_map(&*schema::cells_root(host.id, tile)), &schema::cell_key(&row, &col));
            let cache = &mut self.styles;
            let (cell, fragile) = text.map_or((None, false), |t| {
                cell_from(&t, (at, Some(host)), &now, &mut wb.styles, &mut interned, |k| cache.style(k, || map_string(&styles_map, k)))
            });
            note(&mut self.fragile, host.id, (&row, &col), fragile && cell.is_some());
            if same_cell(wb.sheets[si].cells.get(at), cell.as_ref()) {
                continue;
            }
            let sheet = Arc::make_mut(&mut wb.sheets[si]);
            changed += 1;
            match cell {
                Some(cell) => sheet.cells.set(at, cell),
                None => {
                    sheet.cells.remove(at);
                }
            }
        }
        changed
    }

    /// A new id for `sheet`, which the document doesn't hold yet. A sheet that comes back into the
    /// model (a restore) gets a new id too: its old one may have been deleted with its cells kept.
    fn mint_id(&mut self, sheet: &Sheet) -> String {
        let id = format!("{:x}.{}", self.link.peer(), self.next_sheet);
        self.next_sheet += 1;
        self.ids.insert(sheet.uid.get(), id.clone());
        self.lines.insert(id.clone(), Lines::plain());
        id
    }

    fn write_lines(&mut self, doc: &LoroDoc, new: &Workbook, edits: &[(u64, Edit)]) -> Result<HashMap<u64, Vec<Edit>>, Error> {
        let kept: HashSet<u64> = new.sheets.iter().map(|s| s.uid.get()).collect();
        let peer = self.link.peer();
        let mut by_sheet: HashMap<u64, Vec<Edit>> = HashMap::new();
        let mut marks: Vec<(String, bool, Line, bool)> = Vec::new();
        for (uid, e) in edits {
            let Some((rows, at, count, insert)) = line_edit(e) else { continue };
            let Some(id) = self.ids.get(uid).filter(|_| kept.contains(uid)).cloned() else { continue };
            by_sheet.entry(*uid).or_default().push(e.clone());
            let lines = self.lines.entry(id.clone()).or_insert_with(Lines::plain);
            let axis = if rows { &mut lines.rows } else { &mut lines.cols };
            if insert {
                let next = &mut self.next_line;
                let plan = axis.plan_insert(at, count, || {
                    *next += 1;
                    format!("{peer:x}.{}", *next).into()
                });
                let maps = axis::Maps::of(doc, &id, rows);
                for (line, record) in plan {
                    loro(maps.records.insert(&line, record.text()))?;
                    axis.add_record(line.clone(), record);
                    axis.set_shown(line.clone(), true);
                    marks.push((id.clone(), rows, Line::New(line), true));
                }
            } else {
                for line in axis.lines(at, count) {
                    axis.set_deleted(line.clone(), true);
                    marks.push((id.clone(), rows, line, false));
                }
            }
            axis.rebuild();
        }
        if marks.is_empty() {
            return Ok(by_sheet);
        }
        doc.set_next_commit_origin(RECORD_ORIGIN);
        doc.commit();
        for (id, rows, line, shown) in marks {
            self.pending.lines.insert(id.clone());
            let maps = axis::Maps::of(doc, &id, rows);
            let map = if shown { &maps.shown } else { &maps.deleted };
            let key = line.key();
            let was = map.get(&key).map(|_| "1".to_string());
            loro(map.insert(&key, true))?;
            self.journal.record(&schema::axis_roots(&id, rows)[if shown { 1 } else { 2 }], &key, was, Some("1".into()));
            if !shown {
                self.pending.deleted.entry((id, rows)).or_default().insert(line);
            }
        }
        Ok(by_sheet)
    }

    /// Writes what `new` changed since `old`; returns whether a sheet was added, deleted, moved or
    /// renamed.
    fn write(
        &mut self,
        old: &Workbook,
        new: &Workbook,
        (edits, moved): (&[(u64, Edit)], &[u64]),
        step: Option<&str>,
        full: bool,
    ) -> Result<bool, Error> {
        let doc = self.link.doc.clone();
        self.journal.finish();
        if let Some(label) = step {
            self.journal.begin(self.link.peer(), label);
        }
        let before: HashMap<String, Lines> =
            edits.iter().filter_map(|(uid, _)| self.ids.get(uid)).filter_map(|id| Some((id.clone(), self.lines.get(id)?.clone()))).collect();
        let edits = self.write_lines(&doc, new, edits)?;
        let normal = new.styles.get(StyleId::DEFAULT);
        if full || normal != old.styles.get(StyleId::DEFAULT) {
            let meta = doc.get_map(schema::META);
            let was = undo::raw_string(&meta, NORMAL_KEY);
            let raw = self.journal.stamp(Some(styles::json(normal)), was.as_deref());
            loro(meta.insert(NORMAL_KEY, raw.clone().unwrap_or_default()))?;
            self.journal.record(schema::META, NORMAL_KEY, was, raw);
        }
        let names = self.write_sheets(&doc, old, new, (&edits, &before))?;
        let mut keys = if full { WORKBOOK_REST.to_vec() } else { fields::workbook_changes(old, new) };
        if !edits.is_empty() && !self.name_keys.is_empty() && !keys.contains(&NAMES_FIELD) {
            keys.push(NAMES_FIELD);
        }
        if !keys.is_empty() {
            self.write_workbook(&doc, (old, new), &keys, !edits.is_empty())?;
        }
        let moved: Vec<&str> =
            moved.iter().filter_map(|u| self.ids.get(u)).filter(|id| self.pending.typed.contains(*id)).map(String::as_str).collect();
        if !moved.is_empty() {
            doc.set_next_commit_message(&format!("{}{}", schema::MOVES_MESSAGE, moved.join(",")));
        }
        doc.set_next_commit_origin(if step.is_some() { LOCAL_ORIGIN } else { PLAIN_ORIGIN });
        doc.commit();
        self.write_records(&doc)?;
        if let Some(done) = self.journal.finish() {
            self.redo_stack.clear();
            self.undo_stack.push(done);
            if self.undo_stack.len() > undo::MAX_STEPS {
                self.undo_stack.remove(0);
            }
        }
        self.tracker.committed(&doc, std::mem::take(&mut self.pending));
        Ok(names)
    }

    fn write_records(&mut self, doc: &LoroDoc) -> Result<(), Error> {
        let styles_map = doc.get_map(schema::STYLES);
        let mut wrote = false;
        for named in self.styles.take_new() {
            if self.written_styles.insert(named.key.clone()) && styles_map.get(&named.key).is_none() {
                loro(styles_map.insert(&named.key, named.json))?;
                wrote = true;
            }
        }
        for (id, tile) in std::mem::take(&mut self.new_tiles) {
            let tiles = doc.get_map(&*schema::tiles_root(&id));
            if tiles.get(&tile).is_none() {
                loro(tiles.insert(&tile, true))?;
                wrote = true;
            }
        }
        if wrote {
            doc.set_next_commit_origin(RECORD_ORIGIN);
            doc.commit();
        }
        Ok(())
    }

    /// Writes the workbook's `keys`. When lines `moved`, a name is written unless the document's own
    /// text already reads as it, for the text follows the lines.
    fn write_workbook(&mut self, doc: &LoroDoc, (old, new): (&Workbook, &Workbook), keys: &[&str], moved: bool) -> Result<(), Error> {
        let json = fields::workbook_json(new);
        let whole: Vec<&str> = keys.iter().copied().filter(|k| *k != NAMES_FIELD).collect();
        put(&mut Blocks::new(doc, &self.link.media, schema::WORKBOOK.to_string(), &mut self.pending.writes, Some(&mut self.journal)), &whole, &json)?;
        if keys.contains(&NAMES_FIELD) {
            let ids: Vec<String> = new.sheets.iter().map(|s| self.ids.get(&s.uid.get()).cloned().unwrap_or_default()).collect();
            let sheets = sheet_names(&self.ids, new);
            let lines = &self.lines;
            let book = book(&sheets, |id| lines.get(id));
            let was = if moved { Some(blocks::names_now(&self.name_keys, &book)) } else { fields::workbook_json(old).remove(NAMES_FIELD) };
            let mut w =
                Blocks::new(doc, &self.link.media, schema::NAMES.to_string(), &mut self.pending.writes, Some(&mut self.journal)).coded(None, &book);
            self.name_keys = loro(blocks::write_names(&mut w, (was.as_ref(), &self.name_keys), json.get(NAMES_FIELD), &ids))?;
        }
        Ok(())
    }

    fn write_sheet_list(&mut self, doc: &LoroDoc, old: &Workbook, new: &Workbook) -> Result<(HashSet<u64>, bool), Error> {
        let old_by_uid: HashMap<u64, &Arc<Sheet>> = old.sheets.iter().map(|s| (s.uid.get(), s)).collect();
        let new_uids: HashSet<u64> = new.sheets.iter().map(|s| s.uid.get()).collect();
        let list = doc.get_movable_list(schema::SHEETS);
        let mut current = list_ids(&list);
        let mut names = false;
        for sheet in &old.sheets {
            if !new_uids.contains(&sheet.uid.get())
                && let Some(id) = self.ids.get(&sheet.uid.get())
                && let Some(at) = current.iter().position(|x| x == id)
            {
                loro(list.delete(at, 1))?;
                let after = at.checked_sub(1).map(|p| current[p].clone());
                self.journal.list(ListOp::Delete { id: id.clone(), after });
                current.remove(at);
                names = true;
            }
        }
        let old_order: Vec<u64> = old.sheets.iter().map(|s| s.uid.get()).filter(|u| new_uids.contains(u)).collect();
        let new_order: Vec<u64> = new.sheets.iter().map(|s| s.uid.get()).filter(|u| old_by_uid.contains_key(u)).collect();
        let stayed = longest_common(&old_order, &new_order);
        let unwritten = |s: &Arc<Sheet>| !self.ids.contains_key(&s.uid.get()) && old_by_uid.get(&s.uid.get()).is_some_and(|o| Arc::ptr_eq(o, s));
        let only_placeholders = new.sheets.iter().all(unwritten);
        let mut fresh: HashSet<u64> = HashSet::new();
        let mut prev: Option<String> = None;
        for sheet in &new.sheets {
            let known = old_by_uid.contains_key(&sheet.uid.get()).then(|| self.ids.get(&sheet.uid.get()).cloned()).flatten();
            let id = match known {
                Some(id) => id,
                None if only_placeholders => continue,
                None => {
                    fresh.insert(sheet.uid.get());
                    self.mint_id(sheet)
                }
            };
            let target = prev.as_ref().and_then(|p| current.iter().position(|x| x == p)).map_or(0, |p| p + 1);
            match current.iter().position(|x| *x == id) {
                None if fresh.contains(&sheet.uid.get()) => {
                    loro(list.insert(target, id.as_str()))?;
                    self.journal.list(ListOp::Insert { id: id.clone() });
                    current.insert(target, id.clone());
                    names = true;
                }
                Some(at) if !stayed.contains(&sheet.uid.get()) && at != target => {
                    let to = if at < target { target - 1 } else { target };
                    loro(list.mov(at, to))?;
                    let was_after = at.checked_sub(1).map(|p| current[p].clone());
                    self.journal.list(ListOp::Move { id: id.clone(), after: was_after });
                    let moved = current.remove(at);
                    current.insert(to, moved);
                    names = true;
                }
                _ => {}
            }
            if current.contains(&id) {
                prev = Some(id);
            }
        }
        Ok((fresh, names))
    }

    fn write_sheets(
        &mut self,
        doc: &LoroDoc,
        old: &Workbook,
        new: &Workbook,
        (edits, before_lines): (&HashMap<u64, Vec<Edit>>, &HashMap<String, Lines>),
    ) -> Result<bool, Error> {
        let (fresh, mut names) = self.write_sheet_list(doc, old, new)?;
        let old_by_uid: HashMap<u64, &Arc<Sheet>> = old.sheets.iter().map(|s| (s.uid.get(), s)).collect();
        let new_names = sheet_names(&self.ids, new);
        let lines = &self.lines;
        let old_names = sheet_names(&self.ids, old);
        let old_book = book(&old_names, |id| before_lines.get(id).or_else(|| lines.get(id)));
        let book = book(&new_names, |id| lines.get(id));
        let empty = Sheet::new("");
        let moved_ids: Vec<&str> = edits.keys().filter_map(|uid| self.ids.get(uid)).map(String::as_str).collect();
        for sheet in &new.sheets {
            let Some(id) = self.ids.get(&sheet.uid.get()) else { continue };
            let before = if fresh.contains(&sheet.uid.get()) { None } else { old_by_uid.get(&sheet.uid.get()).copied() };
            // Its objects may read lines that moved on another sheet.
            let reads_moved = !moved_ids.is_empty() && self.keys.get(id).is_some_and(|k| blocks::reads_sheet(k, &moved_ids));
            if !reads_moved && before.is_some_and(|o| Arc::ptr_eq(o, sheet)) {
                continue;
            }
            let meta = doc.get_map(&*schema::sheet_root(id));
            self.journal.mute(fresh.contains(&sheet.uid.get()));
            if before.is_none_or(|o| o.name != sheet.name) {
                let was = undo::raw_string(&meta, NAME_KEY);
                let raw = self.journal.stamp(Some(sheet.name.to_string()), None);
                loro(meta.insert(NAME_KEY, raw.clone().unwrap_or_default()))?;
                self.journal.record(&schema::sheet_root(id), NAME_KEY, was, raw);
                names = true;
            }
            let Some(host) = book.sheets.iter().find(|s| s.id == id.as_str()) else { continue };
            let sheet_edits = edits.get(&sheet.uid.get()).map_or(&[][..], Vec::as_slice);
            let mut keys = match before {
                Some(o) => fields::sheet_changes(o, sheet),
                None => SHEET_REST.to_vec(),
            };
            // Not on a plain keystroke: a sheet can have a hundred thousand merged areas.
            let (json, old_json) = if keys.is_empty() && sheet_edits.is_empty() && !reads_moved {
                Default::default()
            } else {
                (sheet_json(&self.link.media, sheet, true), before.map(|o| sheet_json(&self.link.media, o, false)).unwrap_or_default())
            };
            if !keys.contains(&"merges") && !sheet_edits.is_empty() && self.keys.get(id).is_some_and(|k| k.contains_key(blocks::COLLAPSED)) {
                keys.push("merges");
            }
            if !sheet_edits.is_empty() || reads_moved {
                // Lines that moved change what the ranges kept by id read as, so every object the
                // sheet has is written again if what the document holds no longer reads as it.
                let held = |k: &str| [&json, &old_json].iter().any(|f| f.get(k).is_some_and(|v| v.as_array().is_none_or(|a| !a.is_empty())));
                let all: Vec<&'static str> = SHEET_LISTS.iter().chain(ranges::WHOLE).copied().collect();
                let more: Vec<&'static str> = all.into_iter().filter(|k| !keys.contains(k) && held(k)).collect();
                keys.extend(more);
            }
            if !keys.is_empty() {
                let written = self.pending.writes.len();
                let whole: Vec<&str> = keys.iter().copied().filter(|k| fields::kept_whole(k)).collect();
                put(
                    &mut Blocks::new(doc, &self.link.media, schema::sheet_root(id), &mut self.pending.writes, Some(&mut self.journal))
                        .coded(Some(host), &book),
                    &whole,
                    &json,
                )?;

                let known = self.keys.entry(id.clone()).or_default();
                let mut w = Blocks::new(doc, &self.link.media, schema::objects_root(id), &mut self.pending.writes, Some(&mut self.journal));
                let (peer, next) = (self.link.peer(), &mut self.next_entry);
                let mut mint = || {
                    *next += 1;
                    format!("{peer:x}.{}", *next)
                };
                let old_host = old_book.sheets.iter().find(|s| s.id == id.as_str());
                for field in SHEET_LISTS.iter().copied().filter(|f| keys.contains(f)) {
                    let was = known.get(field).map_or(&[][..], Vec::as_slice);
                    let held: Vec<Json> = was.iter().map(|e| e.enc.clone()).collect();
                    let (old_list, new_list, hidden) = match (old_json.get(field), json.get(field), old_host) {
                        (Some(o), Some(n), Some(h)) => {
                            let (o, n, hidden) = ranges::list_after(field, (o, n), &held, (h, &old_book), (host, &book));
                            (Some(o), Some(n), hidden)
                        }
                        (o, n, h) => (
                            o.zip(h).map(|(v, h)| ranges::list(field, v, h, &old_book).0),
                            n.map(|v| ranges::list(field, v, host, &book).0),
                            Vec::new(),
                        ),
                    };
                    if field == "merges" {
                        for e in known.remove(blocks::SHADOWED).unwrap_or_default() {
                            loro(w.put(&format!("{field}/{}", e.key), None))?;
                        }
                    }
                    let mut collapsed = Vec::new();
                    if field == "merges" {
                        let (grown, still) = blocks::grown_back(known.remove(blocks::COLLAPSED).unwrap_or_default(), host, &book);
                        for e in grown {
                            loro(w.put(&format!("{field}/{}", e.key), None))?;
                        }
                        collapsed = still;
                    }
                    let was = known.get(field).map_or(&[][..], Vec::as_slice);
                    let now = loro(blocks::write_list(&mut w, field, (old_list.as_ref(), was), new_list.as_ref(), &mut mint))?;
                    let mut hidden = hidden.into_iter().peekable();
                    let (unseen, now): (Vec<_>, Vec<_>) = now.into_iter().enumerate().partition(|(at, _)| hidden.next_if_eq(at).is_some());
                    if field == "merges" {
                        collapsed.extend(unseen.into_iter().map(|(_, e)| e));
                    }
                    known.insert(field, now.into_iter().map(|(_, e)| e).collect());
                    if !collapsed.is_empty() {
                        known.insert(blocks::COLLAPSED, collapsed);
                    }
                }
                self.kept.insert(id.clone(), encode_kept(&json, host, &book));
                let mut w = Blocks::new(doc, &self.link.media, schema::attached_root(id), &mut self.pending.writes, Some(&mut self.journal));
                for field in SHEET_ATTACHED.iter().copied().filter(|f| keys.contains(f)) {
                    loro(blocks::write_attached(&mut w, field, host, (old_json.get(field), json.get(field)), |at| forward(at, sheet_edits)))?;
                }
                if self.pending.writes.len() > written {
                    self.pending.placed.insert(id.clone());
                }
            }
            let o = before.map_or(&empty, |o| &**o);
            let flush = Flush { doc, host, book: &book, table: &new.styles, edits: sheet_edits };
            for rows in [true, false] {
                let (a, b) = if rows { (&o.rows, &sheet.rows) } else { (&o.cols, &sheet.cols) };
                if a != b || !flush.edits.is_empty() {
                    flush.formats(rows, a, b, &mut self.styles, &mut self.journal)?;
                }
            }
            let written = flush.cells(o, sheet, &mut self.styles, self.fragile.entry(id.clone()).or_default(), &mut self.journal)?;
            if written.any {
                self.pending.typed.insert(id.clone());
            }
            self.new_tiles.extend(written.new_tiles.into_iter().map(|t| (id.clone(), t)));
            for (is_row, lines) in [(true, written.rows), (false, written.cols)] {
                if !lines.is_empty() {
                    self.pending.edited.push(((id.clone(), is_row), lines));
                }
            }
        }
        self.journal.mute(false);
        if !edits.is_empty() {
            for sheet in &new.sheets {
                let Some(host) = self.ids.get(&sheet.uid.get()).and_then(|id| book.sheets.iter().find(|s| s.id == id.as_str())) else { continue };
                if let Some(fragile) = self.fragile.get_mut(host.id).filter(|f| !f.is_empty()) {
                    let tiles = settle(doc, (host, &book), sheet, &new.styles, &mut self.styles, fragile, &mut self.journal)?;
                    self.new_tiles.extend(tiles.into_iter().map(|t| (host.id.to_string(), t)));
                }
            }
        }
        Ok(names)
    }
}

fn settle(
    doc: &LoroDoc,
    (host, book): (&SheetLines<'_>, &Book<'_>),
    sheet: &Sheet,
    table: &StyleTable,
    styles: &mut Styles,
    fragile: &mut HashSet<(Line, Line)>,
    journal: &mut Journal,
) -> Result<Vec<String>, Error> {
    let styles_map = doc.get_map(schema::STYLES);
    let mut scratch = table.clone();
    let mut interned: HashMap<String, StyleId> = HashMap::new();
    let mut write: Vec<CellRef> = Vec::new();
    fragile.retain(|(row, col)| {
        let (Some(r), Some(c)) = (host.rows.index_of(row), host.cols.index_of(col)) else { return false };
        let at = CellRef::new(r, c);
        let tile = schema::tile_of((host.rows.root(row), host.cols.root(col)));
        let text = map_string(&doc.get_map(&*schema::cells_root(host.id, tile)), &schema::cell_key(row, col));
        let (cell, is) = text.map_or((None, false), |t| {
            cell_from(&t, (at, Some(host)), book, &mut scratch, &mut interned, |k| styles.style(k, || map_string(&styles_map, k)))
        });
        let text = |c: Option<&Cell>| c.and_then(|c| c.formula.as_deref()).map(|f| f.text.clone());
        if text(cell.as_ref()) != text(sheet.cells.get(at)) {
            write.push(at);
        }
        is
    });
    let mut w = Writer::new(doc, host.id, fragile, journal);
    for at in write {
        w.put(host, at, sheet.cells.get(at).map(|c| cell_text(styles, table, c, host.id, book)))?;
    }
    Ok(w.new_tiles)
}

struct Flush<'a> {
    doc: &'a LoroDoc,
    host: &'a SheetLines<'a>,
    book: &'a Book<'a>,
    table: &'a StyleTable,
    edits: &'a [Edit],
}

impl Flush<'_> {
    fn cells(
        &self,
        old: &Sheet,
        new: &Sheet,
        styles: &mut Styles,
        fragile: &mut HashSet<(Line, Line)>,
        journal: &mut Journal,
    ) -> Result<Written, Error> {
        let id = self.host.id;
        let mut w = Writer::new(self.doc, id, fragile, journal);
        let mut text = |c: &Cell| cell_text(styles, self.table, c, id, self.book);
        if self.edits.is_empty() {
            let mut edited = (BTreeSet::new(), BTreeSet::new());
            for at in new.cells.diff(&old.cells) {
                let (was, cell) = (old.cells.get(at), new.cells.get(at));
                if w.put(self.host, at, cell.map(&mut text))? && cell.is_some_and(|c| typed(c, was)) {
                    edited.0.insert(at.row);
                    edited.1.insert(at.col);
                }
            }
            // Columns last: when there are more lines than are remembered, those stay.
            let rows = edited.0.iter().filter_map(|r| self.host.rows.line_at(*r)).collect();
            let cols = edited.1.iter().filter_map(|c| self.host.cols.line_at(*c)).collect();
            return Ok(Written { any: w.wrote, new_tiles: w.new_tiles, rows, cols });
        }
        for (at, cell) in new.cells.iter() {
            let prior = backward(at, self.edits).and_then(|p| old.cells.get(p));
            if !prior.is_some_and(|p| p == cell && cell.formula.is_none()) {
                w.put(self.host, at, Some(text(cell)))?;
            }
        }
        for (q, _) in old.cells.iter() {
            if let Some(at) = forward(q, self.edits)
                && new.cells.get(at).is_none()
            {
                w.put(self.host, at, None)?;
            }
        }
        // Here most writes are cells that only shifted, not what the person typed.
        Ok(Written { any: w.wrote, new_tiles: w.new_tiles, rows: Vec::new(), cols: Vec::new() })
    }

    fn formats(
        &self,
        rows: bool,
        old: &BTreeMap<u32, LineInfo>,
        new: &BTreeMap<u32, LineInfo>,
        styles: &mut Styles,
        journal: &mut Journal,
    ) -> Result<(), Error> {
        let axis = if rows { self.host.rows } else { self.host.cols };
        let root = schema::format_root(self.host.id, rows);
        let map = self.doc.get_map(&*root);
        let mut put = |key: String, text: Option<String>| -> Result<(), Error> {
            let was = undo::raw_string(&map, &key);
            if undo::same(was.as_deref(), text.as_deref()) {
                return Ok(());
            }
            let raw = journal.stamp(text, was.as_deref());
            let done = match &raw {
                Some(text) => loro(map.insert(&key, text.as_str())),
                None => loro(map.delete(&key)),
            };
            journal.record(&root, &key, was, raw);
            done
        };
        if self.edits.is_empty() {
            let indexes: BTreeSet<u32> = old.keys().chain(new.keys()).copied().collect();
            for i in indexes.into_iter().filter(|i| old.get(i) != new.get(i)) {
                if let Some(line) = axis.line_at(i) {
                    put(line.key(), new.get(&i).map(|info| fields::line_json(info, self.table, styles)))?;
                }
            }
            return Ok(());
        }
        let mut kept: HashSet<String> = HashSet::new();
        for (i, info) in new {
            if let Some(line) = axis.line_at(*i) {
                kept.insert(line.key());
                put(line.key(), Some(fields::line_json(info, self.table, styles)))?;
            }
        }
        for key in map.keys() {
            if !kept.contains(&*key) && Line::parse(&key).is_some_and(|l| axis.index_of(&l).is_some()) {
                put(key.to_string(), None)?;
            }
        }
        Ok(())
    }
}

/// Whether `cell` holds another value or formula than before, not only another format.
fn typed(cell: &Cell, was: Option<&Cell>) -> bool {
    let content = |c: &Cell| c.formula.is_some() || c.value != Value::Empty;
    content(cell) && was.is_none_or(|w| w.formula != cell.formula || (cell.formula.is_none() && w.value != cell.value))
}

fn read_returned(
    doc: &LoroDoc,
    (host, book): (&SheetLines<'_>, &Book<'_>),
    back: (Vec<Line>, Vec<Line>),
    sheet: &mut Sheet,
    styles: (&mut StyleTable, &mut Styles),
    fragile: &mut Fragile,
) {
    let rows: HashSet<Line> = back.0.into_iter().collect();
    let cols: HashSet<Line> = back.1.into_iter().collect();
    let tile_rows: HashSet<u32> = rows.iter().map(|l| schema::tile_of((host.rows.root(l), 0)).0).collect();
    let tile_cols: HashSet<u32> = cols.iter().map(|l| schema::tile_of((0, host.cols.root(l))).1).collect();
    let tiles: Vec<(u32, u32)> = tiles_of(doc, host.id).into_iter().filter(|t| tile_rows.contains(&t.0) || tile_cols.contains(&t.1)).collect();
    let cells = &mut sheet.cells;
    read_cells(
        doc,
        host,
        book,
        &tiles,
        styles,
        |r, c| rows.contains(r) || cols.contains(c),
        |at, lines, (cell, is)| {
            note(fragile, host.id, lines, is && cell.is_some());
            match cell {
                Some(cell) => cells.set(at, cell),
                None => {
                    cells.remove(at);
                }
            }
        },
    );
}

struct Written {
    any: bool,
    new_tiles: Vec<String>,
    /// Lines a value or formula was typed in.
    rows: Vec<Line>,
    cols: Vec<Line>,
}

struct Writer<'a> {
    doc: &'a LoroDoc,
    id: &'a str,
    tiles: LoroMap,
    maps: HashMap<(u32, u32), (LoroMap, String)>,
    fragile: &'a mut HashSet<(Line, Line)>,
    journal: &'a mut Journal,
    wrote: bool,
    new_tiles: Vec<String>,
}

impl<'a> Writer<'a> {
    fn new(doc: &'a LoroDoc, id: &'a str, fragile: &'a mut HashSet<(Line, Line)>, journal: &'a mut Journal) -> Writer<'a> {
        Writer { doc, id, tiles: doc.get_map(&*schema::tiles_root(id)), maps: HashMap::new(), fragile, journal, wrote: false, new_tiles: Vec::new() }
    }

    /// Returns whether the document held something else.
    fn put(&mut self, lines: &SheetLines<'_>, at: CellRef, text: Option<String>) -> Result<bool, Error> {
        let (Some(row), Some(col)) = (lines.rows.line_at(at.row), lines.cols.line_at(at.col)) else { return Ok(false) };
        if !self.fragile.is_empty() {
            self.fragile.remove(&(row.clone(), col.clone()));
        }
        let (key, tile) = (schema::cell_key(&row, &col), schema::tile_of((lines.rows.root(&row), lines.cols.root(&col))));
        if !self.maps.contains_key(&tile) {
            let name = schema::tile_key(tile);
            if self.tiles.get(&name).is_none() {
                self.new_tiles.push(name);
            }
            let root = schema::cells_root(self.id, tile);
            self.maps.insert(tile, (self.doc.get_map(&*root), root));
        }
        let (map, root) = &self.maps[&tile];
        let was = undo::raw_string(map, &key);
        if undo::same(was.as_deref(), text.as_deref()) {
            return Ok(false);
        }
        self.wrote = true;
        let raw = self.journal.stamp(text, was.as_deref());
        let done = match &raw {
            Some(text) => loro(map.insert(&key, text.as_str())),
            None => loro(map.delete(&key)),
        };
        self.journal.record(root, &key, was, raw);
        done?;
        Ok(true)
    }
}

fn fields_from_doc(
    (doc, media): (&LoroDoc, &Mutex<Media>),
    wb: &mut Workbook,
    (ids, book): (&HashMap<u64, String>, &Book<'_>),
    (list_keys, name_keys, kept): (&mut HashMap<String, ListKeys>, &mut Vec<Entry>, &mut HashMap<String, usize>),
) -> bool {
    let differing = |model: &Fields, crdt: &Fields, keys: &[&'static str]| -> Vec<&'static str> {
        keys.iter().copied().filter(|k| !same_json(model.get(*k), crdt.get(*k))).collect()
    };
    for si in 0..wb.sheets.len() {
        let Some(id) = ids.get(&wb.sheets[si].uid.get()) else { continue };
        let Some(host) = book.sheets.iter().find(|s| s.id == id.as_str()) else { continue };
        let (crdt, keys, kept_here) = sheet_fields(doc, media, (host, book));
        kept.insert(id.clone(), kept_here);
        list_keys.insert(id.clone(), keys);
        let keys = differing(&sheet_json(media, &wb.sheets[si], false), &crdt, SHEET_REST);
        if !keys.is_empty() {
            wb.sheets[si] = Arc::new(sheet_from(media, &wb.sheets[si], &keys, &crdt));
        } else if lock(media).waits(&wb.sheets[si]) {
            lock(media).fill(Arc::make_mut(&mut wb.sheets[si]));
        }
    }
    let (crdt, names) = workbook_fields(doc, &model_ids(ids, wb), book);
    *name_keys = names;
    let keys = differing(&fields::workbook_json(wb), &crdt, WORKBOOK_REST);
    if !keys.is_empty() {
        *wb = fields::workbook_from(wb, &keys, &crdt);
    }
    keys.contains(&"macros")
}

/// [`fields::sheet_json`] with hashes for the pictures' bytes.
fn sheet_json(media: &Mutex<Media>, sheet: &Sheet, send: bool) -> Fields {
    let hashed = lock(media).hashed_sheet(sheet, send);
    fields::sheet_json(hashed.as_ref().unwrap_or(sheet))
}

/// [`fields::sheet_from`] with the pictures' bytes that are here.
fn sheet_from(media: &Mutex<Media>, base: &Sheet, keys: &[&str], crdt: &Fields) -> Sheet {
    let mut sheet = fields::sheet_from(base, keys, crdt);
    lock(media).fill(&mut sheet);
    sheet
}

fn same_json(a: Option<&Json>, b: Option<&Json>) -> bool {
    let empty = |v: Option<&Json>| match v {
        None => true,
        Some(Json::Array(a)) => a.is_empty(),
        Some(Json::Object(o)) => o.is_empty(),
        _ => false,
    };
    a == b || (empty(a) && empty(b))
}

fn sheet_fields(doc: &LoroDoc, media: &Mutex<Media>, (host, book): (&SheetLines<'_>, &Book<'_>)) -> (Fields, ListKeys, usize) {
    let mut crdt = read_fields(&doc.get_map(&*schema::sheet_root(host.id)));
    crdt.retain(|k, _| fields::kept_whole(k));
    let kept = decode_whole(&mut crdt, host, book);
    let (lists, keys, kept_in_lists) = blocks::read_lists(doc, media, host, book);
    crdt.extend(lists);
    crdt.extend(blocks::read_attached(doc, media, host));
    (crdt, keys, kept + kept_in_lists)
}

fn decode_whole(crdt: &mut Fields, host: &SheetLines<'_>, book: &Book<'_>) -> usize {
    let mut kept = 0;
    for field in ranges::WHOLE {
        let Some(v) = crdt.get_mut(*field) else { continue };
        let mut walk = Walk::new(Dir::Decode, Some(host), book);
        if !walk.whole(field, v) {
            *v = Json::Null;
        }
        kept += walk.kept;
    }
    kept
}

fn encode_kept(json: &Fields, host: &SheetLines<'_>, book: &Book<'_>) -> usize {
    let mut kept = 0;
    for field in SHEET_LISTS.iter().copied().chain(ranges::WHOLE.iter().copied()) {
        let Some(v) = json.get(field) else { continue };
        let mut v = v.clone();
        let mut walk = Walk::new(Dir::Encode, Some(host), book);
        if ranges::WHOLE.contains(&field) {
            walk.whole(field, &mut v);
        } else if let Json::Array(items) = &mut v {
            items.iter_mut().for_each(|e| {
                walk.entry(field, e);
            });
        }
        kept += walk.kept;
    }
    kept
}

fn workbook_fields(doc: &LoroDoc, sheet_ids: &[String], book: &Book<'_>) -> (Fields, Vec<Entry>) {
    let mut crdt = read_fields(&doc.get_map(schema::WORKBOOK));
    crdt.remove(NAMES_FIELD);
    let (names, keys) = blocks::read_names(doc, sheet_ids, book);
    if let Some(names) = names {
        crdt.insert(NAMES_FIELD.to_string(), names);
    }
    (crdt, keys)
}

fn room_names(doc: &LoroDoc) -> Vec<(String, String)> {
    let ids = sheet_ids(doc);
    let names = display_names(&ids.iter().map(|id| sheet_name(doc, id)).collect::<Vec<_>>());
    ids.into_iter().zip(names).collect()
}

fn lists_apply(list: &LoroMovableList, ops: &[ListOp], dry: bool) -> Result<(Vec<ListOp>, bool), Error> {
    let mut current = list_ids(list);
    let mut inverse = Vec::new();
    let mut effective = false;
    for op in ops.iter().rev() {
        match op {
            ListOp::Insert { id } => {
                if let Some(at) = current.iter().position(|x| x == id) {
                    if !dry {
                        loro(list.delete(at, 1))?;
                    }
                    let after = at.checked_sub(1).map(|p| current[p].clone());
                    current.remove(at);
                    inverse.push(ListOp::Delete { id: id.clone(), after });
                    effective = true;
                }
            }
            ListOp::Delete { id, after } => {
                if !current.contains(id) {
                    let target = after.as_ref().and_then(|a| current.iter().position(|x| x == a)).map_or(0, |p| p + 1);
                    if !dry {
                        loro(list.insert(target, id.as_str()))?;
                    }
                    current.insert(target, id.clone());
                    inverse.push(ListOp::Insert { id: id.clone() });
                    effective = true;
                }
            }
            ListOp::Move { id, after } => {
                if let Some(at) = current.iter().position(|x| x == id) {
                    let target = after.as_ref().and_then(|a| current.iter().position(|x| x == a)).map_or(0, |p| p + 1);
                    let to = if at < target { target - 1 } else { target };
                    if to != at {
                        let was_after = at.checked_sub(1).map(|p| current[p].clone());
                        if !dry {
                            loro(list.mov(at, to))?;
                        }
                        let moved = current.remove(at);
                        current.insert(to, moved);
                        inverse.push(ListOp::Move { id: id.clone(), after: was_after });
                        effective = true;
                    }
                }
            }
        }
    }
    Ok((inverse, effective))
}

/// The items of `a` in the longest run, in order but not necessarily adjacent, that `b` has too:
/// the sheets that kept their order while the others moved.
fn longest_common(a: &[u64], b: &[u64]) -> HashSet<u64> {
    let mut len = vec![vec![0usize; b.len() + 1]; a.len() + 1];
    for i in (0..a.len()).rev() {
        for j in (0..b.len()).rev() {
            len[i][j] = if a[i] == b[j] { len[i + 1][j + 1] + 1 } else { len[i + 1][j].max(len[i][j + 1]) };
        }
    }
    let (mut i, mut j, mut out) = (0, 0, HashSet::new());
    while i < a.len() && j < b.len() {
        if a[i] == b[j] {
            out.insert(a[i]);
            i += 1;
            j += 1;
        } else if len[i + 1][j] >= len[i][j + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }
    out
}

fn put(w: &mut Blocks<'_>, keys: &[&str], json: &Fields) -> Result<(), Error> {
    for key in keys {
        loro(w.put(key, json.get(*key).map(|v| w.whole(key, v).to_string())))?;
    }
    Ok(())
}

fn read_fields(map: &LoroMap) -> Fields {
    let mut out = Fields::new();
    map.for_each(|key, value| {
        if let ValueOrContainer::Value(LoroValue::String(s)) = value
            && let Ok(v) = serde_json::from_str(undo::untag(&s))
        {
            out.insert(key.to_string(), v);
        }
    });
    out
}

fn room_schema(doc: &LoroDoc) -> Option<i64> {
    match doc.get_map(schema::META).get(SCHEMA_KEY)? {
        ValueOrContainer::Value(LoroValue::I64(s)) => Some(s),
        _ => Some(-1),
    }
}

fn read_normal(doc: &LoroDoc) -> Style {
    map_string(&doc.get_map(schema::META), NORMAL_KEY).and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

fn list_ids(list: &LoroMovableList) -> Vec<String> {
    list.to_vec()
        .into_iter()
        .map(|v| match v {
            LoroValue::String(s) => s.to_string(),
            _ => String::new(),
        })
        .collect()
}

fn sheet_ids(doc: &LoroDoc) -> Vec<String> {
    let mut seen = HashSet::new();
    list_ids(&doc.get_movable_list(schema::SHEETS)).into_iter().filter(|id| !id.is_empty() && seen.insert(id.clone())).collect()
}

fn sheet_name(doc: &LoroDoc, id: &str) -> Option<String> {
    map_string(&doc.get_map(&*schema::sheet_root(id)), NAME_KEY)
}

/// The names the sheets show: the document's, made valid and unique in tab order. Two replicas
/// that add or rename a sheet to the same name at once both keep their sheet; the later one in
/// tab order shows ` (2)`.
pub(crate) fn display_names(raw: &[Option<String>]) -> Vec<String> {
    let probe = Workbook { sheets: Vec::new(), ..Workbook::new() };
    let mut taken: HashSet<String> = HashSet::new();
    raw.iter()
        .map(|r| {
            let base = r.as_deref().filter(|n| probe.check_sheet_name(n, None).is_ok()).unwrap_or("Sheet");
            let mut name = base.to_string();
            let mut n = 2;
            while taken.contains(&name.to_ascii_lowercase()) {
                let suffix = format!(" ({n})");
                name = base.chars().take(31usize.saturating_sub(suffix.chars().count())).collect::<String>() + &suffix;
                n += 1;
            }
            taken.insert(name.to_ascii_lowercase());
            name
        })
        .collect()
}

fn cell_from(
    text: &str,
    (at, host): (CellRef, Option<&SheetLines<'_>>),
    book: &Book<'_>,
    table: &mut StyleTable,
    interned: &mut HashMap<String, StyleId>,
    style: impl FnOnce(&str) -> Option<Style>,
) -> (Option<Cell>, bool) {
    let mut fragile = false;
    let Some(mut d) = cells::decode(text, |form| {
        let (text, is) = formula::decode(form, Some(host?), book)?;
        fragile = is;
        Some(text)
    }) else {
        return (None, false);
    };
    if let Some(f) = d.formula.as_mut()
        && let Some(r) = f.array
    {
        let end =
            CellRef::new(at.row.saturating_add(r.end.row.saturating_sub(r.start.row)), at.col.saturating_add(r.end.col.saturating_sub(r.start.col)));
        f.array = end.is_valid().then(|| RangeRef::new(at, end));
    }
    let style = match d.style {
        None => StyleId::DEFAULT,
        Some(key) => match interned.get(&key) {
            Some(id) => *id,
            None => {
                let id = style(&key).map_or(StyleId::DEFAULT, |s| table.intern(s));
                interned.insert(key, id);
                id
            }
        },
    };
    let cell = Cell { value: d.value, formula: d.formula.map(Arc::new), style, py: d.py.map(Arc::new) };
    ((!cell.is_blank()).then_some(cell), fragile)
}

fn same_cell(a: Option<&Cell>, b: Option<&Cell>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => {
            fn formula(c: &Cell) -> Option<(&str, Option<RangeRef>, bool)> {
                c.formula.as_deref().map(|f| (f.text.as_str(), f.array, f.dynamic))
            }
            formula(a) == formula(b) && a.style == b.style && a.py == b.py && (a.formula.is_some() || a.value == b.value)
        }
        _ => false,
    }
}

fn located(host: &SheetLines<'_>, key: &str, tile: (u32, u32)) -> Option<CellRef> {
    let (row, col) = schema::parse_cell_key(key)?;
    if schema::tile_of((host.rows.root(&row), host.cols.root(&col))) != tile {
        return None;
    }
    Some(CellRef::new(host.rows.index_of(&row)?, host.cols.index_of(&col)?))
}

fn read_formats(doc: &LoroDoc, id: &str, rows: bool, axis: &Axis, table: &mut StyleTable, cache: &mut Styles) -> BTreeMap<u32, LineInfo> {
    let styles_map = doc.get_map(schema::STYLES);
    let mut out = BTreeMap::new();
    doc.get_map(&*schema::format_root(id, rows)).for_each(|key, value| {
        let (Some(i), ValueOrContainer::Value(LoroValue::String(text))) = (Line::parse(key).and_then(|l| axis.index_of(&l)), value) else {
            return;
        };
        if let Some(info) = fields::line_from(undo::untag(&text), table, |k| cache.style(k, || map_string(&styles_map, k))) {
            out.insert(i, info);
        }
    });
    out
}

fn read_cells(
    doc: &LoroDoc,
    host: &SheetLines<'_>,
    book: &Book<'_>,
    tiles: &[(u32, u32)],
    (table, cache): (&mut StyleTable, &mut Styles),
    mut wanted: impl FnMut(&Line, &Line) -> bool,
    mut put: impl FnMut(CellRef, (&Line, &Line), (Option<Cell>, bool)),
) {
    let styles_map = doc.get_map(schema::STYLES);
    let mut interned: HashMap<String, StyleId> = HashMap::new();
    for &tile in tiles {
        doc.get_map(&*schema::cells_root(host.id, tile)).for_each(|key, value| {
            let Some((row, col)) = schema::parse_cell_key(key) else { return };
            if !wanted(&row, &col) {
                return;
            }
            let (Some(at), ValueOrContainer::Value(LoroValue::String(text))) = (located(host, key, tile), value) else { return };
            if undo::untag(&text).is_empty() {
                return;
            }
            let read = cell_from(undo::untag(&text), (at, Some(host)), book, table, &mut interned, |k| cache.style(k, || map_string(&styles_map, k)));
            put(at, (&row, &col), read);
        });
    }
}

fn tiles_of(doc: &LoroDoc, id: &str) -> Vec<(u32, u32)> {
    let mut tiles: Vec<(u32, u32)> = doc.get_map(&*schema::tiles_root(id)).keys().filter_map(|k| schema::parse_tile_key(&k)).collect();
    tiles.sort_unstable();
    tiles
}

fn read_sheet(
    (doc, media): (&LoroDoc, &Mutex<Media>),
    host: &SheetLines<'_>,
    book: &Book<'_>,
    base: &Sheet,
    table: &mut StyleTable,
    cache: &mut Styles,
) -> (Sheet, HashSet<(Line, Line)>, ListKeys, usize) {
    let (crdt, keys, kept) = sheet_fields(doc, media, (host, book));
    let mut sheet = sheet_from(media, base, SHEET_REST, &crdt);
    sheet.rows = read_formats(doc, host.id, true, host.rows, table, cache);
    sheet.cols = read_formats(doc, host.id, false, host.cols, table, cache);
    let cells = &mut sheet.cells;
    let mut fragile = HashSet::new();
    read_cells(
        doc,
        host,
        book,
        &tiles_of(doc, host.id),
        (table, cache),
        |_, _| true,
        |at, (row, col), (cell, is)| {
            if let Some(cell) = cell {
                cells.set(at, cell);
                if is {
                    fragile.insert((row.clone(), col.clone()));
                }
            }
        },
    );
    (sheet, fragile, keys, kept)
}

/// Said when a file's parts can't go to the room or can't be read from it.
const FILE_PARTS_LEFT_OUT: &str = "parts of the file GridCraft doesn't edit, which a file saved from the room won't have";

/// What `wb` holds that a room never does, as far as people are told.
fn left_out(wb: &Workbook) -> Vec<String> {
    let mut out = Vec::new();
    if !wb.macros_unread.is_empty() {
        out.push("macros from a newer GridCraft".to_string());
    }
    if wb.dropped_model.is_some() {
        out.push("the data model the file was too large to keep".to_string());
    }
    out
}
