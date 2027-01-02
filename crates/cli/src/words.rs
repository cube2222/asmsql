//! Keys that go to the next word or delete one, such as option with an arrow on a Mac. Letters, digits and `_` belong together, and everything else is in between. So `o.order_date` has two words.
//! For rustyline, it would be three, or the point would be a word as well.

use rustyline::{Changeset, Cmd, ConditionalEventHandler, Editor, Event, EventContext, EventHandler, Helper, KeyCode, KeyEvent, Modifiers, history::History, line_buffer::LineBuffer};
use std::sync::{Arc, Mutex};
use unicode_segmentation::UnicodeSegmentation;

#[derive(Clone, Copy)]
enum Jump {
    Left,
    Right,
    DeleteLeft,
    DeleteRight,
}

/// The jump that somebody has asked for, until the line has changed. A key can only do what rustyline knows, and there, only the tab key can change a line in any way. So these keys are tab keys that
/// do something else.
#[derive(Clone, Default)]
pub struct Jumps(Arc<Mutex<Option<Jump>>>);

struct Key(Jump, Jumps);

impl ConditionalEventHandler for Key {
    fn handle(&self, _: &Event, _: u16, _: bool, _: &EventContext) -> Option<Cmd> {
        *self.1.0.lock().unwrap() = Some(self.0);
        Some(Cmd::Complete)
    }
}

impl Jumps {
    /// Terminals send different things for the same key. Many of these are the same for rustyline, such as `ESC [1;3D` and `ESC ESC [D`, which are both alt with an arrow.
    pub fn bind<H: Helper, I: History>(&self, editor: &mut Editor<H, I>) {
        use {KeyCode::{Backspace, Char, Delete, Left, Right}, Modifiers as With};
        for (jump, keys) in [
            (Jump::Left, &[(Char('b'), With::ALT), (Left, With::ALT), (Left, With::CTRL)][..]),
            (Jump::Right, &[(Char('f'), With::ALT), (Right, With::ALT), (Right, With::CTRL)]),
            (Jump::DeleteLeft, &[(Backspace, With::ALT), (Char('W'), With::CTRL)]),
            (Jump::DeleteRight, &[(Char('d'), With::ALT), (Delete, With::ALT), (Delete, With::CTRL)]),
        ] {
            for (code, with) in keys {
                editor.bind_sequence(KeyEvent(*code, *with), EventHandler::Conditional(Box::new(Key(jump, self.clone()))));
            }
        }
    }

    pub fn is_asked(&self) -> bool {
        self.0.lock().unwrap().is_some()
    }

    /// Returns whether there was anything to do.
    pub fn change(&self, line: &mut LineBuffer, changes: &mut Changeset) -> bool {
        let Some(jump) = self.0.lock().unwrap().take() else { return false };
        let cursor = line.pos();
        let (before, after) = line.as_str().split_at(cursor);
        let [left, right] = [cursor - to_word(before.graphemes(true).rev()), cursor + to_word(after.graphemes(true))];
        match jump {
            Jump::Left => line.set_pos(left),
            Jump::Right => line.set_pos(right),
            Jump::DeleteLeft => line.replace(left..cursor, "", changes),
            Jump::DeleteRight => line.replace(cursor..right, "", changes),
        }
        true
    }
}

/// How many bytes it is to the other end of the next word.
fn to_word<'a>(characters: impl Iterator<Item = &'a str>) -> usize {
    let mut is_in_word = false;
    let goes_on = |character: &&str| {
        let is_part = character.starts_with(|c: char| c.is_alphanumeric() || c == '_');
        let goes_on = is_part || !is_in_word;
        is_in_word |= is_part;
        goes_on
    };
    characters.take_while(goes_on).map(str::len).sum()
}
