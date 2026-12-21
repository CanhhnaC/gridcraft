//! Presence bytes: where a person is in the workbook, as other replicas of the room can find it.
//! The server relays them unread (`spec/protocol.md` 4.3). Schema 1 names the sheet by its room
//! id and the cell by its A1 address, which is stable while rows and columns keep their indices
//! (option B); a later schema that adds row and column ids names those instead.

use gridcraft_core::CellRef;
use serde::{Deserialize, Serialize};

/// Presence bytes longer than this are not read.
const MAX_BYTES: usize = 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Presence {
    /// The sheet's id in the room.
    pub sheet: String,
    pub cell: CellRef,
}

#[derive(Serialize, Deserialize)]
struct Wire {
    sheet: String,
    cell: String,
}

impl Presence {
    pub fn to_bytes(&self) -> Vec<u8> {
        serde_json::to_vec(&Wire { sheet: self.sheet.clone(), cell: self.cell.a1() }).unwrap_or_default()
    }

    /// `None` for bytes that are not a presence this schema writes.
    pub fn from_bytes(bytes: &[u8]) -> Option<Presence> {
        if bytes.len() > MAX_BYTES {
            return None;
        }
        let wire: Wire = serde_json::from_slice(bytes).ok()?;
        Some(Presence { sheet: wire.sheet, cell: CellRef::parse(&wire.cell)? })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presence_survives_its_bytes_and_garbage_reads_as_none() {
        let p = Presence { sheet: "1a2b.3".into(), cell: CellRef::new(41, 2) };
        assert_eq!(Presence::from_bytes(&p.to_bytes()), Some(p));
        for bad in [&b""[..], b"\xff\x00", b"{}", br#"{"sheet":"s","cell":"not a cell"}"#, br#"{"sheet":1,"cell":"A1"}"#] {
            assert_eq!(Presence::from_bytes(bad), None, "{bad:?}");
        }
        let long = format!(r#"{{"sheet":"{}","cell":"A1"}}"#, "x".repeat(MAX_BYTES));
        assert_eq!(Presence::from_bytes(long.as_bytes()), None);
    }
}
