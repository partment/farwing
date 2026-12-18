use super::*;
use serde_json::{Value, json};

const OWNER: u64 = 7;

fn active_input(platform: i32) -> RemoteInput {
    let input = RemoteInput::default();
    input.set_keyboard_platform(platform);
    input.set_ready(true);
    input.enable(MouseMode::Smart, false).unwrap();
    input.confirm_neutral(input.activation_generation());
    input
}

async fn submitted(input: &RemoteInput) -> Value {
    let work = tokio::time::timeout(Duration::from_secs(1), input.next())
        .await
        .expect("accepted input event must reach the transport queue");
    let InputWork::Event(event) = work else {
        panic!("unexpected input recovery");
    };
    let value = serde_json::from_slice(&event.event.encode()).unwrap();
    input.complete(&event, Ok(()));
    value
}

#[tokio::test]
async fn mouse_button_edges_are_sent_once_and_only_by_the_owner() {
    let input = active_input(1);
    input.button(OWNER, 1, true);
    input.button(OWNER, 1, true);
    input.button(OWNER + 1, 1, false);
    assert!(input.owner_holds_buttons(OWNER));
    input.button(OWNER, 1, false);
    input.button(OWNER, 1, false);
    for action in ["mouse_press", "mouse_release"] {
        assert_eq!(
            submitted(&input).await,
            json!({"action": action, "button": 1})
        );
    }
    assert!(input.lock().queue.is_empty());
    assert!(!input.owner_holds_buttons(OWNER));
}

#[tokio::test]
async fn heartbeat_snapshot_does_not_overtake_queued_release() {
    let input = active_input(1);
    assert!(input.key(OWNER, 65, true, None));
    submitted(&input).await;
    assert!(input.key(OWNER, 65, false, None));
    let snapshot = |serial| serde_json::from_slice::<Value>(&input.held_input(serial)).unwrap();
    assert_eq!(snapshot(1)["openuuyc_held"]["keys"], json!([65]));
    submitted(&input).await;
    assert_eq!(snapshot(2)["openuuyc_held"]["keys"], json!([]));
}
#[tokio::test]
async fn mac_a_reaches_transport_as_zero_and_releases() {
    let input = active_input(4);
    assert!(input.keyboard_supported());
    assert!(input.key(OWNER, 0x41, true, None));
    assert!(input.owner_holds_key(OWNER, 0x41));
    assert_eq!(
        submitted(&input).await,
        json!({"action":"kbd_press","key":0})
    );
    let state = serde_json::from_slice::<Value>(&input.held_input(1)).unwrap();
    assert_eq!(state["openuuyc_held"]["keys"], json!([65]));
    assert!(input.key(OWNER, 0x41, false, None));
    assert_eq!(
        submitted(&input).await,
        json!({"action":"kbd_release","key":0})
    );
    assert!(!input.owner_holds_key(OWNER, 0x41));
    assert!(input.lock().remote_keys.is_empty());
}

#[tokio::test]
async fn focus_loss_releases_mac_ordinary_keys_before_modifiers() {
    let input = active_input(4);
    for (vk, code) in [(0x5b, 0x37), (0xa0, 0x38), (0x41, 0x00)] {
        assert!(input.key(OWNER, vk, true, None));
        assert_eq!(
            submitted(&input).await,
            json!({"action":"kbd_press","key":code})
        );
    }
    input.pause_owner(OWNER);
    for code in [0x00, 0x37, 0x38] {
        assert_eq!(
            submitted(&input).await,
            json!({"action":"kbd_release","key":code})
        );
    }
    assert!(input.lock().remote_keys.is_empty());
    input.reconcile_keyboard_releases();
    for code in [0x00, 0x37, 0x38] {
        assert_eq!(
            submitted(&input).await,
            json!({"action":"kbd_release","key":code})
        );
    }
    assert!(input.lock().queue.is_empty());
}

#[tokio::test]
async fn recovery_releases_in_flight_mac_keys_with_native_codes() {
    let input = active_input(4);
    assert!(input.key(OWNER, 0xa2, true, None));
    assert_eq!(
        submitted(&input).await,
        json!({"action":"kbd_press","key":0x3b})
    );
    assert!(input.key(OWNER, 0x41, true, None));
    let InputWork::Event(in_flight) = input.next().await else {
        panic!("expected in-flight A press");
    };
    let recovery = input.pause_transport(&in_flight).unwrap();
    let releases: Vec<Value> = recovery
        .releases
        .iter()
        .map(|event| serde_json::from_slice(&event.encode()).unwrap())
        .collect();
    assert_eq!(
        releases,
        vec![
            json!({"action":"kbd_release","key":0}),
            json!({"action":"kbd_release","key":0x3b})
        ]
    );
    assert!(!input.is_current(&in_flight));
    input.finish_transport_recovery(recovery.epoch, Ok(()));
    assert!(input.lock().remote_keys.is_empty());
}

#[tokio::test]
async fn mac_caps_lock_repeats_do_not_toggle_again_and_up_is_preserved() {
    let input = active_input(4);
    assert!(input.key(OWNER, 0x14, true, Some(128)));
    assert_eq!(
        submitted(&input).await,
        json!({"action":"kbd_press","key":0x39})
    );
    assert!(input.key(OWNER, 0x14, true, Some(128)));
    assert!(input.lock().queue.is_empty());
    assert!(input.key(OWNER, 0x14, false, Some(128)));
    assert_eq!(
        submitted(&input).await,
        json!({"action":"kbd_release","key":0x39})
    );
}

#[tokio::test]
async fn windows_keeps_vk_lock_state_and_secure_attention_sequence() {
    let input = active_input(1);
    assert!(input.key(OWNER, 0x41, true, None));
    assert_eq!(
        submitted(&input).await,
        json!({"action":"kbd_press","key":65,"interrept":"i"})
    );
    assert!(input.key(OWNER, 0x41, false, None));
    assert_eq!(
        submitted(&input).await,
        json!({"action":"kbd_release","key":65,"interrept":"i"})
    );
    assert!(input.key(OWNER, 0x90, true, Some(0)));
    assert_eq!(
        submitted(&input).await,
        json!({"action":"kbd_press","key":144,"interrept":"i","lockkeysstatus":0})
    );
    assert!(input.key(OWNER, 0x90, false, Some(128)));
    assert_eq!(
        submitted(&input).await,
        json!({"action":"kbd_release","key":144,"interrept":"i","lockkeysstatus":128})
    );
    assert!(input.supports_ctrl_alt_del());
    input.send_ctrl_alt_del(OWNER).unwrap();
    for (key, down) in [
        (162, true),
        (164, true),
        (46, true),
        (46, false),
        (164, false),
        (162, false),
    ] {
        assert_eq!(
            submitted(&input).await,
            json!({"action":if down {"kbd_press"} else {"kbd_release"},"key":key})
        );
    }
}

#[tokio::test]
async fn mac_rejects_windows_only_keys_and_command_but_keeps_heartbeat() {
    let input = active_input(4);
    assert!(!input.supports_ctrl_alt_del());
    assert!(input.send_ctrl_alt_del(OWNER).is_err());
    assert!(!input.key(OWNER, 0x90, true, Some(128)));
    assert!(input.lock().queue.is_empty());
    assert!(input.key(OWNER, 0xa0, true, None));
    assert_eq!(
        submitted(&input).await,
        json!({"action":"kbd_press","key":0x38})
    );
    input.heartbeat(false, false);
    assert_eq!(
        submitted(&input).await,
        json!({"heartbeat":"kbd_heartbeat"})
    );
}

#[tokio::test]
async fn hover_checkpoints_never_overtake_an_edge_drag_or_owner_change() {
    let input = active_input(1);
    input.absolute(OWNER, 0, 0.2, 0.3);
    let InputWork::Event(mut event) = input.next().await else {
        panic!()
    };
    let epoch = event.epoch;
    assert!(input.hover_ready(epoch, 0, None).await);
    input.absolute(OWNER, 0, 0.4, 0.5);
    assert!(
        input
            .hover_ready(epoch, 0, Some(tokio::time::Instant::now()))
            .await
    );
    assert!(!input.hover_ready(epoch, 1, None).await);
    input.button(OWNER, 1, true);
    input.absolute(OWNER, 0, 0.6, 0.7);
    assert!(!input.hover_ready(epoch, 0, None).await);
    assert!(input.refresh_pending(&mut event));
    assert!(matches!(
        event.event,
        InputEvent::Absolute { x: 0.4, y: 0.5, .. }
    ));
    input.complete(&event, Ok(()));
    assert_eq!(submitted(&input).await["action"], "mouse_press");
    assert!(!input.hover_ready(epoch, 0, None).await);
    input.pause_owner(OWNER);
    assert!(!input.hover_ready(epoch, 0, None).await);
}

#[tokio::test]
async fn wheel_coalescing_preserves_direction_axis_position_and_key_boundaries() {
    let input = active_input(1);
    for d in [15, 25, -10] {
        input.absolute(OWNER, 0, 0.2, 0.3);
        input.wheel(OWNER, d, false);
    }
    input.wheel(OWNER, 30, true);
    input.key(OWNER, 17, true, None);
    input.wheel(OWNER, 10, true);
    input.absolute(OWNER, 0, 0.4, 0.3);
    input.wheel(OWNER, 2, true);
    assert_eq!(submitted(&input).await["abs_x"], 0.2);
    assert_eq!(submitted(&input).await["delta_y"], 40);
    assert_eq!(submitted(&input).await["abs_x"], 0.2);
    assert_eq!(submitted(&input).await["delta_y"], -10);
    assert_eq!(submitted(&input).await["delta_x"], 30);
    assert_eq!(submitted(&input).await["action"], "kbd_press");
    assert_eq!(submitted(&input).await["delta_x"], 10);
    assert_eq!(submitted(&input).await["abs_x"], 0.4);
    assert_eq!(submitted(&input).await["delta_x"], 2);
}

#[tokio::test]
async fn positioned_press_preserves_drag_release_and_failure_recovery() {
    let input = active_input(1);
    input.absolute(OWNER, 0, 0.2, 0.3);
    input.button(OWNER, 1, true);
    input.absolute(OWNER, 0, 0.6, 0.7);
    input.button(OWNER, 1, false);
    let InputWork::Event(mut point) = input.next().await else {
        panic!()
    };
    assert_eq!(input.take_positioned_press(&mut point), Some(1));
    assert_eq!(input.take_positioned_press(&mut point), None);
    assert!(input.lock().remote_held[0]);
    input.complete(&point, Ok(()));
    let InputWork::Event(mut drag) = input.next().await else {
        panic!()
    };
    assert_eq!(input.take_positioned_press(&mut drag), None);
    assert!(matches!(
        drag.event,
        InputEvent::Absolute { x: 0.6, y: 0.7, .. }
    ));
    input.complete(&drag, Ok(()));
    assert_eq!(submitted(&input).await["action"], "mouse_release");
    assert!(!input.lock().remote_held[0]);

    input.absolute(OWNER, 0, 0.3, 0.4);
    input.wheel(OWNER, 120, false);
    input.button(OWNER, 2, true);
    let InputWork::Event(mut point) = input.next().await else {
        panic!()
    };
    assert_eq!(input.take_positioned_press(&mut point), None);
    input.complete(&point, Ok(()));
    assert_eq!(submitted(&input).await["delta_y"], 120);
    assert_eq!(submitted(&input).await["action"], "mouse_press");
    input.button(OWNER, 2, false);
    submitted(&input).await;

    input.absolute(OWNER, 0, 0.5, 0.2);
    input.button(OWNER, 1, true);
    let InputWork::Event(mut point) = input.next().await else {
        panic!()
    };
    assert_eq!(input.take_positioned_press(&mut point), Some(1));
    let recovery = input.pause_transport(&point).unwrap();
    assert!(recovery.releases.iter().any(|event| matches!(
        event,
        InputEvent::Button {
            button: 1,
            down: false
        }
    )));
    assert_eq!(input.take_positioned_press(&mut point), None);
}
