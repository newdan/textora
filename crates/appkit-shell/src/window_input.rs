use appkit_core::edit_command::EditCommand;
use ui::core::widget::{KeyCode, Modifiers};
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event::MouseScrollDelta;
use winit::keyboard::{Key, ModifiersState, NamedKey};
use winit::window::Window;

#[derive(Default)]
pub struct ImeCursorAreaCache {
    last_area: Option<(PhysicalPosition<i32>, PhysicalSize<u32>)>,
}

impl ImeCursorAreaCache {
    fn update(&mut self, caret: ui::Rect) -> Option<(PhysicalPosition<i32>, PhysicalSize<u32>)> {
        const MIN_IME_WIDTH_PX: f32 = 2.0;
        let area = (
            PhysicalPosition::new(caret.x.round() as i32, caret.y.round() as i32),
            PhysicalSize::new(caret.w.max(MIN_IME_WIDTH_PX).round() as u32, caret.h.round() as u32),
        );
        if self.last_area == Some(area) {
            return None;
        }
        self.last_area = Some(area);
        Some(area)
    }

    pub fn invalidate(&mut self) {
        self.last_area = None;
    }

    /// 传入窗口物理坐标中的完整光标矩形，由系统决定候选窗放在哪一侧。
    pub fn submit(&mut self, window: &Window, caret: Option<ui::Rect>) {
        let Some(rect) = caret else {
            self.invalidate();
            return;
        };
        if let Some((position, size)) = self.update(rect) {
            window.set_ime_cursor_area(position, size);
        }
    }
}

/// Resolves Markdown formatting from physical keys before layout-specific text conversion.
pub fn markdown_semantic_shortcut(
    physical_key: winit::keyboard::PhysicalKey,
    modifiers: Modifiers,
) -> Option<ui::plugin::SemanticEditCommand> {
    use winit::keyboard::{KeyCode as PhysicalCode, PhysicalKey};

    let PhysicalKey::Code(code) = physical_key else {
        return None;
    };
    let character = match code {
        PhysicalCode::KeyB => 'b',
        PhysicalCode::KeyI => 'i',
        PhysicalCode::KeyK => 'k',
        PhysicalCode::KeyE => 'e',
        PhysicalCode::KeyX => 'x',
        PhysicalCode::KeyT => 't',
        PhysicalCode::KeyC => 'c',
        PhysicalCode::Digit1 => '1',
        PhysicalCode::Digit2 => '2',
        PhysicalCode::Digit3 => '3',
        PhysicalCode::Digit4 => '4',
        PhysicalCode::Digit5 => '5',
        PhysicalCode::Digit6 => '6',
        PhysicalCode::Digit7 => '7',
        PhysicalCode::Digit8 => '8',
        PhysicalCode::Digit9 => '9',
        _ => return None,
    };
    markdown_semantic_shortcut_for_key(KeyCode::Char(character), modifiers)
}

/// Shared command table for physical keyboard adapters and logical-key clients.
pub fn markdown_semantic_shortcut_for_key(
    key: KeyCode,
    modifiers: Modifiers,
) -> Option<ui::plugin::SemanticEditCommand> {
    use ui::plugin::SemanticEditCommand;

    if !(modifiers.cmd || modifiers.ctrl) {
        return None;
    }
    let KeyCode::Char(character) = key else {
        return None;
    };
    match (character.to_ascii_lowercase(), modifiers.shift, modifiers.alt) {
        ('b', false, false) => Some(SemanticEditCommand::ToggleBold),
        ('i', false, false) => Some(SemanticEditCommand::ToggleItalic),
        ('k', false, false) => Some(SemanticEditCommand::InsertLink),
        ('e', false, false) => Some(SemanticEditCommand::ToggleInlineCode),
        ('x', true, false) => Some(SemanticEditCommand::ToggleStrikethrough),
        ('7', true, false) => Some(SemanticEditCommand::OrderedList),
        ('8', true, false) => Some(SemanticEditCommand::UnorderedList),
        ('9', true, false) => Some(SemanticEditCommand::Quote),
        ('1'..='6', false, true) => {
            Some(SemanticEditCommand::SetHeadingLevel(character as u8 - b'0'))
        }
        ('t', false, true) => Some(SemanticEditCommand::TaskList),
        ('c', false, true) => Some(SemanticEditCommand::CodeBlock),
        _ => None,
    }
}

const WHEEL_LINES_PER_EVENT: f32 = 3.0;

/// Returns whether the operating system assigned this key event to an IME.
pub fn is_ime_process_key(logical_key: &Key) -> bool {
    matches!(logical_key, Key::Named(NamedKey::Process))
}

/// Converts winit modifier state into the UI's modifier representation.
pub fn ui_modifiers(state: ModifiersState) -> Modifiers {
    Modifiers {
        shift: state.shift_key(),
        cmd: state.super_key(),
        alt: state.alt_key(),
        ctrl: state.control_key(),
    }
}

/// Converts a winit logical key and event text into a UI key code.
///
/// Preserves named Tab as a semantic command. Other keys prefer event text for
/// keyboard-layout and Shift combinations, then fall back to the logical key.
pub fn winit_key_to_keycode(logical_key: &Key, text: Option<&str>) -> Option<KeyCode> {
    if is_ime_process_key(logical_key) {
        return None;
    }
    if matches!(logical_key, Key::Named(NamedKey::Tab)) {
        return Some(KeyCode::Tab);
    }

    if let Some(text) = text
        && !text.is_empty()
        && let Some(character) = text.chars().next()
        && !character.is_control()
    {
        return Some(KeyCode::Char(character));
    }

    if let Key::Character(characters) = logical_key
        && let Some(character) = characters.chars().next()
    {
        return Some(KeyCode::Char(character));
    }

    match logical_key {
        Key::Named(NamedKey::Escape) => Some(KeyCode::Escape),
        Key::Named(NamedKey::Enter) => Some(KeyCode::Enter),
        Key::Named(NamedKey::Backspace) => Some(KeyCode::Backspace),
        Key::Named(NamedKey::Delete) => Some(KeyCode::Delete),
        Key::Named(NamedKey::Tab) => Some(KeyCode::Tab),
        Key::Named(NamedKey::Space) => Some(KeyCode::Char(' ')),
        Key::Named(NamedKey::ArrowUp) => Some(KeyCode::Up),
        Key::Named(NamedKey::ArrowDown) => Some(KeyCode::Down),
        Key::Named(NamedKey::ArrowLeft) => Some(KeyCode::Left),
        Key::Named(NamedKey::ArrowRight) => Some(KeyCode::Right),
        Key::Named(NamedKey::Home) => Some(KeyCode::Home),
        Key::Named(NamedKey::End) => Some(KeyCode::End),
        Key::Named(NamedKey::PageUp) => Some(KeyCode::PageUp),
        Key::Named(NamedKey::PageDown) => Some(KeyCode::PageDown),
        _ => None,
    }
}

/// Converts winit scroll deltas into UI pixel deltas.
pub fn scroll_delta_pixels(delta: &MouseScrollDelta, line_height: f32) -> (f32, f32) {
    match delta {
        MouseScrollDelta::LineDelta(x, y) => {
            let pixels_per_line_event = line_height * WHEEL_LINES_PER_EVENT;
            (*x * pixels_per_line_event, *y * pixels_per_line_event)
        }
        MouseScrollDelta::PixelDelta(position) => (position.x as f32, position.y as f32),
    }
}

/// Allows navigation and non-editing commands while an IME preedit is active.
pub fn command_allowed_during_preedit(preedit_text: &str, command: &EditCommand) -> bool {
    preedit_text.is_empty() || !command_mutates_document(command)
}

fn command_mutates_document(command: &EditCommand) -> bool {
    matches!(
        command,
        EditCommand::InsertChar(_)
            | EditCommand::InsertText(_)
            | EditCommand::InsertNewline
            | EditCommand::Backspace
            | EditCommand::DeleteForward
            | EditCommand::DeleteRange(_)
            | EditCommand::ReplaceRange { .. }
            | EditCommand::Cut
            | EditCommand::Paste
            | EditCommand::PastePlainText
            | EditCommand::Undo
            | EditCommand::Redo
            | EditCommand::Tab
    )
}

#[cfg(test)]
mod tests {
    use appkit_core::edit_command::EditCommand;
    use ui::core::widget::KeyCode;
    use winit::dpi::PhysicalPosition;
    use winit::event::MouseScrollDelta;
    use winit::keyboard::{Key, ModifiersState, NamedKey};

    use super::{
        command_allowed_during_preedit, is_ime_process_key, scroll_delta_pixels, ui_modifiers,
        winit_key_to_keycode,
    };

    #[test]
    fn ime_area_resubmits_only_when_pixels_change_or_cache_is_invalidated() {
        let mut cache = super::ImeCursorAreaCache::default();
        let (position, size) =
            cache.update(ui::Rect::new(10.1, 20.1, 1.0, 15.1)).expect("首次提交光标区域");
        assert_eq!((position.x, position.y, size.width, size.height), (10, 20, 2, 15));
        assert!(cache.update(ui::Rect::new(10.4, 20.4, 2.0, 15.4)).is_none());
        let moved = ui::Rect::new(10.6, 20.4, 2.0, 15.4);
        assert!(cache.update(moved).is_some());
        cache.invalidate();
        assert!(cache.update(moved).is_some());
    }

    #[test]
    fn ime_process_key_never_falls_back_to_event_text() {
        assert_eq!(winit_key_to_keycode(&Key::Named(NamedKey::Process), Some("a")), None);
    }

    #[test]
    fn identifies_ime_process_key() {
        assert!(is_ime_process_key(&Key::Named(NamedKey::Process)));
        assert!(!is_ime_process_key(&Key::Named(NamedKey::Enter)));
    }

    #[test]
    fn maps_all_supported_ui_modifiers() {
        let state = ModifiersState::SHIFT
            | ModifiersState::SUPER
            | ModifiersState::ALT
            | ModifiersState::CONTROL;

        let modifiers = ui_modifiers(state);

        assert!(modifiers.shift);
        assert!(modifiers.cmd);
        assert!(modifiers.alt);
        assert!(modifiers.ctrl);
    }

    #[test]
    fn blocks_document_mutations_during_preedit() {
        let mutating_commands = [
            EditCommand::InsertChar("a".into()),
            EditCommand::InsertText("text".into()),
            EditCommand::InsertNewline,
            EditCommand::Backspace,
            EditCommand::DeleteForward,
            EditCommand::Tab,
            EditCommand::Cut,
            EditCommand::Paste,
            EditCommand::PastePlainText,
            EditCommand::Undo,
            EditCommand::Redo,
        ];

        for command in mutating_commands {
            assert!(!command_allowed_during_preedit("拼", &command), "{command:?}");
        }

        assert!(command_allowed_during_preedit("拼", &EditCommand::MoveLeft));
        assert!(command_allowed_during_preedit("拼", &EditCommand::ExtendRight));
        assert!(command_allowed_during_preedit("", &EditCommand::InsertChar("a".into())));
    }

    macro_rules! keycode_cases {
        ($($name:ident: $key:expr, $event_text:expr => $expected:expr),+ $(,)?) => {
            $(
                #[test]
                fn $name() {
                    assert_eq!(winit_key_to_keycode(&$key, $event_text), $expected);
                }
            )+
        };
    }

    keycode_cases! {
        keycode_prefers_event_text_for_character_input:
            Key::Character("1".into()), Some("!") => Some(KeyCode::Char('!')),
        keycode_falls_back_to_logical_character_after_control_text:
            Key::Character("a".into()), Some("\x01") => Some(KeyCode::Char('a')),
        keycode_maps_named_control_keys:
            Key::Named(NamedKey::Escape), None => Some(KeyCode::Escape),
        keycode_maps_named_tab_to_semantic_tab_despite_event_text:
            Key::Named(NamedKey::Tab), Some("\t") => Some(KeyCode::Tab),
        keycode_maps_named_space_without_event_text:
            Key::Named(NamedKey::Space), None => Some(KeyCode::Char(' ')),
    }

    #[test]
    fn scroll_delta_converts_line_units_to_pixels() {
        assert_eq!(
            scroll_delta_pixels(&MouseScrollDelta::LineDelta(1.0, -2.0), 10.0),
            (30.0, -60.0),
        );
    }

    #[test]
    fn scroll_delta_preserves_pixel_units() {
        assert_eq!(
            scroll_delta_pixels(
                &MouseScrollDelta::PixelDelta(PhysicalPosition::new(4.5, -7.25)),
                10.0,
            ),
            (4.5, -7.25),
        );
    }
}
