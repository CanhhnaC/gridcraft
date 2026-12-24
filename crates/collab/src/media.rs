//! Bytes the room keeps apart from its document, in the server's media store by sha256: its
//! pictures' and one blob of its file's parts ([`crate::file_parts`]). The document holds their
//! hashes. A replica hands its host the bytes it wrote a hash for ([`crate::Link::take_media`]),
//! and asks it for the bytes of hashes it read ([`crate::Link::missing_media`],
//! [`crate::Link::put_media`]).
//!
//! The document's form of a picture's `data` is [`MARK`] then the hash in hex.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Weak};

use gridcraft_model::{CellPicture, Sheet, b64};
use serde_json::Value as Json;
use sha2::{Digest, Sha256};

const MARK: char = '\u{1}';

pub(crate) const PICTURES: [&str; 2] = ["images", "cell_pictures"];

#[derive(Default)]
pub(crate) struct Media {
    bytes: HashMap<String, Arc<Vec<u8>>>,
    outbox: Vec<String>,
    missing: HashMap<String, BTreeSet<(String, &'static str)>>,
    arrived: BTreeSet<(String, &'static str)>,
    /// The missing blob, which belongs to no sheet.
    missing_blob: Option<String>,
    blob_arrived: bool,
    images: Hashes<Vec<u8>>,
    cell_pictures: Hashes<CellPicture>,
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn is_hash(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn named(text: &str) -> Option<&str> {
    text.strip_prefix(MARK).filter(|h| is_hash(h))
}

/// The hash that stands in for a picture's bytes in a sheet read from the document.
fn stand_in(data: &[u8]) -> Option<&str> {
    if data.len() > 65 { None } else { std::str::from_utf8(data).ok().and_then(named) }
}

/// The hashes of values that are shared, by their address. A `Weak` keeps an address from being
/// used again.
struct Hashes<T>(HashMap<usize, (Weak<T>, String)>, usize);

impl<T> Default for Hashes<T> {
    fn default() -> Self {
        Hashes(HashMap::new(), 0)
    }
}

impl<T> Hashes<T> {
    fn of(&mut self, v: &Arc<T>, bytes: impl Fn(&T) -> &[u8]) -> String {
        if let Some((_, hash)) = self.0.get(&Arc::as_ptr(v).addr()) {
            return hash.clone();
        }
        let hash = sha256_hex(bytes(v));
        self.learn(v, &hash);
        hash
    }

    fn learn(&mut self, v: &Arc<T>, hash: &str) {
        if self.0.len() > 2 * self.1 + 64 {
            self.0.retain(|_, (v, _)| v.strong_count() > 0);
            self.1 = self.0.len();
        }
        self.0.insert(Arc::as_ptr(v).addr(), (Arc::downgrade(v), hash.to_string()));
    }
}

impl Media {
    pub fn hashed(&mut self, field: &str, v: &Json) -> Json {
        let mut v = v.clone();
        if !PICTURES.contains(&field) {
            return v;
        }
        let Some(slot) = v.get_mut("data") else { return v };
        let Some(bytes) = slot.as_str().and_then(b64::decode) else { return v };
        let text = match stand_in(&bytes) {
            Some(hash) => hash.to_string(),
            None => {
                let hash = sha256_hex(&bytes);
                self.keep(&hash, || Arc::new(bytes));
                hash
            }
        };
        *slot = Json::String(format!("{MARK}{text}"));
        v
    }

    /// An entry as the document holds it, in a form that reads as a picture: its hash for the bytes,
    /// which [`Media::fill`] puts in the sheet. The JSON of a sheet with many pictures would hold
    /// each of them several times.
    pub fn readable(&mut self, (sheet, field): (&str, &'static str), mut v: Json) -> Json {
        if !PICTURES.contains(&field) {
            return v;
        }
        let Some(slot) = v.get_mut("data") else { return v };
        let Some(text) = slot.as_str() else { return v };
        let Some(hash) = named(text) else { return v };
        if !self.bytes.contains_key(hash) {
            self.missing.entry(hash.to_string()).or_default().insert((sheet.to_string(), field));
        }
        *slot = Json::String(b64::encode(text.as_bytes()));
        v
    }

    /// Puts the bytes that are here in the pictures of `sheet` that have only a hash.
    pub fn fill(&mut self, sheet: &mut Sheet) {
        for image in &mut sheet.images {
            let Some((hash, bytes)) = stand_in(&image.data).and_then(|h| self.bytes.get_key_value(h)) else { continue };
            self.images.learn(bytes, hash);
            image.data = bytes.clone();
        }
        let mut filled: HashMap<(String, String, String), Arc<CellPicture>> = HashMap::new();
        for picture in sheet.cell_pictures.values_mut() {
            let Some((hash, bytes)) = stand_in(&picture.data).and_then(|h| self.bytes.get_key_value(h)) else { continue };
            let full = filled.entry((hash.clone(), picture.mime.clone(), picture.alt.clone())).or_insert_with(|| {
                let full = Arc::new(CellPicture { data: bytes.to_vec(), mime: picture.mime.clone(), alt: picture.alt.clone() });
                self.cell_pictures.learn(&full, hash);
                full
            });
            *picture = full.clone();
        }
    }

    pub fn waits(&self, sheet: &Sheet) -> bool {
        let here = |data: &[u8]| stand_in(data).is_some_and(|h| self.bytes.contains_key(h));
        sheet.images.iter().any(|i| here(&i.data)) || sheet.cell_pictures.values().any(|p| here(&p.data))
    }

    /// `sheet` with hashes for its pictures' bytes, as one read from the document before
    /// [`Media::fill`]; `None` when it has no pictures. With `send` the bytes are the room's from now on.
    pub fn hashed_sheet(&mut self, sheet: &Sheet, send: bool) -> Option<Sheet> {
        if sheet.images.is_empty() && sheet.cell_pictures.is_empty() {
            return None;
        }
        let mut sheet = sheet.clone();
        for image in &mut sheet.images {
            if stand_in(&image.data).is_none() {
                let hash = self.images.of(&image.data, |v| v);
                if send {
                    self.keep(&hash, || image.data.clone());
                }
                image.data = Arc::new(format!("{MARK}{hash}").into_bytes());
            }
        }
        for picture in sheet.cell_pictures.values_mut() {
            if stand_in(&picture.data).is_none() {
                let hash = self.cell_pictures.of(picture, |v| &v.data);
                if send {
                    self.keep(&hash, || Arc::new(picture.data.clone()));
                }
                *picture = Arc::new(CellPicture { data: format!("{MARK}{hash}").into_bytes(), mime: picture.mime.clone(), alt: picture.alt.clone() });
            }
        }
        Some(sheet)
    }

    /// Makes `bytes` the room's and returns the hash the document names them by.
    pub fn keep_blob(&mut self, bytes: Vec<u8>) -> String {
        let hash = sha256_hex(&bytes);
        self.keep(&hash, || Arc::new(bytes));
        hash
    }

    /// The bytes of the blob the document names, or `None` while they are missing.
    pub fn blob(&mut self, hash: &str) -> Option<Arc<Vec<u8>>> {
        let bytes = self.bytes.get(hash).cloned();
        self.missing_blob = bytes.is_none().then(|| hash.to_string());
        bytes
    }

    fn keep(&mut self, hash: &str, bytes: impl FnOnce() -> Arc<Vec<u8>>) {
        if !self.bytes.contains_key(hash) {
            self.outbox.push(hash.to_string());
            self.arrive(hash, bytes());
        }
    }

    pub fn put(&mut self, hash: &str, bytes: Vec<u8>) -> bool {
        if self.bytes.contains_key(hash) {
            return true;
        }
        if sha256_hex(&bytes) != hash {
            return false;
        }
        self.arrive(hash, Arc::new(bytes));
        true
    }

    fn arrive(&mut self, hash: &str, bytes: Arc<Vec<u8>>) {
        if let Some(at) = self.missing.remove(hash) {
            self.arrived.extend(at);
        }
        self.blob_arrived |= self.missing_blob.take_if(|missing| missing == hash).is_some();
        self.bytes.insert(hash.to_string(), bytes);
    }

    pub fn take_outbox(&mut self) -> Vec<(String, Arc<Vec<u8>>)> {
        let hashes = std::mem::take(&mut self.outbox);
        hashes.into_iter().filter_map(|h| Some((h.clone(), self.bytes.get(&h)?.clone()))).collect()
    }

    pub fn missing(&self) -> Vec<String> {
        let mut hashes: Vec<String> = self.missing.keys().chain(&self.missing_blob).cloned().collect();
        hashes.sort_unstable();
        hashes.dedup();
        hashes
    }

    pub fn has_arrived(&self) -> bool {
        self.blob_arrived || !self.arrived.is_empty()
    }

    /// The pictures whose bytes arrived, by sheet and field, none when only the blob's did;
    /// `None` when no bytes did.
    pub fn take_arrived(&mut self) -> Option<BTreeSet<(String, &'static str)>> {
        let blob = std::mem::take(&mut self.blob_arrived);
        let pictures = std::mem::take(&mut self.arrived);
        (blob || !pictures.is_empty()).then_some(pictures)
    }
}

#[cfg(test)]
mod tests {
    use gridcraft_core::CellRef;
    use gridcraft_model::{Anchor, Image};

    use super::*;

    #[test]
    fn a_picture_goes_to_the_document_as_its_hash_and_comes_back_once_its_bytes_do() {
        let png = vec![0x89, b'P', b'N', b'G', 1, 2, 3];
        let picture = serde_json::json!({"id": 1, "data": b64::encode(&png), "mime": "image/png"});
        let mut writer = Media::default();
        let doc = writer.hashed("images", &picture);
        let hash = sha256_hex(&png);
        assert_eq!(doc["data"], Json::String(format!("{MARK}{hash}")));
        assert_eq!(writer.take_outbox(), vec![(hash.clone(), Arc::new(png.clone()))]);

        let mut reader = Media::default();
        let waiting = reader.readable(("s1", "images"), doc.clone());
        assert_eq!(reader.missing(), vec![hash.clone()]);
        assert_eq!(reader.hashed("images", &waiting), doc, "a waiting picture writes its hash back");
        assert!(reader.take_outbox().is_empty(), "and has no bytes to hand out");
        assert!(!reader.put(&hash, vec![9]), "bytes that aren't the hash's are refused");
        assert!(reader.put(&hash, png.clone()));
        assert_eq!(reader.take_arrived(), Some(BTreeSet::from([("s1".to_string(), "images")])));
        assert_eq!(reader.take_arrived(), None);
        assert_eq!(reader.readable(("s1", "images"), doc), waiting);
        assert!(reader.missing().is_empty());
    }

    #[test]
    fn copies_of_a_picture_share_its_bytes_and_their_json_holds_none() {
        let png = vec![7u8; 5000];
        let image = |data: Vec<u8>| Image { id: 1, anchor: Anchor::default(), data: Arc::new(data), mime: "image/png".into(), alt: String::new() };
        let mut sheet = Sheet::new("S");
        sheet.images = vec![image(png.clone()), image(png.clone())];
        for row in 0..2 {
            let picture = CellPicture { data: png.clone(), mime: "image/png".into(), alt: String::new() };
            sheet.cell_pictures.insert(CellRef::new(row, 0), Arc::new(picture));
        }
        let mut media = Media::default();
        let mut hashed = media.hashed_sheet(&sheet, false).expect("pictures");
        assert!(media.take_outbox().is_empty());
        assert!(media.hashed_sheet(&sheet, true).is_some_and(|again| again == hashed));
        assert_eq!(media.take_outbox().len(), 1);
        assert!(crate::fields::sheet_json(&hashed).values().all(|v| v.to_string().len() < 1000));
        assert!(media.waits(&hashed));
        media.fill(&mut hashed);
        assert!(!media.waits(&hashed));
        assert_eq!(hashed, sheet);
        assert!(Arc::ptr_eq(&hashed.images[0].data, &hashed.images[1].data));
        let in_cells: Vec<_> = hashed.cell_pictures.values().collect();
        assert!(Arc::ptr_eq(in_cells[0], in_cells[1]));
    }
}
