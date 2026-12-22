//! Three replicas edit the same workbook at once and exchange updates late, out of order and more
//! than once; once every update has arrived everywhere, all models and all documents are equal.
//!
//! - `GRIDCRAFT_COLLAB_SEEDS=500`: run more seeds (default 64).
//! - `GRIDCRAFT_COLLAB_SEED=17`: replay one seed.
//! - `GRIDCRAFT_COLLAB_STEPS=200`: steps per seed (default 80).

use std::collections::BTreeMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

use gridcraft_collab::loro::LoroValue;
use gridcraft_core::{CellRef, Value};
use gridcraft_formula::adjust;
use gridcraft_model::{Cell, Formula, LineInfo, Sheet, Style, Workbook};

use crate::peer::Peer;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

const NAMES: [&str; 5] = ["Plan", "plan", "Data", "Q1", "Notes"];
const ROWS: [u32; 8] = [0, 1, 2, 3, 99, 100, 101, 250];

fn env(name: &str) -> Option<u64> {
    std::env::var(name).ok().and_then(|v| v.parse().ok())
}

fn edit(rng: &mut Rng, wb: &mut Workbook) {
    let si = rng.below(wb.sheets.len());
    let at = CellRef::new(ROWS[rng.below(ROWS.len())], rng.below(4) as u32);
    match rng.below(14) {
        0..=2 => Arc::make_mut(&mut wb.sheets[si]).set_value(at, Value::Number((rng.below(1000) as f64) / 8.0)),
        3 => Arc::make_mut(&mut wb.sheets[si]).set_value(at, Value::Text(format!("t{}", rng.below(50)).into())),
        4 => {
            let text = ["=A1+1", "=SUM(A1:B4)", "=RAND()", "=NOSUCH(1)", "=Plan!A1"][rng.below(5)];
            Arc::make_mut(&mut wb.sheets[si]).set_cell(at, Cell::formula(Formula::new(text)));
        }
        5 => {
            let mut style = Style::default();
            style.font.bold = rng.below(2) == 0;
            style.font.italic = rng.below(2) == 0;
            let id = wb.styles.intern(style);
            let sheet = Arc::make_mut(&mut wb.sheets[si]);
            let value = sheet.cells.get(at).map(|c| c.value.clone()).unwrap_or_default();
            sheet.set_cell(at, Cell { value, style: id, ..Cell::default() });
        }
        6 => {
            Arc::make_mut(&mut wb.sheets[si]).cells.remove(at);
        }
        7 => {
            let name = NAMES[rng.below(NAMES.len())];
            if wb.check_sheet_name(name, None).is_ok() {
                let at = rng.below(wb.sheets.len() + 1);
                wb.sheets.insert(at, Arc::new(Sheet::new(name)));
            }
        }
        8 => {
            let name = NAMES[rng.below(NAMES.len())];
            if wb.check_sheet_name(name, Some(si)).is_ok() {
                let old = std::mem::replace(&mut Arc::make_mut(&mut wb.sheets[si]).name, name.to_string());
                wb.rewrite_references(&|_, e| adjust::rename_sheet(e, &old, name));
            }
        }
        9 if wb.sheets.len() > 1 => {
            let order: Vec<String> = wb.sheets.iter().map(|s| s.name.clone()).collect();
            let gone = wb.sheets.remove(si);
            wb.rewrite_references(&|_, e| adjust::delete_sheet(e, &gone.name, &order));
            wb.set_active_sheet(0);
        }
        10 => {
            let sheet = wb.sheets.remove(si);
            let to = rng.below(wb.sheets.len() + 1);
            wb.sheets.insert(to, sheet);
        }
        11 => {
            let size = Some(40.0 + rng.below(100) as f32);
            Arc::make_mut(&mut wb.sheets[si]).cols.insert(rng.below(4) as u32, LineInfo { size, custom: true, ..LineInfo::default() });
        }
        12 => {
            let sheet = Arc::make_mut(&mut wb.sheets[si]);
            sheet.show_gridlines = !sheet.show_gridlines;
        }
        _ => {
            let mut copy = (*wb.sheets[si]).clone();
            copy.uid = gridcraft_model::SheetUid::fresh();
            copy.name = format!("{} copy", copy.name.chars().take(20).collect::<String>());
            if wb.check_sheet_name(&copy.name, None).is_ok() {
                wb.sheets.push(Arc::new(copy));
            }
        }
    }
}

fn start() -> Workbook {
    let mut wb = Workbook::new();
    let s = Arc::make_mut(&mut wb.sheets[0]);
    s.name = "Plan".into();
    s.set_value(CellRef::new(0, 0), Value::Number(1.0));
    s.set_value(CellRef::new(100, 1), Value::Text("far".into()));
    wb.sheets.push(Arc::new(Sheet::new("Data")));
    wb
}

fn run(seed: u64, steps: usize) {
    let mut rng = Rng(seed.wrapping_mul(0xA24B_AED4_963E_E407) ^ 0xC0_11AB);
    let first = Peer::seed(start());
    first.replica.link().take_local();
    let snapshot = first.snapshot();
    let mut peers = [first, Peer::join(&snapshot), Peer::join(&snapshot)];
    let mut wire: Vec<(usize, Vec<u8>)> = Vec::new();
    for _ in 0..steps {
        match rng.below(10) {
            0..=4 => {
                let p = rng.below(3);
                peers[p].edit(|wb| edit(&mut rng, wb));
                if let Some(bytes) = peers[p].take() {
                    for to in (0..3).filter(|&to| to != p) {
                        wire.push((to, bytes.clone()));
                    }
                }
            }
            _ if !wire.is_empty() => {
                let i = rng.below(wire.len());
                let (to, bytes) = if rng.below(4) == 0 { wire[i].clone() } else { wire.swap_remove(i) };
                peers[to].receive(&bytes);
            }
            _ => {}
        }
    }
    while !wire.is_empty() {
        let (to, bytes) = wire.swap_remove(rng.below(wire.len()));
        peers[to].receive(&bytes);
    }
    let views: Vec<_> = peers.iter().map(Peer::view).collect();
    for (i, v) in views.iter().enumerate().skip(1) {
        if let Some(d) = views[0].difference(v) {
            panic!("replicas 0 and {i} differ at {d}");
        }
    }
    let versions: Vec<_> = peers.iter().map(|p| p.replica.link().doc().oplog_vv()).collect();
    assert!(versions.iter().all(|v| *v == versions[0]), "the documents hold different histories: {versions:?}");
    let deep: Vec<_> = peers.iter().map(|p| content(p.replica.link().doc().get_deep_value())).collect();
    assert!(deep.iter().all(|d| *d == deep[0]), "the documents differ");
}

/// A document's root containers that hold something: reading a root Loro hasn't seen makes it
/// appear, empty, in that replica's deep value only.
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

#[test]
fn concurrent_edits_converge() {
    let steps = env("GRIDCRAFT_COLLAB_STEPS").map_or(80, |s| s as usize);
    let seeds: Vec<u64> = match env("GRIDCRAFT_COLLAB_SEED") {
        Some(seed) => vec![seed],
        None => (0..env("GRIDCRAFT_COLLAB_SEEDS").unwrap_or(64)).collect(),
    };
    for seed in seeds {
        if let Err(e) = catch_unwind(AssertUnwindSafe(|| run(seed, steps))) {
            let why = e.downcast_ref::<String>().cloned().or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string())).unwrap_or_default();
            panic!(
                "seed {seed} failed: {why}\n  replay: GRIDCRAFT_COLLAB_SEED={seed} GRIDCRAFT_COLLAB_STEPS={steps} cargo test -p gridcraft-collab --test it merge::"
            );
        }
    }
}
