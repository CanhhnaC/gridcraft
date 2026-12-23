//! What a replica tells its person when two changes made at once didn't both land as their authors
//! meant: the document kept someone else's version of a block this replica wrote, a
//! sheet's objects hold a position or a size no line id can name while its rows or columns moved,
//! cells were sorted or moved while this replica typed on the sheet, or the line it typed on went.
//!
//! "At the same time" is read from the document's history: a change saw another when the other is
//! in the version it was made on. Each replica tells only of what it lost or may find moved.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};

use loro::{ContainerID, ID, LoroDoc, VersionVector};

use crate::axis::Line;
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
    /// settings, and a position or a size in those couldn't be kept by line id: it may be the old one.
    RangesMayBeOff,
    /// Someone sorted or moved cells on a sheet this person was typing on at the same time.
    CellsMoved,
    /// Someone deleted or moved a row or column while this person typed a value or formula in it. A
    /// move makes a new line from what the mover saw, so the typing is on neither line.
    EditGoneWithLine,
}

const RECENT: usize = 16;

/// Edited lines remembered: the loss of an edit older than these is not told.
const RECENT_LINES: usize = 4096;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct SheetLine {
    pub sheet: String,
    pub is_row: bool,
    pub line: Line,
}

#[derive(Default)]
pub(crate) struct Pending {
    pub writes: Vec<(String, String)>,
    pub lines: HashSet<String>,
    pub placed: HashSet<String>,
    pub typed: HashSet<String>,
    /// Lines this replica wrote a value or formula in.
    pub edited: BTreeSet<SheetLine>,
    pub deleted: Vec<SheetLine>,
}

#[derive(Default)]
pub(crate) struct Tracker {
    known: VersionVector,
    mine: HashMap<(String, String), (ID, Option<String>)>,
    lines: HashMap<String, VecDeque<ID>>,
    placed: HashMap<String, VecDeque<ID>>,
    typed: HashMap<String, ID>,
    edited: VecDeque<(SheetLine, ID)>,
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

fn replaced(root: &str) -> Option<Notice> {
    match schema::parse_root(root)? {
        Root::Objects(_) | Root::Attached(_) => Some(Notice::ObjectReplaced),
        Root::Sheet(_) | Root::Workbook => Some(Notice::SettingReplaced),
        Root::Names => Some(Notice::NameReplaced),
        _ => None,
    }
}

fn last_deleted_or_shown_by(doc: &LoroDoc, peer: u64, at: &SheetLine) -> bool {
    let [_, shown, deleted] = schema::axis_roots(&at.sheet, at.is_row);
    [shown, deleted].iter().any(|root| doc.get_map(&**root).get_last_editor(&at.line.key()) == Some(peer))
}

impl Tracker {
    pub fn reset(&mut self, doc: &LoroDoc) {
        *self = Tracker { known: doc.oplog_vv(), ..Tracker::default() };
    }

    pub fn committed(&mut self, doc: &LoroDoc, pending: Pending) {
        let peer = doc.peer_id();
        let vv = doc.oplog_vv();
        if let Some(end) = vv.get(&peer).copied().filter(|end| *end > self.known.get(&peer).copied().unwrap_or(0)) {
            let id = ID::new(peer, end - 1);
            for written in pending.writes {
                let text = crate::undo::text_of(crate::undo::raw_string(&doc.get_map(&*written.0), &written.1).as_deref()).map(str::to_string);
                self.mine.insert(written, (id, text));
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
            let excess = pending.edited.len().saturating_sub(RECENT_LINES);
            self.edited.extend(pending.edited.into_iter().skip(excess).map(|line| (line, id)));
            self.edited.drain(..self.edited.len().saturating_sub(RECENT_LINES));
            if !pending.deleted.is_empty() {
                self.edited.retain(|(line, _)| !pending.deleted.contains(line));
            }
        }
        if let Some(end) = vv.get(&peer) {
            self.known.insert(peer, *end);
        }
    }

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

    /// Whether this replica wrote one of `entries` (keys under `root`), which others' versions now
    /// hide. Tells of each once.
    pub fn hidden<'k>(&mut self, root: &str, entries: impl Iterator<Item = &'k str>) -> bool {
        entries.filter(|key| self.mine.remove(&(root.to_string(), key.to_string())).is_some()).count() > 0
    }

    pub fn notices(
        &mut self,
        doc: &LoroDoc,
        changed: &[(String, String)],
        drifts: impl Fn(&str) -> bool,
        gone: impl Fn(&SheetLine) -> bool,
    ) -> BTreeSet<Notice> {
        let arrived = self.arrived(doc);
        let mut out = BTreeSet::new();
        for (root, key) in changed {
            let Some((mine, text)) = self.mine.remove(&(root.clone(), key.clone())) else { continue };
            let map = doc.get_map(&**root);
            if crate::undo::text_of(crate::undo::raw_string(&map, key).as_deref()) == text.as_deref() {
                continue;
            }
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
            if lines.iter().any(|s| drifts(s) && off(&self.placed, s)) || placed.iter().any(|s| drifts(s) && off(&self.lines, s)) {
                out.insert(Notice::RangesMayBeOff);
            }
            for s in lines.iter().copied() {
                remember(&mut self.lines, s, id);
            }
            for s in placed {
                remember(&mut self.placed, s, id);
            }
            if !lines.is_empty() {
                let before = self.edited.len();
                self.edited.retain(|(line, mine)| {
                    !(lines.contains(line.sheet.as_str())
                        && gone(line)
                        && last_deleted_or_shown_by(doc, a.last.peer, line)
                        && at_once(doc, id, *mine))
                });
                if self.edited.len() < before {
                    out.insert(Notice::EditGoneWithLine);
                }
            }
            let moves = a.message.as_deref().and_then(|m| m.strip_prefix(schema::MOVES_MESSAGE));
            if moves.is_some_and(|ids| ids.split(',').any(|s| self.typed.get(s).is_some_and(|t| at_once(doc, id, *t)))) {
                out.insert(Notice::CellsMoved);
            }
        }
        out
    }
}
