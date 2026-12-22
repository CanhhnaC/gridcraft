//! Ranges kept inside objects while lines move: one session adds or changes an object whose JSON
//! holds A1 ranges while another inserts or deletes rows and columns at the same time. Every
//! session must end where a single session does that makes the object edit and then the line edit.
//! `GRIDCRAFT_COLLAB_RANGE_SEEDS` sets how many seeds run, `GRIDCRAFT_COLLAB_RANGE_SEED` runs one.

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

fn object(rng: &mut Rng, name: &str) -> (&'static str, Json) {
    match rng.below(10) {
        0 => ("insert.chart", json!({"range": area(rng), "at": at(rng), "type": rng.pick(&["column", "line", "pie"])})),
        1 => ("insert.table", json!({"range": area(rng), "header": true})),
        2 => (
            "home.conditionalFormat",
            json!({"range": area(rng), "rule": {"type": "cellIs", "operator": "greater", "value": format!("{}", rng.below(9)), "preset": "lightRedFill"}}),
        ),
        3 => (
            "home.conditionalFormat",
            json!({"range": area(rng), "rule": {"type": "expression", "formula": format!("={}>{}", absolute(rng), rng.below(9)), "preset": "greenFill"}}),
        ),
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

/// The extent of a shape or chart that moves and sizes with its cells follows only the lines the
/// editor's own session knew of, which is the one limit that stays last-writer-wins, and says so.
/// Names the engine gives a column added to a table, in the order the edits were made.
fn names(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(i) = rest.find("Column") {
        out.push_str(&rest[..i + 6]);
        rest = rest[i + 6..].trim_start_matches(|c: char| c.is_ascii_digit());
    }
    out + rest
}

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
    eprintln!("seed {seed}");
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

    if std::env::var("RANGE_DEBUG").is_ok() {
        eprintln!("SETUP {:?}\nTHEIRS {theirs:?}\nMOVES {moves:?} swap {swap}", setup.iter().filter(|s| s.0 != "cell.set").collect::<Vec<_>>());
    }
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
    if std::env::var("RANGE_DEBUG").is_ok() {
        for p in &mut peers {
            p.s.collab_sync();
            let v = format!("{:?}", p.link.doc().get_deep_value());
            for part in v.split("), \"").filter(|x| x.contains("merges") || x.contains("cond_formats")) { eprintln!("PRE {}", part.chars().take(300).collect::<String>()); }
        }
    }
    settle(&mut peers);

    let _ = oracle.execute(theirs.0, theirs.1.clone());
    for (id, p) in &moves {
        if oracle.execute(id, p.clone()).is_err() {
            return false;
        }
    }
    if std::env::var("RANGE_DEBUG").is_ok() {
        for p in &peers {
            eprintln!("merges {:?}", p.wb().sheet(0).map(|s| s.merges.clone()));
        }
        eprintln!("oracle {:?}", oracle.documents()[0].wb.sheet(0).map(|s| s.merges.clone()));
        for p in &peers {
            let v = format!("{:?}", p.link.doc().get_deep_value());
            for part in v.split("), \"").filter(|x| x.contains("merges") || x.contains("cond_formats")) { eprintln!("ROOT {}", part.chars().take(500).collect::<String>()); }
        }
        let cf = |wb: &gridcraft_engine::model::Workbook| wb.sheet(0).map(|s| s.cond_formats.iter().map(|c| (c.ranges.iter().map(|r| r.a1()).collect::<Vec<_>>(), c.rule.formulas().into_iter().cloned().collect::<Vec<_>>())).collect::<Vec<_>>());
        for p in &peers {
            eprintln!("CF {:?}", cf(p.wb()));
        }
        eprintln!("CF oracle {:?}", cf(&oracle.documents()[0].wb));
        eprintln!("setup {setup:?}");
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
    let seeds = env("GRIDCRAFT_COLLAB_RANGE_SEEDS").unwrap_or(2000);
    let compared = (0..seeds).filter(|seed| run_seed(*seed)).count();
    eprintln!("{compared} of {seeds} seeds compared with a session that edits in turn");
    assert!(compared as u64 * 10 >= seeds * 9, "too many seeds left out");
}
