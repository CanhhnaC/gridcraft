use gridcraft_core::RangeRef;
use gridcraft_engine::UiRequest;
use gridcraft_engine::collab::loro::LoroMap;
use gridcraft_engine::collab::{CELLS_MOVED, EDIT_GONE_WITH_LINE, NAME_REPLACED, OBJECT_REPLACED, RANGES_MAY_BE_OFF, SETTING_REPLACED, View};
use gridcraft_engine::core::CellRef;
use serde_json::{Value as Json, json};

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

fn told(p: &mut Peer) -> Vec<String> {
    p.s.take_ui_requests()
        .into_iter()
        .filter_map(|r| match r {
            UiRequest::Message(m) => Some(m),
            _ => None,
        })
        .collect()
}

fn quiet(peers: &mut [Peer]) {
    for p in peers.iter_mut() {
        told(p);
    }
}

fn shape(p: &mut Peer, at: &str) -> u32 {
    p.run("insert.shape", json!({"kind": "rectangle", "at": at, "width": 72, "height": 24, "text": "box"})).unwrap();
    p.wb().sheet(0).and_then(|s| s.shapes.last()).map(|s| s.id).expect("a shape")
}

fn shape_at(p: &Peer, id: u32) -> Option<(u32, u32)> {
    let s = p.wb().sheet(0)?.shapes.iter().find(|s| s.id == id)?;
    Some((s.anchor.cell.row, s.anchor.cell.col))
}

fn moved(p: &mut Peer, id: u32, at: &str) {
    p.run("object.move", json!({"kind": "shape", "id": id, "at": at})).unwrap();
}

#[test]
fn two_shapes_moved_at_once_both_keep_their_place_and_no_one_is_told() {
    let mut p = room(2);
    let (a, b) = (shape(&mut p[0], "B2"), shape(&mut p[0], "B6"));
    exchange(&mut p);
    quiet(&mut p);
    moved(&mut p[0], a, "D4");
    moved(&mut p[1], b, "F9");
    exchange(&mut p);
    same(&p);
    for q in &mut p {
        assert_eq!(shape_at(q, a), Some((3, 3)));
        assert_eq!(shape_at(q, b), Some((8, 5)));
        assert_eq!(told(q), Vec::<String>::new());
    }
}

#[test]
fn what_arrived_before_an_edit_was_sent_is_not_written_over_by_it() {
    let mut p = room(2);
    let (a, b) = (shape(&mut p[0], "B2"), shape(&mut p[0], "B6"));
    p[0].run("review.newComment", json!({"cell": "C3", "text": "one", "author": "Ann"})).unwrap();
    p[0].run("formulas.defineName", json!({"name": "Rate", "refersTo": "=1"})).unwrap();
    exchange(&mut p);
    quiet(&mut p);
    let arrives_first = |p: &mut [Peer], theirs: &str, params: Json, mine: &str, my_params: Json| {
        p[0].run(theirs, params).unwrap();
        let update = p[0].take().expect("an update");
        p[1].link.import(&update).expect("import");
        p[1].run(mine, my_params).unwrap();
    };
    arrives_first(&mut p, "object.move", json!({"kind": "shape", "id": a, "at": "D4"}), "object.move", json!({"kind": "shape", "id": b, "at": "F9"}));
    arrives_first(&mut p, "review.resolveComment", json!({"cell": "C3"}), "review.newComment", json!({"cell": "E5", "text": "two", "author": "Bo"}));
    arrives_first(
        &mut p,
        "formulas.defineName",
        json!({"name": "Rate", "refersTo": "=2"}),
        "formulas.defineName",
        json!({"name": "Top", "refersTo": "=3"}),
    );
    exchange(&mut p);
    same(&p);
    for q in &p {
        assert_eq!(shape_at(q, a), Some((3, 3)), "the move that arrived first stays");
        assert_eq!(shape_at(q, b), Some((8, 5)));
        let comments = &q.wb().sheet(0).expect("a sheet").comments;
        assert!(comments.get(&CellRef::parse("C3").expect("a cell")).is_some_and(|c| c.resolved), "the thread stays resolved");
        assert!(comments.contains_key(&CellRef::parse("E5").expect("a cell")));
        let rate = q.wb().names.iter().find(|n| n.name == "Rate").map(|n| n.formula.clone());
        assert_eq!(rate.as_deref(), Some("2"), "the name keeps its new definition");
        assert!(q.wb().names.iter().any(|n| n.name == "Top"));
    }
}

#[test]
fn one_shape_moved_at_once_keeps_one_place_and_tells_the_one_whose_move_lost() {
    let mut p = room(2);
    let a = shape(&mut p[0], "B2");
    exchange(&mut p);
    quiet(&mut p);
    moved(&mut p[0], a, "D4");
    moved(&mut p[1], a, "F9");
    exchange(&mut p);
    same(&p);
    let kept = shape_at(&p[0], a).expect("the shape");
    let loser = if kept == (3, 3) { 1 } else { 0 };
    assert_eq!(told(&mut p[loser]), vec![OBJECT_REPLACED.to_string()]);
    assert_eq!(told(&mut p[1 - loser]), Vec::<String>::new());
}

#[test]
fn a_move_lost_to_one_that_arrived_before_an_edit_was_sent_is_still_told() {
    let mut p = room(2);
    let a = shape(&mut p[0], "B2");
    exchange(&mut p);
    quiet(&mut p);
    for cell in ["A1", "A2", "A3"] {
        p[0].run("cell.set", json!({"cell": cell, "input": "1"})).unwrap();
    }
    moved(&mut p[0], a, "D4");
    moved(&mut p[1], a, "F9");
    let update = p[0].take().expect("an update");
    p[1].link.import(&update).expect("import");
    p[1].run("cell.set", json!({"cell": "C1", "input": "2"})).unwrap();
    exchange(&mut p);
    same(&p);
    assert_eq!(shape_at(&p[1], a), Some((3, 3)), "the later move wins");
    assert_eq!(told(&mut p[1]), vec![OBJECT_REPLACED.to_string()]);
    assert_eq!(told(&mut p[0]), Vec::<String>::new());
}

#[test]
fn a_move_made_after_seeing_anothers_tells_no_one() {
    let mut p = room(2);
    let a = shape(&mut p[0], "B2");
    exchange(&mut p);
    moved(&mut p[0], a, "D4");
    exchange(&mut p);
    moved(&mut p[1], a, "F9");
    exchange(&mut p);
    quiet(&mut p);
    moved(&mut p[0], a, "C3");
    exchange(&mut p);
    same(&p);
    for q in &mut p {
        assert_eq!(shape_at(q, a), Some((2, 2)));
        assert_eq!(told(q), Vec::<String>::new());
    }
}

#[test]
fn the_same_move_made_at_once_tells_no_one() {
    let mut p = room(2);
    let a = shape(&mut p[0], "B2");
    exchange(&mut p);
    quiet(&mut p);
    moved(&mut p[0], a, "D4");
    moved(&mut p[1], a, "D4");
    exchange(&mut p);
    same(&p);
    for q in &mut p {
        assert_eq!(told(q), Vec::<String>::new());
    }
}

#[test]
fn an_unseen_move_sent_with_later_work_that_saw_the_other_still_tells() {
    let mut p = room(2);
    let a = shape(&mut p[0], "B2");
    exchange(&mut p);
    quiet(&mut p);
    moved(&mut p[0], a, "D4");
    let first = p[0].take().expect("an update");
    moved(&mut p[1], a, "F9");
    p[1].receive(&first);
    p[1].run("cell.set", json!({"cell": "H20", "input": "later"})).unwrap();
    let second = p[1].take().expect("an update");
    p[0].receive(&second);
    same(&p);
    let messages = told(&mut p[0]).len() + told(&mut p[1]).len();
    assert_eq!(messages, 1, "exactly the session whose move lost is told");
}

#[test]
fn objects_added_at_once_are_both_kept_with_ids_every_session_agrees_on() {
    let mut p = room(3);
    p[0].run("range.setValues", json!({"range": "H1", "values": [["k", "v"], ["a", 1], ["b", 2]]})).unwrap();
    exchange(&mut p);
    let a = shape(&mut p[0], "B2");
    let b = shape(&mut p[1], "D2");
    p[2].run("insert.table", json!({"range": "A10:B12", "header": true})).unwrap();
    p[0].run("insert.table", json!({"range": "D10:E12", "header": true})).unwrap();
    for (q, at) in [(1, "Sheet1!D20"), (2, "Sheet1!L20")] {
        p[q].run("insert.pivotTable", json!({"source": "Sheet1!$H$1:$I$3", "destination": at, "rows": ["k"], "values": ["v"]})).unwrap();
    }
    assert_eq!(a, b, "both took the next id");
    exchange(&mut p);
    settle(&mut p);
    same(&p);
    for q in &p {
        let s = q.wb().sheet(0).expect("a sheet");
        assert_eq!(s.shapes.len(), 2);
        assert_eq!(s.tables.len(), 2);
        assert_eq!(s.pivots.len(), 2);
        assert_ne!(s.pivots[0].id, s.pivots[1].id, "every pivot has an id of its own");
        let mut ids: Vec<u32> = s.shapes.iter().map(|o| o.id).chain(s.tables.iter().map(|t| t.id)).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), 4, "every object has an id of its own");
        assert_ne!(s.tables[0].name.to_lowercase(), s.tables[1].name.to_lowercase(), "every table has a name of its own");
    }
}

#[test]
fn an_id_given_to_an_object_added_at_once_stays_when_the_one_that_kept_it_goes() {
    let mut p = room(2);
    let a = shape(&mut p[0], "B2");
    shape(&mut p[1], "D2");
    exchange(&mut p);
    let ids = |q: &Peer| q.wb().sheet(0).map(|s| s.shapes.iter().map(|o| (o.anchor.cell.col, o.id)).collect::<Vec<_>>()).unwrap_or_default();
    let (kept, given): (Vec<_>, Vec<_>) = ids(&p[0]).into_iter().partition(|(_, id)| *id == a);
    assert_eq!((kept.len(), given.len()), (1, 1), "one shape kept the id and one was given another");
    p[0].run("object.delete", json!({"kind": "shape", "id": a})).unwrap();
    exchange(&mut p);
    settle(&mut p);
    same(&p);
    for q in &p {
        assert_eq!(ids(q), given, "the shape left keeps the id it was given");
    }
}

#[test]
fn a_session_that_only_reads_gives_objects_the_ids_the_document_does() {
    let mut p = room(4);
    let doc = p[3].doc;
    p[3].s.collab_set_read_only(doc, true);
    shape(&mut p[0], "B2");
    shape(&mut p[1], "D2");
    let (a, b) = (p[0].take().expect("an update"), p[1].take().expect("an update"));
    p[2].receive(&a);
    p[2].run("insert.table", json!({"range": "A10:B12", "header": true})).unwrap();
    let t = p[2].take().expect("an update");
    for update in [&a, &b, &t] {
        p[3].receive(update);
    }
    p[0].receive(&b);
    p[0].receive(&t);
    p[1].receive(&a);
    p[1].receive(&t);
    p[2].receive(&b);
    settle(&mut p);
    same(&p);
    let s = p[3].wb().sheet(0).expect("a sheet");
    let mut ids: Vec<u32> = s.shapes.iter().map(|o| o.id).chain(s.tables.iter().map(|o| o.id)).collect();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), 3, "every object has an id of its own");
}

#[test]
fn bringing_a_shape_to_the_front_reaches_every_session() {
    let mut p = room(2);
    let (a, _b, _c) = (shape(&mut p[0], "B2"), shape(&mut p[0], "B4"), shape(&mut p[0], "B6"));
    exchange(&mut p);
    p[1].run("arrange.bringForward", json!({"kind": "shape", "id": a, "toFront": true})).unwrap();
    p[0].run("insert.shape", json!({"kind": "rectangle", "at": "D9", "width": 10, "height": 10})).unwrap();
    exchange(&mut p);
    same(&p);
    let order = |q: &Peer| q.wb().sheet(0).map(|s| s.shapes.iter().map(|o| o.id).collect::<Vec<_>>()).unwrap_or_default();
    assert_eq!(order(&p[0]), order(&p[1]));
    assert_eq!(order(&p[0]).len(), 4);
    assert!(order(&p[0]).iter().position(|id| *id == a) > Some(0), "the shape left the back");
}

#[test]
fn a_comment_and_a_link_follow_their_cells_when_rows_go_in_at_once() {
    let mut p = room(2);
    p[0].run("home.insertRows", json!({"rows": "2:3"})).unwrap();
    p[1].run("review.newComment", json!({"cell": "B5", "text": "check", "author": "Ann"})).unwrap();
    p[1].run("insert.link", json!({"cell": "C6", "target": "https://example.org/a"})).unwrap();
    exchange(&mut p);
    same(&p);
    for q in &p {
        let s = q.wb().sheet(0).expect("a sheet");
        assert!(s.comments.contains_key(&CellRef::parse("B7").expect("a cell")), "{:?}", s.comments.keys().collect::<Vec<_>>());
        assert!(s.hyperlinks.contains_key(&CellRef::parse("C8").expect("a cell")));
    }
}

#[test]
fn a_comment_on_a_row_deleted_at_once_goes_with_it() {
    let mut p = room(2);
    p[0].run("home.deleteRows", json!({"rows": "5"})).unwrap();
    p[1].run("review.newComment", json!({"cell": "B5", "text": "gone", "author": "Ann"})).unwrap();
    exchange(&mut p);
    same(&p);
    for q in &p {
        assert!(q.wb().sheet(0).expect("a sheet").comments.is_empty());
    }
}

#[test]
fn a_name_scoped_to_a_sheet_keeps_its_sheet_when_sheets_move_at_once() {
    let mut p = room(2);
    p[0].run("home.insertSheet", json!({"name": "Data", "before": 1})).unwrap();
    exchange(&mut p);
    p[0].run("formulas.defineName", json!({"name": "Rate", "refersTo": "=Data!$A$1", "scope": "Data"})).unwrap();
    p[1].run("sheet.move", json!({"sheet": 1, "to": 0})).unwrap();
    exchange(&mut p);
    same(&p);
    for q in &p {
        let wb = q.wb();
        let rate = wb.names.iter().find(|n| n.name == "Rate").expect("the name");
        assert_eq!(rate.scope.and_then(|i| wb.sheets.get(i)).map(|s| s.name.as_str()), Some("Data"));
    }
}

#[test]
fn a_name_reads_as_a_lost_reference_when_every_sheet_is_deleted_at_once() {
    let mut p = room(1);
    p[0].run("home.insertSheet", json!({})).unwrap();
    p[0].take();
    let late = Peer::join(&p[0].snapshot());
    p.push(late);
    let kept = p[0].wb().sheets[1].name.clone();
    for (peer, sheet) in p.iter_mut().zip([0, 1]) {
        peer.run("sheet.activate", json!({"sheet": sheet})).unwrap();
        peer.run("home.deleteSheet", json!({})).unwrap();
    }
    p[0].run("formulas.defineName", json!({"name": "Spot", "refersTo": format!("={kept}!$A$5")})).unwrap();
    exchange(&mut p);
    let formula = |q: &Peer| q.wb().names.iter().find(|n| n.name == "Spot").map(|n| n.formula.clone());
    assert_eq!(formula(&p[0]).as_deref(), Some("#REF!"));
    assert_eq!(formula(&p[1]).as_deref(), Some("#REF!"));
    p[0].run("home.insertRows", json!({"rows": "1"})).unwrap();
    exchange(&mut p);
    assert_eq!(formula(&p[1]).as_deref(), Some("#REF!"));
    same(&p);
}

#[test]
fn one_name_defined_at_once_keeps_one_definition_and_tells_the_other() {
    let mut p = room(2);
    quiet(&mut p);
    p[0].run("formulas.defineName", json!({"name": "Rate", "refersTo": "=1"})).unwrap();
    p[1].run("formulas.defineName", json!({"name": "rate", "refersTo": "=2"})).unwrap();
    exchange(&mut p);
    same(&p);
    assert_eq!(p[0].wb().names.iter().filter(|n| n.name.eq_ignore_ascii_case("rate")).count(), 1);
    let messages: Vec<String> = told(&mut p[0]).into_iter().chain(told(&mut p[1])).collect();
    assert_eq!(messages, vec![NAME_REPLACED.to_string()]);
}

#[test]
fn rules_and_validations_added_at_once_are_all_kept() {
    let mut p = room(2);
    let rule = json!({"type": "cellIs", "operator": "greater", "value": "5", "preset": "lightRedFill"});
    p[0].run("home.conditionalFormat", json!({"range": "A1:A3", "rule": rule})).unwrap();
    p[1].run("home.conditionalFormat", json!({"range": "C1:C3", "rule": rule})).unwrap();
    p[0].run("data.validation", json!({"range": "E1:E3", "type": "whole", "operator": "greater", "formula1": "0"})).unwrap();
    p[1].run("data.validation", json!({"range": "G1:G3", "type": "whole", "operator": "greater", "formula1": "0"})).unwrap();
    exchange(&mut p);
    same(&p);
    let s = p[0].wb().sheet(0).expect("a sheet");
    assert_eq!(s.cond_formats.len(), 2);
    assert_eq!(s.validations.len(), 2);
}

#[test]
fn a_sheet_setting_changed_at_once_keeps_one_value_and_tells_the_other() {
    let mut p = room(2);
    quiet(&mut p);
    p[0].run("sheet.tabColor", json!({"color": "#FF0000"})).unwrap();
    p[1].run("sheet.tabColor", json!({"color": "#00B050"})).unwrap();
    exchange(&mut p);
    same(&p);
    let messages: Vec<String> = told(&mut p[0]).into_iter().chain(told(&mut p[1])).collect();
    assert_eq!(messages, vec![SETTING_REPLACED.to_string()]);
}

#[test]
fn styles_are_named_by_content_so_the_same_format_made_twice_is_one_style() {
    let mut p = room(2);
    p[0].run("home.bold", json!({"range": "A1"})).unwrap();
    p[1].run("home.bold", json!({"range": "C3"})).unwrap();
    p[1].run("home.fillColor", json!({"range": "D4", "color": "#FF0000"})).unwrap();
    exchange(&mut p);
    same(&p);
    let styles = p[0].link.doc().get_map("styles");
    assert_eq!(styles.len(), 2, "bold once, the fill once");
}

#[test]
fn a_rule_added_while_rows_go_in_follows_them_and_says_nothing() {
    let mut p = room(2);
    quiet(&mut p);
    p[0].run("home.insertRows", json!({"rows": "1"})).unwrap();
    let rule = json!({"type": "cellIs", "operator": "greater", "value": "5", "preset": "lightRedFill"});
    p[1].run("home.conditionalFormat", json!({"range": "A5:A6", "rule": rule})).unwrap();
    exchange(&mut p);
    same(&p);
    let moved = RangeRef::parse("A6:A7").expect("a range");
    for q in &mut p {
        assert_eq!(q.wb().sheets[0].cond_formats[0].ranges, vec![moved]);
        assert!(!told(q).contains(&RANGES_MAY_BE_OFF.to_string()));
    }
}

#[test]
fn rows_inserted_after_a_rule_was_seen_say_nothing() {
    let mut p = room(2);
    let rule = json!({"type": "cellIs", "operator": "greater", "value": "5", "preset": "lightRedFill"});
    p[1].run("home.conditionalFormat", json!({"range": "A5:A6", "rule": rule})).unwrap();
    exchange(&mut p);
    quiet(&mut p);
    p[0].run("home.insertRows", json!({"rows": "1"})).unwrap();
    exchange(&mut p);
    same(&p);
    for q in &mut p {
        assert_eq!(told(q), Vec::<String>::new());
    }
}

#[test]
fn a_sheet_setting_that_arrives_after_the_rows_tells_as_one_before_them_does() {
    for setting_first in [true, false] {
        let mut p = room(3);
        shape(&mut p[0], "B5");
        exchange(&mut p);
        quiet(&mut p);
        p[1].run("home.insertRows", json!({"rows": "1"})).unwrap();
        p[2].run("sheet.tabColor", json!({"color": "#FF0000"})).unwrap();
        let mut updates = [p[1].take().expect("the rows"), p[2].take().expect("the setting")];
        if setting_first {
            updates.reverse();
        }
        for u in &updates {
            p[0].receive(u);
        }
        assert_eq!(told(&mut p[0]), vec![RANGES_MAY_BE_OFF.to_string()], "setting first: {setting_first}");
    }
}

fn rule(range: &str, formula: &str) -> Json {
    json!({"range": range, "rule": {"type": "expression", "formula": formula, "preset": "greenFill"}})
}

fn rules(p: &Peer) -> Vec<(String, String)> {
    let s = p.wb().sheet(0).expect("a sheet");
    let of = |r: &[RangeRef], f: Vec<&String>| (r.iter().map(RangeRef::a1).collect::<Vec<_>>().join(","), f[0].clone());
    s.cond_formats.iter().map(|c| of(&c.ranges, c.rule.formulas())).chain(s.validations.iter().map(|v| of(&v.ranges, v.formulas()))).collect()
}

#[test]
fn a_rule_whose_first_lines_go_at_once_starts_at_the_first_line_left() {
    let mut p = room(2);
    p[0].run("home.conditionalFormat", rule("A2:D10", "=$A2>5")).unwrap();
    p[0].run("data.validation", json!({"range": "B2:B10", "type": "custom", "formula1": "=B2>0"})).unwrap();
    exchange(&mut p);
    quiet(&mut p);
    p[0].run("home.deleteRows", json!({"rows": "2"})).unwrap();
    p[1].run("home.deleteRows", json!({"rows": "3"})).unwrap();
    exchange(&mut p);
    same(&p);
    let want = |a: &str, b: &str| vec![(a.to_string(), "$A2>5".to_string()), (b.to_string(), "B2>0".to_string())];
    assert_eq!(rules(&p[0]), want("A2:D8", "B2:B8"));
    for q in &mut p {
        assert_eq!(told(q), Vec::<String>::new());
    }
    p[0].run("edit.undo", json!({})).unwrap();
    exchange(&mut p);
    same(&p);
    assert_eq!(rules(&p[1]), want("A2:D9", "B2:B9"));
}

#[test]
fn a_rule_added_while_its_first_line_goes_starts_at_the_first_line_left() {
    for (range, formula, delete, want) in [
        ("A2:D10", "=$A2>5", ("home.deleteRows", json!({"rows": "2"})), ("A2:D9", "$A2>5")),
        ("B1:F1", "=B$1>0", ("home.deleteColumns", json!({"cols": "B"})), ("B1:E1", "B$1>0")),
        ("A2:D10", "=SUM($A2:$D2)>$F$1", ("home.deleteRows", json!({"rows": "2"})), ("A2:D9", "SUM($A2:$D2)>$F$1")),
    ] {
        let mut p = room(2);
        p[0].run("home.conditionalFormat", rule(range, formula)).unwrap();
        p[1].run(delete.0, delete.1).unwrap();
        exchange(&mut p);
        same(&p);
        assert_eq!(rules(&p[0]), vec![(want.0.to_string(), want.1.to_string())]);
    }
}

#[test]
fn a_rule_that_reads_another_line_says_so_when_it_starts_elsewhere() {
    let mut p = room(2);
    quiet(&mut p);
    p[0].run("home.conditionalFormat", rule("A3:A9", "=$A3>$A2")).unwrap();
    p[1].run("home.deleteRows", json!({"rows": "3"})).unwrap();
    exchange(&mut p);
    same(&p);
    assert_eq!(rules(&p[0]), vec![("A3:A8".to_string(), "$A3>$A2".to_string())]);
    assert!(p.iter_mut().any(|q| told(q).contains(&RANGES_MAY_BE_OFF.to_string())));
}

#[test]
fn merges_made_at_once_on_the_same_cells_keep_one_and_tell_the_other() {
    let merges = |p: &Peer| p.wb().sheets[0].merges.iter().map(RangeRef::a1).collect::<Vec<_>>();
    let mut p = room(2);
    quiet(&mut p);
    p[0].run("home.mergeCenter", json!({"range": "A1:B2"})).unwrap();
    p[1].run("home.mergeCenter", json!({"range": "B2:C3"})).unwrap();
    exchange(&mut p);
    same(&p);
    let left = merges(&p[0]);
    assert_eq!(left.len(), 1, "{left:?}");
    let loser = usize::from(left[0] == "A1:B2");
    assert_eq!(told(&mut p[loser]), vec![OBJECT_REPLACED.to_string()]);
    assert_eq!(told(&mut p[1 - loser]), Vec::<String>::new());
    p[0].run("home.unmergeCells", json!({"range": left[0]})).unwrap();
    exchange(&mut p);
    same(&p);
    assert_eq!(merges(&p[1]), Vec::<String>::new(), "the hidden one doesn't come back");
    assert_eq!(merges(&Peer::join(&p[0].snapshot())), Vec::<String>::new());

    for q in &mut p {
        q.run("home.mergeCenter", json!({"range": "E1:F2"})).unwrap();
    }
    exchange(&mut p);
    same(&p);
    assert_eq!(merges(&p[0]), ["E1:F2"]);
    for q in &mut p {
        assert_eq!(told(q), Vec::<String>::new());
    }
}

#[test]
fn a_merge_left_with_one_cell_does_not_grow_back_over_an_inserted_line() {
    let merges = |p: &Peer| p.wb().sheets[0].merges.iter().map(RangeRef::a1).collect::<Vec<_>>();
    let none = Vec::<String>::new();
    let alike = |p: &[Peer], want: &[String]| {
        same(p);
        assert_eq!(merges(&p[0]), want);
        assert_eq!(merges(&Peer::join(&p[0].snapshot())), want);
    };
    for (range, delete, insert, lines) in [
        ("A2:A3", "home.deleteRows", "home.insertRows", json!({"rows": "3"})),
        ("A2:B2", "home.deleteColumns", "home.insertColumns", json!({"cols": "B"})),
    ] {
        let mut p = room(2);
        p[0].run("home.mergeCenter", json!({"range": range})).unwrap();
        exchange(&mut p);
        p[0].run(delete, lines.clone()).unwrap();
        exchange(&mut p);
        alike(&p, &none);
        p[0].run(insert, lines.clone()).unwrap();
        exchange(&mut p);
        alike(&p, &none);
        for want in [&none[..], &[range.to_string()]] {
            p[0].run("edit.undo", json!({})).unwrap();
            exchange(&mut p);
            alike(&p, want);
        }
        // The other person inserts the line.
        p[0].run(delete, lines.clone()).unwrap();
        exchange(&mut p);
        p[1].run(insert, lines).unwrap();
        exchange(&mut p);
        alike(&p, &none);
    }

    // Two people leave it with one cell between them, so neither saw it go.
    let mut p = room(2);
    p[0].run("home.mergeCenter", json!({"range": "A2:A4"})).unwrap();
    exchange(&mut p);
    p[0].run("home.deleteRows", json!({"rows": "3"})).unwrap();
    p[1].run("home.deleteRows", json!({"rows": "4"})).unwrap();
    exchange(&mut p);
    alike(&p, &none);
    p[0].run("home.insertRows", json!({"rows": "3"})).unwrap();
    exchange(&mut p);
    alike(&p, &none);
}

#[test]
fn a_text_that_starts_with_the_mark_reads_back_as_typed() {
    let mut p = room(2);
    let text = "\u{1}f1|!c0,0,0|\u{1}";
    p[0].run("data.validation", json!({"range": "A1:A3", "type": "list", "formula1": text})).unwrap();
    exchange(&mut p);
    same(&p);
    assert_eq!(p[1].wb().sheets[0].validations[0].f1, p[0].wb().sheets[0].validations[0].f1);
    assert!(p[1].wb().sheets[0].validations[0].f1.contains('\u{1}'));
}

/// The first sheet's objects, and the key and block of a table among them.
fn table_block(p: &Peer) -> (LoroMap, String, Json) {
    let doc = p.link.doc().clone();
    let sheet = doc.get_movable_list("sheets").get(0).and_then(|v| v.into_value().ok()).and_then(|v| v.into_string().ok()).expect("a sheet");
    let map = doc.get_map(format!("objects:{}", *sheet));
    let mut found = None;
    map.for_each(|k, v| {
        if k.starts_with("tables/") {
            found = v.into_value().ok().and_then(|v| v.into_string().ok()).map(|v| (k.to_string(), v.to_string()));
        }
    });
    let (key, raw) = found.expect("a table");
    (map, key, serde_json::from_str(&raw[raw.find('{').expect("json")..]).unwrap())
}

#[test]
fn a_table_block_that_runs_past_the_sheet_is_not_filled_in() {
    let mut p = room(2);
    p[0].run("cell.set", json!({"cell": "A1", "input": "h"})).unwrap();
    p[0].run("insert.table", json!({"range": "A1:B3", "header": true})).unwrap();
    exchange(&mut p);
    let doc = p[1].link.doc().clone();
    let (map, key, mut block) = table_block(&p[1]);
    for (end, keys) in [(4_000_000_000u32, json!([])), (4_000_000_000, json!(["0"])), (100_000, json!([]))] {
        block["v"]["range"] = json!({"start": {"row": 0, "col": 0}, "end": {"row": 2, "col": end}});
        block["v"]["columns"] = Json::from(vec![json!({"name": "h", "totals": "None"}); keys.as_array().map_or(0, Vec::len)]);
        block["v"]["col_keys"] = keys;
        map.insert(&key, block.to_string()).unwrap();
        doc.commit();
        let update = p[1].link.take_local().expect("an update");
        let at = p[0].doc;
        let _ = p[0].s.collab_import(at, &update);
        let columns = p[0].wb().sheets[0].tables.first().map_or(0, |t| t.columns.len());
        assert!(columns <= 2, "{columns}");
    }
}

#[test]
fn an_entry_that_does_not_read_leaves_the_others_of_its_kind() {
    let mut p = room(2);
    p[0].run("home.conditionalFormat", rule("A1:A3", "=A1>4")).unwrap();
    p[0].run("formulas.defineName", json!({"name": "N", "refersTo": "=Sheet1!$A$1", "scope": "Workbook"})).unwrap();
    p[0].run("insert.table", json!({"range": "C1:D3", "header": true})).unwrap();
    exchange(&mut p);
    let doc = p[1].link.doc().clone();
    let (map, ..) = table_block(&p[1]);
    let part = json!({"v": {}, "z": 1.0}).to_string();
    for field in ["cond_formats", "merges", "images", "tables"] {
        map.insert(&format!("{field}/zz.1"), part.as_str()).unwrap();
    }
    doc.get_map("names").insert("zz", part.as_str()).unwrap();
    doc.commit();
    let update = p[1].link.take_local().expect("an update");
    p[0].receive(&update);
    for q in [&p[0], &Peer::join(&p[0].snapshot())] {
        let s = &q.wb().sheets[0];
        assert_eq!((s.cond_formats.len(), s.tables.len(), q.wb().names.len()), (1, 1, 1));
    }
    p[0].run("home.conditionalFormat", rule("B1:B3", "=B1>4")).unwrap();
    assert_eq!(Peer::join(&p[0].snapshot()).wb().sheets[0].cond_formats.len(), 2);
}

#[test]
#[expect(clippy::disallowed_methods, reason = "integration test never compiled for wasm")]
fn a_line_edit_under_thousands_of_ranges_kept_as_positions_does_not_stall() {
    let mut p = room(2);
    p[0].run("cell.set", json!({"cell": "A1", "input": "h"})).unwrap();
    p[0].run("insert.table", json!({"range": "A1:B3", "header": true})).unwrap();
    exchange(&mut p);
    let (map, _, mut block) = table_block(&p[1]);
    block["v"]["columns"] = json!([{"name": "h", "totals": "None"}]);
    block["v"]["col_keys"] = json!(["x"]);
    for i in 0..2000usize {
        block["v"]["id"] = json!(i + 10);
        block["v"]["name"] = json!(format!("T{i}"));
        block["v"]["range"] = json!({"start": {"row": 0, "col": 0}, "end": {"row": 2, "col": 31}});
        map.insert(&format!("tables/z.{i}"), block.to_string()).unwrap();
    }
    p[1].link.doc().commit();
    let update = p[1].link.take_local().expect("an update");
    p[0].s.collab_verify = false;
    p[0].receive(&update);
    assert_eq!(p[0].wb().sheets[0].tables.len(), 2001);
    let started = std::time::Instant::now();
    p[0].run("home.insertColumns", json!({"cols": "A"})).unwrap();
    assert!(started.elapsed().as_secs() < 20, "{:?}", started.elapsed());
}

#[test]
fn a_table_block_gets_columns_in_step_with_what_it_holds() {
    let mut p = room(2);
    p[0].run("cell.set", json!({"cell": "A1", "input": "h"})).unwrap();
    p[0].run("insert.table", json!({"range": "A1:B3", "header": true})).unwrap();
    exchange(&mut p);
    let (map, _, mut block) = table_block(&p[1]);
    block["v"]["columns"] = json!([{"name": "h", "totals": "None"}]);
    block["v"]["col_keys"] = json!(["x"]);
    for i in 0..60usize {
        let end = [20, 99, 1_000, 16_383][i % 4];
        block["v"]["id"] = json!(i + 10);
        block["v"]["range"] = json!({"start": {"row": 0, "col": 0}, "end": {"row": 2, "col": end}});
        map.insert(&format!("tables/z.{i}"), block.to_string()).unwrap();
    }
    p[1].link.doc().commit();
    let update = p[1].link.take_local().expect("an update");
    p[0].receive(&update);
    let filled = |q: &Peer| q.wb().sheets[0].tables.iter().map(|t| t.columns.len()).sum::<usize>();
    let few = 2 + 15 * 21 + 45;
    assert_eq!(filled(&p[0]), few);
    p[0].run("home.insertRows", json!({"rows": "9"})).unwrap();
    assert_eq!(filled(&p[0]), few);
    let late = Peer::join(&p[0].snapshot());
    assert_eq!(View::of(p[0].wb()).difference(&View::of(late.wb())), None);
}

#[test]
fn a_sort_while_someone_types_in_the_range_tells_them() {
    let mut p = room(2);
    p[0].run("range.setValues", json!({"range": "A1", "values": [[5], [3], [9], [1]]})).unwrap();
    exchange(&mut p);
    quiet(&mut p);
    p[0].run("data.sortAscending", json!({"range": "A1:A4"})).unwrap();
    p[1].run("cell.set", json!({"cell": "A2", "input": "7"})).unwrap();
    exchange(&mut p);
    same(&p);
    assert_eq!(told(&mut p[1]), vec![CELLS_MOVED.to_string()]);
    assert_eq!(told(&mut p[0]), Vec::<String>::new());
}

#[test]
fn an_edit_on_a_line_another_deletes_or_moves_at_once_tells_its_author() {
    for (command, params, typed) in [
        ("home.deleteRows", json!({"rows": "2"}), "B2"),
        ("home.deleteColumns", json!({"cols": "B"}), "B2"),
        ("sheet.moveColumns", json!({"cols": "B:B", "before": 4}), "B2"),
    ] {
        for typist_first in [true, false] {
            let mut p = room(3);
            p[0].run("range.setValues", json!({"range": "A1", "values": [[1, 2, 3], [4, 5, 6], [7, 8, 9]]})).unwrap();
            exchange(&mut p);
            quiet(&mut p);
            p[0].run(command, params.clone()).unwrap_or_else(|e| panic!("{command}: {e}"));
            p[1].run("cell.set", json!({"cell": typed, "input": "typed"})).unwrap();
            p[2].run("cell.set", json!({"cell": "D9", "input": "elsewhere"})).unwrap();
            let updates: Vec<Vec<u8>> = p.iter().map(|q| q.take().expect("an update")).collect();
            for (to, q) in p.iter_mut().enumerate() {
                let order = if typist_first { [1, 2, 0] } else { [0, 2, 1] };
                for from in order.into_iter().filter(|f| *f != to) {
                    q.receive(&updates[from]);
                }
            }
            same(&p);
            assert_eq!(told(&mut p[1]), vec![EDIT_GONE_WITH_LINE.to_string()], "{command}");
            assert_eq!(told(&mut p[0]), Vec::<String>::new(), "{command}");
            assert_eq!(told(&mut p[2]), Vec::<String>::new(), "{command}");
        }
    }
}

#[test]
fn a_line_deleted_after_its_edit_was_seen_or_by_its_editor_too_tells_no_one() {
    let mut p = room(2);
    p[1].run("cell.set", json!({"cell": "B2", "input": "typed"})).unwrap();
    exchange(&mut p);
    quiet(&mut p);
    p[0].run("home.deleteRows", json!({"rows": "2"})).unwrap();
    exchange(&mut p);
    p[1].run("cell.set", json!({"cell": "B5", "input": "typed"})).unwrap();
    p[1].run("home.deleteRows", json!({"rows": "5"})).unwrap();
    p[0].run("home.deleteRows", json!({"rows": "5"})).unwrap();
    exchange(&mut p);
    same(&p);
    for q in &mut p {
        assert_eq!(told(q), Vec::<String>::new());
    }
}

fn told_nothing(p: &mut [Peer], what: &str) {
    same(p);
    for (i, q) in p.iter_mut().enumerate() {
        assert_eq!(told(q), Vec::<String>::new(), "{what}: session {i}");
    }
}

#[test]
fn a_line_deleted_by_one_who_saw_the_edit_tells_no_one_whoever_inserted_it() {
    let mut p = room(3);
    p[0].run("home.insertRows", json!({"rows": "2"})).unwrap();
    exchange(&mut p);
    p[1].run("cell.set", json!({"cell": "B2", "input": "typed"})).unwrap();
    let typing = p[1].take().unwrap();
    p[2].receive(&typing);
    p[2].run("home.deleteRows", json!({"rows": "2"})).unwrap();
    let delete = p[2].take().unwrap();
    p[0].run("home.insertRows", json!({"rows": "7"})).unwrap();
    let insert = p[0].take().unwrap();
    p[1].receive(&delete);
    p[1].receive(&insert);
    p[0].receive(&typing);
    p[0].receive(&delete);
    p[2].receive(&insert);
    told_nothing(&mut p, "the inserter had not seen the edit, the deleter had");

    p[0].run("home.insertRows", json!({"rows": "9"})).unwrap();
    p[1].run("cell.set", json!({"cell": "B4", "input": "typed"})).unwrap();
    let typing = p[1].take().unwrap();
    p[0].receive(&typing);
    p[0].run("home.deleteRows", json!({"rows": "4"})).unwrap();
    let both = p[0].take().unwrap();
    p[1].receive(&both);
    p[2].receive(&typing);
    p[2].receive(&both);
    told_nothing(&mut p, "one update holds a line edit from before the typing and the delete after it");

    p[0].run("home.insertRows", json!({"rows": "2"})).unwrap();
    exchange(&mut p);
    p[1].run("cell.set", json!({"cell": "B2", "input": "typed"})).unwrap();
    p[1].run("home.deleteRows", json!({"rows": "2"})).unwrap();
    p[0].run("home.insertRows", json!({"rows": "7"})).unwrap();
    exchange(&mut p);
    told_nothing(&mut p, "the typist deleted the line");
}

#[test]
fn of_two_deletes_around_an_edit_only_the_one_that_took_its_line_counts() {
    for (first, second, lost) in [("7", "2", false), ("2", "6", true)] {
        let mut p = room(2);
        p[0].run("range.setValues", json!({"range": "A1", "values": [[1], [2], [3], [4], [5], [6], [7], [8]]})).unwrap();
        exchange(&mut p);
        p[1].run("cell.set", json!({"cell": "B2", "input": "typed"})).unwrap();
        let typing = p[1].take().unwrap();
        p[0].run("home.deleteRows", json!({"rows": first})).unwrap();
        p[0].receive(&typing);
        p[0].run("home.deleteRows", json!({"rows": second})).unwrap();
        exchange(&mut p);
        same(&p);
        let notice = if lost { vec![EDIT_GONE_WITH_LINE.to_string()] } else { Vec::new() };
        assert_eq!(told(&mut p[1]), notice, "row {first}, then row {second}");
        assert_eq!(told(&mut p[0]), Vec::<String>::new());
    }
}

#[test]
#[expect(clippy::disallowed_methods, reason = "integration test never compiled for wasm")]
fn many_replicas_in_the_history_do_not_stall_the_search_for_a_lost_edit() {
    let mut p = room(2);
    let crowd = gridcraft_engine::collab::loro::LoroDoc::new();
    crowd.import(&p[0].snapshot()).unwrap();
    for i in 0..8000u64 {
        crowd.set_peer_id(1_000_000 + i).unwrap();
        crowd.get_map("crowd").insert(&i.to_string(), true).unwrap();
        crowd.commit();
    }
    let crowd = crowd.export(gridcraft_engine::collab::loro::ExportMode::all_updates()).unwrap();
    p.iter_mut().for_each(|q| q.receive(&crowd));
    let rows: Vec<[u32; 1]> = (0..8000).map(|r| [r]).collect();
    p[1].run("range.setValues", json!({"range": "A1", "values": rows})).unwrap();
    let typing = p[1].take().unwrap();
    p[0].receive(&typing);
    p[0].run("home.deleteRows", json!({"rows": "1:8000"})).unwrap();
    let delete = p[0].take().unwrap();
    let start = std::time::Instant::now();
    p[1].receive(&delete);
    assert!(start.elapsed().as_secs() < 5, "the delete took {:?}", start.elapsed());
    assert_eq!(told(&mut p[1]), Vec::<String>::new());
}

#[test]
fn an_edit_sent_after_the_delete_came_in_unseen_still_tells() {
    let mut p = room(2);
    p[0].run("range.setValues", json!({"range": "A1", "values": [[1], [2], [3]]})).unwrap();
    exchange(&mut p);
    p[0].run("home.deleteRows", json!({"rows": "2"})).unwrap();
    p[1].link.import(&p[0].take().unwrap()).unwrap();
    p[1].run("cell.set", json!({"cell": "B2", "input": "typed"})).unwrap();
    exchange(&mut p);
    same(&p);
    assert_eq!(told(&mut p[1]), vec![EDIT_GONE_WITH_LINE.to_string()]);
    assert_eq!(told(&mut p[0]), Vec::<String>::new());
}

#[test]
fn cells_that_only_shifted_or_changed_format_are_no_lost_edits() {
    for (command, params) in [
        ("sheet.moveColumns", json!({"cols": "A:A", "before": 3})),
        ("home.insertColumns", json!({"cols": "A"})),
        ("home.bold", json!({"range": "A2"})),
    ] {
        let mut p = room(2);
        p[0].run("range.setValues", json!({"range": "A1", "values": [[1, 2], [3, "=A1"], [5, 6]]})).unwrap();
        exchange(&mut p);
        p[0].run(command, params).unwrap_or_else(|e| panic!("{command}: {e}"));
        p[1].run("home.deleteRows", json!({"rows": "2"})).unwrap();
        exchange(&mut p);
        same(&p);
        assert!(!told(&mut p[0]).contains(&EDIT_GONE_WITH_LINE.to_string()), "{command}");
    }
}

#[test]
fn a_picture_travels_as_its_hash_and_shows_once_its_bytes_arrive() {
    let mut p = room(2);
    let mut png = Vec::new();
    let img = image::RgbaImage::from_fn(64, 64, |x, y| image::Rgba([(x * 4) as u8, (y * 4) as u8, ((x + y) * 2) as u8, 255]));
    image::DynamicImage::ImageRgba8(img).write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png).expect("a png");
    p[0].run("insert.picture", json!({"base64": gridcraft_engine::io::base64_encode(&png), "at": "B2"})).unwrap();
    let media = p[0].link.take_media();
    let added = p[0].link.take_local().expect("an update");
    assert_eq!(media.len(), 1, "the picture's bytes go to the media store");
    let (hash, bytes) = media[0].clone();
    assert_eq!(*bytes, png);
    assert!(!added.windows(png.len()).any(|w| w == png.as_slice()), "the update holds no picture");
    assert!(added.len() < png.len(), "{} bytes of update for {} of picture", added.len(), png.len());

    p[1].receive(&added);
    let data = |q: &Peer| q.wb().sheet(0).and_then(|s| s.images.first()).map(|i| i.data.to_vec()).unwrap_or_default();
    assert_ne!(data(&p[1]), png, "no bytes yet");
    assert_eq!(p[1].link.missing_media(), vec![hash.clone()]);
    let id = p[1].wb().sheet(0).and_then(|s| s.images.first()).map(|i| i.id).expect("the picture");
    p[1].run("object.move", json!({"kind": "image", "id": id, "at": "F8"})).unwrap();
    let moved = p[1].link.take_local().expect("an update");
    assert!(moved.len() < 600, "the move sent {} bytes", moved.len());
    p[0].receive(&moved);
    assert_eq!(data(&p[0]), png, "a move made before the bytes arrived keeps the picture");

    assert!(!p[1].link.put_media(&hash, vec![1, 2, 3]), "other bytes are refused");
    assert!(p[1].link.put_media(&hash, png.clone()));
    p[1].s.collab_sync();
    p[1].check("media");
    assert_eq!(data(&p[1]), png);
    assert!(p[1].link.missing_media().is_empty());
    same(&p);
    let at = p[0].wb().sheet(0).and_then(|s| s.images.first()).map(|i| (i.anchor.cell.row, i.anchor.cell.col));
    assert_eq!(at, Some((7, 5)));
}

#[test]
fn copies_of_a_picture_hold_its_bytes_once_however_the_sheet_is_read() {
    let png: Vec<u8> = [0x89, b'P', b'N', b'G'].into_iter().chain((0..4000u32).map(|i| (i * 7) as u8)).collect();
    let mut p = room(2);
    p[0].run("insert.picture", json!({"base64": gridcraft_engine::io::base64_encode(&png), "at": "B2"})).unwrap();
    let (hash, _) = p[0].link.take_media().remove(0);
    exchange(&mut p);
    let sheet =
        p[1].link.doc().get_movable_list("sheets").get(0).and_then(|v| v.into_value().ok()).and_then(|v| v.into_string().ok()).unwrap().to_string();
    let map = p[1].link.doc().get_map(&*format!("objects:{sheet}"));
    let mut text = String::new();
    map.for_each(|_, v| text = v.into_value().unwrap().into_string().unwrap().to_string());
    let mut block: Json = serde_json::from_str(&text[text.find('{').unwrap()..]).unwrap();
    for i in 0..5 {
        block["v"]["id"] = json!(i + 100);
        map.insert(&format!("images/z.{i}"), block.to_string()).unwrap();
    }
    p[1].link.doc().commit();
    exchange(&mut p);
    let shared = |q: &Peer| {
        let images = &q.wb().sheets[0].images;
        assert_eq!(images.len(), 6);
        assert!(images.iter().skip(1).all(|i| *i.data == png && std::sync::Arc::ptr_eq(&i.data, &images[1].data)));
    };
    shared(&p[0]);
    p[0].run("home.insertRows", json!({"rows": "1"})).unwrap();
    assert!(p[1].link.put_media(&hash, png.clone()));
    let rows = p[0].take().unwrap();
    p[1].receive(&rows);
    shared(&p[0]);
    shared(&p[1]);
    p[1].run("home.insertSheet", json!({})).unwrap();
    exchange(&mut p);
    shared(&p[0]);
    shared(&p[1]);
    assert!(p[0].link.take_media().is_empty() && p[1].link.take_media().is_empty(), "the store has the picture");
    same(&p);
}

#[test]
fn a_picture_that_waits_gets_its_bytes_when_the_same_one_is_inserted_here() {
    let png: Vec<u8> = [0x89, b'P', b'N', b'G'].into_iter().chain((0..500u32).map(|i| (i * 11) as u8)).collect();
    let insert = |at: &str| json!({"base64": gridcraft_engine::io::base64_encode(&png), "at": at});
    let mut p = room(2);
    p[0].run("insert.picture", insert("B2")).unwrap();
    p[0].link.take_media();
    let update = p[0].link.take_local().expect("an update");
    let doc = p[1].doc;
    p[1].s.collab_import(doc, &update).unwrap();
    assert_eq!(p[1].link.missing_media().len(), 1);
    p[1].run("insert.picture", insert("F2")).unwrap();
    p[1].s.collab_sync();
    p[1].check("the same picture");
    assert!(p[1].link.missing_media().is_empty());
    let images = &p[1].wb().sheets[0].images;
    assert_eq!(images.len(), 2);
    assert!(images.iter().all(|i| *i.data == png), "the waiting copy has its bytes");
}

#[test]
fn every_kind_of_object_reaches_a_session_that_joins_later() {
    let mut p = room(1);
    p[0].run("range.setValues", json!({"range": "A1", "values": [[1, 2], [3, 4], [5, 6]]})).unwrap();
    p[0].run("insert.chart", json!({"range": "A1:B3", "at": "D2", "type": "column"})).unwrap();
    shape(&mut p[0], "H2");
    p[0].run("insert.table", json!({"range": "A10:B12", "header": true})).unwrap();
    p[0].run("review.newComment", json!({"cell": "A1", "text": "c", "author": "Ann"})).unwrap();
    p[0].run("insert.link", json!({"cell": "B1", "target": "https://example.org/b"})).unwrap();
    p[0].run("formulas.defineName", json!({"name": "Top", "refersTo": "=Sheet1!$A$1"})).unwrap();
    p[0].run("data.validation", json!({"range": "C1:C3", "type": "whole", "operator": "greater", "formula1": "0"})).unwrap();
    p[0].take();
    let late = Peer::join(&p[0].snapshot());
    p.push(late);
    same(&p);
    let s = p[1].wb().sheet(0).expect("a sheet");
    let counts = (s.charts.len(), s.shapes.len(), s.tables.len(), s.comments.len(), s.hyperlinks.len(), s.validations.len());
    assert_eq!(counts, (1, 1, 1, 1, 1, 1));
    assert!(p[1].wb().names.iter().any(|n| n.name == "Top"));
    let objects = p[1].link.doc().get_map(&*format!("objects:{}", p[1].s.collab_presence(p[1].doc).map(|x| x.sheet).unwrap_or_default()));
    assert!(objects.len() >= 4, "charts, shapes, tables and validations are blocks of their own");
}

fn hidden_rows(p: &Peer) -> Vec<u32> {
    p.wb().sheet(0).expect("a sheet").rows.iter().filter(|(_, r)| r.hidden).map(|(i, _)| *i).collect()
}

#[test]
fn a_sort_that_reapplies_a_filter_shows_everyone_the_same_rows_and_undo_puts_them_back() {
    let mut p = room(2);
    p[0].run("range.setValues", json!({"range": "A1", "values": [["n"], [5], [3], [9], [1]]})).unwrap();
    p[0].run("selection.set", json!({"range": "A1:A5"})).unwrap();
    p[0].run("data.filterBy", json!({"column": "A", "values": ["5", "9"]})).unwrap();
    exchange(&mut p);
    same(&p);
    for q in &p {
        assert_eq!(hidden_rows(q), vec![2, 4]);
    }
    p[0].run("data.sortAscending", json!({"range": "A1:A5", "header": true})).unwrap();
    p[1].run("cell.set", json!({"cell": "C9", "input": "mine"})).unwrap();
    exchange(&mut p);
    same(&p);
    for q in &p {
        assert_eq!(hidden_rows(q), vec![1, 2], "1 and 3 sorted to the top and stay filtered out");
        assert_eq!(q.value(0, "C9"), gridcraft_engine::core::Value::from("mine"));
    }
    p[0].run("edit.undo", json!({})).unwrap();
    exchange(&mut p);
    same(&p);
    for q in &p {
        assert_eq!(hidden_rows(q), vec![2, 4]);
        assert_eq!(q.value(0, "C9"), gridcraft_engine::core::Value::from("mine"), "undo leaves what someone else typed");
    }
}

#[test]
fn a_plain_paste_takes_the_notes_under_it_away_for_everyone_and_undo_brings_them_back() {
    let mut p = room(2);
    let noted = |q: &Peer| q.wb().sheet(0).expect("a sheet").comments.contains_key(&CellRef::parse("C3").expect("a cell"));
    p[1].run("review.newComment", json!({"cell": "C3", "text": "theirs", "author": "Bo"})).unwrap();
    p[0].run("cell.set", json!({"cell": "A1", "input": "1"})).unwrap();
    exchange(&mut p);
    p[0].run("edit.copy", json!({"range": "A1"})).unwrap();
    p[0].run("edit.paste", json!({"at": "C3"})).unwrap();
    exchange(&mut p);
    same(&p);
    assert!(!noted(&p[0]) && !noted(&p[1]));
    p[0].run("edit.undo", json!({})).unwrap();
    exchange(&mut p);
    same(&p);
    assert!(noted(&p[0]) && noted(&p[1]));
}
