//! Publisher-side pacing and negotiated RTX. No viewer-side retransmission logic
//! is reused: a repair has its own SSRC, payload type and SRTP sequence number.
use super::protection::{Budget, Kind};
use super::{Lease, lock};
use crate::media::audio::{encoder::Config as AudioConfig, red};
use async_trait::async_trait;
use bytes::Bytes;
use goog_cc::{
    transport::{PacedPacketInfo, ProbeClusterConfig},
    units::DataRate,
};
use std::{
    collections::{BTreeMap, BinaryHeap, HashMap, HashSet, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;
use webrtc::rtcp::transport_feedbacks::transport_layer_cc::TransportLayerCc;
use webrtc::{
    interceptor::{
        Attributes, Error, Interceptor, InterceptorBuilder, RTCPReader, RTCPWriter, RTPReader,
        RTPWriter, stream_info::StreamInfo,
    },
    rtcp::transport_feedbacks::transport_layer_nack::TransportLayerNack,
    rtp::packet::Packet,
    util::marshal::MarshalSize,
};
type Result<T> = std::result::Result<T, Error>;
type Writer = Arc<dyn RTPWriter + Send + Sync>;
const FORMAT_EPOCH_ATTRIBUTE: usize = 0x5555_484f_5354_4550;
// A whole RTP packet, before the SRTP tag and the IP/UDP headers. 1200 is the
// customary WebRTC video size: the datagram stays under 1280 bytes on the wire,
// so it crosses small-MTU links such as WireGuard unfragmented and fits the
// 1460-byte read buffer of receivers built on webrtc-rs.
const PACKET_LIMIT: usize = 1200;

#[cfg(target_os = "windows")]
mod timer {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicU64, Ordering},
        },
        time::Instant,
    };
    use tokio::sync::Notify;
    use windows::Win32::{
        Foundation::{CloseHandle, HANDLE},
        System::Threading::{
            CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CancelWaitableTimer, CloseThreadpoolWait,
            CreateThreadpoolWait, CreateWaitableTimerExW, PTP_CALLBACK_INSTANCE, PTP_WAIT,
            SYNCHRONIZATION_SYNCHRONIZE, SetThreadpoolWait, SetWaitableTimerEx, TIMER_MODIFY_STATE,
            WaitForThreadpoolWaitCallbacks,
        },
    };

    struct Callback {
        wake: Arc<Notify>,
        epoch: AtomicU64,
    }

    struct WindowsTimer {
        timer: HANDLE,
        wait: PTP_WAIT,
        callback: Box<Callback>,
    }

    // Waitable timer handle and threadpool wait are exclusively operated via `&mut self`.
    unsafe impl Send for WindowsTimer {}

    unsafe extern "system" fn notify(
        _: PTP_CALLBACK_INSTANCE,
        context: *mut std::ffi::c_void,
        _: PTP_WAIT,
        _: u32,
    ) {
        // SAFETY: `WindowsTimer` owns `callback` until `WaitForThreadpoolWaitCallbacks` finishes.
        let callback = unsafe { &*context.cast::<Callback>() };
        callback.epoch.fetch_add(1, Ordering::Release);
        callback.wake.notify_one();
    }

    impl WindowsTimer {
        fn new() -> Option<Self> {
            let timer = unsafe {
                CreateWaitableTimerExW(
                    None,
                    None,
                    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                    TIMER_MODIFY_STATE.0 | SYNCHRONIZATION_SYNCHRONIZE.0,
                )
            }
            .ok()?;
            let callback = Box::new(Callback {
                wake: Arc::new(Notify::new()),
                epoch: AtomicU64::new(0),
            });
            let context = (&*callback as *const Callback).cast_mut().cast();
            let wait = match unsafe { CreateThreadpoolWait(Some(notify), Some(context), None) } {
                Ok(wait) => wait,
                Err(_) => {
                    unsafe {
                        let _ = CloseHandle(timer);
                    }
                    return None;
                }
            };
            Some(Self {
                timer,
                wait,
                callback,
            })
        }

        fn disarm(&mut self) {
            unsafe {
                SetThreadpoolWait(self.wait, None, None);
                let _ = CancelWaitableTimer(self.timer);
                WaitForThreadpoolWaitCallbacks(self.wait, true);
            }
        }
    }

    impl Drop for WindowsTimer {
        fn drop(&mut self) {
            self.disarm();
            unsafe {
                CloseThreadpoolWait(self.wait);
                let _ = CloseHandle(self.timer);
            }
        }
    }

    /// Sub-millisecond waitable timer so Windows pacer and probe bursts do not
    /// quantize to the default 15.6ms OS tick.
    pub(super) struct HighResTimer(Option<WindowsTimer>);

    impl Default for HighResTimer {
        fn default() -> Self {
            Self(WindowsTimer::new())
        }
    }

    impl HighResTimer {
        pub(super) async fn sleep_until(&mut self, deadline: Instant) {
            let now = Instant::now();
            if deadline <= now {
                return;
            }
            let Some(inner) = self.0.as_mut() else {
                tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
                return;
            };
            inner.disarm();
            let target = inner.callback.epoch.load(Ordering::Acquire) + 1;
            let ticks = deadline
                .saturating_duration_since(now)
                .as_nanos()
                .div_ceil(100)
                .clamp(1, i64::MAX as u128) as i64;
            let due = -ticks;
            let armed = unsafe {
                SetThreadpoolWait(inner.wait, Some(inner.timer), None);
                SetWaitableTimerEx(inner.timer, &due, 0, None, None, None, 0).is_ok()
            };
            if !armed {
                inner.disarm();
                tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
                return;
            }
            struct Disarm<'a>(&'a mut WindowsTimer);
            impl Drop for Disarm<'_> {
                fn drop(&mut self) {
                    self.0.disarm();
                }
            }
            let guard = Disarm(inner);
            loop {
                let notified = guard.0.callback.wake.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if guard.0.callback.epoch.load(Ordering::Acquire) >= target
                    || Instant::now() >= deadline
                {
                    break;
                }
                notified.await;
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod timer {
    use crate::platform::deadline::Timer;
    use std::{sync::Arc, time::Instant};
    use tokio::sync::Notify;

    // The packet pacer and probe clock need sub-millisecond waits. Reuse
    // the existing condition-variable timer rather than rounding each burst
    // up to a Tokio tick. Cancellation can leave a wake permit behind.
    #[derive(Default)]
    pub(super) struct HighResTimer {
        wake: Arc<Notify>,
        timer: Option<Timer>,
    }

    impl HighResTimer {
        pub(super) async fn sleep_until(&mut self, deadline: Instant) {
            if deadline <= Instant::now() {
                return;
            }
            if self.timer.is_none() {
                self.timer = Timer::new(self.wake.clone()).ok();
            }
            if let Some(timer) = &mut self.timer
                && timer.arm(deadline).is_ok()
            {
                while Instant::now() < deadline {
                    self.wake.notified().await;
                }
            } else {
                tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
            }
        }
    }

    #[test]
    fn cancelled_pacer_wait_cannot_wake_the_next_burst_early() {
        use std::time::Duration;
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        rt.block_on(async {
            let mut timer = HighResTimer::default();
            timer.wake.notify_one();
            let start = Instant::now();
            for _ in 0..100 {
                let deadline = Instant::now() + Duration::from_micros(400);
                tokio::time::timeout(Duration::from_secs(1), timer.sleep_until(deadline))
                    .await
                    .unwrap();
                assert!(Instant::now() >= deadline);
            }
            let precise = start.elapsed();
            let start = Instant::now();
            for _ in 0..100 {
                tokio::time::sleep(Duration::from_micros(400)).await;
            }
            eprintln!(
                "Mac pacing 100 x 400us, deadline {precise:?}, Tokio {:?}",
                start.elapsed()
            );
        });
    }
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
mod timer {
    use std::time::Instant;

    #[derive(Default)]
    pub(super) struct HighResTimer;

    impl HighResTimer {
        pub(super) async fn sleep_until(&mut self, deadline: Instant) {
            if deadline > Instant::now() {
                tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
            }
        }
    }
}
fn format_attributes(epoch: u64) -> Attributes {
    let mut attributes = Attributes::new();
    attributes.insert(FORMAT_EPOCH_ATTRIBUTE, epoch as usize);
    attributes
}

#[derive(Clone)]
struct Bound {
    info: Arc<StreamInfo>,
    writer: Writer,
}
#[derive(Eq, PartialEq, Ord, PartialOrd)]
struct Repair {
    keyframe: bool,
    first: bool,
    marker: bool,
    serial: u64,
    ssrc: u32,
    seq: u16,
}
struct Stored {
    epoch: u64,
    packet: Packet,
    serial: u64,
    repair_at: Option<Instant>,
    keyframe: bool,
    repairs: u32,
    sent_at: Instant,
    captured: Option<Instant>,
}
impl Stored {
    fn repair_deadline(&self, rtt: Duration) -> Instant {
        // Allow for a whole keyframe at a low wire rate. Short-lived deltas
        // should not receive repeated retransmits for the entire history TTL.
        let floor = Duration::from_millis(if self.keyframe { 1500 } else { 350 });
        self.sent_at + floor.max((rtt * 3).min(Duration::from_secs(3)))
    }
}
struct FrameMeta {
    timestamp: u32,
    keyframe: bool,
    captured: Option<Instant>,
    first_delay: Option<u16>,
}
struct History {
    format: Option<super::format::Format>,
    packets: HashMap<u16, Stored>,
    order: VecDeque<(u16, u64)>,
    bytes: usize,
    next_serial: u64,
    primary: Option<u32>,
    rtx: Option<Bound>,
    rtx_sequence: u16,
    frame: Option<FrameMeta>,
    fec: Option<Bound>,
}
struct Pacer {
    at: Instant,
    debt: f64,
    draining: bool,
    group: u64,
    rate: f64,
}
impl Pacer {
    fn probe(&mut self, now: Instant, rate: f64, wire: usize) {
        self.advance(now, rate);
        // Padding competes with media at the bottleneck. Limit its *extra*
        // debt to 4 ms, never forgive debt already owed by a real frame.
        self.debt += (rate * 0.004 - self.debt).clamp(0.0, wire as f64);
        self.draining = true;
    }
    fn advance(&mut self, now: Instant, rate: f64) {
        self.debt = (self.debt - now.duration_since(self.at).as_secs_f64() * self.rate).max(0.0);
        self.at = now;
        if self.debt == 0.0 {
            self.draining = false;
            self.group = self.group.wrapping_add(1);
        }
        self.rate = rate;
    }
}
struct SendRate {
    samples: VecDeque<(Instant, usize)>,
    bytes: usize,
    started: Option<Instant>,
    updated: Instant,
    limit_base: f64,
}
impl SendRate {
    fn expire(&mut self, now: Instant) {
        while self
            .samples
            .front()
            .is_some_and(|(at, _)| now.duration_since(*at) >= Duration::from_secs(1))
        {
            if let Some((_, bytes)) = self.samples.pop_front() {
                self.bytes -= bytes;
            }
        }
    }
    fn record(&mut self, bytes: usize) {
        let now = Instant::now();
        self.expire(now);
        if self.samples.is_empty() {
            self.started = Some(now);
        }
        self.samples.push_back((now, bytes));
        self.bytes += bytes;
    }
    fn limit(&mut self, target: u32) -> u64 {
        let now = Instant::now();
        self.expire(now);
        let span = self.started.map_or(1.0, |at| {
            now.duration_since(at).as_secs_f64().clamp(0.001, 1.0)
        });
        let actual = self.bytes as f64 * 8.0 / span;
        let target = f64::from(target);
        // T189036: converge toward measured pacer output, not the user limit.
        self.limit_base = if actual > target {
            (self.limit_base.max(target)
                + now.duration_since(self.updated).as_secs_f64() * (actual - target))
                .min(actual)
        } else {
            target
        };
        self.updated = now;
        (self.limit_base * 0.7).max(0.0) as u64
    }
}
struct Network {
    extensions: super::peer::MediaExtensions,
    negotiation: AtomicU64,
    bulk: Arc<webrtc::data_channel::BulkWindow>,
    pacer: tokio::sync::Mutex<Pacer>,
    rtt_us: AtomicU64,
    closed: AtomicBool,
    cancel: CancellationToken,
    lease: Lease,
    feedback_wake: tokio::sync::Notify,
    controller: Mutex<super::congestion::Controller>,
    queued: AtomicU64,
    network: AtomicBool,
    egress: tokio::sync::Mutex<()>,
    waiting: Mutex<BTreeMap<(u8, u64), u64>>,
    next_ticket: AtomicU64,
    network_overhead: AtomicU64,
    srtp_overhead: AtomicU64,
    audio_header: AtomicU64,
    audio_red: AtomicBool,
    audio_repair_bps: AtomicU64,
    automatic: Mutex<super::network::AutoSwitch>,
    counts: [AtomicU64; 4],
    streams: Mutex<Vec<std::sync::Weak<Shared>>>,
    bindings: Mutex<HashMap<u32, std::sync::Weak<Shared>>>,
    allocations: Mutex<super::allocation::Streams>,
    pacer_timer: Mutex<Option<timer::HighResTimer>>,
}
struct Shared {
    connection: Arc<Network>,
    index: usize,
    history: Mutex<History>,
    repair_rate: AtomicU64,
    send_rate: Mutex<SendRate>,
    repairs: Mutex<(BinaryHeap<Repair>, HashSet<(u32, u16)>)>,
    wake: tokio::sync::Notify,
    tcc_id: AtomicU64,
    timing_ids: Mutex<[u8; 4]>,
    budget: Mutex<Budget>,
    fec: Mutex<Option<super::fec::Sender>>,
    fec_blocks: Mutex<VecDeque<(Bound, super::fec::Block, Packet, Instant, u64)>>,
    fec_wake: tokio::sync::Notify,
    fec_sequence: AtomicU64,
    fec_origin: u32,
    started: Instant,
    fps: AtomicU64,
    rtx_types: Mutex<HashMap<u8, u8>>,
    format_epoch: AtomicU64,
    repair_header: AtomicU64,
    payload_per_mille: AtomicU64,
}
impl std::ops::Deref for Shared {
    type Target = Network;
    fn deref(&self) -> &Self::Target {
        &self.connection
    }
}

/// Record probe retirement. Accounted bytes include estimated network overhead;
/// they are not a measurement of bytes delivered to the receiver.
fn retire_probe(
    active: Option<(ProbeClusterConfig, Instant, usize, i64)>,
    reason: &'static str,
) -> Option<(ProbeClusterConfig, Instant, usize, i64)> {
    if let Some((cluster, started, sent, bursts)) = &active {
        tracing::debug!(
            cluster = cluster.id,
            target_bps = cluster.target_data_rate.bps_or(0),
            accounted_bytes = sent,
            bursts = bursts,
            elapsed_ms = started.elapsed().as_secs_f64() * 1000.,
            reason,
            "host probe cluster retired"
        );
    }
    None
}

#[derive(Clone)]
pub(crate) struct Transport(Arc<Shared>);
impl Transport {
    pub(crate) fn new(
        lease: Lease,
        cancel: CancellationToken,
        bounds: super::parameters::Bounds,
        policy: super::network::Policy,
        extensions: super::peer::MediaExtensions,
        bulk: Arc<webrtc::data_channel::BulkWindow>,
    ) -> Self {
        let rate = bounds.initial;
        let connection = Arc::new(Network {
            extensions,
            negotiation: AtomicU64::new(0),
            bulk,
            pacer: tokio::sync::Mutex::new(Pacer {
                at: Instant::now(),
                debt: 0.0,
                draining: false,
                group: 1,
                rate: f64::from(rate) * 1.6 / 8.0,
            }),
            rtt_us: AtomicU64::new(0),
            closed: AtomicBool::new(false),
            cancel,
            lease,
            feedback_wake: tokio::sync::Notify::new(),
            controller: Mutex::new(super::congestion::Controller::new(bounds)),
            queued: AtomicU64::new(0),
            network: AtomicBool::new(false),
            egress: tokio::sync::Mutex::new(()),
            waiting: Mutex::new(BTreeMap::new()),
            next_ticket: AtomicU64::new(0),
            network_overhead: AtomicU64::new(28),
            srtp_overhead: AtomicU64::new(16),
            audio_header: AtomicU64::new(28),
            audio_red: AtomicBool::new(false),
            audio_repair_bps: AtomicU64::new(0),
            automatic: Mutex::new(super::network::AutoSwitch::new(policy)),
            counts: std::array::from_fn(|_| AtomicU64::new(0)),
            streams: Mutex::default(),
            bindings: Mutex::default(),
            allocations: Mutex::new(super::allocation::Streams {
                bounds: BTreeMap::from([(0, bounds)]),
                ..Default::default()
            }),
            pacer_timer: Mutex::new(None),
        });
        Self::with_connection(connection, 0)
    }
    fn with_connection(connection: Arc<Network>, index: usize) -> Self {
        let rate = lock(&connection.allocations)
            .bounds
            .get(&index)
            .map_or(0, |b| b.initial);
        let transport = Self(Arc::new(Shared {
            connection: connection.clone(),
            index,
            history: Mutex::new(History {
                format: None,
                packets: HashMap::new(),
                order: VecDeque::new(),
                bytes: 0,
                next_serial: 0,
                primary: None,
                rtx: None,
                rtx_sequence: rand::random(),
                frame: None,
                fec: None,
            }),
            repair_rate: AtomicU64::new(u64::from(rate) * 7 / 10),
            send_rate: Mutex::new(SendRate {
                samples: VecDeque::new(),
                bytes: 0,
                started: None,
                updated: Instant::now(),
                limit_base: 0.0,
            }),
            repairs: Mutex::new((BinaryHeap::new(), HashSet::new())),
            wake: tokio::sync::Notify::new(),
            tcc_id: AtomicU64::new(0),
            timing_ids: Mutex::new([0; 4]),
            budget: Mutex::new(Budget::default()),
            fec: Mutex::new(None),
            fec_blocks: Mutex::new(VecDeque::new()),
            fec_wake: tokio::sync::Notify::new(),
            fec_sequence: AtomicU64::new(rand::random::<u16>().into()),
            fec_origin: rand::random(),
            started: Instant::now(),
            fps: AtomicU64::new(60),
            rtx_types: Mutex::new(HashMap::new()),
            format_epoch: AtomicU64::new(0),
            repair_header: AtomicU64::new(32),
            payload_per_mille: AtomicU64::new(920),
        }));
        lock(&connection.streams).push(Arc::downgrade(&transport.0));
        transport
    }
    pub(crate) fn fork(&self, index: usize) -> Self {
        Self::with_connection(self.0.connection.clone(), index)
    }
    pub(crate) fn register_ssrc(&self, ssrc: u32) {
        lock(&self.0.bindings).insert(ssrc, Arc::downgrade(&self.0));
    }
    fn streams(&self) -> Vec<Self> {
        lock(&self.0.streams)
            .iter()
            .filter_map(std::sync::Weak::upgrade)
            .map(Self)
            .collect()
    }
    fn for_stream(&self, info: &StreamInfo) -> Option<Self> {
        let primary = info
            .associated_stream
            .as_ref()
            .map_or(info.ssrc, |stream| stream.ssrc);
        lock(&self.0.bindings)
            .get(&primary)
            .and_then(std::sync::Weak::upgrade)
            .map(Self)
    }

    fn audio_overhead_bps(&self, config: AudioConfig) -> u32 {
        let header = self.0.audio_header.load(Ordering::Relaxed) as usize;
        (self.wire_size(header) as u32 * 8000).div_ceil(config.packet_ms)
    }
    pub(super) fn negotiate_audio(
        &self,
        codecs: &[webrtc::rtp_transceiver::rtp_codec::RTCRtpCodecParameters],
    ) {
        let enabled = self.0.extensions.audio_red && red::negotiated(codecs);
        self.0.audio_red.store(enabled, Ordering::Release);
        if !enabled {
            self.0.audio_repair_bps.store(0, Ordering::Release);
        }
        tracing::info!(audio_red = enabled, "host negotiated audio protection");
    }
    fn audio_red(&self) -> bool {
        self.0.audio_red.load(Ordering::Acquire)
    }
    pub(super) fn audio_repair(&self) -> bool {
        self.0.audio_repair_bps.load(Ordering::Acquire) != 0 && self.audio_red()
    }
    // A temporary repair share comes out of the measured wire budget. It
    // must not raise the GoogCC ceiling or trigger a new allocation probe.
    fn video_budget(&self, total: u32) -> u32 {
        total.saturating_sub(self.0.audio_repair_bps.load(Ordering::Acquire) as u32)
    }
    pub(crate) fn audio_budget(&self, config: Option<AudioConfig>) {
        let repair = config
            .filter(|c| self.audio_red() && matches!(c.packet_ms, 10 | 20))
            .map(|c| {
                let protected = AudioConfig {
                    packet_ms: red::protected_ms(c),
                    ..c
                };
                c.bitrate
                    + (red::HEADER * 8000).div_ceil(protected.packet_ms)
                    + self
                        .audio_overhead_bps(protected)
                        .saturating_sub(self.audio_overhead_bps(c))
            })
            .filter(|&bps| lock(&self.0.controller).protect_audio(bps))
            .unwrap_or(0);
        self.0
            .audio_repair_bps
            .store(u64::from(repair), Ordering::Release);
        let bitrate = config.map_or(0, |c| c.bitrate + self.audio_overhead_bps(c));
        let mut state = lock(&self.0.allocations);
        let allocations = &mut state.bounds;
        if allocations.get(&usize::MAX).map_or(0, |b| b.maximum) == bitrate {
            return;
        }
        if bitrate == 0 {
            allocations.remove(&usize::MAX);
        } else {
            allocations.insert(
                usize::MAX,
                super::parameters::Bounds {
                    reservation: bitrate,
                    maximum: bitrate,
                    initial: bitrate,
                    probe: bitrate,
                    expanded: 0,
                },
            );
        }
        let bounds = super::allocation::total(allocations);
        drop(state);
        if bounds.maximum > 0 {
            lock(&self.0.controller).configure(bounds, false);
        }
    }
    pub(crate) fn audio_rate(&self, config: AudioConfig) -> u32 {
        let requested = config.bitrate;
        let target = lock(&self.0.controller).send_budget();
        let streams = &lock(&self.0.allocations).bounds;
        if !streams.contains_key(&usize::MAX) {
            return requested;
        }
        let share =
            super::allocation::share(streams, usize::MAX, target, super::allocation::View::Media);
        requested.min(
            share
                .saturating_sub(self.audio_overhead_bps(config))
                .max(6_000),
        )
    }
    pub(crate) fn configure(&self, bounds: super::parameters::Bounds) {
        let bounds = {
            let mut streams = lock(&self.0.allocations);
            if streams.bounds.insert(self.0.index, bounds) != Some(bounds) {
                streams.quiet.remove(&self.0.index);
            }
            super::allocation::total(&streams.bounds)
        };
        lock(&self.0.controller).configure(bounds, true);
    }
    fn allocation(&self, target: u32, view: super::allocation::View) -> u32 {
        let streams = lock(&self.0.allocations);
        match view {
            super::allocation::View::Media => streams.media(self.0.index, target),
            super::allocation::View::Probe => {
                super::allocation::share(&streams.bounds, self.0.index, target, view)
            }
        }
    }
    pub(crate) fn pause(&self) {
        lock(&self.0.automatic).remove(self.0.index);
        let bounds = {
            let mut streams = lock(&self.0.allocations);
            if streams.bounds.remove(&self.0.index).is_none() {
                return;
            }
            streams.quiet.remove(&self.0.index);
            super::allocation::total(&streams.bounds)
        };
        if bounds.maximum > 0 {
            lock(&self.0.controller).configure(bounds, false);
        }
        self.invalidate();
    }
    pub(crate) fn invalidate(&self) {
        lock(&self.0.allocations).quiet.remove(&self.0.index);
        self.0.format_epoch.fetch_add(1, Ordering::AcqRel);
        {
            let mut h = lock(&self.0.history);
            h.format = None;
            h.frame = None;
            h.packets.clear();
            h.order.clear();
            h.bytes = 0;
        }
        {
            let mut repairs = lock(&self.0.repairs);
            repairs.0.clear();
            repairs.1.clear();
        }
        lock(&self.0.fec_blocks).clear();
        if let Some(fec) = lock(&self.0.fec).as_mut() {
            fec.clear();
        }
        self.0.feedback_wake.notify_waiters();
    }
    pub(super) fn video_headroom(&self) -> bool {
        self.0.extensions.video_headroom
    }
    pub(super) fn sparse_repeats(&self) -> bool {
        self.0.extensions.sparse_repeats
    }
    pub(super) fn capture_rates(&self, fps: u32, background: bool, quiet: Duration) -> (u32, u32) {
        let controller = lock(&self.0.controller);
        // Extra repeats compete with the next real frame. Spend only
        // negotiated payload surplus, never probe or repair credit.
        let refining =
            !background && self.sparse_repeats() && quiet < Duration::from_millis(200) && {
                let (total, headroom, nominal) = self.media_allocation(&controller);
                total > nominal
                    && self.encoder_rate(&lock(&self.0.budget), total, headroom, nominal) > nominal
            };
        controller.capture_rates(fps, background, refining)
    }

    pub(super) fn playout_delay(&self) -> Bytes {
        // In our low-latency receiver a positive ceiling enables 8 ms
        // decode spacing after a burst. Never impose a minimum render delay
        // or limit high-refresh streams to 125 Hz.
        if self.0.extensions.adaptive_playout && self.0.fps.load(Ordering::Relaxed) <= 120 {
            let controller = lock(&self.0.controller);
            if controller.smooth_playout() {
                return Bytes::from_static(&[0, 0, 1]);
            }
        }
        Bytes::from_static(&[0, 0, 0])
    }
    // Wake before querying this frame's rate, not after the first scene cut.
    pub(super) fn picture_rate(&self, fresh: bool, quiet: Duration) -> u32 {
        if self.video_headroom() {
            let mut streams = lock(&self.0.allocations);
            if fresh || quiet < Duration::from_secs(1) {
                streams.quiet.remove(&self.0.index);
            } else if streams.bounds.contains_key(&self.0.index)
                && streams
                    .bounds
                    .keys()
                    .filter(|&&k| k != usize::MAX)
                    .nth(1)
                    .is_some()
            {
                let bps = lock(&self.0.budget).wire_bps();
                streams.quiet.insert(self.0.index, bps);
            }
        }
        self.media_rate()
    }
    pub(crate) fn media_rate(&self) -> u32 {
        let controller = lock(&self.0.controller);
        let (total, headroom, nominal) = self.media_allocation(&controller);
        drop(controller);
        self.encoder_rate(&lock(&self.0.budget), total, headroom, nominal)
    }
    fn encoder_rate(&self, budget: &Budget, total: u32, headroom: u32, nominal: u32) -> u32 {
        let rate = budget.media_rate(total, headroom);
        if rate <= nominal {
            return rate;
        }
        // Only the surplus pays the header margin. A thin link gets exactly
        // the pre-extension media budget, not a second percentage cut.
        let payload = self.0.payload_per_mille.load(Ordering::Relaxed);
        let payload = nominal.max((u64::from(rate) * payload / 1000) as u32);
        // A marginal surplus belongs to pacing and repair. Apply the same
        // 10% / 10 Mbps threshold even if the driver opens mid-ramp.
        if crate::media::encoding::rate::bitrate_changed(nominal, payload) {
            payload
        } else {
            nominal
        }
    }
    fn media_allocation(&self, controller: &super::congestion::Controller) -> (u32, u32, u32) {
        let target = self.video_budget(controller.send_budget());
        let streams = lock(&self.0.allocations);
        let total = streams.media(self.0.index, target);
        let headroom = if controller.random_loss() {
            super::allocation::repair_headroom(&streams.bounds, total, target)
        } else {
            0
        };
        let nominal = streams.bounds.get(&self.0.index).map_or(0, |b| b.maximum);
        (total, headroom, nominal)
    }
    pub(crate) fn automatic_rates(&self) -> super::parameters::NetworkSample {
        let (target, lower, loss, generation) = lock(&self.0.controller).estimates();

        super::parameters::NetworkSample {
            probe: self.allocation(self.video_budget(target), super::allocation::View::Probe),
            lower: self.allocation(self.video_budget(lower), super::allocation::View::Probe),
            loss,
            generation,
        }
    }
    pub(crate) fn route_overhead(&self, network: usize) {
        self.0
            .network_overhead
            .store(network as u64, Ordering::Relaxed);
    }
    pub(crate) fn srtp_overhead(&self, bytes: usize) {
        self.0.srtp_overhead.store(bytes as u64, Ordering::Relaxed);
    }
    pub(super) fn renegotiated(&self) {
        self.0.negotiation.fetch_add(1, Ordering::Release);
    }
    pub(super) fn negotiation(&self) -> u64 {
        self.0.negotiation.load(Ordering::Acquire)
    }
    pub(crate) fn negotiated_codecs(
        &self,
        codecs: &[webrtc::rtp_transceiver::rtp_codec::RTCRtpCodecParameters],
    ) {
        let types = codecs
            .iter()
            .filter(|c| c.capability.mime_type.eq_ignore_ascii_case("video/rtx"))
            .filter_map(|c| {
                c.capability
                    .sdp_fmtp_line
                    .split(';')
                    .find_map(|s| {
                        s.trim()
                            .strip_prefix("apt=")
                            .and_then(|v| v.parse::<u8>().ok())
                    })
                    .map(|apt| (apt, c.payload_type))
            })
            .collect();
        *lock(&self.0.rtx_types) = types;
    }
    pub(crate) fn selected_route(
        &self,
        pair: &webrtc::ice_transport::ice_candidate_pair::RTCIceCandidatePair,
    ) {
        lock(&self.0.automatic).route(pair);
    }
    pub(crate) fn remote_report(&self, loss: u8, rtt: Duration) {
        if !self.active() || !lock(&self.0.allocations).bounds.contains_key(&self.0.index) {
            return;
        }
        self.rtt(rtt);
        lock(&self.0.automatic).report(self.0.index, loss, rtt);
    }
    pub(crate) fn network_change(&self) -> Option<u8> {
        if !self.active() {
            return None;
        }
        lock(&self.0.automatic).tick(self.0.network.load(Ordering::Acquire), Instant::now())
    }
    pub(crate) fn network_attempt(&self) -> u8 {
        lock(&self.0.automatic).attempt()
    }
    pub(crate) fn quality(&self, automatic: bool, quality: i32, settings_changed: bool) {
        lock(&self.0.automatic).quality(self.0.index, automatic, quality, settings_changed);
    }
    fn overhead(&self) -> usize {
        self.network_overhead() + self.0.srtp_overhead.load(Ordering::Relaxed) as usize
    }
    fn network_overhead(&self) -> usize {
        self.0.network_overhead.load(Ordering::Relaxed) as usize
    }
    pub(crate) fn wire_size(&self, rtp: usize) -> usize {
        rtp + self.overhead()
    }
    pub(crate) fn payload_limit(&self, header: usize, repair_header: usize) -> usize {
        self.0
            .repair_header
            .store(repair_header as u64, Ordering::Relaxed);
        // RSFEC protects the entire original RTP packet plus its length word.
        // Reserve its largest (109-source) mask, repair RTP header, MID and TCC.
        let repair = if lock(&self.0.history).fec.is_some() {
            2 + 27 + repair_header
        } else {
            0
        };
        let payload = PACKET_LIMIT.saturating_sub(header + repair.max(2));
        if payload != 0 {
            self.0.payload_per_mille.store(
                (1000 * payload / self.wire_size(header + payload)) as u64,
                Ordering::Relaxed,
            );
        }
        payload
    }
    pub(crate) fn media_ready(&self) -> bool {
        lock(&self.0.history).primary.is_some()
    }
    pub(crate) fn network(&self, available: bool) {
        if !available {
            lock(&self.0.allocations).quiet.clear();
            self.0.audio_repair_bps.store(0, Ordering::Release);
        }
        if self.0.network.swap(available, Ordering::AcqRel) != available {
            lock(&self.0.automatic).reset_samples();
        }
        lock(&self.0.controller).network(available);
        for stream in self.streams() {
            lock(&stream.0.budget).network(available);
        }
        self.0.feedback_wake.notify_waiters();
    }
    pub(crate) fn route_changed(&self, local_start: bool) {
        self.0.rtt_us.store(0, Ordering::Relaxed);
        self.0.audio_repair_bps.store(0, Ordering::Release);
        lock(&self.0.controller).route_changed(local_start);
        lock(&self.0.allocations).quiet.clear();
        lock(&self.0.automatic).reset_samples();
        for stream in self.streams() {
            lock(&stream.0.budget).reset(true);
            lock(&stream.0.fec_blocks).clear();
            if let Some(fec) = lock(&stream.0.fec).as_mut() {
                fec.clear();
            }
        }
        self.0.feedback_wake.notify_waiters();
    }
    pub(crate) fn feedback(&self, feedback: &TransportLayerCc) {
        lock(&self.0.controller).feedback(feedback);
        self.0.feedback_wake.notify_waiters();
    }
    pub(crate) async fn control(&self) {
        let mut interval = tokio::time::interval(Duration::from_millis(25));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut report_at = Instant::now();
        let mut reported_bytes = BTreeMap::<usize, [u64; 3]>::new();
        while self.active() {
            tokio::select! { _=self.0.cancel.cancelled()=>break, _=interval.tick()=>{} }
            let mut controller = lock(&self.0.controller);
            let queued = self.0.queued.load(Ordering::Relaxed);
            controller.tick(queued as usize);
            let rtt_ms = controller.rtt.ms().max(0) as u64;
            let impaired = controller.impaired();
            let competing = self.video_headroom()
                && !controller.clean_lan()
                && (controller.smooth_playout()
                    || rtt_ms >= 150
                    || controller.delivery.queue_ms() >= 12);
            let mut video_bps = 0_u32;
            for stream in self.streams() {
                // Probe headroom is only an observation for automatic quality.
                // Repair budgets must use the same ordinary share as media.
                let allocation = stream.allocation(
                    stream.video_budget(controller.send_budget()),
                    super::allocation::View::Media,
                );
                stream.0.repair_rate.store(
                    lock(&stream.0.send_rate).limit(allocation),
                    Ordering::Release,
                );
                let mut budget = lock(&stream.0.budget);
                if competing {
                    video_bps = video_bps.saturating_add(budget.wire_bps());
                }
                budget.update(
                    allocation,
                    controller.loss,
                    controller.delay_overuse(),
                    controller.link_pressure(),
                    Duration::from_secs_f64(
                        self.0.queued.load(Ordering::Relaxed) as f64 * 8.0
                            / (controller.pacing_limits().0 * 8.0),
                    ),
                );
                drop(budget);
                let epoch = stream.0.format_epoch.load(Ordering::Acquire);
                let tail = lock(&stream.0.fec).as_mut().and_then(|sender| {
                    sender.flush_tail(
                        Instant::now(),
                        controller.loss,
                        controller.rtt.ms().max(0) as u64,
                    )
                });
                if let Some((block, source)) = tail {
                    let bound = lock(&stream.0.history).fec.clone();
                    if let Some(bound) = bound {
                        stream.queue_fec(bound, block, source, epoch, allocation, controller.loss);
                    }
                }
            }
            let bps = controller.send_budget();
            let ordinary = impaired.then(|| super::allocation::bulk_window(bps, rtt_ms));
            let busy = if competing {
                let audio = lock(&self.0.allocations)
                    .bounds
                    .get(&usize::MAX)
                    .map_or(0, |b| b.maximum);
                let video = self.video_budget(bps).saturating_sub(audio);
                super::allocation::busy_window(video, rtt_ms, video_bps, queued)
            } else {
                None
            };
            let bulk_window = ordinary.into_iter().chain(busy).min();
            if let Some(bytes) = bulk_window {
                self.0.bulk.constrain(bytes, Duration::from_millis(350));
            }
            if report_at.elapsed() >= Duration::from_secs(5) {
                let span = report_at.elapsed().as_secs_f64();
                for stream in self.streams() {
                    let (allocation, headroom, nominal) = stream.media_allocation(&controller);
                    let budget = lock(&stream.0.budget);
                    let totals = budget.sent_totals();
                    let rates = reported_bytes
                        .insert(stream.0.index, totals)
                        .filter(|previous| totals.iter().zip(previous).all(|(a, b)| a >= b))
                        .map(|previous| {
                            std::array::from_fn::<_, 3, _>(|i| {
                                ((totals[i] - previous[i]) as f64 * 8.0 / span).round() as u64
                            })
                        });
                    tracing::info!(
                        stream = stream.0.index,
                        allocation_bps = allocation,
                        preset_bps = nominal,
                        encoder_allocation_bps =
                            stream.encoder_rate(&budget, allocation, headroom, nominal),
                        sample_ms = (span * 1000.0).round() as u64,
                        media_wire_bps = rates.map(|r| r[0]),
                        rtx_wire_bps = rates.map(|r| r[1]),
                        fec_wire_bps = rates.map(|r| r[2]),
                        "host measured media egress"
                    );
                }
                tracing::info!(
                    feedbacks = controller.feedback_count,
                    target_bps = controller.target,
                    pacing_bps = (controller.pacing_limits().0 * 8.0) as u32,
                    short_term_bps = controller.send_budget(),
                    forward_queue_ms = controller.delivery.queue_ms(),
                    audio_repair_bps = self.0.audio_repair_bps.load(Ordering::Acquire),
                    clean_lan = controller.clean_lan(),
                    probing_recovery = controller.recovering(),
                    playout_pressure = controller.smooth_playout(),
                    random_loss = controller.random_loss(),
                    feedback_stalled = controller.feedback_stalled(),
                    burst_loss = controller.burst_loss(),
                    longest_loss_run = controller.delivery.longest_run,
                    reordered_packets = controller.delivery.reordered,
                    loss = controller.loss,
                    delay_overuse = controller.delay_overuse(),
                    link_pressure = controller.link_pressure(),
                    rtt_ms = controller.rtt.ms(),
                    bounded_target_bps = controller.estimates().1,
                    burst_bytes = controller.pacing_limits().1 as usize,
                    bulk_window_bytes = bulk_window,
                    queued_bytes = queued,
                    media_packets = self.0.counts[0].load(Ordering::Relaxed),
                    rtx_packets = self.0.counts[1].load(Ordering::Relaxed),
                    fec_packets = self.0.counts[2].load(Ordering::Relaxed),
                    probe_packets = self.0.counts[3].load(Ordering::Relaxed),
                    "host send controller"
                );
                report_at = Instant::now();
            }
        }
    }
    pub(crate) fn frame(
        &self,
        timestamp: u32,
        keyframe: bool,
        captured: Option<Instant>,
        format: super::format::Format,
    ) {
        let mut history = lock(&self.0.history);
        let changed = history.format != Some(format);
        if changed {
            history.format = Some(format);
            self.0.format_epoch.fetch_add(1, Ordering::AcqRel);
            history.packets.clear();
            history.order.clear();
            history.bytes = 0;
        }
        history.frame = Some(FrameMeta {
            timestamp,
            keyframe,
            captured,
            first_delay: None,
        });
        drop(history);
        if changed {
            let mut repairs = lock(&self.0.repairs);
            repairs.0.clear();
            repairs.1.clear();
            drop(repairs);
            lock(&self.0.fec_blocks).clear();
            if let Some(fec) = lock(&self.0.fec).as_mut() {
                fec.clear();
            }
            self.0.feedback_wake.notify_waiters();
        }
    }
    pub(crate) fn fps(&self, fps: u32) {
        self.0.fps.store(fps.into(), Ordering::Relaxed);
    }
    pub(crate) fn queued_frame(&self, bytes: usize) -> QueuedFrame {
        if bytes != 0 {
            lock(&self.0.controller).video_queued();
        }
        self.0.queued.fetch_add(bytes as u64, Ordering::Relaxed);
        QueuedFrame {
            transport: self.clone(),
            remaining: bytes as u64,
        }
    }
    pub(crate) fn rtt(&self, rtt: Duration) {
        self.0.rtt_us.store(
            rtt.as_micros().min(u64::MAX as u128) as u64,
            Ordering::Relaxed,
        );
    }
    fn active(&self) -> bool {
        !self.0.closed.load(Ordering::Acquire)
            && !self.0.cancel.is_cancelled()
            && self.0.lease.requested()
    }
    async fn write(
        &self,
        parent: &Writer,
        packet: &Packet,
        attributes: &Attributes,
    ) -> Result<usize> {
        let (priority, extra) = {
            let history = lock(&self.0.history);
            if history.primary == Some(packet.header.ssrc) {
                (2, 0)
            } else if history
                .rtx
                .as_ref()
                .is_some_and(|b| b.info.ssrc == packet.header.ssrc)
            {
                (1, packet.marshal_size() + self.overhead())
            } else {
                (2, packet.marshal_size() + self.overhead())
            }
        };
        let ticket = self.ticket(priority, extra);
        let bytes = (packet.marshal_size() + self.overhead()) as f64;
        loop {
            let notified = self.0.feedback_wake.notified();
            // notify_waiters wakes futures created before the state check,
            // even if the uncontended path never polls them.
            if !self.active() {
                return Err(Error::ErrIoEOF);
            }
            if !self.0.network.load(Ordering::Acquire) {
                tokio::select! { _=self.0.cancel.cancelled()=>return Err(Error::ErrIoEOF), _=notified=>{} }
                continue;
            }
            if !ticket.first() {
                tokio::select! { _=self.0.cancel.cancelled()=>return Err(Error::ErrIoEOF),_=notified=>{} }
                continue;
            }
            let egress = tokio::select! { _=self.0.cancel.cancelled()=>return Err(Error::ErrIoEOF),guard=self.0.egress.lock()=>guard };
            if !ticket.first() {
                drop(egress);
                continue;
            }
            let (rate, burst) = lock(&self.0.controller).pacing_limits();
            let mut pacer = self.0.pacer.lock().await;
            pacer.advance(Instant::now(), rate);
            // T38197A: send a burst, then repay the full media debt. Idle
            // time cannot accumulate credit for a later oversized burst.
            if !pacer.draining && pacer.debt < burst {
                pacer.debt += bytes;
                let group = pacer.group;
                drop(pacer);
                return self
                    .emit_locked(
                        parent,
                        packet,
                        attributes,
                        PacedPacketInfo::default(),
                        Some(group),
                    )
                    .await;
            }
            pacer.draining = true;
            let delay = Duration::from_secs_f64(pacer.debt / rate);
            drop(pacer);
            drop(egress);
            let deadline = Instant::now() + delay;
            struct TimerSlot<'a>(
                &'a Mutex<Option<timer::HighResTimer>>,
                Option<timer::HighResTimer>,
            );
            impl Drop for TimerSlot<'_> {
                fn drop(&mut self) {
                    if let Some(t) = self.1.take() {
                        *lock(self.0) = Some(t);
                    }
                }
            }
            let mut slot = TimerSlot(
                &self.0.pacer_timer,
                Some(lock(&self.0.pacer_timer).take().unwrap_or_default()),
            );
            let wait = slot
                .1
                .as_mut()
                .expect("timer present")
                .sleep_until(deadline);
            tokio::select! {
                _ = self.0.cancel.cancelled() => return Err(Error::ErrIoEOF),
                _ = wait => {}
                _ = notified => {}
            }
        }
    }
    async fn emit(
        &self,
        parent: &Writer,
        packet: &Packet,
        attributes: &Attributes,
        pacing: PacedPacketInfo,
        burst: Option<u64>,
    ) -> Result<usize> {
        let ticket = self.ticket(7, packet.marshal_size() + self.overhead());
        loop {
            let notified = self.0.feedback_wake.notified();
            if !self.active() {
                return Err(Error::ErrIoEOF);
            }
            if !ticket.first() || !self.0.network.load(Ordering::Acquire) {
                tokio::select! {_=self.0.cancel.cancelled()=>return Err(Error::ErrIoEOF),_=notified=>{}}
                continue;
            }
            let _egress = tokio::select! {_=self.0.cancel.cancelled()=>return Err(Error::ErrIoEOF),guard=self.0.egress.lock()=>guard};
            if ticket.first() {
                return self
                    .emit_locked(parent, packet, attributes, pacing, burst)
                    .await;
            }
        }
    }
    fn ticket(&self, priority: u8, extra: usize) -> Ticket {
        let key = (priority, self.0.next_ticket.fetch_add(1, Ordering::Relaxed));
        let contended = {
            let mut waiting = lock(&self.0.waiting);
            waiting.insert(key, extra as u64);
            waiting.len() > 1
        };
        if extra != 0 {
            self.0.queued.fetch_add(extra as u64, Ordering::Relaxed);
        }
        // Only a competing ticket can preempt an existing pacer wait.
        if contended {
            self.0.feedback_wake.notify_waiters();
        }
        Ticket {
            transport: self.clone(),
            key,
        }
    }
    async fn emit_locked(
        &self,
        parent: &Writer,
        packet: &Packet,
        attributes: &Attributes,
        pacing: PacedPacketInfo,
        burst: Option<u64>,
    ) -> Result<usize> {
        if !self.active() {
            return Err(Error::ErrIoEOF);
        }
        if attributes
            .get(&FORMAT_EPOCH_ATTRIBUTE)
            .is_some_and(|epoch| *epoch as u64 != self.0.format_epoch.load(Ordering::Acquire))
        {
            return Ok(0);
        }
        let id = self.0.tcc_id.load(Ordering::Relaxed) as u8;
        let mut packet = packet.clone();
        let [absolute, timing, sending_delay, offset] = *lock(&self.0.timing_ids);
        let now = Instant::now();
        let (capture, delay) = {
            let mut h = lock(&self.0.history);
            if h.primary == Some(packet.header.ssrc) {
                if let Some(f) = h
                    .frame
                    .as_mut()
                    .filter(|f| f.timestamp == packet.header.timestamp)
                {
                    let delay = f.captured.map(|at| {
                        *f.first_delay.get_or_insert_with(|| {
                            ((now.saturating_duration_since(at).as_micros() + 500) / 1000)
                                .min(u16::MAX.into()) as u16
                        })
                    });
                    (f.captured, delay)
                } else {
                    (None, None)
                }
            } else if h
                .rtx
                .as_ref()
                .is_some_and(|r| r.info.ssrc == packet.header.ssrc)
                && packet.payload.len() >= 2
            {
                let seq = u16::from_be_bytes([packet.payload[0], packet.payload[1]]);
                (h.packets.get(&seq).and_then(|p| p.captured), None)
            } else {
                (None, None)
            }
        };
        if absolute != 0 && packet.header.get_extension(absolute).is_some() {
            let ntp = webrtc::rtp::extension::abs_send_time_extension::unix2ntp(
                std::time::SystemTime::now(),
            );
            let value = ((ntp >> 14) as u32 & 0xFFFFFF).to_be_bytes();
            packet
                .header
                .set_extension(absolute, Bytes::copy_from_slice(&value[1..]))?;
        }
        if let Some(capture) = capture {
            let delta = ((now.saturating_duration_since(capture).as_micros() + 500) / 1000)
                .min(u16::MAX.into()) as u16;
            if let Some(mut value) = packet
                .header
                .get_extension(timing)
                .filter(|v| v.len() == 13)
                .map(|v| v.to_vec())
            {
                value[7..9].copy_from_slice(&delta.to_be_bytes());
                packet.header.set_extension(timing, value.into())?;
            }
            if offset != 0 && packet.header.get_extension(offset).is_some() {
                let ticks = (now.saturating_duration_since(capture).as_micros() * 9 / 100)
                    .min(0x7FFFFF) as u32;
                packet
                    .header
                    .set_extension(offset, Bytes::copy_from_slice(&ticks.to_be_bytes()[1..]))?;
            }
        }
        if let Some(delay) = delay
            .filter(|_| sending_delay != 0 && packet.header.get_extension(sending_delay).is_some())
        {
            packet
                .header
                .set_extension(sending_delay, Bytes::copy_from_slice(&delay.to_be_bytes()))?;
        }
        if id > 14 && packet.header.extension_profile != 0x1000 {
            packet.header.extension = true;
            packet.header.extension_profile = 0x1000;
            let length: usize = packet
                .header
                .extensions
                .iter()
                .map(|e| e.payload.len() + 2)
                .sum();
            packet.header.extensions_padding = (4 - length % 4) % 4;
        }
        let sequence = if id != 0 {
            let seq = lock(&self.0.controller).next_sequence();
            packet
                .header
                .set_extension(id, Bytes::copy_from_slice(&(seq as u16).to_be_bytes()))?;
            Some(seq)
        } else {
            None
        };
        let size = tokio::select! {
            _=self.0.cancel.cancelled()=>return Err(Error::ErrIoEOF),
            result=parent.write(&packet, attributes)=>result?,
        };
        if size > 0 {
            let wire = size + self.network_overhead();
            lock(&self.0.send_rate).record(wire);
            if let Some(sequence) = sequence {
                let mut controller = lock(&self.0.controller);
                let idle = controller.probes.is_empty();
                controller.sent(sequence, wire, pacing, burst, false);
                if idle && !controller.probes.is_empty() {
                    self.0.feedback_wake.notify_waiters();
                }
            }
            let (primary, fec) = {
                let history = lock(&self.0.history);
                (
                    history.primary == Some(packet.header.ssrc),
                    history
                        .fec
                        .as_ref()
                        .is_some_and(|f| f.info.ssrc == packet.header.ssrc),
                )
            };
            let kind = if pacing.probe_cluster_id != PacedPacketInfo::NOT_APROBE {
                Kind::Probe
            } else if primary {
                Kind::Media
            } else if fec {
                Kind::Fec
            } else {
                Kind::Rtx
            };
            self.0.counts[match kind {
                Kind::Media => 0,
                Kind::Rtx => 1,
                Kind::Fec => 2,
                Kind::Probe => 3,
            }]
            .fetch_add(1, Ordering::Relaxed);
            lock(&self.0.budget).record(kind, wire);
            if matches!(kind, Kind::Probe) {
                let rate = {
                    let controller = lock(&self.0.controller);
                    controller
                        .charge_probes()
                        .then(|| controller.pacing_limits().0)
                };
                if let Some(rate) = rate {
                    self.0.pacer.lock().await.probe(Instant::now(), rate, wire);
                }
            }
            if primary {
                self.remember(&packet);
                self.fec_source(&packet);
            }
        }
        Ok(size)
    }
    fn fec_source(&self, packet: &Packet) {
        let (enabled, can_interleave) = {
            let budget = lock(&self.0.budget);
            (budget.fec_enabled(), budget.can_interleave())
        };
        if !enabled {
            if let Some(f) = lock(&self.0.fec).as_mut() {
                f.clear();
            }
            return;
        }
        let (bound, key) = {
            let h = lock(&self.0.history);
            (
                h.fec.clone(),
                h.frame
                    .as_ref()
                    .is_some_and(|f| f.timestamp == packet.header.timestamp && f.keyframe),
            )
        };
        let Some(bound) = bound else { return };
        let (loss, rtt, target, interleave) = {
            let c = lock(&self.0.controller);
            let target = c.send_budget();
            let interleave = self.0.extensions.interleaved_fec
                && can_interleave
                && c.burst_loss()
                && !c.feedback_stalled()
                && !c.delay_overuse()
                && target == c.target
                && !c.link_pressure();
            (c.loss, c.rtt.ms().max(0) as u64, target, interleave)
        };
        let epoch = self.0.format_epoch.load(Ordering::Acquire);
        let result = {
            let mut f = lock(&self.0.fec);
            let Some(f) = f.as_mut() else { return };
            f.push(
                packet,
                key,
                loss,
                rtt,
                self.0.fps.load(Ordering::Relaxed) as u32,
                interleave,
            )
        };
        match result {
            Ok(Some(block)) => self.queue_fec(bound, block, packet.clone(), epoch, target, loss),
            Ok(None) => {}
            Err(error) => tracing::warn!(%error,"host FEC source rejected"),
        }
    }
    fn queue_fec(
        &self,
        bound: Bound,
        block: super::fec::Block,
        source: Packet,
        epoch: u64,
        target: u32,
        loss: f64,
    ) {
        lock(&self.0.budget).fec_demand(f64::from(target) * loss.clamp(0.05, 0.35));
        let mut queue = lock(&self.0.fec_blocks);
        if queue.len() >= 8 {
            queue.pop_front();
        }
        queue.push_back((bound, block, source, Instant::now(), epoch));
        self.0.fec_wake.notify_one();
    }
    pub(crate) async fn fec_worker(&self) {
        while self.active() {
            let wake = self.0.fec_wake.notified();
            tokio::pin!(wake);
            wake.as_mut().enable();
            let item = lock(&self.0.fec_blocks).pop_front();
            let Some((bound, block, source, queued, epoch)) = item else {
                tokio::select! {_=self.0.cancel.cancelled()=>return,_=wake=>{}};
                continue;
            };
            let deadline = queued + Duration::from_millis(if block.keyframe { 300 } else { 120 });
            if Instant::now() >= deadline || epoch != self.0.format_epoch.load(Ordering::Acquire) {
                continue;
            }
            let (count, id) = lock(&self.0.budget).reserve_fec(
                block.desired,
                self.wire_size(
                    block.shard_size + 27 + self.0.repair_header.load(Ordering::Relaxed) as usize,
                ),
            );
            if count == 0 {
                continue;
            }
            let mut reservation = Reserved {
                transport: self.clone(),
                id,
                actual: 0,
            };
            let keyframe = block.keyframe;
            let payloads = match block.payloads(count) {
                Ok(p) => p,
                Err(error) => {
                    tracing::warn!(%error,"host FEC encode failed");
                    continue;
                }
            };
            tracing::debug!(
                repairs = payloads.len(),
                keyframe,
                "host FEC block generated"
            );
            for payload in payloads {
                if !self.active() {
                    break;
                }
                let mut packet = Packet {
                    header: webrtc::rtp::header::Header {
                        version: 2,
                        extension: source.header.extension_profile == 0x1000,
                        extension_profile: if source.header.extension_profile == 0x1000 {
                            0x1000
                        } else {
                            0
                        },
                        ssrc: bound.info.ssrc,
                        payload_type: bound.info.payload_type,
                        sequence_number: self.0.fec_sequence.fetch_add(1, Ordering::Relaxed) as u16,
                        timestamp: self
                            .0
                            .fec_origin
                            .wrapping_add((self.0.started.elapsed().as_micros() * 9 / 100) as u32),
                        ..Default::default()
                    },
                    payload: payload.into(),
                };
                if let Some(mid) = bound
                    .info
                    .rtp_header_extensions
                    .iter()
                    .find(|e| e.uri == "urn:ietf:params:rtp-hdrext:sdes:mid")
                {
                    if let Some(value) = source.header.get_extension(mid.id as u8) {
                        let _ = packet.header.set_extension(mid.id as u8, value);
                    }
                }
                let attributes = format_attributes(epoch);
                let Ok(result) = tokio::time::timeout_at(
                    deadline.into(),
                    self.write(&bound.writer, &packet, &attributes),
                )
                .await
                else {
                    break;
                };
                match result {
                    Ok(0) => break,
                    Ok(size) => reservation.actual += size + self.network_overhead(),
                    Err(error) => {
                        if self.active() {
                            tracing::debug!(%error,"host FEC send failed");
                        }
                        break;
                    }
                }
            }
        }
    }
    fn probe_packet(&self) -> Option<(Bound, Packet, u64)> {
        let mut history = lock(&self.0.history);
        let bound = history.rtx.clone()?;
        let mut packet = history.order.iter().rev().find_map(|(seq, serial)| {
            history
                .packets
                .get(seq)
                .filter(|p| p.serial == *serial && p.packet.marshal_size() >= 200)
                .map(|p| p.packet.clone())
        })?;
        let mut payload = Vec::with_capacity(packet.payload.len() + 2);
        payload.extend_from_slice(&packet.header.sequence_number.to_be_bytes());
        payload.extend_from_slice(&packet.payload);
        packet.payload = payload.into();
        packet.header.ssrc = bound.info.ssrc;
        packet.header.payload_type = *lock(&self.0.rtx_types).get(&packet.header.payload_type)?;
        packet.header.sequence_number = history.rtx_sequence;
        history.rtx_sequence = history.rtx_sequence.wrapping_add(1);
        Some((bound, packet, self.0.format_epoch.load(Ordering::Acquire)))
    }
    pub(crate) async fn probes(&self) {
        let mut active = None::<(ProbeClusterConfig, Instant, usize, i64)>;
        let mut timer = timer::HighResTimer::default();
        // Enable openuuyc::features::host=debug for these probe diagnostics.
        while self.active() {
            // Follow the cluster's byte clock. Sleeping another 2ms on every
            // iteration accumulates timer rounding and write time, lowering
            // the measured probe rate (especially with small media packets).
            let deadline = active.as_ref().and_then(|(cluster, started, sent, _)| {
                let rate = cluster.target_data_rate.bps_or(0);
                (rate > 0).then(|| {
                    *started + Duration::from_micros(*sent as u64 * 8_000_000 / rate as u64)
                })
            });
            if let Some(deadline) = deadline {
                tokio::select! {
                    _ = self.0.cancel.cancelled() => break,
                    _ = timer.sleep_until(deadline) => {}
                }
            } else if !lock(&self.0.controller).probes.is_empty() {
                let next = Instant::now() + Duration::from_millis(2);
                tokio::select! {
                    _ = self.0.cancel.cancelled() => break,
                    _ = timer.sleep_until(next) => {}
                }
            } else {
                tokio::select! {
                    _ = self.0.cancel.cancelled() => break,
                    _ = self.0.feedback_wake.notified() => {}
                    _ = tokio::time::sleep(Duration::from_millis(15)) => {}
                }
            }
            if active.is_none() && lock(&self.0.controller).probes.is_empty() {
                continue;
            }
            let owner = self.streams().into_iter().find(|stream| {
                stream.0.tcc_id.load(Ordering::Relaxed) != 0
                    && lock(&self.0.allocations)
                        .bounds
                        .contains_key(&stream.0.index)
                    && !lock(&stream.0.history).packets.is_empty()
            });
            let Some(owner) = owner else {
                active = retire_probe(active.take(), "no stream with a usable payload");
                continue;
            };
            if active.is_none() {
                let mut c = lock(&self.0.controller);
                while let Some(cluster) = c.probes.pop_front() {
                    if c.probe_is_current(&cluster) {
                        tracing::debug!(
                            cluster = cluster.id,
                            target_bps = cluster.target_data_rate.bps_or(0),
                            min_bytes = (cluster.target_data_rate.bps_or(0) as u128
                                * cluster.target_duration.us().max(0) as u128
                                / 8_000_000),
                            probes = cluster.target_probe_count,
                            min_delta_us = cluster.min_probe_delta.us(),
                            "host probe cluster started"
                        );
                        active = Some((cluster, Instant::now(), 0, 0));
                        break;
                    }
                }
            }
            let Some((cluster, started, sent, bursts)) = active.as_mut() else {
                continue;
            };
            if !lock(&self.0.controller).probe_is_current(cluster) {
                active = retire_probe(active.take(), "cluster expired or route changed");
                continue;
            }
            let rate = cluster.target_data_rate.bps_or(0).max(0) as u64;
            if rate == 0 {
                active = retire_probe(active.take(), "cluster target rate is zero");
                continue;
            }
            let minimum =
                ((rate as u128 * cluster.target_duration.us().max(0) as u128) / 8_000_000) as usize;
            let schedule_us = *sent as u64 * 8_000_000 / rate;
            if *bursts > 0 && started.elapsed().as_micros() > u128::from(schedule_us + 10_000) {
                active = retire_probe(active.take(), "burst clock fell behind the schedule");
                continue;
            }
            if started.elapsed().as_micros() < u128::from(schedule_us) {
                continue;
            }
            let delta = cluster.min_probe_delta.us().max(2_000) as u64;
            let burst = ((rate as u128 * delta as u128) / 8_000_000)
                .max(200)
                .min(128_000) as usize;
            let mut bytes = 0;
            let mut stopped = None;
            while bytes < burst && self.active() {
                let Some((bound, packet, epoch)) = owner.probe_packet() else {
                    stopped = Some("no usable RTX payload");
                    break;
                };
                let info = PacedPacketInfo {
                    send_bitrate: DataRate::from_bits_per_sec(rate as i64),
                    probe_cluster_id: cluster.id,
                    probe_cluster_min_probes: cluster.target_probe_count as i64,
                    probe_cluster_min_bytes: minimum as i64,
                    probe_cluster_bytes_sent: *sent as i64,
                };
                match owner
                    .emit(
                        &bound.writer,
                        &packet,
                        &format_attributes(epoch),
                        info,
                        None,
                    )
                    .await
                {
                    Ok(0) => {
                        stopped = Some("packet skipped before send");
                        break;
                    }
                    Ok(size) => {
                        bytes += size + self.network_overhead();
                        *sent += size + self.network_overhead();
                    }
                    Err(error) => {
                        tracing::debug!(cluster = cluster.id, %error, "host probe send failed");
                        stopped = Some("send failed or cancelled");
                        break;
                    }
                }
            }
            *bursts += 1;
            // An unavailable payload/retired writer cannot advance the byte
            // clock. Retire this attempt instead of spinning on a past deadline.
            if bytes == 0 || (*bursts >= cluster.target_probe_count as i64 && *sent >= minimum) {
                let reason = if bytes == 0 {
                    stopped.unwrap_or("transport stopped")
                } else {
                    "probe complete"
                };
                active = retire_probe(active.take(), reason);
            }
        }
        let _ = retire_probe(active.take(), "transport stopped");
    }
    fn remember(&self, packet: &Packet) {
        if !self.active() {
            return;
        }
        let mut history = lock(&self.0.history);
        history.next_serial = history.next_serial.wrapping_add(1);
        let serial = history.next_serial;
        let seq = packet.header.sequence_number;
        let first = history.packets.is_empty();
        history.bytes += packet.marshal_size();
        let keyframe = history
            .frame
            .as_ref()
            .is_some_and(|f| f.timestamp == packet.header.timestamp && f.keyframe);
        let captured = history
            .frame
            .as_ref()
            .filter(|f| f.timestamp == packet.header.timestamp)
            .and_then(|f| f.captured);
        if let Some(old) = history.packets.insert(
            seq,
            Stored {
                epoch: self.0.format_epoch.load(Ordering::Acquire),
                packet: packet.clone(),
                serial,
                repair_at: None,
                keyframe,
                repairs: 0,
                sent_at: Instant::now(),
                captured,
            },
        ) {
            history.bytes -= old.packet.marshal_size();
        }
        history.order.push_back((seq, serial));
        self.prune_history(&mut history);
        if first {
            // A queued probe can now reuse media from this stream.
            self.0.feedback_wake.notify_waiters();
        }
    }
    fn prune_history(&self, history: &mut History) {
        let minimum = Duration::from_micros(
            self.0
                .rtt_us
                .load(Ordering::Relaxed)
                .saturating_mul(3)
                .max(1_000_000),
        );
        while let Some(&(seq, serial)) = history.order.front() {
            let Some(packet) = history.packets.get(&seq).filter(|p| p.serial == serial) else {
                history.order.pop_front();
                continue;
            };
            let age = packet.repair_at.unwrap_or(packet.sent_at).elapsed();
            let hard = history.packets.len() >= 38400 || history.bytes > 64 * 1024 * 1024;
            let expired = age >= minimum
                && (history.packets.len() >= 24000 || age >= minimum.saturating_mul(3));
            if !hard
                && (!expired
                    || history
                        .primary
                        .is_some_and(|ssrc| lock(&self.0.repairs).1.contains(&(ssrc, seq))))
            {
                break;
            }
            history.order.pop_front();
            if let Some(packet) = history.packets.remove(&seq) {
                history.bytes -= packet.packet.marshal_size();
            }
        }
    }
    pub(crate) fn nack(&self, nack: &TransportLayerNack) {
        let history = lock(&self.0.history);
        if !self.active() || history.primary != Some(nack.media_ssrc) {
            return;
        }
        lock(&self.0.budget).nack();
        let mut queue = lock(&self.0.repairs);
        for pair in &nack.nacks {
            for seq in pair.into_iter() {
                if queue.1.len() >= 38400 {
                    break;
                }
                let Some(packet) = history.packets.get(&seq) else {
                    continue;
                };
                if queue.1.insert((nack.media_ssrc, seq)) {
                    queue.0.push(Repair {
                        keyframe: packet.keyframe,
                        first: packet.repairs == 0,
                        marker: packet.packet.header.marker,
                        serial: packet.serial,
                        ssrc: nack.media_ssrc,
                        seq,
                    });
                }
            }
        }
        self.0.wake.notify_one();
    }
    pub(crate) async fn repairs(&self) {
        let mut window = VecDeque::<(Instant, usize)>::new();
        let mut window_bytes = 0;
        loop {
            let wake = self.0.wake.notified();
            tokio::pin!(wake);
            wake.as_mut().enable();
            if !self.active() {
                return;
            }
            let pending = lock(&self.0.repairs).0.pop();
            let Some(repair) = pending else {
                tokio::select! {_=self.0.cancel.cancelled()=>return,_=&mut wake=>{}}
                continue;
            };
            let result = self.repair(&repair, &mut window, &mut window_bytes).await;
            lock(&self.0.repairs).1.remove(&(repair.ssrc, repair.seq));
            if let Err(error) = result {
                if self.active() {
                    tracing::debug!(%error,"host RTX write failed");
                }
            }
        }
    }
    async fn repair(
        &self,
        repair: &Repair,
        window: &mut VecDeque<(Instant, usize)>,
        window_bytes: &mut usize,
    ) -> Result<()> {
        if !self.active() {
            return Ok(());
        }
        let seq = repair.seq;
        let next = {
            let mut history = lock(&self.0.history);
            self.prune_history(&mut history);
            if history.primary != Some(repair.ssrc) {
                return Ok(());
            }
            let Some(bound) = history.rtx.clone() else {
                return Ok(());
            };
            let Some(stored) = history.packets.get_mut(&seq) else {
                return Ok(());
            };
            let rtt = self.0.rtt_us.load(Ordering::Relaxed);
            let deadline = stored.repair_deadline(Duration::from_micros(rtt));
            if stored.serial != repair.serial || Instant::now() >= deadline {
                return Ok(());
            }
            // Ignore a burst of duplicate NACKs, but allow the first retry
            // to beat a full high-RTT round trip if the repair itself was lost.
            // Subsequent attempts still use the full RTT and repair budget.
            let cooldown = if stored.repairs == 1 {
                (rtt.saturating_mul(3) / 4).clamp(10_000, 80_000)
            } else {
                rtt.max(10_000)
            };
            if stored
                .repair_at
                .is_some_and(|at| at.elapsed() < Duration::from_micros(cooldown))
            {
                return Ok(());
            }
            while window
                .front()
                .is_some_and(|(at, _)| at.elapsed() >= Duration::from_secs(1))
            {
                if let Some((_, bytes)) = window.pop_front() {
                    *window_bytes -= bytes;
                }
            }
            let bytes = stored.packet.marshal_size() + 2 + self.overhead();
            let Some(payload_type) = lock(&self.0.rtx_types)
                .get(&stored.packet.header.payload_type)
                .copied()
            else {
                return Ok(());
            };
            // Current UU RetransmissionRateLimit: ratio .7, 1000ms window.
            if !stored.keyframe
                && stored.repairs > 1
                && (*window_bytes + bytes) as u64 > self.0.repair_rate.load(Ordering::Acquire) / 8
            {
                return Ok(());
            }
            let Some(reservation) = lock(&self.0.budget).reserve_rtx(bytes, stored.repairs) else {
                return Ok(());
            };
            let serial = stored.serial;
            let epoch = stored.epoch;
            let mut packet = stored.packet.clone();
            let mut payload = Vec::with_capacity(packet.payload.len() + 2);
            payload.extend_from_slice(&seq.to_be_bytes());
            payload.extend_from_slice(&packet.payload);
            packet.payload = Bytes::from(payload);
            packet.header.ssrc = bound.info.ssrc;
            packet.header.payload_type = payload_type;
            packet.header.sequence_number = history.rtx_sequence;
            history.rtx_sequence = history.rtx_sequence.wrapping_add(1);
            (bound, packet, reservation, serial, epoch, deadline)
        };
        let mut reservation = Reserved {
            transport: self.clone(),
            id: next.2,
            actual: 0,
        };
        let Ok(result) = tokio::time::timeout_at(
            next.5.into(),
            self.write(&next.0.writer, &next.1, &format_attributes(next.4)),
        )
        .await
        else {
            return Ok(());
        };
        let bytes = result?;
        if bytes == 0 {
            return Ok(());
        }
        reservation.actual = bytes + self.network_overhead();
        if let Some(stored) = lock(&self.0.history)
            .packets
            .get_mut(&seq)
            .filter(|p| p.serial == next.3)
        {
            stored.repair_at = Some(Instant::now());
            stored.repairs = stored.repairs.saturating_add(1);
        }
        window.push_back((Instant::now(), reservation.actual));
        *window_bytes += reservation.actual;
        Ok(())
    }
}

#[test]
fn keyframe_tail_precedes_repeated_old_delta_repair() {
    let mut q = BinaryHeap::new();
    for (seq, keyframe, first, marker) in [
        (10, false, false, false),
        (12, true, true, true),
        (11, true, true, false),
        (13, false, true, true),
    ] {
        q.push(Repair {
            keyframe,
            first,
            marker,
            serial: seq as u64,
            ssrc: 10,
            seq,
        });
    }
    assert_eq!(
        std::iter::from_fn(|| q.pop())
            .map(|r| r.seq)
            .collect::<Vec<_>>(),
        [12, 11, 13, 10]
    );
}

#[cfg(test)]
fn test_transport(adaptive_playout: bool) -> Transport {
    // This in-memory handle has no account, store or network connection.
    let handle = super::Handle::default();
    handle.set_allowed(true);
    let request = handle.subscribe().borrow().clone().unwrap();
    Transport::new(
        handle.lease(&request),
        CancellationToken::new(),
        super::parameters::Bounds {
            reservation: 1_000_000,
            initial: 2_000_000,
            maximum: 4_000_000,
            probe: 4_000_000,
            expanded: 0,
        },
        Default::default(),
        super::peer::MediaExtensions {
            sparse_repeats: true,
            adaptive_playout,
            audio_red: adaptive_playout,
            video_headroom: adaptive_playout,
            ..Default::default()
        },
        Default::default(),
    )
}

#[test]
fn idle_display_lends_only_unused_wire_rate_until_the_first_new_picture() {
    for negotiated in [false, true] {
        let active = test_transport(negotiated);
        let quiet = active.fork(1);
        let mut b = lock(&active.0.allocations).bounds[&0];
        b.reservation = 300_000;
        active.configure(b);
        quiet.configure(b);
        lock(&active.0.controller).target = 4_000_000;
        let still = Duration::from_secs(2);
        lock(&quiet.0.budget).record(Kind::Media, 25_000);
        lock(&quiet.0.budget).record(Kind::Probe, 900_000);
        assert_eq!(
            quiet.picture_rate(false, Duration::from_millis(100)),
            2_000_000
        );
        assert_eq!(
            quiet.picture_rate(false, still),
            if negotiated { 400_000 } else { 2_000_000 }
        );
        assert_eq!(
            active.media_rate(),
            if negotiated { 3_600_000 } else { 2_000_000 }
        );
        assert_eq!(quiet.picture_rate(true, still), 2_000_000);
        assert_eq!(active.media_rate(), 2_000_000);
        quiet.picture_rate(false, still);
        active.route_changed(false);
        assert!(lock(&active.0.allocations).quiet.is_empty());
        quiet.pause();
        assert_eq!(
            active.media_rate(),
            lock(&active.0.controller).send_budget().min(b.maximum)
        );
    }
}

#[test]
fn expanded_video_uses_only_measured_capacity_after_headers() {
    let stream = test_transport(false);
    let nominal = 12_000_000;
    let mut bounds = lock(&stream.0.allocations).bounds[&0];
    bounds.maximum = nominal;
    bounds.expanded = 500_000_000;
    stream.configure(bounds);
    let payload = stream.payload_limit(48, 32);
    let rate = |target| {
        lock(&stream.0.controller).target = target;
        stream.media_rate()
    };
    assert_eq!(rate(3_000_000), 3_000_000);
    assert_eq!(rate(nominal), nominal);
    assert_eq!(rate(13_500_000), nominal);
    let available = rate(100_000_000);
    assert!(available > 90_000_000 && available < 100_000_000);
    assert!(
        u64::from(available) * stream.wire_size(48 + payload) as u64
            <= 100_000_000 * payload as u64
    );
    bounds.expanded = 0;
    stream.configure(bounds);
    assert_eq!(rate(100_000_000), nominal);
}

#[test]
fn text_refinement_never_raises_the_motion_rate_under_congestion() {
    let stream = test_transport(true);
    let rates = |ms| stream.capture_rates(60, false, Duration::from_millis(ms));
    assert_eq!(rates(0), (60, 30));
    let mut bounds = lock(&stream.0.allocations).bounds[&0];
    bounds.expanded = 100_000_000;
    stream.configure(bounds);
    assert_eq!(rates(0), (60, 30));
    lock(&stream.0.controller).target = 12_000_000;
    assert_eq!(rates(0), (60, 60));
    assert_eq!(rates(199), (60, 60));
    assert_eq!(rates(200), (60, 30));
    {
        let mut c = lock(&stream.0.controller);
        c.target = 4_000_000;
        let mut arrival = 0;
        for seq in 0..400 {
            arrival += if seq < 200 { 1000 } else { 3000 };
            c.delivery
                .observe(seq, seq * 1000, Some(arrival), 1000, arrival, 4_000_000);
        }
        assert!((2_000_000..3_000_000).contains(&c.send_budget()));
    }
    let (active, idle) = rates(0);
    assert!(active < 60 && idle <= 30);
}

#[test]
fn only_negotiated_low_latency_receivers_space_burst_decodes() {
    for supported in [false, true] {
        let stream = test_transport(supported);
        assert_eq!(&stream.playout_delay()[..], &[0, 0, 0]);
        lock(&stream.0.controller).loss = 0.03;
        assert_eq!(&stream.playout_delay()[..], &[0, 0, u8::from(supported)]);
        stream.fps(144);
        assert_eq!(&stream.playout_delay()[..], &[0, 0, 0]);
    }
}

#[test]
fn probe_debt_is_bounded_and_never_forgives_real_media() {
    let now = Instant::now();
    let mut pacer = Pacer {
        at: now,
        rate: 1_000_000.0,
        debt: 0.0,
        draining: false,
        group: 1,
    };
    for _ in 0..20 {
        pacer.probe(now, 1_000_000.0, 1000);
    }
    assert_eq!(pacer.debt, 4000.0);
    assert!(pacer.draining);
    pacer.debt = 9100.0;
    pacer.probe(now, 1_000_000.0, 1000);
    assert_eq!(pacer.debt, 9100.0);
}

#[test]
fn audio_repair_uses_spare_budget_only_on_a_negotiated_lossy_path() {
    let stream = test_transport(true);
    stream.network(true);
    let config = AudioConfig::negotiated("stereo=1;useinbandfec=1", None).unwrap();
    stream.audio_budget(Some(config));
    let base = stream.media_rate();
    {
        let mut c = lock(&stream.0.controller);
        c.delivery.last_feedback = Some(1_000_000);
        c.delivery.last_loss = Some(1_000_000);
    }
    stream.audio_budget(Some(config));
    assert!(!stream.audio_repair());
    stream.0.audio_red.store(true, Ordering::Release);
    stream.audio_budget(Some(config));
    assert!(stream.audio_repair());
    assert_eq!(stream.audio_rate(config), 128_000);
    assert_eq!(base - stream.media_rate(), 130_000);
    lock(&stream.0.controller).target = 600_000;
    stream.audio_budget(Some(config));
    assert!(!stream.audio_repair());
    {
        let mut c = lock(&stream.0.controller);
        c.target = 2_000_000;
        c.delivery.last_feedback = Some(0);
    }
    stream.audio_budget(Some(config));
    assert!(!stream.audio_repair());
    stream.negotiate_audio(&[]);
    assert!(!stream.audio_red());
}

#[tokio::test]
async fn audio_bypasses_video_and_pays_for_headers_once() {
    struct Encrypted;
    #[async_trait]
    impl RTPWriter for Encrypted {
        async fn write(&self, packet: &Packet, _: &Attributes) -> Result<usize> {
            Ok(packet.marshal_size() + 16)
        }
    }
    let stream = test_transport(true);
    stream.network(true);
    let pending = stream.ticket(1, 1000);
    let writer = AudioWriter {
        parent: Arc::new(Encrypted),
        transport: stream.clone(),
        tcc: 3,
    };
    let mut packet = Packet::default();
    packet.payload = Bytes::from(vec![0; 320]);
    let size = writer.write(&packet, &Attributes::new()).await.unwrap();
    assert!(pending.first());
    assert_eq!(stream.0.pacer.lock().await.debt, (size + 28) as f64);
    let config = AudioConfig::negotiated("stereo=1", Some(20)).unwrap();
    stream.audio_budget(Some(config));
    let reserved = lock(&stream.0.allocations).bounds[&usize::MAX].maximum;
    assert_eq!(reserved, (size as u32 + 28) * 8 * 50);
    assert_eq!(stream.audio_rate(config), 128_000);
    stream.audio_budget(None);
    assert!(!lock(&stream.0.allocations).bounds.contains_key(&usize::MAX));
}

#[tokio::test]
async fn pacer_wakes_competitors_and_releases_cancelled_tickets() {
    let stream = test_transport(false);
    let second = stream.fork(1);
    let revision = stream.negotiation();
    second.renegotiated();
    assert_ne!(stream.negotiation(), revision);
    assert!(second.sparse_repeats());

    let before = stream.media_rate();
    let queued = stream.queued_frame(100_000);
    assert_ne!(before, 0);
    assert_eq!(stream.media_rate(), before);
    drop(queued);
    let media = stream.ticket(2, 0);
    let next = second.ticket(2, 0);
    assert!(media.first() && !next.first());
    let preempted = stream.0.feedback_wake.notified();
    let repair = second.ticket(1, 256);
    // The notification can arrive between the state check and first poll.
    tokio::time::timeout(Duration::from_secs(1), preempted)
        .await
        .unwrap();
    assert!(repair.first() && !media.first());
    assert_eq!(stream.0.queued.load(Ordering::Relaxed), 256);
    let resumed = stream.0.feedback_wake.notified();
    drop(repair);
    tokio::time::timeout(Duration::from_secs(1), resumed)
        .await
        .unwrap();
    assert!(media.first() && !next.first());
    assert_eq!(stream.0.queued.load(Ordering::Relaxed), 0);
    drop(media);
    assert!(next.first());
    drop(next);
    assert!(lock(&stream.0.waiting).is_empty());
}

struct Ticket {
    transport: Transport,
    key: (u8, u64),
}
impl Ticket {
    fn first(&self) -> bool {
        lock(&self.transport.0.waiting)
            .first_key_value()
            .is_some_and(|(key, _)| *key == self.key)
    }
}
impl Drop for Ticket {
    fn drop(&mut self) {
        let mut waiting = lock(&self.transport.0.waiting);
        if let Some(extra) = waiting.remove(&self.key)
            && extra != 0
        {
            self.transport.0.queued.fetch_sub(extra, Ordering::Relaxed);
        }
        if !waiting.is_empty() {
            drop(waiting);
            self.transport.0.feedback_wake.notify_waiters();
        }
    }
}
pub(crate) struct QueuedFrame {
    transport: Transport,
    remaining: u64,
}
impl QueuedFrame {
    pub(crate) fn sent(&mut self, bytes: usize) {
        let bytes = (bytes as u64).min(self.remaining);
        self.remaining -= bytes;
        self.transport.0.queued.fetch_sub(bytes, Ordering::Relaxed);
    }
}
impl Drop for QueuedFrame {
    fn drop(&mut self) {
        self.transport
            .0
            .queued
            .fetch_sub(self.remaining, Ordering::Relaxed);
    }
}
struct Reserved {
    transport: Transport,
    id: u64,
    actual: usize,
}
impl Drop for Reserved {
    fn drop(&mut self) {
        lock(&self.transport.0.budget).finish(self.id, self.actual);
    }
}
impl InterceptorBuilder for Transport {
    fn build(&self, _: &str) -> Result<Arc<dyn Interceptor + Send + Sync>> {
        Ok(Arc::new(self.clone()))
    }
}
struct MediaWriter {
    parent: Writer,
    transport: Transport,
}
struct FeedbackReader {
    parent: Arc<dyn RTCPReader + Send + Sync>,
    transport: Transport,
}
#[async_trait]
impl RTCPReader for FeedbackReader {
    async fn read(
        &self,
        buf: &mut [u8],
        attributes: &Attributes,
    ) -> Result<(
        Vec<Box<dyn webrtc::rtcp::packet::Packet + Send + Sync>>,
        Attributes,
    )> {
        let (packets, attributes) = self.parent.read(buf, attributes).await?;
        for packet in &packets {
            if let Some(feedback) = packet.as_any().downcast_ref::<TransportLayerCc>() {
                self.transport.feedback(feedback);
            }
        }
        Ok((packets, attributes))
    }
}
#[async_trait]
impl RTPWriter for MediaWriter {
    async fn write(&self, packet: &Packet, attributes: &Attributes) -> Result<usize> {
        let size = self
            .transport
            .write(&self.parent, packet, attributes)
            .await?;
        Ok(size)
    }
}
#[async_trait]
impl Interceptor for Transport {
    async fn bind_rtcp_reader(
        &self,
        reader: Arc<dyn RTCPReader + Send + Sync>,
    ) -> Arc<dyn RTCPReader + Send + Sync> {
        Arc::new(FeedbackReader {
            parent: reader,
            transport: self.clone(),
        })
    }
    async fn bind_rtcp_writer(
        &self,
        writer: Arc<dyn RTCPWriter + Send + Sync>,
    ) -> Arc<dyn RTCPWriter + Send + Sync> {
        writer
    }
    async fn bind_local_stream(&self, info: &StreamInfo, writer: Writer) -> Writer {
        if info.mime_type.eq_ignore_ascii_case("audio/opus") {
            let tcc = info.rtp_header_extensions.iter().find(|e|e.uri == "http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01")
                .map_or(0,|e|if (1..=255).contains(&e.id) { e.id as u8 } else { 0 });
            return Arc::new(AudioWriter {
                parent: writer,
                transport: self.clone(),
                tcc,
            });
        }
        if let Some(stream) = self.for_stream(info) {
            return stream.bind_stream(info, writer).await;
        }
        writer
    }
    async fn unbind_local_stream(&self, info: &StreamInfo) {
        if let Some(stream) = self.for_stream(info) {
            stream.unbind_stream(info);
        }
    }
    async fn bind_remote_stream(
        &self,
        _: &StreamInfo,
        reader: Arc<dyn RTPReader + Send + Sync>,
    ) -> Arc<dyn RTPReader + Send + Sync> {
        reader
    }
    async fn unbind_remote_stream(&self, _: &StreamInfo) {}
    async fn close(&self) -> Result<()> {
        self.0.closed.store(true, Ordering::Release);
        self.0.cancel.cancel();
        for stream in self.streams() {
            stream.clear_stream();
        }
        Ok(())
    }
}
impl Transport {
    async fn bind_stream(&self, info: &StreamInfo, writer: Writer) -> Writer {
        for ext in &info.rtp_header_extensions {
            let index = match ext.uri.as_str() {
                "http://www.webrtc.org/experiments/rtp-hdrext/abs-send-time" => 0,
                "http://www.webrtc.org/experiments/rtp-hdrext/video-timing" => 1,
                "http://www.webrtc.org/experiments/rtp-hdrext/video-frame-sending-delay" => 2,
                "urn:ietf:params:rtp-hdrext:toffset" => 3,
                _ => continue,
            };
            if (1..=255).contains(&ext.id) {
                lock(&self.0.timing_ids)[index] = ext.id as u8;
            }
        }
        if let Some(extension) = info.rtp_header_extensions.iter().find(|e| {
            e.uri == "http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01"
        }) {
            if (1..=255).contains(&extension.id) {
                self.0.tcc_id.store(extension.id as u64, Ordering::Relaxed);
            }
        }
        if info.mime_type.eq_ignore_ascii_case("video/rs-fec-cm256")
            && info.associated_stream.is_some()
        {
            lock(&self.0.history).fec = Some(Bound {
                info: Arc::new(info.clone()),
                writer: writer.clone(),
            });
            *lock(&self.0.fec) = Some(super::fec::Sender::new(info));
            return writer;
        }
        if info.mime_type.eq_ignore_ascii_case("video/rtx") {
            if info.associated_stream.is_some() {
                lock(&self.0.history).rtx = Some(Bound {
                    info: Arc::new(info.clone()),
                    writer: writer.clone(),
                });
            }
            return writer;
        }
        if super::format::Codec::from_mime(&info.mime_type).is_some() {
            lock(&self.0.history).primary = Some(info.ssrc);
            return Arc::new(MediaWriter {
                parent: writer,
                transport: self.clone(),
            });
        }
        writer
    }
    fn unbind_stream(&self, info: &StreamInfo) {
        let mut history = lock(&self.0.history);
        if history.primary == Some(info.ssrc) {
            history.primary = None;
            history.packets.clear();
            history.order.clear();
            history.bytes = 0;
        }
        if history
            .rtx
            .as_ref()
            .is_some_and(|bound| bound.info.ssrc == info.ssrc)
        {
            history.rtx = None;
        }
        if history
            .fec
            .as_ref()
            .is_some_and(|bound| bound.info.ssrc == info.ssrc)
        {
            history.fec = None;
            drop(history);
            *lock(&self.0.fec) = None;
            lock(&self.0.fec_blocks).clear();
        }
    }
    fn clear_stream(&self) {
        lock(&self.0.automatic).remove(self.0.index);
        lock(&self.0.budget).reset(false);
        lock(&self.0.fec_blocks).clear();
        *lock(&self.0.fec) = None;
        let mut history = lock(&self.0.history);
        history.rtx = None;
        history.fec = None;
        history.primary = None;
        history.packets.clear();
        history.order.clear();
        history.bytes = 0;
    }
}

// Audio shares the transport estimate/TWCC sequence space, but bypasses the video
// frame pacer and RTX/FEC history. Its fixed allocation is reserved above.
struct AudioWriter {
    parent: Writer,
    transport: Transport,
    tcc: u8,
}
#[async_trait]
impl RTPWriter for AudioWriter {
    async fn write(&self, packet: &Packet, attributes: &Attributes) -> Result<usize> {
        let shared = &self.transport.0;
        if shared.cancel.is_cancelled()
            || !shared.lease.requested()
            || !shared.network.load(Ordering::Acquire)
        {
            return Ok(0);
        }
        let _priority = self.transport.ticket(0, 0);
        let _egress = tokio::select! { _=shared.cancel.cancelled()=>return Err(Error::ErrIoEOF), guard=shared.egress.lock()=>guard };
        if !shared.network.load(Ordering::Acquire) || !shared.lease.requested() {
            return Ok(0);
        }
        let mut packet = packet.clone();
        if let Some(&primary_len) = attributes.get(&red::ATTRIBUTE) {
            if self.transport.audio_red()
                && packet.header.payload_type == red::OPUS
                && packet.marshal_size() + 8 <= PACKET_LIMIT
            {
                packet.header.payload_type = red::PT;
            } else {
                packet.payload = packet
                    .payload
                    .slice(packet.payload.len().saturating_sub(primary_len)..);
            }
        }
        let seq = if self.tcc != 0 {
            let seq = lock(&shared.controller).next_sequence();
            packet.header.set_extension(
                self.tcc,
                Bytes::copy_from_slice(&(seq as u16).to_be_bytes()),
            )?;
            Some(seq)
        } else {
            None
        };
        let size = tokio::select! { _=shared.cancel.cancelled()=>return Err(Error::ErrIoEOF), result=self.parent.write(&packet,attributes)=>result? };
        if size > 0 {
            // The SRTP writer returns the encrypted length. Audio goes first,
            // but video must repay its share of the same wire budget.
            let wire = size + self.transport.network_overhead();
            shared
                .audio_header
                .store(packet.header.marshal_size() as u64, Ordering::Relaxed);
            let rate = {
                let mut controller = lock(&shared.controller);
                if let Some(seq) = seq {
                    controller.sent(seq, wire, PacedPacketInfo::default(), None, true);
                }
                controller.pacing_limits().0
            };
            let mut pacer = shared.pacer.lock().await;
            pacer.advance(Instant::now(), rate);
            pacer.debt += wire as f64;
        }
        Ok(size)
    }
}
