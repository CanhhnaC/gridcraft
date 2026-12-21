//! The parts of a workbook the document keeps one block each, so two replicas that change
//! different ones at once both keep their change, and the same one changed at once keeps one
//! writer's ([`crate::conflict`] tells the other):
//!
//! - *lists*: a sheet's charts, pictures, shapes, tables, slicers, controls, pivots, conditional
//!   formats, validations, sparklines and edit ranges, each entry under a key the replica that
//!   added it minted, with its place in the list as a number between its neighbours' (`z`);
//! - *attached*: a sheet's comments, hyperlinks and cell pictures, each under the lines of its
//!   cell, so it follows its row and column wherever they go and goes with them;
//! - *names*: the defined names, each under its scope's sheet id and its name in lower case.
//!
//! The ranges inside a list entry are positions until they are encoded by id; a list entry written
//! by someone who hadn't seen a row inserted can point at the old place (plan 5.3).
//!
//! A text of [`BLOB_MIN`] bytes or more (a picture's bytes) goes to the `blobs` root under a hash
//! of its content, and the block holds the hash: a picture moved writes its place, not its bytes.
//! A blob stays in the document once written.
//!
//! What two edits made at once give (each rule has a test in the engine's `collab_objects` tests):
//!
//! | At once | Result |
//! | --- | --- |
//! | two objects added with the same id, or two tables with the same name | both kept; the later in sheet and list order gets a free id or `<name>_2`, the same on every replica, and the next flush writes it back |
//! | two entries of one list changed | both changes kept |
//! | the same entry, setting or name changed | the change Loro orders last kept; its other writer is told |
//! | an entry changed while lines move on its sheet | kept as written, its ranges by position; every replica that sees both is told to check them |
//! | a comment or link on a line another inserts above or deletes | it follows its line, or goes with it |
//! | cells sorted or moved where another types | the typed cells may land elsewhere; the typist is told |
//!
//! A table renamed this way keeps the formulas that named it naming the table that kept the name.

use std::collections::{HashMap, HashSet};

use std::sync::Arc;

use gridcraft_core::CellRef;
use gridcraft_model::{Sheet, Workbook};
use loro::{LoroDoc, LoroError, LoroMap, LoroValue, ValueOrContainer};
use serde_json::{Map, Value as Json};

use crate::fields::{Fields, SHEET_ATTACHED, SHEET_LISTS};
use crate::formula::SheetLines;
use crate::schema;
use crate::styles::hash;

const BLOB_MIN: usize = 1024;
const BLOB_MARK: char = '\u{1}';

/// A list entry's key and its place in the list's order.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Entry {
    pub key: String,
    pub z: f64,
}

/// The keys and places of a sheet's list entries, by field, in each list's order: what the
/// replica last wrote or read, beside the model it synced.
pub(crate) type ListKeys = HashMap<&'static str, Vec<Entry>>;

/// Writes to one root's blocks, each only where the document holds another text, noting each
/// write's (root, key).
pub(crate) struct Blocks<'a> {
    pub root: String,
    pub map: LoroMap,
    pub blobs: LoroMap,
    pub written: &'a mut Vec<(String, String)>,
}

impl<'a> Blocks<'a> {
    pub fn new(doc: &LoroDoc, root: String, written: &'a mut Vec<(String, String)>) -> Blocks<'a> {
        Blocks { map: doc.get_map(&*root), root, blobs: doc.get_map(schema::BLOBS), written }
    }

    pub fn put(&mut self, key: &str, text: Option<String>) -> Result<(), LoroError> {
        if map_string(&self.map, key) == text {
            return Ok(());
        }
        match &text {
            Some(t) => self.map.insert(key, t.as_str())?,
            None => self.map.delete(key)?,
        }
        self.written.push((self.root.clone(), key.to_string()));
        Ok(())
    }

    /// The block of a list entry or a name: its place and `v`.
    fn block(&self, z: f64, v: &Json) -> Result<String, LoroError> {
        Ok(Json::Object(Map::from_iter([("z".to_string(), Json::from(z)), ("v".to_string(), self.stash(v)?)])).to_string())
    }

    /// `v` with its long texts in the blobs root.
    fn stash(&self, v: &Json) -> Result<Json, LoroError> {
        Ok(match v {
            Json::String(s) if s.len() >= BLOB_MIN || s.starts_with(BLOB_MARK) => {
                let key = hash(s);
                if self.blobs.get(&key).is_none() {
                    self.blobs.insert(&key, s.as_str())?;
                }
                Json::String(format!("{BLOB_MARK}{key}"))
            }
            Json::Array(a) => Json::Array(a.iter().map(|x| self.stash(x)).collect::<Result<_, _>>()?),
            Json::Object(o) => Json::Object(o.iter().map(|(k, x)| Ok((k.clone(), self.stash(x)?))).collect::<Result<_, LoroError>>()?),
            other => other.clone(),
        })
    }
}

pub(crate) fn map_string(map: &LoroMap, key: &str) -> Option<String> {
    match map.get(key)? {
        ValueOrContainer::Value(LoroValue::String(s)) => Some(s.to_string()),
        _ => None,
    }
}

/// `v` with the texts it names in the blobs root put back.
fn unstash(v: Json, blobs: &LoroMap) -> Json {
    match v {
        Json::String(s) => match s.strip_prefix(BLOB_MARK) {
            Some(key) => Json::String(map_string(blobs, key).unwrap_or_default()),
            None => Json::String(s),
        },
        Json::Array(a) => Json::Array(a.into_iter().map(|x| unstash(x, blobs)).collect()),
        Json::Object(o) => Json::Object(o.into_iter().map(|(k, x)| (k, unstash(x, blobs))).collect()),
        other => other,
    }
}

fn split_key<'k>(key: &'k str, fields: &[&'static str]) -> Option<(&'static str, &'k str)> {
    let (field, rest) = key.split_once('/')?;
    Some((fields.iter().copied().find(|f| *f == field)?, rest))
}

fn read_block(text: &str, blobs: &LoroMap) -> Option<(f64, Json)> {
    let mut block: Map<String, Json> = serde_json::from_str(text).ok()?;
    let z = block.get("z")?.as_f64()?;
    Some((z, unstash(block.remove("v")?, blobs)))
}

fn sorted(mut found: Vec<(f64, String, Json)>) -> (Vec<Json>, Vec<Entry>) {
    found.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    found.into_iter().map(|(z, key, v)| (v, Entry { key, z })).unzip()
}

/// The list fields of sheet `id` as the document has them, each in its order, with their keys. A
/// field with no entries is left out, as the sheet's JSON leaves out an empty list.
pub(crate) fn read_lists(doc: &LoroDoc, id: &str) -> (Fields, ListKeys) {
    let blobs = doc.get_map(schema::BLOBS);
    let mut found: HashMap<&'static str, Vec<(f64, String, Json)>> = HashMap::new();
    doc.get_map(&*schema::objects_root(id)).for_each(|key, value| {
        let (Some((field, k)), ValueOrContainer::Value(LoroValue::String(text))) = (split_key(key, SHEET_LISTS), value) else { return };
        if let Some((z, v)) = read_block(&text, &blobs) {
            found.entry(field).or_default().push((z, k.to_string(), v));
        }
    });
    let mut fields = Fields::new();
    let mut keys = ListKeys::new();
    for (field, entries) in found {
        let (values, entries) = sorted(entries);
        fields.insert(field.to_string(), Json::Array(values));
        keys.insert(field, entries);
    }
    (fields, keys)
}

/// Writes entry `key` of list `field` as `v` at place `z`, where the document still holds `was`:
/// an entry another replica changed since is left to the next read.
pub(crate) fn restate(w: &mut Blocks<'_>, field: &str, key: &str, (z, v): (f64, &Json), was: &str) -> Result<(), LoroError> {
    let key = format!("{field}/{key}");
    if map_string(&w.map, &key).as_deref() != Some(was) {
        return Ok(());
    }
    let block = w.block(z, v)?;
    w.put(&key, Some(block))
}

fn entries(v: Option<&Json>) -> &[Json] {
    v.and_then(Json::as_array).map_or(&[], Vec::as_slice)
}

/// Writes list `field` as `new` has it. `old` is the list as this replica last synced it, `keys`
/// its entries' keys and places. An entry keeps its key when it keeps its id, or, among those
/// without one, when it is unchanged or in the place of one that changed; a new entry gets a key
/// from `mint`. Entries that kept their order keep their places, so a move or an insert writes
/// only what moved or came in, and an entry this replica didn't change is not written over what
/// another replica wrote. Returns the new list's keys and places.
pub(crate) fn write_list(
    w: &mut Blocks<'_>,
    field: &str,
    (old, keys): (Option<&Json>, &[Entry]),
    new: Option<&Json>,
    mint: &mut dyn FnMut() -> String,
) -> Result<Vec<Entry>, LoroError> {
    let (old, new) = (entries(old), entries(new));
    let fresh_keys: Vec<Entry>;
    let keys = if keys.len() == old.len() {
        keys
    } else {
        fresh_keys = Vec::new();
        &fresh_keys
    };
    let old = if keys.len() == old.len() { old } else { &[] };
    let assigned = matched(old, new);
    let mut out: Vec<Entry> = Vec::with_capacity(new.len());
    let places = order(&assigned.iter().map(|a| a.map(|i| keys[i].z)).collect::<Vec<_>>());
    for ((v, a), z) in new.iter().zip(&assigned).zip(places) {
        let key = match a {
            Some(i) => keys[*i].key.clone(),
            None => mint(),
        };
        if a.is_none_or(|i| old[i] != *v || keys[i].z.total_cmp(&z).is_ne()) {
            let block = w.block(z, v)?;
            w.put(&format!("{field}/{key}"), Some(block))?;
        }
        out.push(Entry { key, z });
    }
    let kept: HashSet<usize> = assigned.iter().flatten().copied().collect();
    for (i, e) in keys.iter().enumerate() {
        if !kept.contains(&i) {
            w.put(&format!("{field}/{}", e.key), None)?;
        }
    }
    Ok(out)
}

fn id_of(v: &Json) -> Option<String> {
    v.get("id").filter(|x| x.is_number()).map(Json::to_string)
}

/// For each entry of `new`, the entry of `old` it continues: the one with its id; else, among
/// entries without ids, an equal one in the longest run of equal entries in order, or one in the
/// same gap between those, in turn.
fn matched(old: &[Json], new: &[Json]) -> Vec<Option<usize>> {
    let mut assigned: Vec<Option<usize>> = vec![None; new.len()];
    let mut used = vec![false; old.len()];
    let mut by_id: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, v) in old.iter().enumerate().rev() {
        if let Some(id) = id_of(v) {
            by_id.entry(id).or_default().push(i);
        }
    }
    for (j, v) in new.iter().enumerate() {
        if let Some(i) = id_of(v).and_then(|id| by_id.get_mut(&id)?.pop()) {
            assigned[j] = Some(i);
            used[i] = true;
        }
    }
    let a: Vec<usize> = (0..old.len()).filter(|i| !used[*i] && id_of(&old[*i]).is_none()).collect();
    let b: Vec<usize> = (0..new.len()).filter(|j| assigned[*j].is_none() && id_of(&new[*j]).is_none()).collect();
    let pairs = common(&a, &b, |x, y| old[x] == new[y]);
    let mut anchors = pairs.clone();
    anchors.push((a.len(), b.len()));
    let mut prev = (0, 0);
    for (x, y) in anchors {
        for (oi, nj) in a[prev.0..x].iter().zip(&b[prev.1..y]) {
            assigned[*nj] = Some(*oi);
        }
        if x < a.len() && y < b.len() {
            assigned[b[y]] = Some(a[x]);
        }
        prev = (x + 1, y + 1);
    }
    assigned
}

/// The longest run of pairs (index in `a`, index in `b`), in order in both, whose items `same`
/// calls equal. Equal ends are taken first, so an edit in one place costs only its own part.
fn common(a: &[usize], b: &[usize], same: impl Fn(usize, usize) -> bool) -> Vec<(usize, usize)> {
    let head = a.iter().zip(b).take_while(|(x, y)| same(**x, **y)).count();
    let tail = a[head..].iter().rev().zip(b[head..].iter().rev()).take_while(|(x, y)| same(**x, **y)).count();
    let (ma, mb) = (&a[head..a.len() - tail], &b[head..b.len() - tail]);
    let mut len = vec![vec![0usize; mb.len() + 1]; ma.len() + 1];
    for i in (0..ma.len()).rev() {
        for j in (0..mb.len()).rev() {
            len[i][j] = if same(ma[i], mb[j]) { len[i + 1][j + 1] + 1 } else { len[i + 1][j].max(len[i][j + 1]) };
        }
    }
    let mut out: Vec<(usize, usize)> = (0..head).map(|k| (k, k)).collect();
    let (mut i, mut j) = (0, 0);
    while i < ma.len() && j < mb.len() {
        if same(ma[i], mb[j]) {
            out.push((head + i, head + j));
            i += 1;
            j += 1;
        } else if len[i + 1][j] >= len[i][j + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }
    out.extend((0..tail).map(|k| (a.len() - tail + k, b.len() - tail + k)));
    out
}

/// The places of a list's entries, in its new order, given the places of the entries it kept
/// (`None` for a new one). The longest run of kept places still in order stays; the others get
/// places spread between their neighbours', or 0, 1, 2… when the gaps are too fine to split.
fn order(kept: &[Option<f64>]) -> Vec<f64> {
    let n = kept.len();
    let stays = increasing(kept);
    let mut z = vec![0.0f64; n];
    let mut j = 0;
    while j < n {
        if let (true, Some(v)) = (stays[j], kept[j]) {
            z[j] = v;
            j += 1;
            continue;
        }
        let start = j;
        while j < n && !stays[j] {
            j += 1;
        }
        let lo = start.checked_sub(1).map(|p| z[p]);
        let hi = if j < n { kept[j] } else { None };
        let count = j - start;
        for k in 0..count {
            let (k1, count1) = (k as f64 + 1.0, count as f64 + 1.0);
            z[start + k] = match (lo, hi) {
                (None, None) => k as f64,
                (Some(lo), None) => lo + k1,
                (None, Some(hi)) => hi - (count - k) as f64,
                (Some(lo), Some(hi)) => lo + (hi - lo) * k1 / count1,
            };
        }
    }
    if z.iter().any(|v| !v.is_finite()) || z.windows(2).any(|w| w[0] >= w[1]) {
        return (0..n).map(|i| i as f64).collect();
    }
    z
}

/// Which of `places` are in the longest strictly increasing run of them.
fn increasing(places: &[Option<f64>]) -> Vec<bool> {
    let n = places.len();
    let mut best: Vec<(usize, Option<usize>)> = vec![(0, None); n];
    for j in 0..n {
        let Some(v) = places[j] else { continue };
        best[j] = (1, None);
        for i in 0..j {
            if let Some(u) = places[i]
                && u < v
                && best[i].0 + 1 > best[j].0
            {
                best[j] = (best[i].0 + 1, Some(i));
            }
        }
    }
    let mut stays = vec![false; n];
    let mut at = (0..n).filter(|j| places[*j].is_some()).max_by_key(|j| (best[*j].0, std::cmp::Reverse(*j)));
    while let Some(j) = at {
        stays[j] = true;
        at = best[j].1;
    }
    stays
}

/// An attached field's entries, by cell, from the sheet's JSON of it.
fn attached_entries(field: &str, v: Option<&Json>) -> Vec<(CellRef, Json)> {
    match v {
        Some(Json::Array(pairs)) if field == "cell_pictures" => pairs
            .iter()
            .filter_map(|p| match p.as_array().map(Vec::as_slice) {
                Some([at, v]) => Some((serde_json::from_value(at.clone()).ok()?, v.clone())),
                _ => None,
            })
            .collect(),
        Some(Json::Object(cells)) => cells.iter().filter_map(|(at, v)| Some((CellRef::parse(at)?, v.clone()))).collect(),
        _ => Vec::new(),
    }
}

/// An attached field's JSON as the sheet's JSON gives it; `None` for no entries.
fn attached_json(field: &str, mut entries: Vec<(CellRef, Json)>) -> Option<Json> {
    if entries.is_empty() {
        return None;
    }
    entries.sort_by_key(|(at, _)| *at);
    Some(if field == "cell_pictures" {
        Json::Array(entries.into_iter().map(|(at, v)| Json::Array(vec![serde_json::to_value(at).unwrap_or_default(), v])).collect())
    } else {
        Json::Object(entries.into_iter().map(|(at, v)| (at.a1(), v)).collect())
    })
}

fn attached_key(field: &str, lines: &SheetLines<'_>, at: CellRef) -> Option<String> {
    Some(format!("{field}/{}", schema::cell_key(&lines.rows.line_at(at.row)?, &lines.cols.line_at(at.col)?)))
}

/// Writes attached `field` of a sheet where `new` changed it since `old`, each entry under its
/// cell's lines. An entry `old` had is deleted where `now` (its place after this flush's line
/// edits; `None` when its line was deleted, and it goes with the line) holds none.
pub(crate) fn write_attached(
    w: &mut Blocks<'_>,
    field: &str,
    lines: &SheetLines<'_>,
    (old, new): (Option<&Json>, Option<&Json>),
    now: impl Fn(CellRef) -> Option<CellRef>,
) -> Result<(), LoroError> {
    let was: HashMap<String, Json> =
        attached_entries(field, old).into_iter().filter_map(|(at, v)| Some((now(at).and_then(|at| attached_key(field, lines, at))?, v))).collect();
    let mut live: HashSet<String> = HashSet::new();
    for (at, v) in attached_entries(field, new) {
        let Some(key) = attached_key(field, lines, at) else { continue };
        if was.get(&key) != Some(&v) {
            w.put(&key, Some(w.stash(&v)?.to_string()))?;
        }
        live.insert(key);
    }
    for key in was.keys().filter(|k| !live.contains(*k)) {
        w.put(key, None)?;
    }
    Ok(())
}

/// The attached fields of sheet `lines` as the document has them, at the places their lines have
/// now; an entry on a line that doesn't show is left out.
pub(crate) fn read_attached(doc: &LoroDoc, lines: &SheetLines<'_>) -> Fields {
    let blobs = doc.get_map(schema::BLOBS);
    let mut found: HashMap<&'static str, Vec<(CellRef, Json)>> = HashMap::new();
    doc.get_map(&*schema::attached_root(lines.id)).for_each(|key, value| {
        let (Some((field, cell)), ValueOrContainer::Value(LoroValue::String(text))) = (split_key(key, SHEET_ATTACHED), value) else { return };
        let Some((row, col)) = schema::parse_cell_key(cell) else { return };
        let (Some(r), Some(c), Ok(v)) = (lines.rows.index_of(&row), lines.cols.index_of(&col), serde_json::from_str::<Json>(&text)) else { return };
        found.entry(field).or_default().push((CellRef::new(r, c), unstash(v, &blobs)));
    });
    found.into_iter().filter_map(|(field, entries)| Some((field.to_string(), attached_json(field, entries)?))).collect()
}

/// A defined name's key: its scope's sheet id (empty for the workbook) and its name in lower case.
fn name_key(v: &Json, sheet_ids: &[String]) -> Option<String> {
    let scope = match v.get("scope") {
        Some(Json::Number(n)) => sheet_ids.get(usize::try_from(n.as_u64()?).ok()?).filter(|id| !id.is_empty())?.as_str(),
        _ => "",
    };
    Some(format!("{scope}/{}", v.get("name")?.as_str()?.to_lowercase()))
}

/// Writes the defined names where `new` changed them since `old` (with `keys`, as this replica
/// last synced them), each under its key, its scope as its sheet's id; `sheet_ids` are the
/// sheets' ids in the model's order. Returns the names' keys and places.
pub(crate) fn write_names(
    w: &mut Blocks<'_>,
    (old, keys): (Option<&Json>, &[Entry]),
    new: Option<&Json>,
    sheet_ids: &[String],
) -> Result<Vec<Entry>, LoroError> {
    let (old, new) = (entries(old), entries(new));
    let keys = if keys.len() == old.len() { keys } else { &[] };
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut named: Vec<(String, Json, &Json)> = Vec::with_capacity(new.len());
    for v in new {
        let Some(base) = name_key(v, sheet_ids) else { continue };
        let n = seen.entry(base.clone()).or_default();
        *n += 1;
        let key = if *n == 1 { base } else { format!("{base}#{n}") };
        let mut doc_form = v.clone();
        if let (Some(slot), Some((scope, _))) = (doc_form.get_mut("scope"), key.split_once('/')) {
            *slot = if scope.is_empty() { Json::Null } else { Json::String(scope.to_string()) };
        }
        named.push((key, doc_form, v));
    }
    let old_at: HashMap<&str, usize> = keys.iter().enumerate().map(|(i, e)| (e.key.as_str(), i)).collect();
    let assigned: Vec<Option<usize>> = named.iter().map(|(k, _, _)| old_at.get(k.as_str()).copied()).collect();
    let places = order(&assigned.iter().map(|a| a.map(|i| keys[i].z)).collect::<Vec<_>>());
    let unscoped = |v: &Json| {
        let mut v = v.clone();
        if let Some(o) = v.as_object_mut() {
            o.remove("scope");
        }
        v
    };
    let mut out = Vec::with_capacity(named.len());
    for (((key, v, model), z), a) in named.into_iter().zip(places).zip(&assigned) {
        if a.is_none_or(|i| unscoped(&old[i]) != unscoped(model) || keys[i].z.total_cmp(&z).is_ne()) {
            let block = w.block(z, &v)?;
            w.put(&key, Some(block))?;
        }
        out.push(Entry { key, z });
    }
    let live: HashSet<&str> = out.iter().map(|e| e.key.as_str()).collect();
    for e in keys {
        if !live.contains(e.key.as_str()) {
            w.put(&e.key, None)?;
        }
    }
    Ok(out)
}

/// The defined names as the document has them, in their order, each scope as the index of its
/// sheet in `sheet_ids`; a name whose sheet the room no longer has is left out. Returns the
/// workbook's JSON of them (`None` for none) and their keys and places.
pub(crate) fn read_names(doc: &LoroDoc, sheet_ids: &[String]) -> (Option<Json>, Vec<Entry>) {
    let blobs = doc.get_map(schema::BLOBS);
    let mut found: Vec<(f64, String, Json)> = Vec::new();
    doc.get_map(schema::NAMES).for_each(|key, value| {
        let ValueOrContainer::Value(LoroValue::String(text)) = value else { return };
        let Some((z, mut v)) = read_block(&text, &blobs) else { return };
        if let Some(slot) = v.get_mut("scope") {
            match slot.as_str().map(|id| sheet_ids.iter().position(|s| s == id)) {
                Some(Some(i)) => *slot = Json::from(i),
                Some(None) => return,
                None => *slot = Json::Null,
            }
        }
        found.push((z, key.to_string(), v));
    });
    let (values, entries) = sorted(found);
    ((!values.is_empty()).then_some(Json::Array(values)), entries)
}

/// The ids of a sheet's objects that share one id space, by list, in order.
/// The lists whose entries' ids share one space, in [`object_ids`]' order.
const OBJECT_LISTS: [&str; 6] = ["charts", "images", "shapes", "tables", "slicers", "controls"];

fn object_ids(s: &Sheet) -> [Vec<u32>; 6] {
    let ids = |v: &mut dyn Iterator<Item = u32>| v.collect::<Vec<_>>();
    [
        ids(&mut s.charts.iter().map(|o| o.id)),
        ids(&mut s.images.iter().map(|o| o.id)),
        ids(&mut s.shapes.iter().map(|o| o.id)),
        ids(&mut s.tables.iter().map(|o| o.id)),
        ids(&mut s.slicers.iter().map(|o| o.id)),
        ids(&mut s.controls.iter().map(|o| o.id)),
    ]
}

fn set_object_id(s: &mut Sheet, list: usize, at: usize, id: u32) {
    let slot = match list {
        0 => s.charts.get_mut(at).map(|o| &mut o.id),
        1 => s.images.get_mut(at).map(|o| &mut o.id),
        2 => s.shapes.get_mut(at).map(|o| &mut o.id),
        3 => s.tables.get_mut(at).map(|o| &mut o.id),
        4 => s.slicers.get_mut(at).map(|o| &mut o.id),
        _ => s.controls.get_mut(at).map(|o| &mut o.id),
    };
    if let Some(slot) = slot {
        *slot = id;
    }
}

/// Gives each object that shares its id or its table's name with one before it (in sheet order,
/// then list order) a free one: two replicas that add an object at once both take the same next
/// id, and the document keeps both. The objects' ids share one space, pivots' another. Every
/// replica reading the same document gives the same. Returns the entries it changed: (sheet index,
/// list, place in the list).
pub(crate) fn repair_ids(wb: &mut Workbook) -> Vec<(usize, &'static str, usize)> {
    let mut seen: HashSet<u32> = HashSet::new();
    let mut twice: Vec<(usize, usize, usize)> = Vec::new();
    for (si, s) in wb.sheets.iter().enumerate() {
        for (list, ids) in object_ids(s).iter().enumerate() {
            for (at, id) in ids.iter().enumerate() {
                if !seen.insert(*id) {
                    twice.push((si, list, at));
                }
            }
        }
    }
    let mut changed: Vec<(usize, &'static str, usize)> = Vec::new();
    for ((si, list, at), id) in twice.iter().zip(wb.free_object_ids(twice.len())) {
        set_object_id(Arc::make_mut(&mut wb.sheets[*si]), *list, *at, id);
        changed.push((*si, OBJECT_LISTS[*list], *at));
    }
    let mut pivots: HashSet<u32> = HashSet::new();
    let mut next = wb.sheets.iter().flat_map(|s| s.pivots.iter().map(|p| p.id)).max().unwrap_or(0);
    let mut names: HashSet<String> = HashSet::new();
    for si in 0..wb.sheets.len() {
        let s = &wb.sheets[si];
        let pivot_twice: Vec<usize> = s.pivots.iter().enumerate().filter(|(_, p)| !pivots.insert(p.id)).map(|(i, _)| i).collect();
        let name_twice: Vec<usize> = s.tables.iter().enumerate().filter(|(_, t)| !names.insert(t.name.to_lowercase())).map(|(i, _)| i).collect();
        if pivot_twice.is_empty() && name_twice.is_empty() {
            continue;
        }
        let s = Arc::make_mut(&mut wb.sheets[si]);
        for i in pivot_twice {
            next = next.saturating_add(1);
            s.pivots[i].id = next;
            pivots.insert(next);
            changed.push((si, "pivots", i));
        }
        for i in name_twice {
            let base = s.tables[i].name.clone();
            let name = (2..).map(|n| format!("{base}_{n}")).find(|n| !names.contains(&n.to_lowercase())).unwrap_or(base);
            names.insert(name.to_lowercase());
            s.tables[i].name = name;
            changed.push((si, "tables", i));
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_keep_their_keys_by_id_then_by_content_and_place() {
        let v = |s: &str| -> Json { serde_json::from_str(s).unwrap_or_default() };
        let old = [v(r#"{"id":3,"t":"a"}"#), v(r#"{"r":"A1"}"#), v(r#"{"r":"B1"}"#), v(r#"{"r":"C1"}"#)];
        let new = [v(r#"{"r":"A1"}"#), v(r#"{"r":"B2"}"#), v(r#"{"r":"C1"}"#), v(r#"{"id":3,"t":"b"}"#), v(r#"{"id":4}"#)];
        assert_eq!(matched(&old, &new), vec![Some(1), Some(2), Some(3), Some(0), None]);
    }

    #[test]
    fn places_stay_for_entries_in_order_and_spread_for_the_rest() {
        assert_eq!(order(&[Some(0.0), None, Some(1.0)]), vec![0.0, 0.5, 1.0]);
        assert_eq!(order(&[None, Some(0.0), Some(1.0)]), vec![-1.0, 0.0, 1.0]);
        assert_eq!(order(&[Some(1.0), Some(0.0), Some(2.0)]), vec![1.0, 1.5, 2.0]);
        assert_eq!(order(&[None, None]), vec![0.0, 1.0]);
        let tight = [Some(1.0), None, Some(1.0 + f64::EPSILON)];
        let z = order(&tight);
        assert!(z.windows(2).all(|w| w[0] < w[1]), "{z:?}");
    }
}
