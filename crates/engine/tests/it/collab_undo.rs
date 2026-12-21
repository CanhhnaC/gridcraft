//! Undo and Redo while co-editing: each session takes back its own steps, and what the others did
//! stays. The main check runs after every undo and redo as after every apply.

use gridcraft_engine::collab::{READ_ONLY, View};
use gridcraft_engine::core::{CellRef, Value};
use serde_json::json;

use crate::collab_room::{Peer, exchange, settle};

fn room(n: usize) -> Vec<Peer> {
    let first = Peer::seed(None);
    first.take();
    let snapshot = first.snapshot();
    let mut peers = vec![first];
    peers.extend((1..n).map(|_| Peer::join(&snapshot)));
    peers
}

fn same(peers: &[Peer]) {
    let first = View::of(peers[0].wb());
    for (i, p) in peers.iter().enumerate().skip(1) {
        if let Some(d) = first.difference(&View::of(p.wb())) {
            panic!("sessions 0 and {i} differ at {d}");
        }
    }
}

fn set(p: &mut Peer, cell: &str, input: &str) {
    p.run("cell.set", json!({"cell": cell, "input": input})).unwrap();
}

fn text(s: &str) -> Value {
    Value::Text(s.into())
}

#[test]
fn undo_takes_back_my_edit_and_leaves_theirs() {
    let mut p = room(2);
    set(&mut p[0], "A1", "mine");
    set(&mut p[1], "B1", "theirs");
    set(&mut p[1], "A2", "theirs too");
    exchange(&mut p);
    let r = p[0].run("edit.undo", json!({})).unwrap();
    assert_eq!(r["undone"], json!("Enter Cell"));
    exchange(&mut p);
    for q in &p {
        assert_eq!(q.value(0, "A1"), Value::Empty);
        assert_eq!(q.value(0, "B1"), text("theirs"));
        assert_eq!(q.value(0, "A2"), text("theirs too"));
    }
    assert!(p[0].run("edit.undo", json!({})).unwrap_err().contains("nothing to undo"), "only my own steps");
    p[0].run("edit.redo", json!({})).unwrap();
    exchange(&mut p);
    same(&p);
    assert_eq!(p[1].value(0, "A1"), text("mine"));
}

#[test]
fn undo_leaves_a_cell_someone_else_changed_since() {
    let mut p = room(2);
    set(&mut p[0], "A1", "mine");
    exchange(&mut p);
    set(&mut p[1], "A1", "theirs");
    exchange(&mut p);
    assert!(p[0].run("edit.undo", json!({})).is_err(), "nothing of the step is left to undo");
    exchange(&mut p);
    for q in &p {
        assert_eq!(q.value(0, "A1"), text("theirs"));
    }
}

#[test]
fn undo_then_redo_gives_back_what_was_there() {
    let mut p = room(2);
    set(&mut p[0], "A1", "1");
    p[0].run("home.bold", json!({"range": "A1", "on": true})).unwrap();
    p[0].run("insert.shape", json!({"kind": "rectangle", "at": "C3", "width": 40, "height": 20})).unwrap();
    p[0].run("home.insertRows", json!({"rows": "1:2"})).unwrap();
    set(&mut p[1], "F9", "theirs");
    exchange(&mut p);
    let before = View::of(p[0].wb());
    p[0].run("edit.undo", json!({"steps": 4})).unwrap();
    exchange(&mut p);
    for q in &p {
        assert_eq!(q.value(0, "A1"), Value::Empty, "every step went");
        assert!(q.wb().sheet(0).is_some_and(|s| s.shapes.is_empty()));
        assert_eq!(q.value(0, "F9"), text("theirs"), "the rows went and their cell stayed where it was typed");
    }
    p[0].run("edit.redo", json!({"steps": 4})).unwrap();
    exchange(&mut p);
    same(&p);
    if let Some(d) = before.difference(&View::of(p[0].wb())) {
        panic!("redo gave back another workbook: {d}");
    }
}

#[test]
fn undoing_inserted_rows_moves_back_what_others_typed_below() {
    let mut p = room(2);
    p[0].run("home.insertRows", json!({"rows": "2:3"})).unwrap();
    exchange(&mut p);
    set(&mut p[1], "A6", "below");
    exchange(&mut p);
    p[0].run("edit.undo", json!({})).unwrap();
    exchange(&mut p);
    for q in &p {
        assert_eq!(q.value(0, "A4"), text("below"));
    }
    p[0].run("edit.redo", json!({})).unwrap();
    exchange(&mut p);
    same(&p);
    assert_eq!(p[1].value(0, "A6"), text("below"));
}

/// What another session typed into rows that an undo takes away goes with them, as it would had
/// those rows been deleted; a redo brings the rows back with it.
#[test]
fn undoing_inserted_rows_takes_what_others_typed_in_them() {
    let mut p = room(2);
    p[0].run("home.insertRows", json!({"rows": "2:3"})).unwrap();
    exchange(&mut p);
    set(&mut p[1], "A2", "inside");
    set(&mut p[1], "A4", "below");
    exchange(&mut p);
    p[0].run("edit.undo", json!({})).unwrap();
    exchange(&mut p);
    same(&p);
    for q in &p {
        assert_eq!(q.value(0, "A2"), text("below"));
    }
    p[0].run("edit.redo", json!({})).unwrap();
    exchange(&mut p);
    same(&p);
    for q in &p {
        assert_eq!((q.value(0, "A2"), q.value(0, "A4")), (text("inside"), text("below")));
    }
}

#[test]
fn undoing_a_row_delete_brings_its_cells_back() {
    let mut p = room(2);
    set(&mut p[0], "A2", "kept");
    set(&mut p[0], "A3", "=A2&\"!\"");
    exchange(&mut p);
    p[0].run("home.deleteRows", json!({"rows": "2"})).unwrap();
    exchange(&mut p);
    assert_eq!(p[1].value(0, "A2"), Value::Error(gridcraft_engine::core::CellError::Ref));
    p[0].run("edit.undo", json!({})).unwrap();
    exchange(&mut p);
    same(&p);
    for q in &p {
        assert_eq!(q.value(0, "A2"), text("kept"));
        assert_eq!(q.value(0, "A3"), text("kept!"), "the reference came back with its row");
    }
}

#[test]
fn undo_leaves_the_styles_and_tiles_others_use() {
    let mut p = room(2);
    set(&mut p[0], "A1", "x");
    p[0].run("home.bold", json!({"range": "A1", "on": true})).unwrap();
    set(&mut p[0], "Z200", "far");
    exchange(&mut p);
    set(&mut p[1], "B1", "y");
    p[1].run("home.bold", json!({"range": "B1", "on": true})).unwrap();
    set(&mut p[1], "Z201", "far too");
    exchange(&mut p);
    p[0].run("edit.undo", json!({"steps": 3})).unwrap();
    exchange(&mut p);
    settle(&mut p);
    let late = Peer::join(&p[0].snapshot());
    p.push(late);
    same(&p);
    for q in &p {
        let s = q.wb().sheet(0).expect("a sheet");
        let b1 = s.cells.get(CellRef::parse("B1").expect("a cell")).map(|c| c.style);
        assert!(b1.is_some_and(|st| q.wb().styles.get(st).font.bold), "their bold stays");
        assert_eq!(q.value(0, "Z201"), text("far too"), "their cell in a tile I wrote first stays");
        assert_eq!(q.value(0, "Z200"), Value::Empty);
    }
}

#[test]
fn undo_takes_back_an_object_and_redo_brings_it_with_its_id() {
    let mut p = room(2);
    p[0].run("insert.shape", json!({"kind": "rectangle", "at": "B2", "width": 40, "height": 20})).unwrap();
    let id = p[0].wb().sheet(0).and_then(|s| s.shapes.first()).map(|s| s.id).expect("a shape");
    p[1].run("review.newComment", json!({"cell": "D4", "text": "theirs", "author": "Bo"})).unwrap();
    exchange(&mut p);
    p[0].run("edit.undo", json!({})).unwrap();
    exchange(&mut p);
    for q in &p {
        let s = q.wb().sheet(0).expect("a sheet");
        assert!(s.shapes.is_empty());
        assert_eq!(s.comments.len(), 1);
    }
    p[0].run("edit.redo", json!({})).unwrap();
    exchange(&mut p);
    same(&p);
    assert_eq!(p[1].wb().sheet(0).and_then(|s| s.shapes.first()).map(|s| s.id), Some(id));
}

#[test]
fn undo_passes_over_a_change_it_keeps_no_step_for() {
    let mut p = room(2);
    gridcraft_engine::register_test_command("test.collabSetWithoutStep", |s, _| {
        let d = s.doc_mut()?;
        std::sync::Arc::make_mut(&mut d.wb).sheet_mut(0).expect("a sheet").set_value(CellRef::new(0, 1), Value::Number(7.0));
        Ok(json!({}))
    });
    set(&mut p[0], "A1", "1");
    p[0].run("test.collabSetWithoutStep", json!({})).unwrap();
    assert_eq!(p[0].run("edit.undo", json!({})).unwrap()["undone"], json!("Enter Cell"));
    exchange(&mut p);
    same(&p);
    assert_eq!(p[0].value(0, "A1"), Value::Empty, "the step went");
    assert_eq!(p[0].value(0, "B1"), Value::Number(7.0), "what no step holds stayed");
}

#[test]
fn a_session_that_only_reads_cannot_undo() {
    let mut p = room(2);
    set(&mut p[1], "A1", "1");
    let doc = p[1].doc;
    p[1].s.collab_set_read_only(doc, true);
    let err = p[1].run("edit.undo", json!({})).unwrap_err();
    assert!(err.contains(READ_ONLY), "{err}");
}

#[test]
fn an_undo_group_is_one_step() {
    let mut p = room(2);
    let token = p[0].s.group_begin("Fill").unwrap();
    set(&mut p[0], "A1", "1");
    set(&mut p[0], "A2", "2");
    p[0].s.group_end(token).unwrap();
    p[0].check("group");
    let r = p[0].run("edit.undo", json!({})).unwrap();
    assert_eq!(r["undone"], json!("Fill"));
    exchange(&mut p);
    for q in &p {
        assert_eq!((q.value(0, "A1"), q.value(0, "A2")), (Value::Empty, Value::Empty));
    }
}

#[test]
fn undo_and_redo_name_the_step_they_take() {
    let mut p = room(1);
    set(&mut p[0], "A1", "1");
    p[0].run("home.bold", json!({"range": "A1", "on": true})).unwrap();
    let undone: Vec<_> = (0..2).map(|_| p[0].run("edit.undo", json!({})).unwrap()["undone"].clone()).collect();
    assert_eq!(undone, [json!("Bold"), json!("Enter Cell")]);
    let redone: Vec<_> = (0..2).map(|_| p[0].run("edit.redo", json!({})).unwrap()["redone"].clone()).collect();
    assert_eq!(redone, [json!("Enter Cell"), json!("Bold")]);
}

#[test]
fn a_step_that_changed_nothing_is_not_one_to_undo() {
    let mut p = room(1);
    set(&mut p[0], "A1", "1");
    p[0].run("home.bold", json!({"range": "A1", "on": true})).unwrap();
    p[0].run("home.bold", json!({"range": "A1", "on": true})).unwrap();
    assert_eq!(p[0].run("edit.undo", json!({})).unwrap()["undone"], json!("Bold"));
    assert_eq!(p[0].run("edit.undo", json!({})).unwrap()["undone"], json!("Enter Cell"));
    assert_eq!(p[0].value(0, "A1"), Value::Empty);
}

#[test]
fn a_new_step_ends_what_redo_could_give_back() {
    let mut p = room(2);
    set(&mut p[0], "A1", "1");
    p[0].run("edit.undo", json!({})).unwrap();
    set(&mut p[1], "B1", "theirs");
    exchange(&mut p);
    assert!(gridcraft_engine::cmd::can_redo(&p[0].s).is_ok(), "their edit leaves my redo");
    set(&mut p[0], "C1", "2");
    let err = p[0].run("edit.redo", json!({})).unwrap_err();
    assert!(err.contains("nothing to redo"), "{err}");
    assert!(gridcraft_engine::cmd::can_redo(&p[0].s).is_err());
}
