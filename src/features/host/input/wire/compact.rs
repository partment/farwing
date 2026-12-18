//! V2 and V3: fixed-width, network byte order. Only the unordered channel can
//! carry previews. CONTROL establishes exact positions and all input edges.
use super::{Event, Position, button, key};
use crate::features::remote_input::InputEvent;
use crate::protocol::keyboard::KeyboardKey;
use bytes::{Buf, BufMut};

pub(crate) const PREFIX: &[u8] = b"OU2";

pub(crate) fn preview(p: Position) -> [u8; 20] {
    let mut bytes = [0; 20];
    let mut out = &mut bytes[..];
    out.put_u64(p.anchor);
    out.put_u32(p.revision);
    out.put_i32(p.screen);
    for v in [p.x, p.y] {
        out.put_u16((v * 65535.0).round() as u16);
    }
    bytes
}

pub(crate) fn read_preview(mut bytes: &[u8]) -> Option<Position> {
    if bytes.len() != 20 {
        return None;
    }
    let p = Position {
        anchor: bytes.get_u64(),
        revision: bytes.get_u32(),
        screen: bytes.get_i32(),
        x: f64::from(bytes.get_u16()) / 65535.0,
        y: f64::from(bytes.get_u16()) / 65535.0,
    };
    (p.anchor != 0 && p.revision != 0 && p.screen >= 0).then_some(p)
}

pub(crate) fn anchor(p: Position) -> Vec<u8> {
    let mut out = Vec::with_capacity(32);
    out.extend_from_slice(PREFIX);
    out.put_u8(b'P');
    out.put_u64(p.anchor);
    out.put_i32(p.screen);
    out.put_f64(p.x);
    out.put_f64(p.y);
    out
}

// V3 only. A press ends the preview anchor, so no anchor id is needed.
// Keep full precision and the display id in the same reliable message.
pub(crate) fn positioned_press(screen: i32, x: f64, y: f64, button: u8) -> Vec<u8> {
    let mut out = Vec::with_capacity(25);
    out.extend_from_slice(PREFIX);
    out.put_u8(b'D');
    out.put_i32(screen);
    out.put_f64(x);
    out.put_f64(y);
    out.put_u8(button);
    out
}

pub(crate) fn read_press(bytes: &[u8]) -> Option<(Event, u8)> {
    let mut body = bytes.strip_prefix(PREFIX)?;
    if body.len() != 22 || body.get_u8() != b'D' {
        return None;
    }
    let screen = body.get_i32();
    if screen < 0 {
        return None;
    }
    let point = Event::Absolute {
        screen: Some(screen),
        x: body.get_f64(),
        y: body.get_f64(),
    };
    point.validate().ok()?;
    Some((point, button(body[0].into()).ok()?))
}

pub(crate) fn control(event: &InputEvent) -> Vec<u8> {
    let mut out = Vec::with_capacity(12);
    out.extend_from_slice(PREFIX);
    match *event {
        InputEvent::Relative { x, y } => {
            out.put_u8(b'R');
            out.put_i32(x);
            out.put_i32(y);
        }
        InputEvent::Button { button, down } => {
            out.put_u8(b'B');
            out.put_u8(button as u8);
            out.put_u8(u8::from(down));
        }
        InputEvent::Wheel { delta, horizontal } => {
            out.put_u8(b'W');
            out.put_i32(delta);
            out.put_u8(u8::from(horizontal));
        }
        InputEvent::Key {
            key,
            down,
            lock: None,
            interrupt,
        } => {
            let Some(vk) = key.windows_vk() else {
                return event.encode();
            };
            out.put_u8(b'K');
            out.put_u8(vk as u8);
            out.put_u8(u8::from(down));
            out.put_u8(u8::from(
                interrupt && matches!(key, KeyboardKey::Windows(_)),
            ));
        }
        InputEvent::Heartbeat => out.put_u8(b'H'),
        // Keep state snapshots, lock toggles, touch and gamepads on their
        // established wire formats.
        _ => return event.encode(),
    }
    out
}

pub(crate) fn decode(bytes: &[u8]) -> Option<(Event, Option<Position>)> {
    let (&tag, mut body) = bytes.strip_prefix(PREFIX)?.split_first()?;
    let event = match (tag, body.len()) {
        (b'P', 28) => {
            let p = Position {
                anchor: body.get_u64(),
                revision: 0,
                screen: body.get_i32(),
                x: body.get_f64(),
                y: body.get_f64(),
            };
            p.event().validate().ok()?;
            return (p.anchor != 0 && p.screen >= 0).then_some((p.event(), Some(p)));
        }
        (b'R', 8) => Event::Relative {
            x: body.get_i32(),
            y: body.get_i32(),
        },
        (b'B', 2) if body[1] <= 1 => Event::Button {
            button: button(body[0].into()).ok()?,
            down: body[1] == 1,
        },
        (b'W', 5) if body[4] <= 1 => {
            let delta = body.get_i32();
            if delta.unsigned_abs() > 32_767 {
                return None;
            }
            let (x, y) = if body[0] == 1 { (delta, 0) } else { (0, delta) };
            Event::Wheel { x, y }
        }
        (b'K', 3) if body[1] <= 1 && body[2] <= 1 => Event::Key {
            key: key(body[0].into()).ok()?,
            down: body[1] == 1,
            interruptible: body[2] == 1,
            toggle: None,
        },
        (b'H', 0) => Event::Heartbeat,
        _ => return None,
    };
    event.validate().ok()?;
    Some((event, None))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_positioned_press_is_exact_and_never_a_v2_event_or_preview() {
        for b in [1, 2, 16, 32, 64] {
            let x = 0.123456789;
            let bytes = positioned_press(3, x, 1.0, b);
            assert_eq!(bytes.len(), 25);
            assert!(decode(&bytes).is_none() && read_preview(&bytes).is_none());
            assert!(matches!(read_press(&bytes), Some((Event::Absolute {
                screen: Some(3), x: actual, y: 1.0,
            }, button)) if button == b && actual == x));
            for i in 0..bytes.len() {
                assert!(read_press(&bytes[..i]).is_none());
            }
        }
        for malformed in [
            positioned_press(-1, 0.0, 0.0, 1),
            positioned_press(0, f64::NAN, 0.0, 1),
            positioned_press(0, 0.0, 1.1, 1),
            positioned_press(0, 0.0, 0.0, 3),
        ] {
            assert!(read_press(&malformed).is_none());
        }
    }

    #[test]
    fn compact_positions_keep_control_exact_and_previews_disposable() {
        let p = Position {
            anchor: 27,
            revision: 0,
            screen: 2,
            x: 0.123456789,
            y: 0.99999,
        };
        let data = anchor(p);
        assert_eq!(data.len(), 32);
        let (_, Some(exact)) = decode(&data).unwrap() else {
            panic!()
        };
        assert_eq!(
            (exact.anchor, exact.screen, exact.x, exact.y),
            (27, 2, p.x, p.y)
        );
        assert!(read_preview(&preview(p)).is_none());
        let data = preview(Position { revision: 42, ..p });
        let next = read_preview(&data).unwrap();
        assert_eq!((next.anchor, next.screen, next.revision), (27, 2, 42));
        assert!((next.x - p.x).abs() < 1.0 / 65535.0);
        assert!(decode(&data).is_none());
        assert!(decode(&anchor(Position { x: f64::NAN, ..p })).is_none());
        assert!(decode(&anchor(Position { screen: -1, ..p })).is_none());
    }

    #[test]
    fn compact_edges_have_exact_lengths_and_preserve_native_key_mapping() {
        let key = InputEvent::Key {
            key: KeyboardKey::Mac(0),
            down: true,
            interrupt: true,
            lock: None,
        };
        assert!(matches!(
            decode(&control(&key)),
            Some((
                Event::Key {
                    key: 65,
                    down: true,
                    interruptible: false,
                    ..
                },
                None
            ))
        ));
        for event in [
            key,
            InputEvent::Relative { x: -42, y: 23 },
            InputEvent::Wheel {
                delta: -23,
                horizontal: true,
            },
            InputEvent::Button {
                button: 64,
                down: false,
            },
            InputEvent::Heartbeat,
        ] {
            let mut data = control(&event);
            assert!(data.len() <= 12 && decode(&data).is_some());
            for n in 0..data.len() {
                assert!(decode(&data[..n]).is_none());
            }
            data.push(0);
            assert!(decode(&data).is_none());
        }
        assert!(decode(b"OU2B\x03\x01").is_none());
        assert!(decode(b"OU2K\x00\x01\x01").is_none());
        let toggle = InputEvent::CapsLock { enabled: true };
        assert_eq!(control(&toggle), toggle.encode());
    }
}
