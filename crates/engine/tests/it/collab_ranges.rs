//! Ranges kept inside objects while lines move: one session adds or changes an object whose JSON
//! holds A1 ranges while another inserts or deletes rows and columns at the same time. Every
//! session must end where a single session does that makes the object edit and then the line edit.
//! `GRIDCRAFT_COLLAB_RANGE_SEEDS` sets how many seeds run, `GRIDCRAFT_COLLAB_RANGE_BASE` the first of
//! them (to split a long run over processes), `GRIDCRAFT_COLLAB_RANGE_SEED` runs one.

use gridcraft_engine::Session;
use gridcraft_engine::collab::View;
use serde_json::{Value as Json, json};

use super::collab_converge::{Rng, env};
use super::collab_room::{Peer, settle};

fn area(rng: &mut Rng) -> String {
    let row = 2 + rng.below(9);
    let col = rng.below(3);
    let (c1, c2) = (["A", "B", "C"][col], ["B", "C", "D", "E"][col + rng.below(4 - col)]);
    format!("{c1}{row}:{c2}{}", row + rng.below(4))
}

fn at(rng: &mut Rng) -> String {
    format!("{}{}", ["A", "B", "C", "D", "F", "G"][rng.below(6)], 1 + rng.below(12))
}

fn absolute(rng: &mut Rng) -> String {
    format!("${}${}", ["A", "B", "C", "D"][rng.below(4)], 1 + rng.below(12))
}

/// The first cell of a rule's range as its formulas name it: `C4`, `$C4` or `C$4`.
fn first_cell(rng: &mut Rng, area: &str) -> String {
    let cell = area.split(':').next().unwrap_or(area);
    let (col, row) = cell.split_at(1);
    match rng.below(3) {
        0 => cell.to_string(),
        1 => format!("${col}{row}"),
        _ => format!("{col}${row}"),
    }
}

fn object(rng: &mut Rng, name: &str) -> (&'static str, Json) {
    match rng.below(10) {
        0 => ("insert.chart", json!({"range": area(rng), "at": at(rng), "type": rng.pick(&["column", "line", "pie"])})),
        1 => ("insert.table", json!({"range": area(rng), "header": true})),
        2 => (
            "home.conditionalFormat",
            json!({"range": area(rng), "rule": {"type": "cellIs", "operator": "greater", "value": format!("{}", rng.below(9)), "preset": "lightRedFill"}}),
        ),
        3 => {
            let area = area(rng);
            let of = if rng.below(4) == 0 { absolute(rng) } else { first_cell(rng, &area) };
            (
                "home.conditionalFormat",
                json!({"range": area, "rule": {"type": "expression", "formula": format!("={of}>{}", rng.below(9)), "preset": "greenFill"}}),
            )
        }
        4 if rng.below(2) == 0 => {
            let area = area(rng);
            let of = first_cell(rng, &area);
            ("data.validation", json!({"range": area, "type": "custom", "formula1": format!("={of}>0")}))
        }
        4 => ("data.validation", json!({"range": area(rng), "type": "whole", "operator": "greater", "formula1": format!("{}", rng.below(9))})),
        5 => ("formulas.defineName", json!({"name": name, "refersTo": format!("=Sheet1!{}", area(rng)), "scope": "Workbook"})),
        6 => ("home.mergeCenter", json!({"range": area(rng)})),
        7 => ("insert.shape", json!({"kind": "rectangle", "at": at(rng), "width": 72, "height": 24, "text": "a"})),
        8 => ("insert.sparkline", json!({"range": area(rng), "location": at(rng), "type": "line"})),
        _ => ("insert.link", json!({"cell": at(rng), "target": "Sheet1!B9"})),
    }
}

fn lines(rng: &mut Rng) -> (&'static str, Json) {
    let count = 1 + rng.below(3);
    let first = 1 + rng.below(12);
    let col = |i: usize| ["A", "B", "C", "D", "E", "F", "G"][i];
    let c = rng.below(5);
    match rng.below(4) {
        0 => ("home.insertRows", json!({"rows": format!("{first}:{}", first + count - 1)})),
        1 => ("home.deleteRows", json!({"rows": format!("{first}:{}", first + count - 1)})),
        2 => ("home.insertColumns", json!({"cols": format!("{}:{}", col(c), col(c + count - 1))})),
        _ => ("home.deleteColumns", json!({"cols": format!("{}:{}", col(c), col(c + count - 1))})),
    }
}

fn setup(rng: &mut Rng) -> Vec<(&'static str, Json)> {
    let mut out = Vec::new();
    for row in 1..=12 {
        let at = format!("A{row}");
        out.push(("cell.set", json!({"cell": at, "input": format!("{}", rng.below(20))})));
        out.push(("cell.set", json!({"cell": format!("B{row}"), "input": format!("{}", rng.below(20))})));
    }
    for _ in 0..rng.below(3) {
        out.push(object(rng, "Base"));
    }
    out
}

/// Strips the number from `ColumnN`: the engine numbers the columns added to a table in edit order.
fn names(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(i) = rest.find("Column") {
        out.push_str(&rest[..i + 6]);
        rest = rest[i + 6..].trim_start_matches(|c: char| c.is_ascii_digit());
    }
    out + rest
}

/// Whether only the size of an object that sizes with its cells differs, which stays
/// last-writer-wins, or the number of a `ColumnN`.
fn only_extent(difference: &str) -> bool {
    let strip = |text: &str| {
        let mut out = String::new();
        let mut rest = text;
        while let Some(i) = ["\\\"height\\\":", "\\\"width\\\":"].iter().filter_map(|k| rest.find(k).map(|i| (i, k.len()))).min() {
            out.push_str(&rest[..i.0 + i.1]);
            rest = rest[i.0 + i.1..].trim_start_matches(|c: char| c.is_ascii_digit() || c == '.');
        }
        out + rest
    };
    let Some((left, right)) = difference.split_once(") vs Some(") else { return false };
    let left = left.split_once("Some(").map_or(left, |l| l.1);
    let (left, right) = (strip(left), strip(right.trim_end_matches(')')));
    left == right || names(&left) == names(&right)
}

fn run_seed(seed: u64) -> bool {
    let mut rng = Rng::seeded(seed);
    let setup = setup(&mut rng);
    let theirs = object(&mut rng, "Span");
    let mut moves = vec![lines(&mut rng)];
    if rng.below(3) == 0 {
        // Lines put back where lines were just taken could land inside a range whose end was
        // among them; a single session would have lost that range's end by then, so none follow.
        let second = lines(&mut rng);
        let axis = |id: &str| id.ends_with("Rows");
        let after_delete = moves[0].0.starts_with("home.delete") && second.0.starts_with("home.insert") && axis(moves[0].0) == axis(second.0);
        if !after_delete {
            moves.push(second);
        }
    }
    let swap = rng.below(2) == 0;

    let mut a = Peer::seed(None);
    let mut oracle = Session::new();
    oracle.new_workbook();
    for (id, p) in &setup {
        let _ = a.run(id, p.clone());
        let _ = oracle.execute(id, p.clone());
    }
    let b = Peer::join(&a.snapshot());
    let mut peers = vec![a, b];
    settle(&mut peers);

    let (editor, mover) = if swap { (1, 0) } else { (0, 1) };
    let _ = peers[editor].run(theirs.0, theirs.1.clone());
    for (id, p) in &moves {
        let _ = peers[mover].run(id, p.clone());
    }
    settle(&mut peers);

    let _ = oracle.execute(theirs.0, theirs.1.clone());
    for (id, p) in &moves {
        if oracle.execute(id, p.clone()).is_err() {
            return false;
        }
    }
    let want = View::of(&oracle.documents()[0].wb);
    for (i, p) in peers.iter().enumerate() {
        if let Some(d) = want.difference(&View::of(p.wb())).filter(|d| !only_extent(d)) {
            panic!("seed {seed}: session {i} differs from one that edits in turn at {d}\n object {theirs:?}\n lines {moves:?}\n edited by {editor}");
        }
    }
    true
}

#[test]
fn lines_moving_while_an_object_is_edited_leave_every_range_where_one_session_would() {
    if let Some(seed) = env("GRIDCRAFT_COLLAB_RANGE_SEED") {
        run_seed(seed);
        return;
    }
    let seeds = env("GRIDCRAFT_COLLAB_RANGE_SEEDS").unwrap_or(300);
    let base = env("GRIDCRAFT_COLLAB_RANGE_BASE").unwrap_or(0);
    let compared = (base..base + seeds).filter(|seed| run_seed(*seed)).count();
    eprintln!("{compared} of {seeds} seeds compared with a session that edits in turn");
    assert!(compared as u64 * 10 >= seeds * 9, "too many seeds left out");
}

/// Objects, lines and undos from three sessions that see each other only now and then: all of them
/// and one that joins afterwards hold the same workbook, with no two merged areas overlapping.
#[test]
fn sessions_that_change_objects_and_lines_at_once_agree() {
    let seeds = env("GRIDCRAFT_COLLAB_RANGE_SEEDS").unwrap_or(100);
    let base = env("GRIDCRAFT_COLLAB_RANGE_BASE").unwrap_or(0);
    for seed in base..base + seeds {
        let mut rng = Rng::seeded(seed ^ 0x5eed);
        let mut a = Peer::seed(None);
        let elsewhere = [
            ("home.insertSheet", json!({"name": "Other"})),
            ("insert.sparkline", json!({"range": format!("Sheet1!{}", area(&mut rng)), "location": "F3", "type": "line"})),
            (
                "home.conditionalFormat",
                json!({"range": "A1:A3", "rule": {"type": "expression", "formula": "=SUM(Sheet1!$B$3:$C$6)>1", "preset": "greenFill"}}),
            ),
            ("sheet.activate", json!({"sheet": 0})),
        ];
        for (id, p) in setup(&mut rng).into_iter().chain(elsewhere) {
            let _ = a.run(id, p);
        }
        let snapshot = a.snapshot();
        let mut peers = vec![a, Peer::join(&snapshot), Peer::join(&snapshot)];
        settle(&mut peers);
        let mut done = Vec::new();
        for _ in 0..3 {
            for _ in 0..4 {
                let who = rng.below(3);
                let (id, p) = match rng.below(9) {
                    0..=2 => object(&mut rng, "Span"),
                    3 => {
                        let row = 1 + rng.below(6);
                        (
                            "home.mergeCenter",
                            json!({"range": if rng.below(2) == 0 { format!("A{row}:A{}", row + 1) } else { format!("A{row}:B{row}") }}),
                        )
                    }
                    4..=7 => lines(&mut rng),
                    _ => (rng.pick(&["edit.undo", "edit.redo"]), json!({})),
                };
                let ok = peers[who].run(id, p.clone()).is_ok();
                done.push((who, id, p, ok));
                if rng.below(3) == 0 {
                    settle(&mut peers);
                    done.push((9, "settle", json!({}), true));
                }
            }
            settle(&mut peers);
            done.push((9, "settle", json!({}), true));
        }
        let first = View::of(peers[0].wb());
        let late = Peer::join(&peers[0].snapshot());
        for (i, p) in peers.iter().chain([&late]).enumerate().skip(1) {
            if let Some(d) = first.difference(&View::of(p.wb())) {
                panic!("seed {seed}: sessions 0 and {i} differ at {d}\n{done:#?}");
            }
        }
        let merges = &peers[0].wb().sheets[0].merges;
        let clash = merges.iter().enumerate().any(|(i, m)| merges[..i].iter().any(|n| m.intersects(n)));
        assert!(!clash, "seed {seed}: {merges:?}\n{done:#?}");
    }
}

#[test]
fn columns_put_back_where_a_range_lost_its_end_stay_out_of_it_for_everyone() {
    let mut a = Peer::seed(None);
    a.run("formulas.defineName", json!({"name": "Span", "refersTo": "=Sheet1!B8:D10", "scope": "Workbook"})).unwrap();
    a.run("home.insertSheet", json!({"name": "Other"})).unwrap();
    a.run("insert.sparkline", json!({"range": "Sheet1!B8:D8", "location": "F3", "type": "line"})).unwrap();
    a.run("sheet.activate", json!({"sheet": 0})).unwrap();
    let b = Peer::join(&a.snapshot());
    let mut peers = vec![a, b];
    settle(&mut peers);
    peers[0].run("home.deleteColumns", json!({"cols": "C:D"})).unwrap();
    settle(&mut peers);
    peers[0].run("home.insertColumns", json!({"cols": "C:D"})).unwrap();
    settle(&mut peers);
    for p in &peers {
        assert_eq!(p.wb().names.iter().map(|n| n.formula.as_str()).collect::<Vec<_>>(), ["Sheet1!B8:B10"]);
        let other = p.wb().sheets.iter().find(|s| s.name == "Other").expect("the other sheet");
        assert_eq!(other.sparklines[0].source, "Sheet1!B8:B8");
    }
}
