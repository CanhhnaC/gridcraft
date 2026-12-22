use std::sync::Arc;
use std::time::Duration;

use gridcraft_engine::collab::{Link, View};
use gridcraft_engine::model::Workbook;
use gridcraft_engine::{Session, io};
use gridcraft_headless::{Error, Limits, SCHEMA, export, import, media_refs, open};
use serde_json::json;

const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

fn xlsx(wb: &Workbook) -> Vec<u8> {
    io::save_bytes(wb, "book.xlsx").expect("an xlsx")
}

fn read(file: &[u8]) -> Workbook {
    io::open_bytes("book.xlsx", file).expect("a workbook").0
}

fn saved_again(file: &[u8]) -> View {
    View::of(&read(&xlsx(&read(file))))
}

fn with_picture() -> Workbook {
    let mut s = Session::new();
    s.new_workbook();
    s.execute("cell.set", json!({"cell": "A1", "input": "with a picture"})).unwrap();
    s.execute("insert.picture", json!({"base64": PNG, "at": "C3"})).unwrap();
    (*s.doc().unwrap().wb).clone()
}

#[test]
fn every_sample_goes_into_a_room_and_comes_back_as_it_was() {
    for (name, _) in gridcraft_engine::sample::SAMPLES {
        let file = xlsx(&gridcraft_engine::sample::build(name).expect("a sample"));
        let room = import(&file, &Limits::default()).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(room.left_out, Vec::<String>::new(), "{name}: a file GridCraft wrote leaves nothing out");
        assert_eq!(room.schema, SCHEMA);
        assert_eq!(SCHEMA, 4);
        let back = export(&room.snapshot, &room.media, &Limits::default()).unwrap_or_else(|e| panic!("{name}: {e}"));
        if let Some(d) = saved_again(&file).difference(&View::of(&read(&back))) {
            panic!("{name}: the exported file differs at {d}");
        }
    }
}

#[test]
fn the_snapshot_holds_what_a_persons_seed_writes() {
    let file = xlsx(&gridcraft_engine::sample::build("sales").expect("a sample"));
    let room = import(&file, &Limits::default()).unwrap();
    let mut s = Session::new();
    let (wb, _) = io::open_bytes("book.xlsx", &file).unwrap();
    s.add_document(gridcraft_engine::DocState::new(wb, None, "book".into(), gridcraft_engine::Trust::FromFile));
    let link = Link::new();
    s.collab_seed(link.clone()).unwrap();
    let theirs = open(&link.snapshot().unwrap(), &[]).unwrap();
    assert_eq!(View::of(&open(&room.snapshot, &room.media).unwrap()).difference(&View::of(&theirs)), None);
}

#[test]
fn a_picture_travels_by_hash_and_export_needs_its_bytes() {
    let file = xlsx(&with_picture());
    let room = import(&file, &Limits::default()).unwrap();
    let png = io::base64_decode(PNG).unwrap();
    assert_eq!(room.media.len(), 1);
    assert_eq!(*room.media[0].1, png);
    assert!(!room.snapshot.windows(png.len()).any(|w| w == png.as_slice()), "the snapshot holds no picture");
    assert_eq!(media_refs(&room.snapshot).unwrap(), [room.media[0].0.clone()]);
    match export(&room.snapshot, &[], &Limits::default()) {
        Err(Error::MissingMedia(h)) => assert_eq!(h, [room.media[0].0.clone()]),
        other => panic!("export without the bytes: {:?}", other.map(|b| b.len())),
    }
    let back = read(&export(&room.snapshot, &room.media, &Limits::default()).unwrap());
    let images = &back.sheets[0].images;
    assert_eq!(images.len(), 1);
    assert_eq!(images[0].data.as_slice(), png.as_slice());
}

#[test]
fn what_the_room_leaves_out_is_said() {
    let mut wb = Workbook::new();
    wb.macros_unread = Arc::new(vec![json!({"v": 999, "name": "Later"})]);
    let room = import(&xlsx(&wb), &Limits::default()).unwrap();
    assert!(room.left_out.iter().any(|w| w.contains("newer GridCraft")), "{:?}", room.left_out);
    let plain = import(&xlsx(&Workbook::new()), &Limits::default()).unwrap();
    assert_eq!(plain.left_out, Vec::<String>::new());
}

#[test]
fn a_chart_sheet_goes_through_the_room_and_only_what_stays_behind_is_said() {
    use gridcraft_engine::model::preserved::{Preserved, PreservedPart, PreservedRel, PreservedSheet};
    let office = |kind: &str| format!("http://schemas.openxmlformats.org/officeDocument/2006/relationships/{kind}");
    let mut wb = Workbook::new();
    let mut kept = Preserved {
        sheets: vec![PreservedSheet { name: "Chart1".into(), before: 1, rel_id: "chart1".into(), sheet_id: 2, ..Default::default() }],
        rels: vec![PreservedRel {
            id: "chart1".into(),
            rel_type: office("chartsheet"),
            target: "xl/chartsheets/sheet1.xml".into(),
            external: false,
        }],
        parts: vec![PreservedPart {
            name: "xl/chartsheets/sheet1.xml".into(),
            content_type: "application/vnd.openxmlformats-officedocument.spreadsheetml.chartsheet+xml".into(),
            data: Arc::from(&br#"<chartsheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetViews><sheetView workbookViewId="0"/></sheetViews></chartsheet>"#[..]),
            ..Default::default()
        }],
        ..Default::default()
    };
    wb.preserved = Some(Arc::new(kept.clone()));
    let room = import(&xlsx(&wb), &Limits::default()).unwrap();
    assert_eq!(room.left_out, Vec::<String>::new());
    let back = read(&export(&room.snapshot, &room.media, &Limits::default()).unwrap());
    let names: Vec<_> = back.preserved.iter().flat_map(|p| &p.sheets).map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["Chart1"]);

    kept.package_rels.push(PreservedRel {
        id: "custom1".into(),
        rel_type: office("customXml"),
        target: "customXml/item1.xml".into(),
        external: false,
    });
    kept.parts.push(PreservedPart {
        name: "customXml/item1.xml".into(),
        content_type: "application/xml".into(),
        data: Arc::from(&b"<note/>"[..]),
        ..Default::default()
    });
    wb.preserved = Some(Arc::new(kept));
    let room = import(&xlsx(&wb), &Limits::default()).unwrap();
    assert_eq!(room.left_out.len(), 1, "{:?}", room.left_out);
}

#[test]
fn something_that_is_not_a_workbook_is_refused() {
    assert!(matches!(import(b"not a workbook at all", &Limits::default()), Err(Error::UnknownFormat)));
    assert!(matches!(export(b"not a snapshot", &[], &Limits::default()), Err(Error::Room(_))));
}

#[test]
fn input_over_the_cap_is_refused_before_it_is_read() {
    let limits = Limits { max_input: 10, ..Limits::default() };
    assert!(matches!(import(&[0; 11], &limits), Err(Error::TooBig(_))));
    assert!(matches!(export(&[0; 11], &[], &limits), Err(Error::TooBig(_))));
}

#[test]
fn a_workbook_over_the_cell_cap_is_refused() {
    let file = xlsx(&gridcraft_engine::sample::build("grades").expect("a sample"));
    let limits = Limits { max_cells: 3, ..Limits::default() };
    assert!(matches!(import(&file, &limits), Err(Error::TooBig(_))));
}

#[test]
fn a_call_that_does_not_finish_gives_up() {
    let file = xlsx(&gridcraft_engine::sample::build("sales").expect("a sample"));
    let limits = Limits { deadline: Duration::ZERO, ..Limits::default() };
    assert!(matches!(import(&file, &limits), Err(Error::Timeout(_))));
}

#[test]
fn a_room_of_another_kind_is_refused() {
    let doc = gridcraft_engine::collab::loro::LoroDoc::new();
    doc.get_map("meta").insert("schema", 1).unwrap();
    doc.commit();
    let snapshot = doc.export(gridcraft_engine::collab::loro::ExportMode::Snapshot).unwrap();
    assert!(matches!(export(&snapshot, &[], &Limits::default()), Err(Error::Room(_))));
}

#[test]
fn the_file_version_an_excel_file_names_its_writer_with_comes_back_in_the_export() {
    use gridcraft_engine::model::preserved::{Preserved, PreservedXml};
    let excel = r#"<fileVersion appName="xl" lastEdited="7" lowestEdited="7" rupBuild="11008"/>"#;
    let mut wb = with_picture();
    wb.preserved =
        Some(Arc::new(Preserved { elements: vec![PreservedXml { slot: "fileVersion".into(), xml: excel.into() }], ..Preserved::default() }));
    let room = import(&xlsx(&wb), &Limits::default()).unwrap();
    assert_eq!(room.left_out, Vec::<String>::new());
    let back = read(&export(&room.snapshot, &room.media, &Limits::default()).unwrap());
    let kept = back.preserved.as_ref().and_then(|p| p.elements.iter().find(|e| e.slot == "fileVersion")).map(|e| e.xml.as_str());
    assert_eq!(kept, Some(excel));
}
