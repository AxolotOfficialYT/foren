//! Translate the active tab's egui events into DOM input. Browser shortcuts
//! have already been consumed. Never forward clipboard contents or raw IME text.

use std::collections::HashMap;

use eframe::egui::{Event, Key, Modifiers, MouseWheelUnit, PointerButton, Pos2, Rect};

use crate::web::UiEvent;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PointerPhase {
    Move,
    Down,
    Up,
    Cancel,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyboardTarget {
    Browser,
    Page,
    // The native editing overlay owns text insertion and form submission.
    Editor,
}

#[derive(Default)]
pub struct PageInput {
    buttons: u32,
    pointer: Option<Pos2>,
    pub active_node: Option<u32>,
    pub pointer_focus: bool,
    /// A plain click sets a possible start for dragging or Shift+click. It
    /// should not highlight or copy a character on its own.
    pub text_anchor: Option<(usize, usize)>,
    // Track physical presses so a key released after a browser shortcut or
    // a tab change cannot leak a key the page never received.
    keys: HashMap<Key, (Key, String)>,
    frame: Option<u64>,
}

pub struct InputFrame<'a> {
    pub number: u64,
    pub events: &'a [Event],
    pub modifiers: Modifiers,
    pub hover: Option<Pos2>,
    pub viewport: Rect,
    pub popup: Option<Rect>,
    pub zoom: f32,
    pub keyboard: KeyboardTarget,
}

impl PageInput {
    fn release_keys(&mut self, send: &mut impl FnMut(UiEvent)) {
        for (physical, (logical, key)) in self.keys.drain() {
            send(UiEvent::Key {
                pressed: false,
                key,
                code: code_for(physical),
                key_code: legacy_code(logical),
                modifiers: Modifiers::NONE,
                repeat: false,
                editing: false,
            });
        }
    }

    fn cancel_pointer(&mut self, send: &mut impl FnMut(UiEvent)) {
        if self.buttons != 0 {
            self.buttons = 0;
            send(UiEvent::Pointer {
                phase: PointerPhase::Cancel,
                node_id: None,
                x: 0.0,
                y: 0.0,
                button: -1,
                buttons: 0,
                modifiers: Modifiers::NONE,
            });
        }
        self.pointer = None;
        self.active_node = None;
        self.text_anchor = None;
    }

    pub fn deactivate(&mut self, send: &mut impl FnMut(UiEvent)) {
        self.cancel_pointer(send);
        self.release_keys(send);
    }

    pub fn forward(
        &mut self,
        frame: InputFrame<'_>,
        hit: impl Fn(f32, f32) -> Option<u32>,
        mut send: impl FnMut(UiEvent),
    ) {
        // egui can run more than one layout pass with the same input.
        if self.frame == Some(frame.number) {
            return;
        }
        self.frame = Some(frame.number);
        if frame.keyboard == KeyboardTarget::Browser {
            self.release_keys(&mut send);
        }
        let inside = |pos| {
            frame.viewport.contains(pos) && !frame.popup.is_some_and(|rect| rect.contains(pos))
        };
        let css = |pos: Pos2| (pos - frame.viewport.min) / frame.zoom;
        for (index, event) in frame.events.iter().enumerate() {
            let next = frame.events.get(index + 1);
            match *event {
                Event::PointerMoved(pos) => {
                    self.pointer = Some(pos);
                    if !inside(pos) || matches!(next, Some(Event::PointerMoved(_))) {
                        continue;
                    }
                    let p = css(pos);
                    send(UiEvent::Pointer {
                        phase: PointerPhase::Move,
                        node_id: hit(p.x, p.y),
                        x: p.x,
                        y: p.y,
                        button: -1,
                        buttons: self.buttons,
                        modifiers: frame.modifiers,
                    });
                }
                Event::PointerButton {
                    pos,
                    button,
                    pressed,
                    modifiers,
                } => {
                    self.pointer = Some(pos);
                    let (button, mask) = match button {
                        PointerButton::Primary => (0, 1),
                        PointerButton::Middle => (1, 4),
                        PointerButton::Secondary => (2, 2),
                        PointerButton::Extra1 => (3, 8),
                        PointerButton::Extra2 => (4, 16),
                    };
                    if pressed {
                        if !inside(pos) {
                            continue;
                        }
                        self.buttons |= mask;
                    } else {
                        if self.buttons & mask == 0 {
                            continue;
                        }
                        self.buttons &= !mask;
                    }
                    let p = css(pos);
                    let node_id = if inside(pos) { hit(p.x, p.y) } else { None };
                    if button == 0 {
                        self.active_node = if pressed { node_id } else { None };
                        if pressed {
                            self.pointer_focus = true;
                        }
                    }
                    send(UiEvent::Pointer {
                        phase: if pressed {
                            PointerPhase::Down
                        } else {
                            PointerPhase::Up
                        },
                        node_id,
                        x: p.x,
                        y: p.y,
                        button,
                        buttons: self.buttons,
                        modifiers,
                    });
                }
                Event::MouseWheel {
                    unit,
                    delta,
                    modifiers,
                    ..
                } => {
                    // Ctrl+wheel belongs to the browser's zoom control.
                    if modifiers.ctrl || modifiers.mac_cmd {
                        continue;
                    }
                    let Some(pos) = self.pointer.or(frame.hover).filter(|p| inside(*p)) else {
                        continue;
                    };
                    let p = css(pos);
                    let (delta_mode, scale) = match unit {
                        MouseWheelUnit::Point => (0, frame.zoom.recip()),
                        MouseWheelUnit::Line => (1, 1.0),
                        MouseWheelUnit::Page => (2, 1.0),
                    };
                    // egui describes content motion. DOM deltas describe scroll motion.
                    send(UiEvent::Wheel {
                        node_id: hit(p.x, p.y),
                        x: p.x,
                        y: p.y,
                        delta_x: -delta.x * scale,
                        delta_y: -delta.y * scale,
                        delta_mode,
                        modifiers,
                    });
                }
                Event::Key {
                    key,
                    physical_key,
                    pressed,
                    repeat,
                    modifiers,
                } if frame.keyboard != KeyboardTarget::Browser => {
                    let physical = physical_key.unwrap_or(key);
                    let (logical, value) = if pressed {
                        if repeat && !self.keys.contains_key(&physical) {
                            continue;
                        }
                        self.pointer_focus = false;
                        let value = key_value(key, modifiers, next);
                        self.keys.insert(physical, (key, value.clone()));
                        (key, value)
                    } else if let Some(press) = self.keys.remove(&physical) {
                        press
                    } else {
                        continue;
                    };
                    send(UiEvent::Key {
                        pressed,
                        key: value,
                        code: code_for(physical),
                        key_code: legacy_code(logical),
                        modifiers,
                        repeat: pressed && repeat,
                        editing: frame.keyboard == KeyboardTarget::Editor,
                    });
                }
                Event::PointerGone => self.cancel_pointer(&mut send),
                Event::WindowFocused(false) => self.deactivate(&mut send),
                _ => {}
            }
        }
    }
}

fn key_value(key: Key, mods: Modifiers, next: Option<&Event>) -> String {
    use Key::*;
    let name = key.name();
    let printable = name.len() == 1
        || matches!(key, Quote | Space)
        || key.symbol_or_name().chars().count() == 1;
    if printable && !mods.ctrl && !mods.mac_cmd {
        // Use the layout's actual character, including non-US mappings.
        if let Some(Event::Text(s)) = next {
            if s.chars().count() == 1 && !s.chars().any(char::is_control) {
                return s.clone();
            }
        }
    }
    let value = match key {
        Space => " ",
        ArrowUp => "ArrowUp",
        ArrowDown => "ArrowDown",
        ArrowLeft => "ArrowLeft",
        ArrowRight => "ArrowRight",
        ShiftLeft | ShiftRight => "Shift",
        ControlLeft | ControlRight => "Control",
        AltLeft | AltRight => "Alt",
        SuperLeft | SuperRight => "Meta",
        Menu => "ContextMenu",
        Minus => "-",
        Quote => "'",
        _ if name.len() == 1 && !mods.shift => return name.to_ascii_lowercase(),
        _ if printable => key.symbol_or_name(),
        _ => name,
    };
    value.to_string()
}

fn code_for(key: Key) -> String {
    use Key::*;
    let name = key.name();
    let code = match key {
        ArrowUp => "ArrowUp",
        ArrowDown => "ArrowDown",
        ArrowLeft => "ArrowLeft",
        ArrowRight => "ArrowRight",
        SuperLeft => "MetaLeft",
        SuperRight => "MetaRight",
        Menu => "ContextMenu",
        Colon | Semicolon => "Semicolon",
        OpenBracket | OpenCurlyBracket => "BracketLeft",
        CloseBracket | CloseCurlyBracket => "BracketRight",
        Pipe | Backslash => "Backslash",
        Questionmark | Slash => "Slash",
        Exclamationmark => "Digit1",
        Backtick => "Backquote",
        Plus | Equals => "Equal",
        _ if name.len() == 1 && name.as_bytes()[0].is_ascii_digit() => {
            return format!("Digit{name}")
        }
        _ if name.len() == 1 => return format!("Key{name}"),
        _ => name,
    };
    code.to_string()
}

fn legacy_code(key: Key) -> u32 {
    use Key::*;
    match key {
        Backspace => 8,
        Tab => 9,
        Enter => 13,
        ShiftLeft | ShiftRight => 16,
        ControlLeft | ControlRight => 17,
        AltLeft | AltRight => 18,
        Pause => 19,
        CapsLock => 20,
        Escape => 27,
        Space => 32,
        PageUp => 33,
        PageDown => 34,
        End => 35,
        Home => 36,
        ArrowLeft => 37,
        ArrowUp => 38,
        ArrowRight => 39,
        ArrowDown => 40,
        Insert => 45,
        Delete => 46,
        Exclamationmark => 49,
        SuperLeft => 91,
        SuperRight => 92,
        Menu => 93,
        NumLock => 144,
        ScrollLock => 145,
        Colon | Semicolon => 186,
        Plus | Equals => 187,
        Comma => 188,
        Minus => 189,
        Period => 190,
        Slash | Questionmark => 191,
        Backtick => 192,
        OpenBracket | OpenCurlyBracket => 219,
        Pipe | Backslash => 220,
        CloseBracket | CloseCurlyBracket => 221,
        Quote => 222,
        _ if key.name().len() == 1 => key.name().as_bytes()[0].into(),
        _ => key
            .name()
            .strip_prefix('F')
            .and_then(|n| n.parse::<u32>().ok())
            .map_or(0, |n| n + 111),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{pos2, vec2, MouseWheelSource, TouchPhase};
    use std::cell::RefCell;

    fn route(
        state: &mut PageInput,
        number: u64,
        events: &[Event],
        keyboard: KeyboardTarget,
    ) -> Vec<UiEvent> {
        let sent = RefCell::new(Vec::new());
        state.forward(
            InputFrame {
                number,
                events,
                keyboard,
                modifiers: Modifiers::NONE,
                hover: Some(pos2(40.0, 100.0)),
                viewport: Rect::from_min_size(pos2(20.0, 80.0), vec2(400.0, 250.0)),
                popup: Some(Rect::from_min_size(pos2(300.0, 100.0), vec2(50.0, 100.0))),
                zoom: 2.0,
            },
            |_, _| Some(13),
            |event| sent.borrow_mut().push(event),
        );
        sent.into_inner()
    }

    fn key(pressed: bool, repeat: bool) -> Event {
        Event::Key {
            key: Key::Z,
            physical_key: Some(Key::Y),
            pressed,
            repeat,
            modifiers: Modifiers::SHIFT,
        }
    }

    #[test]
    fn keyboard_uses_layout_text_physical_codes_and_pairs_releases() {
        let mut state = PageInput::default();
        let events = [
            key(true, false),
            Event::Text("Ż".into()),
            key(true, true),
            Event::Text("Ż".into()),
            key(false, false),
        ];
        let sent = route(&mut state, 1, &events, KeyboardTarget::Editor);
        assert_eq!(sent.len(), 3);
        for (i, event) in sent.iter().enumerate() {
            let UiEvent::Key {
                pressed,
                key,
                code,
                key_code,
                modifiers,
                repeat,
                editing,
            } = event
            else {
                panic!()
            };
            assert_eq!(key, "Ż");
            assert_eq!(code, "KeyY");
            assert_eq!(*key_code, 90);
            assert!(modifiers.shift && *editing);
            assert_eq!(*pressed, i < 2);
            assert_eq!(*repeat, i == 1);
        }
        assert!(route(&mut state, 1, &events, KeyboardTarget::Editor).is_empty());
        assert_eq!(
            key_value(Key::ArrowDown, Modifiers::NONE, None),
            "ArrowDown"
        );
        assert_eq!(key_value(Key::Space, Modifiers::NONE, None), " ");
        assert_eq!(legacy_code(Key::Enter), 13);
        assert_eq!(code_for(Key::Num1), "Digit1");
        assert_eq!(code_for(Key::ControlRight), "ControlRight");
    }

    #[test]
    fn toolbar_text_shortcuts_and_paste_never_reach_page() {
        let mut state = PageInput::default();
        let private = [
            key(true, false),
            Event::Text("z".into()),
            Event::Paste("secret".into()),
        ];
        assert!(route(&mut state, 1, &private, KeyboardTarget::Browser).is_empty());
        assert!(route(
            &mut state,
            2,
            &[key(true, true), key(false, false)],
            KeyboardTarget::Page
        )
        .is_empty());
        assert!(route(&mut state, 3, &private[1..], KeyboardTarget::Page).is_empty());
        let ordinary = route(&mut state, 4, &[key(true, false)], KeyboardTarget::Page);
        assert!(matches!(
            ordinary.as_slice(),
            [UiEvent::Key { pressed: true, .. }]
        ));
        let blurred = route(&mut state, 5, &private, KeyboardTarget::Browser);
        assert!(matches!(
            blurred.as_slice(),
            [UiEvent::Key { pressed: false, .. }]
        ));
    }

    #[test]
    fn pointer_masks_follow_event_order_and_clear_on_release_outside_page() {
        let mut state = PageInput::default();
        let button = |button, pressed, pos| Event::PointerButton {
            pos,
            button,
            pressed,
            modifiers: Modifiers::ALT,
        };
        let page = pos2(60.0, 140.0);
        let toolbar = pos2(30.0, 40.0);
        let popup = pos2(325.0, 175.0);
        use PointerButton::*;
        let sent = route(
            &mut state,
            1,
            &[
                button(Primary, true, toolbar),
                button(Primary, false, page),
                button(Primary, true, popup),
                button(Secondary, true, page),
                button(Middle, true, page),
                Event::PointerMoved(page),
                button(Secondary, false, page),
                button(Middle, false, toolbar),
            ],
            KeyboardTarget::Page,
        );
        let transitions: Vec<_> = sent
            .iter()
            .map(|event| {
                let UiEvent::Pointer {
                    button,
                    buttons,
                    x,
                    y,
                    node_id,
                    ..
                } = event
                else {
                    panic!()
                };
                (*button, *buttons, *x, *y, *node_id)
            })
            .collect();
        assert_eq!(
            transitions,
            [
                (2, 2, 20.0, 30.0, Some(13)),
                (1, 6, 20.0, 30.0, Some(13)),
                (-1, 6, 20.0, 30.0, Some(13)),
                (2, 4, 20.0, 30.0, Some(13)),
                (1, 0, 5.0, -20.0, None),
            ]
        );
        assert_eq!(state.buttons, 0);
    }

    #[test]
    fn wheel_units_follow_zoom_and_exclude_browser_zoom() {
        let mut state = PageInput::default();
        let wheel = |unit, modifiers| Event::MouseWheel {
            unit,
            delta: vec2(-4.0, 6.0),
            modifiers,
            phase: TouchPhase::Move,
            source: MouseWheelSource::Unknown,
        };
        let sent = route(
            &mut state,
            1,
            &[
                wheel(MouseWheelUnit::Point, Modifiers::NONE),
                wheel(MouseWheelUnit::Line, Modifiers::SHIFT),
                wheel(MouseWheelUnit::Page, Modifiers::NONE),
                wheel(MouseWheelUnit::Line, Modifiers::CTRL),
            ],
            KeyboardTarget::Page,
        );
        assert_eq!(sent.len(), 3);
        for (mode, event) in sent.iter().enumerate() {
            let UiEvent::Wheel {
                delta_mode,
                delta_x,
                delta_y,
                x,
                y,
                modifiers,
                ..
            } = event
            else {
                panic!()
            };
            assert_eq!((*x, *y), (10.0, 10.0));
            assert_eq!(*delta_mode, mode as u32);
            assert_eq!(
                (*delta_x, *delta_y),
                if mode == 0 { (2.0, -3.0) } else { (4.0, -6.0) }
            );
            assert_eq!(modifiers.shift, mode == 1);
        }
    }
}
