use gridcraft_engine::collab::{READ_ONLY, View};
use gridcraft_engine::core::{CellRef, Value};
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
/// it, and only then do they exchange. Both workbooks end equal; a cell only one of them touched
/// is as it was, its style included; a cell both touched holds what it held or what one of them
/// wrote there, never a value from elsewhere. Every seed runs with the seeder's peer id below the
/// joiner's and above it.
///
/// - `GRIDCRAFT_COLLAB_UNDO_SEEDS=1000`: run more seeds (default 24).
/// - `GRIDCRAFT_COLLAB_UNDO_SEED=17`: replay one seed.
#[test]
fn both_undoing_everything_unheard_gives_back_the_workbook() {
    let seeds: Vec<u64> = match env("GRIDCRAFT_COLLAB_UNDO_SEED") {
        Some(seed) => vec![seed],
        None => (0..env("GRIDCRAFT_COLLAB_UNDO_SEEDS").unwrap_or(24)).collect(),
    };
    let (mut both_touched, mut both_kept_a_write) = (0, 0);
    for seed in seeds {
        for ids in [(1, 2), (2, 1)] {
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| undo_everything(&mut Rng::seeded(seed), ids)));
            match outcome {
                Ok((both, kept)) => {
                    both_touched += both;
                    both_kept_a_write += kept;
                }
                Err(e) => {
                    let why = e.downcast_ref::<String>().cloned().or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string())).unwrap_or_default();
                    panic!(
                        "seed {seed}, peer ids {ids:?}: {why}\n  replay: GRIDCRAFT_COLLAB_UNDO_SEED={seed} cargo test -p gridcraft-engine --test it both_undoing"
                    );
                }
            }
        }
    }
    eprintln!("cells both touched: {both_touched}, of which kept one of their writes: {both_kept_a_write}");
    assert!(both_touched > 0, "the two never touched the same cell");
}

const ROWS: u32 = 12;
const COLS: u32 = 4;

/// One run; returns how many cells both people touched, and how many of those ended with one of
/// their writes.
fn undo_everything(rng: &mut Rng, (seeder, joiner): (u64, u64)) -> (usize, usize) {
    use gridcraft_engine::collab::Link;
    use gridcraft_engine::model::{Style, StyleId};
    use std::collections::{BTreeMap, BTreeSet};

    let mut s = gridcraft_engine::Session::new();
    s.collab_verify = true;
    s.new_workbook();
    let values: Vec<Vec<serde_json::Value>> =
        (1..=10).map(|r| (0..COLS).map(|c| if c % 2 == 0 { json!(format!("r{r}c{c}")) } else { json!(r * 10 + c) }).collect()).collect();
    s.execute("range.setValues", json!({"range": "A1", "values": values})).unwrap();
    s.execute("home.bold", json!({"range": "A1:D1", "on": true})).unwrap();
    s.execute("home.fillColor", json!({"range": "B2:B10", "color": "#00B050"})).unwrap();
    let link = Link::new();
    link.doc().set_peer_id(seeder).unwrap();
    s.collab_seed(link.clone()).unwrap();
    let doc = s.doc().unwrap().uid;
    let ann = Peer { s, doc, link };
    ann.take();
    let link = Link::new();
    link.import(&ann.snapshot()).unwrap();
    link.doc().set_peer_id(joiner).unwrap();
    let mut s = gridcraft_engine::Session::new();
    s.collab_verify = true;
    let i = s.collab_join(link.clone(), "Room").unwrap();
    let doc = s.documents()[i].uid;
    let bob = Peer { s, doc, link };

    let cell_of = |p: &Peer, row: u32, col: u32| -> (Value, Style) {
        let wb = p.wb();
        let c = wb.sheet(0).and_then(|s| s.cells.get(CellRef::new(row, col)));
        (c.map(|c| c.value.clone()).unwrap_or(Value::Empty), wb.styles.get(c.map_or(StyleId::DEFAULT, |c| c.style)).clone())
    };
    let original: BTreeMap<(u32, u32), (Value, Style)> =
        (0..ROWS).flat_map(|r| (0..COLS).map(move |c| (r, c))).map(|(r, c)| ((r, c), cell_of(&ann, r, c))).collect();

    // Each person's rows as they see them: the original row each shows, or none for one they inserted.
    let mut peers = vec![ann, bob];
    let mut touched: [BTreeSet<(u32, u32)>; 2] = Default::default();
    let mut written: BTreeMap<(u32, u32), Vec<Value>> = BTreeMap::new();
    for (who, p) in peers.iter_mut().enumerate() {
        let mut lines: Vec<Option<u32>> = (0..ROWS + 6).map(Some).collect();
        for step in 0..3 + rng.below(6) {
            let row = rng.below(ROWS as usize - 1) as u32;
            let col = rng.below(COLS as usize) as u32;
            let a1 = CellRef::new(row, col).a1();
            let orig = lines[row as usize];
            match rng.below(6) {
                0 | 1 => {
                    let text = format!("{}{step}", ["ann", "bob"][who]);
                    p.run("cell.set", json!({"cell": a1, "input": text})).unwrap();
                    if let Some(o) = orig {
                        written.entry((o, col)).or_default().push(Value::Text(text.into()));
                    }
                }
                2 => {
                    p.run(["edit.clearContents", "edit.clearAll"][rng.below(2)], json!({"range": a1})).unwrap();
                }
                3 => {
                    p.run("home.bold", json!({"range": a1, "on": true})).unwrap();
                }
                4 => {
                    p.run("home.insertRows", json!({"rows": format!("{0}:{0}", row + 1)})).unwrap();
                    lines.insert(row as usize, None);
                    continue;
                }
                _ => {
                    p.run("home.deleteRows", json!({"rows": format!("{0}:{0}", row + 1)})).unwrap();
                    if let Some(o) = lines.remove(row as usize) {
                        touched[who].extend((0..COLS).map(|c| (o, c)));
                    }
                    continue;
                }
            }
            if let Some(o) = orig {
                touched[who].insert((o, col));
            }
        }
        let mut undone = 0;
        let last = loop {
            match p.run("edit.undo", json!({})) {
                Ok(_) => undone += 1,
                Err(e) => break e,
            }
            assert!(undone < 100, "undo never ran out");
        };
        assert!(last.contains("nothing to undo"), "undo stopped early: {last}");
        for r in 0..ROWS {
            for c in 0..COLS {
                assert_eq!(cell_of(p, r, c), original[&(r, c)], "{} undid all of their own at {}", ["ann", "bob"][who], CellRef::new(r, c).a1());
            }
        }
    }
    settle(&mut peers);
    same(&peers);

    let (mut both, mut kept) = (0, 0);
    for (&(r, c), (value, style)) in &original {
        let at = CellRef::new(r, c).a1();
        let (now, now_style) = cell_of(&peers[0], r, c);
        if touched[0].contains(&(r, c)) && touched[1].contains(&(r, c)) {
            let theirs = written.get(&(r, c)).map_or(&[][..], Vec::as_slice);
            assert!(now == *value || theirs.contains(&now), "{at}: {now:?} is neither what it held ({value:?}) nor a write there ({theirs:?})");
            both += 1;
            kept += usize::from(now != *value);
        } else {
            assert_eq!((&now, &now_style), (value, style), "{at}: one person's undone edit did not give the cell back");
        }
    }
    let sheet = peers[0].wb().sheet(0).unwrap();
    for (at, cell) in sheet.cells.iter() {
        assert!(at.row < ROWS && at.col < COLS || cell.value == Value::Empty, "{}: {:?} appeared outside the edited cells", at.a1(), cell.value);
    }
    (both, kept)
}
