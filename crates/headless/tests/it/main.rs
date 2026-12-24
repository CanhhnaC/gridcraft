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
fn a_chart_sheet_goes_through_the_room_beside_the_files_other_parts() {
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

    kept.rels.push(PreservedRel { id: "custom1".into(), rel_type: office("customXml"), target: "customXml/item1.xml".into(), external: false });
    kept.parts.push(PreservedPart {
        name: "customXml/item1.xml".into(),
        content_type: "application/xml".into(),
        data: Arc::from(&b"<note/>"[..]),
        ..Default::default()
    });
    wb.preserved = Some(Arc::new(kept));
    let file = xlsx(&wb);
    let room = import(&file, &Limits::default()).unwrap();
    assert_eq!(room.left_out, Vec::<String>::new());
    let back = read(&export(&room.snapshot, &room.media, &Limits::default()).unwrap());
    let kept = back.preserved.as_ref().expect("both are kept");
    assert_eq!((kept.sheets.len(), kept.parts.len()), (1, 2));
    let sorted = |wb: &Workbook| {
        let mut parts = wb.preserved.as_ref().map(|p| p.parts.clone()).unwrap_or_default();
        parts.sort_by(|a, b| a.name.cmp(&b.name));
        parts
    };
    assert_eq!(sorted(&back), sorted(&read(&xlsx(&read(&file)))), "as a save with no room between writes them");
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

/// A workbook file as another app writes it: custom XML, a link to another workbook, a query table
/// and printer settings on the second sheet, a chart with a style of its own and a table style.
fn with_file_parts() -> Vec<u8> {
    use gridcraft_engine::model::preserved::{
        Preserved, PreservedPart, PreservedRel, PreservedTableStyle, PreservedTableStyleElement, PreservedTableStyles, PreservedXml,
    };
    let office = |kind: &str| format!("http://schemas.openxmlformats.org/officeDocument/2006/relationships/{kind}");
    let part = |name: &str, content_type: &str, xml: &str, rels: Vec<PreservedRel>| PreservedPart {
        name: name.into(),
        content_type: content_type.into(),
        data: Arc::from(xml.as_bytes()),
        rels,
        ..Default::default()
    };
    let rel =
        |id: &str, kind: &str, target: &str, external: bool| PreservedRel { id: id.into(), rel_type: office(kind), target: target.into(), external };
    let mut s = Session::new();
    s.new_workbook();
    s.execute("range.setValues", json!({"range": "A1", "values": [["Region", "Sales"], ["North", 120], ["South", 80]]})).unwrap();
    s.execute("selection.set", json!({"range": "A1:B3"})).unwrap();
    s.execute("insert.chart", json!({"type": "column", "title": "Sales", "at": "D2"})).unwrap();
    s.execute("home.insertSheet", json!({"name": "Second"})).unwrap();
    let mut wb = read(&xlsx(&s.doc().unwrap().wb));
    let charts = wb.sheets.iter().position(|sheet| !sheet.charts.is_empty()).unwrap();
    let mut kept = (**wb.sheets[charts].preserved.as_ref().expect("the chart's part is kept")).clone();
    let xml = String::from_utf8(kept.charts[0].parts[0].data.to_vec()).unwrap();
    kept.charts[0].parts[0].data = xml.replace("<c:chart>", "<c:date1904 val=\"0\"/><c:chart>").into_bytes().into();
    Arc::make_mut(&mut wb.sheets[charts]).preserved = Some(Arc::new(kept));
    let link = r#"<externalLink xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><externalBook r:id="rId1"><sheetNames><sheetName val="Prices"/></sheetNames></externalBook></externalLink>"#;
    let sheetml = |kind: &str| format!("application/vnd.openxmlformats-officedocument.spreadsheetml.{kind}+xml");
    wb.preserved = Some(Arc::new(Preserved {
        rels: vec![
            rel("custom1", "customXml", "customXml/item1.xml", false),
            rel("link1", "externalLink", "xl/externalLinks/externalLink1.xml", false),
            rel("data1", "connections", "xl/connections.xml", false),
        ],
        parts: vec![
            part("customXml/item1.xml", "application/xml", "<note/>", vec![]),
            part("xl/externalLinks/externalLink1.xml", &sheetml("externalLink"), link, vec![rel("rId1", "externalLinkPath", "prices.xlsx", true)]),
            part(
                "xl/connections.xml",
                &sheetml("connections"),
                r#"<connections xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><connection id="1" name="Data" type="6" refreshedVersion="6"/></connections>"#,
                vec![],
            ),
        ],
        elements: vec![PreservedXml {
            slot: "externalReferences".into(),
            xml: r#"<externalReferences xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><externalReference r:id="link1"/></externalReferences>"#.into(),
        }],
        ..Default::default()
    }));
    let second = wb.sheets.iter().position(|sheet| sheet.name == "Second").unwrap();
    Arc::make_mut(&mut wb.sheets[second]).preserved = Some(Arc::new(Preserved {
        rels: vec![
            rel("query1", "queryTable", "xl/queryTables/queryTable1.xml", false),
            rel("print1", "printerSettings", "xl/printerSettings/printerSettings1.bin", false),
        ],
        parts: vec![
            part(
                "xl/queryTables/queryTable1.xml",
                &sheetml("queryTable"),
                r#"<queryTable xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" name="ExternalData_1" connectionId="1"/>"#,
                vec![],
            ),
            part(
                "xl/printerSettings/printerSettings1.bin",
                "application/vnd.openxmlformats-officedocument.spreadsheetml.printerSettings",
                "a printer",
                vec![],
            ),
        ],
        elements: vec![PreservedXml { slot: "pageSetup".into(), xml: "print1".into() }],
        ..Default::default()
    }));
    let whole = PreservedTableStyleElement { kind: "wholeTable".into(), size: None, dxf: Some(0) };
    wb.preserved_table_styles = Some(Arc::new(PreservedTableStyles {
        default_table: Some("Accent".into()),
        styles: vec![PreservedTableStyle { name: "Accent".into(), table: Some(true), pivot: Some(false), elements: vec![whole] }],
        dxfs: vec![(r#"<dxf xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><font><b/></font></dxf>"#.into(), None)],
        ..Default::default()
    }));
    xlsx(&wb)
}

#[test]
fn an_export_keeps_the_parts_of_the_file_gridcraft_does_not_edit() {
    let file = with_file_parts();
    let before = read(&file);
    let parts = before.preserved.as_ref().map_or(0, |p| p.parts.len());
    assert_eq!((parts, before.preserved_table_styles.is_some()), (3, true), "the file holds them");
    let of_sheets: Vec<_> = before.sheets.iter().filter_map(|sheet| sheet.preserved.as_ref()).map(|p| (p.charts.len(), p.parts.len())).collect();
    assert!(of_sheets.contains(&(1, 0)) && of_sheets.contains(&(0, 2)), "and so do its sheets: {of_sheets:?}");

    let room = import(&file, &Limits::default()).unwrap();
    assert!(!room.left_out.iter().any(|said| said.contains("GridCraft doesn't")), "{:?}", room.left_out);
    // What a save of the opened file writes, with no room between.
    let saved = read(&xlsx(&before));
    let back = read(&export(&room.snapshot, &room.media, &Limits::default()).unwrap());
    assert_eq!(back.preserved, saved.preserved);
    assert_eq!(back.preserved_table_styles, saved.preserved_table_styles);
    for (back, saved) in back.sheets.iter().zip(&saved.sheets) {
        assert_eq!(back.preserved, saved.preserved, "{}", saved.name);
    }
}

#[test]
fn an_export_without_the_bytes_of_the_file_parts_is_refused() {
    let room = import(&with_file_parts(), &Limits::default()).unwrap();
    let [(hash, _)] = &room.media[..] else { panic!("one blob: {}", room.media.len()) };
    assert_eq!(media_refs(&room.snapshot).unwrap(), std::slice::from_ref(hash));
    assert!(matches!(export(&room.snapshot, &[], &Limits::default()), Err(Error::MissingMedia(h)) if h == [hash.clone()]));
}

#[test]
fn an_export_of_file_parts_that_do_not_read_is_refused() {
    let picture = import(&xlsx(&with_picture()), &Limits::default()).unwrap();
    // The hash of bytes that are no file parts, and a name that is no hash.
    for named in [picture.media[0].0.as_str(), "elsewhere"] {
        let doc = gridcraft_engine::collab::loro::LoroDoc::new();
        doc.import(&picture.snapshot).unwrap();
        doc.get_map("meta").insert("file_parts", named).unwrap();
        doc.commit();
        let snapshot = doc.export(gridcraft_engine::collab::loro::ExportMode::Snapshot).unwrap();
        assert!(matches!(export(&snapshot, &picture.media, &Limits::default()), Err(Error::FileParts)), "{named}");
    }
}
