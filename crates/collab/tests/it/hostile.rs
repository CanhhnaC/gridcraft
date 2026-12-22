//! What another replica sends is untrusted: bytes that aren't an update, and updates that put
//! anything at all where the schema expects a sheet, a field or a cell, never panic a replica, and
//! its model stays equal to what its document reads as.

use std::sync::Arc;

use gridcraft_collab::loro::{ExportMode, LoroDoc, LoroMap, LoroValue};
use gridcraft_collab::{Error, Link, Replica};
use gridcraft_core::{CellRef, Value};
use gridcraft_model::Workbook;

use crate::peer::Peer;

fn victim() -> Peer {
    let mut wb = Workbook::new();
    let s = Arc::make_mut(&mut wb.sheets[0]);
    s.set_value(CellRef::new(0, 0), Value::Number(1.0));
    s.set_value(CellRef::new(150, 2), Value::Text("x".into()));
    Peer::seed(wb)
}

fn attack(peer: &Peer, f: impl FnOnce(&LoroDoc, &str)) -> Vec<u8> {
    let doc = LoroDoc::new();
    doc.import(&peer.snapshot()).unwrap();
    let id = match doc.get_movable_list("sheets").get(0).and_then(|v| v.into_value().ok()) {
        Some(LoroValue::String(s)) => s.to_string(),
        _ => panic!("a sheet id"),
    };
    let from = doc.oplog_vv();
    f(&doc, &id);
    doc.commit();
    doc.export(ExportMode::updates(&from)).unwrap()
}

fn cells(doc: &LoroDoc, id: &str, tile: (u32, u32)) -> LoroMap {
    doc.get_map(&*format!("cells:{id}:{}:{}", tile.0, tile.1))
}

fn map(doc: &LoroDoc, root: &str, id: &str) -> LoroMap {
    doc.get_map(&*format!("{root}:{id}"))
}

#[test]
fn bytes_that_are_not_an_update_are_refused() {
    let peer = victim();
    for bytes in [&b""[..], b"\x00", b"garbage that is not loro", &[0xff; 64], &peer.snapshot()[..20]] {
        assert!(peer.replica.link().import(bytes).is_err(), "{bytes:?}");
    }
}

type Attack = Box<dyn Fn(&LoroDoc, &str)>;

#[test]
fn hostile_updates_leave_a_working_replica() {
    let attacks: Vec<(&str, Attack)> = vec![
        ("a cell that is a number, not text", Box::new(|d, id| cells(d, id, (0, 0)).insert("0,0", 5).map(drop).unwrap())),
        ("cell text that decodes to nothing", Box::new(|d, id| cells(d, id, (0, 0)).insert("0,0", "zz").map(drop).unwrap())),
        ("cell JSON that isn't a cell", Box::new(|d, id| cells(d, id, (0, 0)).insert("0,1", "{\"v\":{\"t\":\"Nope\"}}").map(drop).unwrap())),
        ("a cell key that isn't one", Box::new(|d, id| cells(d, id, (0, 0)).insert("not a key", "n:1").map(drop).unwrap())),
        ("a cell outside the grid", Box::new(|d, id| cells(d, id, (0, 0)).insert("99999999,0", "n:1").map(drop).unwrap())),
        ("a cell in the wrong tile", Box::new(|d, id| cells(d, id, (0, 0)).insert("150,0", "n:1").map(drop).unwrap())),
        ("a style that doesn't exist", Box::new(|d, id| cells(d, id, (0, 0)).insert("2,2", "nffffffffffffffff:1").map(drop).unwrap())),
        ("a container where a cell goes", Box::new(|d, id| cells(d, id, (0, 0)).insert_container("3,3", LoroMap::new()).map(drop).unwrap())),
        ("cells of a sheet nobody has", Box::new(|d, _| cells(d, "nobody.0", (0, 0)).insert("0,0", "n:1").map(drop).unwrap())),
        ("a sheet id that is a number", Box::new(|d, _| d.get_movable_list("sheets").push(7).unwrap())),
        ("a sheet listed twice", Box::new(|d, id| d.get_movable_list("sheets").push(id).unwrap())),
        ("an empty sheet id", Box::new(|d, _| d.get_movable_list("sheets").push("").unwrap())),
        ("a sheet with no name", Box::new(|d, _| d.get_movable_list("sheets").push("ghost.1").unwrap())),
        ("a name that isn't allowed", Box::new(|d, id| d.get_map(&*format!("sheet:{id}")).insert("name", "a/b:c*").map(drop).unwrap())),
        ("a name that is a number", Box::new(|d, id| d.get_map(&*format!("sheet:{id}")).insert("name", 3).map(drop).unwrap())),
        ("a sheet field that isn't JSON", Box::new(|d, id| d.get_map(&*format!("sheet:{id}")).insert("merges", "{oops").map(drop).unwrap())),
        ("a sheet field of the wrong shape", Box::new(|d, id| d.get_map(&*format!("sheet:{id}")).insert("cols", "[1,2]").map(drop).unwrap())),
        (
            "a line style that doesn't exist",
            Box::new(|d, id| {
                map(d, "colfmt", id).insert("1", r#"{"size":9.0,"hidden":false,"outline":0,"collapsed":false,"style":"0123"}"#).map(drop).unwrap()
            }),
        ),
        ("a line format that isn't JSON", Box::new(|d, id| map(d, "rowfmt", id).insert("2", "{oops").map(drop).unwrap())),
        ("a line format for a line that isn't one", Box::new(|d, id| map(d, "rowfmt", id).insert("x.y", "{}").map(drop).unwrap())),
        ("a line record that isn't one", Box::new(|d, id| map(d, "rows", id).insert("ab.1", "nonsense").map(drop).unwrap())),
        ("a line record under a line id that isn't one", Box::new(|d, id| map(d, "rows", id).insert("zz", "^;1").map(drop).unwrap())),
        (
            "line records in a cycle",
            Box::new(|d, id| {
                let m = map(d, "rows", id);
                m.insert("ab.1", "ab.2;5").unwrap();
                m.insert("ab.2", "ab.1;5").unwrap();
                map(d, "rowshow", id).insert("ab.1", true).unwrap();
            }),
        ),
        ("a line after itself", Box::new(|d, id| map(d, "cols", id).insert("ab.1", "ab.1;2").map(drop).unwrap())),
        ("a line shown with no record", Box::new(|d, id| map(d, "rowshow", id).insert("ab.9", true).map(drop).unwrap())),
        ("a deleted mark that isn't a line", Box::new(|d, id| map(d, "coldel", id).insert("-1", true).map(drop).unwrap())),
        ("a cell on a line that doesn't show", Box::new(|d, id| cells(d, id, (0, 0)).insert("ab.4,0", "n:1").map(drop).unwrap())),
        ("a formula by id that isn't one", Box::new(|d, id| cells(d, id, (0, 0)).insert("4,4", "f:1|zz|\u{1}").map(drop).unwrap())),
        (
            "a formula by id naming lines nobody has",
            Box::new(|d, id| cells(d, id, (0, 0)).insert("4,4", "f:1|!cab.7,0,0|\u{1}+1").map(drop).unwrap()),
        ),
        ("an unknown sheet field", Box::new(|d, id| d.get_map(&*format!("sheet:{id}")).insert("frobnicate", "1").map(drop).unwrap())),
        ("a workbook field of the wrong shape", Box::new(|d, _| d.get_map("workbook").insert("calc", "\"never\"").map(drop).unwrap())),
        ("macros that aren't macros", Box::new(|d, _| d.get_map("workbook").insert("macros", "[{\"x\":1}]").map(drop).unwrap())),
        ("a style that isn't one", Box::new(|d, _| d.get_map("styles").insert("0000000000000000", "{bad").map(drop).unwrap())),
        ("a Normal style that isn't one", Box::new(|d, _| d.get_map("meta").insert("normal", "[]").map(drop).unwrap())),
        ("an unknown root", Box::new(|d, _| d.get_map("🙃").insert("a", 1).map(drop).unwrap())),
        ("every sheet deleted", Box::new(|d, _| d.get_movable_list("sheets").delete(0, 1).unwrap())),
    ];
    for (what, f) in attacks {
        let mut peer = victim();
        let bytes = attack(&peer, f);
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            peer.receive(&bytes);
            peer.edit(|wb| Arc::make_mut(&mut wb.sheets[0]).set_value(CellRef::new(5, 5), Value::Number(5.0)));
        }));
        assert!(r.is_ok(), "{what}: the replica panicked or its model left the document");
    }
}

#[test]
fn a_file_version_that_is_not_one_as_a_read_keeps_it_is_dropped() {
    let file_version =
        |peer: &Peer| peer.model.preserved.as_ref().and_then(|p| p.elements.iter().find(|e| e.slot == "fileVersion")).map(|e| e.xml.clone());
    for text in [r#"<fileVersion appName="xl"/><calcPr/>"#, r#"<fileVersion appName="xl" evil="1"/>"#, "<calcPr/>", "<fileVersion"] {
        let mut peer = victim();
        let json = serde_json::to_string(text).unwrap();
        let bytes = attack(&peer, |d, _| d.get_map("workbook").insert("file_version", json.as_str()).map(drop).unwrap());
        peer.receive(&bytes);
        assert_eq!(file_version(&peer), None, "{text}");
    }
    let mut peer = victim();
    let excel = r#"<fileVersion appName="xl" lastEdited="7" lowestEdited="7" rupBuild="11008"/>"#;
    let json = serde_json::to_string(excel).unwrap();
    let bytes = attack(&peer, |d, _| d.get_map("workbook").insert("file_version", json.as_str()).map(drop).unwrap());
    peer.receive(&bytes);
    assert_eq!(file_version(&peer).as_deref(), Some(excel));
}

#[test]
fn another_schema_is_refused() {
    let peer = victim();
    let bytes = attack(&peer, |d, _| d.get_map("meta").insert("schema", 99).map(drop).unwrap());
    let link = Link::new();
    link.import(&peer.snapshot()).unwrap();
    link.import(&bytes).unwrap();
    assert!(matches!(Replica::join(link, |_| {}), Err(Error::Schema(99))));

    let mut peer = victim();
    let bytes = attack(&peer, |d, _| d.get_map("meta").insert("schema", 99).map(drop).unwrap());
    peer.replica.link().import(&bytes).unwrap();
    assert!(matches!(peer.replica.apply(&peer.model, |_, _, _| false, |_, _| {}), Err(Error::Schema(99))));
    let text = attack(&peer, |d, _| d.get_map("meta").insert("schema", "one").map(drop).unwrap());
    let link = Link::new();
    link.import(&peer.snapshot()).unwrap();
    link.import(&text).unwrap();
    assert!(matches!(Replica::join(link, |_| {}), Err(Error::Schema(_))));
}
