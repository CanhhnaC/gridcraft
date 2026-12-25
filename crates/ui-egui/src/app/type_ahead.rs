//! Keys that arrive together in one frame, as they do when frames are slow.
//!
//! A frame's keys all go to what has the keyboard when it starts, but a key can move the keyboard:
//! the first character on the grid opens the cell editor, and Enter closes it. The keys after it
//! wait for the next frame.

use egui::{Event, Key};

use super::SheetApp;
use crate::code_editor::is_keyboard;

/// The keys waiting for the next frame of the window they were typed in.
pub(crate) struct TypeAhead {
    window: egui::ViewportId,
    keys: Vec<Event>,
}

/// Whether `event` can end the edit of a cell.
fn may_end_edit(event: &Event) -> bool {
    use Key::{ArrowDown, ArrowLeft, ArrowRight, ArrowUp, Enter, Escape, Tab};
    matches!(event, Event::Key { key: Enter | Tab | Escape | ArrowUp | ArrowDown | ArrowLeft | ArrowRight, pressed: true, .. })
}

impl SheetApp {
    /// Ends this frame's keyboard input: `rest`, the keys after the one that moved the keyboard
    /// off the grid, wait for the next frame.
    pub(crate) fn end_keys_of_frame(&mut self, ctx: &egui::Context, rest: impl Iterator<Item = Event>) {
        ctx.input_mut(|input| input.events.retain(|event| !is_keyboard(event)));
        self.keep_for_next_frame(ctx, rest.filter(is_keyboard).collect());
    }

    /// Gives the frame the keys that waited for it, and holds back those after one that may end
    /// the edit.
    pub(crate) fn take_type_ahead(&mut self, ctx: &egui::Context) {
        let window = ctx.viewport_id();
        let mut waited = self.type_ahead.take_if(|waiting| waiting.window == window).map(|waiting| waiting.keys).unwrap_or_default();
        // The keys were typed before the message came up, so they do not answer it.
        if self.message.is_some() {
            waited.clear();
        }
        // The code editor of a Python cell applies a frame's keys in their order itself.
        let editing = self.editor.as_ref().is_some_and(|editor| !editor.python);
        if waited.is_empty() && !editing {
            return;
        }
        let rest = ctx.input_mut(|input| {
            input.events.splice(0..0, waited);
            let end = input.events.iter().position(may_end_edit).filter(|_| editing)?;
            let (keys, others): (Vec<Event>, Vec<Event>) = input.events.drain(end + 1..).partition(is_keyboard);
            input.events.extend(others);
            Some(keys)
        });
        self.keep_for_next_frame(ctx, rest.unwrap_or_default());
    }

    fn keep_for_next_frame(&mut self, ctx: &egui::Context, keys: Vec<Event>) {
        // Keys let go are not worth another frame.
        if keys.iter().any(|key| !matches!(key, Event::Key { pressed: false, .. })) {
            self.type_ahead = Some(TypeAhead { window: ctx.viewport_id(), keys });
            ctx.request_repaint();
        }
    }
}
