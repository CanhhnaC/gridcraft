//! What co-editing does with each field of a [`Sheet`] and a [`Workbook`]. Every field is named
//! here, in patterns and struct literals without `..`, so a field added upstream stops the build
//! until it is given a place:
//!
//! - *mapped*: a sheet's name, cells and row and column formats, the workbook's sheets and styles
//!   have containers of their own;
//! - *rest*: synced as the field's JSON under its serde name, last writer wins; the object lists,
//!   the fields kept by cell and the defined names are kept one entry each instead
//!   ([`crate::blocks`]), and read back into the same JSON;
//! - *view*: this window's view (active sheet, selection, scroll, zoom, view mode, formulas shown),
//!   never synced;
//! - *runtime*: not serialized (identity, caches); a replica keeps its own, and a replica that
//!   joins starts without them. Parts kept only for the file the workbook came from travel apart
//!   ([`crate::file_parts`]).

use std::sync::Arc;

use gridcraft_core::RangeRef;
use gridcraft_model::preserved::{Preserved, PreservedXml};
use gridcraft_model::{
    CellPicture, CellStore, Chart, Comment, CondFormat, DefinedName, EditRange, FormControl, Hyperlink, Image, LineInfo, PivotTable, Shape, Sheet,
    Slicer, Sparkline, StyleTable, Table, Validation, Workbook,
};
use serde::Deserialize;
use serde_json::{Map, Value as Json};

use crate::file_parts::with_chart_sheets;
use crate::styles::Styles;

pub(crate) type Fields = Map<String, Json>;

pub(crate) const SHEET_REST: &[&str] = &[
    "cell_pictures",
    "default_col_width",
    "default_row_height",
    "merges",
    "freeze",
    "tab_color",
    "visibility",
    "show_gridlines",
    "show_headings",
    "show_zeros",
    "show_outline_symbols",
    "summary_below",
    "summary_right",
    "right_to_left",
    "cond_formats",
    "validations",
    "tables",
    "autofilter",
    "comments",
    "hyperlinks",
    "charts",
    "images",
    "shapes",
    "sparklines",
    "slicers",
    "controls",
    "pivots",
    "protection",
    "edit_ranges",
    "print",
];

pub(crate) const SHEET_LISTS: &[&str] =
    &["merges", "cond_formats", "validations", "tables", "charts", "images", "shapes", "sparklines", "slicers", "controls", "pivots", "edit_ranges"];

pub(crate) const SHEET_ATTACHED: &[&str] = &["cell_pictures", "comments", "hyperlinks"];

pub(crate) const NAMES_FIELD: &str = "names";

/// Whether an entry of the list or attached field `field`, or a defined name, reads as one. Undo can
/// leave an entry with only some of its attributes, and one entry that doesn't read would take the
/// field's others with it ([`overlay`]).
pub(crate) fn reads(field: &str, v: &Json) -> bool {
    fn as_a<'a, T: Deserialize<'a>>(v: &'a Json) -> bool {
        T::deserialize(v).is_ok()
    }
    match field {
        "merges" => as_a::<RangeRef>(v),
        "cond_formats" => as_a::<CondFormat>(v),
        "validations" => as_a::<Validation>(v),
        "tables" => as_a::<Table>(v),
        "charts" => as_a::<Chart>(v),
        "images" => as_a::<Image>(v),
        "shapes" => as_a::<Shape>(v),
        "sparklines" => as_a::<Sparkline>(v),
        "slicers" => as_a::<Slicer>(v),
        "controls" => as_a::<FormControl>(v),
        "pivots" => as_a::<PivotTable>(v),
        "edit_ranges" => as_a::<EditRange>(v),
        "cell_pictures" => as_a::<CellPicture>(v),
        "comments" => as_a::<Comment>(v),
        "hyperlinks" => as_a::<Hyperlink>(v),
        NAMES_FIELD => as_a::<DefinedName>(v),
        _ => true,
    }
}

pub(crate) fn kept_whole(key: &str) -> bool {
    !SHEET_LISTS.contains(&key) && !SHEET_ATTACHED.contains(&key)
}

pub(crate) const WORKBOOK_REST: &[&str] = &[
    "names",
    "theme",
    "date_system",
    "calc",
    "show_objects",
    "remove_personal_info",
    "view",
    "props",
    "protected_structure",
    "structure_password",
    "write_reservation",
    "custom_lists",
    "cell_styles",
    "phonetics",
    "vba_project",
    "csv_delimiter",
    "macros",
    "text_defaults",
    "chart_sheets",
    FILE_VERSION,
];

/// The rest field holding the `<fileVersion>` element a file named its writer with, kept for
/// saving the workbook again: Excel trusts a file's saved values only by it.
pub(crate) const FILE_VERSION: &str = "file_version";

fn file_version(p: Option<&Arc<Preserved>>) -> Option<&str> {
    p?.elements.iter().find(|e| e.slot == "fileVersion").map(|e| e.xml.as_str())
}

/// `p` with `xml` as its `<fileVersion>` element: none when `xml` is not one as a read keeps it.
fn with_file_version(p: Option<Arc<Preserved>>, xml: Option<&str>) -> Option<Arc<Preserved>> {
    let mut kept = p.as_deref().cloned().unwrap_or_default();
    kept.elements.retain(|e| e.slot != "fileVersion");
    if let Some(xml) = xml.filter(|x| gridcraft_xlsx::is_kept_file_version(x)) {
        kept.elements.push(PreservedXml { slot: "fileVersion".into(), xml: xml.into() });
    }
    (!kept.is_empty() || kept.chart_sheets_unreadable).then(|| Arc::new(kept))
}

fn same_arc<T: PartialEq>(a: &Option<Arc<T>>, b: &Option<Arc<T>>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => Arc::ptr_eq(a, b) || a == b,
        (None, None) => true,
        _ => false,
    }
}

#[allow(clippy::cognitive_complexity)] // One exhaustive field list, so a new `Sheet` field stops the build here.
pub(crate) fn sheet_changes(old: &Sheet, new: &Sheet) -> Vec<&'static str> {
    let Sheet {
        name: _,
        uid: _,
        file_id: _,
        cells: _,
        csv_min_columns: _,
        cell_pictures,
        spill: _,
        spill_ranges: _,
        cols: _,
        rows: _,
        default_col_width,
        xlsx_default_col_width: _,
        default_row_height,
        merges,
        freeze,
        split_pane: _,
        tab_color,
        visibility,
        show_gridlines,
        show_headings,
        show_formulas: _,
        show_zeros,
        show_outline_symbols,
        summary_below,
        summary_right,
        right_to_left,
        show_page_breaks: _,
        zoom: _,
        cond_formats,
        validations,
        tables,
        autofilter,
        comments,
        hyperlinks,
        charts,
        images,
        shapes,
        sparklines,
        slicers,
        controls,
        pivots,
        protection,
        edit_ranges,
        print,
        view_active: _,
        view_top_left: _,
        view: _,
        view_zooms: _,
        preserved: _,
    } = new;
    let mut out = Vec::new();
    macro_rules! changed {
        ($($field:ident),* $(,)?) => { $( if $field != &old.$field { out.push(stringify!($field)); } )* };
    }
    changed!(
        cell_pictures,
        default_col_width,
        default_row_height,
        merges,
        freeze,
        tab_color,
        visibility,
        show_gridlines,
        show_headings,
        show_zeros,
        show_outline_symbols,
        summary_below,
        summary_right,
        right_to_left,
        cond_formats,
        validations,
        tables,
        autofilter,
        comments,
        hyperlinks,
        charts,
        images,
        shapes,
        sparklines,
        slicers,
        controls,
        pivots,
        protection,
        edit_ranges,
        print,
    );
    out
}

pub(crate) fn workbook_changes(old: &Workbook, new: &Workbook) -> Vec<&'static str> {
    let Workbook {
        sheets: _,
        names,
        styles: _,
        theme,
        date_system,
        calc,
        show_objects,
        remove_personal_info,
        active_sheet: _,
        view,
        props,
        protected_structure,
        structure_password,
        write_reservation,
        custom_lists,
        cell_styles,
        preserved_table_styles: _,
        phonetics,
        vba_project,
        csv_delimiter,
        macros,
        macros_read: _,
        macros_unread: _,
        text_defaults,
        preserved,
        dropped_model: _,
        source_dir: _,
        region: _,
        source_path: _,
    } = new;
    let mut out = Vec::new();
    macro_rules! changed {
        ($($field:ident),* $(,)?) => { $( if $field != &old.$field { out.push(stringify!($field)); } )* };
    }
    changed!(
        names,
        theme,
        date_system,
        calc,
        show_objects,
        remove_personal_info,
        view,
        props,
        protected_structure,
        structure_password,
        write_reservation,
        custom_lists,
        cell_styles,
        phonetics,
        csv_delimiter,
        macros,
        text_defaults,
    );
    if !same_arc(vba_project, &old.vba_project) {
        out.push("vba_project");
    }
    if !same_arc(preserved, &old.preserved) {
        out.push("chart_sheets");
    }
    if file_version(preserved.as_ref()) != file_version(old.preserved.as_ref()) {
        out.push(FILE_VERSION);
    }
    out
}

/// The rest fields of a sheet as JSON, keyed by serde name; a field serde leaves out (an empty
/// list) is absent.
pub(crate) fn sheet_json(sheet: &Sheet) -> Fields {
    sheet_fields(sheet)
}

pub(crate) fn line_json(info: &LineInfo, table: &StyleTable, styles: &mut Styles) -> String {
    let mut json = serde_json::to_value(info).unwrap_or_default();
    if let Some(slot) = json.get_mut("style") {
        *slot = match info.style {
            Some(id) => Json::String(styles.name(table, id).map(|n| n.key).unwrap_or_default()),
            None => Json::Null,
        };
    }
    json.to_string()
}

pub(crate) fn line_from(text: &str, table: &mut StyleTable, style: impl FnOnce(&str) -> Option<gridcraft_model::Style>) -> Option<LineInfo> {
    let mut json: Json = serde_json::from_str(text).ok()?;
    if let Some(slot) = json.get_mut("style") {
        *slot = match slot.as_str() {
            Some("") => Json::from(0),
            Some(key) => Json::from(style(key).map_or(0, |s| table.intern(s).0)),
            None => Json::Null,
        };
    }
    serde_json::from_value(json).ok()
}

fn sheet_object(sheet: &Sheet) -> Fields {
    object(serde_json::to_value(Sheet { cells: CellStore::new(), rows: Default::default(), cols: Default::default(), ..sheet.clone() }))
}

fn sheet_fields(sheet: &Sheet) -> Fields {
    only(sheet_object(sheet), SHEET_REST)
}

fn workbook_object(wb: &Workbook) -> Fields {
    object(serde_json::to_value(Workbook { sheets: Vec::new(), styles: StyleTable::default(), ..wb.clone() }))
}

pub(crate) fn workbook_json(wb: &Workbook) -> Fields {
    let mut json = only(workbook_object(wb), WORKBOOK_REST);
    if let Some(xml) = file_version(wb.preserved.as_ref()) {
        json.insert(FILE_VERSION.into(), Json::String(xml.into()));
    }
    json
}

fn object(json: Result<Json, serde_json::Error>) -> Fields {
    match json {
        Ok(Json::Object(all)) => all,
        _ => Fields::new(),
    }
}

fn only(mut all: Fields, keys: &[&str]) -> Fields {
    all.retain(|k, _| keys.contains(&k.as_str()));
    all
}

/// `base` (a whole serialized object) with the JSON of `keys` taken from `crdt`; a key `crdt` lacks
/// takes the field's serde default. A value that doesn't read takes `default`'s instead, so every
/// replica reading the same document gets the same result whatever it held before.
fn overlay<T: serde::de::DeserializeOwned>(base: Fields, keys: &[&str], crdt: &Fields, default: &Fields) -> Option<T> {
    let put = |m: &mut Fields, k: &str, from: &Fields| match from.get(k) {
        Some(v) => {
            m.insert(k.to_string(), v.clone());
        }
        None => {
            m.remove(k);
        }
    };
    let mut all = base.clone();
    for k in keys {
        put(&mut all, k, crdt);
    }
    if let Ok(t) = serde_json::from_value(Json::Object(all)) {
        return Some(t);
    }
    let mut kept = base;
    for k in keys {
        let mut trial = kept.clone();
        put(&mut trial, k, crdt);
        if serde_json::from_value::<T>(Json::Object(trial.clone())).is_ok() {
            kept = trial;
        } else {
            put(&mut kept, k, default);
        }
    }
    serde_json::from_value(Json::Object(kept)).ok()
}

/// `base` with the rest fields named in `keys` read from `crdt`; everything else of `base` stays,
/// its name and cells included.
#[allow(clippy::cognitive_complexity)] // One exhaustive field list, so a new `Sheet` field stops the build here.
pub(crate) fn sheet_from(base: &Sheet, keys: &[&str], crdt: &Fields) -> Sheet {
    let default = sheet_object(&Sheet::new(base.name.clone()));
    // Only `keys` are taken from what this reads, and the pictures' bytes are most of a sheet.
    let light = Sheet { images: Vec::new(), cell_pictures: Default::default(), ..base.clone() };
    let Some(new) = overlay::<Sheet>(sheet_object(&light), keys, crdt, &default) else { return base.clone() };
    let take = |k: &str| keys.contains(&k);
    macro_rules! pick {
        ($field:ident) => {
            if take(stringify!($field)) { new.$field } else { base.$field.clone() }
        };
    }
    Sheet {
        name: base.name.clone(),
        uid: base.uid,
        file_id: base.file_id,
        cells: base.cells.clone(),
        csv_min_columns: base.csv_min_columns,
        cell_pictures: pick!(cell_pictures),
        spill: base.spill.clone(),
        spill_ranges: base.spill_ranges.clone(),
        cols: base.cols.clone(),
        rows: base.rows.clone(),
        default_col_width: pick!(default_col_width),
        xlsx_default_col_width: base.xlsx_default_col_width,
        default_row_height: pick!(default_row_height),
        merges: pick!(merges),
        freeze: pick!(freeze),
        split_pane: base.split_pane.clone(),
        tab_color: pick!(tab_color),
        visibility: pick!(visibility),
        show_gridlines: pick!(show_gridlines),
        show_headings: pick!(show_headings),
        show_formulas: base.show_formulas,
        show_zeros: pick!(show_zeros),
        show_outline_symbols: pick!(show_outline_symbols),
        summary_below: pick!(summary_below),
        summary_right: pick!(summary_right),
        right_to_left: pick!(right_to_left),
        show_page_breaks: base.show_page_breaks,
        zoom: base.zoom,
        cond_formats: pick!(cond_formats),
        validations: pick!(validations),
        tables: pick!(tables),
        autofilter: pick!(autofilter),
        comments: pick!(comments),
        hyperlinks: pick!(hyperlinks),
        charts: pick!(charts),
        images: pick!(images),
        shapes: pick!(shapes),
        sparklines: pick!(sparklines),
        slicers: pick!(slicers),
        controls: pick!(controls),
        pivots: pick!(pivots),
        protection: pick!(protection),
        edit_ranges: pick!(edit_ranges),
        print: pick!(print),
        view_active: base.view_active,
        view_top_left: base.view_top_left,
        view: base.view,
        view_zooms: base.view_zooms,
        preserved: base.preserved.clone(),
    }
}

/// `base` with the rest fields named in `keys` read from `crdt`. Macros that arrive come as the
/// JSON format's entries in `macros_read`, for the engine to check and load as it does for a file.
pub(crate) fn workbook_from(base: &Workbook, keys: &[&str], crdt: &Fields) -> Workbook {
    let default = workbook_object(&Workbook::new());
    let serde_keys: Vec<&str> = keys.iter().copied().filter(|k| *k != FILE_VERSION).collect();
    let Some(new) = overlay::<Workbook>(workbook_object(base), &serde_keys, crdt, &default) else { return base.clone() };
    let take = |k: &str| keys.contains(&k);
    macro_rules! pick {
        ($field:ident) => {
            if take(stringify!($field)) { new.$field } else { base.$field.clone() }
        };
    }
    let macros_arrived = take("macros");
    Workbook {
        sheets: base.sheets.clone(),
        names: pick!(names),
        styles: base.styles.clone(),
        theme: pick!(theme),
        date_system: pick!(date_system),
        calc: pick!(calc),
        show_objects: pick!(show_objects),
        remove_personal_info: pick!(remove_personal_info),
        active_sheet: base.active_sheet.clone(),
        view: pick!(view),
        props: pick!(props),
        protected_structure: pick!(protected_structure),
        structure_password: pick!(structure_password),
        write_reservation: pick!(write_reservation),
        custom_lists: pick!(custom_lists),
        cell_styles: pick!(cell_styles),
        preserved_table_styles: base.preserved_table_styles.clone(),
        phonetics: pick!(phonetics),
        vba_project: pick!(vba_project),
        csv_delimiter: pick!(csv_delimiter),
        macros: if macros_arrived { Default::default() } else { base.macros.clone() },
        macros_read: if macros_arrived { new.macros_read } else { base.macros_read.clone() },
        macros_unread: base.macros_unread.clone(),
        text_defaults: pick!(text_defaults),
        preserved: match (take("chart_sheets"), take(FILE_VERSION)) {
            (false, false) => base.preserved.clone(),
            (sheets, version) => with_file_version(
                if sheets { with_chart_sheets(base.preserved.as_ref(), new.preserved.as_ref()) } else { base.preserved.clone() },
                if version { crdt.get(FILE_VERSION).and_then(Json::as_str) } else { file_version(base.preserved.as_ref()) },
            ),
        },
        dropped_model: base.dropped_model.clone(),
        source_dir: base.source_dir.clone(),
        region: base.region,
        source_path: base.source_path.clone(),
    }
}
