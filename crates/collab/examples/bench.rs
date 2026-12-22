//! What co-editing costs on a large workbook, release build:
//! `cargo run --release -p gridcraft-collab --example bench -- [tall|square|wide] [--reps N]`.
//!
//! - `tall` is 10,000 rows by 100 columns, `square` 1,000 by 1,000, `wide` 64 by 16,384 (one
//!   64-row band of the model holds the whole sheet). Each is about a million cells, numbers and
//!   text, with custom heights on a third of the rows.
//! - Seeding writes the workbook into an empty document (the one import of a room); joining
//!   imports a snapshot and reads the model from it.
//! - A keystroke is one cell set in a copy of the model and a flush. The seeder's document is all
//!   in memory; the joiner's blocks are decoded by Loro on first touch, by an import or a flush,
//!   so its flushes are split by whether the block was touched before. An apply takes one remote
//!   cell in. A row height change rewrites the sheet's `rows` field.
//! - Memory is measured apart, by a counting allocator the workspace's `unsafe_code` rule keeps
//!   out of this repository.
//!
//! Every timed flush and apply is checked: the cell reaches the other replica.

#![allow(clippy::disallowed_methods)] // a native-only benchmark: wasm never runs it

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gridcraft_collab::{Link, Replica};
use gridcraft_core::{CellRef, Value};
use gridcraft_model::{LineInfo, Sheet, Workbook};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let shape = args.iter().find(|a| ["tall", "square", "wide"].contains(&a.as_str())).map_or("tall", String::as_str);
    let reps = args.iter().position(|a| a == "--reps").and_then(|i| args.get(i + 1)).and_then(|v| v.parse().ok()).unwrap_or(200);
    let (rows, cols) = match shape {
        "wide" => (64, 16_384),
        "square" => (1_000, 1_000),
        _ => (10_000, 100),
    };
    timing(shape, rows, cols, reps);
}

fn timing(shape: &str, rows: u32, cols: u32, reps: u32) {
    let wb = Arc::new(workbook(rows, cols));
    let t = Instant::now();
    let (mut a, _) = Replica::seed(Link::new(), wb.clone()).expect("seed");
    let seed = t.elapsed();
    a.link().take_local();
    let t = Instant::now();
    let snapshot = a.link().snapshot().expect("snapshot");
    let export = t.elapsed();
    let t = Instant::now();
    let link = Link::new();
    link.import(&snapshot).expect("import");
    let import = t.elapsed();
    let t = Instant::now();
    let (mut b, b_model) = Replica::join(link, |_| {}).expect("join");
    let join = t.elapsed();

    let (mut a_model, mut b_model) = (wb, b_model);
    let mut rng = 0x5EED_u64;
    let mut pick = |n: u32| {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        (rng % u64::from(n)) as u32
    };
    let mut s = Samples::default();
    let mut touched: HashSet<u32> = HashSet::new();
    for i in 0..reps {
        let at = CellRef::new(pick(rows), pick(cols));
        let value = Value::Number(f64::from(i) + 0.5);
        let t = Instant::now();
        let mut next = (*a_model).clone();
        Arc::make_mut(&mut next.sheets[0]).set_value(at, value.clone());
        let next = Arc::new(next);
        let set = t.elapsed();
        let t = Instant::now();
        assert_eq!(next.sheets[0].cells.diff(&a_model.sheets[0].cells).len(), 1);
        s.diff.push(t.elapsed());
        let t = Instant::now();
        assert!(a.flush(&next, &[], &[], Some("Edit")).expect("flush"));
        let flush = t.elapsed();
        s.set.push(set);
        s.flush.push(flush);
        s.key.push(set + flush);
        a_model = next;
        let bytes = a.link().take_local().expect("an update");
        s.bytes.push(bytes.len());

        let first = touched.insert(at.row / 100);
        let t = Instant::now();
        b.link().import(&bytes).expect("import");
        let took = t.elapsed();
        if i == 0 {
            s.first_import = took;
        } else if first {
            s.import_first.push(took);
        } else {
            s.import.push(took);
        }
        let t = Instant::now();
        b_model = b.apply(&b_model, |_, _, _| false, |_, _| {}).expect("apply").expect("a change");
        s.apply.push(t.elapsed());
        assert_eq!(b_model.sheets[0].cells.get(at).map(|c| c.value.clone()), Some(value));

        let at = CellRef::new(pick(rows), pick(cols));
        let mut next = (*b_model).clone();
        Arc::make_mut(&mut next.sheets[0]).set_value(at, Value::Text(format!("b{i}").into()));
        let next = Arc::new(next);
        let t = Instant::now();
        assert!(b.flush(&next, &[], &[], Some("Edit")).expect("flush"));
        let took = t.elapsed();
        if touched.insert(at.row / 100) {
            s.b_first.push(took);
        } else {
            s.b_flush.push(took);
        }
        b_model = next;
        a.link().import(&b.link().take_local().expect("an update")).expect("import");
        a_model = a.apply(&a_model, |_, _, _| false, |_, _| {}).expect("apply").expect("a change");
    }

    for i in 0..reps.min(50) {
        let row = pick(rows / 3) * 3;
        let mut next = (*a_model).clone();
        Arc::make_mut(&mut next.sheets[0]).rows.insert(row, LineInfo { size: Some(30.0 + i as f32), custom: true, ..LineInfo::default() });
        let next = Arc::new(next);
        let t = Instant::now();
        assert!(a.flush(&next, &[], &[], Some("Edit")).expect("flush"));
        s.height.push(t.elapsed());
        a_model = next;
        s.height_bytes.push(a.link().take_local().expect("an update").len());
    }

    let t = Instant::now();
    let fresh = b.materialize();
    let read = t.elapsed();
    assert_eq!(fresh.sheets[0].cells.len(), b_model.sheets[0].cells.len());

    println!("shape {shape}: {rows} x {cols} = {} cells, {reps} keystrokes per replica", rows as usize * cols as usize);
    println!("seed (write all cells, one commit): {}", ms(seed));
    println!("snapshot: {} bytes, export {}", snapshot.len(), ms(export));
    println!("join: import snapshot {}, read model {}", ms(import), ms(join));
    println!("seeder keystroke, copy + set in the model alone: {}", stats(&mut s.set));
    println!("seeder keystroke, CellStore::diff alone: {}", stats(&mut s.diff));
    println!("seeder keystroke, flush: {}", stats(&mut s.flush));
    println!("seeder keystroke, copy + set + flush: {}", stats(&mut s.key));
    println!("seeder keystroke, update bytes: {}", sizes(&mut s.bytes));
    println!("joiner keystroke, flush in a block not touched before: {}", stats(&mut s.b_first));
    println!("joiner keystroke, flush in a block touched before: {}", stats(&mut s.b_flush));
    println!("remote cell, first import after join: {}", ms(s.first_import));
    println!("remote cell, import into a block not touched before: {}", stats(&mut s.import_first));
    println!("remote cell, import into a block touched before: {}", stats(&mut s.import));
    println!("remote cell, apply: {}", stats(&mut s.apply));
    println!("row height change, flush: {}", stats(&mut s.height));
    println!("row height change, update bytes: {}", sizes(&mut s.height_bytes));
    println!("full read of the joiner's document: {}", ms(read));
}

#[derive(Default)]
struct Samples {
    set: Vec<Duration>,
    diff: Vec<Duration>,
    flush: Vec<Duration>,
    key: Vec<Duration>,
    bytes: Vec<usize>,
    b_first: Vec<Duration>,
    b_flush: Vec<Duration>,
    first_import: Duration,
    import_first: Vec<Duration>,
    import: Vec<Duration>,
    apply: Vec<Duration>,
    height: Vec<Duration>,
    height_bytes: Vec<usize>,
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

fn sizes(v: &mut [usize]) -> String {
    v.sort_unstable();
    match v {
        [] => "no samples".into(),
        _ => format!("median {} bytes, max {} (n={})", v[(v.len() - 1) / 2], v[v.len() - 1], v.len()),
    }
}
