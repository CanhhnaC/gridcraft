//! What the file a room was seeded from holds that GridCraft doesn't edit: custom XML, links to
//! other workbooks, the original XML of charts it would write differently, its table styles. A save puts it back, so the
//! room carries it, as one blob in its media store ([`crate::media`]) that the document names by
//! hash under `meta`. The seed writes it once and nothing changes it after.
//!
//! The blob is a zip with one JSON entry. A sheet's parts are kept by the sheet's id in the room.
//! What the document holds itself is not in it: the `fileVersion` element and the chart sheets the
//! native format keeps.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Cursor, Read, Write};
use std::sync::Arc;

use gridcraft_model::Workbook;
use gridcraft_model::preserved::{Preserved, PreservedTableStyles};
use serde::{Deserialize, Serialize};

/// The largest blob made: below what the server's media store takes (32 MiB).
const MAX_BLOB: usize = 24 << 20;
/// The most JSON a blob may unpack to.
const MAX_JSON: u64 = 96 << 20;
const ENTRY: &str = "parts.json";

#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct FileParts {
    workbook: Option<Arc<Preserved>>,
    table_styles: Option<Arc<PreservedTableStyles>>,
    sheets: BTreeMap<String, Arc<Preserved>>,
}

/// What a replica knows of its room's file parts.
#[derive(Debug, Default)]
pub(crate) enum Held {
    /// The document names none, or their bytes haven't arrived.
    #[default]
    Waiting,
    Here(FileParts),
    /// The bytes don't read as parts that are safe to write to a file.
    Unreadable,
}

impl FileParts {
    /// The parts of `wb`, whose sheets the room knows by `ids` (by sheet uid).
    pub fn of(wb: &Workbook, ids: &HashMap<u64, String>) -> FileParts {
        let workbook = wb.preserved.as_deref().map(|p| {
            let mut rest = p.without_native_chart_sheets();
            rest.elements.retain(|e| e.slot != "fileVersion");
            rest
        });
        let sheets = wb.sheets.iter().enumerate().filter_map(|(si, sheet)| {
            let mut rest = sheet.preserved.as_deref()?.clone();
            // An export writes these charts the same from the model.
            rest.charts.retain(|kept| !gridcraft_xlsx::chart_is_own_write(wb, si, kept));
            Some((ids.get(&sheet.uid.get())?.clone(), rest))
        });
        FileParts {
            workbook: workbook.filter(|p| !p.is_empty()).map(Arc::new),
            table_styles: wb.preserved_table_styles.clone(),
            sheets: sheets.filter(|(_, p)| !p.is_empty()).map(|(id, p)| (id, Arc::new(p))).collect(),
        }
    }

    pub fn is_empty(&self) -> bool {
        *self == FileParts::default()
    }

    /// The blob, or `None` when it would be too large or wouldn't read back as these parts.
    pub fn pack(&self) -> Option<Vec<u8>> {
        let bytes = self.workbook.iter().chain(self.sheets.values()).fold(0usize, |n, p| n.saturating_add(p.byte_len()));
        if bytes as u64 > MAX_JSON {
            return None;
        }
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        zip.start_file(ENTRY, zip::write::SimpleFileOptions::default()).ok()?;
        let mut entry = std::io::BufWriter::new(&mut zip);
        serde_json::to_writer(&mut entry, self).ok()?;
        entry.flush().ok()?;
        drop(entry);
        let blob = zip.finish().ok()?.into_inner();
        (blob.len() <= MAX_BLOB && FileParts::unpack(&blob).as_ref() == Some(self)).then_some(blob)
    }

    pub fn unpack(blob: &[u8]) -> Option<FileParts> {
        let mut zip = zip::ZipArchive::new(Cursor::new(blob)).ok()?;
        let mut json = Vec::new();
        zip.by_name(ENTRY).ok()?.take(MAX_JSON + 1).read_to_end(&mut json).ok()?;
        if json.len() as u64 > MAX_JSON {
            return None;
        }
        serde_json::from_slice::<FileParts>(&json).ok().filter(FileParts::is_sound)
    }

    /// Whether these parts can be written to a package without breaking the parts they go into.
    fn is_sound(&self) -> bool {
        let part = |p: &Arc<Preserved>| p.is_sound() && p.elements.iter().all(gridcraft_xlsx::is_kept_element);
        let styles = |s: &Arc<PreservedTableStyles>| {
            s.dxfs.iter().all(|(xml, _)| gridcraft_xlsx::is_whole_element(xml))
                && s.styles.iter().flat_map(|style| &style.elements).all(|e| e.dxf.is_none_or(|i| i < s.dxfs.len()))
        };
        self.workbook.iter().chain(self.sheets.values()).all(part) && self.table_styles.iter().all(styles)
    }

    pub fn sheet(&self, id: &str) -> Option<Arc<Preserved>> {
        self.sheets.get(id).cloned()
    }

    /// Gives the parts to `wb`, a model read from the document without them.
    pub fn attach(&self, wb: &mut Workbook, ids: &HashMap<u64, String>) {
        if let Some(rest) = &self.workbook {
            wb.preserved = Some(Arc::new(joined(rest, wb.preserved.as_deref())));
        }
        wb.preserved_table_styles.clone_from(&self.table_styles);
        for sheet in &mut wb.sheets {
            if let Some(parts) = ids.get(&sheet.uid.get()).and_then(|id| self.sheet(id)) {
                Arc::make_mut(sheet).preserved = Some(parts);
            }
        }
    }
}

/// `held` with `sheets`, the chart sheets the document holds, in place of those it had.
pub(crate) fn with_chart_sheets(held: Option<&Arc<Preserved>>, sheets: Option<&Arc<Preserved>>) -> Option<Arc<Preserved>> {
    let Some(held) = held else { return sheets.cloned() };
    let all = joined(&held.without_native_chart_sheets(), sheets.map(Arc::as_ref));
    (!all.is_empty() || all.chart_sheets_unreadable).then(|| Arc::new(all))
}

/// The workbook's content `rest` and `own`, which one file held, together again.
fn joined(rest: &Preserved, own: Option<&Preserved>) -> Preserved {
    let mut all = rest.clone();
    let Some(own) = own else { return all };
    let ids: HashSet<&str> = rest.rels.iter().map(|r| r.id.as_str()).collect();
    let names: HashSet<String> = rest.parts.iter().map(|p| p.name.to_ascii_lowercase()).collect();
    all.rels.extend(own.rels.iter().filter(|r| !ids.contains(r.id.as_str())).cloned());
    all.parts.extend(own.parts.iter().filter(|p| !names.contains(&p.name.to_ascii_lowercase())).cloned());
    all.elements.extend(own.elements.iter().cloned());
    all.sheets.extend(own.sheets.iter().cloned());
    all.chart_sheets_unreadable |= own.chart_sheets_unreadable;
    all
}

#[cfg(test)]
mod tests {
    use gridcraft_model::preserved::{PreservedPart, PreservedRel, PreservedSheet, PreservedXml};

    use super::*;

    fn rel(id: &str, kind: &str, target: &str) -> PreservedRel {
        let rel_type = format!("http://schemas.openxmlformats.org/officeDocument/2006/relationships/{kind}");
        PreservedRel { id: id.into(), rel_type, target: target.into(), external: false }
    }

    fn part(name: &str, content_type: &str, data: &[u8]) -> PreservedPart {
        PreservedPart { name: name.into(), content_type: content_type.into(), data: Arc::from(data), ..PreservedPart::default() }
    }

    fn custom_xml(data: &[u8]) -> Preserved {
        let name = "customXml/item1.xml";
        Preserved { rels: vec![rel("custom1", "customXml", name)], parts: vec![part(name, "application/xml", data)], ..Preserved::default() }
    }

    fn chart_sheet(name: &str) -> Preserved {
        let target = "xl/chartsheets/sheet1.xml";
        let content_type = "application/vnd.openxmlformats-officedocument.spreadsheetml.chartsheet+xml";
        Preserved {
            sheets: vec![PreservedSheet { name: name.into(), rel_id: "chart1".into(), ..PreservedSheet::default() }],
            rels: vec![rel("chart1", "chartsheet", target)],
            parts: vec![part(target, content_type, b"<chartsheet/>")],
            ..Preserved::default()
        }
    }

    fn of_workbook(parts: Preserved) -> FileParts {
        FileParts { workbook: Some(Arc::new(parts)), ..FileParts::default() }
    }

    #[test]
    fn the_same_parts_make_the_same_blob_and_it_reads_back() {
        let parts = of_workbook(custom_xml(b"<note/>"));
        let blob = parts.pack().expect("a blob");
        assert_eq!(Some(&blob), parts.pack().as_ref());
        assert_eq!(FileParts::unpack(&blob), Some(parts));
    }

    #[test]
    fn a_blob_the_media_store_would_refuse_is_not_made() {
        let mut state = 1u64;
        let noise: Vec<u8> = std::iter::repeat_with(|| {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (state >> 56) as u8
        })
        .take(MAX_BLOB + 1024)
        .collect();
        assert!(of_workbook(custom_xml(&noise)).pack().is_none());
        assert!(of_workbook(custom_xml(&vec![b' '; MAX_BLOB + 1024])).pack().is_some(), "what counts is the size of the blob");
    }

    #[test]
    fn bytes_that_are_not_sound_parts_do_not_read() {
        let zipped = |parts: &FileParts| {
            let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
            zip.start_file(ENTRY, zip::write::SimpleFileOptions::default()).unwrap();
            zip.write_all(&serde_json::to_vec(parts).unwrap()).unwrap();
            zip.finish().unwrap().into_inner()
        };
        assert!(FileParts::unpack(b"not a zip").is_none());
        assert!(FileParts::unpack(&zipped(&of_workbook(custom_xml(b"")))).is_some());
        let mut twice = custom_xml(b"");
        twice.parts.push(part("CUSTOMXML/item1.xml", "application/xml", b""));
        assert!(FileParts::unpack(&zipped(&of_workbook(twice))).is_none(), "two parts of one name");
        let two = PreservedXml { slot: "ext".into(), xml: "<a/></workbook>".into() };
        assert!(FileParts::unpack(&zipped(&of_workbook(Preserved { elements: vec![two], ..Preserved::default() }))).is_none());
    }

    #[test]
    fn chart_sheets_from_the_document_replace_only_chart_sheets() {
        let held = Arc::new(joined(&custom_xml(b"<note/>"), Some(&chart_sheet("Before"))));
        let names = |p: &Preserved| p.sheets.iter().map(|s| s.name.clone()).collect::<Vec<_>>();
        let after = with_chart_sheets(Some(&held), Some(&Arc::new(chart_sheet("After")))).expect("both");
        assert_eq!((names(&after), after.parts.len(), after.rels.len()), (vec!["After".to_string()], 2, 2));
        let none = with_chart_sheets(Some(&held), None).expect("the other parts");
        assert_eq!(*none, custom_xml(b"<note/>"));
        assert_eq!(with_chart_sheets(Some(&Arc::new(chart_sheet("Before"))), None), None);
    }
}
