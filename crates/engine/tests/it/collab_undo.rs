use std::collections::{BTreeMap, BTreeSet};

use gridcraft_engine::collab::{Link, READ_ONLY, View};
use gridcraft_engine::core::{CellRef, Value};
use gridcraft_engine::model::{Style, StyleId};
use serde_json::json;

use crate::collab_converge::{Rng, env};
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

/// Bob clears a cell, Ann types over it, then Ann takes that back, so the cell shows Bob's clear
/// again. Bob's undo of the clear gives back the value the cell held before it, whether or not
/// he has heard of Ann's undo.
#[test]
fn a_clear_written_over_and_taken_back_can_be_undone() {
    for heard in [false, true] {
        let mut p = room(2);
        set(&mut p[0], "A1", "before");
        exchange(&mut p);
        p[1].run("edit.clearContents", json!({"range": "A1"})).unwrap();
        exchange(&mut p);
        set(&mut p[0], "A1", "ann");
        exchange(&mut p);
        p[0].run("edit.undo", json!({})).unwrap();
        if !heard {
            let err = p[1].run("edit.undo", json!({})).unwrap_err();
            assert!(err.contains("nothing to undo"), "Ann's write is live to Bob: {err}");
            assert!(gridcraft_engine::cmd::can_undo(&p[1].s).is_err());
        }
        exchange(&mut p);
        assert_eq!(p[1].value(0, "A1"), Value::Empty, "Ann's undo gives back Bob's clear");
        assert!(gridcraft_engine::cmd::can_undo(&p[1].s).is_ok(), "Bob can undo");
        let r = p[1].run("edit.undo", json!({})).unwrap();
        assert_eq!(r["undone"], json!("Clear Contents"));
        exchange(&mut p);
        settle(&mut p);
        same(&p);
        assert_eq!(p[0].value(0, "A1"), text("before"), "heard {heard}");
    }
}

/// Ann writes a cell and then another one, Bob writes over the first, and Ann's undo, which
/// passes over the step Bob made void, takes back the second. Bob's undo then goes back past
/// Ann's write, which she undid, to what the cell held before it.
#[test]
fn undo_goes_back_past_a_write_its_author_undid() {
    for people in [2, 3] {
        for ann_first in [true, false] {
            let mut p = room(people);
            set(&mut p[0], "A1", "base");
            exchange(&mut p);
            set(&mut p[0], "C1", "elsewhere");
            set(&mut p[0], "A1", "ann");
            exchange(&mut p);
            set(&mut p[1], "A1", "bob");
            exchange(&mut p);
            if people == 3 {
                set(&mut p[2], "A1", "cara");
                exchange(&mut p);
            }
            let mut order: Vec<usize> = (0..people).collect();
            if !ann_first {
                order.reverse();
            }
            for _ in 0..if people == 3 && ann_first { 2 } else { 1 } {
                for &who in &order {
                    let _ = p[who].run("edit.undo", json!({}));
                    exchange(&mut p);
                }
            }
            settle(&mut p);
            same(&p);
            assert_eq!(p[0].value(0, "A1"), text("base"), "{people} people, ann first {ann_first}");
            assert_eq!(p[0].value(0, "C1"), if ann_first { Value::Empty } else { text("elsewhere") });
        }
    }
}

/// A write that someone undid is not a live one: another person's clear of the same cell, or the
/// same bold, made after hearing of the undo, stays, and undoes to what was there.
#[test]
fn an_undone_write_is_not_taken_for_someone_elses_live_one() {
    for what in ["clear", "bold"] {
        for heard in [true, false] {
            let mut p = room(2);
            set(&mut p[0], "A1", "base");
            exchange(&mut p);
            let act = |q: &mut Peer| match what {
                "clear" => q.run("edit.clearContents", json!({"range": "A1"})).unwrap(),
                _ => q.run("home.bold", json!({"range": "A1", "on": true})).unwrap(),
            };
            act(&mut p[0]);
            if heard {
                exchange(&mut p);
            }
            p[0].run("edit.undo", json!({})).unwrap();
            if heard {
                exchange(&mut p);
            }
            act(&mut p[1]);
            exchange(&mut p);
            settle(&mut p);
            same(&p);
            let live = |q: &Peer| match what {
                "clear" => q.value(0, "A1") == Value::Empty,
                _ => q.wb().sheet(0).and_then(|s| s.cells.get(CellRef::new(0, 0))).is_some_and(|c| q.wb().styles.get(c.style).font.bold),
            };
            if !heard {
                continue;
            }
            assert!(p.iter().all(live), "{what}: Bob's change after hearing of the undo is live");
            p[1].run("edit.undo", json!({})).unwrap();
            exchange(&mut p);
            settle(&mut p);
            same(&p);
            assert_eq!(p[0].value(0, "A1"), text("base"), "{what}");
            assert!(!p.iter().any(live), "{what}: undone");
        }
    }
}

/// Undo works on one attribute of a cell at a time: Ann's undo of her value leaves Bob's bold, and
/// Bob's undo of his bold leaves Ann's value.
#[test]
fn undo_works_per_attribute() {
    let mut p = room(2);
    set(&mut p[0], "A1", "mine");
    exchange(&mut p);
    p[1].run("home.bold", json!({"range": "A1", "on": true})).unwrap();
    exchange(&mut p);
    p[0].run("edit.undo", json!({})).unwrap();
    exchange(&mut p);
    for q in &p {
        assert_eq!(q.value(0, "A1"), Value::Empty, "the value went");
        let bold = q.wb().sheet(0).and_then(|s| s.cells.get(CellRef::new(0, 0))).is_some_and(|c| q.wb().styles.get(c.style).font.bold);
        assert!(bold, "the bold stays");
    }
    set(&mut p[0], "A1", "again");
    exchange(&mut p);
    p[1].run("edit.undo", json!({})).unwrap();
    exchange(&mut p);
    for q in &p {
        assert_eq!(q.value(0, "A1"), text("again"), "Ann's value stays");
        let bold = q.wb().sheet(0).and_then(|s| s.cells.get(CellRef::new(0, 0))).is_some_and(|c| q.wb().styles.get(c.style).font.bold);
        assert!(!bold, "the bold went");
    }
}

#[test]
fn undo_is_offered_only_for_a_step_that_changes_something() {
    let mut p = room(2);
    set(&mut p[0], "A1", "mine");
    exchange(&mut p);
    set(&mut p[1], "A1", "theirs");
    exchange(&mut p);
    assert!(gridcraft_engine::cmd::can_undo(&p[0].s).is_err(), "their write holds the cell");
    p[1].run("edit.undo", json!({})).unwrap();
    exchange(&mut p);
    assert!(gridcraft_engine::cmd::can_undo(&p[0].s).is_ok(), "the cell holds my write again");
    assert!(gridcraft_engine::cmd::can_undo(&p[1].s).is_err());
    assert!(gridcraft_engine::cmd::can_redo(&p[1].s).is_ok());
    set(&mut p[0], "A1", "mine again");
    exchange(&mut p);
    assert!(gridcraft_engine::cmd::can_redo(&p[1].s).is_err(), "their redo would overwrite my write");
}

/// Redo does not write over someone else's change either.
#[test]
fn redo_leaves_a_cell_someone_else_changed_since() {
    let mut p = room(2);
    set(&mut p[0], "A1", "mine");
    p[0].run("edit.undo", json!({})).unwrap();
    exchange(&mut p);
    set(&mut p[1], "A1", "theirs");
    exchange(&mut p);
    assert!(p[0].run("edit.redo", json!({})).is_err());
    settle(&mut p);
    same(&p);
    assert_eq!(p[0].value(0, "A1"), text("theirs"));
}

/// A step passed over for its cell having changed is gone from undo, and the next press reaches
/// the step below it.
#[test]
fn undo_reaches_past_a_step_someone_else_made_void() {
    let mut p = room(2);
    set(&mut p[0], "A1", "one");
    set(&mut p[0], "B1", "two");
    exchange(&mut p);
    set(&mut p[1], "B1", "theirs");
    exchange(&mut p);
    let r = p[0].run("edit.undo", json!({})).unwrap();
    assert_eq!(r["undone"], json!("Enter Cell"));
    exchange(&mut p);
    for q in &p {
        assert_eq!(q.value(0, "A1"), Value::Empty);
        assert_eq!(q.value(0, "B1"), text("theirs"));
    }
}

/// Undo follows the cell when lines move or go in between: a row inserted above, a row deleted
/// and brought back.
#[test]
fn undo_finds_the_cell_after_rows_moved_or_went() {
    let mut p = room(2);
    set(&mut p[0], "A5", "mine");
    exchange(&mut p);
    p[1].run("home.insertRows", json!({"rows": "1:2"})).unwrap();
    exchange(&mut p);
    p[1].run("home.deleteRows", json!({"rows": "3:3"})).unwrap();
    exchange(&mut p);
    p[0].run("edit.undo", json!({})).unwrap();
    exchange(&mut p);
    p[1].run("edit.undo", json!({})).unwrap();
    p[1].run("edit.undo", json!({})).unwrap();
    exchange(&mut p);
    settle(&mut p);
    same(&p);
    for q in &p {
        for r in 0..12 {
            assert_eq!(q.value(0, &format!("A{}", r + 1)), Value::Empty, "row {r}");
        }
    }
}

/// A row height and a column width are attributes too.
#[test]
fn undo_works_on_row_and_column_sizes() {
    let mut p = room(2);
    p[0].run("home.rowHeight", json!({"rows": "2:2", "height": 40})).unwrap();
    exchange(&mut p);
    p[1].run("home.hideRows", json!({"rows": "2:2"})).unwrap();
    exchange(&mut p);
    p[0].run("edit.undo", json!({})).unwrap();
    exchange(&mut p);
    for q in &p {
        let hidden = q.wb().sheet(0).and_then(|s| s.rows.get(&1)).is_some_and(|r| r.hidden);
        assert!(hidden, "Bob's hide stays when Ann takes back the height");
    }
    p[1].run("edit.undo", json!({})).unwrap();
    exchange(&mut p);
    settle(&mut p);
    same(&p);
    assert!(p[0].wb().sheet(0).is_some_and(|s| s.rows.get(&1).is_none_or(|r| !r.hidden)));
}

/// Alone in a room, undo and redo give what a session with no room gives: the same command
/// sequence, undo and redo in it, runs in both, and after every command the workbooks, the
/// results and the labels are equal.
#[test]
fn alone_in_a_room_undo_and_redo_are_those_of_a_plain_session() {
    let seeds: Vec<u64> = match env("GRIDCRAFT_COLLAB_SOLO_SEED") {
        Some(seed) => vec![seed],
        None => (0..env("GRIDCRAFT_COLLAB_SOLO_SEEDS").unwrap_or(24)).collect(),
    };
    let steps = env("GRIDCRAFT_COLLAB_SOLO_STEPS").unwrap_or(80) as usize;
    for seed in seeds {
        let out = std::panic::catch_unwind(|| solo(seed, steps));
        if let Err(e) = out {
            let why = e.downcast_ref::<String>().cloned().or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string())).unwrap_or_default();
            panic!("seed {seed}: {why}\n  replay: GRIDCRAFT_COLLAB_SOLO_SEED={seed} cargo test -p gridcraft-engine --test it alone_in_a_room");
        }
    }
}

fn plain_session(sample: Option<&str>, accepted: &[(&'static str, serde_json::Value)]) -> gridcraft_engine::Session {
    let mut plain = gridcraft_engine::Session::new();
    match sample {
        Some(sample) => {
            plain.execute("file.new", json!({"sample": sample})).unwrap();
        }
        None => {
            plain.new_workbook();
        }
    }
    for (id, params) in accepted {
        let _ = plain.execute(id, params.clone());
    }
    plain
}

/// A command that leaves the workbook as it was makes an undo step in a plain session and none in
/// a room (it has nothing to take back), so such a command is left out of the sequence.
fn solo(seed: u64, steps: usize) {
    let mut rng = Rng::seeded(seed ^ 0x5010);
    let sample = (seed % 4 == 3).then(|| ["sales", "budget", "grades"][(seed / 4 % 3) as usize]);
    let mut accepted: Vec<(&'static str, serde_json::Value)> = Vec::new();
    let mut plain = plain_session(sample, &accepted);
    let mut room = Peer::seed(sample);
    for i in 0..steps {
        let wb = plain.documents()[0].wb.clone();
        for (id, params) in crate::collab_converge::commands(&mut rng, &wb) {
            if id.starts_with("test.") {
                continue;
            }
            let was = View::of(&plain.documents()[0].wb);
            let a = plain.execute(id, params.clone()).map_err(|e| e.to_string());
            let history = !matches!(id, "edit.undo" | "edit.redo");
            if a.is_ok() && history && was.difference(&View::of(&plain.documents()[0].wb)).is_none() {
                plain = plain_session(sample, &accepted);
                continue;
            }
            accepted.push((id, params.clone()));
            let b = room.run(id, params.clone());
            let same_outcome = match (&a, &b) {
                (Ok(x), Ok(y)) if !history => x == y,
                (Ok(_), Ok(_)) | (Err(_), Err(_)) => true,
                _ => false,
            };
            assert!(same_outcome, "step {i}: {id} {params} gave {a:?} in a plain session and {b:?} in a room");
            let tab = plain.documents()[0].wb.active_sheet();
            if !history && room.wb().active_sheet() != tab {
                room.run("sheet.activate", json!({"sheet": tab})).unwrap();
            }
            if let Some(d) = View::of(&plain.documents()[0].wb).difference(&View::of(room.wb())) {
                panic!(
                    "step {i}: after {id} {params}, the room differs from a plain session at {d}\n{}",
                    accepted.iter().map(|(i, p)| format!("{i} {p}")).collect::<Vec<_>>().join("\n")
                );
            }
        }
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

/// Two people edit the same cells and rows without hearing from each other, each undoes all of
/// it, and only then do they exchange. Both workbooks end equal and every cell holds its original
/// value and style, those both touched included. Every seed runs with the seeder's peer id below
/// the joiner's and above it.
///
/// - `GRIDCRAFT_COLLAB_UNDO_SEEDS=1000`: run more seeds (default 24).
/// - `GRIDCRAFT_COLLAB_UNDO_SEED=17`: replay one seed.
#[test]
fn both_undoing_everything_unheard_gives_back_the_workbook() {
    each_seed(Mode::Unheard);
}

/// As above, but each edits on top of what the other did and heard: they take turns, exchanging
/// after each. Then both undo everything at once, without exchanging, and only then exchange.
#[test]
fn both_undoing_everything_they_heard_gives_back_the_workbook() {
    each_seed(Mode::Heard);
}

/// Three people, taking turns, then all undoing everything at once.
#[test]
fn three_people_undoing_everything_they_heard_give_back_the_workbook() {
    each_seed(Mode::Three);
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Mode {
    Unheard,
    Heard,
    Three,
}

fn each_seed(mode: Mode) {
    let seeds: Vec<u64> = match env("GRIDCRAFT_COLLAB_UNDO_SEED") {
        Some(seed) => vec![seed],
        None => (0..env("GRIDCRAFT_COLLAB_UNDO_SEEDS").unwrap_or(24)).collect(),
    };
    let mut both_touched = 0;
    for seed in seeds {
        for ids in [(1, 2), (2, 1)] {
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| undo_everything(&mut Rng::seeded(seed), ids, mode)));
            match outcome {
                Ok(both) => both_touched += both,
                Err(e) => {
                    let why = e.downcast_ref::<String>().cloned().or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string())).unwrap_or_default();
                    panic!(
                        "seed {seed}, peer ids {ids:?}, {mode:?}: {why}\n  replay: GRIDCRAFT_COLLAB_UNDO_SEED={seed} cargo test -p gridcraft-engine --test it undoing_everything"
                    );
                }
            }
        }
    }
    eprintln!("{mode:?}: cells both touched: {both_touched}");
    assert!(both_touched > 0, "the two never touched the same cell");
}

const ROWS: u32 = 12;
/// Rows an edit can reach: deletes pull rows below `ROWS` up into reach.
const LINES: u32 = ROWS + 6;
const COLS: u32 = 4;
const NAMES: [&str; 3] = ["ann", "bob", "cara"];

/// What the people did, by the original row and column it landed on.
#[derive(Default)]
struct Track {
    touched: [BTreeSet<(u32, u32)>; 3],
    writes: usize,
}

fn cell_of(p: &Peer, row: u32, col: u32) -> (Value, Style) {
    let wb = p.wb();
    let c = wb.sheet(0).and_then(|s| s.cells.get(CellRef::new(row, col)));
    (c.map(|c| c.value.clone()).unwrap_or(Value::Empty), wb.styles.get(c.map_or(StyleId::DEFAULT, |c| c.style)).clone())
}

/// `steps` edits by person `who`. `lines` is the rows as they see them: the original row each
/// shows, or none for an inserted one. Writes repeat on purpose: the same text, a clear and a
/// bold land on a cell again and again, by different people.
fn edit(p: &mut Peer, who: usize, steps: usize, lines: &mut Vec<Option<u32>>, rng: &mut Rng, track: &mut Track) {
    for _ in 0..steps {
        let row = rng.below(ROWS as usize - 1) as u32;
        let col = rng.below(COLS as usize) as u32;
        let a1 = CellRef::new(row, col).a1();
        let orig = lines[row as usize];
        if env("GRIDCRAFT_COLLAB_UNDO_TRACE").is_some() {
            eprintln!("  {} edits at {a1}, which is original row {orig:?}", NAMES[who]);
        }
        match rng.below(8) {
            0 => {
                track.writes += 1;
                let text = format!("{}{}", NAMES[who], track.writes);
                p.run("cell.set", json!({"cell": a1, "input": text})).unwrap();
            }
            1 => {
                let input = ["same", "7"][rng.below(2)];
                p.run("cell.set", json!({"cell": a1, "input": input})).unwrap();
            }
            2 | 3 => {
                p.run(["edit.clearContents", "edit.clearAll"][rng.below(2)], json!({"range": a1})).unwrap();
            }
            4 => {
                let on = rng.below(3) != 0;
                p.run("home.bold", json!({"range": a1, "on": on})).unwrap();
            }
            5 => {
                let color = ["#00B050", "#FFC000"][rng.below(2)];
                p.run("home.fillColor", json!({"range": a1, "color": color})).unwrap();
            }
            6 => {
                p.run("home.insertRows", json!({"rows": format!("{0}:{0}", row + 1)})).unwrap();
                lines.insert(row as usize, None);
                continue;
            }
            _ => {
                p.run("home.deleteRows", json!({"rows": format!("{0}:{0}", row + 1)})).unwrap();
                if let Some(o) = lines.remove(row as usize) {
                    track.touched[who].extend((0..COLS).map(|c| (o, c)));
                }
                continue;
            }
        }
        if let Some(o) = orig {
            track.touched[who].insert((o, col));
        }
    }
}

/// Undoes everything the person can.
fn undo_all(p: &mut Peer) {
    let mut undone = 0;
    let last = loop {
        match p.run("edit.undo", json!({})) {
            Ok(_) => undone += 1,
            Err(e) => break e,
        }
        assert!(undone < 200, "undo never ran out");
    };
    assert!(last.contains("nothing to undo"), "undo stopped early: {last}");
}

/// Everyone undoes everything they can at once, without exchanging, and then they exchange; a step
/// someone else's change held back may be free by then, so they go again until none is left.
fn undo_everything_together(peers: &mut [Peer]) {
    for round in 0.. {
        peers.iter_mut().for_each(undo_all);
        settle(peers);
        if !peers.iter().any(|p| gridcraft_engine::cmd::can_undo(&p.s).is_ok()) {
            return;
        }
        assert!(round < 20, "undo never settled");
    }
}

fn people(ids: (u64, u64), count: usize) -> Vec<Peer> {
    let mut s = gridcraft_engine::Session::new();
    s.collab_verify = true;
    s.new_workbook();
    let values: Vec<Vec<serde_json::Value>> =
        (1..=10).map(|r| (0..COLS).map(|c| if c % 2 == 0 { json!(format!("r{r}c{c}")) } else { json!(r * 10 + c) }).collect()).collect();
    s.execute("range.setValues", json!({"range": "A1", "values": values})).unwrap();
    s.execute("home.bold", json!({"range": "A1:D1", "on": true})).unwrap();
    s.execute("home.fillColor", json!({"range": "B2:B10", "color": "#00B050"})).unwrap();
    let link = Link::new();
    link.doc().set_peer_id(ids.0).unwrap();
    s.collab_seed(link.clone()).unwrap();
    let doc = s.doc().unwrap().uid;
    let ann = Peer { s, doc, link };
    ann.take();
    let mut out = vec![ann];
    for k in 1..count {
        let link = Link::new();
        link.import(&out[0].snapshot()).unwrap();
        link.doc().set_peer_id(if k == 1 { ids.1 } else { 10 + k as u64 }).unwrap();
        let mut s = gridcraft_engine::Session::new();
        s.collab_verify = true;
        let i = s.collab_join(link.clone(), "Room").unwrap();
        let doc = s.documents()[i].uid;
        out.push(Peer { s, doc, link });
    }
    out
}

/// One run; returns how many cells at least two people touched.
fn undo_everything(rng: &mut Rng, ids: (u64, u64), mode: Mode) -> usize {
    let mut peers = people(ids, if mode == Mode::Three { 3 } else { 2 });
    let count = peers.len();
    let original: BTreeMap<(u32, u32), (Value, Style)> =
        (0..LINES).flat_map(|r| (0..COLS).map(move |c| (r, c))).map(|(r, c)| ((r, c), cell_of(&peers[0], r, c))).collect();
    let mut track = Track::default();
    if mode == Mode::Unheard {
        for (who, p) in peers.iter_mut().enumerate() {
            let mut lines: Vec<Option<u32>> = (0..LINES).map(Some).collect();
            edit(p, who, 3 + rng.below(6), &mut lines, rng, &mut track);
            undo_all(p);
            for (&(r, c), was) in &original {
                assert_eq!(&cell_of(p, r, c), was, "{} undid all of their own at {}", NAMES[who], CellRef::new(r, c).a1());
            }
        }
    } else {
        let mut lines: Vec<Option<u32>> = (0..LINES).map(Some).collect();
        for turn in 0..4 + rng.below(4) {
            let who = (turn + rng.below(count)) % count;
            edit(&mut peers[who], who, 1 + rng.below(3), &mut lines, rng, &mut track);
            settle(&mut peers);
        }
        undo_everything_together(&mut peers);
    }
    settle(&mut peers);
    same(&peers);

    let mut both = 0;
    for (&(r, c), (value, style)) in &original {
        let at = CellRef::new(r, c).a1();
        let now = cell_of(&peers[0], r, c);
        if track.touched.iter().filter(|t| t.contains(&(r, c))).count() > 1 {
            both += 1;
        }
        assert_eq!((&now.0, &now.1), (value, style), "{at}: undoing everything did not give the cell back");
    }
    let sheet = peers[0].wb().sheet(0).unwrap();
    for (at, cell) in sheet.cells.iter() {
        assert!(at.row < LINES && at.col < COLS || cell.value == Value::Empty, "{}: {:?} appeared outside the edited cells", at.a1(), cell.value);
    }
    both
}
