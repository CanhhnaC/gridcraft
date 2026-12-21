//! What this session points at follows the rows and columns someone else inserts or deletes: its
//! selection on every sheet, its place in the room, and a cell being edited.

use gridcraft_engine::collab::{Moved, follow_cell};
use gridcraft_engine::core::{CellRef, MAX_ROWS, RangeRef};
use gridcraft_engine::formula::adjust::{Axis, Edit};
use gridcraft_engine::{Mode, Selection};
use serde_json::json;

use crate::collab_room::{Peer, exchange};

fn pair() -> [Peer; 2] {
    let first = Peer::seed(None);
    first.take();
    let snapshot = first.snapshot();
    let second = Peer::join(&snapshot);
    [first, second]
}

fn select(p: &mut Peer, range: &str) {
    p.run("selection.set", json!({"range": range})).unwrap();
}

fn selection(p: &Peer) -> String {
    p.s.active().map(|d| d.selection.a1()).unwrap_or_default()
}

fn active(p: &Peer) -> String {
    p.s.active().map(|d| d.selection.active.a1()).unwrap_or_default()
}

fn rows(p: &mut Peer, id: &str, rows: &str) {
    p.run(id, json!({"rows": rows})).unwrap();
}

#[test]
fn a_selection_moves_down_with_rows_inserted_above_it() {
    let mut p = pair();
    select(&mut p[0], "C5:D6");
    rows(&mut p[1], "home.insertRows", "2:3");
    exchange(&mut p);
    assert_eq!(selection(&p[0]), "C7:D8");
    assert_eq!(active(&p[0]), "C7");
    assert_eq!(selection(&p[1]), "A1", "their own insert leaves their selection");
}

#[test]
fn a_selection_moves_right_with_columns_inserted_before_it() {
    let mut p = pair();
    select(&mut p[0], "C2");
    p[1].run("home.insertColumns", json!({"cols": "A:B"})).unwrap();
    exchange(&mut p);
    assert_eq!(selection(&p[0]), "E2");
}

#[test]
fn a_selection_whose_rows_go_keeps_the_row_that_took_their_place() {
    let mut p = pair();
    select(&mut p[0], "B4");
    rows(&mut p[1], "home.deleteRows", "3:5");
    exchange(&mut p);
    assert_eq!(selection(&p[0]), "B3");
}

#[test]
fn a_selection_cut_short_keeps_what_is_left_of_it() {
    let mut p = pair();
    p[0].run("selection.set", json!({"range": "A2:A6", "active": "A6"})).unwrap();
    rows(&mut p[1], "home.deleteRows", "5:8");
    exchange(&mut p);
    assert_eq!(selection(&p[0]), "A2:A4");
    assert_eq!(active(&p[0]), "A4", "the active cell stays in its area");
    rows(&mut p[1], "home.deleteRows", "1:2");
    exchange(&mut p);
    assert_eq!(selection(&p[0]), "A1:A2");
    assert_eq!(active(&p[0]), "A2");
}

#[test]
fn a_whole_column_stays_whole() {
    let mut p = pair();
    p[0].run("selection.column", json!({})).unwrap();
    let whole = selection(&p[0]);
    rows(&mut p[1], "home.insertRows", "2:3");
    exchange(&mut p);
    assert_eq!(selection(&p[0]), whole);
    rows(&mut p[1], "home.deleteRows", "2:9");
    exchange(&mut p);
    assert_eq!(selection(&p[0]), whole);
}

#[test]
fn the_selection_kept_for_another_sheet_follows_too() {
    let mut p = pair();
    p[0].run("home.insertSheet", json!({"name": "Two"})).unwrap();
    exchange(&mut p);
    p[0].run("sheet.activate", json!({"sheet": "Sheet1"})).unwrap();
    select(&mut p[0], "B5");
    p[0].run("sheet.activate", json!({"sheet": "Two"})).unwrap();
    p[1].run("sheet.activate", json!({"sheet": "Sheet1"})).unwrap();
    rows(&mut p[1], "home.insertRows", "1:2");
    exchange(&mut p);
    p[0].run("sheet.activate", json!({"sheet": "Sheet1"})).unwrap();
    assert_eq!(selection(&p[0]), "B7");
}

#[test]
fn where_this_person_is_in_the_room_follows_their_selection() {
    let mut p = pair();
    select(&mut p[0], "D4");
    rows(&mut p[1], "home.insertRows", "1");
    exchange(&mut p);
    let here = p[0].s.collab_presence(p[0].doc).expect("a place in the room");
    assert_eq!(here.cell, CellRef::parse("D5").expect("a cell"));
}

#[test]
fn the_lines_moved_under_a_cell_edit_are_kept_for_the_host() {
    let mut p = pair();
    rows(&mut p[1], "home.insertRows", "1");
    exchange(&mut p);
    assert!(p[0].s.collab_take_moved().is_empty(), "nothing kept while no cell is edited");
    p[0].s.mode = Mode::Edit;
    rows(&mut p[1], "home.deleteRows", "4");
    exchange(&mut p);
    let moved = p[0].s.collab_take_moved();
    let sheet = p[0].wb().sheets[0].uid.get();
    assert_eq!(moved, [Moved { doc: p[0].doc, sheet, index: 0, edits: vec![Edit::Delete { axis: Axis::Rows, at: 3, count: 1 }] }]);
    assert!(p[0].s.collab_take_moved().is_empty(), "taken once");
}

#[test]
fn a_cell_follows_lines_or_goes_with_them() {
    let at = |a1: &str| CellRef::parse(a1).expect("a cell");
    let insert = || Edit::Insert { axis: Axis::Rows, at: 1, count: 2 };
    let delete = || Edit::Delete { axis: Axis::Cols, at: 1, count: 2 };
    assert_eq!(follow_cell(at("C5"), &[insert()]), Some(at("C7")));
    assert_eq!(follow_cell(at("C1"), &[insert()]), Some(at("C1")));
    assert_eq!(follow_cell(at("D5"), &[delete()]), Some(at("B5")));
    assert_eq!(follow_cell(at("C5"), &[delete()]), None);
    assert_eq!(follow_cell(at("A5"), &[insert(), delete()]), Some(at("A7")));
    let last = CellRef::new(MAX_ROWS - 1, 0);
    assert_eq!(follow_cell(last, &[insert()]), None, "pushed off the sheet");
    let mut sel = Selection::range(RangeRef::new(CellRef::new(MAX_ROWS - 3, 0), last));
    sel.follow(&[insert()]);
    assert_eq!(sel.current(), RangeRef::new(CellRef::new(MAX_ROWS - 1, 0), last), "a selection pushed off keeps the last row");
}
