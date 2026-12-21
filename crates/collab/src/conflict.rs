//! What a replica tells its person when two changes made at once didn't both land as their authors
//! meant (plan 5.3): the document kept someone else's version of a block this replica wrote, a
//! sheet's objects were written without a row or column inserted or deleted at the same time, or
//! cells were sorted or moved while this replica typed on the sheet.
//!
//! "At the same time" is read from the document's history: a change saw another when the other is
//! in the version it was made on. Each replica tells only of what it lost or may find moved.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};

use loro::{ContainerID, ID, LoroDoc, VersionVector};

use crate::schema::{self, Root};

/// Something a replica tells its person after an apply.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Notice {
    /// A chart, picture, shape, table, rule, comment or other object this person changed was
    /// changed by someone else at the same time, and the other version was kept.
    ObjectReplaced,
    /// A sheet or workbook setting this person changed was changed by someone else at the same
    /// time, and the other value was kept.
    SettingReplaced,
    /// A defined name this person changed was changed by someone else at the same time, and the
    /// other definition was kept.
    NameReplaced,
    /// Rows or columns were inserted or deleted on a sheet while someone changed its objects or
    /// settings: ranges in those may point at the old places.
    RangesMayBeOff,
    /// Someone sorted or moved cells on a sheet this person was typing on at the same time.
    CellsMoved,
}

/// How many recent line edits and object writes a sheet keeps, to compare with what arrives.
const RECENT: usize = 16;

/// What a flush wrote that [`Tracker`] follows, until the flush commits.
#[derive(Default)]
pub(crate) struct Pending {
    /// Blocks and fields written: (root, key).
    pub writes: Vec<(String, String)>,
    /// Sheets whose lines this flush inserted or deleted.
    pub lines: HashSet<String>,
    /// Sheets whose objects or settings this flush wrote.
    pub placed: HashSet<String>,
    /// Sheets whose cells this flush wrote.
    pub typed: HashSet<String>,
}

#[derive(Default)]
pub(crate) struct Tracker {
    /// The document's version when this replica last flushed or applied.
    known: VersionVector,
    /// This replica's last write of each block and field, until another replica's replaces it.
    mine: HashMap<(String, String), ID>,
    /// Recent line edits by sheet, this replica's and others'.
    lines: HashMap<String, VecDeque<ID>>,
    /// Recent writes of objects and settings by sheet, this replica's and others'.
    placed: HashMap<String, VecDeque<ID>>,
    /// This replica's last cell write by sheet.
    typed: HashMap<String, ID>,
}

fn remember(recent: &mut HashMap<String, VecDeque<ID>>, sheet: &str, id: ID) {
    let q = recent.entry(sheet.to_string()).or_default();
    q.push_back(id);
    while q.len() > RECENT {
        q.pop_front();
    }
}

/// A change another replica made, by its last op, with the roots it touched. Loro merges a
/// replica's commits into one change while it imports nothing between them, so the change saw only
/// what its first op saw, and a replica that saw its last op saw all of it.
struct Arrived {
    last: ID,
    message: Option<std::sync::Arc<str>>,
    roots: Vec<String>,
}

/// Whether the change holding `a` was made on a version that holds `b`.
fn saw(doc: &LoroDoc, a: ID, b: ID) -> bool {
    if a.peer == b.peer {
        return b.counter <= a.counter;
    }
    let Some(change) = doc.get_change(a) else { return true };
    doc.frontiers_to_vv(&change.deps).is_none_or(|vv| vv.includes_id(b))
}

fn at_once(doc: &LoroDoc, a: ID, b: ID) -> bool {
    !saw(doc, a, b) && !saw(doc, b, a)
}

/// The kind of block a root keeps, for what to tell when another version of one is kept.
fn replaced(root: &str) -> Option<Notice> {
    match schema::parse_root(root)? {
        Root::Objects(_) | Root::Attached(_) => Some(Notice::ObjectReplaced),
        Root::Sheet(_) | Root::Workbook => Some(Notice::SettingReplaced),
        Root::Names => Some(Notice::NameReplaced),
        _ => None,
    }
}

impl Tracker {
    /// Starts following the document as it is now.
    pub fn reset(&mut self, doc: &LoroDoc) {
        *self = Tracker { known: doc.oplog_vv(), ..Tracker::default() };
    }

    /// Takes in what a flush just committed.
    pub fn committed(&mut self, doc: &LoroDoc, pending: Pending) {
        let peer = doc.peer_id();
        let vv = doc.oplog_vv();
        if let Some(end) = vv.get(&peer).copied().filter(|end| *end > self.known.get(&peer).copied().unwrap_or(0)) {
            let id = ID::new(peer, end - 1);
            for written in pending.writes {
                self.mine.insert(written, id);
            }
            for sheet in pending.lines {
                remember(&mut self.lines, &sheet, id);
            }
            for sheet in pending.placed {
                remember(&mut self.placed, &sheet, id);
            }
            for sheet in pending.typed {
                self.typed.insert(sheet, id);
            }
        }
        if let Some(end) = vv.get(&peer) {
            self.known.insert(peer, *end);
        }
    }

    /// The changes other replicas made since this replica last flushed or applied.
    fn arrived(&mut self, doc: &LoroDoc) -> Vec<Arrived> {
        let now = doc.oplog_vv();
        let me = doc.peer_id();
        let mut out = Vec::new();
        for (&peer, &end) in now.iter() {
            if peer == me {
                continue;
            }
            let mut at = self.known.get(&peer).copied().unwrap_or(0);
            while at < end {
                let Some(meta) = doc.get_change(ID::new(peer, at)) else { break };
                let len = i32::try_from(meta.len).unwrap_or(i32::MAX);
                let end = meta.id.counter.saturating_add(len.max(1));
                let from = ID::new(peer, at.max(meta.id.counter));
                let roots = doc
                    .get_changed_containers_in(from, usize::try_from(end - from.counter).unwrap_or(0))
                    .into_iter()
                    .filter_map(|c| match c {
                        ContainerID::Root { name, .. } => Some(name.to_string()),
                        ContainerID::Normal { .. } => None,
                    })
                    .collect();
                at = end;
                out.push(Arrived { last: ID::new(peer, end - 1), message: meta.message, roots });
            }
        }
        self.known = now;
        out
    }

    /// What to tell after an apply of `changed`, the (root, key) pairs imports changed: blocks
    /// this replica wrote that another replica replaced without having seen its write, objects
    /// and lines written at once on a sheet, cells moved where this replica typed.
    pub fn notices(&mut self, doc: &LoroDoc, changed: &[(String, String)]) -> BTreeSet<Notice> {
        let arrived = self.arrived(doc);
        let mut out = BTreeSet::new();
        for (root, key) in changed {
            let Some(mine) = self.mine.remove(&(root.clone(), key.clone())) else { continue };
            let map = doc.get_map(&**root);
            let editor = map.get_last_editor(key);
            let lost = arrived.iter().any(|a| Some(a.last.peer) == editor && a.roots.contains(root) && at_once(doc, a.last, mine));
            if let (true, Some(n)) = (lost, replaced(root)) {
                out.insert(n);
            }
        }
        for a in &arrived {
            let mut lines: HashSet<&str> = HashSet::new();
            let mut placed: HashSet<&str> = HashSet::new();
            for root in &a.roots {
                match schema::parse_root(root) {
                    Some(Root::Axis(id, _, _)) => {
                        lines.insert(id);
                    }
                    Some(Root::Objects(id) | Root::Sheet(id)) => {
                        placed.insert(id);
                    }
                    _ => {}
                }
            }
            let id = a.last;
            let off = |recent: &HashMap<String, VecDeque<ID>>, sheet: &str| recent.get(sheet).is_some_and(|q| q.iter().any(|o| at_once(doc, id, *o)));
            if lines.iter().any(|s| off(&self.placed, s)) || placed.iter().any(|s| off(&self.lines, s)) {
                out.insert(Notice::RangesMayBeOff);
            }
            for s in lines {
                remember(&mut self.lines, s, id);
            }
            for s in placed {
                remember(&mut self.placed, s, id);
            }
            let moves = a.message.as_deref().and_then(|m| m.strip_prefix(schema::MOVES_MESSAGE));
            if moves.is_some_and(|ids| ids.split(',').any(|s| self.typed.get(s).is_some_and(|t| at_once(doc, id, *t)))) {
                out.insert(Notice::CellsMoved);
            }
        }
        out
    }
}
