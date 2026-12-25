//! Keys that arrive together in one frame reach the editor or cell they were typed for, and never
//! answer a message.

use egui::{Event, Key, Modifiers};
use gridcraft_engine::core::{CellRef, Value};

use crate::common::Harness;
use crate::support::blank_harness;

fn key(key: Key) -> [Event; 2] {
    [true, false].map(|pressed| Event::Key { key, physical_key: Some(key), pressed, repeat: false, modifiers: Modifiers::NONE })
}

/// The events of `text` as a keyboard sends them, with `⏎`, `⇥`, `⎋`, `⌫` and `②` for
/// Enter, Tab, Escape, Backspace and F2.
fn typed(text: &str) -> Vec<Event> {
    let events = text.chars().flat_map(|c| match c {
        '⏎' => key(Key::Enter).to_vec(),
        '⇥' => key(Key::Tab).to_vec(),
        '⎋' => key(Key::Escape).to_vec(),
        '⌫' => key(Key::Backspace).to_vec(),
        '②' => key(Key::F2).to_vec(),
        c => {
            let press = Key::from_name(&c.to_uppercase().to_string()).map(key);
            let text = Event::Text(c.to_string());
            match press {
                Some([down, up]) => vec![down, text, up],
                None => vec![text],
            }
        }
    });
    events.collect()
}

fn type_in_one_frame(h: &mut Harness, text: &str) {
    h.input_mut().events.extend(typed(text));
    h.run_steps(12);
}

fn value(h: &Harness, a1: &str) -> Value {
    let at = CellRef::parse(a1).unwrap();
    h.state().session.active().and_then(|d| d.wb.sheet(0)).map(|sh| sh.value(at)).unwrap_or_default()
}

#[test]
fn a_word_typed_within_one_frame_is_whole() {
    let mut h = blank_harness(4);
    type_in_one_frame(&mut h, "Hello");
    assert_eq!(h.state().editor.as_ref().map(|ed| ed.text.as_str()), Some("Hello"));
}

#[test]
fn entries_typed_within_one_frame_go_to_their_own_cells() {
    let mut h = blank_harness(4);
    type_in_one_frame(&mut h, "Bob⏎12⇥x⎋=1+2⏎");
    assert_eq!(value(&h, "A1"), Value::Text("Bob".into()));
    assert_eq!(value(&h, "A2"), Value::Number(12.0));
    assert_eq!(value(&h, "B2"), Value::Number(3.0));
    assert!(h.state().editor.is_none());
}

#[test]
fn text_after_enter_does_not_join_the_entry_that_enter_ends() {
    let mut h = blank_harness(4);
    type_in_one_frame(&mut h, "one");
    type_in_one_frame(&mut h, " more⏎two⏎");
    assert_eq!(value(&h, "A1"), Value::Text("one more".into()));
    assert_eq!(value(&h, "A2"), Value::Text("two".into()));
}

#[test]
fn text_after_a_key_that_opens_the_editor_goes_into_it() {
    let mut h = blank_harness(4);
    h.state_mut().session.execute("cell.set", serde_json::json!({"cell": "A1", "value": "old"})).unwrap();
    type_in_one_frame(&mut h, "②er⏎");
    assert_eq!(value(&h, "A1"), Value::Text("older".into()));
    type_in_one_frame(&mut h, "⌫new⏎");
    assert_eq!(value(&h, "A2"), Value::Text("new".into()));
}

#[test]
fn the_character_of_a_shortcut_that_opens_the_editor_is_not_typed_into_it() {
    let mut h = blank_harness(4);
    let alt = Modifiers::ALT;
    let press = |pressed| Event::Key { key: Key::Equals, physical_key: Some(Key::Equals), pressed, repeat: false, modifiers: alt };
    h.input_mut().events.extend([press(true), Event::Text("=".into()), press(false)]);
    h.run_steps(12);
    assert_eq!(h.state().editor.as_ref().map(|ed| ed.text.as_str()), Some("=SUM()"));
}

#[test]
fn keys_after_a_refused_entry_are_dropped() {
    let mut h = blank_harness(4);
    h.state_mut().session.execute("review.protectSheet", serde_json::json!({})).unwrap();
    type_in_one_frame(&mut h, "no⏎");
    assert!(h.state().editor.is_none());
    assert!(h.state().message.is_some(), "the warning stays for the person to read");
}

#[test]
fn keys_that_keep_coming_stay_in_order() {
    let mut h = blank_harness(4);
    for part in ["31/1", "2/20", "26⏎a", "b⏎=1", "+2⏎"] {
        h.input_mut().events.extend(typed(part));
        h.step();
    }
    h.run_steps(12);
    assert_eq!(value(&h, "A1"), Value::Text("31/12/2026".into()));
    assert_eq!(value(&h, "A2"), Value::Text("ab".into()));
    assert_eq!(value(&h, "A3"), Value::Number(3.0));
}

#[test]
fn keys_after_an_entry_that_validation_refuses_are_dropped() {
    let mut h = blank_harness(4);
    let rule = serde_json::json!({"range": "A1", "type": "whole", "operator": "between", "formula1": "1", "formula2": "9"});
    h.state_mut().session.execute("data.validation", rule).unwrap();
    type_in_one_frame(&mut h, "50⏎7⏎");
    assert!(h.state().message.is_some(), "the alert stays for the person to read");
    assert_eq!(h.state().editor.as_ref().map(|ed| ed.text.as_str()), Some("50"));
}
