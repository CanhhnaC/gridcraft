//! What a file holds that GridCraft doesn't edit, in a room: everyone in it can save a file that
//! still has it.

use std::sync::Arc;

use gridcraft_engine::collab::{FILE_PARTS_UNREADABLE, Link};
use gridcraft_engine::model::preserved::{Preserved, PreservedChart, PreservedPart, PreservedRel, PreservedXml};
use gridcraft_engine::model::{Sheet, Workbook};
use gridcraft_engine::{DocState, Session, Trust, UiRequest, io};
use serde_json::json;

use super::collab_room::{Peer, exchange, settle};

const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

/// One custom XML part, reached from its owner.
fn custom_xml(name: &str) -> Arc<Preserved> {
    let rel = PreservedRel {
        id: "custom1".into(),
        rel_type: "http://schemas.openxmlformats.org/officeDocument/2006/relationships/customXml".into(),
        target: name.into(),
        external: false,
    };
    let part =
        PreservedPart { name: name.into(), content_type: "application/xml".into(), data: Arc::from(&b"<note/>"[..]), ..PreservedPart::default() };
    Arc::new(Preserved { rels: vec![rel], parts: vec![part], ..Preserved::default() })
}

/// A session with a workbook of two sheets, which `edit` gives its file's parts.
fn opened(edit: impl FnOnce(&mut Workbook)) -> Session {
    let mut s = Session::new();
    s.new_workbook();
    s.execute("home.insertSheet", json!({"name": "Two"})).unwrap();
    edit(Arc::make_mut(&mut s.doc_mut().unwrap().wb));
    s
}

fn with_parts() -> Session {
    opened(|wb| {
        wb.preserved = Some(custom_xml("customXml/item1.xml"));
        let two = wb.sheets.iter().position(|sheet| sheet.name == "Two").unwrap();
        Arc::make_mut(&mut wb.sheets[two]).preserved = Some(custom_xml("customXml/item2.xml"));
    })
}

fn sheet<'a>(p: &'a Peer, name: &str) -> &'a Sheet {
    p.wb().sheets.iter().find(|sheet| sheet.name == name).expect("the sheet")
}

fn has_parts(p: &Peer) -> bool {
    p.wb().preserved == Some(custom_xml("customXml/item1.xml")) && sheet(p, "Two").preserved == Some(custom_xml("customXml/item2.xml"))
}

fn told(s: &mut Session) -> Vec<String> {
    s.take_ui_requests().into_iter().filter_map(|r| if let UiRequest::Message(m) = r { Some(m) } else { None }).collect()
}

/// A room its person joined by themselves, with none of the bytes the document names.
fn join_without_bytes(snapshot: &[u8]) -> Peer {
    let (mut s, link) = (Session::new(), Link::new());
    s.collab_verify = true;
    link.import(snapshot).unwrap();
    let i = s.collab_join(link.clone(), "Room").unwrap();
    let doc = s.documents()[i].uid;
    Peer { s, doc, link }
}

#[test]
fn the_parts_reach_a_co_editor_when_their_bytes_do() {
    let mut first = Peer::seed_from(with_parts());
    assert_eq!(told(&mut first.s), Vec::<String>::new(), "nothing is left out");
    let media = first.link.take_media();
    let [(hash, bytes)] = &media[..] else { panic!("one blob: {}", media.len()) };

    let mut second = join_without_bytes(&first.snapshot());
    assert_eq!(told(&mut second.s), Vec::<String>::new());
    assert_eq!(second.link.missing_media(), std::slice::from_ref(hash));
    assert!(!has_parts(&second));
    second.run("cell.set", json!({"cell": "A1", "input": "typed before they came"})).unwrap();

    assert!(second.link.put_media(hash, bytes.to_vec()));
    second.s.collab_sync();
    second.check("the bytes");
    assert!(has_parts(&second));
    assert!(second.link.missing_media().is_empty());
    assert_eq!(second.value(second.wb().active_sheet(), "A1").display(), "typed before they came");
    second.take();
    second.s.collab_sync();
    assert!(!second.link.has_local(), "taking them writes nothing to the room");
}

#[test]
fn the_parts_reach_someone_who_joined_before_the_rooms_first_update() {
    let first = Peer::seed_from(with_parts());
    let mut second = join_without_bytes(&Link::new().snapshot().unwrap());
    let update = first.take().unwrap();
    second.receive(&update);
    assert!(has_parts(&second));
}

#[test]
fn a_deleted_sheet_brought_back_has_its_parts_again() {
    let first = Peer::seed_from(with_parts());
    first.take();
    let second = Peer::join(&first.snapshot());
    let mut p = [first, second];
    for who in [0, 1] {
        p[who].run("sheet.activate", json!({"sheet": "Two"})).unwrap();
        p[who].run("home.deleteSheet", json!({})).unwrap();
        settle(&mut p);
        assert!(p.iter().all(|p| p.wb().sheets.len() == 1), "deleted for both");
        p[who].run("edit.undo", json!({})).unwrap();
        exchange(&mut p);
        assert!(p.iter().all(has_parts), "undone by {who}");
    }
}

#[test]
fn parts_that_could_not_be_written_to_a_file_stay_behind_and_that_is_said() {
    let left_out = |parts: Preserved| {
        let mut s = opened(|wb| wb.preserved = Some(Arc::new(parts)));
        let link = Link::new();
        let left_out = s.collab_seed(link.clone()).unwrap();
        assert!(link.take_media().is_empty(), "no blob");
        left_out
    };
    let said = ["parts of the file GridCraft doesn't edit, which a file saved from the room won't have"];
    assert_eq!(left_out((*custom_xml("../item1.xml")).clone()), said);
    let broken = PreservedXml { slot: "externalReferences".into(), xml: "<externalReferences>".into() };
    assert_eq!(left_out(Preserved { elements: vec![broken], ..Preserved::default() }), said);
    // The room holds this one itself.
    let version = PreservedXml { slot: "fileVersion".into(), xml: "<fileVersion/>".into() };
    assert_eq!(left_out(Preserved { elements: vec![version], ..Preserved::default() }), Vec::<String>::new());
}

#[test]
fn a_blob_that_does_not_read_is_told_and_changes_nothing() {
    let mut first = Peer::seed_from(opened(|_| {}));
    first.run("insert.picture", json!({"base64": PNG, "at": "C3"})).unwrap();
    let (hash, picture) = first.link.take_media().remove(0);
    first.link.doc().get_map("meta").insert("file_parts", hash.as_str()).unwrap();
    first.link.doc().commit();
    let mut second = join_without_bytes(&first.snapshot());
    assert!(second.link.put_media(&hash, picture.to_vec()));
    second.s.collab_sync();
    second.check("the bytes");
    assert_eq!(told(&mut second.s), [FILE_PARTS_UNREADABLE]);
    assert!(second.wb().preserved.is_none());
    second.s.collab_sync();
    assert_eq!(told(&mut second.s), Vec::<String>::new(), "once");
}

#[test]
fn only_a_chart_the_model_does_not_write_the_same_needs_a_blob() {
    let blobs = |edit: fn(&mut PreservedChart)| {
        let mut s = Session::new();
        s.new_workbook();
        s.execute("range.setValues", json!({"range": "A1", "values": [["Region", "Sales"], ["North", 120], ["South", 80]]})).unwrap();
        s.execute("selection.set", json!({"range": "A1:B3"})).unwrap();
        s.execute("insert.chart", json!({"type": "column", "title": "Sales", "at": "D2"})).unwrap();
        let file = io::save_bytes(&s.doc().unwrap().wb, "book.xlsx").unwrap();
        let (mut wb, _) = io::open_bytes("book.xlsx", &file).unwrap();
        let mut kept = (**wb.sheets[0].preserved.as_ref().expect("the chart's part is kept")).clone();
        assert_eq!(kept.charts.len(), 1);
        edit(&mut kept.charts[0]);
        let charts = kept.charts.clone();
        Arc::make_mut(&mut wb.sheets[0]).preserved = Some(Arc::new(kept));
        let mut s = Session::new();
        s.add_document(DocState::new(wb, None, "book".into(), Trust::FromFile));
        let first = Peer::seed_from(s);
        assert_eq!(first.link.missing_media(), Vec::<String>::new());
        first.take();
        let second = Peer::join(&first.snapshot());
        second.wb().sheets[0].preserved.as_ref().map(|p| p.charts == charts)
    };
    assert_eq!(blobs(|_| {}), None, "written the same from the model");
    let restyled = blobs(|k| {
        let xml = String::from_utf8(k.parts[0].data.to_vec()).unwrap();
        k.parts[0].data = xml.replace("<c:chart>", "<c:chart><c:dispBlanksAs val=\"zero\"/>").into_bytes().into();
    });
    assert_eq!(restyled, Some(true), "the chart's own XML came along");
    let with_style = blobs(|k| {
        let mut style = k.parts[0].clone();
        style.name = "xl/charts/style1.xml".into();
        k.parts.push(style);
    });
    assert_eq!(with_style, Some(true), "and so did its style part");
}
