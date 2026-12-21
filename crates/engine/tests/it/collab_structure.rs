//! Rows and columns inserted and deleted while co-editing: what each pair of concurrent edits gives
//! (the rules `gridcraft_collab`'s line order states), and the engine's own edit of another
//! replica's lines reading as the document does. The main check runs after every flush and apply.

use gridcraft_engine::collab::View;
use gridcraft_engine::core::{CellRef, RangeRef, Value};
use serde_json::{Value as Json, json};

use crate::collab_room::{Peer, exchange};

fn room(n: usize) -> Vec<Peer> {
    let first = Peer::seed(None);
    first.take();
    let snapshot = first.snapshot();
    let mut peers = vec![first];
    peers.extend((1..n).map(|_| Peer::join(&snapshot)));
    peers
}

fn column(values: &[i64]) -> Json {
    json!({"range": "A1", "values": values.iter().map(|v| vec![*v]).collect::<Vec<_>>()})
}

fn formula(p: &Peer, sheet: usize, a1: &str) -> Option<String> {
    let at = CellRef::parse(a1).expect("a cell");
    p.wb().sheet(sheet)?.cells.get(at)?.formula.as_ref().map(|f| f.text.clone())
}

fn n(v: i64) -> Value {
    Value::Number(v as f64)
}

fn text(t: &str) -> Value {
    Value::Text(t.into())
}

/// Every session holds the same workbook.
fn same(peers: &[Peer]) {
    let first = View::of(peers[0].wb());
    for (i, p) in peers.iter().enumerate().skip(1) {
        if let Some(d) = first.difference(&View::of(p.wb())) {
            panic!("sessions 0 and {i} differ at {d}");
        }
    }
}

fn column_a(p: &Peer, rows: usize) -> Vec<Value> {
    (1..=rows).map(|r| p.value(0, &format!("A{r}"))).collect()
}

#[test]
fn an_edit_and_a_formula_typed_below_a_concurrent_insert_move_with_their_rows() {
    let mut p = room(2);
    p[0].run("range.setValues", column(&[1, 2, 3, 4, 5, 6])).unwrap();
    exchange(&mut p);
    p[0].run("home.insertRows", json!({"rows": "2"})).unwrap();
    p[1].run("cell.set", json!({"cell": "B5", "input": "x"})).unwrap();
    p[1].run("cell.set", json!({"cell": "C1", "input": "=A5*10"})).unwrap();
    p[1].run("cell.set", json!({"cell": "C2", "input": "=SUM(A2:A5)"})).unwrap();
    exchange(&mut p);
    same(&p);
    for q in &p {
        assert_eq!(q.value(0, "B6"), text("x"));
        assert_eq!(formula(q, 0, "C1").as_deref(), Some("A6*10"));
        assert_eq!(q.value(0, "C1"), n(50));
        assert_eq!(formula(q, 0, "C3").as_deref(), Some("SUM(A3:A6)"));
        assert_eq!(q.value(0, "C3"), n(14));
    }
}

#[test]
fn the_engines_edit_reads_as_the_document_does() {
    let mut p = room(2);
    p[0].run(
        "range.setValues",
        json!({"range": "A1:D10", "values": (1..=10).map(|r| (1..=4).map(|c| r * 10 + c).collect::<Vec<_>>()).collect::<Vec<_>>()}),
    )
    .unwrap();
    p[0].run("home.insertSheet", json!({"name": "Data", "before": 1})).unwrap();
    let on_sheet1 = [
        "=A1",
        "=$B$3",
        "=SUM(A2:B8)",
        "=SUM($A$2:$A$9)",
        "=SUM(A:A)",
        "=SUM(3:5)",
        "=SUM(B:C)",
        "=Data!A5+1",
        "=SUM(A1:A1048576)",
        "=COUNT(C5:D5)",
        "=A10*2",
        "=SUM(A5:A5)",
        "=SUM(D1:D1)+$D$10",
    ];
    for (i, f) in on_sheet1.iter().enumerate() {
        p[0].run("cell.set", json!({"cell": format!("H{}", i + 1), "input": f, "sheet": 0})).unwrap();
    }
    for (i, f) in ["=Sheet1!A4", "=SUM(Sheet1!A2:A6)", "=Sheet1!$C:$C"].iter().enumerate() {
        p[0].run("cell.set", json!({"cell": format!("A{}", i + 1), "input": f, "sheet": 1})).unwrap();
    }
    exchange(&mut p);
    let steps = [
        ("home.insertRows", json!({"rows": "3", "sheet": 0})),
        ("home.deleteRows", json!({"rows": "5", "sheet": 0})),
        ("home.insertColumns", json!({"cols": "B", "sheet": 0})),
        ("home.deleteColumns", json!({"cols": "C", "sheet": 0})),
        ("home.insertRows", json!({"rows": "1:2", "sheet": 0})),
        ("home.deleteRows", json!({"rows": "4:6", "sheet": 0})),
        ("home.deleteRows", json!({"rows": "1", "sheet": 0})),
        ("home.insertColumns", json!({"cols": "A:B", "sheet": 0})),
        ("home.deleteRows", json!({"rows": "7:30", "sheet": 0})),
        ("home.insertRows", json!({"rows": "4:5", "sheet": 1})),
    ];
    for (id, params) in steps {
        p[0].run(id, params.clone()).unwrap();
        exchange(&mut p);
        same(&p);
        assert_eq!(p[1].s.collab_redecoded, 0, "after {id} {params}: the engine's edit read otherwise than the document");
    }
}

/// A range end deleted while someone typed the formula stays named in the document by a line that
/// no longer shows. A row inserted next to it later must read as the engine's edit gives.
fn insert_next_to_a_deleted_end(first: bool, inserter: usize) {
    let mut p = room(3);
    p[0].run("range.setValues", column(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10])).unwrap();
    exchange(&mut p);
    let (typed, deleted, inserted) = if first { ("=SUM(A5:A8)", "SUM(A5:A7)", "SUM(A6:A8)") } else { ("=SUM(A2:A5)", "SUM(A2:A4)", "SUM(A2:A4)") };
    p[2].run("cell.set", json!({"cell": "C1", "input": typed})).unwrap();
    p[0].run("home.deleteRows", json!({"rows": "5"})).unwrap();
    exchange(&mut p);
    same(&p);
    assert!(p.iter().all(|q| formula(q, 0, "C1").as_deref() == Some(deleted)));
    p[inserter].run("home.insertRows", json!({"rows": "5"})).unwrap();
    exchange(&mut p);
    same(&p);
    for q in &p {
        assert_eq!(formula(q, 0, "C1").as_deref(), Some(inserted), "inserted by session {inserter}");
    }
}

#[test]
fn a_row_inserted_next_to_a_deleted_range_end_reads_as_the_engine_gives() {
    for inserter in 0..3 {
        insert_next_to_a_deleted_end(true, inserter);
        insert_next_to_a_deleted_end(false, inserter);
    }
}

#[test]
fn a_formula_on_another_sheet_with_a_deleted_range_end_reads_as_the_engine_gives() {
    for inserter in 0..3 {
        let mut p = room(3);
        p[0].run("range.setValues", column(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10])).unwrap();
        p[0].run("home.insertSheet", json!({"name": "Data", "before": 1})).unwrap();
        exchange(&mut p);
        p[2].run("cell.set", json!({"cell": "A1", "input": "=SUM(Sheet1!A2:A5)", "sheet": 1})).unwrap();
        p[0].run("home.deleteRows", json!({"rows": "5", "sheet": 0})).unwrap();
        exchange(&mut p);
        same(&p);
        p[inserter].run("home.insertRows", json!({"rows": "5", "sheet": 0})).unwrap();
        exchange(&mut p);
        same(&p);
        assert!(p.iter().all(|q| formula(q, 1, "A1").as_deref() == Some("SUM(Sheet1!A2:A4)")), "inserted by session {inserter}");
    }
}

#[test]
fn a_row_inserted_next_to_a_deleted_end_by_someone_who_has_not_seen_the_formula() {
    let mut p = room(3);
    p[0].run("range.setValues", column(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10])).unwrap();
    exchange(&mut p);
    p[2].run("cell.set", json!({"cell": "C1", "input": "=SUM(A2:A5)"})).unwrap();
    p[0].run("home.deleteRows", json!({"rows": "5"})).unwrap();
    let (deleted, typed) = (p[0].take().unwrap(), p[2].take().unwrap());
    p[1].receive(&deleted);
    p[2].receive(&deleted);
    p[0].receive(&typed);
    p[1].run("home.insertRows", json!({"rows": "5"})).unwrap();
    p[1].receive(&typed);
    exchange(&mut p);
    same(&p);
}

#[test]
fn rows_inserted_at_one_place_at_once_are_all_kept_in_one_order() {
    let mut p = room(3);
    p[0].run("range.setValues", column(&[1, 2, 3, 4])).unwrap();
    exchange(&mut p);
    for (i, q) in p.iter_mut().enumerate() {
        q.run("home.insertRows", json!({"rows": "3"})).unwrap();
        q.run("cell.set", json!({"cell": "A3", "input": format!("from {i}")})).unwrap();
    }
    exchange(&mut p);
    same(&p);
    let col = column_a(&p[0], 7);
    assert_eq!(&col[..2], &[n(1), n(2)]);
    assert_eq!(&col[5..], &[n(3), n(4)]);
    let mut inserted: Vec<String> = col[2..5].iter().map(|v| format!("{v:?}")).collect();
    inserted.sort();
    assert_eq!(inserted, [text("from 0"), text("from 1"), text("from 2")].map(|v| format!("{v:?}")));
}

#[test]
fn a_row_deleted_twice_at_once_is_deleted_once() {
    let mut p = room(2);
    p[0].run("range.setValues", column(&[1, 2, 3, 4, 5, 6])).unwrap();
    exchange(&mut p);
    p[0].run("home.deleteRows", json!({"rows": "3"})).unwrap();
    p[1].run("home.deleteRows", json!({"rows": "2:3"})).unwrap();
    exchange(&mut p);
    same(&p);
    assert_eq!(column_a(&p[0], 5), [n(1), n(4), n(5), n(6), Value::Empty]);
}

#[test]
fn rows_inserted_among_rows_deleted_at_once_are_kept() {
    let mut p = room(2);
    p[0].run("range.setValues", column(&[1, 2, 3, 4, 5, 6])).unwrap();
    exchange(&mut p);
    p[0].run("home.deleteRows", json!({"rows": "3:5"})).unwrap();
    p[1].run("home.insertRows", json!({"rows": "4"})).unwrap();
    p[1].run("cell.set", json!({"cell": "A4", "input": "new"})).unwrap();
    exchange(&mut p);
    same(&p);
    assert_eq!(column_a(&p[0], 5), [n(1), n(2), text("new"), n(6), Value::Empty]);
}

#[test]
fn an_edit_on_a_row_deleted_at_once_goes_with_the_row() {
    let mut p = room(2);
    p[0].run("range.setValues", column(&[1, 2, 3, 4])).unwrap();
    exchange(&mut p);
    p[0].run("home.deleteRows", json!({"rows": "3"})).unwrap();
    p[1].run("cell.set", json!({"cell": "A3", "input": "x"})).unwrap();
    p[1].run("cell.set", json!({"cell": "B3", "input": "y"})).unwrap();
    exchange(&mut p);
    same(&p);
    assert_eq!(column_a(&p[0], 4), [n(1), n(2), n(4), Value::Empty]);
    assert_eq!(p[0].value(0, "B3"), Value::Empty);
}

#[test]
fn rows_and_columns_inserted_at_once_both_apply() {
    let mut p = room(2);
    p[0].run("range.setValues", json!({"range": "A1", "values": [[1, 2], [3, 4]]})).unwrap();
    exchange(&mut p);
    p[0].run("home.insertRows", json!({"rows": "1"})).unwrap();
    p[1].run("home.insertColumns", json!({"cols": "A"})).unwrap();
    exchange(&mut p);
    same(&p);
    for (a1, v) in [("B2", 1), ("C2", 2), ("B3", 3), ("C3", 4)] {
        assert_eq!(p[0].value(0, a1), n(v), "{a1}");
    }
}

#[test]
fn a_reference_to_a_row_deleted_at_once_becomes_ref() {
    let mut p = room(2);
    p[0].run("range.setValues", column(&[1, 2, 3, 4, 5, 6])).unwrap();
    exchange(&mut p);
    p[1].run("cell.set", json!({"cell": "C1", "input": "=A5+1"})).unwrap();
    p[1].run("cell.set", json!({"cell": "C2", "input": "=SUM(5:5)"})).unwrap();
    p[0].run("home.deleteRows", json!({"rows": "5"})).unwrap();
    exchange(&mut p);
    same(&p);
    for q in &p {
        assert_eq!(formula(q, 0, "C1").as_deref(), Some("#REF!+1"));
        assert!(formula(q, 0, "C2").is_some_and(|f| f.contains("#REF!")), "{:?}", formula(q, 0, "C2"));
    }
}

#[test]
fn whole_lines_and_ranges_to_the_last_row_follow_their_lines() {
    let mut p = room(2);
    p[1].run("cell.set", json!({"cell": "C1", "input": "=SUM(A:A)"})).unwrap();
    p[1].run("cell.set", json!({"cell": "C2", "input": "=SUM(3:4)"})).unwrap();
    p[1].run("cell.set", json!({"cell": "C3", "input": "=SUM(A1:A1048576)"})).unwrap();
    p[0].run("home.insertColumns", json!({"cols": "A"})).unwrap();
    p[0].run("home.insertRows", json!({"rows": "1"})).unwrap();
    exchange(&mut p);
    same(&p);
    for q in &p {
        assert_eq!(formula(q, 0, "D2").as_deref(), Some("SUM(B:B)"));
        assert_eq!(formula(q, 0, "D3").as_deref(), Some("SUM(4:5)"));
        assert_eq!(formula(q, 0, "D4").as_deref(), Some("SUM(B2:B1048576)"));
    }
}

#[test]
fn a_row_height_set_at_once_stays_with_its_row() {
    let mut p = room(2);
    p[1].run("home.rowHeight", json!({"rows": "5:5", "points": 30})).unwrap();
    p[0].run("home.insertRows", json!({"rows": "2"})).unwrap();
    exchange(&mut p);
    same(&p);
    let rows = &p[0].wb().sheets[0].rows;
    assert!(rows.get(&5).is_some_and(|r| r.size.is_some()), "{rows:?}");
    assert!(rows.get(&4).is_none_or(|r| r.size.is_none()), "{rows:?}");
}

#[test]
fn a_merge_made_while_rows_go_in_keeps_the_place_it_was_written_at() {
    let mut p = room(2);
    p[1].run("home.mergeCenter", json!({"range": "A5:B5"})).unwrap();
    p[0].run("home.insertRows", json!({"rows": "2"})).unwrap();
    exchange(&mut p);
    same(&p);
    let merge = RangeRef::parse("A5:B5").expect("a range");
    assert!(p.iter().all(|q| q.wb().sheets[0].merges.contains(&merge)));
}

#[test]
fn rows_inserted_on_a_sheet_deleted_at_once_go_with_it() {
    let mut p = room(2);
    p[0].run("home.insertSheet", json!({"name": "Data", "before": 1})).unwrap();
    exchange(&mut p);
    p[0].run("home.deleteSheet", json!({"sheet": 1})).unwrap();
    p[1].run("home.insertRows", json!({"rows": "2", "sheet": 1})).unwrap();
    p[1].run("cell.set", json!({"cell": "A2", "input": "x", "sheet": 1})).unwrap();
    exchange(&mut p);
    same(&p);
    assert_eq!(p[0].wb().sheets.len(), 1);
}

#[test]
fn a_reference_with_no_ids_keeps_its_text_and_every_session_agrees() {
    let mut p = room(2);
    p[0].run("home.insertSheet", json!({"name": "Data", "before": 1})).unwrap();
    exchange(&mut p);
    p[1].run("cell.set", json!({"cell": "C1", "input": "=SUM(Sheet1:Data!A5)", "sheet": 0})).unwrap();
    p[0].run("home.insertRows", json!({"rows": "2", "sheet": 0})).unwrap();
    exchange(&mut p);
    same(&p);
    assert!(formula(&p[0], 0, "C1").is_some_and(|f| f.starts_with("SUM(Sheet1:Data!A")), "{:?}", formula(&p[0], 0, "C1"));
}
