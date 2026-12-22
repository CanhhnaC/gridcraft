//! Styles by content. A [`StyleId`] is an index into one replica's own table, so two replicas that
//! add a style at the same time give the same id to different styles. The document names a style
//! by a hash of its JSON instead, and each replica interns it into its own table.

use std::collections::HashMap;

use gridcraft_model::{Style, StyleId, StyleTable};

/// FNV-1a, 64 bits: a stable hash of the style's JSON, the same on every platform and build.
fn hash(text: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in text.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{h:016x}")
}

pub(crate) fn json(style: &Style) -> String {
    serde_json::to_string(style).unwrap_or_default()
}

#[derive(Clone)]
pub(crate) struct Named {
    pub key: String,
    pub json: String,
}

/// What a replica remembers about styles, so encoding or reading a cell doesn't serialize or parse
/// a style each time.
#[derive(Default)]
pub(crate) struct Styles {
    by_id: Vec<Option<(Style, Named)>>,
    by_key: HashMap<String, Style>,
    fresh: Vec<Named>,
}

impl Styles {
    /// How the document names the style `id` of `table`: `None` for the Normal style (or one equal
    /// to it), which cells leave unnamed.
    pub fn name(&mut self, table: &StyleTable, id: StyleId) -> Option<Named> {
        let style = table.get(id);
        if id == StyleId::DEFAULT || style == table.get(StyleId::DEFAULT) {
            return None;
        }
        let slot = id.0 as usize;
        if let Some(Some((known, named))) = self.by_id.get(slot)
            && known == style
        {
            return Some(named.clone());
        }
        let json = json(style);
        let named = Named { key: hash(&json), json };
        if self.by_id.len() <= slot {
            self.by_id.resize(slot + 1, None);
        }
        self.by_key.insert(named.key.clone(), style.clone());
        self.by_id[slot] = Some((style.clone(), named.clone()));
        self.fresh.push(named.clone());
        Some(named)
    }

    pub fn named(&mut self, style: &Style, normal: &Style) -> Option<String> {
        if style == normal {
            return None;
        }
        let json = json(style);
        let key = hash(&json);
        if !self.by_key.contains_key(&key) {
            self.by_key.insert(key.clone(), style.clone());
            self.fresh.push(Named { key: key.clone(), json });
        }
        Some(key)
    }

    pub fn take_new(&mut self) -> Vec<Named> {
        std::mem::take(&mut self.fresh)
    }

    pub fn style(&mut self, key: &str, json: impl FnOnce() -> Option<String>) -> Option<Style> {
        if let Some(s) = self.by_key.get(key) {
            return Some(s.clone());
        }
        let style: Style = serde_json::from_str(&json()?).ok()?;
        self.by_key.insert(key.to_string(), style.clone());
        Some(style)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn equal_styles_get_one_name_and_normal_gets_none() {
        let mut table = StyleTable::default();
        let bold = table.derive(StyleId::DEFAULT, |s| s.font.bold = true);
        let mut other = StyleTable::default();
        let italic = other.derive(StyleId::DEFAULT, |s| s.font.italic = true);
        let bold_there = other.derive(StyleId::DEFAULT, |s| s.font.bold = true);
        assert_eq!(bold, italic, "both tables gave their first style the same id");
        let mut styles = Styles::default();
        let (a, b) = (styles.name(&table, bold), styles.name(&other, bold_there));
        assert_eq!(a.map(|n| n.key), b.map(|n| n.key));
        assert_ne!(styles.name(&table, bold).map(|n| n.key), styles.name(&other, italic).map(|n| n.key));
        assert!(styles.name(&table, StyleId::DEFAULT).is_none());
    }
}
