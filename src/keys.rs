//! Moving over a row of buttons, as both screens' h/l/Enter keys do.

use ratatui::crossterm::event::KeyCode;

/// The button a key picks after moving `cursor` over `buttons`: left and right move it
/// (kept in range), Enter and space pick the one under it.
pub fn button<B: Copy>(cursor: &mut usize, buttons: &[B], key: KeyCode) -> Option<B> {
    match key {
        KeyCode::Char('h') | KeyCode::Left => *cursor = cursor.saturating_sub(1),
        KeyCode::Char('l') | KeyCode::Right => {
            *cursor = (*cursor + 1).min(buttons.len().saturating_sub(1));
        }
        KeyCode::Enter | KeyCode::Char(' ') => return buttons.get(*cursor).copied(),
        _ => {}
    }
    None
}

#[cfg(test)]
#[path = "keys_test.rs"]
mod tests;
