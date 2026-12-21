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
