//! The Loro behaviour GridCraft's co-editing layer is built on: a workbook's values cross
//! replicas as bytes, and undo takes back only this replica's own edits.

mod hostile;
mod merge;
mod peer;
mod replica;

use gridcraft_collab::loro::{ExportMode, LoroDoc, LoroValue, UndoManager};
use gridcraft_core::{CellRef, Value};
use gridcraft_model::Sheet;

/// A cell's key in the probe's `cells` map.
fn key(at: CellRef) -> String {
    format!("{}:{}", at.row, at.col)
}

#[test]
fn a_cell_value_crosses_replicas() {
    let at = CellRef::new(2, 1);
    let mut sheet = Sheet::new("Sheet1");
    sheet.set_value(at, Value::Text("Total é😀".into()));
    let a = LoroDoc::new();
    let Value::Text(text) = sheet.value(at) else { panic!("a text cell") };
    a.get_map("cells").insert(&key(at), text.as_ref()).unwrap();
    a.commit();

    let b = LoroDoc::new();
    b.import(&a.export(ExportMode::Snapshot).unwrap()).unwrap();
    let mut copy = Sheet::new("Sheet1");
    let got = b.get_map("cells").get(&key(at)).and_then(|v| v.into_value().ok()).unwrap();
    let LoroValue::String(got) = got else { panic!("a string") };
    copy.set_value(at, Value::Text(got.to_string().into()));
    assert_eq!(copy.value(at), sheet.value(at));
}

#[test]
fn undo_takes_back_only_local_edits() {
    let (here, there) = (LoroDoc::new(), LoroDoc::new());
    let mut undo = UndoManager::new(&here);
    let mine = CellRef::new(0, 0);
    here.get_map("cells").insert(&key(mine), 1).unwrap();
    here.commit();

    let theirs = CellRef::new(0, 1);
    there.import(&here.export(ExportMode::Snapshot).unwrap()).unwrap();
    there.get_map("cells").insert(&key(theirs), 2).unwrap();
    there.commit();
    here.import(&there.export(ExportMode::updates(&here.oplog_vv())).unwrap()).unwrap();

    assert!(undo.undo().unwrap());
    let cells = here.get_map("cells");
    assert!(cells.get(&key(mine)).is_none(), "the local edit is undone");
    assert!(cells.get(&key(theirs)).is_some(), "the remote edit stays");
    assert!(!undo.can_undo(), "the remote edit is not on this replica's undo stack");
}

/// Why undo is not Loro's `UndoManager`: it rebases a step's inverse over later writes, and a later
/// map write wins, so another person's write to a key drops this replica's inverse for it.
#[test]
fn loro_undo_loses_the_original_when_another_overwrites_and_takes_it_back() {
    let (bob, ann) = (LoroDoc::new(), LoroDoc::new());
    let at = key(CellRef::new(0, 0));
    bob.get_map("cells").insert(&at, "original").unwrap();
    bob.commit();
    ann.import(&bob.export(ExportMode::Snapshot).unwrap()).unwrap();
    let (mut bob_undo, mut ann_undo) = (UndoManager::new(&bob), UndoManager::new(&ann));

    bob.get_map("cells").insert(&at, "bob").unwrap();
    bob.commit();
    ann.import(&bob.export(ExportMode::updates(&ann.oplog_vv())).unwrap()).unwrap();
    ann.get_map("cells").insert(&at, "ann").unwrap();
    ann.commit();
    assert!(ann_undo.undo().unwrap());
    bob.import(&ann.export(ExportMode::updates(&bob.oplog_vv())).unwrap()).unwrap();

    let read = |doc: &LoroDoc| match doc.get_map("cells").get(&at).and_then(|v| v.into_value().ok()) {
        Some(LoroValue::String(s)) => s.to_string(),
        other => format!("{other:?}"),
    };
    assert_eq!(read(&bob), "bob", "Ann's undo gave Bob's write back");
    assert!(bob_undo.can_undo(), "Bob's step is still on his stack");
    bob_undo.undo().unwrap();
    assert_ne!(read(&bob), "original", "Loro's undo does not give back the original: Ann's later write to the key dropped Bob's inverse");
}
