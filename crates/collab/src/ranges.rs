//! Ranges and cell references inside objects, as the document keeps them: by line id, as formulas
//! are ([`crate::formula`]), so lines inserted, deleted or moved by anyone while someone edits an
//! object leave every range on the cells it was drawn on.
//!
//! The model keeps them as positions. In a block's JSON each place a position stands is replaced by
//! a string that starts with U+0001:
//!
//! | Form | Stands for |
//! | --- | --- |
//! | `\u{1}c<row>,<col>` | a cell (`{"row":r,"col":c}`), by the ids of its lines |
//! | `\u{1}r<row>,<col>,<row>,<col>` | a range (`{"start":..,"end":..}`) |
//! | `\u{1}f<form>` / `\u{1}F<form>` | a formula or reference text, without or with its leading `=` |
//! | `\u{1}h<row>,<col>\|<form>` / `\u{1}H…` | the same in a rule, with the first cell of its ranges, which its relative references are written for |
//! | `\u{1}x<text>` | a text that itself starts with U+0001 |
//!
//! A formula form is [`crate::formula`]'s. Where each form sits is listed per field in [`Walk::entry`]
//! and [`Walk::whole`]: the object lists (conditional formats, validations, tables, charts, pictures,
//! shapes, slicers, controls, sparklines, pivots, edit ranges), a sheet's merges, filter range and
//! print area, and the defined names.
//!
//! Reading gives each place the position its lines have now. A deleted line moves a range end in to
//! the next line that shows (a range left with none is gone), as the engine's own delete does; an
//! anchor or a pivot's corner collapses onto the line that takes the place; a sparkline's cell, and a
//! rule left without a range, go away with their line, and come back with it; a name whose lines are
//! gone reads as `#REF!`. A rule whose first line is gone starts at the next one, and its relative
//! references keep their distance to it. Merged areas that two people made over each other leave
//! the first of them.
//!
//! What cannot be named by id stays as written ([`Walk::kept`] counts it): a text that is not what
//! printing it gives, a span of sheets, another workbook, a place beyond the lines the room has.
//! A floating object that moves and sizes with its cells keeps the size it was written with, so that
//! size, too, counts as kept.

use std::collections::{HashMap, HashSet, VecDeque};

use gridcraft_core::{MAX_COLS, MAX_ROWS};
use gridcraft_formula::{Expr, SheetSel};

use serde_json::Value as Json;

use crate::axis::Axis;
use crate::formula::{self, Book, Rehost, SheetLines, index, slot, span};

const MARK: char = '\u{1}';

/// After [`MARK`]: a text that itself starts with the mark, as it was.
const PLAIN: char = 'x';

/// The most columns a table is given for lines its block does not name, unless the block names more
/// than that itself. A block of a few hundred bytes can span every column of the sheet, and a room
/// can hold many, so what a reading costs has to follow what the blocks hold. A table past the limit
/// keeps the columns its block has.
const FILLED_COLUMNS: usize = 32;

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Dir {
    Encode,
    Decode,
}

pub(crate) struct Walk<'a> {
    dir: Dir,
    host: Option<&'a SheetLines<'a>>,
    book: &'a Book<'a>,
    /// Places left as positions or sizes the document cannot move: what a concurrent line change can
    /// still put out.
    pub kept: usize,
    dead: bool,
    /// The top left cell of the ranges of the rule being walked, which its formulas are written for.
    top_left: Option<(u32, u32)>,
}

fn pos(v: &Json) -> Option<(u32, u32)> {
    let o = v.as_object().filter(|o| o.len() == 2)?;
    Some((u32::try_from(o.get("row")?.as_u64()?).ok()?, u32::try_from(o.get("col")?.as_u64()?).ok()?))
}

fn cell_json(row: u32, col: u32) -> Json {
    serde_json::json!({"row": row, "col": col})
}

pub(crate) fn range_pos(v: &Json) -> Option<((u32, u32), (u32, u32))> {
    let o = v.as_object().filter(|o| o.len() == 2)?;
    Some((pos(o.get("start")?)?, pos(o.get("end")?)?))
}

/// The first row and the first column of a rule's ranges, which can come from different ones.
fn top_left(v: &Json) -> Option<(u32, u32)> {
    let ranges = v.get("ranges")?.as_array()?;
    ranges.iter().filter_map(range_pos).map(|(start, _)| start).reduce(|a, b| (a.0.min(b.0), a.1.min(b.1)))
}

fn has_refs(text: &str, parse: fn(&str) -> Result<Expr, gridcraft_formula::ParseError>) -> bool {
    let Ok(e) = parse(text.trim_start_matches('=')) else { return false };
    let mut hit = false;
    e.walk(&mut |x| hit |= matches!(x, Expr::Ref(_)));
    hit
}

fn parse_name(text: &str) -> Result<Expr, gridcraft_formula::ParseError> {
    gridcraft_formula::parse_name(text)
}

/// Whether a reference text names a range that is gone.
fn broken(text: &str) -> bool {
    let Ok(e) = gridcraft_formula::parse(text.trim_start_matches('=')) else { return false };
    let mut hit = false;
    e.walk(&mut |x| hit |= matches!(x, Expr::Error(gridcraft_core::CellError::Ref)));
    hit
}

fn key(axis: &Axis, index: u32) -> Option<String> {
    axis.line_at(index).map(|l| l.key())
}

impl<'a> Walk<'a> {
    pub fn new(dir: Dir, host: Option<&'a SheetLines<'a>>, book: &'a Book<'a>) -> Walk<'a> {
        Walk { dir, host, book, kept: 0, dead: false, top_left: None }
    }

    fn cell(&mut self, v: &mut Json, collapse: bool) {
        let Some(host) = self.host else {
            self.kept += 1;
            return;
        };
        match self.dir {
            Dir::Encode => {
                let ids = pos(v).and_then(|(r, c)| Some((key(host.rows, r)?, key(host.cols, c)?)));
                match ids {
                    Some((r, c)) => *v = Json::String(format!("{MARK}c{r},{c}")),
                    None => self.kept += 1,
                }
            }
            Dir::Decode => match v.as_str().and_then(|s| s.strip_prefix(MARK)?.strip_prefix('c')) {
                Some(body) => match self.cell_at(host, body, collapse) {
                    Some((r, c)) => *v = cell_json(r, c),
                    None => self.dead = true,
                },
                None => self.kept += 1,
            },
        }
    }

    fn cell_at(&self, host: &SheetLines<'_>, body: &str, collapse: bool) -> Option<(u32, u32)> {
        let (r, c) = body.split_once(',')?;
        if collapse {
            let at = |axis: &Axis, k: &str, max: u32| Some(slot(axis, k)?.0.min(u64::from(max) - 1) as u32);
            Some((at(host.rows, r, MAX_ROWS)?, at(host.cols, c, MAX_COLS)?))
        } else {
            Some((index(host.rows, r)?, index(host.cols, c)?))
        }
    }

    fn range(&mut self, v: &mut Json) {
        let Some(host) = self.host else {
            self.kept += 1;
            return;
        };
        match self.dir {
            Dir::Encode => {
                let ids = range_pos(v)
                    .and_then(|((r0, c0), (r1, c1))| Some((key(host.rows, r0)?, key(host.cols, c0)?, key(host.rows, r1)?, key(host.cols, c1)?)));
                match ids {
                    Some((r0, c0, r1, c1)) => *v = Json::String(format!("{MARK}r{r0},{c0},{r1},{c1}")),
                    None => self.kept += 1,
                }
            }
            Dir::Decode => match v.as_str().and_then(|s| s.strip_prefix(MARK)?.strip_prefix('r')) {
                Some(body) => {
                    let p: Vec<&str> = body.split(',').collect();
                    let found = match p.as_slice() {
                        [r0, c0, r1, c1] => span(host.rows, r0, r1, MAX_ROWS).zip(span(host.cols, c0, c1, MAX_COLS)),
                        _ => None,
                    };
                    match found {
                        Some(((top, bottom), (left, right))) => {
                            *v = serde_json::json!({"start": cell_json(top, left), "end": cell_json(bottom, right)});
                        }
                        None => self.dead = true,
                    }
                }
                None => self.kept += 1,
            },
        }
    }

    /// A formula or reference text at `v`; `name` reads it as a defined name's definition.
    fn text(&mut self, v: &mut Json, name: bool) {
        let Some(s) = v.as_str().map(str::to_string) else { return };
        let parse: fn(&str) -> Result<Expr, gridcraft_formula::ParseError> = if name { parse_name } else { |t| gridcraft_formula::parse(t) };
        match self.dir {
            Dir::Encode => {
                if s.starts_with(MARK) {
                    *v = Json::String(format!("{MARK}{PLAIN}{s}"));
                    return;
                }
                let (eq, body) = s.strip_prefix('=').map_or((false, s.as_str()), |b| (true, b));
                let first = self.top_left.zip(self.host).and_then(|((r, c), h)| Some(format!("{},{}|", key(h.rows, r)?, key(h.cols, c)?)));
                match self.encode_text(body, parse, self.top_left.filter(|_| first.is_some())) {
                    Some(form) => {
                        let kind = match (first.is_some(), eq) {
                            (true, true) => 'H',
                            (true, false) => 'h',
                            (false, true) => 'F',
                            (false, false) => 'f',
                        };
                        *v = Json::String(format!("{MARK}{kind}{}{form}", first.unwrap_or_default()));
                    }
                    None if has_refs(&s, parse) => self.kept += 1,
                    None => {}
                }
            }
            Dir::Decode => {
                let Some(rest) = s.strip_prefix(MARK) else {
                    if has_refs(&s, parse) {
                        self.kept += 1;
                    }
                    return;
                };
                let (eq, form) = match rest.chars().next() {
                    Some('F') => (true, &rest[1..]),
                    Some('f') => (false, &rest[1..]),
                    Some('H') => (true, &rest[1..]),
                    Some('h') => (false, &rest[1..]),
                    Some(PLAIN) => {
                        *v = Json::String(rest[1..].to_string());
                        return;
                    }
                    _ => return,
                };
                let host = self.host.or_else(|| self.book.sheets.first());
                let hosted = rest.starts_with(['H', 'h']);
                let read = if hosted {
                    host.and_then(|h| {
                        let (first, form) = form.split_once('|')?;
                        let (row, col) = first.split_once(',')?;
                        let to = self.top_left.map_or(Rehost::default(), |(r, c)| Rehost {
                            row: (index(h.rows, row) != Some(r)).then_some(r),
                            col: (index(h.cols, col) != Some(c)).then_some(c),
                        });
                        formula::decode_at(form, h, self.book, to)
                    })
                } else {
                    formula::decode(form, host, self.book).map(|(text, _)| (text, false))
                };
                if let Some((text, guessed)) = read {
                    self.kept += usize::from(guessed);
                    *v = Json::String(if eq { format!("={text}") } else { text });
                }
            }
        }
    }

    fn encode_text(&self, body: &str, parse: fn(&str) -> Result<Expr, gridcraft_formula::ParseError>, at: Option<(u32, u32)>) -> Option<String> {
        let expr = parse(body).ok()?;
        let mut here = false;
        expr.walk(&mut |x| here |= matches!(x, Expr::Ref(r) if matches!(r.sheet, SheetSel::Current)));
        let host = match self.host {
            Some(h) => h,
            None if here => return None,
            None => self.book.sheets.first()?,
        };
        formula::encode_at(body, Some(&expr), host, self.book, at)
    }

    fn field<'v>(v: &'v mut Json, key: &str) -> Option<&'v mut Json> {
        v.get_mut(key).filter(|x| !x.is_null())
    }

    fn texts(&mut self, v: &mut Json, keys: &[&str]) {
        for k in keys {
            if let Some(x) = Self::field(v, k) {
                self.text(x, false);
            }
        }
    }

    /// Every range of the array at `key`; a range gone with its lines leaves the array, and an array
    /// left empty by that ends the entry.
    fn ranges(&mut self, v: &mut Json, key: &str) {
        let Some(Json::Array(items)) = v.get_mut(key) else { return };
        let was = items.len();
        let mut kept: Vec<Json> = Vec::with_capacity(was);
        for mut item in std::mem::take(items) {
            let before = std::mem::replace(&mut self.dead, false);
            self.range(&mut item);
            if !std::mem::replace(&mut self.dead, before) {
                kept.push(item);
            }
        }
        if kept.is_empty() && was > 0 {
            self.dead = true;
        }
        *items = kept;
    }

    /// The ranges of a rule, and the cell its formulas are written for.
    fn rule_ranges(&mut self, v: &mut Json) {
        let was = top_left(v);
        self.ranges(v, "ranges");
        self.top_left = if self.dir == Dir::Encode { was } else { top_left(v) };
    }

    fn range_at(&mut self, v: &mut Json, key: &str, nullable: bool) {
        let Some(x) = Self::field(v, key) else { return };
        let before = std::mem::replace(&mut self.dead, false);
        self.range(x);
        let gone = std::mem::replace(&mut self.dead, before);
        if gone {
            if nullable {
                v[key] = Json::Null;
            } else {
                self.dead = true;
            }
        }
    }

    fn cell_at_key(&mut self, v: &mut Json, key: &str, collapse: bool) {
        if let Some(x) = Self::field(v, key) {
            self.cell(x, collapse);
        }
    }

    fn anchor(&mut self, v: &mut Json) {
        let Some(a) = Self::field(v, "anchor") else { return };
        if a.get("mode").is_none_or(|m| m.as_str() == Some("MoveAndSize")) {
            self.kept += 1;
        }
        self.cell_at_key(a, "cell", true);
    }

    fn value_kind(&mut self, v: &mut Json) {
        if let Some(f) = v.get_mut("Formula") {
            self.text(f, false);
        }
    }

    fn rule(&mut self, rule: &mut Json) {
        let Some(o) = rule.as_object_mut() else { return };
        let Some((kind, body)) = o.iter_mut().next() else { return };
        // The engine moves only these kinds' formulas to another first cell.
        if !matches!(kind.as_str(), "CellIs" | "Expression") {
            self.top_left = None;
        }
        match kind.as_str() {
            "CellIs" => self.texts(body, &["a", "b"]),
            "Expression" => self.texts(body, &["formula"]),
            "ColorScale" => {
                if let Some(Json::Array(stops)) = body.get_mut("stops") {
                    for stop in stops {
                        if let Some(Json::Array(pair)) = Some(stop)
                            && let Some(first) = pair.first_mut()
                        {
                            self.value_kind(first);
                        }
                    }
                }
            }
            "DataBar" => {
                for k in ["min", "max"] {
                    if let Some(x) = body.get_mut(k) {
                        self.value_kind(x);
                    }
                }
            }
            "IconSet" => {
                if let Some(Json::Array(items)) = body.get_mut("thresholds") {
                    items.iter_mut().for_each(|x| self.value_kind(x));
                }
            }
            _ => {}
        }
    }

    /// A table's range and its columns: the document keeps the column lines the table had, so that
    /// a column inserted into the table by another session gets a column of its own, and one
    /// deleted from it loses its column.
    fn table(&mut self, v: &mut Json) {
        let host = self.host;
        let (Some(host), Some(o)) = (host, v.as_object_mut()) else {
            self.range_at(v, "range", false);
            return;
        };
        match self.dir {
            Dir::Encode => {
                let keys = o
                    .get("range")
                    .and_then(range_pos)
                    .filter(|((_, c0), (_, c1))| {
                        // A table with more or fewer columns than its range has nothing to match lines to.
                        let columns = o.get("columns").and_then(Json::as_array).map_or(0, Vec::len);
                        c0 <= c1 && (c1 - c0) as usize + 1 == columns
                    })
                    .and_then(|((_, c0), (_, c1))| (c0..=c1).map(|c| key(host.cols, c)).collect::<Option<Vec<_>>>());
                if let Some(keys) = keys {
                    o.insert("col_keys".to_string(), Json::from(keys));
                }
            }
            Dir::Decode => {
                let keys: Option<Vec<String>> = o.remove("col_keys").and_then(|k| serde_json::from_value(k).ok());
                self.range_at(v, "range", false);
                if let (Some(keys), false) = (keys, self.dead) {
                    reconcile_columns(v, &keys, host);
                }
                return;
            }
        }
        self.range_at(v, "range", false);
    }

    /// The entry of an object list; `false` when it has no place left (reading only).
    pub fn entry(&mut self, field: &str, v: &mut Json) -> bool {
        self.dead = false;
        match field {
            "cond_formats" => {
                self.rule_ranges(v);
                if let Some(r) = v.get_mut("rule") {
                    self.rule(r);
                }
                self.top_left = None;
            }
            "validations" => {
                self.rule_ranges(v);
                self.texts(v, &["f1", "f2"]);
                self.top_left = None;
            }
            "tables" => self.table(v),
            "charts" => {
                self.anchor(v);
                let coded = self.dir == Dir::Decode && v.get("source").and_then(Json::as_str).is_some_and(|s| s.starts_with(MARK));
                self.texts(v, &["source"]);
                if coded && v.get("source").and_then(Json::as_str).is_some_and(broken) {
                    v["source"] = Json::Null;
                }
                if let Some(Json::Array(series)) = v.get_mut("series") {
                    for s in series {
                        self.texts(s, &["values", "categories", "bubble_sizes"]);
                        if let Some(n) = Self::field(s, "name")
                            && n.as_str().is_some_and(|t| t.starts_with('=') || t.contains('!') || t.starts_with(MARK))
                        {
                            self.text(n, false);
                        }
                    }
                }
            }
            "images" | "shapes" | "slicers" => self.anchor(v),
            "controls" => {
                self.anchor(v);
                self.texts(v, &["link"]);
            }
            "sparklines" => {
                self.cell_at_key(v, "cell", false);
                self.texts(v, &["source"]);
            }
            "pivots" => {
                self.cell_at_key(v, "anchor", true);
                self.range_at(v, "last_range", true);
                self.texts(v, &["source"]);
            }
            "edit_ranges" => self.ranges(v, "ranges"),
            "merges" => {
                self.range(v);
                if self.dir == Dir::Decode && range_pos(v).is_some_and(|(a, b)| a == b) {
                    self.dead = true;
                }
            }
            _ => {}
        }
        !std::mem::take(&mut self.dead) || self.dir == Dir::Encode
    }

    /// A sheet field kept whole: `autofilter`, `print`. `false` when it has nothing left.
    pub fn whole(&mut self, field: &str, v: &mut Json) -> bool {
        self.dead = false;
        match field {
            "autofilter" => self.range_at(v, "range", false),
            "print" => self.range_at(v, "print_area", true),
            _ => {}
        }
        !std::mem::take(&mut self.dead) || self.dir == Dir::Encode
    }

    /// A defined name's definition, its scope (`scope`) as the sheet id it is written under.
    pub fn name(&mut self, v: &mut Json) {
        let scope = v.get("scope").and_then(Json::as_str).map(str::to_string);
        self.host = match &scope {
            Some(id) => self.book.sheets.iter().find(|s| s.id == id.as_str()),
            None => None,
        };
        if let Some(f) = Self::field(v, "formula") {
            self.text(f, true);
        }
    }
}

fn reconcile_columns(v: &mut Json, keys: &[String], host: &SheetLines<'_>) {
    let Some(((_, c0), (_, c1))) = v.get("range").and_then(range_pos) else { return };
    let Some(Json::Array(columns)) = v.get("columns").cloned() else { return };
    if columns.len() != keys.len() || keys.is_empty() || c0 > c1 || c1 >= MAX_COLS {
        return;
    }
    let limit = keys.len().max(FILLED_COLUMNS);
    if (c1 - c0 + 1) as usize > keys.len() + limit {
        return;
    }
    let at: HashMap<&str, usize> = keys.iter().enumerate().map(|(i, k)| (k.as_str(), i)).collect();
    let lines: Vec<Option<usize>> = (c0..=c1).map(|c| at.get(key(host.cols, c)?.as_str()).copied()).collect();
    if lines.iter().filter(|was| was.is_none()).count() > limit {
        return;
    }
    let mut out: Vec<Json> = Vec::with_capacity(lines.len());
    let mut named: HashSet<String> = columns.iter().filter_map(|c| c.get("name")?.as_str().map(str::to_lowercase)).collect();
    let mut n = columns.len();
    for was in lines {
        match was {
            Some(i) => out.push(columns[i].clone()),
            None => {
                let name = loop {
                    n += 1;
                    let name = format!("Column{n}");
                    if !named.contains(&name.to_lowercase()) {
                        break name;
                    }
                };
                named.insert(name.to_lowercase());
                out.push(serde_json::json!({
                    "name": name, "totals": "None", "totals_label": null, "formula": null,
                    "unique_name": null, "query_field_id": null, "xml": null
                }));
            }
        }
    }
    if !out.is_empty() {
        v["columns"] = Json::Array(out);
    }
}

pub(crate) const WHOLE: &[&str] = &["autofilter", "print"];

/// The entries of the object list `field` (a JSON array) as the document holds them, and the places
/// among them left as positions. A list that is no array comes back as it was.
pub(crate) fn list(field: &str, v: &Json, host: &SheetLines<'_>, book: &Book<'_>) -> (Json, usize) {
    let Json::Array(items) = v else { return (v.clone(), 0) };
    let mut walk = Walk::new(Dir::Encode, Some(host), book);
    let items = items
        .iter()
        .map(|item| {
            let mut item = item.clone();
            walk.entry(field, &mut item);
            item
        })
        .collect();
    (Json::Array(items), walk.kept)
}

/// The old and new entries of the list `field` as the document should hold them after an edit
/// that moved lines. An entry the document's own text already yields under the new lines (its
/// ranges follow them by id) is left as written; one whose ranges are all gone stays, unseen, so
/// that it returns with its lines.
pub(crate) fn list_after(
    field: &str,
    (old, new): (&Json, &Json),
    held: &[Json],
    (old_host, old_book): (&SheetLines<'_>, &Book<'_>),
    (host, book): (&SheetLines<'_>, &Book<'_>),
) -> (Json, Json, Vec<usize>) {
    let (mut old_enc, _) = list(field, old, old_host, old_book);
    if let Json::Array(items) = &mut old_enc
        && held.len() == items.len()
    {
        items.clone_from_slice(held);
    }
    let (Json::Array(was), Json::Array(items)) = (&old_enc, new) else { return (old_enc, list(field, new, host, book).0, Vec::new()) };
    let read: Vec<Option<Json>> = was
        .iter()
        .map(|e| {
            let mut e = e.clone();
            Walk::new(Dir::Decode, Some(host), book).entry(field, &mut e).then_some(e)
        })
        .collect();
    // Looked up, not compared pairwise: a line edit can move every range of a list of thousands.
    let mut at: HashMap<&Json, VecDeque<usize>> = HashMap::new();
    for (j, e) in read.iter().enumerate() {
        if let Some(e) = e {
            at.entry(e).or_default().push_back(j);
        }
    }
    let kept: Vec<Option<usize>> = items.iter().map(|item| at.get_mut(item)?.pop_front()).collect();
    let mut place: Vec<Option<usize>> = vec![None; was.len()];
    for (i, j) in kept.iter().enumerate() {
        if let Some(j) = j {
            place[*j] = Some(i + 1);
        }
    }
    // An unseen entry goes behind the last of the kept entries that were before it.
    let mut unseen: Vec<Vec<usize>> = vec![Vec::new(); items.len() + 1];
    let mut behind = 0;
    for (j, e) in read.iter().enumerate() {
        match place[j] {
            Some(i) => behind = behind.max(i),
            None if e.is_none() => unseen[behind].push(j),
            None => {}
        }
    }
    let mut out: Vec<Json> = Vec::with_capacity(items.len());
    let mut hidden = Vec::new();
    for (i, unseen) in unseen.into_iter().enumerate() {
        if let Some(before) = i.checked_sub(1) {
            out.push(match kept[before] {
                Some(j) => was[j].clone(),
                None => {
                    let mut e = items[before].clone();
                    Walk::new(Dir::Encode, Some(host), book).entry(field, &mut e);
                    e
                }
            });
        }
        for j in unseen {
            hidden.push(out.len());
            out.push(was[j].clone());
        }
    }
    (old_enc, Json::Array(out), hidden)
}
