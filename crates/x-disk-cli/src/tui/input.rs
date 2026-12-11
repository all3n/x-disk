//! A line of text the user types into the console.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// A single line of text, shown as it is or as one `*` for each character.
#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct TextField {
    value: String,
    /// Where the next character goes, counted in characters from the start.
    cursor: usize,
    masked: bool,
}

impl std::fmt::Debug for TextField {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // What is shown masked is not printed out either.
        let value = if self.masked {
            "[REDACTED]"
        } else {
            self.value.as_str()
        };
        f.debug_struct("TextField")
            .field("value", &value)
            .field("cursor", &self.cursor)
            .field("masked", &self.masked)
            .finish()
    }
}

impl TextField {
    pub(crate) fn new(value: impl Into<String>, masked: bool) -> Self {
        let mut field = Self {
            value: value.into(),
            cursor: 0,
            masked,
        };
        field.cursor = field.len();
        field
    }

    /// What was typed.
    pub(crate) fn value(&self) -> &str {
        &self.value
    }

    /// Takes a key that edits the field or moves within it; `false` for a key that is not the
    /// field's to take, such as Tab, Enter and Esc.
    pub(crate) fn take(&mut self, key: KeyEvent) -> bool {
        let plain = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER);
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char(typed) if plain => {
                self.value.insert(self.at_cursor(), typed);
                self.cursor += 1;
            }
            KeyCode::Backspace if plain => {
                if self.cursor > 0 {
                    let gone = self.chars()[self.cursor - 1];
                    let at = self.at_cursor() - gone.len_utf8();
                    self.value.replace_range(at..at + gone.len_utf8(), "");
                    self.cursor -= 1;
                }
            }
            KeyCode::Delete if plain => {
                if self.cursor < self.len() {
                    let gone = self.chars()[self.cursor];
                    let at = self.at_cursor();
                    self.value.replace_range(at..at + gone.len_utf8(), "");
                }
            }
            KeyCode::Left if plain => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Right if plain => self.cursor = (self.cursor + 1).min(self.len()),
            KeyCode::Home if plain => self.cursor = 0,
            KeyCode::End if plain => self.cursor = self.len(),
            // The shell's ways: to the start, to the end, and the line up to here away.
            KeyCode::Char('a') if control => self.cursor = 0,
            KeyCode::Char('e') if control => self.cursor = self.len(),
            KeyCode::Char('u') if control => {
                self.value.replace_range(..self.at_cursor(), "");
                self.cursor = 0;
            }
            _ => return false,
        }
        true
    }

    /// The part of the field that fits in `width` cells, and the column the cursor is at in
    /// it. A field longer than the room scrolls to keep the cursor in view.
    pub(crate) fn shown(&self, width: u16) -> (String, u16) {
        let width = width as usize;
        if width == 0 {
            return (String::new(), 0);
        }
        let chars = self.chars();
        let start = self.cursor.saturating_add(1).saturating_sub(width);
        let shown: String = chars[start..(start + width).min(chars.len())]
            .iter()
            .map(|&c| if self.masked { '*' } else { c })
            .collect();
        (shown, (self.cursor - start) as u16)
    }

    fn len(&self) -> usize {
        self.chars().len()
    }

    fn chars(&self) -> Vec<char> {
        self.value.chars().collect()
    }

    /// Where the cursor is, in bytes.
    fn at_cursor(&self) -> usize {
        self.value
            .char_indices()
            .nth(self.cursor)
            .map_or(self.value.len(), |(at, _)| at)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pressed(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    fn plain(code: KeyCode) -> KeyEvent {
        pressed(code, KeyModifiers::NONE)
    }

    const CONTROL: KeyModifiers = KeyModifiers::CONTROL;

    fn typed(field: &mut TextField, keys: &[KeyEvent]) -> bool {
        keys.iter().all(|key| field.take(*key))
    }

    /// Characters go in where the cursor is, and the keys that edit and move do what they say.
    #[test]
    fn what_is_typed_goes_in_where_the_cursor_is() {
        let mut field = TextField::default();
        assert!(typed(
            &mut field,
            &[
                plain(KeyCode::Char('a')),
                plain(KeyCode::Char('b')),
                plain(KeyCode::Char('c'))
            ]
        ));
        assert_eq!(field.shown(20), ("abc".to_string(), 3));

        assert!(field.take(plain(KeyCode::Left)));
        assert!(field.take(plain(KeyCode::Char('X'))));
        assert_eq!(field.shown(20), ("abXc".to_string(), 3));
        assert!(field.take(plain(KeyCode::Backspace)));
        assert!(field.take(plain(KeyCode::Delete)));
        assert_eq!(field.shown(20), ("ab".to_string(), 2));

        assert!(field.take(pressed(KeyCode::Char('a'), CONTROL)));
        assert!(field.take(plain(KeyCode::Delete)));
        assert!(field.take(plain(KeyCode::End)));
        assert_eq!(field.shown(20), ("b".to_string(), 1));

        assert!(typed(
            &mut field,
            &[
                plain(KeyCode::Char('c')),
                plain(KeyCode::Char('d')),
                plain(KeyCode::Home)
            ]
        ));
        assert!(field.take(pressed(KeyCode::Char('u'), CONTROL)));
        assert_eq!(field.shown(20), ("bcd".to_string(), 0));
        // Erasing from the start erases nothing, and leaves nothing to go back over.
        assert!(field.take(pressed(KeyCode::Char('u'), CONTROL)));
        assert!(field.take(plain(KeyCode::Backspace)));
        assert!(field.take(plain(KeyCode::Left)));
        assert_eq!(field.shown(20), ("bcd".to_string(), 0));
    }

    /// The keys that are not the field's are left to whoever is listening, and they leave the
    /// field as it was.
    #[test]
    fn keys_that_are_not_the_field_s_are_left_alone() {
        let mut field = TextField::new("ab", false);
        for key in [
            plain(KeyCode::Tab),
            plain(KeyCode::BackTab),
            plain(KeyCode::Enter),
            plain(KeyCode::Esc),
            plain(KeyCode::Up),
            plain(KeyCode::Down),
            plain(KeyCode::F(2)),
            pressed(KeyCode::Char('y'), CONTROL),
            pressed(KeyCode::Char('c'), CONTROL),
            pressed(KeyCode::Char('v'), KeyModifiers::SUPER),
        ] {
            assert!(!field.take(key), "{key:?}");
        }
        assert_eq!(field.shown(20), ("ab".to_string(), 2));
    }

    /// A masked field shows a star for each character, wherever the cursor is.
    #[test]
    fn a_masked_field_shows_a_star_for_each_character() {
        let mut field = TextField::new("secret", true);
        assert_eq!(field.shown(20), ("******".to_string(), 6));
        assert!(field.take(plain(KeyCode::Left)));
        assert_eq!(field.shown(20), ("******".to_string(), 5));
        assert_eq!(TextField::new("", true).shown(20), (String::new(), 0));
        // Nor is it printed out by whoever looks at the field.
        assert!(!format!("{:?}", TextField::new("SENTINEL", true)).contains("SENTINEL"));
        assert!(format!("{:?}", TextField::new("/srv", false)).contains("/srv"));
    }

    /// A field longer than the room scrolls just enough to keep the cursor in view.
    #[test]
    fn a_long_field_scrolls_to_keep_the_cursor_in_view() {
        let mut field = TextField::new("abcdef", false);
        // The cursor past the last character takes the last cell.
        assert_eq!(field.shown(4), ("def".to_string(), 3));
        // Back into the first four characters: the field starts over from its beginning.
        assert!(field.take(plain(KeyCode::Left)));
        assert!(field.take(plain(KeyCode::Left)));
        assert!(field.take(plain(KeyCode::Left)));
        assert_eq!(field.shown(4), ("abcd".to_string(), 3));
        assert!(field.take(plain(KeyCode::Home)));
        assert_eq!(field.shown(4), ("abcd".to_string(), 0));
        assert_eq!(field.shown(0), (String::new(), 0));
    }
}
