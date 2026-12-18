//! Authenticated controlled-session input ownership.
mod backend;
// The installed Windows service's input agent, reached over a named pipe.
#[cfg(windows)]
pub(crate) mod broker;
pub(crate) mod config;
#[cfg(windows)]
mod engine;
#[cfg(not(windows))]
#[path = "engine_linux.rs"]
mod engine;
mod geometry;
pub(crate) mod wire;

use super::{Lease, lock};
use anyhow::{Context, Result};
use backend::Backend;
use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};
use tokio_util::sync::CancellationToken;

pub(crate) use geometry::{Geometry, Rect, Screen};

// Drain only already queued movement. No batching timer, no summed relative
// deltas, and no reordering across a key/button/contact boundary.
const MAX_BATCH: usize = 16;

/// Follow recent heartbeat jitter, but never stretch the recovery timeout
/// indefinitely after a pause or an idle keyboard.
struct Heartbeats {
    last: std::time::Instant,
    base: Duration,
    grace: Duration,
}
impl Heartbeats {
    fn new(policy: wire::Policy, now: std::time::Instant) -> Self {
        Self {
            last: now,
            base: Duration::from_millis(if matches!(policy, wire::Policy::Windows) {
                150
            } else {
                300
            }),
            grace: Duration::ZERO,
        }
    }
    fn record(&mut self, now: std::time::Instant) {
        let interval = now.saturating_duration_since(self.last);
        self.last = now;
        self.grace = if interval > Duration::from_millis(450) {
            Duration::ZERO
        } else {
            self.grace
                .mul_f32(0.90)
                .max(interval.saturating_sub(Duration::from_millis(25)))
                .min(Duration::from_millis(150))
        };
    }
    fn timed_out(&self, last_input: std::time::Instant, now: std::time::Instant) -> bool {
        // A final input event after the last heartbeat buys another interval.
        // It must not disable the timeout if the link then goes silent.
        now.saturating_duration_since(self.last.max(last_input)) > self.base + self.grace
    }
}

#[test]
fn heartbeat_jitter_tolerance_is_bounded_and_decays() {
    use std::time::Instant;
    let start = Instant::now();
    let mut beats = Heartbeats::new(wire::Policy::Windows, start);
    let delayed = start + Duration::from_millis(120);
    beats.record(delayed);
    assert!(!beats.timed_out(start, delayed + Duration::from_millis(180)));
    assert!(beats.timed_out(start, delayed + Duration::from_millis(301)));
    for i in 1..=30 {
        beats.record(delayed + Duration::from_millis(i * 15));
    }
    assert!(beats.timed_out(start, beats.last + Duration::from_millis(160)));
    let moved = beats.last + Duration::from_millis(40);
    assert!(!beats.timed_out(moved, moved + Duration::from_millis(140)));
    assert!(beats.timed_out(moved, moved + Duration::from_millis(180)));
    beats.record(start + Duration::from_secs(10));
    assert_eq!(beats.grace, Duration::ZERO);
}

fn motion(event: &wire::Event) -> bool {
    matches!(
        event,
        wire::Event::Absolute { .. }
            | wire::Event::Relative { .. }
            | wire::Event::RelativeScaled { .. }
    )
}

/// 输入事件里点名的屏幕；触摸帧不带，也就没有换屏的意思。
fn named_screen(event: &wire::Event) -> Option<i32> {
    match event {
        wire::Event::Absolute { screen, .. } | wire::Event::RelativeScaled { screen, .. } => {
            *screen
        }
        _ => None,
    }
}

struct Envelope {
    generation: u64,
    // A positioned press is one queue item. Never coalesce away its point
    // or execute the button alone if the layout changes.
    press: Option<u8>,
    event: wire::Event,
    geometry: Geometry,
    queued_at: std::time::Instant,
}
impl Envelope {
    fn coalesce(&mut self, next: &Self) -> bool {
        if self.press.is_some()
            || next.press.is_some()
            || self.generation != next.generation
            || self.geometry != next.geometry
        {
            return false;
        }
        match (&mut self.event, &next.event) {
            (
                wire::Event::Absolute { screen, x, y },
                wire::Event::Absolute {
                    screen: target,
                    x: nx,
                    y: ny,
                },
            ) if screen == target => {
                *x = *nx;
                *y = *ny;
                true
            }
            (wire::Event::Heartbeat, wire::Event::Heartbeat) => true,
            // Preserve relative acceleration, drawing/contact paths and every
            // button/key boundary. Never merge across another event.
            _ => false,
        }
    }
}
#[derive(Default)]
struct Gate {
    stream: Option<u16>,
    binding: u64,
    generation: u64,
    faulted: bool,
    /// Why the last input was dropped, logged when it changes.
    refused: Option<&'static str>,
    pending: VecDeque<Envelope>,
    executing: Option<(std::time::Instant, usize)>,
    last_execution: Duration,
    drag_pointer: bool,
    position: Option<(wire::Position, Geometry, u64)>,
    last_snapshot: u64,
}
impl Gate {
    fn position_current(&mut self, position: Option<wire::Position>, geometry: &Geometry) -> bool {
        let Some(p) = position else {
            self.position = None;
            return true;
        };
        if p.revision == 0 {
            self.position = Some((p, geometry.clone(), self.generation));
            return true;
        }
        let Some((last, layout, generation)) = &mut self.position else {
            return false;
        };
        if self.generation != *generation
            || layout != geometry
            || last.anchor != p.anchor
            || last.screen != p.screen
            || p.revision <= last.revision
        {
            return false;
        }
        *last = p;
        true
    }
    // 切屏时先丢掉旧坐标，避免积压的移动事件占满队列。按键和触摸仍由
    // 执行线程核对布局并释放，不能在这里吞掉抬起事件。
    fn discard_old_motion(&mut self, geometry: &Geometry) {
        if self
            .pending
            .back()
            .is_some_and(|last| last.geometry != *geometry)
        {
            self.pending
                .retain(|item| item.geometry == *geometry || !motion(&item.event));
        }
    }
    fn batch(&mut self, first: Envelope) -> (u64, Geometry, Vec<wire::Event>) {
        let mut events = Vec::with_capacity(MAX_BATCH);
        let moving = first.press.is_none() && motion(&first.event);
        events.push(first.event);
        if let Some(button) = first.press {
            events.push(wire::Event::Button { button, down: true });
        }
        while moving
            && events.len() < MAX_BATCH
            && self.pending.front().is_some_and(|next| {
                next.generation == first.generation
                    && next.geometry == first.geometry
                    && next.press.is_none()
                    && motion(&next.event)
            })
        {
            events.push(self.pending.pop_front().unwrap().event);
        }
        (first.generation, first.geometry, events)
    }
    // Called only after the previous generation's holds have been released.
    fn resume(&mut self, generation: u64) {
        if self.generation == generation && self.stream.is_some() {
            self.faulted = false;
        }
    }
}
struct Shared {
    gate: Mutex<Gate>,
    motion: std::sync::OnceLock<wire::Motion>,
    lease: Lease,
    cancel: CancellationToken,
    connected: Arc<AtomicBool>,
    geometry: Box<dyn Fn() -> Geometry + Send + Sync>,

    policy: wire::Policy,
    configuration: tokio::sync::watch::Sender<Arc<config::Configuration>>,
    mouse_policy: tokio::sync::watch::Sender<config::MousePolicy>,
    /// 主控最近一次把指针指向哪块屏。单流会话的唯一换屏信号：Apple 端切屏
    /// 只改输入里的屏幕标识，不再发任何显示请求。
    observed_screen: tokio::sync::watch::Sender<Option<i32>>,
}
#[derive(Clone)]
pub(crate) struct Receiver {
    shared: Arc<Shared>,
    tx: mpsc::SyncSender<()>,
}
pub(crate) struct Session {
    receiver: Receiver,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Session {
    pub fn new(
        lease: Lease,
        cancel: CancellationToken,
        connected: Arc<AtomicBool>,
        policy: wire::Policy,
        geometry: impl Fn() -> Geometry + Send + Sync + 'static,
    ) -> Result<Self> {
        let (tx, rx) = mpsc::sync_channel(1);
        let shared = Arc::new(Shared {
            gate: Default::default(),
            motion: Default::default(),
            lease,
            cancel,
            connected,
            geometry: Box::new(geometry),

            policy,
            configuration: tokio::sync::watch::channel(Arc::new(Default::default())).0,
            mouse_policy: tokio::sync::watch::channel(Default::default()).0,
            observed_screen: tokio::sync::watch::channel(None).0,
        });
        let state = shared.clone();
        let thread = std::thread::Builder::new()
            .name("host-input".into())
            .spawn(move || run(state, rx))
            .context("無法啟動被控輸入執行緒")?;
        Ok(Self {
            receiver: Receiver { shared, tx },
            thread: Some(thread),
        })
    }
    pub fn receiver(&self) -> Receiver {
        self.receiver.clone()
    }
    pub fn close(&mut self) {
        self.receiver.shared.cancel.cancel();
        if let Some(thread) = self.thread.take() {
            if thread.join().is_err() {
                tracing::error!("host input thread panicked");
            }
        }
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        self.close();
    }
}
impl Receiver {
    pub fn drag_pointer(&self, owned: bool) {
        let mut gate = lock(&self.shared.gate);
        gate.drag_pointer = owned;
        if owned {
            gate.position = None;
            gate.pending.retain(|p| !motion(&p.event));
        }
    }
    pub fn configure(&self, configuration: config::Configuration) {
        if self.shared.lease.requested() {
            self.shared
                .configuration
                .send_replace(Arc::new(configuration));
        }
    }
    pub fn mouse_policy(&self) -> tokio::sync::watch::Receiver<config::MousePolicy> {
        self.shared.mouse_policy.subscribe()
    }
    /// 主控在输入里点名的屏幕，变化时才通知。
    pub(crate) fn observed_screen(&self) -> tokio::sync::watch::Receiver<Option<i32>> {
        self.shared.observed_screen.subscribe()
    }
    pub fn bind(&self, stream: u16) -> u64 {
        let mut gate = lock(&self.shared.gate);
        gate.binding = gate.binding.wrapping_add(1);
        gate.last_snapshot = 0;
        gate.generation = gate.generation.wrapping_add(1);
        gate.stream = Some(stream);
        gate.faulted = false;
        gate.binding
    }
    pub fn generation(&self, stream: u16) -> Option<u64> {
        let gate = lock(&self.shared.gate);
        (gate.stream == Some(stream)).then_some(gate.binding)
    }
    pub fn close(&self, stream: u16, generation: u64) -> bool {
        let mut gate = lock(&self.shared.gate);
        if gate.stream == Some(stream) && gate.binding == generation {
            gate.stream = None;
            gate.generation = gate.generation.wrapping_add(1);
            true
        } else {
            false
        }
    }
    pub fn transport_lost(&self) {
        let mut gate = lock(&self.shared.gate);
        gate.generation = gate.generation.wrapping_add(1);
    }
    pub(crate) fn enable_input_sync(&self, motion: wire::Motion) {
        let _ = self.shared.motion.set(motion);
    }
    pub(crate) fn preview(&self, bytes: &[u8]) {
        let Some(version) = self.shared.motion.get() else {
            return;
        };
        let position = match version {
            wire::Motion::Original => wire::Position::decode(bytes).filter(|p| p.revision != 0),
            wire::Motion::Compact | wire::Motion::PositionedPress => {
                wire::compact::read_preview(bytes)
            }
        };
        if let Some(p) = position {
            self.enqueue(None, p.event(), Some(p), None);
        }
    }
    /// Consume malformed input here instead of passing it to a business handler.
    pub fn receive(&self, stream: u16, bytes: &[u8]) -> Result<bool> {
        let mut position = None;
        let mut press = None;
        let parsed = if bytes.starts_with(wire::compact::PREFIX) {
            let version = self.shared.motion.get();
            if version == Some(&wire::Motion::PositionedPress)
                && let Some((point, button)) = wire::compact::read_press(bytes)
            {
                press = Some(button);
                Ok(Some(point))
            } else if matches!(
                version,
                Some(wire::Motion::Compact | wire::Motion::PositionedPress)
            ) && let Some((event, anchor)) = wire::compact::decode(bytes)
            {
                position = anchor;
                Ok(Some(event))
            } else {
                return Ok(true);
            }
        } else if bytes.starts_with(wire::Position::PREFIX) {
            let Some(p) = wire::Position::decode(bytes).filter(|p| p.revision == 0) else {
                return Ok(true);
            };
            position = Some(p);
            Ok(Some(p.event()))
        } else if bytes.iter().find(|b| !b.is_ascii_whitespace()) == Some(&b'{') {
            wire::json(
                bytes,
                crate::protocol::peer_platform::LOCAL_ACCOUNT_PLATFORM,
            )
        } else {
            if bytes.len() > wire::MAX_MESSAGE {
                return Ok(false);
            }
            match crate::features::stream_control::publisher::input_event(bytes)? {
                Some(bytes) => wire::touch(&bytes),
                None => return Ok(false),
            }
        };
        let event = match parsed {
            Ok(Some(e)) => e,
            Ok(None) => return Ok(true),
            Err(error) => {
                self.shared
                    .lease
                    .input_status(None, Some(error.to_string()));
                return Ok(true);
            }
        };
        if let Some(screen) = named_screen(&event) {
            self.shared.observed_screen.send_if_modified(|current| {
                if *current == Some(screen) {
                    false
                } else {
                    *current = Some(screen);
                    true
                }
            });
        }
        self.enqueue(Some(stream), event, position, press);
        Ok(true)
    }
    pub fn receive_action(&self, bytes: &[u8]) -> Result<bool> {
        if bytes.len() > wire::MAX_MESSAGE || bytes.first() == Some(&b'{') {
            return Ok(false);
        }
        let Some(event) = crate::features::stream_control::publisher::input_action(bytes)? else {
            return Ok(false);
        };
        self.enqueue(None, event, None, None);
        Ok(true)
    }
    fn enqueue(
        &self,
        stream: Option<u16>,
        event: wire::Event,
        position: Option<wire::Position>,
        press: Option<u8>,
    ) {
        let mut gate = lock(&self.shared.gate);
        if gate.drag_pointer && motion(&event) {
            return;
        }
        let refused = if gate.stream.is_none() {
            Some("no input channel bound")
        } else if stream.is_some_and(|id| gate.stream != Some(id)) {
            Some("input on an unbound channel")
        } else if gate.faulted {
            Some("input generation faulted")
        } else if !self.shared.permitted() {
            Some("input not permitted")
        } else {
            None
        };
        if gate.refused != refused {
            gate.refused = refused;
            match refused {
                Some(reason) => {
                    tracing::warn!(reason, ?stream, bound = ?gate.stream, "host input dropped")
                }
                None => tracing::debug!(?stream, "host input accepted"),
            }
        }
        if refused.is_some() {
            return;
        }
        if position.is_some() && self.shared.motion.get().is_none() {
            return;
        }
        if let wire::Event::Sync(state) = &event {
            if self.shared.motion.get().is_none() || state.serial <= gate.last_snapshot {
                return;
            }
            gate.last_snapshot = state.serial;
        }
        let item = Envelope {
            generation: gate.generation,
            press,
            event,
            geometry: (self.shared.geometry)(),
            queued_at: std::time::Instant::now(),
        };
        #[cfg(target_os = "macos")]
        if !item
            .geometry
            .console
            .can_view(self.shared.lease.mac_lock_screen_allowed())
        {
            return;
        }
        if !gate.position_current(position, &item.geometry) {
            return;
        }
        gate.discard_old_motion(&item.geometry);
        if gate
            .pending
            .back_mut()
            .is_some_and(|last| last.coalesce(&item))
        {
            return;
        }
        if gate.pending.len() >= 64 {
            // A lost up cannot be repaired by dropping one event. Invalidate this
            // generation, release all owned holds, then accept only fresh input.
            gate.faulted = true;
            gate.generation = gate.generation.wrapping_add(1);
            tracing::warn!(
                oldest_ms = gate
                    .pending
                    .front()
                    .map(|item| item.queued_at.elapsed().as_millis() as u64),
                executing_ms = gate
                    .executing
                    .map(|(when, _)| when.elapsed().as_millis() as u64),
                executing_events = gate.executing.map(|(_, count)| count),
                last_execution_us = gate.last_execution.as_micros() as u64,
                "host input queue saturated; discarding generation and releasing holds"
            );
            gate.pending.clear();
            self.shared
                .lease
                .input_status(None, Some("輸入暫時阻塞，正在釋放並恢復".into()));
        } else {
            gate.pending.push_back(item);
        }
        let _ = self.tx.try_send(());
    }
}
impl Shared {
    fn permitted(&self) -> bool {
        !self.cancel.is_cancelled()
            && self.lease.requested()
            && self.connected.load(Ordering::Acquire)
    }
}
fn run(shared: Arc<Shared>, rx: mpsc::Receiver<()>) {
    let mut engine: Option<Backend> = None;
    let mut generation = None;
    let mut require_service = false;
    let mut binding = None;
    let mut attempts = 0u8;
    let mut prepare_at = std::time::Instant::now();
    let mut configuration = shared.configuration.subscribe();
    let mut skipped = None;
    while !shared.cancel.is_cancelled() && shared.lease.requested() {
        let (current, current_binding) = {
            let gate = lock(&shared.gate);
            (
                (gate.stream.is_some() && shared.permitted()).then_some(gate.generation),
                gate.stream.map(|_| gate.binding),
            )
        };
        // Retry delay is bounded, not the number of recoveries during a viewing
        // session. The lease/channel still owns and cancels all recovery work.
        if binding != current_binding {
            binding = current_binding;
            attempts = 0;
            prepare_at = std::time::Instant::now();
        }
        if current != generation {
            shared.mouse_policy.send_replace(Default::default());
            let mut released = true;
            if let Some(engine) = &mut engine {
                if let Err(error) = engine.release() {
                    released = false;
                    shared
                        .lease
                        .input_status(Some(engine.backend()), Some(error.to_string()));
                }
            }
            if !released {
                // Do not reopen the gate until outstanding holds were discharged.
                if engine.as_ref().is_some_and(|engine| !engine.healthy()) {
                    engine.take();
                    prepare_at = std::time::Instant::now() + recovery_delay(attempts);
                }
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
            generation = current;
            let mut gate = lock(&shared.gate);
            gate.pending.retain(|item| Some(item.generation) == current);
            if let Some(current) = current.filter(|_| engine.as_ref().is_some_and(Backend::healthy))
            {
                gate.resume(current);
            }
        }
        if let Some(current) = current {
            if engine.is_none() && std::time::Instant::now() >= prepare_at {
                attempts = attempts.saturating_add(1).min(5);
                match Backend::new(shared.policy, require_service, || shared.permitted()) {
                    Ok(mut value) => {
                        require_service |= value.service();
                        let settings = (**configuration.borrow_and_update()).clone();
                        let configured = value.configure(settings);
                        if let Err(error) = configured {
                            shared
                                .lease
                                .input_status(Some(value.backend()), Some(error.to_string()));
                        }
                        engine = Some(value);
                        let mut gate = lock(&shared.gate);
                        if gate.generation == current {
                            gate.faulted = false;
                        }
                    }
                    Err(error) => {
                        prepare_at = std::time::Instant::now() + recovery_delay(attempts);
                        tracing::warn!(attempts, %error, "host input backend preparation failed");
                        shared.lease.input_status(None, Some(error.to_string()));
                        let mut gate = lock(&shared.gate);
                        if shared.permitted() {
                            gate.faulted = true;
                        }
                    }
                }
            }
        }
        let mut item = lock(&shared.gate).pending.pop_front();
        if item.is_none() {
            if matches!(
                rx.recv_timeout(Duration::from_millis(5)),
                Err(mpsc::RecvTimeoutError::Disconnected)
            ) {
                break;
            }
            item = lock(&shared.gate).pending.pop_front();
        }
        if configuration.has_changed().unwrap_or(false)
            && let Some(engine) = &mut engine
        {
            let settings = (**configuration.borrow_and_update()).clone();
            if let Err(error) = engine.configure(settings) {
                shared
                    .lease
                    .input_status(Some(engine.backend()), Some(error.to_string()));
            }
        }
        // apply 会先同步布局并释放旧按键。有有效输入时无需额外往返一次服务。
        let layout = (shared.geometry)();
        if let Some(engine) = &mut engine
            && generation.is_some()
            && item.as_ref().is_none_or(|event| event.geometry != layout)
        {
            if let Err(error) = engine.synchronize(layout.clone()) {
                let _ = engine.release();
                shared
                    .lease
                    .input_status(Some(engine.backend()), Some(error.to_string()));
            }
        }
        if let Some(item) = item {
            let (item_generation, geometry, events) = lock(&shared.gate).batch(item);
            let stale = if generation != Some(item_generation) {
                Some("stale input generation")
            } else if !shared.permitted() {
                Some("input not permitted")
            } else if geometry != layout {
                Some("screen layout changed")
            } else if engine.is_none() {
                Some("no input backend")
            } else {
                None
            };
            if stale != skipped {
                skipped = stale;
                if let Some(reason) = stale {
                    tracing::warn!(reason, "host input skipped");
                }
            }
            if stale.is_some() {
                continue;
            }
            let Some(engine) = engine.as_mut() else {
                continue;
            };
            // The gate is checked on every physical transition, including Unicode
            // batches; closing a channel must not finish an old queued sequence.
            let expected_geometry = geometry.clone();
            let permitted = || {
                let gate = lock(&shared.gate);
                shared.permitted()
                    && !gate.faulted
                    && Some(gate.generation) == generation
                    && gate.stream.is_some()
                    && expected_geometry == (shared.geometry)()
            };
            let started = std::time::Instant::now();
            lock(&shared.gate).executing = Some((started, events.len()));
            let result = engine.apply(events, geometry, permitted);
            {
                let mut gate = lock(&shared.gate);
                gate.executing = None;
                gate.last_execution = started.elapsed();
            }
            if let Err(error) = result {
                let release = engine.release();
                shared.lease.input_status(
                    Some(engine.backend()),
                    Some(match release {
                        Ok(()) => error.to_string(),
                        Err(release) => format!("{error}。釋放輸入失敗：{release}"),
                    }),
                );
            } else {
                attempts = 0;
                shared.lease.input_status(Some(engine.backend()), None);
            }
        }
        if let Some(engine) = &mut engine {
            if let Err(error) = engine.tick() {
                shared
                    .lease
                    .input_status(Some(engine.backend()), Some(error.to_string()));
                let _ = engine.release();
            }
            if generation.is_some() {
                let policy = engine.mouse_policy();
                shared.mouse_policy.send_if_modified(|current| {
                    if *current == policy {
                        false
                    } else {
                        *current = policy;
                        true
                    }
                });
            }
        }
        if engine.as_ref().is_some_and(|engine| !engine.healthy()) {
            tracing::warn!(
                attempts,
                "host input service transport failed; releasing and rebuilding backend"
            );
            engine.take();
            prepare_at = std::time::Instant::now() + recovery_delay(attempts);
            let mut gate = lock(&shared.gate);
            gate.generation = gate.generation.wrapping_add(1);
            gate.faulted = true;
            generation = None;
        }
    }
    if let Some(mut engine) = engine {
        if let Err(error) = engine.release() {
            tracing::warn!(%error,"host input final release failed");
        }
    }
}

fn recovery_delay(attempts: u8) -> Duration {
    Duration::from_secs(1u64 << attempts.saturating_sub(1).min(4))
}

#[test]
fn previews_cannot_cross_a_click_screen_change_or_disconnect() {
    let mut gate = Gate::default();
    let layout = Geometry::default();
    let mut p = wire::Position {
        anchor: 2,
        revision: 0,
        screen: 0,
        x: 0.5,
        y: 0.5,
    };
    assert!(gate.position_current(Some(p), &layout));
    p.revision = 2;
    assert!(gate.position_current(wire::Position::decode(&p.encode()), &layout));
    p.revision = 1;
    assert!(!gate.position_current(Some(p), &layout));
    p.revision = 3;
    assert!(!gate.position_current(
        Some(p),
        &Geometry {
            current: 1,
            ..layout.clone()
        }
    ));
    gate.generation += 1;
    assert!(!gate.position_current(Some(p), &layout));
    gate.position_current(Some(wire::Position { revision: 0, ..p }), &layout);
    gate.position_current(None, &layout);
    assert!(!gate.position_current(Some(p), &layout));
    assert!(wire::Position::decode(&wire::Position { x: 2.0, ..p }.encode()).is_none());
}
#[test]
fn layout_change_discards_old_backlog_without_merging_key_boundaries() {
    let mut gate = Gate::default();
    let old = Geometry::default();
    let next = Geometry {
        current: 1,
        ..Default::default()
    };
    for i in 0..64 {
        gate.pending.push_back(Envelope {
            generation: 1,
            press: None,
            event: if i == 32 {
                wire::Event::Button {
                    button: 1,
                    down: false,
                }
            } else {
                wire::Event::Relative { x: 2, y: 3 }
            },
            geometry: old.clone(),
            queued_at: std::time::Instant::now(),
        });
    }
    gate.discard_old_motion(&old);
    assert_eq!(gate.pending.len(), 64);
    gate.discard_old_motion(&next);
    assert_eq!(gate.pending.len(), 1);
    assert!(matches!(
        gate.pending[0].event,
        wire::Event::Button { down: false, .. }
    ));
    assert!(!gate.faulted);
}

#[test]
fn positioned_press_is_one_layout_checked_item_between_motion_and_drag() {
    let item = |x, press| Envelope {
        generation: 1,
        event: wire::Event::Absolute {
            screen: Some(0),
            x,
            y: 0.5,
        },
        press,
        geometry: Geometry::default(),
        queued_at: std::time::Instant::now(),
    };
    let mut gate = Gate::default();
    let mut prior = item(0.1, None);
    let mut hit = item(0.2, Some(1));
    let drag = item(0.3, None);
    assert!(!prior.coalesce(&hit));
    assert!(!hit.coalesce(&drag));
    gate.pending.extend([hit, drag]);
    assert_eq!(gate.batch(prior).2.len(), 1);
    let hit = gate.pending.pop_front().unwrap();
    assert!(matches!(
        gate.batch(hit).2.as_slice(),
        [
            wire::Event::Absolute { x: 0.2, .. },
            wire::Event::Button {
                button: 1,
                down: true
            }
        ]
    ));
    assert_eq!(gate.pending.len(), 1);
    gate.pending.push_back(item(0.4, Some(1)));
    gate.discard_old_motion(&Geometry {
        current: 1,
        ..Default::default()
    });
    assert!(gate.pending.is_empty());
}
