//! Where a workbook lives in the Loro document (schema [`SCHEMA`]).
//!
//! Every container is a root container, so two replicas that touch the same one concurrently merge
//! instead of one replacing the other's (a nested container two peers create at once keeps only
//! one peer's entries).
//!
//! | Root | Kind | Holds |
//! | --- | --- | --- |
//! | `meta` | map | `schema` (this number), `normal`, the Normal style as JSON, `left_out`, what the workbook the room was seeded from held that the room doesn't, one line each, and `file_parts`, the sha256 of the parts of its file GridCraft doesn't edit (`crate::file_parts`) |
//! | `workbook` | map | each serialized [`Workbook`](gridcraft_model::Workbook) field except the sheets, the styles and view state, as JSON text |
//! | `styles` | map | style key → the style as JSON; a key is a hash of that JSON, so styles are named by content |
//! | `sheets` | movable list | sheet ids, in tab order |
//! | `sheet:<id>` | map | `name`, then each serialized sheet field except the cells, the rows' and columns' formats and view state, as JSON text |
//! | `rows:<id>`, `cols:<id>` | map | inserted line → `<after>;<ts>` ([`crate::axis`]) |
//! | `rowshow:<id>`, `colshow:<id>` | map | inserted lines that show |
//! | `rowdel:<id>`, `coldel:<id>` | map | deleted lines |
//! | `rowfmt:<id>`, `colfmt:<id>` | map | line → its height or width, format and outline as JSON, the style by key |
//! | `tiles:<id>` | map | the tiles of cells the sheet has written, `<tile row>:<tile column>` |
//! | `cells:<id>:<tile row>:<tile column>` | map | `<row line>,<column line>` → the cell ([`crate::cells`]) |
//! | `objects:<id>` | map | `<field>/<key>` → an entry of one of the sheet's object lists and its place in the list ([`crate::blocks`]) |
//! | `attached:<id>` | map | `<field>/<row line>,<column line>` → a comment, hyperlink or cell picture |
//! | `undone` | map | the ledger of undone writes ([`crate::undo`]): `<step id>\u{1}<root>\u{1}<key>` → the text the entry held before the step |
//! | `names` | map | `<scope sheet id>/<name in lower case>` → a defined name and its place in the list, its scope by sheet id |
//!
//! A picture's bytes and the file's parts are not in the document: it holds their sha256, and the
//! room's media store keeps the bytes ([`crate::media`]).
//!
//! A commit that sorted or moved cells by position on some sheets carries the message
//! [`MOVES_MESSAGE`] followed by their ids, comma-separated ([`crate::conflict`]).
//!
//! A cell's tile comes from the original lines its row and column descend from ([`Axis::root`]),
//! so a cell stays in its tile when lines are inserted or deleted around it, and a line inserted
//! later keeps its cells in the tile of the line it went in after.
//!
//! [`Axis::root`]: crate::axis::Axis::root

use crate::axis::Line;

/// The CRDT schema version. A room written with another number is not opened; one that changes
/// to another number while open stops syncing and turns read-only.
pub const SCHEMA: u32 = 4;

pub(crate) const META: &str = "meta";
pub(crate) const SCHEMA_KEY: &str = "schema";
pub(crate) const NORMAL_KEY: &str = "normal";
pub(crate) const LEFT_OUT_KEY: &str = "left_out";
pub(crate) const FILE_PARTS_KEY: &str = "file_parts";
pub(crate) const WORKBOOK: &str = "workbook";
pub(crate) const STYLES: &str = "styles";
pub(crate) const SHEETS: &str = "sheets";
pub(crate) const NAME_KEY: &str = "name";
pub(crate) const NAMES: &str = "names";
pub(crate) const MOVES_MESSAGE: &str = "moves:";

/// Rows and columns per tile. Loro decodes a container whole the first time it is read, so a tile
/// of at most 2,048 cells keeps the first edit in a part of the sheet cheap whatever its shape.
pub const TILE_ROWS: u32 = 64;
pub const TILE_COLS: u32 = 32;

pub(crate) fn sheet_root(id: &str) -> String {
    format!("sheet:{id}")
}

pub(crate) fn objects_root(id: &str) -> String {
    format!("objects:{id}")
}

pub(crate) fn attached_root(id: &str) -> String {
    format!("attached:{id}")
}

pub(crate) fn tiles_root(id: &str) -> String {
    format!("tiles:{id}")
}

pub(crate) fn cells_root(id: &str, tile: (u32, u32)) -> String {
    format!("cells:{id}:{}:{}", tile.0, tile.1)
}

pub(crate) fn tile_key(tile: (u32, u32)) -> String {
    format!("{}:{}", tile.0, tile.1)
}

pub(crate) fn parse_tile_key(key: &str) -> Option<(u32, u32)> {
    let (r, c) = key.split_once(':')?;
    Some((r.parse().ok()?, c.parse().ok()?))
}

pub(crate) fn tile_of(roots: (u32, u32)) -> (u32, u32) {
    (roots.0 / TILE_ROWS, roots.1 / TILE_COLS)
}

pub(crate) fn axis_roots(id: &str, rows: bool) -> [String; 3] {
    let axis = if rows { "row" } else { "col" };
    [format!("{axis}s:{id}"), format!("{axis}show:{id}"), format!("{axis}del:{id}")]
}

pub(crate) fn format_root(id: &str, rows: bool) -> String {
    format!("{}fmt:{id}", if rows { "row" } else { "col" })
}

pub(crate) fn cell_key(row: &Line, col: &Line) -> String {
    format!("{},{}", row.key(), col.key())
}

pub(crate) fn parse_cell_key(key: &str) -> Option<(Line, Line)> {
    let (row, col) = key.split_once(',')?;
    Some((Line::parse(row)?, Line::parse(col)?))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AxisPart {
    Records,
    Shown,
    Deleted,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Root<'a> {
    Meta,
    Workbook,
    Styles,
    Sheets,
    Names,
    Undone,
    Sheet(&'a str),
    Objects(&'a str),
    Attached(&'a str),
    Tiles(&'a str),
    Cells(&'a str, (u32, u32)),
    Axis(&'a str, bool, AxisPart),
    Format(&'a str, bool),
}

pub(crate) fn parse_root(name: &str) -> Option<Root<'_>> {
    match name {
        META => return Some(Root::Meta),
        WORKBOOK => return Some(Root::Workbook),
        STYLES => return Some(Root::Styles),
        SHEETS => return Some(Root::Sheets),
        NAMES => return Some(Root::Names),
        crate::undo::LEDGER => return Some(Root::Undone),
        _ => {}
    }
    let (kind, rest) = name.split_once(':')?;
    let axis = |rows: bool, part: AxisPart| Some(Root::Axis(rest, rows, part));
    match kind {
        "sheet" => Some(Root::Sheet(rest)),
        "objects" => Some(Root::Objects(rest)),
        "attached" => Some(Root::Attached(rest)),
        "tiles" => Some(Root::Tiles(rest)),
        "rows" => axis(true, AxisPart::Records),
        "cols" => axis(false, AxisPart::Records),
        "rowshow" => axis(true, AxisPart::Shown),
        "colshow" => axis(false, AxisPart::Shown),
        "rowdel" => axis(true, AxisPart::Deleted),
        "coldel" => axis(false, AxisPart::Deleted),
        "rowfmt" => Some(Root::Format(rest, true)),
        "colfmt" => Some(Root::Format(rest, false)),
        "cells" => {
            let (rest, tc) = rest.rsplit_once(':')?;
            let (id, tr) = rest.rsplit_once(':')?;
            Some(Root::Cells(id, (tr.parse().ok()?, tc.parse().ok()?)))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_names_parse_back() {
        let id = "a1b2c3.7";
        assert_eq!(parse_root(&sheet_root(id)), Some(Root::Sheet(id)));
        assert_eq!(parse_root(&tiles_root(id)), Some(Root::Tiles(id)));
        assert_eq!(parse_root(&objects_root(id)), Some(Root::Objects(id)));
        assert_eq!(parse_root(&attached_root(id)), Some(Root::Attached(id)));
        assert_eq!(parse_root(NAMES), Some(Root::Names));
        assert_eq!(parse_root(&cells_root(id, (42, 3))), Some(Root::Cells(id, (42, 3))));
        assert_eq!(parse_root(&format_root(id, false)), Some(Root::Format(id, false)));
        for (rows, part) in [(true, 0), (false, 2)] {
            let parts = [AxisPart::Records, AxisPart::Shown, AxisPart::Deleted];
            assert_eq!(parse_root(&axis_roots(id, rows)[part]), Some(Root::Axis(id, rows, parts[part])));
        }
        assert_eq!(parse_root("cells:x"), None);
        let (row, col) = (Line::New("ab.3".into()), Line::Orig(16_383));
        assert_eq!(parse_cell_key(&cell_key(&row, &col)), Some((row, col)));
        assert_eq!(parse_cell_key("1,x"), None);
    }
}
