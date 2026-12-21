//! A workbook's replica: the Loro document and the "synced" workbook, the model as it was when the
//! document last matched it. A flush writes what the model changed since then; an apply reads what
//! imports changed and edits the model.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use gridcraft_core::CellRef;
use gridcraft_model::{Cell, Sheet, Style, StyleId, StyleTable, Workbook};
use loro::event::{Diff, DiffEvent};
use loro::{ContainerID, EventTriggerKind, ExportMode, LoroDoc, LoroMap, LoroMovableList, LoroValue, ValueOrContainer};

use crate::cells::{decode, encode};
use crate::fields::{self, Fields, SHEET_REST, WORKBOOK_REST};
use crate::schema::{self, NAME_KEY, NORMAL_KEY, Root, SCHEMA, SCHEMA_KEY};
use crate::styles::{self, Styles};

/// The origin of the commits a flush makes.
pub const LOCAL_ORIGIN: &str = "local";

/// Past this many changed cells in pending imports (a room's first load), an apply reads every
/// sheet again instead of the cells one by one.
const RELOAD_ABOVE: usize = 50_000;

#[derive(Debug)]
pub enum Error {
    /// Loro refused an operation or an update.
    Loro(String),
    /// Loro panicked on an update: the document can no longer be used.
    Panic,
    /// The room's document has another schema (D11).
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

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The byte side of a replica, which a host can hold apart from the model: the document, and how
/// much of this replica's own history it has already handed out. Clones share both.
#[derive(Clone)]
pub struct Link {
    doc: LoroDoc,
    taken: Arc<AtomicI32>,
}

impl Default for Link {
    fn default() -> Self {
        Link::new()
    }
}

impl Link {
    /// A new empty document. Loro gives it a random peer id, so no two sessions share one.
    pub fn new() -> Link {
        Link { doc: LoroDoc::new(), taken: Arc::new(AtomicI32::new(0)) }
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

/// What imports changed since the last apply, collected as Loro reports it.
#[derive(Default)]
struct Inbox {
    reload: bool,
    meta: bool,
    sheets: bool,
    workbook: BTreeSet<String>,
    sheet_keys: BTreeMap<String, BTreeSet<String>>,
    cells: BTreeMap<(String, u32), BTreeSet<String>>,
    cell_count: usize,
}

impl Inbox {
    fn is_empty(&self) -> bool {
        !self.reload && !self.meta && !self.sheets && self.workbook.is_empty() && self.sheet_keys.is_empty() && self.cells.is_empty()
    }

    fn take(&mut self, e: &DiffEvent<'_>) {
        if e.triggered_by != EventTriggerKind::Import || self.reload {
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
            match root {
                Root::Meta => self.meta = true,
                Root::Sheets => self.sheets = true,
                Root::Workbook => self.workbook.extend(keys()),
                Root::Styles | Root::Blocks(_) => {}
                Root::Sheet(id) => self.sheet_keys.entry(id.to_string()).or_default().extend(keys()),
                Root::Cells(id, block) => {
                    let keys = keys();
                    self.cell_count = self.cell_count.saturating_add(keys.len());
                    self.cells.entry((id.to_string(), block)).or_default().extend(keys);
                }
            }
        }
        if self.cell_count > RELOAD_ABOVE {
            *self = Inbox { reload: true, ..Inbox::default() };
        }
    }
}

/// What an apply changed, for recalculation.
#[derive(Debug, Default)]
pub struct Applied {
    /// Cells whose content changed, by sheet index in the new model.
    pub cells: Vec<(usize, CellRef)>,
    /// Sheets, names or other workbook-wide parts changed: recalculate everything.
    pub structure: bool,
    /// Macros arrived as JSON entries (`Workbook::macros_read`) for the engine to load.
    pub macros: bool,
}

/// A workbook's replica in a room.
pub struct Replica {
    link: Link,
    synced: Arc<Workbook>,
    ids: HashMap<u64, String>,
    next_sheet: u64,
    styles: Styles,
    written_styles: HashSet<String>,
    inbox: Arc<Mutex<Inbox>>,
    events: Option<loro::Subscription>,
}

impl Replica {
    fn new(link: Link, synced: Arc<Workbook>) -> Replica {
        Replica {
            link,
            synced,
            ids: HashMap::new(),
            next_sheet: 0,
            styles: Styles::default(),
            written_styles: HashSet::new(),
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
    /// ever seeds (D6); a second seed of the same file would give every sheet and cell twice.
    /// Returns what co-editors will not get, for the person to be told.
    pub fn seed(link: Link, wb: Arc<Workbook>) -> Result<(Replica, Vec<String>), Error> {
        if !link.doc.oplog_vv().is_empty() {
            return Err(Error::NotEmpty);
        }
        let mut r = Replica::new(link, wb.clone());
        loro(r.link.doc.get_map(schema::META).insert(SCHEMA_KEY, i64::from(SCHEMA)))?;
        let blank = Workbook { sheets: Vec::new(), ..Workbook::new() };
        r.write(&blank, &wb, true)?;
        r.listen();
        Ok((r, left_out(&wb)))
    }

    /// Joins a room: reads the model from what the document holds (nothing yet, for a room whose
    /// first update hasn't arrived: then a placeholder sheet, written only once it is edited or
    /// another sheet is added beside it). `finish`
    /// prepares the model as the engine prepares a workbook read from a file.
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
        finish(&mut wb);
        r.synced = Arc::new(wb);
        let synced = r.synced.clone();
        Ok((r, synced))
    }

    pub fn link(&self) -> &Link {
        &self.link
    }

    /// The model the document last matched.
    pub fn synced(&self) -> &Arc<Workbook> {
        &self.synced
    }

    /// Whether imports changed the document since the last apply.
    pub fn pending(&self) -> bool {
        !lock(&self.inbox).is_empty()
    }

    /// Writes what `model` changed since the last flush or apply, as one commit with origin
    /// [`LOCAL_ORIGIN`]. Returns whether the model had changed.
    pub fn flush(&mut self, model: &Arc<Workbook>) -> Result<bool, Error> {
        if Arc::ptr_eq(model, &self.synced) {
            return Ok(false);
        }
        let old = self.synced.clone();
        let names = self.write(&old, model, false)?;
        self.synced = model.clone();
        if names && self.names_differ(model) {
            lock(&self.inbox).sheets = true;
        }
        Ok(true)
    }

    /// Whether a sheet of `model` shows another name than the document gives it: a name this
    /// replica wrote that another replica's sheet also has. The next apply renames it.
    fn names_differ(&self, model: &Workbook) -> bool {
        let doc = &self.link.doc;
        let ids = sheet_ids(doc);
        let names = display_names(&ids.iter().map(|id| sheet_name(doc, id)).collect::<Vec<_>>());
        let shown: HashMap<&String, &String> = ids.iter().zip(&names).collect();
        model.sheets.iter().any(|s| self.id_of(s).and_then(|id| shown.get(id)).is_some_and(|name| **name != s.name))
    }

    /// Takes what imports changed into `model`. Flush first: a change still only in the model
    /// would be overwritten. `finish` recalculates and prepares the new model as the engine does
    /// after an edit. `None` when nothing arrived.
    pub fn apply(&mut self, model: &Arc<Workbook>, finish: impl FnOnce(&mut Workbook, &Applied)) -> Result<Option<Arc<Workbook>>, Error> {
        let inbox = std::mem::take(&mut *lock(&self.inbox));
        if inbox.is_empty() {
            return Ok(None);
        }
        if let Some(s) = room_schema(&self.link.doc)
            && s != i64::from(SCHEMA)
        {
            return Err(Error::Schema(s));
        }
        let mut wb = (**model).clone();
        let normal_changed = inbox.meta && read_normal(&self.link.doc) != *wb.styles.get(StyleId::DEFAULT);
        let applied = if inbox.reload || normal_changed { self.reload(&mut wb) } else { self.apply_changes(&mut wb, &inbox) };
        finish(&mut wb, &applied);
        self.synced = Arc::new(wb);
        Ok(Some(self.synced.clone()))
    }

    /// A model read fresh from the document, sharing nothing with this replica's: what the main
    /// check compares the replica's model with.
    pub fn materialize(&self) -> Workbook {
        let doc = &self.link.doc;
        let mut styles = Styles::default();
        let mut wb = Workbook { sheets: Vec::new(), styles: StyleTable::with_default(read_normal(doc)), ..Workbook::new() };
        wb = fields::workbook_from(&wb, WORKBOOK_REST, &read_fields(&doc.get_map(schema::WORKBOOK)));
        let ids = sheet_ids(doc);
        let names = display_names(&ids.iter().map(|id| sheet_name(doc, id)).collect::<Vec<_>>());
        for (id, name) in ids.iter().zip(names) {
            let sheet = read_sheet(doc, id, &Sheet::new(name), &mut wb.styles, &mut styles);
            wb.sheets.push(Arc::new(sheet));
        }
        if wb.sheets.is_empty() {
            wb.sheets.push(Arc::new(Sheet::new("Sheet1")));
        }
        wb
    }

    /// The id the room knows `sheet` by, once it is written.
    pub fn sheet_id(&self, sheet: &Sheet) -> Option<&str> {
        self.ids.get(&sheet.uid.get()).map(String::as_str)
    }

    fn id_of(&self, sheet: &Sheet) -> Option<&String> {
        self.ids.get(&sheet.uid.get())
    }

    /// Reads every sheet, the workbook's fields and its Normal style again, keeping each known
    /// sheet's identity and view state.
    fn reload(&mut self, wb: &mut Workbook) -> Applied {
        let doc = self.link.doc.clone();
        let active = wb.sheets.get(wb.active_sheet()).map(|s| s.uid.get());
        let local: HashMap<String, Arc<Sheet>> = wb.sheets.iter().filter_map(|s| Some((self.id_of(s)?.clone(), s.clone()))).collect();
        let fresh = Workbook { sheets: Vec::new(), styles: StyleTable::with_default(read_normal(&doc)), ..wb.clone() };
        *wb = fields::workbook_from(&fresh, WORKBOOK_REST, &read_fields(&doc.get_map(schema::WORKBOOK)));
        let ids = sheet_ids(&doc);
        let names = display_names(&ids.iter().map(|id| sheet_name(&doc, id)).collect::<Vec<_>>());
        for (id, name) in ids.iter().zip(names) {
            let base = match local.get(id) {
                Some(s) => Sheet { name, cells: Default::default(), ..(**s).clone() },
                None => Sheet::new(name),
            };
            let sheet = read_sheet(&doc, id, &base, &mut wb.styles, &mut self.styles);
            self.ids.insert(sheet.uid.get(), id.clone());
            wb.sheets.push(Arc::new(sheet));
        }
        if wb.sheets.is_empty() {
            wb.sheets.push(Arc::new(Sheet::new("Sheet1")));
        }
        wb.set_active_sheet(active.and_then(|uid| wb.sheets.iter().position(|s| s.uid.get() == uid)).unwrap_or(0));
        Applied { cells: Vec::new(), structure: true, macros: !wb.macros_read.is_empty() }
    }

    fn apply_changes(&mut self, wb: &mut Workbook, inbox: &Inbox) -> Applied {
        let doc = self.link.doc.clone();
        let mut applied = Applied::default();
        let mut loaded: HashSet<String> = HashSet::new();
        let renamed = inbox.sheet_keys.values().any(|keys| keys.contains(NAME_KEY));
        if inbox.sheets || renamed {
            applied.structure = true;
            let active = wb.sheets.get(wb.active_sheet()).map(|s| (s.uid.get(), wb.active_sheet()));
            let by_id: HashMap<String, Arc<Sheet>> = wb.sheets.iter().filter_map(|s| Some((self.id_of(s)?.clone(), s.clone()))).collect();
            let ids = sheet_ids(&doc);
            let names = display_names(&ids.iter().map(|id| sheet_name(&doc, id)).collect::<Vec<_>>());
            let mut sheets = Vec::with_capacity(ids.len());
            for (id, name) in ids.iter().zip(names) {
                let sheet = match by_id.get(id) {
                    Some(s) if s.name == name => s.clone(),
                    Some(s) => Arc::new(Sheet { name, ..(**s).clone() }),
                    None => {
                        let sheet = read_sheet(&doc, id, &Sheet::new(name), &mut wb.styles, &mut self.styles);
                        self.ids.insert(sheet.uid.get(), id.clone());
                        loaded.insert(id.clone());
                        Arc::new(sheet)
                    }
                };
                sheets.push(sheet);
            }
            if sheets.is_empty() {
                let placeholder = wb.sheets.iter().find(|s| self.id_of(s).is_none()).cloned();
                sheets.push(placeholder.unwrap_or_else(|| Arc::new(Sheet::new("Sheet1"))));
            }
            wb.sheets = sheets;
            let at = active.map_or(0, |(uid, i)| wb.sheets.iter().position(|s| s.uid.get() == uid).unwrap_or(i.min(wb.sheets.len() - 1)));
            wb.set_active_sheet(at);
        }
        for (id, keys) in &inbox.sheet_keys {
            let rest: Vec<&str> = SHEET_REST.iter().copied().filter(|k| keys.contains(*k)).collect();
            if rest.is_empty() || loaded.contains(id) {
                continue;
            }
            let Some(si) = wb.sheets.iter().position(|s| self.id_of(s) == Some(id)) else { continue };
            let crdt = read_fields(&doc.get_map(&*schema::sheet_root(id)));
            let styles_map = doc.get_map(schema::STYLES);
            let cache = &mut self.styles;
            let sheet = fields::sheet_from(&wb.sheets[si], &rest, &crdt, &mut wb.styles, |key| cache.style(key, || map_string(&styles_map, key)));
            wb.sheets[si] = Arc::new(sheet);
            applied.structure = true;
        }
        let keys: Vec<&str> = WORKBOOK_REST.iter().copied().filter(|k| inbox.workbook.contains(*k)).collect();
        if !keys.is_empty() {
            *wb = fields::workbook_from(wb, &keys, &read_fields(&doc.get_map(schema::WORKBOOK)));
            applied.structure = true;
            applied.macros = keys.contains(&"macros");
        }
        let styles_map = doc.get_map(schema::STYLES);
        let mut interned: HashMap<String, StyleId> = HashMap::new();
        for ((id, block), keys) in &inbox.cells {
            if loaded.contains(id) {
                continue;
            }
            let Some(si) = wb.sheets.iter().position(|s| self.id_of(s) == Some(id)) else { continue };
            let map = doc.get_map(&*schema::cells_root(id, *block));
            let sheet = Arc::make_mut(&mut wb.sheets[si]);
            for key in keys {
                let Some(at) = schema::parse_cell_key(key).filter(|at| schema::block_of(at.row) == *block) else { continue };
                let cell = map_string(&map, key).and_then(|text| {
                    let cache = &mut self.styles;
                    cell_from(&text, &mut wb.styles, &mut interned, |k| cache.style(k, || map_string(&styles_map, k)))
                });
                match cell {
                    Some(cell) => sheet.cells.set(at, cell),
                    None => {
                        sheet.cells.remove(at);
                    }
                }
                applied.cells.push((si, at));
            }
        }
        applied
    }

    /// A new id for `sheet`, which the document doesn't hold yet. A sheet that comes back into the
    /// model (a restore) gets a new id too: its old one may have been deleted with its cells kept.
    fn mint_id(&mut self, sheet: &Sheet) -> String {
        let id = format!("{:x}.{}", self.link.peer(), self.next_sheet);
        self.next_sheet += 1;
        self.ids.insert(sheet.uid.get(), id.clone());
        id
    }

    fn ensure_styles(&mut self, styles_map: &LoroMap) -> Result<(), Error> {
        for named in self.styles.take_new() {
            if self.written_styles.insert(named.key.clone()) && styles_map.get(&named.key).is_none() {
                loro(styles_map.insert(&named.key, named.json))?;
            }
        }
        Ok(())
    }

    /// Writes what `new` changed since `old`; returns whether a sheet was added, deleted, moved or
    /// renamed.
    fn write(&mut self, old: &Workbook, new: &Workbook, full: bool) -> Result<bool, Error> {
        let doc = self.link.doc.clone();
        let normal = new.styles.get(StyleId::DEFAULT);
        if full || normal != old.styles.get(StyleId::DEFAULT) {
            loro(doc.get_map(schema::META).insert(NORMAL_KEY, styles::json(normal)))?;
        }
        let keys = if full { WORKBOOK_REST.to_vec() } else { fields::workbook_changes(old, new) };
        if !keys.is_empty() {
            put(&doc.get_map(schema::WORKBOOK), &keys, &fields::workbook_json(new))?;
        }
        let names = self.write_sheets(&doc, old, new)?;
        doc.set_next_commit_origin(LOCAL_ORIGIN);
        doc.commit();
        Ok(names)
    }

    /// Writes the sheets `new` changed since `old`. The document may already hold imports the
    /// model hasn't taken, so only what this replica did is written: a sheet another replica
    /// deleted stays deleted, and a sheet keeps its place in the list unless this replica moved it.
    fn write_sheets(&mut self, doc: &LoroDoc, old: &Workbook, new: &Workbook) -> Result<bool, Error> {
        let old_by_uid: HashMap<u64, &Arc<Sheet>> = old.sheets.iter().map(|s| (s.uid.get(), s)).collect();
        let new_uids: HashSet<u64> = new.sheets.iter().map(|s| s.uid.get()).collect();
        let list = doc.get_movable_list(schema::SHEETS);
        let mut current = list_ids(&list);
        let mut names = false;
        for sheet in &old.sheets {
            if !new_uids.contains(&sheet.uid.get())
                && let Some(id) = self.id_of(sheet)
                && let Some(at) = current.iter().position(|x| x == id)
            {
                loro(list.delete(at, 1))?;
                current.remove(at);
                names = true;
            }
        }
        let old_order: Vec<u64> = old.sheets.iter().map(|s| s.uid.get()).filter(|u| new_uids.contains(u)).collect();
        let new_order: Vec<u64> = new.sheets.iter().map(|s| s.uid.get()).filter(|u| old_by_uid.contains_key(u)).collect();
        let stayed = longest_common(&old_order, &new_order);
        let styles_map = doc.get_map(schema::STYLES);
        let unwritten = |s: &Arc<Sheet>| self.id_of(s).is_none() && old_by_uid.get(&s.uid.get()).is_some_and(|o| Arc::ptr_eq(o, s));
        let only_placeholders = new.sheets.iter().all(unwritten);
        let mut prev: Option<String> = None;
        for sheet in &new.sheets {
            let before = old_by_uid.get(&sheet.uid.get()).copied();
            let known = before.and_then(|_| self.id_of(sheet).cloned());
            if known.is_none() && only_placeholders {
                continue;
            }
            let (id, before) = match known {
                Some(id) => (id, before),
                None => (self.mint_id(sheet), None),
            };
            let target = prev.as_ref().and_then(|p| current.iter().position(|x| x == p)).map_or(0, |p| p + 1);
            match current.iter().position(|x| *x == id) {
                None if before.is_none() => {
                    loro(list.insert(target, id.as_str()))?;
                    current.insert(target, id.clone());
                    names = true;
                }
                Some(at) if !stayed.contains(&sheet.uid.get()) && at != target => {
                    let to = if at < target { target - 1 } else { target };
                    loro(list.mov(at, to))?;
                    let moved = current.remove(at);
                    current.insert(to, moved);
                    names = true;
                }
                _ => {}
            }
            if current.contains(&id) {
                prev = Some(id.clone());
            }
            if before.is_some_and(|o| Arc::ptr_eq(o, sheet)) {
                continue;
            }
            let meta = doc.get_map(&*schema::sheet_root(&id));
            if before.is_none_or(|o| o.name != sheet.name) {
                loro(meta.insert(NAME_KEY, sheet.name.as_str()))?;
                names = true;
            }
            let keys = match before {
                Some(o) => fields::sheet_changes(o, sheet),
                None => SHEET_REST.to_vec(),
            };
            if !keys.is_empty() {
                put(&meta, &keys, &fields::sheet_json(sheet, &new.styles, &mut self.styles))?;
            }
            let changed = match before {
                Some(o) => sheet.cells.diff(&o.cells),
                None => sheet.cells.iter().map(|(at, _)| at).collect(),
            };
            let blocks = doc.get_map(&*schema::blocks_root(&id));
            let mut maps: HashMap<u32, LoroMap> = HashMap::new();
            for at in changed {
                let now = sheet.cells.get(at).map(|c| encode(c, self.styles.name(&new.styles, c.style).as_ref().map(|n| n.key.as_str())));
                let was =
                    before.and_then(|o| o.cells.get(at)).map(|c| encode(c, self.styles.name(&old.styles, c.style).as_ref().map(|n| n.key.as_str())));
                if now == was {
                    continue;
                }
                let block = schema::block_of(at.row);
                let map = match maps.get(&block) {
                    Some(m) => m.clone(),
                    None => {
                        if blocks.get(&block.to_string()).is_none() {
                            loro(blocks.insert(&block.to_string(), true))?;
                        }
                        let m = doc.get_map(&*schema::cells_root(&id, block));
                        maps.insert(block, m.clone());
                        m
                    }
                };
                let key = schema::cell_key(at);
                match now {
                    Some(text) => loro(map.insert(&key, text))?,
                    None => loro(map.delete(&key))?,
                }
            }
            self.ensure_styles(&styles_map)?;
        }
        Ok(names)
    }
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

/// Writes the JSON of `keys` from `json` into `map`, deleting a key serde left out.
fn put(map: &LoroMap, keys: &[&str], json: &Fields) -> Result<(), Error> {
    for key in keys {
        match json.get(*key) {
            Some(v) => loro(map.insert(key, v.to_string()))?,
            None if map.get(key).is_some() => loro(map.delete(key))?,
            None => {}
        }
    }
    Ok(())
}

fn map_string(map: &LoroMap, key: &str) -> Option<String> {
    match map.get(key)? {
        ValueOrContainer::Value(LoroValue::String(s)) => Some(s.to_string()),
        _ => None,
    }
}

/// The JSON fields a map holds; an entry that isn't JSON text is left out.
fn read_fields(map: &LoroMap) -> Fields {
    let mut out = Fields::new();
    map.for_each(|key, value| {
        if let ValueOrContainer::Value(LoroValue::String(s)) = value
            && let Ok(v) = serde_json::from_str(&s)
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

/// The sheet ids in tab order, each once.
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

fn cell_from(text: &str, table: &mut StyleTable, interned: &mut HashMap<String, StyleId>, style: impl FnOnce(&str) -> Option<Style>) -> Option<Cell> {
    let d = decode(text)?;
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
    (!cell.is_blank()).then_some(cell)
}

/// `base` with the document's rest fields and cells for sheet `id` (its name and the rest of `base`
/// kept).
fn read_sheet(doc: &LoroDoc, id: &str, base: &Sheet, table: &mut StyleTable, cache: &mut Styles) -> Sheet {
    let styles_map = doc.get_map(schema::STYLES);
    let crdt = read_fields(&doc.get_map(&*schema::sheet_root(id)));
    let mut sheet = fields::sheet_from(base, SHEET_REST, &crdt, table, |key| cache.style(key, || map_string(&styles_map, key)));
    let mut interned: HashMap<String, StyleId> = HashMap::new();
    let mut blocks: Vec<u32> = doc.get_map(&*schema::blocks_root(id)).keys().filter_map(|k| k.parse().ok()).collect();
    blocks.sort_unstable();
    for block in blocks {
        doc.get_map(&*schema::cells_root(id, block)).for_each(|key, value| {
            let Some(at) = schema::parse_cell_key(key).filter(|at| schema::block_of(at.row) == block) else { return };
            let ValueOrContainer::Value(LoroValue::String(text)) = value else { return };
            if let Some(cell) = cell_from(&text, table, &mut interned, |k| cache.style(k, || map_string(&styles_map, k))) {
                sheet.cells.set(at, cell);
            }
        });
    }
    sheet
}

/// The parts of `wb` that co-editors won't get: what GridCraft keeps only to write back the file
/// it came from.
fn left_out(wb: &Workbook) -> Vec<String> {
    let mut out = Vec::new();
    if wb.preserved.is_some() || wb.sheets.iter().any(|s| s.preserved.is_some()) {
        out.push("parts of the file GridCraft doesn't edit, kept only for saving it again".to_string());
    }
    if wb.preserved_table_styles.is_some() {
        out.push("the file's own table style definitions".to_string());
    }
    if !wb.macros_unread.is_empty() {
        out.push("macros from a newer GridCraft".to_string());
    }
    if wb.dropped_model.is_some() {
        out.push("the data model the file was too large to keep".to_string());
    }
    out
}
