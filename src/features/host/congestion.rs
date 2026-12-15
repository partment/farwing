//! Sender transport feedback -> GoogCC. Times are taken at actual packet egress.
pub(super) mod delivery;
use goog_cc::{
    AlrDetectorConfig, GoogCcConfig, GoogCcNetworkController,
    experiments::FieldTrials,
    network_control::{NetworkControllerConfig, NetworkControllerInterface},
    transport::*,
    units::{DataRate, DataSize, TimeDelta, Timestamp},
};
use std::{
    collections::{BTreeMap, VecDeque},
    time::Instant,
};
use webrtc::rtcp::transport_feedbacks::transport_layer_cc::{
    PacketStatusChunk, SymbolTypeTcc, TransportLayerCc,
};

/// Configure the effective GoogCC parameters for the verified UU sender path.
fn field_trials() -> FieldTrials {
    let mut field_trials = FieldTrials::default();
    // T541A30 defaults robust estimator OFF in this UU SDK.
    field_trials.robust_throughput_estimator_settings.enabled = false;
    field_trials.rapid_recovery_experiment = true;
    field_trials.no_bitrate_increase_in_alr = false;
    // UU 4.41.2.2602: T53D277 parses screenshare 85/95/-60 into the
    // detector ratios consumed by T53D536/T53D61A. This Rust port reads
    // alr_detector_parameters directly; alr_experiment_settings is unused.
    field_trials.alr_detector_parameters = AlrDetectorConfig {
        bandwidth_usage_ratio: 0.85,
        start_budget_level_ratio: 0.95,
        stop_budget_level_ratio: -0.60,
    };
    field_trials.probing_configuration.probe_max_allocation = true;
    field_trials.min_alloc_as_lower_bound = false;
    field_trials.ignore_probes_lower_than_network_state_estimate = false;
    field_trials.limit_probes_lower_than_throughput_estimate = false;
    field_trials.safe_reset_on_route_change.enabled = false;
    field_trials.loss_based_control.enabled = false;
    field_trials.loss_based_bwe_v2.enabled = false;
    // Not part of the UU SDK. A desktop stream is application limited almost
    // all the time, so a path stall would cut the estimate to 0.85 x a few
    // hundred kbps, which is the floor. Back off from the estimate instead.
    field_trials.alr_limited_backoff = true;
    field_trials.ignore_unsaturated_probe_drops = true;
    // Not part of the UU SDK. A rising delay must not cost bandwidth: the
    // delay-based estimate only goes up, and the congestion window, which
    // pushed the encoder rate down and dropped frames as the RTT grew, is off.
    // Loss and the 3 s RTT backoff still lower the rate.
    field_trials.delay_based_increase_only = true;
    field_trials.congestion_window.queue_size_ms = 0;
    field_trials
}

pub(crate) struct Controller {
    core: GoogCcNetworkController,
    origin: Instant,
    maximum: u32,
    bounds: super::parameters::Bounds,
    video_configured: bool,
    lan_starting: bool,
    sequence: i64,
    history: BTreeMap<i64, Tracked>,
    flight: usize,
    reference: Option<i64>,
    remote_offset: Option<i64>,
    available: bool,
    generation: u64,
    route_at: Timestamp,
    pub target: u32,
    pub pacing: u32,
    pub loss: f64,
    pub rtt: TimeDelta,
    pub probes: VecDeque<ProbeClusterConfig>,
    pressure: Pressure,
    burst: super::burst::Burst,
    pub(super) delivery: delivery::Delivery,
    pub feedback_count: u64,
}
struct Tracked {
    packet: SentPacket,
    reported: Option<bool>,
    burst: Option<u64>,
}

impl Controller {
    pub fn new(bounds: super::parameters::Bounds) -> Self {
        let maximum = bounds.network_maximum();
        let field_trials = field_trials();
        let at = Timestamp::from_micros(1_000_000);
        // ALR 判定阈值只有 alr_detector_parameters 会被读到，打出来免得再有人
        // 以为 field_trials 里那组 screenshare 参数有效。
        tracing::info!(
            maximum_bps = maximum,
            startup_bps = bounds.initial,
            alr_usage_ratio = field_trials.alr_detector_parameters.bandwidth_usage_ratio,
            alr_start_ratio = field_trials
                .alr_detector_parameters
                .start_budget_level_ratio,
            alr_stop_ratio = field_trials.alr_detector_parameters.stop_budget_level_ratio,
            alr_interval_ms = field_trials.probing_configuration.alr_interval.ms(),
            alr_scale = field_trials.probing_configuration.alr_scale,
            "host congestion controller created"
        );
        let core = GoogCcNetworkController::new(
            NetworkControllerConfig {
                field_trials,
                constraints: constraints(at, maximum, Some(bounds.initial)),
                stream_based_config: StreamsConfig {
                    at_time: at,
                    pacing_factor: Some(1.6),
                    requests_alr_probing: Some(true),
                    max_total_allocated_bitrate: Some(DataRate::from_bits_per_sec(maximum.into())),
                    min_total_allocated_bitrate: Some(DataRate::from_bits_per_sec(
                        bounds.reservation.into(),
                    )),
                    ..Default::default()
                },
            },
            GoogCcConfig {
                feedback_only: true,
            },
        );
        let mut controller = Self {
            core,
            origin: Instant::now(),
            maximum,
            bounds,
            video_configured: bounds.maximum > 0,
            lan_starting: false,
            sequence: rand::random::<u16>().into(),
            history: BTreeMap::new(),
            flight: 0,
            reference: None,
            remote_offset: None,
            available: false,
            generation: 0,
            route_at: at,
            target: bounds.initial,
            pacing: bounds.initial.saturating_mul(16) / 10,
            loss: 0.0,
            rtt: TimeDelta::from_millis(50),
            probes: VecDeque::new(),
            pressure: Pressure::default(),
            burst: super::burst::Burst::default(),
            delivery: delivery::Delivery::default(),
            feedback_count: 0,
        };
        // Apply the initial constraints before any capture or ICE callback can replace them.
        controller.tick(0);
        controller
    }
    fn now(&self) -> Timestamp {
        Timestamp::from_micros(
            1_000_000
                + self
                    .origin
                    .elapsed()
                    .as_micros()
                    .min(i64::MAX as u128 - 1_000_000) as i64,
        )
    }
    fn apply(&mut self, update: NetworkControlUpdate) {
        if let Some(rate) = update.target_rate {
            let previous = self.target;
            self.target = rate.target_rate.bps_or(0).clamp(0, self.maximum as i64) as u32;
            self.loss = f64::from(rate.network_estimate.loss_rate_ratio).clamp(0.0, 1.0);
            if rate.network_estimate.round_trip_time.is_finite() {
                self.rtt = rate.network_estimate.round_trip_time;
            }
            if self.target != previous {
                // ALR 状态和「限制估计值的原因」决定这次探测能不能发出去：探测被
                // 静默抑制时（probe_controller.rs:576 里 DelayBasedLimitedDelay-
                // Increased），只有这两项能说明为什么。
                let (alr, cause) = self.core.probing_state();
                tracing::debug!(
                    target_bps = self.target,
                    previous_bps = previous,
                    bounded_target_bps = self.core.bounded_target_rate().bps_or(0),
                    alr,
                    cause = ?cause,
                    delay_state = ?self.core.delay_state(),
                    loss = self.loss,
                    rtt_ms = self.rtt.ms(),
                    "host bandwidth estimate changed"
                );
            }
            if previous >= 600_000 && self.target < previous / 2 {
                tracing::info!(
                    previous_bps = previous,
                    target_bps = self.target,
                    bounded_target_bps = self.core.bounded_target_rate().bps_or(0),
                    loss = self.loss,
                    rtt_ms = self.rtt.ms(),
                    delay_overuse = self.delay_overuse(),
                    link_pressure = self.link_pressure(),
                    "host bandwidth estimate dropped"
                );
            }
        }
        if let Some(pacer) = update.pacer_config {
            self.pacing = pacer
                .data_rate()
                .bps_or(self.maximum as i64)
                .clamp(1, u32::MAX as i64) as u32;
        }
        self.probes.extend(update.probe_cluster_configs);
    }
    pub fn network(&mut self, available: bool) {
        if self.available == available {
            return;
        }
        self.available = available;
        self.generation = self.generation.wrapping_add(1);
        let update = self.core.on_network_availability(NetworkAvailability {
            at_time: self.now(),
            network_available: available,
        });
        self.apply(update);
        if !available {
            self.probes.clear();
            self.delivery = delivery::Delivery::default();
        }
    }
    pub fn route_changed(&mut self, udp_lan: bool) {
        self.generation = self.generation.wrapping_add(1);
        self.route_at = self.now();
        self.lan_starting = udp_lan;
        let startup = self.bounds.startup_rate(udp_lan);
        let update = self.core.on_network_route_change(NetworkRouteChange {
            at_time: self.route_at,
            constraints: constraints(self.route_at, self.maximum, Some(startup)),
        });
        self.history.clear();
        self.flight = 0;
        self.reference = None;
        self.remote_offset = None;
        self.pressure = Pressure::default();
        self.burst = super::burst::Burst::default();
        self.delivery = delivery::Delivery::default();
        self.probes.clear();
        self.apply(update);
    }
    pub fn video_queued(&mut self) {
        self.lan_starting = false;
    }
    pub fn configure(&mut self, bounds: super::parameters::Bounds, video: bool) {
        // A CaptureSetting can raise the effective LAN cap before the first frame.
        // Once video is queued, further settings only update the estimator's limits.
        let startup = bounds.startup_rate(self.lan_starting);
        let raises_lan_startup =
            self.lan_starting && startup > self.bounds.startup_rate(true).max(self.target);
        let start = (video && (!self.video_configured || raises_lan_startup)).then_some(startup);
        self.video_configured |= video;
        if bounds == self.bounds && start.is_none() {
            return;
        }
        let maximum = bounds.network_maximum();
        self.maximum = maximum;
        self.bounds = bounds;
        let update = self
            .core
            .on_target_rate_constraints(constraints(self.now(), maximum, start));
        self.apply(update);
        let update = self.core.on_streams_config(StreamsConfig {
            at_time: self.now(),
            max_total_allocated_bitrate: Some(DataRate::from_bits_per_sec(maximum.into())),
            min_total_allocated_bitrate: Some(DataRate::from_bits_per_sec(
                bounds.reservation.into(),
            )),
            ..Default::default()
        });
        self.apply(update);
    }
    pub fn estimates(&self) -> (u32, u32, f64, u64) {
        (
            self.target,
            self.core
                .bounded_target_rate()
                .bps_or(0)
                .clamp(0, self.maximum as i64) as u32,
            self.loss,
            self.generation,
        )
    }
    pub fn next_sequence(&mut self) -> i64 {
        let seq = self.sequence;
        self.sequence += 1;
        seq
    }
    pub fn sent(
        &mut self,
        sequence: i64,
        bytes: usize,
        pacing: PacedPacketInfo,
        burst: Option<u64>,
        audio: bool,
    ) {
        let now = self.now();
        if let Some(group) = burst {
            self.burst.sent(group, sequence, bytes, now.us());
        }
        let sent = SentPacket {
            audio,
            send_time: now,
            size: DataSize::from_bytes(bytes as i64),
            pacing_info: pacing,
            sequence_number: sequence,
            data_in_flight: DataSize::from_bytes(self.flight as i64),
            ..Default::default()
        };
        self.flight = self.flight.saturating_add(bytes);
        self.history.insert(
            sequence,
            Tracked {
                packet: sent,
                reported: None,
                burst,
            },
        );
        while self.history.first_key_value().is_some_and(|(_, p)| {
            self.history.len() > 32768 || (now - p.packet.send_time) > TimeDelta::from_seconds(10)
        }) {
            if let Some((_, old)) = self.history.pop_first() {
                if old.reported.is_none() {
                    self.flight = self.flight.saturating_sub(old.packet.size.bytes() as usize);
                }
            }
        }
        let update = self.core.on_sent_packet(sent);
        self.apply(update);
    }
    pub fn tick(&mut self, queued_bytes: usize) {
        self.burst.tick(self.now().us(), self.rtt.us().max(0));
        let update = self.core.on_process_interval(ProcessInterval {
            at_time: self.now(),
            pacer_queue: Some(DataSize::from_bytes(queued_bytes as i64)),
        });
        self.apply(update);
    }
    // Use the same delivery signals for frame pacing, capture and bulk transfers.
    pub(super) fn impaired(&self) -> bool {
        self.burst_loss()
            || self.feedback_stalled()
            || self.send_budget() < self.target
            || self.link_pressure()
    }

    /// New frames and cached repeats respectively. The encoder's configured
    /// rate stays stable when congestion comes and goes.
    pub(super) fn capture_rates(&self, fps: u32, background: bool) -> (u32, u32) {
        use super::parameters::{capture_fps, smooth_fps_floor};
        if self.impaired() {
            let requested = if background { fps.min(10) } else { fps };
            let active = capture_fps(requested, self.target, self.send_budget());
            return (active, active.min(30));
        }
        // The background encoder already runs at the floor for its screen.
        let idle = if background {
            fps
        } else {
            smooth_fps_floor(fps)
        };
        (fps, idle)
    }
    // Bytes per second and bytes per burst. Queue age cannot create bandwidth.
    pub fn pacing_limits(&self) -> (f64, f64) {
        let budget = self.send_budget();
        let impaired = self.impaired();
        let rate = if impaired {
            f64::from(budget.max(120_000)) * 1.10 / 8.0
        } else {
            f64::from(self.pacing.max(300_000)) / 8.0
        };
        let burst = (rate * if impaired { 0.004 } else { 0.008 }).min(self.burst.bytes as f64);
        (rate, burst)
    }
    pub fn delay_overuse(&self) -> bool {
        self.core.delay_state() == BandwidthUsage::Overusing
    }
    pub fn burst_loss(&self) -> bool {
        self.delivery.burst(self.now().us())
    }
    pub fn random_loss(&self) -> bool {
        self.pressure.random_loss
            && self
                .pressure
                .end
                .is_some_and(|end| self.now().us() - end * 100_000 < 1_000_000)
            && !self.burst_loss()
            && !self.feedback_stalled()
            && !self.delay_overuse()
            && self.send_budget() == self.target
    }
    pub fn send_budget(&self) -> u32 {
        self.delivery.rate(self.target)
    }
    pub fn feedback_stalled(&self) -> bool {
        self.flight > 12_000
            && self
                .delivery
                .last_feedback
                .is_some_and(|at| self.now().us() - at > (3 * self.rtt.us()).max(300_000))
    }
    pub fn probe_is_current(&self, cluster: &ProbeClusterConfig) -> bool {
        self.available
            && !self.burst_loss()
            && !self.feedback_stalled()
            && self.send_budget() == self.target
            && cluster.at_time >= self.route_at
            && self.now() - cluster.at_time <= TimeDelta::from_seconds(5)
    }
    pub fn link_pressure(&self) -> bool {
        self.pressure.state == 2
    }
    pub fn feedback(&mut self, feedback: &TransportLayerCc) {
        if feedback.packet_status_count == 0 {
            return;
        }
        let now = self.now();
        let mut statuses = Vec::with_capacity(feedback.packet_status_count as usize);
        for chunk in &feedback.packet_chunks {
            let remaining = feedback.packet_status_count as usize - statuses.len();
            match chunk {
                PacketStatusChunk::RunLengthChunk(c) => statuses.extend(std::iter::repeat_n(
                    c.packet_status_symbol,
                    remaining.min(c.run_length as usize),
                )),
                PacketStatusChunk::StatusVectorChunk(c) => {
                    statuses.extend(c.symbol_list.iter().copied().take(remaining))
                }
            }
            if statuses.len() == feedback.packet_status_count as usize {
                break;
            }
        }
        if statuses.len() != feedback.packet_status_count as usize {
            return;
        }
        let delta_count = statuses
            .iter()
            .filter(|s| {
                matches!(
                    s,
                    SymbolTypeTcc::PacketReceivedSmallDelta
                        | SymbolTypeTcc::PacketReceivedLargeDelta
                )
            })
            .count();
        if delta_count != feedback.recv_deltas.len() {
            return;
        }
        let reference = unwrap(
            feedback.reference_time as i64,
            24,
            self.reference.unwrap_or(feedback.reference_time as i64),
        );
        self.reference = Some(reference);
        let delta_sum: i64 = feedback.recv_deltas.iter().map(|d| d.delta).sum();
        let offset = *self
            .remote_offset
            .get_or_insert(now.us() - reference * 64_000 - delta_sum);
        let mut received_at = reference * 64_000 + offset;
        let base = unwrap(feedback.base_sequence_number.into(), 16, self.sequence - 1);
        let mut deltas = feedback.recv_deltas.iter();
        let mut packets = Vec::new();
        for (index, status) in statuses.into_iter().enumerate() {
            let received = status != SymbolTypeTcc::PacketNotReceived;
            if matches!(
                status,
                SymbolTypeTcc::PacketReceivedSmallDelta | SymbolTypeTcc::PacketReceivedLargeDelta
            ) {
                received_at += deltas.next().expect("validated TWCC delta count").delta;
            }
            let Some(stored) = self.history.get_mut(&(base + index as i64)) else {
                continue;
            };
            if stored.reported == Some(true) || stored.reported == Some(received) {
                continue;
            }
            if stored.reported.is_none() {
                self.flight = self
                    .flight
                    .saturating_sub(stored.packet.size.bytes() as usize);
            }
            stored.reported = Some(received);
            if let Some(group) = stored.burst {
                self.burst
                    .feedback(group, stored.packet.sequence_number, received, now.us());
            }
            if status == SymbolTypeTcc::PacketReceivedWithoutDelta {
                continue;
            }
            if stored.packet.pacing_info.probe_cluster_id == PacedPacketInfo::NOT_APROBE {
                self.delivery.observe(
                    stored.packet.sequence_number,
                    stored.packet.send_time.us(),
                    received.then_some(received_at),
                    stored.packet.size.bytes() as u64,
                    now.us(),
                    self.target,
                );
            }
            packets.push(PacketResult {
                sent_packet: stored.packet,
                receive_time: if received {
                    Timestamp::from_micros(received_at)
                } else {
                    Timestamp::plus_infinity()
                },
                ..Default::default()
            });
        }
        if packets.is_empty() {
            return;
        }
        self.feedback_count = self.feedback_count.saturating_add(1);
        packets.sort_by_key(|p| p.sent_packet.send_time);
        self.pressure.update(&packets);
        self.core.set_random_loss_no_backoff(self.random_loss());
        let update = self
            .core
            .on_transport_packets_feedback(TransportPacketsFeedback {
                feedback_time: now,
                data_in_flight: DataSize::from_bytes(self.flight as i64),
                packet_feedbacks: packets,
                sendless_arrival_times: Vec::new(),
            });
        self.apply(update);
    }
}
fn constraints(at_time: Timestamp, maximum: u32, start: Option<u32>) -> TargetRateConstraints {
    TargetRateConstraints {
        at_time,
        // UU product field trial PcFactoryDefaultBitrates/min:300 (kbps).
        min_data_rate: Some(DataRate::from_bits_per_sec(
            super::parameters::NETWORK_FLOOR.min(maximum).into(),
        )),
        max_data_rate: Some(DataRate::from_bits_per_sec(maximum.into())),
        starting_rate: start.map(|v| DataRate::from_bits_per_sec(v.into())),
    }
}
fn unwrap(value: i64, bits: u32, reference: i64) -> i64 {
    let modulus = 1i64 << bits;
    let mut extended = (reference & !(modulus - 1)) | value;
    if extended - reference > modulus / 2 {
        extended -= modulus;
    }
    if reference - extended > modulus / 2 {
        extended += modulus;
    }
    extended
}

#[derive(Default)]
struct Pressure {
    end: Option<i64>,
    groups: BTreeMap<i64, BTreeMap<i64, bool>>,
    state: u8,
    candidate: Option<i64>,
    confirmations: u32,
    last_pressure: Option<i64>,
    clear_at: Option<i64>,
    clear_count: u32,
    random_loss: bool,
}
impl Pressure {
    fn update(&mut self, packets: &[PacketResult]) {
        let previous = self.end;
        for packet in packets.iter().filter(|p| !p.sent_packet.audio) {
            let group = packet.sent_packet.send_time.us() / 100_000;
            if self.end.is_some_and(|end| group - end >= 100) {
                *self = Self::default();
            }
            self.end = Some(self.end.map_or(group, |end| end.max(group)));
            if self.end.is_some_and(|end| group < end - 20) {
                continue;
            }
            let received = self
                .groups
                .entry(group)
                .or_default()
                .entry(packet.sent_packet.sequence_number)
                .or_insert(false);
            *received |= packet.is_received();
        }
        let Some(end) = self.end else { return };
        while self
            .groups
            .first_key_value()
            .is_some_and(|(&group, _)| group < end - 20)
        {
            self.groups.pop_first();
        }
        if previous == Some(end) {
            return;
        }
        let now = end * 100_000;
        let valid: Vec<(u32, u32)> = self
            .groups
            .range(end - 20..end)
            .filter(|(_, packets)| packets.len() >= 10)
            .map(|(_, packets)| {
                (
                    packets.len() as u32,
                    packets.values().filter(|&&received| !received).count() as u32,
                )
            })
            .collect();
        let total: u32 = valid.iter().map(|(s, _)| *s).sum();
        let mut correlation = None;
        let mut loss = 0.0;
        if valid.len() >= 14 && total >= 200 {
            let n = valid.len() as f64;
            let sent_mean = total as f64 / n;
            loss = valid
                .iter()
                .map(|(s, l)| *l as f64 / *s as f64)
                .sum::<f64>()
                / n;
            let (mut xx, mut yy, mut xy) = (0.0, 0.0, 0.0);
            for (sent, lost) in &valid {
                let x = *sent as f64 - sent_mean;
                let y = *lost as f64 / *sent as f64 - loss;
                xx += x * x;
                yy += y * y;
                xy += x * y;
            }
            if xx / n / (sent_mean * sent_mean) >= 0.01
                && yy / n >= 0.000001
                && xx > 0.0
                && yy > 0.0
            {
                correlation = Some(xy / (xx * yy).sqrt());
            }
        }
        let low_loss = valid.len() >= 20 && loss < 0.03;
        let over = !low_loss && correlation.is_some_and(|r| r > 0.6);
        match self.state {
            0 if over => {
                self.state = 1;
                self.candidate = Some(now);
                self.confirmations = 1;
            }
            1 if over => {
                self.confirmations += 1;
                if self.confirmations >= 6 || self.candidate.is_some_and(|at| now - at >= 1_000_000)
                {
                    self.state = 2;
                    self.last_pressure = Some(now);
                    self.clear_at = None;
                    self.clear_count = 0;
                }
            }
            1 => {
                self.confirmations = 0;
                if low_loss || self.candidate.is_some_and(|at| now - at >= 1_000_000) {
                    self.state = 0;
                    self.candidate = None;
                }
            }
            2 => {
                if low_loss {
                    let at = *self.clear_at.get_or_insert(now);
                    self.clear_count += 1;
                    if self.clear_count >= 8 || now - at >= 800_000 {
                        self.state = 0;
                    }
                } else {
                    self.clear_at = None;
                    self.clear_count = 0;
                    if correlation.is_some_and(|r| r > 0.5) {
                        self.last_pressure = Some(now);
                    }
                }
                if self.last_pressure.is_some_and(|at| now - at >= 3_000_000) {
                    self.state = 0;
                }
            }
            _ => {}
        }
        self.random_loss = self.state != 2 && loss >= 0.03 && correlation.is_some_and(|r| r < 0.6);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::host::{allocation, parameters::Bounds};

    #[test]
    fn random_loss_needs_fresh_feedback_and_stops_during_bursts() {
        let mut c = Controller::new(Bounds {
            reservation: 300_000,
            maximum: 4_000_000,
            initial: 800_000,
            probe: 8_000_000,
        });
        c.origin -= std::time::Duration::from_secs(2);
        let now = c.now().us();
        let end = now / 100_000;
        // One loss in each 100 ms bucket, independent of traffic volume.
        for group in end - 20..=end {
            let packets: Vec<_> = (0..if group % 2 == 0 { 12 } else { 24 })
                .map(|i| {
                    let sent = Timestamp::from_micros(group * 100_000 + i * 1000);
                    PacketResult {
                        sent_packet: SentPacket {
                            send_time: sent,
                            sequence_number: group * 24 + i,
                            ..Default::default()
                        },
                        receive_time: if i == 0 {
                            Timestamp::plus_infinity()
                        } else {
                            sent + TimeDelta::from_millis(10)
                        },
                        ..Default::default()
                    }
                })
                .collect();
            c.pressure.update(&packets);
        }
        assert!(c.random_loss());
        c.flight = 16_000;
        c.delivery.last_feedback = Some(now - 500_000);
        assert!(!c.random_loss());
        c.delivery.last_feedback = Some(now);
        assert!(c.random_loss());
        for seq in 0..3 {
            c.delivery.observe(seq, now, None, 1000, now, c.target);
        }
        assert!(!c.random_loss());
        c.delivery = delivery::Delivery::default();
        c.origin -= std::time::Duration::from_secs(2);
        assert!(!c.random_loss());
    }
    #[test]
    fn smooth_fps_floor_yields_to_congestion_and_returns_on_recovery() {
        let mut controller = Controller::new(Bounds {
            reservation: 300_000,
            maximum: 8_000_000,
            initial: 8_000_000,
            probe: 0,
        });
        let mut config = crate::features::host::VideoConfig {
            fps: 144,
            ..Default::default()
        };
        let rates = |c: &Controller, v: &crate::features::host::VideoConfig| {
            c.capture_rates(v.output_fps(144), v.background_track)
        };
        assert_eq!(rates(&controller, &config), (144, 72));
        config.background_track = true;
        assert_eq!(rates(&controller, &config), (72, 72));

        // Simulate a short burst of loss before the bandwidth estimate changes.
        let now = controller.now().us();
        for seq in 0..3 {
            controller
                .delivery
                .observe(seq, now, None, 1000, now, controller.target);
        }
        assert_eq!(rates(&controller, &config), (10, 10));
        config.background_track = false;
        assert_eq!(rates(&controller, &config), (144, 30));
        controller.origin -= std::time::Duration::from_secs(1);
        assert_eq!(rates(&controller, &config), (144, 72));

        // A sustained slowdown permits the active stream to fall below 30.
        let mut arrival = now;
        for seq in 3..=2400 {
            let sent = now + seq * 1000;
            arrival += if seq < 610 { 40_000 } else { 1000 };
            controller
                .delivery
                .observe(seq, sent, Some(arrival), 1000, arrival, controller.target);
            if seq == 600 {
                let (active, idle) = rates(&controller, &config);
                assert!(active < 30 && idle <= active);
                config.background_track = true;
                assert!(rates(&controller, &config).0 < 10);
                config.background_track = false;
            }
        }
        assert_eq!(rates(&controller, &config), (144, 72));
    }

    #[test]
    fn pacing_limits_keyframes_even_when_the_sender_queue_is_large() {
        let mut c = Controller::new(Bounds {
            reservation: 300_000,
            maximum: 100_000_000,
            initial: 5_000_000,
            probe: 0,
        });
        c.pacing = 8_000_000;
        assert_eq!(c.pacing_limits(), (1_000_000.0, 8000.0));
        let now = c.now().us();
        for seq in 0..3 {
            c.delivery.observe(seq, now, None, 1200, now, c.target);
        }
        assert!(c.pacing_limits().1 < 3000.0);
        c.route_changed(true);
        c.pacing = 100_000_000;
        assert_eq!(c.pacing_limits().1, 63_000.0);
    }
    #[test]
    fn udp_lan_startup_uses_the_effective_video_budget() {
        let automatic = Bounds {
            reservation: 300_000,
            maximum: 3_000_000,
            initial: 600_000,
            probe: 9_000_000,
        };
        let mut controller = Controller::new(automatic);
        assert_eq!(controller.target, 600_000);

        controller.route_changed(true);
        controller.network(true);
        controller.tick(0);
        assert_eq!(controller.target, 3_000_000);

        let custom = Bounds {
            maximum: 12_000_000,
            initial: 2_400_000,
            probe: 0,
            ..automatic
        };
        controller.configure(custom, true);
        assert_eq!(controller.target, 12_000_000);
        controller.video_queued();

        let streams = BTreeMap::from([(0, custom), (1, custom)]);
        let shared = allocation::total(&streams);
        controller.configure(shared, true);
        assert_eq!(controller.target, 12_000_000);
        controller.route_changed(true);
        assert_eq!(controller.target, 20_000_000);
        for index in streams.keys().copied() {
            assert_eq!(
                allocation::share(&streams, index, controller.target, allocation::View::Media),
                10_000_000
            );
        }

        controller.route_changed(false);
        assert_eq!(controller.target, 3_000_000);
        controller.configure(custom, true);
        assert!(controller.target <= 3_000_000);
    }
}
