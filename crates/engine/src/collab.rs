//! Real-time co-editing of an open workbook. A document in a room keeps a
//! [`gridcraft_collab::Replica`] beside its model. [`Session::collab_sync`] runs where nothing is
//! half done: after each top-level command and after an undo group ends at the top level, and
//! whenever the host has imported bytes. It first flushes what the model changed into the replica,
//! then applies what other replicas sent: an apply makes no undo step, writes nothing back, and a
//! panic in it leaves the model as it was and stops co-editing that workbook.
//!
//! Rows and columns inserted or deleted travel as what they are: each command logs the line edits
//! it made ([`DocState::line_edits`]) and the flush writes them, and another replica's arrive as
//! edits the engine makes itself (`cmd::sheet::apply_line_edits`). This session's
//! selections follow them ([`Selection::follow`]); while a cell is being edited they are also kept
//! for the host to move its draft with ([`Session::collab_take_moved`]).
//!
//! Commands that sort or move cells by position log the sheet ([`DocState::moved_cells`]), and the
//! flush says so. What the replica finds after an apply about changes made at once (another
//! version kept, ranges that may point at old places, cells moved under someone typing) is told
//! as a message ([`gridcraft_collab::Notice`]).
//!
//! Undo and Redo take back this session's own steps and leave everyone else's: each step the
//! engine records (a [`crate::HistoryEntry`]) is flushed as one commit, and `edit.undo` and
//! `edit.redo` go to the replica's undo manager, whose result the model takes as it takes an
//! import. The history's snapshots only roll back a command that fails or a group rolled back,
//! before its flush. A change the engine records no step for is flushed apart, and undo passes
//! over it.

use std::sync::Arc;

use gridcraft_collab::{Applied, Replica};
use gridcraft_formula::adjust::Edit;
use gridcraft_model::Workbook;

use crate::{DocState, EngineError, Mode as EditMode, Result, Selection, Session, Trust, UiRequest};

pub use crate::selection::follow_cell;
pub use gridcraft_collab::{Error, LOCAL_ORIGIN, Link, Notice, PLAIN_ORIGIN, Presence, SCHEMA, View, loro};

pub const READ_ONLY: &str = "You can view this workbook but not edit it in this room.";
pub const OBJECT_REPLACED: &str =
    "Someone else changed a chart, picture, shape, table, rule or comment you changed at the same time, and their version was kept.";
pub const SETTING_REPLACED: &str = "Someone else changed a sheet or workbook setting you changed at the same time, and their value was kept.";
pub const NAME_REPLACED: &str = "Someone else changed a defined name you changed at the same time, and their definition was kept.";
pub const RANGES_MAY_BE_OFF: &str = "Rows or columns were inserted or deleted while a chart, rule, table or other object on the same sheet was being changed. Check the ranges it uses.";
pub const CELLS_MOVED: &str =
    "Someone sorted or moved cells on a sheet you were editing at the same time. Check that your edits are where you expect them.";
pub const EDIT_GONE_WITH_LINE: &str =
    "Someone deleted or moved a row or column while you were editing a cell in it, and your edit went with it. Enter it again if it is still needed.";
pub const FILE_PARTS_UNREADABLE: &str =
    "The parts of this workbook's file that GridCraft doesn't edit couldn't be read. A file saved from here won't have them.";

pub fn notice_text(n: Notice) -> &'static str {
    match n {
        Notice::ObjectReplaced => OBJECT_REPLACED,
        Notice::SettingReplaced => SETTING_REPLACED,
        Notice::NameReplaced => NAME_REPLACED,
        Notice::RangesMayBeOff => RANGES_MAY_BE_OFF,
        Notice::CellsMoved => CELLS_MOVED,
        Notice::EditGoneWithLine => EDIT_GONE_WITH_LINE,
        Notice::FilePartsUnreadable => FILE_PARTS_UNREADABLE,
    }
}

/// Rows and columns another co-editor inserted or deleted on one sheet, which arrived while a
/// cell was being edited ([`Session::collab_take_moved`]): a draft on that sheet moves with its
/// cell ([`follow_cell`]).
#[derive(Clone, Debug, PartialEq)]
pub struct Moved {
    /// The workbook (`DocState::uid`).
    pub doc: u64,
    /// The sheet's identity (`model::SheetUid`).
    pub sheet: u64,
    /// Its index once the edits are made.
    pub index: usize,
    pub edits: Vec<Edit>,
}

/// How a document takes part in a room.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    #[default]
    Off,
    Edit,
    /// Changes from the room still arrive; commands that change the workbook are refused.
    Read,
}

pub(crate) struct CoEdit {
    doc: u64,
    replica: Replica,
    stopped: Option<String>,
}

/// The finishing a workbook read from a room gets, as one read from a JSON file does: macros that
/// arrived as entries are checked and loaded, and calculation settings are brought into range.
fn prepare(wb: &mut Workbook, macros: bool) {
    if macros {
        crate::macros::load(wb);
    }
    crate::io::normalize_json_calculation_settings("", &mut wb.calc, &mut Vec::new());
    wb.refresh_equations();
}

impl Session {
    /// Starts a room from the active workbook: writes all of it into `link`'s empty document. Only
    /// one replica of a room seeds. Returns what co-editors won't get, which the person is also told.
    pub fn collab_seed(&mut self, link: Link) -> Result<Vec<String>> {
        let d = self.doc_mut()?;
        if d.collab != Mode::Off {
            return Err(EngineError::Other("This workbook is already co-edited.".into()));
        }
        let (replica, left_out) = Replica::seed(link, d.wb.clone()).map_err(|e| EngineError::Other(e.to_string()))?;
        d.collab = Mode::Edit;
        d.undo.clear();
        d.redo.clear();
        let doc = d.uid;
        self.collab.push(CoEdit { doc, replica, stopped: None });
        if !left_out.is_empty() {
            self.ui_requests.push(UiRequest::Message(format!("People co-editing this workbook won't get {}.", left_out.join("; "))));
        }
        Ok(left_out)
    }

    /// Opens the workbook a room holds (or a placeholder sheet until its first update arrives) as
    /// a new document, in place of an untouched blank Book1 as `file.open` does, and tells the
    /// person what the room's seed left out. Returns its index.
    pub fn collab_join(&mut self, link: Link, title: &str) -> Result<usize> {
        let (replica, wb) = Replica::join(link, |wb| prepare(wb, !wb.macros_read.is_empty())).map_err(|e| EngineError::Other(e.to_string()))?;
        let left_out = replica.left_out();
        if !left_out.is_empty() {
            self.ui_requests.push(UiRequest::Message(format!("This shared workbook leaves out {}.", left_out.join("; "))));
        }
        let mut d = DocState::new((*wb).clone(), None, title.to_string(), Trust::FromFile);
        d.collab = Mode::Edit;
        let doc = d.uid;
        crate::cmd::file::close_untouched_blank(self);
        let i = self.add_document(d);
        self.collab.push(CoEdit { doc, replica, stopped: None });
        self.collab_sync();
        Ok(i)
    }

    /// The bytes side of the document `doc`'s replica, for a host to import, export and take
    /// updates while it runs no command.
    pub fn collab_link(&self, doc: u64) -> Option<Link> {
        self.coedit(doc).map(|c| c.replica.link().clone())
    }

    /// Whether the document is in a room, and how.
    pub fn collab_mode(&self, doc: u64) -> Mode {
        self.docs.iter().find(|d| d.uid == doc).map_or(Mode::Off, |d| d.collab)
    }

    /// Why co-editing of `doc` stopped, when it has.
    pub fn collab_stopped(&self, doc: u64) -> Option<&str> {
        self.coedit(doc).and_then(|c| c.stopped.as_deref())
    }

    /// Whether the room of `doc` names parts of its file that can't be used: a file saved from it
    /// lacks them.
    pub fn collab_file_parts_unreadable(&self, doc: u64) -> bool {
        self.coedit(doc).is_some_and(|c| c.replica.file_parts_unreadable())
    }

    pub fn collab_set_read_only(&mut self, doc: u64, read_only: bool) {
        if let Some(d) = self.docs.iter_mut().find(|d| d.uid == doc && d.collab != Mode::Off) {
            d.collab = if read_only { Mode::Read } else { Mode::Edit };
        }
        self.collab_sync();
    }

    /// Takes the document out of its room. It stays open with what it holds.
    pub fn collab_leave(&mut self, doc: u64) {
        self.collab.retain(|c| c.doc != doc);
        if let Some(d) = self.docs.iter_mut().find(|d| d.uid == doc) {
            d.collab = Mode::Off;
            d.line_edits.clear();
            d.moved_cells.clear();
        }
    }

    /// Imports an update or snapshot from the room into `doc`'s replica and syncs.
    pub fn collab_import(&mut self, doc: u64, bytes: &[u8]) -> Result<()> {
        let link = self.collab_link(doc).ok_or_else(|| EngineError::Other("This workbook isn't co-edited.".into()))?;
        link.import(bytes).map_err(|e| EngineError::Other(e.to_string()))?;
        self.collab_sync();
        Ok(())
    }

    /// Where this person is in `doc`, as other replicas can find it: the active sheet's id in the
    /// room and the active cell.
    pub fn collab_presence(&self, doc: u64) -> Option<Presence> {
        let c = self.coedit(doc)?;
        let d = self.docs.iter().find(|d| d.uid == doc)?;
        let sheet = d.wb.sheets.get(d.wb.active_sheet())?;
        Some(Presence { sheet: c.replica.sheet_id(sheet)?.to_string(), cell: d.selection.active })
    }

    /// The index in `doc`'s workbook of the sheet the room knows as `id`.
    pub fn collab_sheet_index(&self, doc: u64, id: &str) -> Option<usize> {
        let c = self.coedit(doc)?;
        let d = self.docs.iter().find(|d| d.uid == doc)?;
        d.wb.sheets.iter().position(|s| c.replica.sheet_id(s) == Some(id))
    }

    fn coedit(&self, doc: u64) -> Option<&CoEdit> {
        self.collab.iter().find(|c| c.doc == doc)
    }

    /// Flushes and applies every co-edited document where that is safe now: not while a command
    /// runs or an undo group is open on it (that waits for the group to end).
    pub fn collab_sync(&mut self) {
        if self.running > 0 {
            return;
        }
        self.collab.retain(|c| self.docs.iter().any(|d| d.uid == c.doc && d.collab != Mode::Off));
        for ci in 0..self.collab.len() {
            let doc = self.collab[ci].doc;
            let Some(di) = self.document_index(doc) else { continue };
            if self.collab[ci].stopped.is_some() {
                self.docs[di].line_edits.clear();
                self.docs[di].moved_cells.clear();
            } else if !self.in_group(doc) {
                self.sync_doc(ci, di);
            }
        }
    }

    fn sync_doc(&mut self, ci: usize, di: usize) {
        let c = &mut self.collab[ci];
        let d = &mut self.docs[di];
        let step = d.undo.last().map(|e| e.label.as_str());
        let flushed = if d.collab == Mode::Edit { c.replica.flush(&d.wb, &d.line_edits, &d.moved_cells, step) } else { Ok(false) };
        d.line_edits.clear();
        d.moved_cells.clear();
        if d.collab == Mode::Edit {
            if let Err(e) = flushed {
                let why = e.to_string();
                c.stopped = Some(why.clone());
                self.ui_requests.push(UiRequest::Message(format!("Co-editing stopped: {why}")));
                return;
            }
            d.undo.clear();
            d.redo.clear();
            if !c.replica.pending() {
                self.verify(ci, di, "flush");
                return;
            }
        }
        if !c.replica.pending() {
            return;
        }
        let before = d.wb.clone();
        let calc = &mut d.calc;
        let replica = &mut c.replica;
        let mut redecoded = 0;
        let mut notices = Vec::new();
        let mut moved = Vec::new();
        replica.set_mend(d.collab == Mode::Edit);
        let applied = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            replica.apply(&before, crate::cmd::sheet::apply_line_edits, |wb, applied| {
                redecoded = applied.redecoded;
                notices.extend(applied.notices.iter().copied());
                moved.clone_from(&applied.edits);
                prepare(wb, applied.macros);
                recalc(calc, wb, applied);
            })
        }));
        match applied {
            Ok(Ok(Some(wb))) => {
                self.collab_redecoded += redecoded;
                self.ui_requests.extend(notices.into_iter().map(|n| UiRequest::Message(notice_text(n).to_string())));
                self.take_applied(di, &before, wb, &moved);
                self.verify(ci, di, "apply");
            }
            Ok(Ok(None)) => {}
            Ok(Err(e)) => {
                let why = e.to_string();
                if matches!(e, Error::Schema(_)) {
                    d.collab = Mode::Read;
                }
                c.stopped = Some(why.clone());
                self.ui_requests.push(UiRequest::Message(format!("Co-editing stopped: {why}")));
            }
            Err(_) => {
                d.wb = before;
                d.calc.rebuild(&d.wb);
                let why = "an update from the room could not be applied".to_string();
                c.stopped = Some(why.clone());
                self.ui_requests.push(UiRequest::Message(format!("Co-editing stopped: {why}. Your copy is kept as it was.")));
            }
        }
    }

    /// Makes `wb`, the model with a remote change applied, the document's: no undo step, and the
    /// selections follow their sheets.
    fn take_applied(&mut self, di: usize, before: &Arc<Workbook>, wb: Arc<Workbook>, moved: &[(usize, Vec<Edit>)]) {
        let active_doc = self.active == di;
        let d = &mut self.docs[di];
        let active_uid = before.sheets.get(before.active_sheet()).map(|s| s.uid.get());
        let old: Vec<u64> = before.sheets.iter().map(|s| s.uid.get()).collect();
        d.sheet_selections = wb
            .sheets
            .iter()
            .map(|s| old.iter().position(|u| *u == s.uid.get()).and_then(|i| d.sheet_selections.get(i).cloned()).unwrap_or_default())
            .collect();
        let kept_active = active_uid.is_some_and(|u| wb.sheets.get(wb.active_sheet()).is_some_and(|s| s.uid.get() == u));
        d.wb = wb;
        d.revision += 1;
        for (i, edits) in moved {
            if let Some(sel) = d.sheet_selections.get_mut(*i) {
                sel.follow(edits);
            }
            if kept_active && *i == d.wb.active_sheet() {
                d.selection.follow(edits);
                if let Some(sh) = d.wb.sheet(*i) {
                    d.selection.expand_merges(sh);
                }
            }
            if self.mode != EditMode::Ready
                && let Some(sh) = d.wb.sheet(*i)
            {
                self.collab_moved.push(Moved { doc: d.uid, sheet: sh.uid.get(), index: *i, edits: edits.clone() });
            }
        }
        if !kept_active {
            let mut sel = Selection::default();
            if let Some(sh) = d.wb.active() {
                sel.expand_merges(sh);
            }
            d.selection = sel;
            if active_doc {
                self.mode = EditMode::Ready;
            }
        }
    }

    pub(crate) fn collab_can_undo(&self, redo: bool) -> Option<std::result::Result<(), String>> {
        let d = self.active()?;
        let c = self.coedit(d.uid).filter(|c| c.stopped.is_none() && d.collab != Mode::Off)?;
        Some(match d.collab {
            Mode::Read => Err(READ_ONLY.into()),
            _ if if redo { c.replica.can_redo() } else { c.replica.can_undo() } => Ok(()),
            _ => Err(if redo { "nothing to redo" } else { "nothing to undo" }.into()),
        })
    }

    pub(crate) fn collab_undo(&mut self, redo: bool, steps: u32) -> Option<Result<serde_json::Value>> {
        let di = self.active;
        let ci = self.collab.iter().position(|c| self.docs.get(di).is_some_and(|d| c.doc == d.uid) && c.stopped.is_none())?;
        if self.docs[di].collab != Mode::Edit {
            return None;
        }
        self.sync_doc(ci, di);
        let mut label = None;
        for _ in 0..steps {
            if self.collab[ci].stopped.is_some() {
                break;
            }
            let c = &mut self.collab[ci];
            let d = &mut self.docs[di];
            let before = d.wb.clone();
            let calc = &mut d.calc;
            let replica = &mut c.replica;
            let mut moved = Vec::new();
            let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                replica.undo(&before, redo, crate::cmd::sheet::apply_line_edits, |wb, applied| {
                    moved.clone_from(&applied.edits);
                    prepare(wb, applied.macros);
                    recalc(calc, wb, applied);
                })
            }));
            match done {
                Ok(Ok(Some((wb, step)))) => {
                    label = Some(step);
                    self.take_applied(di, &before, wb, &moved);
                    self.verify(ci, di, if redo { "redo" } else { "undo" });
                }
                Ok(Ok(None)) => break,
                Ok(Err(e)) => {
                    let why = e.to_string();
                    self.collab[ci].stopped = Some(why.clone());
                    self.ui_requests.push(UiRequest::Message(format!("Co-editing stopped: {why}")));
                    break;
                }
                Err(_) => {
                    let d = &mut self.docs[di];
                    d.wb = before;
                    d.calc.rebuild(&d.wb);
                    let why = "an undo could not be applied".to_string();
                    self.collab[ci].stopped = Some(why.clone());
                    self.ui_requests.push(UiRequest::Message(format!("Co-editing stopped: {why}. Your copy is kept as it was.")));
                    break;
                }
            }
        }
        Some(match (label, &self.collab[ci].stopped) {
            (Some(label), _) if redo => Ok(serde_json::json!({ "redone": label })),
            (Some(label), _) => Ok(serde_json::json!({ "undone": label })),
            (None, Some(why)) => Err(EngineError::Other(format!("Co-editing stopped: {why}"))),
            (None, None) => Err(EngineError::Other(if redo { "nothing to redo" } else { "nothing to undo" }.into())),
        })
    }

    /// The rows and columns other co-editors inserted or deleted while a cell was being edited
    /// (the session's mode not Ready), since the last call: the host moves its draft with them.
    pub fn collab_take_moved(&mut self) -> Vec<Moved> {
        std::mem::take(&mut self.collab_moved)
    }

    /// The main check: the document's model equals a model read fresh from its replica's
    /// document. `None` when they are equal.
    pub fn collab_check(&self, doc: u64) -> Option<String> {
        let c = self.coedit(doc)?;
        let d = self.docs.iter().find(|d| d.uid == doc)?;
        let mut fresh = c.replica.materialize();
        let macros = !fresh.macros_read.is_empty();
        prepare(&mut fresh, macros);
        View::of(&d.wb).difference(&View::of(&fresh))
    }

    fn verify(&mut self, ci: usize, di: usize, after: &str) {
        if !self.collab_verify {
            return;
        }
        let doc = self.docs[di].uid;
        if let Some(diff) = self.collab_check(doc) {
            let peer = self.collab[ci].replica.link().peer();
            self.collab_violations.push(format!("after {after} on peer {peer:x}: {diff}"));
        }
    }
}

fn recalc(calc: &mut gridcraft_calc::Calc, wb: &mut Workbook, applied: &Applied) {
    if applied.structure {
        calc.recalc_all(wb);
    } else if !applied.cells.is_empty() {
        calc.cells_changed(wb, &applied.cells);
    }
}

pub(crate) fn refusal(s: &Session, spec: &crate::CommandSpec) -> Option<&'static str> {
    let d = s.active()?;
    (d.collab == Mode::Read && spec.undoable).then_some(READ_ONLY)
}

pub(crate) fn log_line_edits(d: &mut DocState, after: &Workbook, edits: &[(String, gridcraft_formula::adjust::Edit)]) {
    use gridcraft_formula::adjust::Edit;
    if d.collab != Mode::Edit {
        return;
    }
    for (name, e) in edits.iter().filter(|(_, e)| matches!(e, Edit::Insert { .. } | Edit::Delete { .. })) {
        let uid = [after, &*d.wb].into_iter().find_map(|wb| wb.sheets.iter().find(|s| s.name == *name).map(|s| s.uid.get()));
        if let Some(uid) = uid {
            d.line_edits.push((uid, e.clone()));
        }
    }
}
