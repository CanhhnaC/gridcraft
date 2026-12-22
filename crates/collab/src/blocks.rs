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
//! The ranges and cell references inside a list entry are kept by line id ([`crate::ranges`]), so an
//! entry written by someone who hadn't seen a row inserted still names the cells it was drawn on.
//!
//! A picture's block holds the hash of its bytes, which travel apart ([`crate::media`]): a picture
//! moved writes its place, not its bytes.
//!
//! What two edits made at once give (each rule has a test in the engine's `collab_objects` tests):
//!
//! | At once | Result |
//! | --- | --- |
//! | two objects added with the same id, or two tables with the same name | both kept; the later in sheet and list order gets a free id or `<name>_2`, the same on every replica, and the next flush writes it back |
//! | two entries of one list changed | both changes kept |
//! | the same entry, setting or name changed | the change Loro orders last kept; its other writer is told |
//! | an entry changed while lines move on its sheet | its ranges follow their lines; if a position on the sheet can't be named by id, every replica that sees both is told to check them |
//! | a comment or link on a line another inserts above or deletes | it follows its line, or goes with it |
//! | cells sorted or moved where another types | the typed cells may land elsewhere; the typist is told |
//!
//! A table renamed this way keeps the formulas that named it naming the table that kept the name.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use gridcraft_core::CellRef;
use gridcraft_model::{Sheet, Workbook};
use loro::{LoroDoc, LoroError, LoroMap, LoroValue, ValueOrContainer};
use serde_json::{Map, Value as Json};

use crate::fields::{self, Fields, NAMES_FIELD, SHEET_ATTACHED, SHEET_LISTS};
use crate::formula::{Book, SheetLines};
use crate::media::{self, Media};
use crate::ranges::{self, Dir, Walk};
use crate::replica::lock;
use crate::schema;
use crate::undo::{Journal, raw_string, untag};

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Entry {
    pub key: String,
    pub z: f64,
    /// The entry with its ranges by line id, as the document keeps them.
    pub enc: Json,
}

pub(crate) type ListKeys = HashMap<&'static str, Vec<Entry>>;

/// The key in [`ListKeys`] of the merged areas the document holds but nobody sees, each because it
/// overlaps one before it: two people merged there at once. The next change of the sheet's merged
/// areas removes them.
pub(crate) const SHADOWED: &str = "shadowed merges";

/// The key in [`ListKeys`] of the merged areas that deleted lines left with one cell. The document
/// keeps them so that they return with their lines. A line inserted beside that cell can land
/// inside such an area and give it two cells again; whoever inserts it takes the area out
/// ([`grown_back`]).
pub(crate) const COLLAPSED: &str = "collapsed merges";

pub(crate) struct Blocks<'a> {
    pub root: String,
    pub map: LoroMap,
    media: &'a Mutex<Media>,
    pub written: &'a mut Vec<(String, String)>,
    journal: Option<&'a mut Journal>,
    codec: Option<(Option<&'a SheetLines<'a>>, &'a Book<'a>)>,
}

impl<'a> Blocks<'a> {
    pub fn new(
        doc: &LoroDoc,
        media: &'a Mutex<Media>,
        root: String,
        written: &'a mut Vec<(String, String)>,
        journal: Option<&'a mut Journal>,
    ) -> Blocks<'a> {
        Blocks { map: doc.get_map(&*root), root, media, written, journal, codec: None }
    }

    /// Writes the ranges in a sheet's whole fields and in defined names by the ids of `book`'s lines
    /// ([`crate::ranges`]); `host` is the sheet whose lines unqualified references are on. An object
    /// list is encoded before it is compared with the synced copy, by [`ranges::list`].
    pub fn coded(mut self, host: Option<&'a SheetLines<'a>>, book: &'a Book<'a>) -> Blocks<'a> {
        self.codec = Some((host, book));
        self
    }

    fn encoded(&self, field: &str, v: &Json) -> Json {
        let Some((host, book)) = self.codec.filter(|_| field == NAMES_FIELD) else { return v.clone() };
        let mut v = v.clone();
        Walk::new(Dir::Encode, host, book).name(&mut v);
        v
    }

    /// A sheet field kept whole, as the document holds it.
    pub fn whole(&self, field: &str, v: &Json) -> Json {
        let Some((host, book)) = self.codec.filter(|_| ranges::WHOLE.contains(&field)) else { return v.clone() };
        let mut v = v.clone();
        Walk::new(Dir::Encode, host, book).whole(field, &mut v);
        v
    }

    pub fn put(&mut self, key: &str, text: Option<String>) -> Result<(), LoroError> {
        let was = raw_string(&self.map, key);
        if crate::undo::same(was.as_deref(), text.as_deref()) {
            return Ok(());
        }
        let raw = match &self.journal {
            Some(j) => j.stamp(text, was.as_deref()),
            None => text,
        };
        match &raw {
            Some(t) => self.map.insert(key, t.as_str())?,
            None => self.map.delete(key)?,
        }
        if let Some(j) = &mut self.journal {
            j.record(&self.root, key, was, raw);
        }
        self.written.push((self.root.clone(), key.to_string()));
        Ok(())
    }

    fn block(&self, field: &str, z: f64, v: &Json) -> String {
        Json::Object(Map::from_iter([("z".to_string(), Json::from(z)), ("v".to_string(), self.doc_form(field, &self.encoded(field, v)))])).to_string()
    }

    fn doc_form(&self, field: &str, v: &Json) -> Json {
        lock(self.media).hashed(field, v)
    }
}

pub(crate) fn map_string(map: &LoroMap, key: &str) -> Option<String> {
    raw_string(map, key).map(|s| untag(&s).to_string()).filter(|s| !s.is_empty())
}

fn split_key<'k>(key: &'k str, fields: &[&'static str]) -> Option<(&'static str, &'k str)> {
    let (field, rest) = key.split_once('/')?;
    Some((fields.iter().copied().find(|f| *f == field)?, rest))
}

fn read_block(text: &str) -> Option<(f64, Json)> {
    let mut block: Map<String, Json> = serde_json::from_str(text).ok()?;
    let z = block.get("z")?.as_f64()?;
    Some((z, block.remove("v")?))
}

/// [`fields::reads`] of a sheet's entry as the document holds it, a picture without its bytes.
fn reads(field: &str, v: &mut Json) -> bool {
    let data = match v.get_mut("data") {
        Some(Json::String(data)) if media::PICTURES.contains(&field) && media::holds(data) => std::mem::take(data),
        _ => return fields::reads(field, v),
    };
    let reads = fields::reads(field, v);
    v["data"] = Json::String(data);
    reads
}

fn sorted(mut found: Vec<(f64, String, Json, Json)>) -> (Vec<Json>, Vec<Entry>) {
    found.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    found.into_iter().map(|(z, key, v, enc)| (v, Entry { key, z, enc })).unzip()
}

pub(crate) fn read_lists(doc: &LoroDoc, media: &Mutex<Media>, host: &SheetLines<'_>, book: &Book<'_>) -> (Fields, ListKeys, usize) {
    let mut found: HashMap<&'static str, Vec<(f64, String, Json, Json)>> = HashMap::new();
    let mut collapsed: Vec<Entry> = Vec::new();
    let mut media = lock(media);
    let id = host.id;
    let mut blocks: Vec<(&'static str, String, f64, Json)> = Vec::new();
    doc.get_map(&*schema::objects_root(id)).for_each(|key, value| {
        let (Some((field, k)), ValueOrContainer::Value(LoroValue::String(text))) = (split_key(key, SHEET_LISTS), value) else { return };
        if let Some((z, v)) = read_block(untag(&text)) {
            blocks.push((field, k.to_string(), z, v));
        }
    });
    // Every replica has to stop filling in table columns at the same block.
    blocks.sort_unstable_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
    let mut walk = Walk::new(Dir::Decode, Some(host), book);
    for (field, key, z, mut v) in blocks {
        let enc = media.resolved((id, field), v.clone());
        if walk.entry(field, &mut v) {
            if !reads(field, &mut v) {
                continue;
            }
            found.entry(field).or_default().push((z, key, media.resolved((id, field), v), enc));
        } else if field == "merges" && ranges::range_pos(&v).is_some() {
            collapsed.push(Entry { key, z, enc });
        }
    }
    let kept = walk.kept;
    let mut fields = Fields::new();
    let mut keys = ListKeys::new();
    for (field, entries) in found {
        let (mut values, mut entries) = sorted(entries);
        if field == "merges" {
            keys.insert(SHADOWED, drop_overlaps(&mut values, &mut entries));
        }
        fields.insert(field.to_string(), Json::Array(values));
        keys.insert(field, entries);
    }
    if !collapsed.is_empty() {
        keys.insert(COLLAPSED, collapsed);
    }
    (fields, keys, kept)
}

/// Splits the [`COLLAPSED`] areas into those that have more than one cell on the lines of `host`
/// and those that still have not.
pub(crate) fn grown_back(collapsed: Vec<Entry>, host: &SheetLines<'_>, book: &Book<'_>) -> (Vec<Entry>, Vec<Entry>) {
    collapsed.into_iter().partition(|e| Walk::new(Dir::Decode, Some(host), book).entry("merges", &mut e.enc.clone()))
}

type Area = ((u32, u32), (u32, u32));

fn overlap(a: &Area, b: &Area) -> bool {
    let (((r0, c0), (r1, c1)), ((s0, d0), (s1, d1))) = (a, b);
    r0 <= s1 && s0 <= r1 && c0 <= d1 && d0 <= c1
}

fn any_overlap(areas: &[Area]) -> bool {
    let mut by_row: Vec<&Area> = areas.iter().collect();
    by_row.sort_unstable();
    let mut open: Vec<&Area> = Vec::new();
    by_row.into_iter().any(|a| {
        open.retain(|b| b.1.0 >= a.0.0);
        let hit = open.iter().any(|b| overlap(a, b));
        open.push(a);
        hit
    })
}

/// Takes out the merged areas that overlap one before them, and returns those that differ from it
/// with their own key and those that repeat it with an empty `enc`.
fn drop_overlaps(values: &mut Vec<Json>, entries: &mut Vec<Entry>) -> Vec<Entry> {
    let areas: Vec<Option<Area>> = values.iter().map(ranges::range_pos).collect();
    if !any_overlap(&areas.iter().flatten().copied().collect::<Vec<_>>()) {
        return Vec::new();
    }
    let mut shown: Vec<Area> = Vec::new();
    let mut shadowed = Vec::new();
    let (mut kept_values, mut kept) = (Vec::new(), Vec::new());
    for ((v, mut e), area) in values.drain(..).zip(entries.drain(..)).zip(areas) {
        match area.and_then(|a| shown.iter().find(|b| overlap(&a, b)).map(|b| *b == a)) {
            Some(same) => {
                if same {
                    e.enc = Json::Null;
                }
                shadowed.push(e);
            }
            None => {
                shown.extend(area);
                kept_values.push(v);
                kept.push(e);
            }
        }
    }
    (*values, *entries) = (kept_values, kept);
    shadowed
}

pub(crate) fn restate(w: &mut Blocks<'_>, field: &str, key: &str, (z, v): (f64, &Json), was: &str) -> Result<(), LoroError> {
    let key = format!("{field}/{key}");
    if map_string(&w.map, &key).as_deref() != Some(was) {
        return Ok(());
    }
    let block = w.block(field, z, v);
    w.put(&key, Some(block))
}

fn entries(v: Option<&Json>) -> &[Json] {
    v.and_then(Json::as_array).map_or(&[], Vec::as_slice)
}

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
            let block = w.block(field, z, v);
            w.put(&format!("{field}/{key}"), Some(block))?;
        }
        out.push(Entry { key, z, enc: v.clone() });
    }
    let kept: HashSet<usize> = assigned.iter().flatten().copied().collect();
    for (i, e) in keys.iter().enumerate() {
        if !kept.contains(&i) {
            w.put(&format!("{field}/{}", e.key), None)?;
        }
    }
    Ok(out)
}

/// An entry without its `priority`, which changes for every entry when one is put in front.
fn bare(v: &Json) -> Json {
    let mut v = v.clone();
    if let Some(o) = v.as_object_mut() {
        o.remove("priority");
    }
    v
}

fn id_of(v: &Json) -> Option<String> {
    v.get("id").filter(|x| x.is_number()).map(Json::to_string)
}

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
    let (bare_old, bare_new): (Vec<Json>, Vec<Json>) = (old.iter().map(bare).collect(), new.iter().map(bare).collect());
    let mut anchors = common(&a.iter().map(|i| &bare_old[*i]).collect::<Vec<_>>(), &b.iter().map(|j| &bare_new[*j]).collect::<Vec<_>>());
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

/// Pairs of places that hold equal entries, in order on both sides. Equal entries are looked up,
/// not compared pairwise: a row inserted above moves every range of a list at once, and a sheet
/// can have thousands.
fn common(a: &[&Json], b: &[&Json]) -> Vec<(usize, usize)> {
    let mut at: HashMap<&Json, VecDeque<usize>> = HashMap::new();
    for (i, v) in a.iter().enumerate() {
        at.entry(v).or_default().push_back(i);
    }
    let found: Vec<Option<usize>> = b.iter().map(|v| at.get_mut(v)?.pop_front()).collect();
    let stays = increasing(&found.iter().map(|i| i.map(|i| i as f64)).collect::<Vec<_>>());
    found.into_iter().enumerate().filter(|(j, _)| stays[*j]).filter_map(|(j, i)| Some((i?, j))).collect()
}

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

/// Which places are in the longest run that grows, the earliest such run when several are as long.
/// `ends[l]` holds the places a run of `l + 1` can end at: their values never grow along it, so
/// both searches can halve it.
fn increasing(places: &[Option<f64>]) -> Vec<bool> {
    let mut ends: Vec<Vec<(f64, usize)>> = Vec::new();
    let mut before: Vec<Option<usize>> = vec![None; places.len()];
    for (j, v) in places.iter().enumerate() {
        let Some(v) = v.filter(|v| !v.is_nan()) else { continue };
        let l = ends.partition_point(|run| run.last().is_some_and(|(u, _)| *u < v));
        if let Some(shorter) = l.checked_sub(1).map(|l| &ends[l]) {
            before[j] = shorter.get(shorter.partition_point(|(u, _)| *u >= v)).map(|(_, i)| *i);
        }
        if l == ends.len() {
            ends.push(Vec::new());
        }
        ends[l].push((v, j));
    }
    let mut stays = vec![false; places.len()];
    let mut at = ends.last().and_then(|run| run.first()).map(|(_, j)| *j);
    while let Some(j) = at {
        stays[j] = true;
        at = before[j];
    }
    stays
}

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
            w.put(&key, Some(w.doc_form(field, &v).to_string()))?;
        }
        live.insert(key);
    }
    for key in was.keys().filter(|k| !live.contains(*k)) {
        w.put(key, None)?;
    }
    Ok(())
}

pub(crate) fn read_attached(doc: &LoroDoc, media: &Mutex<Media>, lines: &SheetLines<'_>) -> Fields {
    let mut found: HashMap<&'static str, Vec<(CellRef, Json)>> = HashMap::new();
    let mut media = lock(media);
    doc.get_map(&*schema::attached_root(lines.id)).for_each(|key, value| {
        let (Some((field, cell)), ValueOrContainer::Value(LoroValue::String(text))) = (split_key(key, SHEET_ATTACHED), value) else { return };
        let Some((row, col)) = schema::parse_cell_key(cell) else { return };
        let (Some(r), Some(c), Ok(mut v)) = (lines.rows.index_of(&row), lines.cols.index_of(&col), serde_json::from_str::<Json>(untag(&text))) else {
            return;
        };
        if !reads(field, &mut v) {
            return;
        }
        found.entry(field).or_default().push((CellRef::new(r, c), media.resolved((lines.id, field), v)));
    });
    found.into_iter().filter_map(|(field, entries)| Some((field.to_string(), attached_json(field, entries)?))).collect()
}

fn name_key(v: &Json, sheet_ids: &[String]) -> Option<String> {
    let scope = match v.get("scope") {
        Some(Json::Number(n)) => sheet_ids.get(usize::try_from(n.as_u64()?).ok()?).filter(|id| !id.is_empty())?.as_str(),
        _ => "",
    };
    Some(format!("{scope}/{}", v.get("name")?.as_str()?.to_lowercase()))
}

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
        let same = |i: usize| unscoped(&old[i]) == unscoped(model);
        if a.is_none_or(|i| !same(i) || keys[i].z.total_cmp(&z).is_ne()) {
            let block = w.block(NAMES_FIELD, z, &v);
            w.put(&key, Some(block))?;
        }
        let enc = match a {
            Some(i) if same(*i) => keys[*i].enc.clone(),
            _ => w.encoded(NAMES_FIELD, &v),
        };
        out.push(Entry { key, z, enc });
    }
    let live: HashSet<&str> = out.iter().map(|e| e.key.as_str()).collect();
    for e in keys {
        if !live.contains(e.key.as_str()) {
            w.put(&e.key, None)?;
        }
    }
    Ok(out)
}

/// The names `keys` stand for, as the document's text reads under the lines `book` has now.
pub(crate) fn names_now(keys: &[Entry], book: &Book<'_>) -> Json {
    let read = |e: &Entry| {
        let mut v = e.enc.clone();
        Walk::new(Dir::Decode, None, book).name(&mut v);
        v
    };
    Json::Array(keys.iter().map(read).collect())
}

/// Whether an entry holds a reference that names a line of one of `sheets`, by sheet id.
pub(crate) fn reads_sheet(keys: &ListKeys, sheets: &[&str]) -> bool {
    fn hit(v: &Json, marks: &[String]) -> bool {
        match v {
            Json::String(s) => marks.iter().any(|m| s.contains(m)),
            Json::Array(a) => a.iter().any(|v| hit(v, marks)),
            Json::Object(o) => o.values().any(|v| hit(v, marks)),
            _ => false,
        }
    }
    let marks: Vec<String> = sheets.iter().map(|id| format!("|{id}!")).collect();
    keys.values().flatten().any(|e| hit(&e.enc, &marks))
}

pub(crate) fn read_names(doc: &LoroDoc, sheet_ids: &[String], book: &Book<'_>) -> (Option<Json>, Vec<Entry>) {
    let mut found: Vec<(f64, String, Json, Json)> = Vec::new();
    doc.get_map(schema::NAMES).for_each(|key, value| {
        let ValueOrContainer::Value(LoroValue::String(text)) = value else { return };
        let Some((z, mut v)) = read_block(untag(&text)) else { return };
        let enc = v.clone();
        Walk::new(Dir::Decode, None, book).name(&mut v);
        if let Some(slot) = v.get_mut("scope") {
            match slot.as_str().map(|id| sheet_ids.iter().position(|s| s == id)) {
                Some(Some(i)) => *slot = Json::from(i),
                Some(None) => return,
                None => *slot = Json::Null,
            }
        }
        if fields::reads(NAMES_FIELD, &v) {
            found.push((z, key.to_string(), v, enc));
        }
    });
    let (values, entries) = sorted(found);
    ((!values.is_empty()).then_some(Json::Array(values)), entries)
}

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
    fn a_long_list_whose_every_range_moved_keeps_its_keys_by_place() {
        let list = |shift: usize| -> Vec<Json> { (0..20_000).map(|n| Json::from(format!("A{}", 2 * n + shift))).collect() };
        assert_eq!(matched(&list(0), &list(1)), (0..20_000).map(Some).collect::<Vec<_>>());
    }

    #[test]
    fn the_run_that_stays_is_the_one_a_pairwise_search_finds() {
        fn pairwise(places: &[Option<f64>]) -> Vec<bool> {
            let mut best: Vec<(usize, Option<usize>)> = vec![(0, None); places.len()];
            for j in 0..places.len() {
                let Some(v) = places[j] else { continue };
                best[j] = (1, None);
                for i in 0..j {
                    if places[i].is_some_and(|u| u < v) && best[i].0 + 1 > best[j].0 {
                        best[j] = (best[i].0 + 1, Some(i));
                    }
                }
            }
            let mut stays = vec![false; places.len()];
            let mut at = (0..places.len()).filter(|j| places[*j].is_some()).max_by_key(|j| (best[*j].0, std::cmp::Reverse(*j)));
            while let Some(j) = at {
                stays[j] = true;
                at = best[j].1;
            }
            stays
        }
        let mut state = 1u64;
        let mut below = |n: u64| {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) % n
        };
        for _ in 0..5_000 {
            let places: Vec<_> = (0..below(12)).map(|_| Some(below(9)).filter(|v| *v > 0).map(|v| v as f64)).collect();
            assert_eq!(increasing(&places), pairwise(&places), "{places:?}");
        }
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
