//! A replica writes what its model changed and reads what other replicas wrote, and its model stays
//! equal to the document.

use std::sync::Arc;

use gridcraft_core::{CellRef, Value};
use gridcraft_model::{Cell, CellPicture, Formula, LineInfo, Sheet, Style, Workbook};

use crate::peer::Peer;

fn at(row: u32, col: u32) -> CellRef {
    CellRef::new(row, col)
}

fn bold(wb: &mut Workbook) -> gridcraft_model::StyleId {
    let mut s = Style::default();
    s.font.bold = true;
    wb.styles.intern(s)
}

fn sample() -> Workbook {
    let mut wb = Workbook::new();
    let b = bold(&mut wb);
    let s = Arc::make_mut(&mut wb.sheets[0]);
    s.name = "Sales".into();
    s.set_value(at(0, 0), Value::Text("Region".into()));
    s.set_value(at(1, 0), Value::Number(1.5));
    s.set_value(at(2, 0), Value::Bool(true));
    s.set_cell(at(3, 0), Cell::formula(Formula::new("=SUM(A2:A3)")));
    s.set_cell(at(150, 3), Cell { value: Value::Text("styled".into()), style: b, ..Cell::default() });
    s.set_cell(at(151, 3), Cell { style: b, ..Cell::default() });
    s.cols.insert(2, LineInfo { size: Some(120.0), style: Some(b), custom: true, ..LineInfo::default() });
    let mut other = Sheet::new("Notes");
    other.set_value(at(0, 0), Value::Text("é😀".into()));
    wb.sheets.push(Arc::new(other));
    wb
}

#[test]
fn a_seeded_document_reads_back_as_the_workbook() {
    let a = Peer::seed(sample());
    let b = Peer::join(&a.snapshot());
    assert_eq!(a.view(), b.view());
}

#[test]
fn edits_cross_replicas_both_ways() {
    let mut a = Peer::seed(sample());
    let mut b = Peer::join(&a.snapshot());
    a.edit(|wb| {
        let s = Arc::make_mut(&mut wb.sheets[0]);
        s.set_value(at(1, 0), Value::Number(2.0));
        s.cells.remove(at(2, 0));
        s.set_cell(at(4, 1), Cell::formula(Formula::new("=A2*2")));
    });
    b.receive(&a.take().unwrap());
    assert_eq!(a.view(), b.view());

    b.edit(|wb| {
        Arc::make_mut(&mut wb.sheets[1]).name = "Memo".into();
        let mut extra = Sheet::new("Extra");
        extra.set_value(at(5, 5), Value::Number(5.0));
        wb.sheets.insert(0, Arc::new(extra));
        let notes = wb.sheets.remove(2);
        wb.sheets.insert(1, notes);
    });
    a.receive(&b.take().unwrap());
    assert_eq!(a.view(), b.view());
    let names: Vec<String> = a.model.sheets.iter().map(|s| s.name.clone()).collect();
    assert_eq!(names, ["Extra", "Memo", "Sales"]);

    a.edit(|wb| {
        wb.sheets.remove(0);
        let b = bold(wb);
        Arc::make_mut(&mut wb.sheets[0]).set_cell(at(0, 0), Cell { value: Value::Text("bold".into()), style: b, ..Cell::default() });
    });
    b.receive(&a.take().unwrap());
    assert_eq!(a.view(), b.view());
}

#[test]
fn an_unchanged_model_writes_nothing() {
    let mut a = Peer::seed(sample());
    a.take();
    a.edit(|_| {});
    a.edit(|wb| {
        let s = Arc::make_mut(&mut wb.sheets[0]);
        s.set_value(at(1, 0), Value::Number(1.5));
    });
    assert!(a.take().is_none(), "writing a cell's own value again is no change");
}

#[test]
fn the_same_sheet_name_added_at_once_keeps_both_sheets() {
    let mut a = Peer::seed(sample());
    let mut b = Peer::join(&a.snapshot());
    a.edit(|wb| wb.sheets.push(Arc::new(Sheet::new("Plan"))));
    b.edit(|wb| wb.sheets.push(Arc::new(Sheet::new("plan"))));
    let (from_a, from_b) = (a.take().unwrap(), b.take().unwrap());
    a.receive(&from_b);
    b.receive(&from_a);
    assert_eq!(a.view(), b.view());
    let names: Vec<&str> = a.model.sheets.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names.len(), 4);
    assert!(names[2..].iter().any(|n| n.ends_with(" (2)")), "{names:?}");
}

#[test]
fn a_sheet_deleted_elsewhere_is_not_brought_back_by_a_local_edit() {
    let mut a = Peer::seed(sample());
    let mut b = Peer::join(&a.snapshot());
    a.edit(|wb| {
        wb.sheets.remove(1);
    });
    b.replica.link().import(&a.take().unwrap()).unwrap();
    b.edit(|wb| Arc::make_mut(&mut wb.sheets[1]).set_value(at(9, 9), Value::Number(9.0)));
    a.receive(&b.take().unwrap());
    assert_eq!(a.view(), b.view());
    assert_eq!(a.model.sheets.len(), 1);
}

#[test]
fn a_concurrent_move_and_edit_keep_both() {
    let mut a = Peer::seed(sample());
    let mut b = Peer::join(&a.snapshot());
    a.edit(|wb| wb.sheets.swap(0, 1));
    b.edit(|wb| Arc::make_mut(&mut wb.sheets[0]).set_value(at(0, 1), Value::Number(7.0)));
    let (from_a, from_b) = (a.take().unwrap(), b.take().unwrap());
    a.receive(&from_b);
    b.receive(&from_a);
    assert_eq!(a.view(), b.view());
    assert_eq!(a.model.sheets[1].cells.get(at(0, 1)).map(|c| c.value.clone()), Some(Value::Number(7.0)));
}

#[test]
fn a_large_first_update_is_read_in_one_pass() {
    let mut wb = Workbook::new();
    let s = Arc::make_mut(&mut wb.sheets[0]);
    for r in 0..600 {
        for c in 0..100 {
            s.set_value(at(r, c), Value::Number(f64::from(r * 100 + c)));
        }
    }
    let a = Peer::seed(wb);
    let link = gridcraft_collab::Link::new();
    let (replica, model) = gridcraft_collab::Replica::join(link, |_| {}).unwrap();
    let mut b = Peer { replica, model };
    b.receive(&a.replica.link().take_local().unwrap());
    assert_eq!(a.view(), b.view());
}

#[test]
fn a_cell_picture_travels_as_its_hash_and_shows_once_its_bytes_arrive() {
    let bytes = vec![0x89, b'P', b'N', b'G', 7, 7, 7];
    let mut wb = Workbook::new();
    if let Some(s) = wb.sheet_mut(0) {
        s.cell_pictures.insert(at(1, 1), Arc::new(CellPicture { data: bytes.clone(), mime: "image/png".into(), alt: "logo".into() }));
    }
    let a = Peer::seed(wb);
    let media = a.replica.link().take_media();
    assert_eq!(media.iter().map(|(_, b)| b.to_vec()).collect::<Vec<_>>(), vec![bytes.clone()]);
    let mut b = Peer::join(&a.snapshot());
    let data = |p: &Peer| p.model.sheet(0).and_then(|s| s.cell_pictures.get(&at(1, 1))).map(|c| c.data.clone()).unwrap_or_default();
    assert_ne!(data(&b), bytes);
    assert_eq!(b.replica.link().missing_media(), vec![media[0].0.clone()]);
    assert!(b.replica.link().put_media(&media[0].0, bytes.clone()));
    b.sync("media");
    assert_eq!(data(&b), bytes);
    assert_eq!(b.model.sheet(0).and_then(|s| s.cell_pictures.get(&at(1, 1))).map(|c| c.alt.clone()), Some("logo".to_string()));
}

#[test]
fn the_file_version_a_file_named_its_writer_with_reaches_whoever_joins() {
    use gridcraft_model::preserved::{Preserved, PreservedXml};
    let excel = r#"<fileVersion appName="xl" lastEdited="7" lowestEdited="7" rupBuild="11008"/>"#;
    let mut wb = sample();
    let elements =
        vec![PreservedXml { slot: "fileVersion".into(), xml: excel.into() }, PreservedXml { slot: "calcPr".into(), xml: "<calcPr/>".into() }];
    wb.preserved = Some(Arc::new(Preserved { elements, ..Preserved::default() }));
    let a = Peer::seed(wb);
    let mut b = Peer::join(&a.snapshot());
    let kept = |p: &Peer| p.model.preserved.as_ref().map(|p| p.elements.iter().map(|e| e.xml.clone()).collect::<Vec<_>>());
    assert_eq!(kept(&b), Some(vec![excel.to_string()]), "the file's version crosses; the rest of what the file kept does not");
    b.edit(|wb| Arc::make_mut(&mut wb.sheets[0]).set_value(at(9, 9), Value::Number(9.0)));
    assert_eq!(kept(&b), Some(vec![excel.to_string()]));
    assert_eq!(kept(&a).map(|e| e.len()), Some(2), "the seeder keeps all it read");
}
