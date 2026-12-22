//! Undo for co-editing, kept apart from Loro's `UndoManager`, which drops the inverse of a step
//! once any other write reaches a key the step wrote, even an undo of that write.
//!
//! A step is the list of entries one flush wrote, each with the text it replaced and the text it
//! left ([`Step`]). Every string entry a step writes starts with the step's id between two
//! [`TAG`] characters, so the document says which write an entry holds; an entry a step clears
//! keeps that tag on an empty text. Texts a plain flush, the seed or a repair wrote carry none.
//! Undoing a step, per entry and per attribute of the entry (the content of a cell and each leaf
//! of its style; each leaf of a JSON entry):
//!
//! 1. an attribute the entry still holds as the step left it goes back to what it was; one
//!    anyone changed since stays;
//! 2. what it was is not an undone write: the ledger root [`LEDGER`] holds, for each undone
//!    step and entry, the texts the entry held before and after the step, and a text whose step is
//!    in the ledger is replaced by what that step replaced, until one is left that is not;
//! 3. a restored text keeps the tag it had, so redo and undo give back the very write.
//!
//! A text an undo builds from the entry's present text (some attributes put back, the rest as
//! others wrote them) is tagged with the step's id and the tags it was built from, `id<parent`:
//! when a parent turns out to be undone, the attributes the text still has from that write are
//! put back too. After an import, an entry that holds an undone write goes back the same way
//! ([`heal`]); that is how two undos that crossed end on the original.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::LazyLock;

use gridcraft_model::Style;
use loro::{LoroDoc, LoroMap, LoroValue, ValueOrContainer};
use serde_json::Value as Json;

use crate::cells;
use crate::schema::{self, AxisPart, Root};
use crate::styles::Styles;

pub(crate) const TAG: char = '\u{2}';
const SEP: char = '\u{1}';
const PARENT: char = '<';
const MAX_PARENTS: usize = 6;
const DEPTH_PARENTS: usize = 4;
const PATH: char = '\u{1f}';

/// The root map of the ledger of undone writes: `<step id>\u{1}<root>\u{1}<key>` to `+` and the
/// text the entry held before the step, or `-` when it held none.
pub const LEDGER: &str = "undone";

pub(crate) const MAX_STEPS: usize = 100;

const WALK: usize = 64;
const MAX_LEAVES: usize = 256;
/// Levels of a JSON object an attribute can be: `font/bold` is one, `fill/fg/Rgb` is `fill/fg`.
const DEPTH: usize = 2;

pub(crate) fn split(raw: &str) -> (Option<&str>, &str) {
    if let Some(rest) = raw.strip_prefix(TAG)
        && let Some((tag, text)) = rest.split_once(TAG)
    {
        return (Some(tag), text);
    }
    (None, raw)
}

pub(crate) fn untag(raw: &str) -> &str {
    split(raw).1
}

fn tag_of(raw: &str) -> Option<&str> {
    split(raw).0
}

pub(crate) fn tagged(tag: &str, text: &str) -> String {
    format!("{TAG}{tag}{TAG}{text}")
}

pub(crate) fn text_of(raw: Option<&str>) -> Option<&str> {
    raw.map(untag).filter(|t| !t.is_empty())
}

pub(crate) fn same(was: Option<&str>, text: Option<&str>) -> bool {
    text_of(was) == text
}

fn own(tag: &str) -> &str {
    tag.split(PARENT).next().unwrap_or(tag)
}

fn parents(tag: &str) -> impl Iterator<Item = &str> {
    tag.split(PARENT).skip(1)
}

fn built_on(id: &str, from: &[Option<&str>], not: &str) -> String {
    let mut out = id.to_string();
    let mut seen = vec![id, not];
    let mut n = 0;
    for tag in from.iter().filter_map(|raw| raw.and_then(tag_of)) {
        for t in std::iter::once(own(tag)).chain(parents(tag)) {
            if n < MAX_PARENTS && !seen.contains(&t) {
                seen.push(t);
                out.push(PARENT);
                out.push_str(t);
                n += 1;
            }
        }
    }
    out
}

pub(crate) fn raw_string(map: &LoroMap, key: &str) -> Option<String> {
    match map.get(key)? {
        ValueOrContainer::Value(LoroValue::String(s)) => Some(s.to_string()),
        _ => None,
    }
}

pub(crate) fn read_slot(doc: &LoroDoc, root: &str, key: &str, kind: &Kind) -> Option<String> {
    let map = doc.get_map(root);
    match kind {
        Kind::Mark => map.get(key).map(|_| "1".to_string()),
        _ => raw_string(&map, key),
    }
}

pub(crate) struct Touch {
    pub root: u32,
    pub key: String,
    pub before: Option<String>,
    pub after: Option<String>,
    /// The step changed nothing here that still holds: kept only to say, when undone or redone,
    /// that the step's writes here are undone or back.
    pub skipped: bool,
}

#[derive(Clone, Debug)]
pub(crate) enum ListOp {
    Insert { id: String },
    Delete { id: String, after: Option<String> },
    Move { id: String, after: Option<String> },
}

pub(crate) struct Step {
    pub id: String,
    pub label: String,
    pub roots: Vec<String>,
    pub touches: Vec<Touch>,
    pub lists: Vec<ListOp>,
    /// For the step an undo made: the step it undid, whose ledger entries a redo removes.
    pub inverse_of: Option<String>,
}

impl Step {
    fn new(id: String, label: &str) -> Step {
        Step { id, label: label.to_string(), roots: Vec::new(), touches: Vec::new(), lists: Vec::new(), inverse_of: None }
    }

    fn root(&mut self, root: &str) -> u32 {
        match self.roots.iter().rposition(|r| r == root) {
            Some(i) => i as u32,
            None => {
                self.roots.push(root.to_string());
                self.roots.len() as u32 - 1
            }
        }
    }

    fn is_empty(&self) -> bool {
        self.touches.is_empty() && self.lists.is_empty()
    }
}

#[derive(Default)]
pub(crate) struct Journal {
    next: u64,
    open: Option<Step>,
    last_root: Option<(String, u32)>,
    muted: bool,
}

impl Journal {
    pub fn begin(&mut self, peer: u64, label: &str) {
        let id = self.fresh(peer);
        self.open = Some(Step::new(id, label));
        self.last_root = None;
    }

    pub fn fresh(&mut self, peer: u64) -> String {
        self.next += 1;
        format!("{peer:x}.{:x}", self.next)
    }

    /// While muted (a sheet this step creates), writes are neither tagged nor recorded: the list
    /// operation that adds the sheet is what undo takes back.
    pub fn mute(&mut self, on: bool) {
        self.muted = on;
    }

    /// `text` as the document holds it for the open step: what it keeps from `was` it keeps as the
    /// writes that made it, so the tag names them as parents.
    pub fn stamp(&self, text: Option<String>, was: Option<&str>) -> Option<String> {
        match &self.open {
            Some(step) if !self.muted => Some(tagged(&built_on(&step.id, &[was], ""), text.as_deref().unwrap_or(""))),
            _ => text,
        }
    }

    pub fn record(&mut self, root: &str, key: &str, before: Option<String>, after: Option<String>) {
        let Some(step) = self.open.as_mut().filter(|_| !self.muted) else { return };
        let root = match &self.last_root {
            Some((r, i)) if r == root => *i,
            _ => {
                let i = step.root(root);
                self.last_root = Some((root.to_string(), i));
                i
            }
        };
        step.touches.push(Touch { root, key: key.to_string(), before, after, skipped: false });
    }

    pub fn list(&mut self, op: ListOp) {
        if let Some(step) = self.open.as_mut().filter(|_| !self.muted) {
            step.lists.push(op);
        }
    }

    pub fn finish(&mut self) -> Option<Step> {
        self.muted = false;
        self.open.take().filter(|s| !s.is_empty())
    }
}

pub(crate) enum Kind {
    Cell,
    Json(Option<&'static Json>),
    Mark,
}

static LINE_DEFAULT: LazyLock<Json> = LazyLock::new(|| serde_json::to_value(gridcraft_model::LineInfo::default()).unwrap_or_default());

pub(crate) fn kind_of(root: &str) -> Kind {
    match schema::parse_root(root) {
        Some(Root::Cells(..)) => Kind::Cell,
        Some(Root::Axis(_, _, AxisPart::Shown | AxisPart::Deleted)) => Kind::Mark,
        Some(Root::Format(..)) => Kind::Json(Some(&LINE_DEFAULT)),
        _ => Kind::Json(None),
    }
}

pub(crate) struct Ctx<'a> {
    pub doc: &'a LoroDoc,
    pub styles: &'a mut Styles,
    pub normal: &'a Style,
    leaves: HashMap<(Option<String>, Option<String>), Vec<String>>,
}

impl<'a> Ctx<'a> {
    pub fn new(doc: &'a LoroDoc, styles: &'a mut Styles, normal: &'a Style) -> Ctx<'a> {
        Ctx { doc, styles, normal, leaves: HashMap::new() }
    }

    fn style(&mut self, key: Option<&str>) -> Style {
        match key {
            None => self.normal.clone(),
            Some(k) => {
                let styles = self.doc.get_map(schema::STYLES);
                self.styles.style(k, || raw_string(&styles, k)).unwrap_or_else(|| self.normal.clone())
            }
        }
    }

    fn style_leaves(&mut self, key: Option<&str>) -> BTreeMap<String, Json> {
        let mut out = BTreeMap::new();
        flatten(&serde_json::to_value(self.style(key)).unwrap_or_default(), String::new(), &mut out);
        out
    }

    fn style_diff(&mut self, a: Option<&str>, b: Option<&str>) -> Vec<String> {
        let id = (a.map(str::to_string), b.map(str::to_string));
        if let Some(v) = self.leaves.get(&id) {
            return v.clone();
        }
        let (la, lb) = (self.style_leaves(a), self.style_leaves(b));
        let diff: Vec<String> =
            la.keys().chain(lb.keys()).collect::<BTreeSet<_>>().into_iter().filter(|k| la.get(*k) != lb.get(*k)).cloned().collect();
        self.leaves.insert(id, diff.clone());
        diff
    }
}

fn flatten(v: &Json, path: String, out: &mut BTreeMap<String, Json>) {
    match v {
        Json::Object(m) if !m.is_empty() && path.split(PATH).count() < DEPTH => {
            for (k, v) in m {
                let p = if path.is_empty() { k.clone() } else { format!("{path}{PATH}{k}") };
                flatten(v, p, out);
            }
        }
        Json::Object(m) if m.is_empty() && path.is_empty() => {}
        _ => {
            out.insert(path, v.clone());
        }
    }
}

fn set_leaf(root: &mut Json, path: &str, value: Option<Json>) -> bool {
    let parts: Vec<&str> = path.split(PATH).collect();
    let (last, parents) = parts.split_last().expect("a path has a part");
    let mut at = root;
    for p in parents {
        let Json::Object(m) = at else { return false };
        at = m.entry(p.to_string()).or_insert_with(|| Json::Object(Default::default()));
    }
    let Json::Object(m) = at else { return false };
    match value {
        Some(v) => {
            m.insert(last.to_string(), v);
        }
        None => {
            m.remove(*last);
        }
    }
    true
}

fn json_object(text: Option<&str>, absent: Option<&Json>) -> Option<Json> {
    match text {
        None => Some(absent.cloned().unwrap_or_else(|| Json::Object(Default::default()))),
        Some(t) => serde_json::from_str::<Json>(t).ok().filter(Json::is_object),
    }
}

/// The attributes `before` and `after` differ in. Cell: `c` (its content) and `s` plus a style
/// path. JSON entry: each leaf path; an entry that is no JSON object, or has many leaves, is one
/// attribute named ``.
fn names(cx: &mut Ctx<'_>, kind: &Kind, before: Option<&str>, after: Option<&str>) -> Vec<String> {
    match kind {
        Kind::Mark => vec![String::new()],
        Kind::Cell => {
            let (Some((cb, kb)), Some((ca, ka))) =
                (before.map_or(Some((String::new(), None)), cells::split_style), after.map_or(Some((String::new(), None)), cells::split_style))
            else {
                return vec![String::new()];
            };
            let mut out = Vec::new();
            if before.is_none() != after.is_none() || cb != ca {
                out.push("c".to_string());
            }
            if kb != ka {
                out.extend(cx.style_diff(kb.as_deref(), ka.as_deref()).into_iter().map(|p| format!("s{PATH}{p}")));
            }
            out
        }
        Kind::Json(def) => {
            if let (Some(b), Some(a)) = (json_object(before, *def), json_object(after, *def)) {
                let (mut lb, mut la) = (BTreeMap::new(), BTreeMap::new());
                flatten(&b, String::new(), &mut lb);
                flatten(&a, String::new(), &mut la);
                let nested = |a: &BTreeMap<String, Json>, b: &BTreeMap<String, Json>| {
                    a.keys().any(|k| b.keys().any(|o| o.len() > k.len() && o.starts_with(k.as_str()) && o[k.len()..].starts_with(PATH)))
                };
                if lb.len() <= MAX_LEAVES
                    && la.len() <= MAX_LEAVES
                    && !lb.contains_key("")
                    && !la.contains_key("")
                    && !nested(&lb, &la)
                    && !nested(&la, &lb)
                {
                    return lb.keys().chain(la.keys()).collect::<BTreeSet<_>>().into_iter().filter(|k| lb.get(*k) != la.get(*k)).cloned().collect();
                }
            }
            vec![String::new()]
        }
    }
}

fn get(cx: &mut Ctx<'_>, kind: &Kind, text: Option<&str>, name: &str) -> Option<String> {
    match kind {
        Kind::Mark => text.map(str::to_string),
        Kind::Cell => {
            if name == "c" {
                return Some(text.and_then(cells::split_style).map_or_else(|| "_:".to_string(), |(c, _)| c));
            }
            let path = name.strip_prefix(&format!("s{PATH}"))?;
            let key = text.and_then(cells::split_style).and_then(|(_, k)| k);
            cx.style_leaves(key.as_deref()).get(path).map(Json::to_string)
        }
        Kind::Json(def) => {
            if name.is_empty() {
                return text.map(str::to_string);
            }
            let mut leaves = BTreeMap::new();
            flatten(&json_object(text, *def)?, String::new(), &mut leaves);
            leaves.get(name).map(Json::to_string)
        }
    }
}

fn compose(cx: &mut Ctx<'_>, kind: &Kind, cur: Option<&str>, sets: &[(String, Option<String>)], to_absent: bool) -> Option<Option<String>> {
    match kind {
        Kind::Mark => Some(sets.last().and_then(|(_, v)| v.clone())),
        Kind::Cell => {
            let (mut content, key) = match cur {
                None => (None, None),
                Some(t) => {
                    let (c, k) = cells::split_style(t)?;
                    (Some(c), k)
                }
            };
            let mut style: Option<Json> = None;
            for (name, v) in sets {
                if name == "c" {
                    content = v.clone();
                    continue;
                }
                let path = name.strip_prefix(&format!("s{PATH}"))?;
                if style.is_none() {
                    style = serde_json::to_value(cx.style(key.as_deref())).ok();
                }
                let leaf = v.as_deref().map(serde_json::from_str::<Json>).transpose().ok()?;
                if !set_leaf(style.as_mut()?, path, leaf) {
                    return None;
                }
            }
            let key = match style {
                Some(j) => {
                    let s: Style = serde_json::from_value(j).ok()?;
                    let normal = cx.normal.clone();
                    cx.styles.named(&s, &normal)
                }
                None => key,
            };
            Some(match content {
                None if key.is_none() => None,
                Some(c) if key.is_none() && c == "_:" => None,
                c => Some(cells::join_style(c.as_deref().unwrap_or("_:"), key.as_deref())?),
            })
        }
        Kind::Json(def) => {
            if let Some((_, v)) = sets.iter().find(|(n, _)| n.is_empty()) {
                return Some(v.clone());
            }
            let mut obj = json_object(cur, *def)?;
            for (name, v) in sets {
                let leaf = v.as_deref().map(serde_json::from_str::<Json>).transpose().ok()?;
                if !set_leaf(&mut obj, name, leaf) {
                    return None;
                }
            }
            if to_absent && (def.is_some_and(|d| *d == obj) || def.is_none() && obj.as_object().is_some_and(|m| m.is_empty())) {
                return Some(None);
            }
            Some(Some(obj.to_string()))
        }
    }
}

fn entry_key(tag: &str, root: &str, key: &str) -> String {
    format!("{tag}{SEP}{root}{SEP}{key}")
}

fn enc(raw: &Option<String>) -> String {
    match raw {
        Some(t) => format!("+{t}"),
        None => "-".to_string(),
    }
}

fn dec(s: &str) -> Option<String> {
    s.strip_prefix('+').map(str::to_string)
}

fn encode(before: &Option<String>, after: &Option<String>) -> String {
    let b = enc(before);
    format!("{}:{b}{}", b.len(), enc(after))
}

type Held = (Option<String>, Option<String>);

fn undone(ledger: &LoroMap, tag: &str, root: &str, key: &str) -> Option<Held> {
    let v = raw_string(ledger, &entry_key(tag, root, key))?;
    let (n, rest) = v.split_once(':')?;
    let n: usize = n.parse().ok()?;
    if !rest.is_char_boundary(n) {
        return None;
    }
    let (b, a) = rest.split_at(n);
    Some((dec(b), dec(a)))
}

pub(crate) fn parse_entry(key: &str) -> Option<(&str, &str, &str)> {
    let mut it = key.splitn(3, SEP);
    Some((it.next()?, it.next()?, it.next()?))
}

/// What `raw` stands for once the writes it holds that were undone are taken out: an undone own
/// write goes back to what it replaced; an undone write it was built on goes back, in the
/// attributes the text still has from it, to what that write replaced.
fn resolve(cx: &mut Ctx<'_>, ledger: &LoroMap, mut raw: Option<String>, root: &str, key: &str, alive: Option<&str>, depth: usize) -> Option<String> {
    let kind = kind_of(root);
    for _ in 0..WALK {
        let Some(tag) = raw.as_deref().and_then(tag_of).map(str::to_string) else { break };
        let dead = |t: &str| if Some(t) == alive { None } else { undone(ledger, t, root, key) };
        if let Some((before, _)) = dead(own(&tag)) {
            raw = before;
            continue;
        }
        let Some((p, (pb, pa))) = parents(&tag).find_map(|p| dead(p).map(|h| (p, h))) else { break };
        if depth == 0 {
            break;
        }
        let goal = resolve(cx, ledger, pb.clone(), root, key, alive, depth - 1);
        let cur = text_of(raw.as_deref());
        let held: Vec<String> = names(cx, &kind, text_of(pb.as_deref()), text_of(pa.as_deref()))
            .into_iter()
            .filter(|n| get(cx, &kind, cur, n) == get(cx, &kind, text_of(pa.as_deref()), n))
            .collect();
        let goal_text = text_of(goal.as_deref());
        let sets: Vec<(String, Option<String>)> = held.into_iter().map(|n| (n.clone(), get(cx, &kind, goal_text, &n))).collect();
        let composed = if sets.is_empty() { Some(cur.map(str::to_string)) } else { compose(cx, &kind, cur, &sets, goal_text.is_none()) };
        let Some(text) = composed else { break };
        let rest: Vec<&str> = std::iter::once(own(&tag)).chain(parents(&tag).filter(|q| *q != p)).collect();
        let next = rest.join(&PARENT.to_string());
        raw = Some(tagged(&next, text.as_deref().unwrap_or("")));
    }
    raw
}

pub(crate) fn heal(cx: &mut Ctx<'_>, root: &str, key: &str) -> Option<Option<String>> {
    let ledger = cx.doc.get_map(LEDGER);
    let cur = raw_string(&cx.doc.get_map(root), key)?;
    tag_of(&cur)?;
    let healed = resolve(cx, &ledger, Some(cur.clone()), root, key, None, DEPTH_PARENTS);
    (healed.as_deref() != Some(cur.as_str())).then_some(healed)
}

pub(crate) struct Write {
    pub root: String,
    pub key: String,
    pub raw: Option<String>,
}

pub(crate) struct Plan {
    pub writes: Vec<Write>,
    pub puts: Vec<(String, String)>,
    pub dels: Vec<String>,
    pub inverse: Step,
    pub effective: bool,
}

pub(crate) fn plan(cx: &mut Ctx<'_>, step: &Step, id: &str, probe: bool) -> Plan {
    let ledger = cx.doc.get_map(LEDGER);
    let mut inverse = Step::new(id.to_string(), &step.label);
    inverse.roots.clone_from(&step.roots);
    inverse.inverse_of = Some(step.id.clone());
    let mut out = Plan { writes: Vec::new(), puts: Vec::new(), dels: Vec::new(), inverse, effective: false };
    let revived = step.inverse_of.as_deref();
    for t in &step.touches {
        let root = &step.roots[t.root as usize];
        let skipped = |t: &Touch| Touch { root: t.root, key: t.key.clone(), before: None, after: None, skipped: true };
        if let Some(p) = revived {
            out.dels.push(entry_key(p, root, &t.key));
        }
        if t.skipped {
            out.inverse.touches.push(skipped(t));
            continue;
        }
        out.puts.push((entry_key(&step.id, root, &t.key), encode(&t.before, &t.after)));
        let kind = kind_of(root);
        let cur_raw = read_slot(cx.doc, root, &t.key, &kind);
        let cur = text_of(cur_raw.as_deref());
        let (before, after) = (text_of(t.before.as_deref()), text_of(t.after.as_deref()));
        let target = resolve(cx, &ledger, t.before.clone(), root, &t.key, revived, DEPTH_PARENTS);
        let target_text = text_of(target.as_deref());
        let held: Vec<String> = names(cx, &kind, before, after).into_iter().filter(|n| get(cx, &kind, cur, n) == get(cx, &kind, after, n)).collect();
        let sets: Vec<(String, Option<String>)> = held.into_iter().map(|n| (n.clone(), get(cx, &kind, target_text, &n))).collect();
        let composed = if sets.is_empty() { None } else { compose(cx, &kind, cur, &sets, target.is_none()) };
        let Some(text) = composed.filter(|c| c.as_deref() != cur) else {
            out.inverse.touches.push(skipped(t));
            continue;
        };
        out.effective = true;
        if probe {
            return out;
        }
        let raw = if text.as_deref() == target_text {
            target
        } else {
            match kind {
                Kind::Mark => text,
                _ => Some(tagged(&built_on(id, &[cur_raw.as_deref(), target.as_deref()], &step.id), text.as_deref().unwrap_or(""))),
            }
        };
        out.inverse.touches.push(Touch { root: t.root, key: t.key.clone(), before: cur_raw, after: raw.clone(), skipped: false });
        out.writes.push(Write { root: root.clone(), key: t.key.clone(), raw });
    }
    out
}

pub(crate) fn put_ledger(doc: &LoroDoc, plan: &Plan) -> Result<(), loro::LoroError> {
    let ledger = doc.get_map(LEDGER);
    for k in &plan.dels {
        if ledger.get(k).is_some() {
            ledger.delete(k)?;
        }
    }
    for (k, v) in &plan.puts {
        if raw_string(&ledger, k).as_deref() != Some(v) {
            ledger.insert(k, v.as_str())?;
        }
    }
    Ok(())
}

pub(crate) fn write_entries(doc: &LoroDoc, writes: &[Write]) -> Result<(), loro::LoroError> {
    for w in writes {
        let map = doc.get_map(w.root.as_str());
        match (&w.raw, kind_of(&w.root)) {
            (Some(_), Kind::Mark) => map.insert(&w.key, true)?,
            (Some(t), _) => map.insert(&w.key, t.as_str())?,
            (None, _) => map.delete(&w.key)?,
        }
    }
    Ok(())
}
