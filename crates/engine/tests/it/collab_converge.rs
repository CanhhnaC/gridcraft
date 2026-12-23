//! Three sessions co-edit one workbook (a new one, or on every fourth seed a sample with tables,
//! charts and names) with the engine's own commands (cell entry and formulas,
//! clearing, copy and paste, fills, formats, merges, sorts, sheets added, renamed, moved, copied
//! and deleted, rows and columns inserted and deleted anywhere, charts, shapes, tables, rules,
//! validations, names, comments and links added, moved and deleted, undo groups ended and rolled back,
//! undo and redo of a session's own steps, a command that panics, one that panics after inserting rows) while updates
//! arrive late, out of order and twice. The main check runs after every
//! flush and apply; once everything has arrived, every model and every document is equal. On odd
//! seeds, which write no volatile formula, every session's formulas also hold the same results,
//! the ones a full recalculation gives.
//!
//! - `GRIDCRAFT_COLLAB_SEEDS=200`: run more seeds (default 24).
//! - `GRIDCRAFT_COLLAB_BASE=200`: the first of those seeds (default 0), to split a long run over processes.
//! - `GRIDCRAFT_COLLAB_SEED=17`: replay one seed.
//! - `GRIDCRAFT_COLLAB_STEPS=200`: steps per seed (default 60).

use std::collections::BTreeMap;
use std::panic::{AssertUnwindSafe, catch_unwind};

use gridcraft_engine::collab::loro::LoroValue;
use gridcraft_engine::core::{CellRef, Value};
use gridcraft_engine::model::Workbook;
use serde_json::{Value as Json, json};

use crate::collab_room::Peer;

/// SplitMix64. With `volatile` the formulas it writes may be volatile: their results, and those of
/// every formula reading them, legitimately differ between sessions.
pub(crate) struct Rng {
    state: u64,
    volatile: bool,
}

impl Rng {
    pub(crate) fn seeded(seed: u64) -> Rng {
        Rng { state: seed.wrapping_mul(0xA24B_AED4_963E_E407) ^ 0xC0_11AB, volatile: false }
    }

    fn next(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    pub(crate) fn below(&mut self, n: usize) -> usize {
        if n == 0 { 0 } else { (self.next() % n as u64) as usize }
    }

    pub(crate) fn pick<'a>(&mut self, xs: &[&'a str]) -> &'a str {
        xs[self.below(xs.len())]
    }
}

pub(crate) fn env(name: &str) -> Option<u64> {
    std::env::var(name).ok().and_then(|v| v.parse().ok())
}

fn cell(rng: &mut Rng) -> String {
    let row = [1, 2, 3, 4, 5, 99, 100, 101, 102, 230][rng.below(10)];
    format!("{}{row}", ["A", "B", "C", "D"][rng.below(4)])
}

fn range(rng: &mut Rng) -> String {
    let row = [1, 2, 3, 99, 100][rng.below(5)];
    let col = rng.below(3);
    let (c1, c2) = (["A", "B", "C"][col], ["B", "C", "D"][col + rng.below(3 - col)]);
    format!("{c1}{row}:{c2}{}", row + rng.below(3))
}

fn input(rng: &mut Rng) -> String {
    match rng.below(12) {
        0..=3 => format!("{}", rng.below(500) as f64 / 4.0),
        4 | 5 => rng.pick(&["north", "south", "TRUE", "", "x y"]).to_string(),
        6 if rng.volatile => "=RAND()".to_string(),
        6 => "=ROUND(2.5,0)".to_string(),
        7 => "=NOSUCH(1)".to_string(),
        8 => format!("=SUM(A1:{})", cell(rng)),
        9 => format!("={}*2+1", cell(rng)),
        10 => format!("='{}'!A1+1", rng.pick(&["Sheet1", "Plan", "Data"])),
        _ => format!("={}&\"!\"", cell(rng)),
    }
}

fn lines(rng: &mut Rng, rows: bool) -> Json {
    let count = 1 + rng.below(3);
    if rows {
        let first = [1, 2, 3, 4, 5, 99, 100, 101, 230][rng.below(9)];
        json!({"rows": format!("{first}:{}", first + count - 1)})
    } else {
        let first = rng.below(5);
        let col = |i: usize| ["A", "B", "C", "D", "E", "F", "G"][i];
        json!({"cols": format!("{}:{}", col(first), col(first + count - 1))})
    }
}

fn sheet(rng: &mut Rng, wb: &Workbook) -> Json {
    json!(rng.below(wb.sheets.len()))
}

fn objects(rng: &mut Rng, wb: &Workbook) -> Vec<(&'static str, Json)> {
    let active = wb.active();
    let shape = active.and_then(|s| s.shapes.get(rng.below(s.shapes.len().max(1)))).map(|o| o.id);
    let chart = active.and_then(|s| s.charts.get(rng.below(s.charts.len().max(1)))).map(|o| o.id);
    let scope = match rng.below(3) {
        0 => active.map_or("Workbook".to_string(), |s| s.name.clone()),
        _ => "Workbook".to_string(),
    };
    match rng.below(14) {
        0 => vec![("insert.chart", json!({"range": range(rng), "at": cell(rng), "type": rng.pick(&["column", "line"])}))],
        1 => vec![("insert.shape", json!({"kind": "rectangle", "at": cell(rng), "width": 72, "height": 24, "text": rng.pick(&["a", "b"])}))],
        2 => vec![("insert.table", json!({"range": range(rng), "header": true}))],
        3 => vec![(
            "home.conditionalFormat",
            json!({"range": range(rng), "rule": {"type": "cellIs", "operator": "greater", "value": format!("{}", rng.below(9)), "preset": "lightRedFill"}}),
        )],
        4 => vec![("data.validation", json!({"range": range(rng), "type": "whole", "operator": "greater", "formula1": format!("{}", rng.below(9))}))],
        5 => vec![("data.validation", json!({"range": range(rng), "clear": true}))],
        6 => vec![(
            "formulas.defineName",
            json!({"name": rng.pick(&["Rate", "Top", "rate"]), "refersTo": format!("=Sheet1!$A$1+{}", rng.below(9)), "scope": scope}),
        )],
        7 => match wb.names.get(rng.below(wb.names.len().max(1))) {
            Some(n) => {
                let scope = n.scope.and_then(|i| wb.sheets.get(i)).map_or("Workbook".to_string(), |s| s.name.clone());
                vec![("formulas.deleteName", json!({"name": n.name, "scope": scope}))]
            }
            None => vec![("formulas.deleteName", json!({"name": "Rate"}))],
        },
        8 => vec![("review.newComment", json!({"cell": cell(rng), "text": rng.pick(&["check", "ok"]), "author": "Ann"}))],
        9 => vec![("review.deleteComment", json!({"cell": cell(rng)}))],
        10 => vec![("insert.link", json!({"cell": cell(rng), "target": rng.pick(&["https://example.org/a", "Sheet1!B9"])}))],
        11 => match shape {
            Some(id) => vec![("object.move", json!({"kind": "shape", "id": id, "at": cell(rng)}))],
            None => vec![("arrange.bringForward", json!({"kind": "shape", "id": 1, "toFront": true}))],
        },
        12 => match shape {
            Some(id) => vec![("arrange.bringForward", json!({"kind": "shape", "id": id, "toFront": true}))],
            None => vec![("chart.delete", json!({}))],
        },
        _ => match chart {
            Some(id) => vec![("object.delete", json!({"kind": "chart", "id": id}))],
            None => vec![("object.delete", json!({"kind": "shape", "id": shape.unwrap_or(0)}))],
        },
    }
}

pub(crate) fn commands(rng: &mut Rng, wb: &Workbook) -> Vec<(&'static str, Json)> {
    let names = ["Plan", "Data", "plan", "Q1", "Sheet1"];
    match rng.below(100) {
        0..=21 => vec![("cell.set", json!({"cell": cell(rng), "input": input(rng)}))],
        22..=29 => objects(rng, wb),
        30..=34 => vec![("range.setValues", json!({"range": cell(rng), "values": [[input(rng), input(rng)], [input(rng), 7]]}))],
        35..=38 => vec![("edit.clearContents", json!({"range": range(rng)}))],
        39 | 40 => vec![("edit.clearAll", json!({"range": range(rng)}))],
        41..=44 => vec![("edit.copy", json!({"range": range(rng)})), ("edit.paste", json!({"at": cell(rng)}))],
        45 | 46 => vec![("edit.cut", json!({"range": range(rng)})), ("edit.paste", json!({"at": cell(rng)}))],
        47..=49 => vec![(rng.pick(&["edit.fillDown", "edit.fillRight"]), json!({"range": range(rng)}))],
        50 | 51 => vec![("edit.autoFill", json!({"source": "A1:A2", "target": "A1:A6", "mode": rng.pick(&["series", "copy"])}))],
        52..=55 => vec![("home.bold", json!({"range": range(rng)}))],
        56 | 57 => vec![("home.fillColor", json!({"range": range(rng), "color": rng.pick(&["#FF0000", "#00B050", "none"])}))],
        58 | 59 => vec![("home.mergeCenter", json!({"range": range(rng)}))],
        60 | 61 => vec![("data.sortAscending", json!({"range": range(rng)}))],
        62..=65 => vec![("home.insertSheet", json!({"name": rng.pick(&names), "before": rng.below(wb.sheets.len() + 1)}))],
        66..=68 => vec![("sheet.rename", json!({"sheet": sheet(rng, wb), "name": rng.pick(&names)}))],
        69..=71 => vec![("sheet.move", json!({"sheet": sheet(rng, wb), "to": rng.below(wb.sheets.len() + 1), "copy": rng.below(3) == 0}))],
        72 | 73 => vec![("home.deleteSheet", json!({"sheet": sheet(rng, wb)}))],
        74..=78 => vec![("sheet.activate", json!({"sheet": sheet(rng, wb)}))],
        79..=82 => vec![("selection.set", json!({"range": range(rng)}))],
        83 | 84 => vec![(rng.pick(&["edit.undo", "edit.redo"]), json!({}))],
        85 => vec![("edit.undo", json!({})), ("edit.redo", json!({}))],
        86 => vec![(rng.pick(&["home.insertRows", "home.deleteRows"]), lines(rng, true))],
        87 => vec![(rng.pick(&["home.insertColumns", "home.deleteColumns"]), lines(rng, false))],
        88 | 89 => vec![("home.insertCells", json!({"range": range(rng), "shift": rng.pick(&["down", "right"])}))],
        90 | 91 => vec![("home.deleteCells", json!({"range": range(rng), "shift": rng.pick(&["up", "left"])}))],
        92 => vec![("test.collabConvergePanic", json!({}))],
        93 => vec![("test.collabInsertThenPanic", json!({}))],
        94 | 95 => vec![(rng.pick(&["home.insertRows", "home.deleteRows"]), lines(rng, true))],
        _ => vec![("cell.set", json!({"cell": cell(rng), "input": input(rng), "sheet": sheet(rng, wb)}))],
    }
}

thread_local! {
    /// How many commands ran and failed, by id, for `GRIDCRAFT_COLLAB_STATS=1`.
    static RAN: std::cell::RefCell<BTreeMap<&'static str, (usize, usize)>> = const { std::cell::RefCell::new(BTreeMap::new()) };
}

fn run(peer: &mut Peer, id: &'static str, params: Json) {
    let in_group = peer.s.in_group(peer.doc);
    let r = peer.run(id, params);
    RAN.with(|m| {
        let mut m = m.borrow_mut();
        let e = m.entry(id).or_default();
        if r.is_ok() { e.0 += 1 } else { e.1 += 1 }
    });
    match r {
        Err(e) if id == "edit.undo" || id == "edit.redo" => assert!(e.contains("nothing to") || in_group, "{id}: {e}"),
        _ => {}
    }
}

fn computed(wb: &Workbook) -> BTreeMap<(String, u32, u32), Value> {
    let mut out = BTreeMap::new();
    for sh in &wb.sheets {
        for (at, c) in sh.cells.iter() {
            if c.formula.is_some() {
                out.insert((sh.name.clone(), at.row, at.col), c.value.clone());
            }
        }
    }
    out
}

/// A document's root containers that hold something: reading a root makes it appear, empty, in
/// that replica's deep value only.
fn content(deep: LoroValue) -> BTreeMap<String, LoroValue> {
    let LoroValue::Map(roots) = deep else { return BTreeMap::new() };
    roots
        .iter()
        .filter(|(_, v)| match v {
            LoroValue::Map(m) => !m.is_empty(),
            LoroValue::List(l) => !l.is_empty(),
            _ => true,
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

fn same_results(peers: &[Peer]) {
    let values: Vec<_> = peers.iter().map(|p| computed(p.wb())).collect();
    for (i, v) in values.iter().enumerate().skip(1) {
        if let Some(k) = values[0].keys().chain(v.keys()).find(|k| values[0].get(*k) != v.get(*k)) {
            panic!("session 0 and {i}: {k:?} holds {:?} and {:?}", values[0].get(k), v.get(k));
        }
    }
    for (i, p) in peers.iter().enumerate() {
        let mut fresh = p.wb().clone();
        gridcraft_engine::calc::Calc::new().recalc_all(&mut fresh);
        let (now, full) = (computed(p.wb()), computed(&fresh));
        if let Some(k) = now.keys().find(|k| now.get(*k) != full.get(*k)) {
            panic!("session {i}: {k:?} holds {:?}, a full recalculation gives {:?}", now.get(k), full.get(k));
        }
    }
}

fn converge(seed: u64, steps: usize) {
    let mut rng = Rng { state: seed.wrapping_mul(0xA24B_AED4_963E_E407) ^ 0xC0_11AB, volatile: seed.is_multiple_of(2) };
    let sample = (seed % 4 == 3).then(|| ["sales", "budget", "grades"][(seed / 4 % 3) as usize]);
    let mut first = Peer::seed(sample);
    first.run("range.setValues", json!({"range": "A1", "values": [[1, 2], [3, "=A1+B1"]]})).unwrap();
    first.take();
    let snapshot = first.snapshot();
    let mut peers = [first, Peer::join(&snapshot), Peer::join(&snapshot)];
    let mut wire: Vec<(usize, Vec<u8>)> = Vec::new();
    let send = |peers: &[Peer], wire: &mut Vec<(usize, Vec<u8>)>, from: usize| {
        if let Some(bytes) = peers[from].take() {
            for to in (0..peers.len()).filter(|&to| to != from) {
                wire.push((to, bytes.clone()));
            }
        }
    };
    for _ in 0..steps {
        let p = rng.below(3);
        match rng.below(20) {
            0..=10 => {
                let wb = peers[p].wb().clone();
                for (id, params) in commands(&mut rng, &wb) {
                    run(&mut peers[p], id, params);
                }
            }
            11 | 12 => {
                let token = peers[p].s.group_begin("Steps").unwrap();
                for _ in 0..=rng.below(3) {
                    let wb = peers[p].wb().clone();
                    for (id, params) in commands(&mut rng, &wb) {
                        run(&mut peers[p], id, params);
                    }
                    if !wire.is_empty() && rng.below(2) == 0 {
                        let i = rng.below(wire.len());
                        let (to, bytes) = wire.swap_remove(i);
                        peers[to].receive(&bytes);
                    }
                }
                if peers[p].s.group_is_open(&token) {
                    if rng.below(2) == 0 {
                        peers[p].s.group_rollback(token).unwrap();
                    } else {
                        peers[p].s.group_end(token).unwrap();
                    }
                }
                peers[p].check("group");
            }
            13..=15 => send(&peers, &mut wire, p),
            _ if !wire.is_empty() => {
                let i = rng.below(wire.len());
                let (to, bytes) = if rng.below(4) == 0 { wire[i].clone() } else { wire.swap_remove(i) };
                peers[to].receive(&bytes);
            }
            _ => {}
        }
    }
    loop {
        for p in 0..peers.len() {
            send(&peers, &mut wire, p);
        }
        if wire.is_empty() {
            break;
        }
        while !wire.is_empty() {
            let (to, bytes) = wire.swap_remove(rng.below(wire.len()));
            peers[to].receive(&bytes);
        }
    }
    let views: Vec<_> = peers.iter().map(|p| gridcraft_engine::collab::View::of(p.wb())).collect();
    for (i, v) in views.iter().enumerate().skip(1) {
        if let Some(d) = views[0].difference(v) {
            panic!("sessions 0 and {i} differ at {d}");
        }
    }
    if !rng.volatile {
        same_results(&peers);
    }
    let deep: Vec<_> = peers.iter().map(|p| content(p.link.doc().get_deep_value())).collect();
    assert!(deep.iter().all(|d| *d == deep[0]), "the documents differ");
}

#[test]
fn three_sessions_converge() {
    gridcraft_engine::register_test_command("test.collabConvergePanic", |s, _| {
        let d = s.doc_mut()?;
        std::sync::Arc::make_mut(&mut d.wb).sheet_mut(0).unwrap().set_value(CellRef::new(2, 2), Value::Number(-1.0));
        panic!("half done");
    });
    gridcraft_engine::register_test_command("test.collabInsertThenPanic", |s, _| {
        s.execute("home.insertRows", json!({"rows": "2:3"}))?;
        panic!("after a nested insert");
    });
    let steps = env("GRIDCRAFT_COLLAB_STEPS").map_or(60, |s| s as usize);
    let seeds: Vec<u64> = match env("GRIDCRAFT_COLLAB_SEED") {
        Some(seed) => vec![seed],
        None => {
            let base = env("GRIDCRAFT_COLLAB_BASE").unwrap_or(0);
            (base..base + env("GRIDCRAFT_COLLAB_SEEDS").unwrap_or(24)).collect()
        }
    };
    for seed in seeds {
        if let Err(e) = catch_unwind(AssertUnwindSafe(|| converge(seed, steps))) {
            let why = e.downcast_ref::<String>().cloned().or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string())).unwrap_or_default();
            panic!(
                "seed {seed} failed: {why}\n  replay: GRIDCRAFT_COLLAB_SEED={seed} GRIDCRAFT_COLLAB_STEPS={steps} cargo test -p gridcraft-engine --test it collab_converge::"
            );
        }
    }
    let ran = RAN.with(|m| m.borrow().clone());
    if env("GRIDCRAFT_COLLAB_STATS").is_some() {
        eprintln!("commands (ran, refused or failed): {ran:?}");
    }
    let ok: usize = ran.values().map(|(ok, _)| ok).sum();
    let all: usize = ran.values().map(|(ok, err)| ok + err).sum();
    assert!(ok * 2 > all, "most commands must run: {ran:?}");
}
