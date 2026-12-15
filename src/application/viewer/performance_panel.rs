//! Bounded, per-viewer UI history. Does not alter receiver sampling or scheduling.
use super::hud::format_resolution;
use super::hud::format_uptime;
use super::hud::health_color;
use crate::diagnostics::performance::PerformanceMonitor;
use crate::diagnostics::performance::PerformanceSnapshot;
use crate::diagnostics::performance::health::Metric;
use crate::ui::{controls, theme};
use egui::{RichText, Ui};
use std::{collections::VecDeque, time::Duration};

const HISTORY_SECONDS: f64 = 30.0;
const SAMPLE_SECONDS: f64 = 0.25;

#[derive(Clone)]
struct Sample {
    at: f64,
    values: [Option<f64>; 4],
}

#[derive(Clone, Default)]
struct Panel {
    identity: usize,
    track: Option<u64>,
    samples: VecDeque<Sample>,
}

impl Panel {
    fn sample(&mut self, identity: usize, s: &PerformanceSnapshot) {
        let at = s.uptime.as_secs_f64();
        if self.identity != identity
            || self.track != s.video_track_index
            || self.samples.back().is_some_and(|sample| at < sample.at)
        {
            self.samples.clear();
            self.identity = identity;
            self.track = s.video_track_index;
        }
        if self
            .samples
            .back()
            .is_some_and(|sample| at - sample.at < SAMPLE_SECONDS)
        {
            return;
        }
        self.samples.push_back(Sample {
            at,
            values: [
                Some(s.render_fps),
                super::hud::new_picture_fps(s),
                s.health.value(Metric::Rtt),
                Some(s.bitrate_mbps),
            ]
            .map(|value| value.filter(|value| value.is_finite() && *value >= 0.0)),
        });
        while self
            .samples
            .front()
            .is_some_and(|sample| at - sample.at > HISTORY_SECONDS)
            || self.samples.len() > 121
        {
            self.samples.pop_front();
        }
    }

    fn trace(
        &self,
        ui: &mut Ui,
        index: usize,
        label: &str,
        unit: &str,
        minimum_scale: f64,
        decimals: usize,
        hint: &str,
        current: Option<f64>,
        current_color: egui::Color32,
        now: f64,
    ) {
        let points: Vec<_> = self
            .samples
            .iter()
            .map(|sample| (sample.at, sample.values[index]))
            .collect();
        controls::performance_trace(
            ui,
            now,
            controls::PerformanceTrace {
                current_color,
                label,
                unit,
                current,
                minimum_scale,
                decimals,
                hint,
                points: &points,
            },
        );
    }
}

#[test]
fn frame_history_keeps_presentations_separate_from_new_pictures() {
    let mut stats = (*PerformanceMonitor::new("test").snapshot()).clone();
    let mut panel = Panel::default();
    stats.render_fps = 73.0;
    stats.actual_fps = 3.0;
    stats.bitrate_mbps = 1.7;
    stats.total_marked_rendered_frames = 73;
    panel.sample(1, &stats);
    assert_eq!(
        panel.samples[0].values,
        [Some(73.0), Some(3.0), None, Some(1.7)]
    );

    stats.uptime += Duration::from_secs(1);
    stats.actual_fps = 0.0;
    panel.sample(1, &stats);
    assert_eq!(panel.samples[1].values[1], Some(0.0));

    stats.total_marked_rendered_frames = 0;
    stats.actual_fps = stats.render_fps;
    panel.sample(2, &stats);
    assert_eq!(panel.samples.len(), 1);
    assert_eq!(panel.samples[0].values[1], None);
}

pub(super) fn show(
    ctx: &egui::Context,
    monitor: &PerformanceMonitor,
    s: &PerformanceSnapshot,
    id: &'static str,
) {
    let key = egui::Id::new((ctx.viewport_id(), id, "performance-trends"));
    let mut panel = ctx.data_mut(|d| d.get_temp::<Panel>(key).unwrap_or_default());
    panel.sample(monitor.history_identity(), s);
    ctx.request_repaint_after(Duration::from_millis(250));
    let width = theme::PERFORMANCE_WIDTH.min((ctx.content_rect().width() - 56.0).max(340.0));
    egui::Window::new("效能監控")
        .id(egui::Id::new((id, "monitor")))
        .anchor(egui::Align2::RIGHT_BOTTOM, [-12.0, -12.0])
        .default_width(width)
        .resizable(false)
        .collapsible(false)
        .title_bar(false)
        .frame(controls::performance_frame())
        .show(ctx, |ui| {
            controls::configure(ui.style_mut(), theme::COMPACT_HEIGHT);
            ui.set_width(width);
            ui.spacing_mut().item_spacing = egui::vec2(8.0, 4.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("效能監控").size(theme::COMPACT_TEXT).strong());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        RichText::new(format_uptime(s.uptime))
                            .monospace()
                            .size(theme::SMALL)
                            .color(theme::MUTED),
                    );
                });
            });
            ui.label(
                RichText::new(format!(
                    "{}   ·   {}   ·   {}",
                    s.connection,
                    format_resolution(s.decoded_resolution),
                    s.video_codec
                ))
                .size(theme::SMALL)
                .color(theme::MUTED),
            );
            ui.add_space(theme::MENU_GROUP_GAP);
            egui::ScrollArea::vertical()
                .id_salt((id, "monitor-content"))
                .max_height((ctx.content_rect().height() - 138.0).clamp(160.0, 680.0))
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    controls::performance_header(ui);
                    let now = s.uptime.as_secs_f64();
                    panel.trace(
                        ui,
                        0,
                        "呈現影格率",
                        "FPS",
                        30.0,
                        1,
                        "主控端每秒實際呈現的串流影格數，包含重複影格。視窗重繪不計入。",
                        Some(s.render_fps),
                        super::hud::frame_rate_color(s),
                        now,
                    );
                    panel.trace(
                        ui,
                        1,
                        "新畫面",
                        "FPS",
                        30.0,
                        1,
                        "只計算被控端標記為新畫面的影格。桌面靜止或影片幀率較低時，這個數字會下降。沒有標記時顯示 —。",
                        super::hud::new_picture_fps(s),
                        theme::TEXT,
                        now,
                    );
                    panel.trace(
                        ui,
                        2,
                        "網路往返",
                        "ms",
                        5.0,
                        2,
                        "優先媒體 RTCP RTT，缺少時使用目前 ICE 連線 RTT。不是單向網路延遲。",
                        s.health.value(Metric::Rtt),
                        health_color(s.health.level(Metric::Rtt)),
                        now,
                    );
                    panel.trace(
                        ui,
                        3,
                        "接收位元率",
                        "Mbps",
                        1.0,
                        2,
                        "實際收到的視訊 RTP 位元率，不是設定的位元率上限。",
                        Some(s.bitrate_mbps),
                        theme::TEXT,
                        now,
                    );
                    ui.add_space(theme::MENU_GROUP_GAP);
                    ui.columns(2, |columns| {
                        health_metric(&mut columns[0], s, Metric::LocalDelay);
                        health_metric(&mut columns[0], s, Metric::Jitter);
                        health_metric(&mut columns[1], s, Metric::Loss);
                        controls::metric_pair(
                            &mut columns[1],
                            "近期呈現掉格",
                            s.health
                                .recent_drop_percent
                                .map_or_else(|| "—".into(), |v| format!("{v:.2}%")),
                        );
                    });
                    ui.add_space(theme::MENU_GROUP_GAP);
                    egui::CollapsingHeader::new("網路與恢復")
                        .id_salt((id, "network"))
                        .show(ui, |ui| network(ui, s));
                    egui::CollapsingHeader::new("解碼與呈現")
                        .id_salt((id, "playback"))
                        .show(ui, |ui| playback(ui, s));
                    egui::CollapsingHeader::new("媒體與切換")
                        .id_salt((id, "media"))
                        .show(ui, |ui| media(ui, s));
                });
        });
    ctx.data_mut(|d| d.insert_temp(key, panel));
}

fn ms(value: Option<f64>) -> String {
    value.map_or_else(|| "—".into(), |v| format!("{v:.2} ms"))
}
fn health_metric(ui: &mut Ui, s: &PerformanceSnapshot, metric: Metric) {
    let row = ui.scope(|ui| {
        controls::metric_pair_colored(
            ui,
            metric.label(),
            s.health
                .value(metric)
                .map_or_else(|| "—".into(), |v| metric.format(v)),
            health_color(s.health.level(metric)),
        );
    });
    if metric == Metric::Loss {
        row.response.on_hover_text(
            "恢復前的接收封包遺失率，補回的資料仍計入。亂序到達的原始包會修正統計。目前沒有有效樣本時顯示 —。",
        );
    }
}
fn heading(ui: &mut Ui, title: &str) {
    ui.add_space(theme::MENU_GROUP_GAP);
    ui.label(RichText::new(title).size(theme::TINY).color(theme::MUTED));
}
fn network(ui: &mut Ui, s: &PerformanceSnapshot) {
    controls::metric_pair(
        ui,
        "自動切換連線方式",
        format!(
            "{} · 嘗試 {} / 成功 {}",
            match s.network_switch_phase {
                1 => "UDP 轉送",
                2 => "TLS 轉送",
                _ => "直連",
            },
            s.network_switch_attempts,
            s.network_switch_successes
        ),
    );
    controls::metric_pair(
        ui,
        "入口佇列",
        format!(
            "{} 包 · 峰值 {}",
            s.ingress_queue_packets, s.ingress_queue_peak_packets
        ),
    );
    controls::metric_pair(ui, "待恢復 NACK", format!("{} 包", s.outstanding_nacks));
    controls::metric_pair(
        ui,
        "放棄修復累計",
        format!("{} 包", s.abandoned_repair_packets),
    );
    controls::metric_pair(
        ui,
        "RTX 累計",
        format!(
            "回灌 {} / 收到 {} 包",
            s.rtx_packets_accepted, s.rtx_packets_received
        ),
    );
    controls::metric_pair(
        ui,
        "FEC 累計",
        format!(
            "恢復 {} / 修復包 {}",
            s.fec_packets_recovered, s.fec_packets_received
        ),
    );
    controls::metric_pair(
        ui,
        "接收總量",
        format!("{:.1} MiB", s.total_received_rtp_bytes as f64 / 1_048_576.0),
    );
    controls::metric_pair(
        ui,
        "接收排程",
        if s.low_latency_playout {
            "UU 低延遲 · 直接呈現".into()
        } else {
            format!(
                "目標 {:.1} / 延遲變動估計 {:.1} ms",
                s.target_playout_delay_ms, s.jitter_playout_delay_ms
            )
        },
    );
}
fn playback(ui: &mut Ui, s: &PerformanceSnapshot) {
    controls::metric_pair(
        ui,
        "接收 / 解碼 / 呈現",
        format!(
            "{:.1} / {:.1} / {:.1} FPS",
            s.receive_fps, s.decode_fps, s.render_fps
        ),
    );
    health_metric(ui, s, Metric::FrameDelay);
    health_metric(ui, s, Metric::PresentationStall);
    heading(ui, "最近一影格 · 首包接收到呈現提交 · ms");
    for (label, value) in [
        ("組影格 / 恢復", s.assembly_delay_ms),
        ("輸入排隊", s.input_queue_delay_ms),
        ("解碼", s.decode_pipeline_delay_ms),
        ("紋理交接", s.surface_transfer_delay_ms),
        ("呈現等待", s.present_wait_delay_ms),
        ("繪製排隊", s.render_queue_delay_ms),
    ] {
        controls::metric_pair(ui, label, format!("{value:.2}"));
    }
    controls::metric_pair(
        ui,
        "近 300 影格",
        format!(
            "均值 {:.2} / P95 {:.2} / 最大 {:.2}",
            s.local_frame_delay_average_ms, s.local_frame_delay_p95_ms, s.local_frame_delay_max_ms
        ),
    );
    heading(ui, "影格間隔 · 均值 / P95 / 最大 · ms");
    for (label, c) in [
        ("來源時間戳記", s.source_cadence),
        ("組影格到達", s.receive_cadence),
        ("解碼輸出", s.decode_cadence),
        ("呈現提交", s.render_cadence),
    ] {
        controls::metric_pair(
            ui,
            label,
            format!("{:.2} / {:.2} / {:.2}", c.average_ms, c.p95_ms, c.max_ms),
        );
    }
    heading(ui, "佇列 · 目前 / 峰值");
    for (label, current, peak) in [
        (
            "組影格緩衝",
            s.frame_buffer_frames,
            s.frame_buffer_peak_frames,
        ),
        (
            "解碼佇列",
            s.decoder_queue_frames,
            s.decoder_queue_peak_frames,
        ),
        (
            "呈現佇列",
            s.presentation_queue_frames,
            s.presentation_queue_peak_frames,
        ),
    ] {
        controls::metric_pair(ui, label, format!("{current} / {peak} 影格"));
    }
    controls::metric_pair(
        ui,
        "累計捨棄",
        format!(
            "解碼前 {} / 呈現 {} 影格",
            s.predecode_dropped_frames, s.dropped_present_frames
        ),
    );
    controls::metric_pair(
        ui,
        "累計呈現掉格",
        format!("{:.2}%", s.presentation_drop_percent),
    );
    controls::metric_pair(
        ui,
        "長間隔累計",
        format!(
            "100–179 ms: {} · ≥180 ms: {} · ≥500 ms: {}",
            s.small_jank_count, s.jank_count, s.big_jank_count
        ),
    );
    if let Some(p) = &s.pipeline_stats {
        heading(ui, "擷取至解碼 · P50 / P90 · ms");
        for (label, phase) in [
            ("遠端擷取", p.capture),
            ("遠端編碼", p.encode),
            ("遠端節奏控制", p.pacer),
            ("傳輸", p.transport),
            ("組影格", p.assembly),
            ("解碼", p.decode),
        ] {
            controls::metric_pair(
                ui,
                label,
                phase.map_or_else(
                    || "—".into(),
                    |v| format!("{:.2} / {:.2}", v.p50_ms, v.p90_ms),
                ),
            );
        }
        controls::metric_pair(
            ui,
            "傳送 / 接收影格率",
            format!(
                "{} / {:.1} FPS",
                p.source_fps
                    .map_or_else(|| "—".into(), |v| format!("{v:.1}")),
                p.received_fps
            ),
        );
        if let Some(v) = p.sending {
            controls::metric_pair(
                ui,
                "傳送總計",
                format!("均值 {:.2} / 最大 {:.2} ms", v.average_ms, v.max_ms),
            );
        }
        if let Some(v) = p.e2e {
            controls::metric_pair(
                ui,
                "擷取→解碼完成",
                format!(
                    "均值 {:.2} / P50 {:.2} / P90 {:.2} / P99 {:.2} / 最大 {:.2} ms",
                    v.average_ms, v.p50_ms, v.p90_ms, v.p99_ms, v.max_ms
                ),
            );
        }
    }
}
fn media(ui: &mut Ui, s: &PerformanceSnapshot) {
    heading(ui, "目前畫面");
    for (label, value) in [
        ("畫質", &s.quality),
        ("編碼", &s.video_codec),
        ("位元流格式", &s.video_format),
        ("本機解碼器", &s.decoder),
        ("遠端擷取", &s.remote_capture),
        ("遠端編碼器", &s.remote_encoder),
    ] {
        controls::metric_pair(ui, label, if value.is_empty() { "—" } else { value });
    }
    controls::metric_pair(ui, "解碼尺寸", format_resolution(s.decoded_resolution));
    controls::metric_pair(
        ui,
        "累計影格數",
        format!(
            "接收 {} / 解碼 {} / 呈現 {}",
            s.total_received_frames, s.total_decoded_frames, s.total_rendered_frames
        ),
    );
    controls::metric_pair(ui, "累計關鍵影格", s.total_key_frames_decoded.to_string());
    controls::metric_pair(
        ui,
        "累計畫面更新",
        s.total_actual_rendered_frames.to_string(),
    );
    heading(ui, "最近串流切換");
    if let Some(v) = &s.stream_switch {
        controls::metric_pair(
            ui,
            "狀態",
            format!("{} · #{}, {:.0} ms", v.stage, v.sequence, v.age_ms),
        );
        controls::metric_pair(ui, "目標", &v.target);
        controls::metric_pair(
            ui,
            "解析度",
            format!(
                "{} → {}",
                format_resolution(v.from_resolution),
                format_resolution(v.actual_resolution)
            ),
        );
        for (label, value) in [
            ("請求→確認回覆", v.request_to_ack_ms),
            ("請求→持續畫面", v.request_to_continuity_ms),
            ("請求→關鍵影格", v.request_to_media_ms),
            ("請求→呈現", v.request_to_present_ms),
            ("接收間隔", v.receive_gap_ms),
            ("解碼間隔", v.decode_gap_ms),
            ("呈現間隔", v.presentation_gap_ms),
        ] {
            controls::metric_pair(ui, label, ms(value));
        }
        crate::ui::controls::observe_notice(
            ui.ctx(),
            "performance-switch-error",
            "畫面切換異常",
            crate::ui::controls::DialogIcon::Error,
            v.error.as_deref(),
        );
    } else {
        controls::metric_pair(ui, "切換記錄", "目前沒有");
    }
}
