//! Where a workbook lives in the Loro document (schema [`SCHEMA`]).
//!
//! Every container is a root container, so two replicas that touch the same one concurrently merge
//! instead of one replacing the other's (a nested container two peers create at once keeps only
//! one peer's entries).
//!
//! | Root | Kind | Holds |
//! | --- | --- | --- |
//! | `meta` | map | `schema` (this number) and `normal`, the Normal style as JSON |
//! | `workbook` | map | each serialized [`Workbook`](gridcraft_model::Workbook) field except the sheets, the styles and view state, as JSON text |
//! | `styles` | map | style key → the style as JSON; a key is a hash of that JSON, so styles are named by content |
//! | `sheets` | movable list | sheet ids, in tab order |
//! | `sheet:<id>` | map | `name`, then each serialized sheet field except the cells and view state, as JSON text |
//! | `blocks:<id>` | map | the numbers of the cell blocks the sheet has written |
//! | `cells:<id>:<block>` | map | `<row>,<col>` → the cell ([`crate::cells`]) for rows `block * 100` to `block * 100 + 99` |
//!
//! Rows and columns follow option B of the plan: an original row or column keeps its index as its
//! id, so `<row>,<col>` keys stay valid when later schemas add inserted rows (with ids of their
//! own) and deleted ones beside them.

use gridcraft_core::CellRef;

/// The CRDT schema version (D11). A room written with another number opens read-only.
pub const SCHEMA: u32 = 1;

pub(crate) const META: &str = "meta";
pub(crate) const SCHEMA_KEY: &str = "schema";
pub(crate) const NORMAL_KEY: &str = "normal";
pub(crate) const WORKBOOK: &str = "workbook";
pub(crate) const STYLES: &str = "styles";
pub(crate) const SHEETS: &str = "sheets";
pub(crate) const NAME_KEY: &str = "name";

/// Rows per cell block. Loro decodes a container whole on first touch, so one block per 100 rows
/// keeps the first edit after a load cheap (S0).
pub(crate) const BLOCK_ROWS: u32 = 100;

pub(crate) fn sheet_root(id: &str) -> String {
    format!("sheet:{id}")
}

pub(crate) fn blocks_root(id: &str) -> String {
    format!("blocks:{id}")
}

pub(crate) fn cells_root(id: &str, block: u32) -> String {
    format!("cells:{id}:{block}")
}

pub(crate) fn block_of(row: u32) -> u32 {
    row / BLOCK_ROWS
}

pub(crate) fn cell_key(at: CellRef) -> String {
    format!("{},{}", at.row, at.col)
}

/// The cell a key names, when it is one and inside the grid.
pub(crate) fn parse_cell_key(key: &str) -> Option<CellRef> {
    let (row, col) = key.split_once(',')?;
    let at = CellRef::new(row.parse().ok()?, col.parse().ok()?);
    at.is_valid().then_some(at)
}

/// A root container this schema uses.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Root<'a> {
    Meta,
    Workbook,
    Styles,
    Sheets,
    Sheet(&'a str),
    Blocks(&'a str),
    Cells(&'a str, u32),
}

pub(crate) fn parse_root(name: &str) -> Option<Root<'_>> {
    match name {
        META => return Some(Root::Meta),
        WORKBOOK => return Some(Root::Workbook),
        STYLES => return Some(Root::Styles),
        SHEETS => return Some(Root::Sheets),
        _ => {}
    }
    if let Some(id) = name.strip_prefix("sheet:") {
        return Some(Root::Sheet(id));
    }
    if let Some(id) = name.strip_prefix("blocks:") {
        return Some(Root::Blocks(id));
    }
    let (id, block) = name.strip_prefix("cells:")?.rsplit_once(':')?;
    Some(Root::Cells(id, block.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_names_parse_back() {
        let id = "a1b2c3.7";
        assert_eq!(parse_root(&sheet_root(id)), Some(Root::Sheet(id)));
        assert_eq!(parse_root(&blocks_root(id)), Some(Root::Blocks(id)));
        assert_eq!(parse_root(&cells_root(id, 42)), Some(Root::Cells(id, 42)));
        assert_eq!(parse_root("cells:x"), None);
        assert_eq!(parse_cell_key(&cell_key(CellRef::new(1_048_575, 16_383))), Some(CellRef::new(1_048_575, 16_383)));
        assert_eq!(parse_cell_key("1048576,0"), None);
    }
}
