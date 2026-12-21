//! Pictures' bytes, which the room keeps apart from its document, in the server's media store
//! by sha256: the document holds each picture's hash. A replica hands its host the bytes it wrote
//! a hash for ([`crate::Link::take_media`]), and asks it for the bytes of hashes it read
//! ([`crate::Link::missing_media`], [`crate::Link::put_media`]).
//!
//! The document's form of a picture's `data` is [`MARK`] then the hash in hex. Until its bytes
//! arrive, the model's picture holds that same text as its bytes: no image decodes from them, and
//! a flush of the picture writes its hash back unchanged.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use gridcraft_model::b64;
use serde_json::Value as Json;
use sha2::{Digest, Sha256};

const MARK: char = '\u{1}';

/// The fields whose entries are pictures with their bytes in `data`.
pub(crate) const PICTURES: [&str; 2] = ["images", "cell_pictures"];

/// The bytes a replica holds, and what it owes and lacks.
#[derive(Default)]
pub(crate) struct Media {
    bytes: HashMap<String, Arc<Vec<u8>>>,
    /// Hashes of bytes this replica wrote, for its host to put in the media store.
    outbox: Vec<String>,
    /// Hashes read whose bytes this replica lacks, with the sheets (by id) and fields naming them.
    missing: HashMap<String, BTreeSet<(String, &'static str)>>,
    /// Sheets and fields to read again: bytes they lacked arrived.
    arrived: BTreeSet<(String, &'static str)>,
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// The hash a document form or a waiting picture's bytes name.
fn named(text: &str) -> Option<&str> {
    text.strip_prefix(MARK).filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()))
}

impl Media {
    /// `v`, a picture of field `field`, with its bytes as their hash, keeping the bytes.
    pub fn hashed(&mut self, field: &str, v: &Json) -> Json {
        let mut v = v.clone();
        if !PICTURES.contains(&field) {
            return v;
        }
        let Some(slot) = v.get_mut("data") else { return v };
        let Some(bytes) = slot.as_str().and_then(b64::decode) else { return v };
        let text = match std::str::from_utf8(&bytes).ok().and_then(named) {
            Some(hash) => hash.to_string(),
            None => {
                let hash = sha256_hex(&bytes);
                if !self.bytes.contains_key(&hash) {
                    self.outbox.push(hash.clone());
                    self.bytes.insert(hash.clone(), Arc::new(bytes));
                }
                hash
            }
        };
        *slot = Json::String(format!("{MARK}{text}"));
        v
    }

    /// `v`, a picture of field `field` of sheet `sheet` as the document has it, with its bytes;
    /// the hash itself while they haven't arrived.
    pub fn resolved(&mut self, (sheet, field): (&str, &'static str), mut v: Json) -> Json {
        if !PICTURES.contains(&field) {
            return v;
        }
        let Some(slot) = v.get_mut("data") else { return v };
        let Some(text) = slot.as_str() else { return v };
        let Some(hash) = named(text) else { return v };
        let bytes = match self.bytes.get(hash) {
            Some(bytes) => bytes.as_slice(),
            None => {
                self.missing.entry(hash.to_string()).or_default().insert((sheet.to_string(), field));
                text.as_bytes()
            }
        };
        *slot = Json::String(b64::encode(bytes));
        v
    }

    /// Takes `bytes` as the bytes of `hash`, if they are. Returns whether they are.
    pub fn put(&mut self, hash: &str, bytes: Vec<u8>) -> bool {
        if self.bytes.contains_key(hash) {
            return true;
        }
        if sha256_hex(&bytes) != hash {
            return false;
        }
        if let Some(at) = self.missing.remove(hash) {
            self.arrived.extend(at);
        }
        self.bytes.insert(hash.to_string(), Arc::new(bytes));
        true
    }

    pub fn take_outbox(&mut self) -> Vec<(String, Arc<Vec<u8>>)> {
        let hashes = std::mem::take(&mut self.outbox);
        hashes.into_iter().filter_map(|h| Some((h.clone(), self.bytes.get(&h)?.clone()))).collect()
    }

    pub fn missing(&self) -> Vec<String> {
        let mut hashes: Vec<String> = self.missing.keys().cloned().collect();
        hashes.sort_unstable();
        hashes
    }

    pub fn has_arrived(&self) -> bool {
        !self.arrived.is_empty()
    }

    pub fn take_arrived(&mut self) -> BTreeSet<(String, &'static str)> {
        std::mem::take(&mut self.arrived)
    }
}

#[cfg(test)]
mod tests {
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
        let waiting = reader.resolved(("s1", "images"), doc.clone());
        assert_eq!(reader.missing(), vec![hash.clone()]);
        assert_eq!(reader.hashed("images", &waiting), doc, "a waiting picture writes its hash back");
        assert!(reader.take_outbox().is_empty(), "and has no bytes to hand out");
        assert!(!reader.put(&hash, vec![9]), "bytes that aren't the hash's are refused");
        assert!(reader.put(&hash, png.clone()));
        assert_eq!(reader.take_arrived(), BTreeSet::from([("s1".to_string(), "images")]));
        assert_eq!(reader.resolved(("s1", "images"), doc), picture);
        assert!(reader.missing().is_empty());
    }
}
