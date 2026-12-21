//! What co-editing adds to a keystroke in the engine, release build:
//! `cargo run --release -p gridcraft-engine --example collab_bench -- [tall|square|wide] [plain|seeder|joiner] [--reps N]`.
//!
//! A keystroke is `Session::execute("cell.set")` on a random cell of a 1M-cell workbook (the
//! shapes of `gridcraft-collab`'s bench), which includes the co-editing sync that follows every
//! top-level command. `plain` runs without a room, `seeder` in the session that started the room,
//! `joiner` in a session that opened it from a snapshot (its tiles of 64 rows by 32 columns decode
//! on first touch). The joiner also times taking one remote cell in through
//! `Session::collab_import`. Run the modes in alternation for comparable numbers.
//!
//! With `--structure`, it then times inserting and deleting row 1 (every cell moves) five times
//! each, and in `joiner` mode taking in a row the other session inserted at row 1.

#![allow(clippy::disallowed_methods)] // a native-only benchmark: wasm never runs it

use std::sync::Arc;
use std::time::{Duration, Instant};

use gridcraft_core::{CellRef, Value};
use gridcraft_engine::collab::Link;
use gridcraft_engine::{DocState, Session, Trust};
use gridcraft_model::{LineInfo, Sheet, Workbook};
use serde_json::json;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let has = |a: &str| args.iter().any(|x| x == a);
    let shape = ["tall", "square", "wide"].into_iter().find(|s| has(s)).unwrap_or("tall");
    let mode = ["plain", "seeder", "joiner"].into_iter().find(|s| has(s)).unwrap_or("plain");
    let reps: u32 = args.iter().position(|a| a == "--reps").and_then(|i| args.get(i + 1)).and_then(|v| v.parse().ok()).unwrap_or(200);
    let (rows, cols) = match shape {
        "wide" => (64, 16_384),
        "square" => (1_000, 1_000),
        _ => (10_000, 100),
    };

    let t = Instant::now();
    let mut s = Session::new();
    s.add_document(DocState::new(workbook(rows, cols), None, "Bench".into(), Trust::Local));
    let open = t.elapsed();
    let mut other: Option<Session> = None;
    let mut setup = Duration::ZERO;
    let mut room = String::new();
    if mode != "plain" {
        let t = Instant::now();
        let link = Link::new();
        s.collab_seed(link.clone()).expect("seed");
        setup = t.elapsed();
        link.take_local();
    }
    if mode == "joiner" {
        let seeder = s;
        let doc = seeder.doc().expect("a document").uid;
        let t = Instant::now();
        let snapshot = seeder.collab_link(doc).expect("a link").snapshot().expect("snapshot");
        let export = t.elapsed();
        let t = Instant::now();
        let joined = Link::new();
        joined.import(&snapshot).expect("import");
        let import = t.elapsed();
        s = Session::new();
        s.collab_join(joined, "Room").expect("join");
        setup = t.elapsed();
        room = format!("snapshot {} bytes, export {}, import {}, ", snapshot.len(), ms(export), ms(import));
        other = Some(seeder);
    }
    let doc = s.doc().expect("a document").uid;

    let mut rng = 0x5EED_u64;
    let mut pick = |n: u32| {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        (rng % u64::from(n)) as u32
    };
    let (mut first, mut steady, mut bytes) = (Vec::new(), Vec::new(), Vec::new());
    let mut touched = std::collections::HashSet::new();
    let mut imports = Vec::new();
    for i in 0..reps {
        let at = CellRef::new(pick(rows), pick(cols));
        let t = Instant::now();
        s.execute("cell.set", json!({"cell": at.a1(), "input": format!("{}.5", i)})).expect("cell.set");
        let took = t.elapsed();
        if touched.insert(tile(at)) && mode == "joiner" {
            first.push(took)
        } else {
            steady.push(took)
        }
        assert_eq!(s.doc().expect("a document").wb.sheets[0].cells.get(at).map(|c| c.value.clone()), Some(Value::Number(f64::from(i) + 0.5)));
        if let Some(link) = s.collab_link(doc) {
            bytes.push(link.take_local().expect("an update").len());
        }
        if let Some(seeder) = other.as_mut() {
            let at = CellRef::new(pick(rows), pick(cols));
            seeder.execute("cell.set", json!({"cell": at.a1(), "input": format!("remote {i}")})).expect("cell.set");
            let sdoc = seeder.doc().expect("a document").uid;
            let update = seeder.collab_link(sdoc).expect("a link").take_local().expect("an update");
            touched.insert(tile(at));
            let t = Instant::now();
            s.collab_import(doc, &update).expect("import");
            imports.push(t.elapsed());
            assert_eq!(
                s.doc().expect("a document").wb.sheets[0].cells.get(at).map(|c| c.value.clone()),
                Some(Value::Text(format!("remote {i}").into()))
            );
        }
    }
    println!("shape {shape}, mode {mode}: {rows} x {cols}, {reps} keystrokes");
    println!("open {}, {room}room setup {}", ms(open), ms(setup));
    if mode == "joiner" {
        println!("cell.set in a tile not touched before: {}", stats(&mut first));
    }
    println!("cell.set: {}", stats(&mut steady));
    if !bytes.is_empty() {
        bytes.sort_unstable();
        println!("update bytes: median {}, max {}", bytes[bytes.len() / 2], bytes[bytes.len() - 1]);
    }
    if !imports.is_empty() {
        println!("remote cell, collab_import (import, apply, recalc): {}", stats(&mut imports));
    }
    if has("--structure") {
        let (mut inserts, mut deletes, mut remote) = (Vec::new(), Vec::new(), Vec::new());
        for _ in 0..5 {
            for (id, times) in [("home.insertRows", &mut inserts), ("home.deleteRows", &mut deletes)] {
                let t = Instant::now();
                s.execute(id, json!({"rows": "1"})).expect("a row edit");
                times.push(t.elapsed());
                if let Some(link) = s.collab_link(doc) {
                    link.take_local();
                }
            }
            if let Some(seeder) = other.as_mut() {
                seeder.execute("home.insertRows", json!({"rows": "1"})).expect("insert");
                let sdoc = seeder.doc().expect("a document").uid;
                let update = seeder.collab_link(sdoc).expect("a link").take_local().expect("an update");
                let t = Instant::now();
                s.collab_import(doc, &update).expect("import");
                remote.push(t.elapsed());
            }
        }
        println!("insert row 1: {}", stats(&mut inserts));
        println!("delete row 1: {}", stats(&mut deletes));
        if !remote.is_empty() {
            println!("remote insert row 1, collab_import: {}", stats(&mut remote));
        }
    }
}

/// The document tile a cell's key lives in (`gridcraft_collab::schema`), for a sheet with no line
/// inserted or deleted.
fn tile(at: CellRef) -> (u32, u32) {
    (at.row / 64, at.col / 32)
}

fn workbook(rows: u32, cols: u32) -> Workbook {
    let mut wb = Workbook::new();
    let mut sheet = Sheet::new("Data");
    for r in 0..rows {
        for c in 0..cols {
            let v = if (r + c) % 5 == 0 { Value::Text(format!("r{r}c{c}").into()) } else { Value::Number(f64::from(r) * 1.25 + f64::from(c)) };
            sheet.set_value(CellRef::new(r, c), v);
        }
        if r % 3 == 0 {
            sheet.rows.insert(r, LineInfo { size: Some(24.0), custom: true, ..LineInfo::default() });
        }
    }
    wb.sheets[0] = Arc::new(sheet);
    wb
}

fn ms(d: Duration) -> String {
    format!("{:.3} ms", d.as_secs_f64() * 1000.0)
}

fn stats(v: &mut [Duration]) -> String {
    if v.is_empty() {
        return "no samples".into();
    }
    v.sort();
    let at = |q: f64| v[((v.len() - 1) as f64 * q).round() as usize];
    format!("median {}, p95 {}, max {}, min {} (n={})", ms(at(0.5)), ms(at(0.95)), ms(v[v.len() - 1]), ms(v[0]), v.len())
}
