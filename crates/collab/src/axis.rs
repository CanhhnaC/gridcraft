//! The order of a sheet's rows, or of its columns: option B of the plan (5.2).
//!
//! Every line has an id that is the same on every replica. The original lines are implicit: line
//! `i` of the workbook a room started from is `Orig(i)`, and nothing stores it. A line inserted later
//! has a record, `<after>;<ts>`, that names the line it went in after (`^` for the top) and a
//! timestamp one past every timestamp its replica knew. Records are written once and never removed,
//! so the lines form a tree that only grows, and its depth-first order is the order of the lines:
//! a line comes right after the line it went in after, children by timestamp, newest first, so a
//! line inserted at a place goes before the lines inserted there earlier, and the lines of one
//! insert, each after the one before, stay together. Two replicas that insert at one place at once
//! both keep their lines, in timestamp then id order.
//!
//! Whether a line shows is kept apart from its record, in maps an undo can reverse: an inserted line
//! shows once its replica marks it shown, and any line is hidden once a replica marks it deleted.
//! A deleted line keeps its place, so a line inserted after it, or a reference to it, still has one.
//! The sheet shows the first [`Axis::window`] visible lines; the original lines go on past the end
//! of the sheet, so a deleted line leaves a fresh one at the bottom as a spreadsheet does.
//!
//! What two edits made at once give, once both replicas have both (R7; each rule has a test in the
//! engine's `collab_structure` tests; objects, comments and names: see [`crate::blocks`]):
//!
//! | At once | Result |
//! | --- | --- |
//! | lines inserted at one place | all kept, together per insert, in one order on every replica |
//! | the same line deleted twice | deleted once; overlapping deletes delete the union |
//! | lines inserted among lines another deletes | the inserted lines stay, where the deleted ones were |
//! | a cell edited on a line another deletes | the edit goes with the line (kept in the document, hidden) |
//! | a cell edited or a formula typed below an insert | it moves down with its line; references follow their lines |
//! | a reference to a line another deletes | `#REF!`, or a range end that moves in |
//! | rows and columns | independent: both apply |
//! | a row height or column width set on a moved line | it stays with its line |
//! | a merge, rule, table or object written while lines move | kept where it was written: these fields are positional; every replica that sees both is told |
//! | a comment, link or cell picture on a moved line | it follows its line, or goes with a deleted one |
//! | a line edit on a sheet another deletes | the sheet goes, with the edit |
//!
//! A formula range whose end line was deleted keeps naming that line in the document. The engine
//! has already moved the end in, so a line inserted next to it later can read otherwise than the
//! engine's edit gives: replicas keep such forms as fragile and check them on every line change
//! (see the replica).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use gridcraft_formula::adjust::{Axis as EditAxis, Edit};

/// A line's id.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum Line {
    Orig(u32),
    New(Arc<str>),
}

impl Line {
    pub(crate) fn key(&self) -> String {
        match self {
            Line::Orig(i) => i.to_string(),
            Line::New(id) => id.to_string(),
        }
    }

    /// `None` for text no replica writes as a line id.
    pub(crate) fn parse(key: &str) -> Option<Line> {
        if !key.is_empty() && key.bytes().all(|b| b.is_ascii_digit()) {
            return key.parse().ok().map(Line::Orig);
        }
        let (peer, n) = key.split_once('.')?;
        let ok = !peer.is_empty() && peer.bytes().all(|b| b.is_ascii_hexdigit()) && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit());
        ok.then(|| Line::New(key.into()))
    }
}

const HEAD: &str = "^";

/// Where an inserted line went: after `after` (`None` for the top), with timestamp `ts`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Record {
    pub after: Option<Line>,
    pub ts: u64,
}

impl Record {
    pub(crate) fn text(&self) -> String {
        let after = self.after.as_ref().map_or_else(|| HEAD.to_string(), Line::key);
        format!("{after};{}", self.ts)
    }

    pub(crate) fn parse(text: &str) -> Option<Record> {
        let (after, ts) = text.rsplit_once(';')?;
        let after = if after == HEAD { None } else { Some(Line::parse(after)?) };
        Some(Record { after, ts: ts.parse().ok()? })
    }
}

#[derive(Clone, Debug)]
enum Run {
    /// Original lines `start..end`, all deleted or all not.
    Orig {
        start: u32,
        end: u32,
        visible: bool,
    },
    New {
        id: Arc<str>,
        visible: bool,
    },
}

impl Run {
    fn visible_len(&self) -> u64 {
        match self {
            Run::Orig { start, end, visible: true } => u64::from(end - start),
            Run::New { visible: true, .. } => 1,
            _ => 0,
        }
    }
}

/// One axis of one sheet: the records, the shown and deleted marks, and the order they give.
#[derive(Clone, Debug)]
pub(crate) struct Axis {
    window: u32,
    records: HashMap<Arc<str>, Record>,
    shown: HashSet<Arc<str>>,
    deleted: HashSet<Line>,
    runs: Vec<Run>,
    /// Visible lines before each run.
    before: Vec<u64>,
    /// The runs of original lines, by their first line.
    origs: Vec<(u32, usize)>,
    news: HashMap<Arc<str>, usize>,
    /// The original line each inserted line descends from (0 for one inserted at the top).
    roots: HashMap<Arc<str>, u32>,
    max_ts: u64,
}

impl Axis {
    pub(crate) fn new(window: u32) -> Axis {
        let mut a = Axis {
            window,
            records: HashMap::new(),
            shown: HashSet::new(),
            deleted: HashSet::new(),
            runs: Vec::new(),
            before: Vec::new(),
            origs: Vec::new(),
            news: HashMap::new(),
            roots: HashMap::new(),
            max_ts: 0,
        };
        a.rebuild();
        a
    }

    pub(crate) fn add_record(&mut self, id: Arc<str>, record: Record) {
        self.max_ts = self.max_ts.max(record.ts);
        self.records.insert(id, record);
    }

    pub(crate) fn set_shown(&mut self, id: Arc<str>, shown: bool) {
        if shown {
            self.shown.insert(id);
        } else {
            self.shown.remove(&id);
        }
    }

    pub(crate) fn set_deleted(&mut self, line: Line, deleted: bool) {
        if deleted {
            self.deleted.insert(line);
        } else {
            self.deleted.remove(&line);
        }
    }

    /// Works out the order again after records or marks changed.
    pub(crate) fn rebuild(&mut self) {
        let mut children: HashMap<Option<Line>, Vec<(u64, Arc<str>)>> = HashMap::new();
        for (id, r) in &self.records {
            let anchor = match &r.after {
                Some(Line::New(a)) if self.records.contains_key(a) && a != id => r.after.clone(),
                Some(Line::Orig(_)) => r.after.clone(),
                _ => None,
            };
            children.entry(anchor).or_default().push((r.ts, id.clone()));
        }
        for kids in children.values_mut() {
            kids.sort_unstable_by(|a, b| b.cmp(a));
        }
        let mut b = Builder { axis: self, children: &children, runs: Vec::new(), reached: HashMap::new() };
        b.subtrees(None, 0);
        let mut anchors: Vec<u32> = children.keys().filter_map(|k| if let Some(Line::Orig(i)) = k { Some(*i) } else { None }).collect();
        anchors.sort_unstable();
        let mut next = 0u32;
        for i in anchors {
            b.originals(next, i.saturating_add(1));
            b.subtrees(Some(Line::Orig(i)), i);
            next = i.saturating_add(1);
        }
        b.originals(next, u32::MAX);
        let mut stray: Vec<Arc<str>> = self.records.keys().filter(|id| !b.reached.contains_key(*id)).cloned().collect();
        stray.sort_unstable();
        for id in stray {
            b.subtree(id, 0);
        }
        let (runs, roots) = (b.runs, b.reached);
        self.runs = runs;
        self.roots = roots;
        self.before = Vec::with_capacity(self.runs.len());
        self.origs.clear();
        self.news.clear();
        let mut seen = 0u64;
        for (i, run) in self.runs.iter().enumerate() {
            self.before.push(seen);
            seen += run.visible_len();
            match run {
                Run::Orig { start, .. } => self.origs.push((*start, i)),
                Run::New { id, .. } => {
                    self.news.insert(id.clone(), i);
                }
            }
        }
    }

    /// The original line `line` descends from: where its cells are kept ([`crate::schema`]).
    pub(crate) fn root(&self, line: &Line) -> u32 {
        match line {
            Line::Orig(i) => *i,
            Line::New(id) => self.roots.get(id).copied().unwrap_or(0),
        }
    }

    fn run_at(&self, index: u64) -> Option<usize> {
        let i = self.before.partition_point(|b| *b <= index).checked_sub(1)?;
        (index < self.before[i] + self.runs[i].visible_len()).then_some(i)
    }

    /// The visible line at `index`, on the sheet or past its end.
    pub(crate) fn line_at(&self, index: u32) -> Option<Line> {
        let i = self.run_at(u64::from(index))?;
        match &self.runs[i] {
            Run::Orig { start, .. } => Some(Line::Orig(start + (u64::from(index) - self.before[i]) as u32)),
            Run::New { id, .. } => Some(Line::New(id.clone())),
        }
    }

    fn run_of(&self, line: &Line) -> Option<(usize, u64)> {
        match line {
            Line::Orig(n) => {
                let k = self.origs.partition_point(|(start, _)| *start <= *n).checked_sub(1)?;
                let run = self.origs[k].1;
                Some((run, u64::from(n - self.origs[k].0)))
            }
            Line::New(id) => self.news.get(id).map(|r| (*r, 0)),
        }
    }

    /// How many visible lines come before `line`, and whether it shows itself; `None` for a line
    /// this replica has no record of.
    pub(crate) fn slot(&self, line: &Line) -> Option<(u64, bool)> {
        let (run, offset) = self.run_of(line)?;
        let visible = self.runs[run].visible_len() > 0;
        Some((self.before[run] + if visible { offset } else { 0 }, visible))
    }

    /// The index of `line` when it shows on the sheet.
    pub(crate) fn index_of(&self, line: &Line) -> Option<u32> {
        match self.slot(line)? {
            (at, true) if at < u64::from(self.window) => Some(at as u32),
            _ => None,
        }
    }

    /// The records for `count` lines inserted at `index`, each after the one before; `mint` names
    /// each new line.
    pub(crate) fn plan_insert(&self, index: u32, count: u32, mut mint: impl FnMut() -> Arc<str>) -> Vec<(Arc<str>, Record)> {
        let mut after = index.checked_sub(1).and_then(|i| self.line_at(i));
        let ts = self.max_ts + 1;
        (0..count)
            .map(|_| {
                let id = mint();
                let record = Record { after: after.take(), ts };
                after = Some(Line::New(id.clone()));
                (id, record)
            })
            .collect()
    }

    /// The `count` visible lines from `index`.
    pub(crate) fn lines(&self, index: u32, count: u32) -> Vec<Line> {
        (index..index.saturating_add(count)).filter_map(|i| self.line_at(i)).collect()
    }

    fn visible_new(&self) -> HashSet<Arc<str>> {
        self.shown.iter().filter(|id| self.records.contains_key(*id) && !self.deleted.contains(&Line::New((*id).clone()))).cloned().collect()
    }

    /// The edits that turn this order into `new`'s on the sheet: the lines that stopped showing
    /// deleted from the last up, then the lines that started showing inserted from the first down.
    /// Lines that show in both keep their order (records never go away), so this is all it takes.
    pub(crate) fn edits_to(&self, new: &Axis, axis: EditAxis) -> Vec<Edit> {
        let (old_new, new_new) = (self.visible_new(), new.visible_new());
        let mut gone: Vec<u32> = Vec::new();
        let mut came: Vec<u32> = Vec::new();
        for line in self.deleted.symmetric_difference(&new.deleted).filter(|l| matches!(l, Line::Orig(_))) {
            if let Some(i) = self.index_of(line) {
                gone.push(i);
            }
            if let Some(i) = new.index_of(line) {
                came.push(i);
            }
        }
        for id in old_new.difference(&new_new) {
            gone.extend(self.index_of(&Line::New(id.clone())));
        }
        for id in new_new.difference(&old_new) {
            came.extend(new.index_of(&Line::New(id.clone())));
        }
        gone.sort_unstable_by(|a, b| b.cmp(a));
        came.sort_unstable();
        let mut edits = Vec::new();
        for (at, count) in runs(&gone, true) {
            edits.push(Edit::Delete { axis, at, count });
        }
        for (at, count) in runs(&came, false) {
            edits.push(Edit::Insert { axis, at, count });
        }
        edits
    }

    /// The lines on the sheet that weren't in `before` and that `before` already knew of: lines no
    /// longer deleted, inserted lines shown again, and lines a delete brought up from past the end.
    /// Only these can have cells the document kept while they were away; a line new to `before`
    /// has only the cells that came with it.
    pub(crate) fn returned(&self, before: &Axis) -> Vec<Line> {
        let mut out: Vec<Line> = before.deleted.difference(&self.deleted).filter(|l| self.index_of(l).is_some()).cloned().collect();
        for id in self.visible_new() {
            let line = Line::New(id.clone());
            if before.records.contains_key(&id) && before.index_of(&line).is_none() && self.index_of(&line).is_some() {
                out.push(line);
            }
        }
        for i in (0..self.window).rev() {
            match self.line_at(i) {
                Some(line) if before.index_of(&line).is_none() => {
                    if !out.contains(&line) {
                        out.push(line);
                    }
                }
                _ => break,
            }
        }
        out
    }
}

/// Consecutive indexes as `(first, count)`: `down` takes them from the last up.
fn runs(sorted: &[u32], down: bool) -> Vec<(u32, u32)> {
    let mut out: Vec<(u32, u32)> = Vec::new();
    for &i in sorted {
        match out.last_mut() {
            Some((at, count)) if down && i + 1 == *at => {
                *at = i;
                *count += 1;
            }
            Some((at, count)) if !down && *at + *count == i => *count += 1,
            _ => out.push((i, 1)),
        }
    }
    out
}

struct Builder<'a> {
    axis: &'a Axis,
    children: &'a HashMap<Option<Line>, Vec<(u64, Arc<str>)>>,
    runs: Vec<Run>,
    /// The inserted lines placed so far, each with the original line it descends from.
    reached: HashMap<Arc<str>, u32>,
}

impl Builder<'_> {
    fn originals(&mut self, start: u32, end: u32) {
        let mut deleted: Vec<u32> = self
            .axis
            .deleted
            .iter()
            .filter_map(|l| if let Line::Orig(i) = l { Some(*i) } else { None })
            .filter(|i| (start..end).contains(i))
            .collect();
        deleted.sort_unstable();
        let mut at = start;
        for d in deleted {
            if d > at {
                self.runs.push(Run::Orig { start: at, end: d, visible: true });
            }
            self.runs.push(Run::Orig { start: d, end: d + 1, visible: false });
            at = d + 1;
        }
        if end > at {
            self.runs.push(Run::Orig { start: at, end, visible: true });
        }
    }

    fn subtrees(&mut self, anchor: Option<Line>, root: u32) {
        let kids: Vec<Arc<str>> = self.children.get(&anchor).map(|k| k.iter().map(|(_, id)| id.clone()).collect()).unwrap_or_default();
        for id in kids {
            self.subtree(id, root);
        }
    }

    /// `id` and every line inserted after it, depth first; a line already placed is skipped, so a
    /// hostile cycle of records ends.
    fn subtree(&mut self, id: Arc<str>, root: u32) {
        let mut stack: Vec<Arc<str>> = vec![id];
        while let Some(id) = stack.pop() {
            if self.reached.insert(id.clone(), root).is_some() {
                continue;
            }
            let visible = self.axis.shown.contains(&id) && !self.axis.deleted.contains(&Line::New(id.clone()));
            self.runs.push(Run::New { id: id.clone(), visible });
            if let Some(kids) = self.children.get(&Some(Line::New(id))) {
                stack.extend(kids.iter().rev().map(|(_, k)| k.clone()));
            }
        }
    }
}

/// The document side of one axis: the records, the lines marked shown and the lines marked
/// deleted, each a root map ([`crate::schema`]).
pub(crate) struct Maps {
    pub records: loro::LoroMap,
    pub shown: loro::LoroMap,
    pub deleted: loro::LoroMap,
}

impl Maps {
    pub(crate) fn of(doc: &loro::LoroDoc, sheet: &str, rows: bool) -> Maps {
        let [records, shown, deleted] = crate::schema::axis_roots(sheet, rows);
        Maps { records: doc.get_map(&*records), shown: doc.get_map(&*shown), deleted: doc.get_map(&*deleted) }
    }

    /// The axis as the document has it; a damaged entry is left out.
    pub(crate) fn read(&self, window: u32) -> Axis {
        let mut a = Axis::new(window);
        self.records.for_each(|key, value| {
            if let (Some(Line::New(id)), loro::ValueOrContainer::Value(loro::LoroValue::String(text))) = (Line::parse(key), value)
                && let Some(r) = Record::parse(&text)
            {
                a.add_record(id, r);
            }
        });
        self.shown.for_each(|key, _| {
            if let Some(Line::New(id)) = Line::parse(key) {
                a.set_shown(id, true);
            }
        });
        self.deleted.for_each(|key, _| {
            if let Some(line) = Line::parse(key) {
                a.set_deleted(line, true);
            }
        });
        a.rebuild();
        a
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loro::{ExportMode, LoroDoc};

    const WINDOW: u32 = 40;

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }

        fn below(&mut self, n: u32) -> u32 {
            (self.next() % u64::from(n.max(1))) as u32
        }
    }

    struct Peer {
        doc: LoroDoc,
        next: u32,
        seen: Vec<Line>,
        inserted: Vec<Arc<str>>,
        deleted: Vec<Line>,
    }

    impl Peer {
        fn maps(&self) -> Maps {
            Maps::of(&self.doc, "s", true)
        }

        fn axis(&self) -> Axis {
            self.maps().read(WINDOW)
        }
    }

    fn order(a: &Axis) -> Vec<Line> {
        (0..WINDOW).filter_map(|i| a.line_at(i)).collect()
    }

    /// The lines both orders show, in each one's order, must be the same list.
    fn assert_stable(before: &[Line], after: &[Line], what: &str) {
        let (b, a): (HashSet<&Line>, HashSet<&Line>) = (before.iter().collect(), after.iter().collect());
        let kept_before: Vec<&Line> = before.iter().filter(|l| a.contains(l)).collect();
        let kept_after: Vec<&Line> = after.iter().filter(|l| b.contains(l)).collect();
        assert_eq!(kept_before, kept_after, "{what}: lines changed order");
    }

    /// `edits_to` replayed on the old order (new lines taken from the new order) gives the new one.
    /// As on a sheet, a delete leaves fresh lines at the bottom; which lines they are is the
    /// document's business, since nothing is in them yet.
    fn assert_edits(old: &Axis, new: &Axis, what: &str) {
        let mut lines: Vec<Option<Line>> = order(old).into_iter().map(Some).collect();
        let target = order(new);
        for e in old.edits_to(new, EditAxis::Rows) {
            match e {
                Edit::Delete { at, count, .. } => {
                    lines.drain(at as usize..(at + count) as usize);
                    lines.extend((0..count).map(|_| None));
                }
                Edit::Insert { at, count, .. } => {
                    for k in 0..count {
                        lines.insert((at + k) as usize, target.get((at + k) as usize).cloned());
                    }
                    lines.truncate(WINDOW as usize);
                }
                _ => unreachable!(),
            }
        }
        let shown: HashSet<Line> = order(old).into_iter().collect();
        let got: Vec<Line> = lines
            .into_iter()
            .zip(&target)
            .map(|(l, t)| {
                l.unwrap_or_else(|| {
                    assert!(!shown.contains(t), "{what}: {t:?} was on the sheet but its place came up fresh");
                    t.clone()
                })
            })
            .collect();
        assert_eq!(got, target, "{what}: edits_to replayed");
    }

    fn sync(from: &Peer, to: &mut Peer) {
        let bytes = from.doc.export(ExportMode::all_updates()).expect("export");
        to.doc.import(&bytes).expect("import");
    }

    fn step(rng: &mut Rng, peers: &mut [Peer], round: u32) {
        let p = rng.below(peers.len() as u32) as usize;
        let before = peers[p].axis();
        let old = order(&before);
        match rng.below(10) {
            0..=3 => {
                let at = rng.below(WINDOW / 2);
                let count = 1 + rng.below(3);
                let peer = &mut peers[p];
                let tag = format!("{:x}", p + 10);
                let plan = before.plan_insert(at, count, || {
                    peer.next += 1;
                    format!("{tag}.{}", peer.next).into()
                });
                let maps = peer.maps();
                for (id, r) in &plan {
                    maps.records.insert(id, r.text()).expect("record");
                    maps.shown.insert(id, true).expect("shown");
                    peer.inserted.push(id.clone());
                }
                peer.doc.commit();
                let mut want = old.clone();
                for (k, (id, _)) in plan.iter().enumerate() {
                    want.insert(at as usize + k, Line::New(id.clone()));
                }
                want.truncate(WINDOW as usize);
                assert_eq!(order(&peer.axis()), want, "round {round}: insert {count} at {at} on peer {p}");
            }
            4..=6 => {
                let at = rng.below(WINDOW / 2);
                let count = 1 + rng.below(3);
                let lines = before.lines(at, count);
                let peer = &mut peers[p];
                let maps = peer.maps();
                for l in &lines {
                    maps.deleted.insert(&l.key(), true).expect("deleted");
                    peer.deleted.push(l.clone());
                }
                peer.doc.commit();
                let want: Vec<Line> = old.iter().filter(|l| !lines.contains(l)).cloned().collect();
                assert_eq!(
                    order(&peer.axis())[..want.len().min(WINDOW as usize - count as usize)],
                    want[..want.len().min(WINDOW as usize - count as usize)],
                    "round {round}: delete {count} at {at}"
                );
            }
            7 => {
                let peer = &mut peers[p];
                if let Some(id) = peer.inserted.pop() {
                    peer.maps().shown.delete(&id).expect("unshow");
                    peer.doc.commit();
                }
            }
            8 => {
                let peer = &mut peers[p];
                if let Some(line) = peer.deleted.pop() {
                    peer.maps().deleted.delete(&line.key()).expect("undelete");
                    peer.doc.commit();
                }
            }
            _ => {
                let q = rng.below(peers.len() as u32) as usize;
                if q != p {
                    let from = peers[q].axis();
                    let (a, b) = if p < q { peers.split_at_mut(q) } else { peers.split_at_mut(p) };
                    let (src, dst) = if p < q { (&b[0], &mut a[p]) } else { (&a[q], &mut b[0]) };
                    sync(src, dst);
                    let _ = from;
                }
            }
        }
        let after = peers[p].axis();
        assert_stable(&old, &order(&after), &format!("round {round} on peer {p}"));
        assert_edits(&before, &after, &format!("round {round} on peer {p}"));
        for peer in peers.iter_mut() {
            let now = order(&peer.axis());
            assert_stable(&peer.seen, &now, &format!("round {round}, seen by another peer"));
            peer.seen = now;
        }
    }

    /// R11: the order is the same on every replica once they have the same records and marks;
    /// an insert or delete does at its replica exactly what was asked; no two lines ever swap; and
    /// the edits an apply derives turn one order into the next. Runs inserts at one place at once,
    /// inserts after lines another replica deleted or inserted, inserts of several lines, and
    /// undone inserts and deletes.
    #[test]
    fn the_order_converges_and_keeps_every_intent() {
        let seeds = std::env::var("GRIDCRAFT_AXIS_SEEDS").ok().and_then(|v| v.parse().ok()).unwrap_or(40u64);
        let only: Option<u64> = std::env::var("GRIDCRAFT_AXIS_SEED").ok().and_then(|v| v.parse().ok());
        for seed in (0..seeds).filter(|s| only.is_none_or(|o| o == *s)) {
            let mut rng = Rng(seed);
            let mut peers: Vec<Peer> = (0..3)
                .map(|i| {
                    let doc = LoroDoc::new();
                    doc.set_peer_id(i + 1).expect("peer");
                    Peer { doc, next: 0, seen: Vec::new(), inserted: Vec::new(), deleted: Vec::new() }
                })
                .collect();
            for round in 0..80 {
                step(&mut rng, &mut peers, round);
            }
            for i in 0..peers.len() {
                for j in 0..peers.len() {
                    if i != j {
                        let (a, b) = if i < j { peers.split_at_mut(j) } else { peers.split_at_mut(i) };
                        let (src, dst) = if i < j { (&a[i], &mut b[0]) } else { (&b[0], &mut a[j]) };
                        sync(src, dst);
                    }
                }
            }
            let first = order(&peers[0].axis());
            for p in &peers[1..] {
                assert_eq!(order(&p.axis()), first, "seed {seed}: replicas disagree");
            }
        }
    }

    #[test]
    fn line_ids_and_records_read_back() {
        for key in ["0", "1048575", "4294967295", "ab12.3"] {
            assert_eq!(Line::parse(key).map(|l| l.key()).as_deref(), Some(key));
        }
        for key in ["", "-1", "x.1", "a1.", ".2", "1.2.3", "4294967296"] {
            assert!(Line::parse(key).is_none(), "{key}");
        }
        let r = Record { after: Some(Line::New("ff.2".into())), ts: 9 };
        assert_eq!(Record::parse(&r.text()), Some(r));
        assert_eq!(Record::parse("^;3"), Some(Record { after: None, ts: 3 }));
        assert!(Record::parse("^;x").is_none());
    }
}
