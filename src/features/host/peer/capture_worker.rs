//! Capture/encoder worker lifecycle; owns driver objects on one thread.
use super::super::Lease;
use super::super::VideoConfig;
use super::super::capture;
use super::super::encoder;
use super::super::lock;
use super::super::output_size;
use super::Published;
use super::media_policy::MediaPolicy;
use crate::features::host::format::{Backend, Color, Format};
use anyhow::Context as _;
use anyhow::Result;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

mod metrics;
mod pipeline;

/// 关键帧请求的唯一入口。写明理由，否则关键帧一密就分不清是重开、丢帧还是
/// 对端要的——这几种的修法完全不同。
fn need_keyframe(flag: &AtomicBool, reason: &'static str) {
    tracing::debug!(reason, "host keyframe requested");
    flag.store(true, Ordering::Release);
}

// Only *cached* frames are eligible for a slower heartbeat. Keep the
// normal cadence while a desktop settles so the encoder can refine text.
// The receiver keeps the last image on screen until the next real change.
fn repeat_rate(fps: u32, supported: bool, quiet: Duration, keyframe: bool) -> u32 {
    if supported && !keyframe && quiet >= Duration::from_millis(500) {
        fps.min(5)
    } else {
        fps
    }
}

#[test]
fn sparse_repeats_preserve_motion_recovery_and_legacy_peers() {
    for fps in [1, 4, 15, 30, 60, 72, 144] {
        let long = Duration::from_secs(10);
        assert_eq!(repeat_rate(fps, false, long, false), fps);
        assert_eq!(repeat_rate(fps, true, long, true), fps);
        for quiet in [
            Duration::ZERO,
            Duration::from_millis(499),
            long,
            Duration::ZERO,
        ] {
            let expected = if quiet == long { fps.min(5) } else { fps };
            assert_eq!(repeat_rate(fps, true, quiet, false), expected);
        }
    }
}

// Accumulate repeat deadlines so rounding each capture wait to whole
// milliseconds cannot turn a 60 FPS idle target into one frame every 24 ms.
fn repeat_deadline(last: Instant, previous_tick: Option<Instant>, fps: u32) -> Instant {
    let period = Duration::from_secs_f64(1.0 / f64::from(fps));
    let tick = previous_tick
        .filter(|&at| at <= last && last.duration_since(at) < period)
        .unwrap_or(last);
    tick + period
}

fn capture_wait_ms(now: Instant, repeat_at: Option<Instant>, limit: u32) -> u32 {
    let Some(deadline) = repeat_at else {
        return limit;
    };
    deadline
        .saturating_duration_since(now)
        .as_nanos()
        .div_ceil(1_000_000)
        .clamp(1, u128::from(limit)) as u32
}

#[test]
fn idle_capture_waits_follow_fractional_deadlines_without_catch_up_bursts() {
    let start = Instant::now();
    for (target, idle) in [(30, 30), (60, 30), (90, 45), (120, 60), (144, 72)] {
        let limit = (1000.0 / f64::from(target)).round() as u32;
        let mut last = start;
        let mut tick = None;
        for i in 0..idle {
            let due = repeat_deadline(last, tick, idle);
            let mut now = last + Duration::from_micros(300 + i as u64 * 10);
            while now < due {
                let ms = capture_wait_ms(now, Some(due), limit);
                assert!((1..=limit).contains(&ms));
                now += Duration::from_millis(u64::from(ms));
            }
            tick = Some(due);
            last = now;
        }
        assert!((last.duration_since(start).as_secs_f64() - 1.0).abs() < 0.0011);
        let stalled = last + Duration::from_secs(2);
        assert_eq!(capture_wait_ms(stalled, tick, limit), 1);
        assert_eq!(capture_wait_ms(stalled, None, limit), limit);
        assert_eq!(
            repeat_deadline(stalled, tick, idle),
            stalled + Duration::from_secs_f64(1.0 / f64::from(idle))
        );
    }
}

pub(super) fn capture_loop(
    mut screen: capture::Screen,
    handle: Lease,
    cancel: CancellationToken,
    encode_cancel: Arc<AtomicBool>,
    connected: Arc<AtomicBool>,
    business_ready: Arc<AtomicBool>,
    config: Arc<Mutex<VideoConfig>>,
    media_policy: Option<tokio::sync::watch::Receiver<MediaPolicy>>,
    keyframe: Arc<AtomicBool>,
    sender: mpsc::Sender<encoder::Encoded>,
    started: Instant,
    transport: crate::features::host::transport::Transport,
    negotiated: Arc<crate::features::host::format::Negotiated>,
    publication: tokio::sync::watch::Sender<Published>,
    pointer: Arc<Mutex<Option<crate::platform::cursor_shape::Snapshot>>>,
) -> Result<()> {
    let _activity = crate::platform::host_service::activity::Work::new();
    let mut runtime = encoder::Runtime::new()?;
    let mut desktop = None;
    let mut encoder = None::<encoder::Encoder>;
    // 第三维是这一轮是不是零拷贝：它换了编码器吃哪种帧，必须跟着重建。
    let mut current: Option<((u32, u32), ((u64, Backend, Format), Color), bool, u64)> = None;
    let mut cached = None::<capture::Frame>;
    let mut last_frame = None::<Instant>;
    let mut failed = std::collections::HashSet::new();
    let mut encode_errors = 0u32;
    let mut requested = None;
    let mut automatic = None::<crate::features::host::parameters::AutoQuality>;
    let mut initial_auto = true;
    let mut generation = 0;
    let mut encoding_device = None::<(u64, capture::Device)>;
    let mut transfer = None::<crate::features::host::transfer::Transfer>;
    let mut frame_metadata = std::collections::BTreeMap::new();
    let mut last_diagnostics = None;
    // 零拷贝这条路还值不值得试（建过一次失败就不再试）。
    let mut zero_copy_allowed = true;
    let mut metrics = metrics::Metrics::default();
    #[cfg(target_os = "macos")]
    let completed = Arc::new(Mutex::new(pipeline::Stats::default()));
    let mut paused_capture_at = None::<Instant>;
    // 采集线程注册 MMCSS，避免被同机编码/后台任务抢占；失败不影响采集。
    #[cfg(windows)]
    let _capture_priority = match crate::platform::windows::mmcss::CapturePriority::enter() {
        Ok(priority) => Some(priority),
        Err(error) => {
            tracing::warn!(%error, "host capture MMCSS registration failed");
            None
        }
    };
    let mut pipeline = None::<pipeline::Pipeline>;
    let mut pipeline_key = None::<((u32, u32), ((u64, Backend, Format), Color))>;
    // 共享纹理环在这台机器上建过一次没成就别再试：退回串行编码，
    // 而不是让采集每帧都重建一次失败。
    let mut pipeline_unavailable = false;
    // 目标帧率低于刷新率时的下一个放行时刻，按周期累加而不是按上一帧加固定
    // 时长，否则 144Hz 屏上的 60fps 会被卡成 48fps。
    let mut next_frame_at = None::<Instant>;
    let mut last_repeat_tick = None;
    let mut last_change = Instant::now();

    let mut effective_config: Option<((VideoConfig, MediaPolicy), VideoConfig)> = None;
    while !cancel.is_cancelled() && handle.requested() {
        let iteration_started = Instant::now();
        let mut wanted = *lock(&config);
        if !negotiated.permits_format(wanted.format) {
            let previous = wanted.revision;
            let chroma = wanted.format.chroma;
            let hdr = wanted.color.is_hdr();
            negotiated.apply(
                &mut wanted,
                None,
                chroma,
                hdr,
                (screen.width, screen.height),
            )?;
            let mut active = lock(&config);
            if active.revision != previous {
                continue;
            }
            wanted.revision = previous.wrapping_add(1);
            *active = wanted;
        }

        let policy = media_policy.as_ref().map(|policy| *policy.borrow());
        if let Some(policy) = policy {
            let requested = (wanted, policy);
            if let Some((previous, effective)) = effective_config
                && requested == previous
                && negotiated.permits_format(effective.format)
            {
                wanted = effective;
            } else {
                let (chroma, hdr) = policy.apply(&mut wanted);
                if chroma != wanted.format.chroma || hdr != wanted.color.is_hdr() {
                    negotiated.apply(
                        &mut wanted,
                        None,
                        chroma,
                        hdr,
                        (screen.width, screen.height),
                    )?;
                }
                effective_config = Some((requested, wanted));
            }
        }

        let requested_hdr = wanted.color.is_hdr();
        // ScreenCaptureKit and the Mac display wake assertion must not be
        // held while waiting for an initial or replacement control channel.
        let can_prepare = !cfg!(target_os = "macos")
            || (connected.load(Ordering::Acquire) && business_ready.load(Ordering::Acquire));
        if can_prepare
            && desktop.is_none()
            && transport.media_ready()
            && wanted.sending
            && wanted.capturing
        {
            // The authorized track is already negotiated. Prepare its native
            // capture while ICE/DTLS is still connecting; the gate below still
            // forbids frame acquisition/encoding/sending until transport is up.
            // Nothing is kept warm outside this track's lease/cancellation scope.
            let opened_at = Instant::now();
            let connecting = !connected.load(Ordering::Acquire);
            runtime.begin_gpu_work(negotiated.gpu_compatibility);
            desktop = Some(capture::Desktop::open_selected(&screen)?);
            generation = desktop.as_ref().unwrap().generation;
            tracing::info!(
                elapsed_ms = opened_at.elapsed().as_millis(),
                connecting,
                "host capture preparation completed"
            );
            // Native setup may overlap incoming CaptureSetting changes. Read
            // the current revision before configuring or encoding any frame.
            continue;
        }
        if let Some(desktop) = desktop.as_ref() {
            // T CCDCA0/CF3450 gate HDR on the actual source, not only the
            // requested setting. Keep the request so same-source HDR recovery
            // can re-enable the negotiated format without rewriting user intent.
            negotiated.apply_source(
                &mut wanted,
                (screen.width, screen.height),
                desktop.hdr_available(),
            )?;
        }
        let settings = (
            wanted.revision,
            wanted.quality,
            wanted.auto_quality,
            wanted.bitrate,
            wanted.fps,
        );
        let changed = requested != Some(settings);
        if changed {
            automatic = (wanted.quality == 5).then(|| {
                crate::features::host::parameters::AutoQuality::new(
                    wanted.auto_quality,
                    wanted.maximum_quality,
                )
            });
            initial_auto = true;
            requested = Some(settings);
        }
        let candidate = negotiated
            .candidate(
                &wanted,
                (screen.width, screen.height),
                screen.render_adapter.unwrap_or(screen.adapter),
                &failed,
            )
            .context("本工作階段的協商編碼候選已全部失敗")?;
        let hardware =
            candidate.capability.backend != crate::features::host::format::Backend::Software;
        let candidate_id = (
            candidate.capability.adapter,
            candidate.capability.backend,
            candidate.capability.format,
        );
        wanted.format = candidate.capability.format;
        if wanted.format.depth < 10 {
            wanted.color = crate::features::host::format::Color::Sdr;
        }
        wanted.maximum = candidate.maximum_for(wanted.requested_maximum);
        wanted.fps = wanted.output_fps(screen.fps.min(candidate.fps));
        if let Some(active) = pipeline.as_mut() {
            let stats = active.stats();
            metrics.absorb(stats);
        }
        #[cfg(target_os = "macos")]
        metrics.absorb(std::mem::take(&mut *lock(&completed)));
        metrics.report(wanted.fps, screen.adapter, candidate.capability.adapter);
        let maximum_quality = negotiated.maximum_quality(
            wanted.format,
            (screen.width, screen.height),
            wanted.maximum,
        );
        let budget_size =
            crate::media::geometry::fit_size(screen.width, screen.height, wanted.maximum);
        if let Some(auto) = automatic.as_mut() {
            auto.limit(maximum_quality.min(wanted.entitlement_quality_limit));
            let sample = transport.automatic_rates();
            if wanted.sending
                && wanted.capturing
                && connected.load(Ordering::Acquire)
                && auto
                    .observe(
                        Instant::now(),
                        wanted.format,
                        budget_size,
                        wanted.fps,
                        last_frame.is_some_and(|at| at.elapsed() < Duration::from_secs(1)),
                        sample,
                    )
                    .is_some()
            {
                initial_auto = false;
            }
            wanted.auto_quality = auto.quality();
        } else if wanted.quality != 6 {
            // The fallback encoder's real size limit also limits the fixed
            // quality budget and QoS label, not only the GPU texture size.
            wanted.quality = wanted.quality.min(maximum_quality);
        }
        let mut bounds = wanted.bitrate_bounds(budget_size, initial_auto);
        if transport.video_headroom()
            && let Some(policy) = policy
        {
            bounds.expanded = policy.video_headroom(&wanted);
        }
        if automatic.is_some() {
            wanted.quality = wanted.auto_quality;
        }
        let quality_target = crate::features::host::format::QualityTarget {
            // QSV needs a constant scale and VBV across bitrate changes.
            bitrate: if candidate.capability.backend == Backend::Intel {
                bounds.media_maximum()
            } else {
                bounds.maximum
            },
            fps: wanted.fps,
        };
        if wanted.sending && wanted.capturing {
            transport.quality(automatic.is_some(), wanted.quality, changed);
            transport.configure(bounds);
        } else {
            transport.pause();
        }
        if !connected.load(Ordering::Acquire)
            || !business_ready.load(Ordering::Acquire)
            || !transport.media_ready()
            || !wanted.sending
            || !wanted.capturing
        {
            let release = !wanted.capturing || cfg!(target_os = "macos");
            if release {
                #[cfg(target_os = "macos")]
                {
                    frame_metadata.clear();
                    next_frame_at = None;
                }
                if last_diagnostics.take().is_some() {
                    handle.video(None);
                }
                desktop = None;
                encoder = None;
                pipeline = None;
                pipeline_key = None;
                current = None;
                transfer = None;
                encoding_device = None;
                publication.send_if_modified(|state| {
                    // A selected track must still be announced while the
                    // controller handshake is pending, even with no SCStream.
                    if state.capturing != wanted.capturing || state.visible {
                        state.capturing = wanted.capturing;
                        state.visible = false;
                        true
                    } else {
                        false
                    }
                });
            }
            cached = None;
            if release {
                runtime.end_gpu_work();
            }
            last_frame = None;
            need_keyframe(&keyframe, "capture_unavailable");
            std::thread::sleep(Duration::from_millis(20));
            continue;
        }
        if desktop.is_none() {
            runtime.begin_gpu_work(negotiated.gpu_compatibility);
            desktop = Some(capture::Desktop::open_selected(&screen)?);
            generation = desktop.as_ref().unwrap().generation;
            // Readiness can change after the preparation gate above. Apply the
            // same policy and reread settings after either native open path.
            continue;
        }
        if transport.media_rate().min(bounds.media_maximum())
            < crate::features::host::parameters::MIN_ENCODER_RATE
        {
            // Keep source/cursor/recovery observations alive during a transport
            // pause, without preprocessing the desktop at the full video rate.
            if paused_capture_at.is_some_and(|at| at.elapsed() < Duration::from_millis(100)) {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
            paused_capture_at = Some(Instant::now());
        } else {
            paused_capture_at = None;
        }
        // 零拷贝：编码器能直接吃显存里的帧时，让采集把画面留在显存里，缩放与
        // 色彩转换都交给 GPU。采集那边切不过去（不是 wlr-screencopy、这块屏的
        // 旋转 GPU 还原不了）就照旧走系统内存，两条路给出来的尺寸是一样的。
        // 试过一次不行就不再试，免得每帧都在建滤镜图上失败一遍。
        let want_zero_copy = hardware
            && zero_copy_allowed
            && encoder::Encoder::hardware_images(candidate.capability.backend);
        {
            let desktop = desktop.as_mut().context("缺少擷取源")?;
            if want_zero_copy != desktop.hardware_active() {
                desktop.hardware_images(want_zero_copy);
            }
            // 说做不到就别每帧再问一遍。
            if want_zero_copy && !desktop.hardware_active() {
                zero_copy_allowed = false;
            }
        }
        // NVENC 即使和采集同卡也用独立的 D3D11 上下文：采集/预处理在采集上下文
        // 上按 fence 交付，不依赖 NVENC 自己怎么处理采集上下文。采集源可能在本轮
        // 里被换掉（GDI↔DXGI 恢复），所以每次都要拿当时的采集源重算一次。
        let isolated_nvenc = hardware
            && candidate.capability.backend == crate::features::host::format::Backend::Nvidia;
        let select_device = |source: &capture::Device,
                             source_adapter: u64,
                             encoding_device: &mut Option<(u64, capture::Device)>|
         -> Result<(capture::Device, capture::Device)> {
            let source = source.clone();
            if !hardware || (!isolated_nvenc && candidate.capability.adapter == source_adapter) {
                return Ok((source.clone(), source));
            }
            if encoding_device
                .as_ref()
                .is_none_or(|(adapter, _)| *adapter != candidate.capability.adapter)
            {
                let (device, _) = capture::create_device(candidate.capability.adapter)?;
                tracing::info!(
                    source_adapter,
                    encoder_adapter = candidate.capability.adapter,
                    isolated_nvenc,
                    "host encoding device created independently of capture"
                );
                *encoding_device = Some((candidate.capability.adapter, device));
            }
            Ok((source, encoding_device.as_ref().unwrap().1.clone()))
        };
        // 共享环和编码线程只依赖采集源和候选，跟这一帧的内容无关，所以在第一帧
        // 之前就建好：先抓帧再建会把第一个 present 直接吞掉，静态桌面上那意味着
        // 主控一直收不到画面。
        // 建的时候码率估计可能还停在暂停值，编码器会话不接受太小的目标码率，
        // 用一个能建起来的下限起步；真正的码率每帧由 submit 时的 rate 重配。
        let initial_peak = transport
            .media_rate()
            .min(bounds.media_maximum())
            .max(crate::features::host::parameters::MIN_ENCODER_RATE);
        let pipeline_target = desktop
            .as_ref()
            .and_then(|desktop| desktop.raw_desc())
            .filter(|_| {
                cfg!(windows)
                    && !pipeline_unavailable
                    && hardware
                    && candidate.capability.backend
                        == crate::features::host::format::Backend::Nvidia
                    && candidate.capability.adapter == screen.adapter
                    && !wanted.cursor_capture
                    // 零拷贝那条路要的是编码器直接吃显存帧、串行地交出去；流水线
                    // 自己在编码线程里缩放，两者不能同时开。
                    && !want_zero_copy
            })
            .map(|_| {
                // 缩放/上限由预处理做，编码尺寸必须和它算出来的完全一致，不能只按
                // 画质档位算：档位尺寸被协商上限压小时两者会差一截。
                let (width, height) = output_size(screen.width, screen.height, wanted.quality);
                (
                    crate::media::geometry::fit_size(width, height, wanted.maximum),
                    (candidate_id, wanted.color),
                )
            });
        if pipeline_target != pipeline_key {
            drop(pipeline.take());
            pipeline_key = None;
            // Only the capture source knows the latest desktop across encoding modes.
            cached = None;
            last_frame = None;
            next_frame_at = None;
            // 进出流水线都等于换了一个编码器会话：串行那个会话要么让位给流水线，
            // 要么切回来时它的参考帧已经被流水线送出的画面顶掉了，必须重建并从
            // 关键帧起播。
            encoder = None;
            current = None;
            transfer = None;
            need_keyframe(&keyframe, "pipeline_mode_changed");
            if let Some(key) = pipeline_target {
                let rebuilding = Instant::now();
                let source = desktop.as_ref().context("缺少擷取源")?;
                let raw_desc = source.raw_desc().context("擷取源不再提供DXGI原始紋理")?;
                let source_adapter = source.screen.adapter;
                let created =
                    match select_device(&source.device, source_adapter, &mut encoding_device) {
                        Ok((source, destination)) => pipeline::Pipeline::new(
                            &source,
                            destination,
                            raw_desc,
                            key.0,
                            wanted.format,
                            crate::features::host::format::Rate {
                                target: initial_peak,
                                peak: initial_peak,
                                fps: wanted.fps,
                                quality: wanted.quality,
                                quality_target,
                            },
                            wanted.color,
                            sender.clone(),
                            keyframe.clone(),
                            encode_cancel.clone(),
                            started,
                        ),
                        Err(error) => Err(error),
                    };
                match created {
                    Ok(created) => {
                        tracing::info!(
                            size = ?key.0,
                            ?candidate_id,
                            elapsed_ms = rebuilding.elapsed().as_secs_f64() * 1000.,
                            "host encode pipeline replacement completed"
                        );
                        handle.encoder(
                            created.implementation(),
                            created.maximum_size(),
                            &screen,
                            desktop.as_ref().context("缺少擷取源")?.backend_name(),
                        );
                        pipeline = Some(created);
                        pipeline_key = Some(key);
                        frame_metadata.clear();
                        encode_errors = 0;
                        need_keyframe(&keyframe, "pipeline_rebuilt");
                    }
                    Err(error) => {
                        tracing::warn!(%error,?candidate_id,"host encode pipeline unavailable; falling back to the serial path");
                        pipeline_unavailable = true;
                    }
                }
            }
        }
        let capture_started = Instant::now();
        if last_frame.is_none() || changed {
            last_change = capture_started;
            last_repeat_tick = None;
        }
        let quiet = capture_started.saturating_duration_since(last_change);
        let (capture_fps, idle_fps) =
            transport.capture_rates(wanted.fps, wanted.background_track, quiet);
        transport.fps(capture_fps);
        // Recheck the link even if its temporary allowance falls to a few FPS.
        let wait_ms = ((1000.0 / f64::from(capture_fps)).round() as u32).clamp(1, 100);
        if let Some(last) = last_frame {
            let period = Duration::from_secs_f64(1.0 / f64::from(capture_fps));
            // A slow link may have scheduled the next frame far in the future.
            // On recovery, restore the current cadence immediately.
            if next_frame_at.is_some_and(|at| at > last + period) {
                next_frame_at = Some(last + period);
            }
        }
        let idle_fps = repeat_rate(
            idle_fps,
            transport.sparse_repeats(),
            quiet,
            keyframe.load(Ordering::Acquire),
        );
        // AcquireNextFrame already blocks until the next desktop present (or
        // this timeout). Sleeping to a separate deadline first makes the loop
        // wake just after that present and wait a whole extra refresh.
        let repeat_at = last_frame
            .filter(|_| pipeline.is_some() || cached.is_some())
            .map(|at| repeat_deadline(at, last_repeat_tick, idle_fps));
        if let Some(active) = pipeline.as_mut() {
            let stream = desktop.as_mut().context("缺少擷取源")?;
            let generation_before = stream.generation;
            let raw = active.next_raw(
                stream,
                capture_wait_ms(capture_started, repeat_at, wait_ms.max(50)),
                repeat_at,
                wanted.quality,
                wanted.color.is_hdr(),
                wanted.maximum,
            );
            metrics.capture.record(capture_started.elapsed());
            // 采集源被换掉（分辨率/后端/设备变了）时共享环作废：重建流水线，
            // 别把旧设备的纹理环继续往里灌。
            let capture_state = desktop.as_ref().context("缺少擷取源")?;
            screen = capture_state.screen.clone();
            if capture_state.generation != generation_before {
                generation = capture_state.generation;
                cached = None;
                last_frame = None;
                next_frame_at = None;
                pipeline = None;
                pipeline_key = None;
                encoder = None;
                current = None;
                transfer = None;
                encoding_device = None;
                need_keyframe(&keyframe, "capture_source_changed");
                continue;
            }
            // 画面不在采集线程合成光标，指针通道必须继续喂；否则内嵌光标关掉
            // 时主控的光标位置会停住。
            *lock(&pointer) = capture_state.cursor.clone();
            let Some(raw) = raw? else {
                continue;
            };
            if raw.is_new {
                // A fresh capture can still be rate-limited below. Re-enable
                // the normal repeat deadline even if that submission is skipped.
                last_change = Instant::now();
            }
            metrics.new_frames += u64::from(raw.is_new);
            let size = pipeline_key.context("流水線缺少編碼尺寸")?.0;
            // 目标帧率低于刷新率时按截止时间丢帧，截止时间每次只推进一个周期：
            // 144Hz 屏上 60fps 才会 2/3 帧交替取（60fps），而不是每帧都等到
            // 下一个 ≥0.9 周期（48fps）。
            if capture_fps < screen.fps {
                let period = Duration::from_secs_f64(1.0 / f64::from(capture_fps));
                if next_frame_at.is_some_and(|at| raw.captured < at) {
                    continue;
                }
                // 落后超过一整个周期说明中间断过（卡顿/丢帧），重新对齐，
                // 否则会把攒下的额度一次性放完。
                next_frame_at = Some(match next_frame_at {
                    Some(at) if at + period > raw.captured => at + period,
                    _ => raw.captured + period,
                });
            }
            let peak = transport
                .picture_rate(raw.is_new || keyframe.load(Ordering::Acquire), quiet)
                .min(bounds.media_maximum());
            let codec_minimum = crate::features::host::parameters::MIN_ENCODER_RATE;
            if peak < codec_minimum {
                continue;
            }
            let rate = crate::features::host::format::Rate {
                target: peak,
                peak,
                fps: wanted.fps,
                quality: wanted.quality,
                quality_target,
            };
            let captured_at = raw.captured;
            let is_new = raw.is_new;
            let submit_started = Instant::now();
            let accepted = active.submit_raw(raw, rate);
            metrics.transfer.record(submit_started.elapsed());
            metrics.work.record(iteration_started.elapsed());
            match accepted {
                Ok(true) => {
                    metrics.bitrate = peak;
                    last_frame = Some(captured_at);
                    last_repeat_tick = if is_new { None } else { repeat_at };
                    handle.source(
                        &screen,
                        desktop.as_ref().map_or("DXGI", |d| d.backend_name()),
                    );
                    if let Some(active) = pipeline.as_ref() {
                        let diagnostics = super::super::ActiveEncoding {
                            preferred_gpu: negotiated.preference().0,
                            preferred_codec: negotiated.preference().1,
                            selection: negotiated
                                .selection_reason(&candidate.capability, !failed.is_empty()),
                            backend: candidate.capability.backend,
                            adapter: candidate.capability.adapter,
                            format: wanted.format,
                            size,
                            fps: wanted.fps,
                            fps_override: wanted.fps_override,
                            target_bps: peak,
                            bitrate_override_bps: wanted.bitrate_override_bps,
                            path: active.path().to_owned(),
                        };
                        if last_diagnostics.as_ref() != Some(&diagnostics) {
                            handle.video(Some(diagnostics.clone()));
                            last_diagnostics = Some(diagnostics);
                        }
                    }
                    let mut active = lock(&config);
                    if active.revision == wanted.revision {
                        active.reported_quality = wanted.quality;
                    }
                    let state = Published {
                        screen: screen.clone(),
                        capturing: true,
                        visible: true,
                        #[cfg(target_os = "macos")]
                        console: capture::Console::Away,
                        #[cfg(target_os = "macos")]
                        awaiting_frame: None,
                        quality: wanted.quality,
                        fps: wanted.fps,
                        format: wanted.format,
                        budget_size,
                        encoder: Some(candidate.capability.backend),
                        capture: desktop.as_ref().map_or("DXGI", |d| d.backend_name()).into(),
                    };
                    publication.send_if_modified(|old| {
                        if *old != state {
                            *old = state;
                            true
                        } else {
                            false
                        }
                    });
                }
                Ok(false) => metrics.transfer_busy += 1,
                Err(error) => {
                    let detail = pipeline
                        .as_ref()
                        .and_then(|pipeline| pipeline.error())
                        .unwrap_or_default();
                    tracing::warn!(%error, %detail, ?candidate_id, "host encode pipeline submit failed; rebuilding");
                    failed.insert(candidate_id);
                    pipeline = None;
                    pipeline_key = None;
                    encoder = None;
                    current = None;
                    need_keyframe(&keyframe, "pipeline_submit_failed");
                }
            }
            continue;
        }
        #[cfg(target_os = "macos")]
        {
            let source = desktop.as_mut().context("缺少擷取來源")?;
            source.lock_screen_allowed = handle.mac_lock_screen_allowed();
            // Leave the latest surface in ScreenCaptureKit while both slots
            // are occupied. Receiving a packet wakes us immediately. Recheck
            // the connection, console and cancellation even on a stalled link.
            if sender.capacity() == 0
                && !sender.is_closed()
                && source.console == capture::Console::current()
                && source.console.can_view(source.lock_screen_allowed)
            {
                if last_frame.is_some_and(|last| last.elapsed() > Duration::from_millis(250))
                    && let Some(encoder::Encoder::Hardware(vt)) = encoder.as_mut()
                    && vt.asynchronous()
                    && vt.both_inputs_pending()
                {
                    // Only drain a stuck encoder, never a busy network queue.
                    vt.finish_synchronously();
                    need_keyframe(&keyframe, "vt_stalled");
                } else {
                    metrics.backpressure_waits += 1;
                    std::thread::park_timeout(Duration::from_millis(u64::from(wait_ms.min(17))));
                }
                continue;
            }
        }
        // ScreenCaptureKit wakes us immediately on motion, blanking, or suspension.
        // An extra timeout halfway to an idle repeat only polls an unchanged display.
        #[cfg(target_os = "macos")]
        let wait_ms = if repeat_at.is_some() {
            wait_ms.max(34)
        } else {
            wait_ms
        };
        let captured = desktop.as_mut().context("缺少擷取源")?.next(
            capture_wait_ms(Instant::now(), repeat_at, wait_ms),
            wanted.quality,
            wanted.cursor_capture,
            wanted.color.is_hdr(),
            wanted.maximum,
        );
        metrics.capture.record(capture_started.elapsed());
        let captured = captured?;
        let capture_state = desktop.as_ref().context("缺少擷取源")?;
        *lock(&pointer) = capture_state.cursor.clone();
        if generation != capture_state.generation {
            #[cfg(target_os = "macos")]
            {
                // Retire pending callbacks before accepting another console.
                encoder = None;
                current = None;
                publication.send_if_modified(|state| std::mem::replace(&mut state.visible, false));
            }
            generation = capture_state.generation;
            // 丢弃所有旧帧。下一张新帧到达后由编码器核对设备，尝试复用会话。
            frame_metadata.clear();
            pipeline = None;
            pipeline_key = None;
            cached = None;
            last_frame = None;
            next_frame_at = None;
            transfer = None;
            need_keyframe(&keyframe, "capture_source_changed");
        }
        screen = capture_state.screen.clone();
        // A selected source remains attached during temporary capture loss.
        // Removing its track here can make the receiver unsubscribe and prevent
        // the next capture attempt. Visibility has its own permission report.
        publication.send_if_modified(|state| {
            let changed = state.screen != screen || !state.capturing;
            if state.screen != screen {
                state.screen.clone_from(&screen);
            }
            state.capturing = true;
            changed
        });
        handle.source(&screen, capture_state.backend_name());
        if wanted.color.is_hdr()
            != (requested_hdr && capture_state.hdr_available() && wanted.format.depth == 10)
        {
            // Capture recovery or source refresh changed the effective format.
            // Rebuild preprocessing/encoder before admitting this frame.
            cached = None;
            continue;
        }
        if !capture_state.available {
            cached = None;
            publication.send_if_modified(|state| {
                if state.visible {
                    state.visible = false;
                    true
                } else {
                    false
                }
            });
            std::thread::sleep(Duration::from_millis(20));
            continue;
        }
        let frame = match captured {
            Some(frame) => {
                last_change = Instant::now();
                metrics.new_frames += u64::from(frame.is_new);
                // 门户那种从合成器池子里借来的显存帧不能留「上一帧」：池子本来就
                // 浅，攥着不放合成器就没得写，它报 `Out of buffers` 之后整条流会
                // 重来、一路退到共享内存。wlr 的显存缓冲是我们自己分配的，留一份
                // 不影响合成器，静态屏上还得靠它发保活帧，所以照旧缓存。
                if frame.cacheable() {
                    cached = Some(frame.clone());
                }
                frame
            }
            None => {
                metrics.empty_captures += 1;
                let Some(mut frame) = cached.clone() else {
                    continue;
                };
                let now = Instant::now();
                if repeat_at.is_some_and(|at| now < at) {
                    continue;
                }
                frame.captured = now;
                frame.is_new = false;
                frame
            }
        };
        // AcquireNextFrame 按桌面刷新率交付，目标帧率更低时在这里按时间戳丢弃，
        // 不能靠抓帧前 sleep 来限速，否则会稳定错过 vblank。截止时间按周期累加，
        // 144Hz 屏上 60fps 才不会掉到 48fps。
        if capture_fps < screen.fps {
            let period = Duration::from_secs_f64(1.0 / f64::from(capture_fps));
            if next_frame_at.is_some_and(|at| frame.captured < at) {
                continue;
            }
            next_frame_at = Some(match next_frame_at {
                Some(at) if at + period > frame.captured => at + period,
                _ => frame.captured + period,
            });
        }
        let peak = transport
            .picture_rate(frame.is_new || keyframe.load(Ordering::Acquire), quiet)
            .min(bounds.media_maximum());
        // A zero/tiny allocation is a transport pause, not an encoder failure.
        // Do not fabricate bandwidth by clamping it back to a quality floor.
        let codec_minimum = crate::features::host::parameters::MIN_ENCODER_RATE;
        if peak < codec_minimum {
            continue;
        }
        // 发送队列满时在编码前就把这一帧丢掉，而不是编完了再丢：编完再丢会丢掉
        // 下游正在引用的参考帧，而主控那边没有 RTP 丢包、不会请求关键帧。队列
        // 只有这个线程往里放，编码期间容量只增不减，所以这里放行就不会再失败。
        anyhow::ensure!(!sender.is_closed(), "畫面傳送佇列已關閉");
        // The two shared slots already bound latency. A slow completion
        // must not serialize the next half second of capture. Never let a
        // cached keep-alive occupy the last slot ahead of real motion.
        #[cfg(target_os = "macos")]
        if !frame.is_new && sender.capacity() == 1 && !keyframe.load(Ordering::Acquire) {
            continue;
        }
        if sender.capacity() == 0 {
            metrics.send_drops += 1;
            continue;
        }
        // 以帧自己为准：后端重建（换屏、换光标设置）之后可能没切回来，也可能这一帧
        // 走的是「上一帧原样再发」，编码器要跟着它走，不然一个喂显存帧、一个等系统内存帧。
        let zero_copy = frame.hardware_image();
        let size = output_size(frame.width, frame.height, wanted.quality);
        // 采集源可能刚被换掉（GDI↔DXGI 恢复），设备要按这一帧所属的采集源取。
        let (source_adapter, source_handle) = {
            let source = desktop.as_ref().context("缺少擷取源")?;
            (source.screen.adapter, source.device.clone())
        };
        let (source_device, device) =
            match select_device(&source_handle, source_adapter, &mut encoding_device) {
                Ok(pair) => pair,
                Err(error) => {
                    tracing::warn!(%error,?candidate_id,"encoder adapter failed");
                    failed.insert(candidate_id);
                    continue;
                }
            };
        // 同一块卡、同一个后端时先试原地重配（目前只有 QSV 会答 true）：尺寸变了
        // 不必拆掉重建整个驱动会话。零拷贝那一维必须没变——它换的是编码器吃哪种帧，
        // 那种变化只能重建。
        let stream = (size, (candidate_id, wanted.color), zero_copy, generation);
        if current.is_some_and(|(_, old_candidate, old_zero_copy, _)| {
            current != Some(stream)
                && old_zero_copy == zero_copy
                && old_candidate.0.0 == candidate_id.0
                && old_candidate.0.1 == candidate_id.1
        }) && let Some(active) = encoder.as_mut()
        {
            let rate = crate::features::host::format::Rate {
                target: peak,
                peak,
                fps: wanted.fps,
                quality: wanted.quality,
                quality_target,
            };
            match active.reconfigure_stream(&device, size, wanted.format, rate, wanted.color) {
                Ok(true) => {
                    handle.encoder(
                        active.implementation(),
                        active.maximum_size(),
                        &screen,
                        desktop.as_ref().context("缺少擷取源")?.backend_name(),
                    );
                    current = Some(stream);
                    frame_metadata.clear();
                    encode_errors = 0;
                    need_keyframe(&keyframe, "stream_reconfigured");
                }
                Ok(false) => {}
                Err(error) => {
                    tracing::warn!(%error, ?size, ?candidate_id, "host encoder stream reconfiguration rejected; rebuilding candidate")
                }
            }
        }
        if current != Some(stream) {
            let rebuilding = Instant::now();
            // Release before replacement to avoid consuming a second driver
            // session solely for a size/candidate transition (T C2D840).
            drop(encoder.take());
            let rate = crate::features::host::format::Rate {
                target: peak,
                peak,
                fps: wanted.fps,
                quality: wanted.quality,
                quality_target,
            };
            let close_ms = rebuilding.elapsed().as_secs_f64() * 1000.;
            let created = if hardware {
                encoder::Encoder::hardware_format_from_frame(
                    candidate.capability.backend,
                    &device,
                    size,
                    wanted.format,
                    rate,
                    wanted.color,
                    &frame.image,
                )
            } else {
                encoder::Encoder::software_format(&device, size, wanted.format, rate)
            };
            // 零拷贝这条链路建不起来（VPP 转不动、滤镜图出错）不算致命：关掉它，
            // 让采集退回系统内存，这一次按普通那条再建一次。下一轮开头会把
            // 采集也切回去，`current` 认得这个变化，编码器会跟着重建。
            let created = match created {
                Err(error) if zero_copy && hardware => {
                    tracing::warn!(%error, "零複製連線建立失敗，退回系統記憶體");
                    // 这里只把「不再试」记下来：`zero_copy` 留着，下一轮开头才会
                    // 真的去让采集切回系统内存，`current` 也才认得出这个变化。
                    zero_copy_allowed = false;
                    // The next Mac capture must reopen in BGRA before an
                    // encoder with BGRA source attributes can consume it.
                    #[cfg(target_os = "macos")]
                    continue;
                    #[cfg(not(target_os = "macos"))]
                    encoder::Encoder::hardware_format(
                        candidate.capability.backend,
                        &device,
                        size,
                        wanted.format,
                        rate,
                        wanted.color,
                    )
                }
                other => other,
            };
            encoder = match created {
                Ok(created) => {
                    tracing::info!(
                        ?size,
                        ?candidate_id,
                        close_ms,
                        elapsed_ms = rebuilding.elapsed().as_secs_f64() * 1000.,
                        "host encoder replacement completed"
                    );
                    handle.encoder(
                        created.implementation(),
                        created.maximum_size(),
                        &screen,
                        desktop.as_ref().context("缺少擷取源")?.backend_name(),
                    );
                    Some(created)
                }
                Err(error) => {
                    tracing::warn!(%error,?candidate_id,"host encoder initialization failed; disabling this candidate");
                    failed.insert(candidate_id);
                    encoder = None;
                    cached = None;
                    current = None;
                    continue;
                }
            };
            current = Some(stream);
            frame_metadata.clear();
            encode_errors = 0;
            need_keyframe(&keyframe, "encoder_created");
        }
        let active_encoder = encoder.as_mut().context("缺少編碼器")?;
        let needs_transfer = device != source_device;
        let transfer_started = Instant::now();
        let prepared = (|| -> Result<Option<crate::features::host::transfer::Delivery>> {
            if !needs_transfer {
                return Ok(None);
            }
            if transfer
                .as_ref()
                .is_none_or(|t| !t.matches(&source_device, &device, &frame))
            {
                transfer = Some(crate::features::host::transfer::Transfer::new(
                    &source_device,
                    &device,
                    &frame,
                )?);
            }
            transfer
                .as_mut()
                .unwrap()
                .copy(&frame, || !encode_cancel.load(Ordering::Acquire))
        })();
        if needs_transfer {
            metrics.transfer.record(transfer_started.elapsed());
        }
        if needs_transfer && prepared.as_ref().is_ok_and(|frame| frame.is_none()) {
            metrics.transfer_busy += 1;
            continue;
        }
        let encoded = (|| -> Result<_> {
            // Delivery failures share the source-loss/candidate-recovery exits.
            let delivery = prepared?;
            let rate_started = Instant::now();
            let reconfigured = active_encoder.configure_rate(crate::features::host::format::Rate {
                target: peak,
                peak,
                fps: wanted.fps,
                quality: wanted.quality,
                quality_target,
            });
            metrics.rate.record(rate_started.elapsed());
            if reconfigured? {
                need_keyframe(&keyframe, "rate_reconfigured");
            }
            // Network requests are rate-limited at their RTCP entry. Explicit
            // quality/source controls and failed inputs must not wait 600ms.
            let force = keyframe.swap(false, Ordering::AcqRel);
            let encode_started = Instant::now();
            let timestamp = (frame.captured.duration_since(started).as_nanos() / 100) as i64;
            // Keep the stream clock monotonic across idle repeats. For actual
            // motion include WindowServer-to-consumer time in RTP video timing.
            let captured = frame.captured;
            #[cfg(target_os = "macos")]
            let captured = if frame.is_new {
                frame.displayed
            } else {
                captured
            };
            #[cfg(target_os = "macos")]
            if !force
                && last_frame.is_some()
                && !needs_transfer
                && matches!(frame.image, capture::Image::Surface { .. })
                && last_diagnostics
                    .as_ref()
                    .is_some_and(|d| d.fps == wanted.fps && d.size == size)
                && publication.borrow().quality == wanted.quality
                && let encoder::Encoder::Hardware(vt) = active_encoder
                && vt.asynchronous()
            {
                // The first frame and explicit keyframes take the synchronous
                // path below, so publication still requires a verified picture.
                // Each delta reserves capacity before touching reference state.
                let slot = sender
                    .clone()
                    .try_reserve_owned()
                    .map_err(|_| anyhow::anyhow!("畫面傳送佇列無法保留位置"))?;
                let stats = completed.clone();
                let keyframe = keyframe.clone();
                let cancelled = encode_cancel.clone();
                let is_new = frame.is_new;
                vt.submit_delta(&frame.image, timestamp, move |result| {
                    if cancelled.load(Ordering::Acquire) {
                        return;
                    }
                    let Some(mut output) = result else {
                        tracing::warn!(
                            "VideoToolbox callback failed, reverting to synchronous encoding"
                        );
                        need_keyframe(&keyframe, "vt_async_failed");
                        return;
                    };
                    let encode_finished = Instant::now();
                    let elapsed = encode_finished.duration_since(encode_started);
                    output.is_new = is_new;
                    output.timing = Some(encoder::FrameTiming {
                        captured,
                        encode_started,
                        encode_finished,
                    });
                    {
                        let mut stats = lock(&stats);
                        stats.encoded += 1;
                        stats.encoded_bytes += output.data.len() as u64;
                        stats.encode_count += 1;
                        stats.encode_total += elapsed;
                        stats.encode_max = stats.encode_max.max(elapsed);
                        if output.keyframe {
                            stats.keyframes += 1;
                            stats.scene_keyframes += 1;
                            stats.keyframe_bytes += output.data.len() as u64;
                        }
                    }
                    slot.send(output);
                })?;
                return Ok((Vec::new(), false, Instant::now()));
            }
            frame_metadata.insert(
                timestamp,
                (captured, encode_started, frame.is_new, frame.hdr_metadata),
            );
            while frame_metadata.len() > 2048 {
                frame_metadata.pop_first();
            }
            let encoded = active_encoder.encode_cancellable(
                delivery.as_ref().map_or(&frame.image, |d| &d.frame.image),
                timestamp,
                force,
                &encode_cancel,
            );
            metrics.encode.record(encode_started.elapsed());
            let encoded = encoded?;
            for output in &encoded {
                if let Some(actual) = crate::media::video_format::parse_stream_format(
                    output.format.codec.media(),
                    &output.data,
                ) {
                    anyhow::ensure!(
                        actual.chroma_format_idc == output.format.chroma
                            && actual.bit_depth_luma == output.format.depth
                            && actual.bit_depth_chroma == output.format.depth
                            && (actual.visible_width, actual.visible_height) == size,
                        "編碼器實際輸出偏離協商格式"
                    );
                    // An aligned-only AV1 encoder pads the picture and only
                    // declares its real size; a receiver that cannot crop
                    // would present the padding and misplace the pointer.
                    if output.format.codec == crate::features::host::format::Codec::Av1
                        && !negotiated.av1_visible_size
                        && (actual.coded_width, actual.coded_height) != size
                    {
                        return Err(encoder::SwitchCandidate(format!(
                            "遠端不支援裁剪 AV1 對齊補邊（編碼 {}×{}，畫面 {}×{}）",
                            actual.coded_width, actual.coded_height, size.0, size.1
                        ))
                        .into());
                    }
                }
            }
            Ok((encoded, force, Instant::now()))
        })();
        metrics.work.record(iteration_started.elapsed());
        if cancel.is_cancelled() || !handle.requested() {
            break;
        }
        let (encoded, force, encode_finished) = match encoded {
            Ok(encoded) => {
                encode_errors = 0;
                encoded
            }
            Err(error) => {
                if capture::device_lost(&source_device) {
                    tracing::warn!(%error,"capture graphics device was removed; recreating selected source");
                    encoder = None;
                    pipeline = None;
                    pipeline_key = None;
                    current = None;
                    cached = None;
                    desktop = None;
                    transfer = None;
                    encoding_device = None;
                    last_frame = None;
                    next_frame_at = None;
                    publication.send_if_modified(|state| {
                        if state.visible {
                            state.visible = false;
                            true
                        } else {
                            false
                        }
                    });
                    need_keyframe(&keyframe, "device_lost");
                    continue;
                }
                encode_errors += 1;
                tracing::warn!(%error,hardware,consecutive=encode_errors,"host encoding failed");
                need_keyframe(&keyframe, "encode_failed");
                std::thread::sleep(Duration::from_secs_f64(1.0 / f64::from(wanted.fps)));
                if encode_errors >= 10
                    || error.downcast_ref::<encoder::SwitchCandidate>().is_some()
                    || capture::device_lost(&device)
                {
                    // T C2C610: disable the failed candidate. Do not endlessly
                    // reopen that same encoder after its consecutive failures.
                    #[cfg(target_os = "macos")]
                    if zero_copy && hardware {
                        // Retry the same codec with BGRA once if VT accepted
                        // the NV12 configuration but rejected its surfaces.
                        zero_copy_allowed = false;
                    } else {
                        failed.insert(candidate_id);
                    }
                    #[cfg(not(target_os = "macos"))]
                    failed.insert(candidate_id);
                    encoder = None;
                    pipeline = None;
                    pipeline_key = None;
                    current = None;
                    cached = None;
                    last_frame = None;
                }
                continue;
            }
        };
        metrics.encoded_frames += encoded.len() as u64;
        metrics.bitrate = peak;
        for frame in &encoded {
            metrics.encoded_bytes += frame.data.len() as u64;
            if frame.keyframe {
                metrics.keyframes += 1;
                metrics.keyframe_bytes += frame.data.len() as u64;
                // 没被要求却出了关键帧，只可能来自编码器自己的场景切换判定。
                if force {
                    metrics.forced_keyframes += 1;
                } else {
                    metrics.scene_keyframes += 1;
                }
                tracing::debug!(
                    bytes = frame.data.len(),
                    forced = force,
                    bitrate_bps = peak,
                    "host keyframe encoded"
                );
            }
        }
        if force && !encoded.iter().any(|frame| frame.keyframe) {
            need_keyframe(&keyframe, "force_retry");
        }
        last_frame = Some(frame.captured);
        last_repeat_tick = if frame.is_new { None } else { repeat_at };
        if !encoded.is_empty() {
            let diagnostics = super::super::ActiveEncoding {
                preferred_gpu: negotiated.preference().0,
                preferred_codec: negotiated.preference().1,
                selection: negotiated.selection_reason(&candidate.capability, !failed.is_empty()),
                backend: candidate.capability.backend,
                adapter: candidate.capability.adapter,
                format: wanted.format,
                size,
                fps: wanted.fps,
                fps_override: wanted.fps_override,
                target_bps: peak,
                bitrate_override_bps: wanted.bitrate_override_bps,
                path: active_encoder.path().to_owned(),
            };
            if last_diagnostics.as_ref() != Some(&diagnostics) {
                handle.video(Some(diagnostics.clone()));
                last_diagnostics = Some(diagnostics);
            }
            let mut active = lock(&config);
            if active.revision == wanted.revision {
                active.reported_quality = wanted.quality;
            }
            let state = Published {
                screen: screen.clone(),
                capturing: true,
                visible: true,
                #[cfg(target_os = "macos")]
                console: capture_state.console,
                #[cfg(target_os = "macos")]
                awaiting_frame: Some(encoded[0].timestamp_100ns),
                quality: wanted.quality,
                fps: wanted.fps,
                format: wanted.format,
                budget_size,
                encoder: Some(candidate.capability.backend),
                capture: desktop.as_ref().map_or("DXGI", |d| d.backend_name()).into(),
            };
            publication.send_if_modified(|old| {
                #[cfg(target_os = "macos")]
                let state =
                    if old.visible && old.console == state.console && old.screen == state.screen {
                        Published {
                            awaiting_frame: old.awaiting_frame,
                            ..state
                        }
                    } else {
                        state
                    };
                if *old != state {
                    *old = state;
                    true
                } else {
                    false
                }
            });
        }
        for mut frame in encoded {
            if let Some((captured, input_started, is_new, metadata)) =
                frame_metadata.remove(&frame.timestamp_100ns)
            {
                frame.is_new = is_new;
                frame.color.hdr_metadata = if frame.color.transfer == 16 {
                    metadata
                } else {
                    None
                };
                frame.timing = Some(encoder::FrameTiming {
                    captured,
                    encode_started: input_started,
                    encode_finished,
                });
            }
            // No B frames: older metadata cannot belong to a later output.
            while frame_metadata
                .first_key_value()
                .is_some_and(|(&timestamp, _)| timestamp < frame.timestamp_100ns)
            {
                frame_metadata.pop_first();
            }
            // 前面已经按 capacity 过了闸，编码期间队列只会变空，这里不该再满；
            // 真满了就说明丢掉的是别人正在引用的帧，必须马上补关键帧，否则主控
            // 看不到丢包、会一直拿到引用不到的画面。
            match sender.try_send(frame) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(frame)) => {
                    metrics.send_drops += 1;
                    need_keyframe(&keyframe, "send_full_after_encode");
                    drop(frame);
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    anyhow::bail!("畫面傳送佇列已關閉");
                }
            }
        }
    }
    Ok(())
}
