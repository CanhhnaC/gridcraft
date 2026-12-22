//! Sessions co-editing one workbook through their replicas, with the main check on: after every
//! flush and every apply, each session's model equals a model read fresh from its document. The
//! pictures' bytes go through a store of the test's own, as a room's media store holds them.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use gridcraft_engine::collab::{Link, Mode, Presence, READ_ONLY};
use gridcraft_engine::core::{CellRef, MAX_COLS, MAX_ROWS, RangeRef, Value};
use gridcraft_engine::model::Workbook;
use gridcraft_engine::{Session, UiRequest};
use serde_json::{Value as Json, json};

thread_local! {
    static MEDIA: RefCell<HashMap<String, Arc<Vec<u8>>>> = RefCell::new(HashMap::new());
}

/// Hands `link` the bytes of every picture in the test's store.
fn fetch_media(link: &Link) {
    MEDIA.with(|m| {
        for (hash, bytes) in m.borrow().iter() {
            assert!(link.put_media(hash, bytes.to_vec()), "bytes for their hash");
        }
    });
}

pub struct Peer {
    pub s: Session,
    pub doc: u64,
    pub link: Link,
}

impl Peer {
    pub fn seed(sample: Option<&str>) -> Peer {
        let mut s = Session::new();
        s.collab_verify = true;
        match sample {
            Some(sample) => {
                s.execute("file.new", json!({"sample": sample})).expect("sample opens");
            }
            None => {
                s.new_workbook();
            }
        }
        let link = Link::new();
        s.collab_seed(link.clone()).expect("seed");
        let doc = s.doc().expect("a document").uid;
        let peer = Peer { s, doc, link };
        peer.check("seed");
        peer
    }

    pub fn join(snapshot: &[u8]) -> Peer {
        let mut s = Session::new();
        s.collab_verify = true;
        let link = Link::new();
        link.import(snapshot).expect("snapshot");
        fetch_media(&link);
        let i = s.collab_join(link.clone(), "Room").expect("join");
        let doc = s.documents()[i].uid;
        let peer = Peer { s, doc, link };
        peer.check("join");
        peer
    }

    pub fn snapshot(&self) -> Vec<u8> {
        self.link.snapshot().expect("snapshot")
    }

    pub fn run(&mut self, id: &str, params: Json) -> Result<Json, String> {
        let r = self.s.execute(id, params).map_err(|e| e.to_string());
        self.check(id);
        r
    }

    /// This session's update, its pictures' bytes put in the store first.
    pub fn take(&self) -> Option<Vec<u8>> {
        let media = self.link.take_media();
        MEDIA.with(|m| m.borrow_mut().extend(media));
        self.link.take_local()
    }

    pub fn receive(&mut self, bytes: &[u8]) {
        self.s.collab_sync();
        fetch_media(&self.link);
        let own = self.own_ops();
        self.s.collab_import(self.doc, bytes).expect("import");
        assert_eq!(self.own_ops(), own, "an apply wrote to the document");
        self.check("receive");
    }

    fn own_ops(&self) -> i32 {
        self.link.doc().oplog_vv().get(&self.link.peer()).copied().unwrap_or(0)
    }

    /// The main check, and that every selection the session keeps is one: an area on the grid
    /// holding the active cell.
    pub fn check(&self, at: &str) {
        let v = &self.s.collab_violations;
        assert!(v.is_empty(), "{at}: the main check failed: {v:?}");
        for d in self.s.documents() {
            for sel in std::iter::once(&d.selection).chain(&d.sheet_selections) {
                let fits = |r: &RangeRef| r.start.row <= r.end.row && r.start.col <= r.end.col && r.end.row < MAX_ROWS && r.end.col < MAX_COLS;
                assert!(sel.ranges.iter().all(fits) && sel.current().contains(sel.active), "{at}: selection {sel:?}");
            }
        }
    }

    pub fn wb(&self) -> &Workbook {
        &self.s.documents()[self.s.document_index(self.doc).expect("the document")].wb
    }

    pub fn value(&self, sheet: usize, a1: &str) -> Value {
        let at = CellRef::parse(a1).expect("a cell");
        self.wb().sheet(sheet).and_then(|s| s.cells.get(at)).map(|c| c.value.clone()).unwrap_or(Value::Empty)
    }
}

pub fn exchange(peers: &mut [Peer]) {
    let updates: Vec<(usize, Vec<u8>)> = peers.iter().enumerate().filter_map(|(i, p)| p.take().map(|b| (i, b))).collect();
    for (from, bytes) in &updates {
        for (to, p) in peers.iter_mut().enumerate() {
            if to != *from {
                p.receive(bytes);
            }
        }
    }
}

/// Exchanges until no session has anything left to send, each syncing first, as a room does
/// between edits.
pub fn settle(peers: &mut [Peer]) {
    for _ in 0..8 {
        for p in peers.iter_mut() {
            p.s.collab_sync();
            p.check("sync");
        }
        if !peers.iter().any(|p| p.link.has_local()) {
            return;
        }
        exchange(peers);
    }
    panic!("the room did not settle");
}

fn pair() -> (Peer, Peer) {
    let a = Peer::seed(None);
    a.take();
    let b = Peer::join(&a.snapshot());
    (a, b)
}

#[test]
fn an_edit_and_its_formula_reach_the_other_session() {
    let (mut a, mut b) = pair();
    a.run("cell.set", json!({"cell": "A1", "input": "5"})).unwrap();
    a.run("cell.set", json!({"cell": "A2", "input": "=A1*2"})).unwrap();
    b.receive(&a.take().unwrap());
    assert_eq!(b.value(0, "A2"), Value::Number(10.0), "the remote formula is calculated");
    b.run("cell.set", json!({"cell": "A1", "input": "7"})).unwrap();
    a.receive(&b.take().unwrap());
    assert_eq!(a.value(0, "A2"), Value::Number(14.0), "a remote edit recalculates what depends on it");
}

#[test]
fn the_main_check_catches_a_model_that_left_its_document() {
    let (mut a, _b) = pair();
    a.run("cell.set", json!({"cell": "A1", "input": "1"})).unwrap();
    let doc = a.link.doc();
    let id = doc.get_movable_list("sheets").get(0).and_then(|v| v.into_value().ok()).and_then(|v| v.into_string().ok()).unwrap().to_string();
    doc.get_map(&*format!("cells:{id}:0:0")).insert("0,0", "n:2").unwrap();
    doc.commit();
    a.s.execute("cell.set", json!({"cell": "B1", "input": "x"})).unwrap();
    assert!(a.s.collab_violations.iter().any(|v| v.contains("(0, 0)")), "{:?}", a.s.collab_violations);
}

#[test]
fn a_remote_change_makes_no_undo_step() {
    let (mut a, mut b) = pair();
    a.run("cell.set", json!({"cell": "B2", "input": "x"})).unwrap();
    b.receive(&a.take().unwrap());
    let d = b.s.doc().unwrap();
    assert!(d.undo.is_empty() && d.redo.is_empty());
}

#[test]
fn inserted_rows_and_shifted_cells_reach_the_other_session() {
    let (a, b) = pair();
    let mut p = [a, b];
    p[0].run("range.setValues", json!({"range": "A1", "values": [[1, 2], [3, 4]]})).unwrap();
    p[0].run("home.insertRows", json!({"rows": "1"})).unwrap();
    p[0].run("home.deleteColumns", json!({"cols": "A"})).unwrap();
    exchange(&mut p);
    assert_eq!(p[1].value(0, "A2"), Value::Number(2.0));
    assert_eq!(p[1].value(0, "A3"), Value::Number(4.0));
    p[0].run("range.setValues", json!({"range": "A1", "values": [[1, 2], [3, 4]]})).unwrap();
    p[0].run("home.insertCells", json!({"range": "A1", "shift": "down"})).unwrap();
    exchange(&mut p);
    assert_eq!(p[1].value(0, "A2"), Value::Number(1.0));
    assert_eq!(p[1].value(0, "A3"), Value::Number(3.0));
    assert_eq!(p[1].value(0, "B1"), Value::Number(2.0));
}

#[test]
fn a_read_only_session_takes_changes_and_refuses_edits() {
    let (a, b) = pair();
    let mut p = [a, b];
    let doc = p[1].doc;
    p[1].s.collab_set_read_only(doc, true);
    assert_eq!(p[1].s.collab_mode(doc), Mode::Read);
    let err = p[1].run("cell.set", json!({"cell": "C3", "input": "no"})).unwrap_err();
    assert!(err.contains(READ_ONLY), "{err}");
    p[1].run("selection.set", json!({"range": "D4"})).unwrap();
    p[0].run("cell.set", json!({"cell": "C3", "input": "yes"})).unwrap();
    exchange(&mut p);
    assert_eq!(p[1].value(0, "C3"), Value::Text("yes".into()));
    assert!(p[1].take().is_none(), "a read-only session sends nothing");
}

#[test]
fn an_open_group_holds_back_remote_changes_and_its_rollback_keeps_them() {
    let (a, b) = pair();
    let mut p = [a, b];
    p[1].run("cell.set", json!({"cell": "A1", "input": "remote"})).unwrap();
    let remote = p[1].take().unwrap();
    let token = p[0].s.group_begin("Grouped").unwrap();
    p[0].run("cell.set", json!({"cell": "B1", "input": "local"})).unwrap();
    p[0].s.collab_import(p[0].doc, &remote).unwrap();
    assert_eq!(p[0].value(0, "A1"), Value::Empty, "nothing applies while the group is open");
    assert!(p[0].take().is_none(), "nothing is sent while the group is open");
    p[0].s.group_rollback(token).unwrap();
    p[0].check("rollback");
    assert_eq!(p[0].value(0, "A1"), Value::Text("remote".into()), "the remote edit applies when the group ends");
    assert_eq!(p[0].value(0, "B1"), Value::Empty, "the rolled-back edit is gone");
    assert!(p[0].take().is_none(), "a rolled-back edit is never sent");
}

#[test]
fn sheets_added_renamed_and_moved_reach_the_other_session() {
    let (a, b) = pair();
    let mut p = [a, b];
    p[0].run("home.insertSheet", json!({"name": "Plan"})).unwrap();
    p[0].run("cell.set", json!({"cell": "A1", "input": "=Sheet1!A1+1"})).unwrap();
    p[1].run("cell.set", json!({"cell": "A1", "input": "41"})).unwrap();
    exchange(&mut p);
    let plan = p[1].wb().sheet_index("Plan").unwrap();
    assert_eq!(p[1].value(plan, "A1"), Value::Number(42.0));
    p[1].run("sheet.rename", json!({"sheet": "Plan", "name": "Budget"})).unwrap();
    p[1].run("sheet.move", json!({"sheet": "Budget", "to": 0})).unwrap();
    exchange(&mut p);
    let names = |peer: &Peer| peer.wb().sheets.iter().map(|s| s.name.clone()).collect::<Vec<_>>();
    assert_eq!(names(&p[0]), names(&p[1]));
    assert_eq!(names(&p[0])[0], "Budget");
}

#[test]
fn deleting_the_sheet_another_session_is_on_moves_it_to_a_sheet_that_exists() {
    let (a, b) = pair();
    let mut p = [a, b];
    p[0].run("home.insertSheet", json!({"name": "Temp"})).unwrap();
    exchange(&mut p);
    p[1].run("sheet.activate", json!({"sheet": "Temp"})).unwrap();
    p[1].run("selection.set", json!({"range": "C3"})).unwrap();
    p[0].run("home.deleteSheet", json!({"sheet": "Temp"})).unwrap();
    exchange(&mut p);
    let wb = p[1].wb();
    assert!(wb.active_sheet() < wb.sheets.len());
    assert_eq!(wb.sheets.len(), 1);
}

#[test]
fn a_command_that_panics_sends_nothing() {
    gridcraft_engine::register_test_command("test.collabPanic", |s, _| {
        let d = s.doc_mut()?;
        std::sync::Arc::make_mut(&mut d.wb).sheet_mut(0).unwrap().set_value(CellRef::new(0, 0), Value::Number(1.0));
        panic!("half done");
    });
    let (mut a, _b) = pair();
    assert!(a.run("test.collabPanic", json!({})).is_err());
    assert_eq!(a.value(0, "A1"), Value::Empty);
    assert!(a.take().is_none());
}

#[test]
fn presence_names_the_sheet_by_its_room_id() {
    let (a, b) = pair();
    let mut p = [a, b];
    p[0].run("home.insertSheet", json!({"name": "Two"})).unwrap();
    exchange(&mut p);
    p[0].run("selection.set", json!({"range": "C5"})).unwrap();
    let bytes = p[0].s.collab_presence(p[0].doc).unwrap().to_bytes();
    let seen = Presence::from_bytes(&bytes).unwrap();
    assert_eq!(seen.cell, CellRef::parse("C5").unwrap());
    let at = p[1].s.collab_sheet_index(p[1].doc, &seen.sheet).unwrap();
    assert_eq!(p[1].wb().sheets[at].name, p[0].wb().sheets[p[0].wb().active_sheet()].name);
}

#[test]
fn seeding_tells_the_person_what_co_editors_wont_get() {
    let mut s = Session::new();
    s.new_workbook();
    std::sync::Arc::make_mut(&mut s.doc_mut().unwrap().wb).macros_unread = std::sync::Arc::new(vec![json!({"name": "Later"})]);
    s.take_ui_requests();
    let left_out = s.collab_seed(Link::new()).unwrap();
    assert_eq!(left_out, ["macros from a newer GridCraft"]);
    let told = s.take_ui_requests().into_iter().any(|r| matches!(r, UiRequest::Message(m) if m.contains("macros from a newer GridCraft")));
    assert!(told, "the person is told, not only the caller");
    let link = Link::new();
    link.import(&s.collab_link(s.doc().unwrap().uid).unwrap().snapshot().unwrap()).unwrap();
    let mut joiner = Session::new();
    joiner.collab_join(link, "Room").unwrap();
    let told = joiner
        .take_ui_requests()
        .into_iter()
        .any(|r| matches!(r, UiRequest::Message(m) if m == "This shared workbook leaves out macros from a newer GridCraft."));
    assert!(told, "everyone who joins is told too");
}

#[test]
fn a_kept_part_is_left_out_but_the_name_of_the_app_that_wrote_the_file_is_not() {
    use gridcraft_engine::model::preserved::{Preserved, PreservedXml};
    let kept = |slot: &str| {
        let mut s = Session::new();
        s.new_workbook();
        let element = PreservedXml { slot: slot.into(), xml: "<x/>".into() };
        let wb = std::sync::Arc::make_mut(&mut s.doc_mut().unwrap().wb);
        wb.preserved = Some(Arc::new(Preserved { elements: vec![element], ..Preserved::default() }));
        s.collab_seed(Link::new()).unwrap()
    };
    assert_eq!(kept("fileVersion"), Vec::<String>::new());
    assert_eq!(kept("externalReferences"), ["parts of the file GridCraft doesn\x27t edit, kept only for saving it again"]);
}

#[test]
fn a_chart_gridcraft_wrote_is_not_left_out_and_one_whose_file_holds_more_is() {
    use gridcraft_engine::model::preserved::PreservedChart;
    use gridcraft_engine::{DocState, Trust, io};
    let seeded = |edit: fn(&mut PreservedChart)| {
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
        Arc::make_mut(&mut wb.sheets[0]).preserved = Some(Arc::new(kept));
        let mut s = Session::new();
        s.add_document(DocState::new(wb, None, "book".into(), Trust::FromFile));
        s.collab_seed(Link::new()).unwrap()
    };
    let details = ["chart details GridCraft doesn't hold, such as fonts, point colours and axis bounds"];
    assert_eq!(seeded(|_| {}), Vec::<String>::new());
    assert_eq!(
        seeded(|k| {
            let xml = String::from_utf8(k.parts[0].data.to_vec()).unwrap();
            k.parts[0].data = xml.replace("<c:chart>", "<c:chart><c:dispBlanksAs val=\"zero\"/>").into_bytes().into();
        }),
        details
    );
    assert_eq!(
        seeded(|k| {
            let mut style = k.parts[0].clone();
            style.name = "xl/charts/style1.xml".into();
            k.parts.push(style);
        }),
        details
    );
}

#[test]
fn joining_replaces_an_untouched_blank_workbook_only() {
    let (a, _b) = pair();
    let room = || {
        let link = Link::new();
        link.import(&a.snapshot()).unwrap();
        link
    };
    let mut blank = Session::new();
    blank.new_workbook();
    let i = blank.collab_join(room(), "Room").unwrap();
    assert_eq!((i, blank.documents().len()), (0, 1), "the blank Book1 gave way to the room");
    let mut busy = Session::new();
    busy.new_workbook();
    busy.execute("cell.set", json!({"cell": "A1", "input": "mine"})).unwrap();
    busy.collab_join(room(), "Room").unwrap();
    assert_eq!(busy.documents().len(), 2, "a workbook with content stays open");
}

#[test]
fn hostile_bytes_and_updates_never_panic_the_engine() {
    use gridcraft_engine::collab::loro::{ExportMode, LoroDoc, LoroMap};
    let (mut a, _b) = pair();
    for bytes in [&b""[..], b"\x00\x01", &[0xff; 40]] {
        assert!(a.s.collab_import(a.doc, bytes).is_err());
    }
    let attacks: [fn(&LoroDoc, &str); 6] = [
        |d, id| d.get_map(&*format!("cells:{id}:0:0")).insert("0,0", "{\"v\":{\"t\":\"Nope\"}}").map(drop).unwrap(),
        |d, id| d.get_map(&*format!("cells:{id}:0:0")).insert("1,1", "=SUM(").map(drop).unwrap(),
        |d, id| d.get_map(&*format!("cells:{id}:0:0")).insert_container("2,2", LoroMap::new()).map(drop).unwrap(),
        |d, id| d.get_map(&*format!("sheet:{id}")).insert("merges", "[[1]]").map(drop).unwrap(),
        |d, _| d.get_map("workbook").insert("names", "{\"oops\":1}").map(drop).unwrap(),
        |d, _| d.get_movable_list("sheets").push("ghost.9").map(drop).unwrap(),
    ];
    for attack in attacks {
        let doc = LoroDoc::new();
        doc.import(&a.snapshot()).unwrap();
        let id = doc.get_movable_list("sheets").get(0).and_then(|v| v.into_value().ok()).and_then(|v| v.into_string().ok()).unwrap().to_string();
        let from = doc.oplog_vv();
        attack(&doc, &id);
        doc.commit();
        a.receive(&doc.export(ExportMode::updates(&from)).unwrap());
        assert!(a.s.collab_stopped(a.doc).is_none());
        a.run("cell.set", json!({"cell": "E5", "input": "still works"})).unwrap();
        a.take();
    }
}
