//! Formulas as the document keeps them: each reference names its sheet by room id and its rows and
//! columns by line id ([`crate::axis`]), so a row inserted or deleted anywhere, by anyone, leaves
//! the formula pointing at the same cells, and a sheet renamed leaves it on the same sheet.
//!
//! The model keeps a formula as A1 text. Its document form is that text printed again with every
//! reference it can name by id replaced by a mark (U+0001), then the references, as
//! `<n>|<ref>|…|<ref>|<text>`. A reference is `<sheet id>!<body>`, the sheet id empty for the
//! formula's own sheet, and the body one of:
//!
//! | Body | Reference |
//! | --- | --- |
//! | `c<row>,<col>,<flags>` | one cell; `flags` bit 0 is `$` on the row, bit 1 on the column |
//! | `r<row>,<col>,<flags>,<row>,<col>,<flags>` | a range |
//! | `R<row>,<abs>,<row>,<abs>` | whole rows |
//! | `C<col>,<abs>,<col>,<abs>` | whole columns |
//!
//! A rule's formula is written for the top left cell of the rule's ranges, and its relative
//! references also carry `;` and how far each of their places was from that cell
//! ([`encode_at`]). While the cell's line shows, they follow their lines like any other. Once it is
//! gone the rule starts at another cell, and they keep their distance to that one instead.
//!
//! Reading it back gives each reference the place its lines have now. A deleted line moves a range
//! end in to the next line that shows, as deleting rows inside a range shrinks it; a cell, or a
//! range with no line left, becomes `#REF!`. Those are the engine's rules for a delete
//! ([`gridcraft_formula::adjust`]). A form that names a line that doesn't show is fragile: the
//! engine forgets where a deleted end was, and a line inserted next to it can read differently from
//! what the engine's own edit gives, so a replica checks such forms again whenever lines change.
//!
//! A reference that has no ids (a 3-D span, another workbook, a sheet this workbook doesn't have or names otherwise, a
//! trimmed or reversed range) stays in the text as written, as does every formula whose text isn't
//! what printing it gives, or that holds the mark: those keep their A1 text, and a
//! structural edit rewrites them where they are.

use gridcraft_core::{MAX_COLS, MAX_ROWS};
use gridcraft_formula::{Anchor, Dialect, Expr, RefKind, Reference, SheetSel, UnOp};

use crate::axis::{Axis, Line};

const MARK: char = '\u{1}';

pub(crate) struct SheetLines<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub rows: &'a Axis,
    pub cols: &'a Axis,
}

pub(crate) struct Book<'a> {
    pub sheets: Vec<SheetLines<'a>>,
}

impl<'a> Book<'a> {
    fn by_name(&self, name: &str) -> Option<&SheetLines<'a>> {
        self.sheets.iter().find(|s| s.name.eq_ignore_ascii_case(name))
    }

    fn by_id(&self, id: &str) -> Option<&SheetLines<'a>> {
        self.sheets.iter().find(|s| s.id == id)
    }
}

fn flags(a: &Anchor) -> u8 {
    u8::from(a.row_abs) | (u8::from(a.col_abs) << 1)
}

struct Encoder<'b, 'a> {
    book: &'b Book<'a>,
    host: &'b SheetLines<'a>,
    at: Option<(u32, u32)>,
    refs: std::cell::RefCell<Vec<(String, Reference)>>,
}

impl Encoder<'_, '_> {
    fn ids(&self, r: &Reference) -> Option<String> {
        let (sheet, lines) = match &r.sheet {
            SheetSel::Current => ("", self.host),
            SheetSel::Named(n) => {
                let s = self.book.by_name(n).filter(|s| s.name == n)?;
                (s.id, s)
            }
            SheetSel::Span(..) => return None,
        };
        let row = |i: u32| lines.rows.line_at(i).map(|l| l.key());
        let col = |i: u32| lines.cols.line_at(i).map(|l| l.key());
        let body = match &r.kind {
            RefKind::Cell(a) => format!("c{},{},{}", row(a.row)?, col(a.col)?, flags(a)),
            RefKind::Range(a, b) if a.row <= b.row && a.col <= b.col => {
                format!("r{},{},{},{},{},{}", row(a.row)?, col(a.col)?, flags(a), row(b.row)?, col(b.col)?, flags(b))
            }
            RefKind::Rows(r0, a0, r1, a1) if r0 <= r1 => format!("R{},{},{},{}", row(*r0)?, u8::from(*a0), row(*r1)?, u8::from(*a1)),
            RefKind::Cols(c0, a0, c1, a1) if c0 <= c1 => format!("C{},{},{},{}", col(*c0)?, u8::from(*a0), col(*c1)?, u8::from(*a1)),
            _ => return None,
        };
        let Some((row0, col0)) = self.at else { return Some(format!("{sheet}!{body}")) };
        let (dr, dc) = (|i: u32| i64::from(i) - i64::from(row0), |i: u32| i64::from(i) - i64::from(col0));
        let away = match &r.kind {
            RefKind::Cell(a) => format!("{},{}", dr(a.row), dc(a.col)),
            RefKind::Range(a, b) => format!("{},{},{},{}", dr(a.row), dc(a.col), dr(b.row), dc(b.col)),
            RefKind::Rows(r0, _, r1, _) => format!("{},{}", dr(*r0), dr(*r1)),
            RefKind::Cols(c0, _, c1, _) => format!("{},{}", dc(*c0), dc(*c1)),
        };
        Some(format!("{sheet}!{body};{away}"))
    }
}

impl Dialect for Encoder<'_, '_> {
    fn reference(&self, s: &mut String, r: &Reference, sep: &str) {
        match self.ids(r).filter(|_| sep == ":") {
            Some(ids) => {
                s.push(MARK);
                self.refs.borrow_mut().push((ids, r.clone()));
            }
            None => s.push_str(&positional(r, sep)),
        }
    }
}

fn positional(r: &Reference, sep: &str) -> String {
    let trim = [gridcraft_formula::TrimMode::Leading, gridcraft_formula::TrimMode::Trailing, gridcraft_formula::TrimMode::All]
        .into_iter()
        .find(|m| m.symbol() == sep);
    match trim {
        Some(mode) if !matches!(r.kind, RefKind::Cell(_)) => gridcraft_formula::print(&Expr::Unary(UnOp::Trim(mode), Box::new(Expr::Ref(r.clone())))),
        _ => gridcraft_formula::printer::reference_a1(r),
    }
}

pub(crate) fn encode(text: &str, expr: Option<&Expr>, host: &SheetLines<'_>, book: &Book<'_>) -> Option<String> {
    encode_at(text, expr, host, book, None)
}

/// [`encode`] for a rule's formula, written for the cell `at` (row, column).
pub(crate) fn encode_at(text: &str, expr: Option<&Expr>, host: &SheetLines<'_>, book: &Book<'_>, at: Option<(u32, u32)>) -> Option<String> {
    let expr = expr?;
    if text.contains(MARK) {
        return None;
    }
    let enc = Encoder { book, host, at, refs: std::cell::RefCell::new(Vec::new()) };
    let template = gridcraft_formula::print_with(expr, &enc);
    let refs = enc.refs.into_inner();
    if refs.is_empty() {
        return None;
    }
    let mut a1 = String::with_capacity(text.len());
    let mut next = refs.iter();
    for ch in template.chars() {
        if ch == MARK {
            a1.push_str(&gridcraft_formula::printer::reference_a1(&next.next()?.1));
        } else {
            a1.push(ch);
        }
    }
    if a1 != text {
        return None;
    }
    let mut out = format!("{}|", refs.len());
    for (ids, _) in &refs {
        out.push_str(ids);
        out.push('|');
    }
    out.push_str(&template);
    Some(out)
}

pub(crate) fn slot(axis: &Axis, key: &str) -> Option<(u64, bool)> {
    axis.slot(&Line::parse(key)?)
}

pub(crate) fn span(axis: &Axis, lo: &str, hi: &str, max: u32) -> Option<(u32, u32)> {
    let (lo_before, _) = slot(axis, lo)?;
    let (hi_before, hi_shows) = slot(axis, hi)?;
    let last = if hi_shows { hi_before } else { hi_before.checked_sub(1)? };
    if lo_before > last || lo_before >= u64::from(max) {
        return None;
    }
    Some((lo_before as u32, last.min(u64::from(max) - 1) as u32))
}

pub(crate) fn index(axis: &Axis, key: &str) -> Option<u32> {
    axis.index_of(&Line::parse(key)?)
}

fn anchor(row: u32, col: u32, flags: &str) -> Option<Anchor> {
    let f: u8 = flags.parse().ok()?;
    Some(Anchor { row, col, row_abs: f & 1 != 0, col_abs: f & 2 != 0 })
}

/// Where a rule starts now, for the axes on which the line its formula was written for is gone.
#[derive(Clone, Copy, Default)]
pub(crate) struct Rehost {
    pub row: Option<u32>,
    pub col: Option<u32>,
}

/// What decoding a formula found besides its text.
#[derive(Clone, Copy, Default)]
struct Found {
    fragile: bool,
    guessed: bool,
}

/// A place kept by its distance from the rule's first cell: `None` when it goes by line id.
fn rehosted(away: Option<&i64>, absolute: bool, to: Option<u32>, max: u32) -> Option<Option<u32>> {
    let (away, to) = (away?, to.filter(|_| !absolute)?);
    Some(i64::from(to).checked_add(*away).and_then(|i| u32::try_from(i).ok()).filter(|i| *i < max))
}

/// The span between two places, each by line id unless it was rehosted.
fn span_of(axis: &Axis, (lo, hi): (&str, &str), moved: (Option<Option<u32>>, Option<Option<u32>>), max: u32) -> Option<(u32, u32)> {
    let (first, last) = match moved {
        (None, None) => return span(axis, lo, hi, max),
        (Some(a), Some(b)) => (a?, b?),
        (Some(a), None) => {
            let (before, shows) = slot(axis, hi)?;
            (a?, u32::try_from(if shows { before } else { before.checked_sub(1)? }).ok()?)
        }
        (None, Some(b)) => (u32::try_from(slot(axis, lo)?.0).ok()?, b?),
    };
    (first <= last && last < max).then_some((first, last))
}

fn decode_ref(text: &str, host: Option<&SheetLines<'_>>, book: &Book<'_>, to: Rehost, found: &mut Found) -> Option<Option<Reference>> {
    let (sheet, body) = text.split_once('!')?;
    let (lines, sel) = if sheet.is_empty() {
        let Some(host) = host else { return Some(None) };
        (host, SheetSel::Current)
    } else {
        match book.by_id(sheet) {
            Some(s) => (s, SheetSel::Named(s.name.to_string())),
            None => return Some(None),
        }
    };
    let (body, away) = match body.split_once(';') {
        Some((body, away)) => (body, away.split(',').map(|d| d.parse().ok()).collect::<Option<Vec<i64>>>()?),
        None => (body, Vec::new()),
    };
    let mut chars = body.chars();
    let kind = chars.next()?;
    let parts: Vec<&str> = chars.as_str().split(',').collect();
    let mut seen = |axis: &Axis, key: &str| {
        let at = index(axis, key);
        found.fragile |= at.is_none();
        at
    };
    let mut guessed = false;
    let mut place = |i: usize, absolute: bool, rows: bool| {
        let (to, max) = if rows { (to.row, MAX_ROWS) } else { (to.col, MAX_COLS) };
        let at = rehosted(away.get(i), absolute, to, max);
        guessed |= at.is_some() && (!sheet.is_empty() || away.get(i) != Some(&0));
        at
    };
    let kind = match (kind, parts.as_slice()) {
        ('c', [r, c, f]) => {
            let flags = anchor(0, 0, f)?;
            let row = place(0, flags.row_abs, true).unwrap_or_else(|| seen(lines.rows, r));
            let col = place(1, flags.col_abs, false).unwrap_or_else(|| seen(lines.cols, c));
            let (Some(row), Some(col)) = (row, col) else { return Some(None) };
            RefKind::Cell(anchor(row, col, f)?)
        }
        ('r', [r0, c0, f0, r1, c1, f1]) => {
            for (axis, key) in [(lines.rows, r0), (lines.rows, r1), (lines.cols, c0), (lines.cols, c1)] {
                seen(axis, key);
            }
            let (a, b) = (anchor(0, 0, f0)?, anchor(0, 0, f1)?);
            let rows = (place(0, a.row_abs, true), place(2, b.row_abs, true));
            let cols = (place(1, a.col_abs, false), place(3, b.col_abs, false));
            let (Some((top, bottom)), Some((left, right))) =
                (span_of(lines.rows, (r0, r1), rows, MAX_ROWS), span_of(lines.cols, (c0, c1), cols, MAX_COLS))
            else {
                return Some(None);
            };
            RefKind::Range(anchor(top, left, f0)?, anchor(bottom, right, f1)?)
        }
        ('R', [r0, a0, r1, a1]) => {
            seen(lines.rows, r0);
            seen(lines.rows, r1);
            let moved = (place(0, *a0 == "1", true), place(1, *a1 == "1", true));
            let Some((top, bottom)) = span_of(lines.rows, (r0, r1), moved, MAX_ROWS) else { return Some(None) };
            RefKind::Rows(top, *a0 == "1", bottom, *a1 == "1")
        }
        ('C', [c0, a0, c1, a1]) => {
            seen(lines.cols, c0);
            seen(lines.cols, c1);
            let moved = (place(0, *a0 == "1", false), place(1, *a1 == "1", false));
            let Some((left, right)) = span_of(lines.cols, (c0, c1), moved, MAX_COLS) else { return Some(None) };
            RefKind::Cols(left, *a0 == "1", right, *a1 == "1")
        }
        _ => return None,
    };
    found.guessed |= guessed;
    Some(Some(Reference { sheet: sel, kind }))
}

/// The text of `form`, and whether it names a line that doesn't show. There is no `host` when the
/// room has no sheets.
pub(crate) fn decode(form: &str, host: Option<&SheetLines<'_>>, book: &Book<'_>) -> Option<(String, bool)> {
    read(form, host, book, Rehost::default()).map(|(text, found)| (text, found.fragile))
}

/// The text of a form [`encode_at`] made, and whether a reference in it was placed by its distance
/// alone though lines that moved since may have changed that distance.
pub(crate) fn decode_at(form: &str, host: &SheetLines<'_>, book: &Book<'_>, to: Rehost) -> Option<(String, bool)> {
    read(form, Some(host), book, to).map(|(text, found)| (text, found.guessed))
}

fn read(form: &str, host: Option<&SheetLines<'_>>, book: &Book<'_>, to: Rehost) -> Option<(String, Found)> {
    let (n, rest) = form.split_once('|')?;
    let n: usize = n.parse().ok()?;
    let mut parts = rest.splitn(n.checked_add(1)?, '|');
    let mut found = Found::default();
    let refs: Vec<Option<Reference>> = (0..n).map(|_| decode_ref(parts.next()?, host, book, to, &mut found)).collect::<Option<_>>()?;
    let template = parts.next()?;
    if template.matches(MARK).count() != n {
        return None;
    }
    let mut out = String::with_capacity(template.len() + 8 * n);
    let mut next = refs.iter();
    for ch in template.chars() {
        if ch == MARK {
            match next.next()? {
                Some(r) => out.push_str(&gridcraft_formula::printer::reference_a1(r)),
                None => out.push_str("#REF!"),
            }
        } else {
            out.push(ch);
        }
    }
    if refs.iter().any(Option::is_none)
        && let Ok(e) = gridcraft_formula::parse(&out)
    {
        return Some((gridcraft_formula::print(&e), found));
    }
    Some((out, found))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn book<'a>(rows: &'a Axis, cols: &'a Axis) -> Book<'a> {
        Book { sheets: vec![SheetLines { id: "a.0", name: "Sheet1", rows, cols }, SheetLines { id: "a.1", name: "My Data", rows, cols }] }
    }

    #[test]
    fn formulas_read_back_as_written() {
        let rows = Axis::new(MAX_ROWS);
        let cols = Axis::new(MAX_COLS);
        let book = book(&rows, &cols);
        let host = &book.sheets[0];
        for text in [
            "SUM(A1:B10)+'My Data'!$C$3",
            "A:A",
            "$2:$5",
            "IF(A1>0,\"x\u{2}|y\",B$2)",
            "Sheet1!A1*2",
            "SUM(Sheet1:Sheet3!A1)+A1",
            "XLOOKUP(A1,B:B,C:C)",
            "A1#",
            "SUM(A1.:A9)",
            "Nowhere!A1+1",
            "B2:A1",
        ] {
            let expr = gridcraft_formula::parse(text).expect("parses");
            let printed = gridcraft_formula::print(&expr);
            match encode(&printed, Some(&expr), host, &book) {
                Some(form) => assert_eq!(decode(&form, Some(host), &book), Some((printed.clone(), false)), "{form}"),
                None => assert!(text.contains("Nowhere") || text == "B2:A1" || text.contains(".:"), "{text} kept as A1"),
            }
        }
        assert!(encode("sum(a1)", gridcraft_formula::parse("sum(a1)").ok().as_ref(), host, &book).is_none(), "text that isn't the printed form");
    }

    #[test]
    fn references_follow_their_lines() {
        let mut rows = Axis::new(MAX_ROWS);
        let cols = Axis::new(MAX_COLS);
        let text = "SUM(A2:A5)+A4+$3:$4";
        let expr = gridcraft_formula::parse(text).expect("parses");
        let form = {
            let book = book(&rows, &cols);
            encode(text, Some(&expr), &book.sheets[0], &book).expect("ids")
        };
        let mut n = 0;
        for (id, r) in rows.plan_insert(0, 2, || {
            n += 1;
            format!("b.{n}").into()
        }) {
            rows.add_record(id.clone(), r);
            rows.set_shown(id, true);
        }
        rows.rebuild();
        let book2 = book(&rows, &cols);
        assert_eq!(decode(&form, Some(&book2.sheets[0]), &book2), Some(("SUM(A4:A7)+A6+$5:$6".to_string(), false)));
        rows.set_deleted(Line::Orig(3), true);
        rows.set_deleted(Line::Orig(4), true);
        rows.rebuild();
        let book3 = book(&rows, &cols);
        assert_eq!(decode(&form, Some(&book3.sheets[0]), &book3), Some(("SUM(A4:A5)+#REF!+$5:$5".to_string(), true)));
    }
}
