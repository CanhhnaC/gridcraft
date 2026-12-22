//! One cell as one string value: S0 measured a compact value at a third of the memory of a map per
//! cell, and a cell is written whole anyway.
//!
//! The common cells take one line, `<kind><style key>:<payload>`:
//!
//! | Kind | Payload |
//! | --- | --- |
//! | `n` | a number, as Rust prints an `f64` (it reads back exactly) |
//! | `s` | text |
//! | `b` | `0` or `1` |
//! | `f` | a formula with its references by id ([`crate::formula`]) |
//! | `=` | formula text as the model holds it, without `=`, for a formula whose references stay A1 text |
//! | `_` | nothing: an empty cell kept for its style |
//!
//! Any other cell (an error or array constant, a legacy or dynamic array formula, a Python cell) is
//! a JSON object, [`Wire`], which starts with `{`.
//!
//! A formula's result is never stored: every replica calculates its own, so a
//! recalculation writes nothing and volatile functions don't bounce between replicas.

use std::sync::Arc;

use gridcraft_core::{RangeRef, Value};
use gridcraft_model::{Cell, Formula, PyCode};
use serde::{Deserialize, Serialize};

#[derive(Default, Serialize, Deserialize)]
struct Wire {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    v: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    f: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    i: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    a: Option<RangeRef>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    d: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    s: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    p: Option<PyCode>,
}

#[derive(Debug, PartialEq)]
pub(crate) struct Decoded {
    pub value: Value,
    pub formula: Option<Formula>,
    pub style: Option<String>,
    pub py: Option<PyCode>,
}

pub(crate) fn encode(cell: &Cell, style: Option<&str>, ids: impl FnOnce(&Formula) -> Option<String>) -> String {
    let key = style.unwrap_or("");
    let line = |kind: char, payload: &str| format!("{kind}{key}:{payload}");
    let by_id = cell.formula.as_deref().filter(|_| cell.py.is_none()).and_then(ids);
    match (&cell.formula, &cell.py) {
        (Some(f), None) if f.array.is_none() && !f.dynamic => {
            return match &by_id {
                Some(form) => line('f', form),
                None => line('=', &f.text),
            };
        }
        (None, None) => match &cell.value {
            Value::Number(n) => return line('n', &format!("{n:?}")),
            Value::Text(t) => return line('s', t),
            Value::Bool(b) => return line('b', if *b { "1" } else { "0" }),
            Value::Empty => return line('_', ""),
            Value::Error(_) | Value::Array(_) => {}
        },
        _ => {}
    }
    let wire = Wire {
        v: cell.formula.is_none().then(|| cell.value.clone()),
        f: cell.formula.as_ref().filter(|_| by_id.is_none()).map(|f| f.text.clone()),
        i: by_id,
        a: cell.formula.as_ref().and_then(|f| f.array),
        d: cell.formula.as_ref().is_some_and(|f| f.dynamic),
        s: style.map(str::to_string),
        p: cell.py.as_deref().cloned(),
    };
    serde_json::to_string(&wire).unwrap_or_else(|_| line('_', ""))
}

pub(crate) fn split_style(text: &str) -> Option<(String, Option<String>)> {
    if text.starts_with('{') {
        let mut wire: Wire = serde_json::from_str(text).ok()?;
        let key = wire.s.take().filter(|s| !s.is_empty());
        return Some((serde_json::to_string(&wire).ok()?, key));
    }
    let mut chars = text.chars();
    let kind = chars.next()?;
    let (style, payload) = chars.as_str().split_once(':')?;
    Some((format!("{kind}:{payload}"), (!style.is_empty()).then(|| style.to_string())))
}

pub(crate) fn join_style(content: &str, key: Option<&str>) -> Option<String> {
    if content.starts_with('{') {
        let mut wire: Wire = serde_json::from_str(content).ok()?;
        wire.s = key.map(str::to_string);
        return serde_json::to_string(&wire).ok();
    }
    let kind = content.chars().next()?;
    Some(format!("{kind}{}{}", key.unwrap_or(""), &content[kind.len_utf8()..]))
}

/// The formula as a saved workbook gives it: the text as written, its tree parsed again.
fn formula(text: String, array: Option<RangeRef>, dynamic: bool) -> Formula {
    let expr = gridcraft_formula::parse(&text).ok().map(Arc::new);
    Formula { text, expr, array, dynamic }
}

/// `None` for anything this schema doesn't write: a damaged or hostile value is dropped.
pub(crate) fn decode(text: &str, mut a1: impl FnMut(&str) -> Option<String>) -> Option<Decoded> {
    if text.starts_with('{') {
        let wire: Wire = serde_json::from_str(text).ok()?;
        let value = wire.v.unwrap_or_default();
        let f = match (wire.f, wire.i) {
            (Some(_), Some(_)) => return None,
            (Some(f), None) => Some(f),
            (None, Some(i)) => Some(a1(&i)?),
            (None, None) => None,
        };
        if !value.is_well_formed() || (f.is_some() && wire.p.is_some()) {
            return None;
        }
        let f = f.map(|t| formula(t, wire.a, wire.d));
        let value = if f.is_some() { Value::Empty } else { value };
        return Some(Decoded { value, formula: f, style: wire.s.filter(|s| !s.is_empty()), py: wire.p });
    }
    let mut chars = text.chars();
    let kind = chars.next()?;
    let (style, payload) = chars.as_str().split_once(':')?;
    let style = (!style.is_empty()).then(|| style.to_string());
    let plain = |value: Value| Some(Decoded { value, formula: None, style: style.clone(), py: None });
    let with = |text: String| Some(Decoded { value: Value::Empty, formula: Some(formula(text, None, false)), style: style.clone(), py: None });
    match kind {
        'n' => payload.parse::<f64>().ok().filter(|n| n.is_finite()).and_then(|n| plain(Value::Number(n))),
        's' => plain(Value::Text(payload.into())),
        'b' => match payload {
            "0" => plain(Value::Bool(false)),
            "1" => plain(Value::Bool(true)),
            _ => None,
        },
        '_' => plain(Value::Empty),
        '=' => with(payload.to_string()),
        'f' => with(a1(payload)?),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gridcraft_core::{CellError, CellRef};

    fn back(cell: &Cell, style: Option<&str>) -> Decoded {
        let text = encode(cell, style, |_| None);
        decode(&text, |_| None).unwrap_or_else(|| panic!("{text} reads back"))
    }

    #[test]
    fn every_cell_shape_reads_back() {
        let mut array = Formula::new("=A1:B2*2");
        array.array = Some(RangeRef::new(CellRef::new(0, 0), CellRef::new(1, 1)));
        let mut dynamic = Formula::new("=SEQUENCE(3)");
        dynamic.dynamic = true;
        let py = PyCode { code: "1+1".into(), object: false, output: None, stale: true };
        let cells = [
            Cell::value(Value::Number(0.1 + 0.2)),
            Cell::value(Value::Number(-1e300)),
            Cell::value(Value::Text("a:b,c é😀 {".into())),
            Cell::value(Value::Text("".into())),
            Cell::value(Value::Bool(true)),
            Cell::value(Value::Error(CellError::NA)),
            Cell::formula(Formula::new("=SUM(A1:A3)+'My Sheet'!B2")),
            Cell::formula(array),
            Cell::formula(dynamic),
            Cell { value: Value::Number(2.0), py: Some(Arc::new(py)), ..Cell::default() },
        ];
        for cell in &cells {
            for style in [None, Some("00ff00aa11223344")] {
                let got = back(cell, style);
                let formula = cell.formula.as_deref().map(|f| (f.text.clone(), f.array, f.dynamic));
                assert_eq!(got.formula.map(|f| (f.text, f.array, f.dynamic)), formula);
                assert_eq!(got.value, if cell.formula.is_some() { Value::Empty } else { cell.value.clone() });
                assert_eq!(got.style.as_deref(), style);
                assert_eq!(got.py, cell.py.as_deref().cloned());
            }
        }
    }

    #[test]
    fn a_formula_result_is_not_stored() {
        let mut a = Cell::formula(Formula::new("=RAND()"));
        let mut b = a.clone();
        a.value = Value::Number(0.25);
        b.value = Value::Number(0.75);
        assert_eq!(encode(&a, None, |_| None), encode(&b, None, |_| None));
    }

    #[test]
    fn hostile_cells_are_dropped() {
        for text in [
            "",
            "n:NaN",
            "n:inf",
            "n:x",
            "b:2",
            "x:1",
            "n1",
            "{",
            "{\"v\":{\"t\":\"Array\",\"v\":{\"rows\":2,\"cols\":2,\"data\":[]}}}",
            "f:1|bad",
            "{\"f\":\"A1\",\"i\":\"1|x\"}",
        ] {
            assert!(decode(text, |_| None).is_none(), "{text:?}");
        }
    }
}
