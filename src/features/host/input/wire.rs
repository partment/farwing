//! Validated UU input messages. Never retain or log the original JSON payload.
use anyhow::{Result, bail, ensure};
use prost::Message;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const MAX_MESSAGE: usize = 256 * 1024;

pub(crate) mod compact;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Motion {
    Original,
    Compact,
    PositionedPress,
}
impl Motion {
    pub fn label(self) -> &'static str {
        match self {
            Self::Original => "OPENUUYC_MOTION_V1",
            Self::Compact => "OPENUUYC_MOTION_V2",
            Self::PositionedPress => "OPENUUYC_MOTION_V3",
        }
    }

    pub fn from_label(label: &str) -> Option<Self> {
        [Self::Original, Self::Compact, Self::PositionedPress]
            .into_iter()
            .find(|v| v.label() == label)
    }
}

/// The ordered channel establishes an anchor. Only position previews may
/// arrive unordered, and only while that same anchor is still current.
#[derive(Clone, Copy, Serialize, Deserialize)]
pub(crate) struct Position {
    pub anchor: u64,
    pub revision: u32,
    pub screen: i32,
    pub x: f64,
    pub y: f64,
}
impl Position {
    pub const PREFIX: &'static [u8] = b"OU-M1 ";
    pub fn encode(self) -> Vec<u8> {
        let mut out = Self::PREFIX.to_vec();
        serde_json::to_writer(&mut out, &self).expect("finite absolute position");
        out
    }
    pub fn decode(data: &[u8]) -> Option<Self> {
        if data.len() > 256 {
            return None;
        }
        let p: Self = serde_json::from_slice(data.strip_prefix(Self::PREFIX)?).ok()?;
        (p.screen >= 0 && (0.0..=1.0).contains(&p.x) && (0.0..=1.0).contains(&p.y)).then_some(p)
    }
    pub fn event(&self) -> Event {
        Event::Absolute {
            screen: Some(self.screen),
            x: self.x,
            y: self.y,
        }
    }
}
/// 一帧触摸消息最多带几个触点，与官方移动端发的一致。
pub(crate) const MAX_TOUCH_POINTS: usize = 10;
pub const MAX_TEXT: usize = 64 * 1024;
#[derive(Clone, Copy, Serialize, Deserialize)]
pub(crate) enum Policy {
    Windows,
    Mobile,
    Other,
}
impl Policy {
    pub fn from_client_type(value: i32) -> Self {
        match value {
            3 => Self::Windows,
            1 | 2 => Self::Mobile,
            _ => Self::Other,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) enum Event {
    Command(Command),
    Heartbeat,
    Key {
        key: u16,
        down: bool,
        interruptible: bool,
        toggle: Option<bool>,
    },
    Button {
        button: u8,
        down: bool,
    },
    Click {
        button: u8,
    },
    Absolute {
        screen: Option<i32>,
        x: f64,
        y: f64,
    },
    Relative {
        x: i32,
        y: i32,
    },
    RelativeScaled {
        screen: Option<i32>,
        x: f64,
        y: f64,
    },
    Wheel {
        x: i32,
        y: i32,
    },
    Text(String),
    Combination {
        down: bool,
        keys: Vec<KeyOrButton>,
    },
    Touch {
        kind: u8,
        points: Vec<Point>,
    },
    Sync(HeldInput),
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct HeldInput {
    pub serial: u64,
    pub keys: Vec<u16>,
    pub buttons: u8,
}
impl HeldInput {
    pub fn corrections(&self, held: impl Iterator<Item = (u16, bool)>) -> Vec<(u16, bool)> {
        held.filter_map(|(key, asserted)| {
            let down = self.keys.contains(&key);
            // A snapshot may restore a parked modifier, never synthesize a
            // fresh keystroke, toggle or mouse click after a lost connection.
            (down != asserted
                && (!down || crate::protocol::keyboard::KeyboardKey::Windows(key).is_modifier()))
            .then_some((key, down))
        })
        .collect()
    }
}
#[derive(Clone, Copy, Serialize, Deserialize)]
pub(crate) enum Command {
    Desktop,
    TaskView,
    Lock,
    TaskManager,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) enum KeyOrButton {
    Key(u16),
    Button(u8),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Point {
    pub id: u32,
    pub x: f64,
    pub y: f64,
    pub radius_x: f64,
    pub radius_y: f64,
    pub angle: f64,
    pub pressure: f64,
}

impl Event {
    pub(crate) fn validate(&self) -> Result<()> {
        match self {
            Self::Key { key: k, .. } => {
                key(i32::from(*k))?;
            }
            Self::Button { button: b, .. } | Self::Click { button: b } => {
                button(i32::from(*b))?;
            }
            Self::Relative { x, y } => ensure!(
                x.unsigned_abs() <= 1_000_000 && y.unsigned_abs() <= 1_000_000,
                "相對位移過大"
            ),
            Self::Absolute { x, y, .. } => ensure!(
                x.is_finite()
                    && y.is_finite()
                    && (0.0..=1.0).contains(x)
                    && (0.0..=1.0).contains(y),
                "絕對座標越界"
            ),
            Self::RelativeScaled { x, y, .. } => ensure!(
                x.is_finite() && y.is_finite() && x.abs() <= 1.0 && y.abs() <= 1.0,
                "相對座標越界"
            ),
            Self::Text(text) => ensure!(text.len() <= MAX_TEXT, "輸入文字過長"),
            Self::Combination { keys, .. } => {
                ensure!(keys.len() <= 64, "組合鍵過長");
                for k in keys {
                    match k {
                        KeyOrButton::Key(k) => {
                            key(i32::from(*k))?;
                        }
                        KeyOrButton::Button(b) => {
                            button(i32::from(*b))?;
                        }
                    }
                }
            }
            Self::Touch { kind, points } => {
                ensure!(
                    (1..=4).contains(kind) && points.len() <= MAX_TOUCH_POINTS,
                    "觸控類型或觸點數量無效"
                );
                let mut ids = std::collections::BTreeSet::new();
                for p in points {
                    ensure!(
                        ids.insert(p.id)
                            && [p.x, p.y, p.radius_x, p.radius_y, p.angle, p.pressure]
                                .iter()
                                .all(|n| n.is_finite()),
                        "觸控屬性無效"
                    );
                    ensure!(
                        (0.0..=1.0).contains(&p.x)
                            && (0.0..=1.0).contains(&p.y)
                            && (0.0..=65536.0).contains(&p.radius_x)
                            && (0.0..=65536.0).contains(&p.radius_y)
                            && (0.0..=360.0).contains(&p.angle)
                            && (0.0..=1.0).contains(&p.pressure),
                        "觸控屬性越界"
                    );
                }
            }
            Self::Sync(state) => {
                ensure!(
                    state.keys.len() <= 254 && state.buttons < 32 && state.serial > 0,
                    "輸入狀態無效"
                );
                for k in &state.keys {
                    key(i32::from(*k))?;
                }
            }
            Self::Heartbeat | Self::Wheel { .. } | Self::Command(_) => {}
        }
        Ok(())
    }
}

fn integer(v: &Value, name: &str) -> Result<i32> {
    v.get(name)
        .and_then(Value::as_i64)
        .and_then(|n| n.try_into().ok())
        .ok_or_else(|| anyhow::anyhow!("輸入整數字段無效"))
}
fn number(v: &Value, name: &str) -> Result<f64> {
    v.get(name)
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite())
        .ok_or_else(|| anyhow::anyhow!("輸入座標字段無效"))
}
fn screen(v: &Value) -> Result<Option<i32>> {
    v.get("screen_id")
        .map(|_| integer(v, "screen_id"))
        .transpose()
}
fn key(v: i32) -> Result<u16> {
    ensure!((1..=254).contains(&v), "無效鍵碼");
    Ok(v as u16)
}
fn button(v: i32) -> Result<u8> {
    ensure!(matches!(v, 1 | 2 | 16 | 32 | 64), "無效滑鼠按鍵");
    Ok(v as u8)
}

/// None means an unknown JSON action; callers still consume the JSON envelope.
pub(crate) fn json(bytes: &[u8], target_platform: i32) -> Result<Option<Event>> {
    ensure!(bytes.len() <= MAX_MESSAGE, "輸入訊息過大");
    let v: Value = serde_json::from_slice(bytes).map_err(|_| anyhow::anyhow!("輸入JSON無效"))?;
    ensure!(v.is_object(), "輸入必須為物件");
    if v.get("heartbeat").is_some() {
        if let Some(data) = v.get("openuuyc_held") {
            let event = Event::Sync(serde_json::from_value(data.clone())?);
            event.validate()?;
            return Ok(Some(event));
        }
        return Ok(Some(Event::Heartbeat));
    }
    let Some(action) = v.get("action").and_then(Value::as_str) else {
        return Ok(None);
    };
    // 主控依被控端的平台傳送鍵碼。只在解讀外部鍵盤事件時轉換一次。
    let decode_key = |value: i32| {
        if target_platform == 4 {
            let code = u16::try_from(value)?;
            crate::protocol::keyboard::KeyboardKey::Mac(code)
                .windows_vk()
                .ok_or_else(|| anyhow::anyhow!("無效的 Mac 鍵碼"))
        } else {
            key(value)
        }
    };
    Ok(Some(match action {
        "kbd_press" | "kbd_release" => {
            let k = decode_key(integer(&v, "key")?)?;
            let toggle_key = match k {
                144 => Some("lockkeysstatus"),
                20 | 145 => Some("status_key_value"),
                _ => None,
            };
            let toggle = toggle_key
                .filter(|n| v.get(*n).is_some())
                .map(|n| integer(&v, n))
                .transpose()?
                .map(|n| match n {
                    0 => Ok(false),
                    128 => Ok(true),
                    _ => Err(anyhow::anyhow!("鎖定鍵狀態無效")),
                })
                .transpose()?;
            Event::Key {
                key: k,
                down: action == "kbd_press",
                interruptible: v.get("interrept").is_some(),
                toggle,
            }
        }
        "mouse_press" | "mouse_release" => Event::Button {
            button: button(integer(&v, "button")?)?,
            down: action == "mouse_press",
        },
        "mouse_click" => Event::Click {
            button: button(integer(&v, "button")?)?,
        },
        "mouse_move_absolute" => {
            let (x, y) = (number(&v, "abs_x")?, number(&v, "abs_y")?);
            ensure!(
                (0.0..=1.0).contains(&x) && (0.0..=1.0).contains(&y),
                "絕對座標越界"
            );
            Event::Absolute {
                screen: screen(&v)?,
                x,
                y,
            }
        }
        "mouse_move_relative" => Event::Relative {
            x: integer(&v, "delta_x")?,
            y: integer(&v, "delta_y")?,
        },
        "mouse_move_variety_relative" => {
            let (x, y) = (number(&v, "rel_x")?, number(&v, "rel_y")?);
            ensure!(x.abs() <= 1.0 && y.abs() <= 1.0, "相對座標越界");
            Event::RelativeScaled {
                screen: screen(&v)?,
                x,
                y,
            }
        }
        "mouse_scroll" => Event::Wheel {
            x: if v.get("delta_x").is_some() {
                integer(&v, "delta_x")?
            } else {
                0
            },
            y: if v.get("delta_y").is_some() {
                integer(&v, "delta_y")?
            } else {
                0
            },
        },
        "text_input" => {
            let text = v
                .get("content")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow::anyhow!("缺少輸入文字"))?;
            ensure!(text.len() <= MAX_TEXT, "輸入文字過長");
            Event::Text(text.to_owned())
        }
        "combination_keys_press" | "combination_keys_release" => {
            let encoded = v
                .get("input_keys")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow::anyhow!("組合鍵格式無效"))?;
            let entries: Vec<Value> =
                serde_json::from_str(encoded).map_err(|_| anyhow::anyhow!("組合鍵格式無效"))?;
            ensure!(entries.len() <= 64, "組合鍵過長");
            let mut keys = Vec::with_capacity(entries.len());
            for item in entries {
                let code = integer(&item, "input_code")?;
                keys.push(match item.get("input_device").and_then(Value::as_str) {
                    Some("keyboard") => KeyOrButton::Key(decode_key(code)?),
                    Some("mouse") => KeyOrButton::Button(button(code)?),
                    _ => bail!("組合鍵裝置無效"),
                });
            }
            Event::Combination {
                down: action == "combination_keys_press",
                keys,
            }
        }
        _ => return Ok(None),
    }))
}

#[derive(Clone, PartialEq, Message)]
struct Input {
    #[prost(message, optional, tag = "1")]
    touch: Option<Touch>,
}
#[derive(Clone, PartialEq, Message)]
struct Touch {
    #[prost(int32, tag = "1")]
    kind: i32,
    #[prost(message, repeated, tag = "2")]
    points: Vec<TouchPoint>,
}
#[derive(Clone, PartialEq, Message)]
struct TouchPoint {
    #[prost(uint32, tag = "1")]
    id: u32,
    #[prost(float, tag = "2")]
    x: f32,
    #[prost(float, tag = "3")]
    y: f32,
    #[prost(float, tag = "4")]
    rx: f32,
    #[prost(float, tag = "5")]
    ry: f32,
    #[prost(float, tag = "6")]
    angle: f32,
    #[prost(float, tag = "7")]
    pressure: f32,
}
pub(crate) fn touch(bytes: &[u8]) -> Result<Option<Event>> {
    ensure!(bytes.len() <= MAX_MESSAGE, "觸控訊息過大");
    let input = Input::decode(bytes).map_err(|_| anyhow::anyhow!("觸控訊息無效"))?;
    let Some(touch) = input.touch else {
        return Ok(None);
    };
    ensure!(
        (1..=4).contains(&touch.kind) && touch.points.len() <= MAX_TOUCH_POINTS,
        "觸控類型或觸點數量無效"
    );
    let mut ids = std::collections::BTreeSet::new();
    let mut points = Vec::with_capacity(touch.points.len());
    for p in touch.points {
        ensure!(ids.insert(p.id), "重複觸點ID");
        ensure!(
            [p.x, p.y, p.rx, p.ry, p.angle, p.pressure]
                .iter()
                .all(|n| n.is_finite()),
            "觸控屬性無效"
        );
        ensure!(
            (0.0..=1.0).contains(&p.x)
                && (0.0..=1.0).contains(&p.y)
                && p.rx >= 0.0
                && p.ry >= 0.0
                && p.rx <= 65536.0
                && p.ry <= 65536.0
                && (0.0..=360.0).contains(&p.angle)
                && (0.0..=1.0).contains(&p.pressure),
            "觸控屬性越界"
        );
        points.push(Point {
            id: p.id,
            x: p.x.into(),
            y: p.y.into(),
            radius_x: p.rx.into(),
            radius_y: p.ry.into(),
            angle: p.angle.into(),
            pressure: p.pressure.into(),
        });
    }
    Ok(Some(Event::Touch {
        kind: touch.kind as u8,
        points,
    }))
}

/// [`touch`] 的逆运算：按移动端走的那条二进制输入通道编码。调用方已经用
/// [`Event::validate`] 校验过。
pub(crate) fn encode_touch(kind: u8, points: &[Point]) -> Vec<u8> {
    Input {
        touch: Some(Touch {
            kind: i32::from(kind),
            points: points
                .iter()
                .map(|p| TouchPoint {
                    id: p.id,
                    x: p.x as f32,
                    y: p.y as f32,
                    rx: p.radius_x as f32,
                    ry: p.radius_y as f32,
                    angle: p.angle as f32,
                    pressure: p.pressure as f32,
                })
                .collect(),
        }),
    }
    .encode_to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mac_host_decodes_native_codes_once_including_zero() -> Result<()> {
        use crate::protocol::keyboard::KeyboardKey;
        for vk in 1..=254 {
            let Some(mac) = KeyboardKey::from_windows_vk(4, vk) else {
                continue;
            };
            for down in [true, false] {
                let packet = serde_json::to_vec(&mac.encode(down, None, false))?;
                let Some(Event::Key {
                    key, down: pressed, ..
                }) = json(&packet, 4)?
                else {
                    panic!("缺少按鍵事件");
                };
                assert_eq!(pressed, down);
                assert_eq!(KeyboardKey::from_windows_vk(4, key), Some(mac));
            }
        }
        assert!(json(br#"{"action":"kbd_press","key":0}"#, 1).is_err());
        assert!(json(br#"{"action":"kbd_press","key":65536}"#, 4).is_err());
        Ok(())
    }

    #[test]
    fn held_state_only_restores_parked_modifiers_and_releases_stale_keys() {
        let state = HeldInput {
            serial: 1,
            keys: vec![16, 65, 20, 70],
            buttons: 0,
        };
        assert_eq!(
            state.corrections([(16, false), (65, false), (20, false), (90, true)].into_iter()),
            [(16, true), (90, false)]
        );
        assert!(
            json(
                br#"{"heartbeat":1,"openuuyc_held":{"keys":[255],"buttons":0,"serial":1}}"#,
                1,
            )
            .is_err()
        );
    }
    #[test]
    fn touch_round_trip() {
        let points = vec![
            Point {
                id: 7,
                x: 0.25,
                y: 0.5,
                radius_x: 0.0,
                radius_y: 0.0,
                angle: 0.0,
                pressure: 0.0,
            },
            Point {
                id: 3,
                x: 0.75,
                y: 1.0,
                radius_x: 12.0,
                radius_y: 14.0,
                angle: 90.0,
                pressure: 0.5,
            },
        ];
        for kind in 1..=4 {
            let Event::Touch { kind: k, points: p } = touch(&encode_touch(kind, &points))
                .expect("decodes")
                .expect("is a touch event")
            else {
                panic!("expected a touch event");
            };
            assert_eq!((k, p), (kind, points.clone()));
        }
    }

    #[test]
    fn touch_lift_frame_has_no_points() {
        let Event::Touch { kind, points } = touch(&encode_touch(3, &[]))
            .expect("decodes")
            .expect("is a touch event")
        else {
            panic!("expected a touch event");
        };
        assert_eq!((kind, points), (3, vec![]));
    }
}
