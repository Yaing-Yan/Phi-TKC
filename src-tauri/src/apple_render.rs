#[path = "mobile_hdr.rs"]
pub(crate) mod mobile_hdr;
use mobile_hdr::{P010, Transfer};

use crate::{
    apple_frames::{initialize_render_target, MetalFrames},
    apple_lifecycle::RenderActivity,
    apple_media::{AudioCodec, Encoder, ProRes},
    common::RenderProgress,
    render::{build_player, stereo_gains, stereo_pan, AudioFormat, RenderParams},
};
use anyhow::{bail, Context, Result};
use log::info;
use macroquad::{
    prelude::*,
    window::{miniquad_context, Conf},
};
use prpr::{
    config::Mods,
    core::{MSRenderTarget, RhythmComposite, RhythmNoteSelection, RhythmStrip},
    fs,
    scene::{GameMode, GameScene, LoadingScene},
    time::TimeManager,
    ui::{FontArc, TextPainter},
    Main,
};
use sasa::AudioClip;
use std::{
    cell::RefCell,
    ops::DerefMut,
    path::PathBuf,
    rc::Rc,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

const SAMPLE_RATE: usize = 44100;

pub fn build_conf(width: u32, height: u32) -> Conf {
    Conf {
        window_title: "Phi-TK".to_string(),
        window_width: width as i32,
        window_height: height as i32,
        headless: true,
        platform: macroquad::miniquad::conf::Platform {
            rendering_backend: macroquad::miniquad::conf::RenderingBackend::Metal,
            ..Default::default()
        },
        ..Default::default()
    }
}

pub struct RenderRequest {
    pub params: RenderParams,
    pub output_path: PathBuf,
    pub asset_dir: PathBuf,
    pub request_cancel: Option<Arc<AtomicBool>>,
}

pub fn run(request: RenderRequest, on_progress: impl Fn(crate::common::RenderProgress) + 'static) -> Result<crate::common::RenderStats> {
    request.params.config.native_output_extension(true).map_err(anyhow::Error::msg)?;
    let output = crate::output_guard::OutputGuard::new(&request.output_path)?;
    let cancel = request.request_cancel.clone();
    let mut request = request;
    on_progress(RenderProgress::Preparing);
    let _log = crate::apple_platform::start_render_log(request.output_path.with_extension("log"));
    request.output_path = output.path().to_owned();
    normalize_config(&mut request.params.config)?;
    let (vw, vh) = request.params.config.output_resolution()?;
    crate::apple_platform::debug_log(&format!("render: using requested {vw}x{vh}"));
    crate::apple_platform::debug_log(&format!("render: assets={}", request.asset_dir.display()));
    // iPad 7th Gen has 3 GB; refuse a configuration the OS would kill instead
    // of failing half-way through a render. macOS keeps its existing behaviour.
    #[cfg(target_os = "ios")]
    {
        let hdr = Transfer::from_config(&request.params.config).is_some();
        let game = request.params.config.canvas_resolution()?;
        memory_budget::enforce(&request.params.config, game, (vw, vh), hdr)?;
    }
    let conf = build_conf(vw, vh);
    let activity = RenderActivity::begin();
    activity.checkpoint(|| check_canceled(&request.request_cancel), || Ok(()))?;

    let shared: std::sync::Arc<std::sync::Mutex<Option<Result<crate::common::RenderStats>>>> =
        std::sync::Arc::new(std::sync::Mutex::new(None));
    let slot = std::sync::Arc::clone(&shared);
    // Tauri owns UIKit; the renderer creates only an offscreen Metal context.
    objc::rc::autoreleasepool(|| {
        macroquad::Window::from_config(conf, async move {
            let _resources = crate::common::NativeRenderResources;
            set_pc_assets_folder(&request.asset_dir.display().to_string());
            let result = render_async(request, activity, vw, vh, on_progress).await;
            if let Err(error) = &result {
                log::error!("Render failed: {error:?}");
            }
            if let Ok(mut guard) = slot.lock() {
                *guard = Some(result);
            }
            macroquad::window::miniquad_context().request_quit();
        })
    });
    let result = shared
        .lock()
        .ok()
        .and_then(|mut guard| guard.take())
        .unwrap_or_else(|| Err(anyhow::anyhow!("render thread did not report a result")));
    // AVAssetWriter and VideoToolbox cancellation/finalization happen in their
    // Drops during Window teardown, before partial output is unlinked here.
    if result.is_ok() {
        check_canceled(&cancel)?;
        output.commit()?;
    }
    output.cleanup()?;
    result
}

async fn render_async(
    request: RenderRequest,
    activity: RenderActivity,
    vw: u32,
    vh: u32,
    on_progress: impl Fn(crate::common::RenderProgress) + 'static,
) -> Result<crate::common::RenderStats> {
    let process_start = Instant::now();
    let mut phase = process_start;
    macro_rules! mark {
        ($name:literal) => {{
            let elapsed = phase.elapsed().as_secs_f64();
            info!("setup {}: {:.3}s", $name, elapsed);
            phase = Instant::now();
            elapsed
        }};
    }
    let check_cancel = || check_canceled(&request.request_cancel);
    activity.checkpoint(check_cancel, finish_gpu)?;
    let params = request.params;
    let audio_codec = match params.config.requested_audio_format().map_err(anyhow::Error::msg)? {
        AudioFormat::Lpcm(16) => AudioCodec::Pcm16,
        AudioFormat::Lpcm(24) => AudioCodec::Pcm24,
        AudioFormat::Lpcm(32) => AudioCodec::Pcm32,
        AudioFormat::Lpcm(_) => bail!("unsupported LPCM sample depth"),
        AudioFormat::Alac => AudioCodec::Alac24,
        _ => AudioCodec::Aac,
    };
    let transfer = Transfer::from_config(&params.config);
    let prores = ProRes::parse(&params.config.video_codec);
    let alpha = prores.is_some_and(|profile| profile.alpha);
    let (game_width, game_height) = params.config.canvas_resolution()?;
    let path = params.path.clone();
    let font = FontArc::try_from_vec(load_file("font.ttf").await?)?;
    let mut painter = TextPainter::new(font);

    let mut config = params.config.to_config();
    config.hdr_output = transfer.is_some();
    config.transparent_background = alpha;
    config.mods = Mods::AUTOPLAY;
    config.interactive = false;

    let mut info = params.info.clone();
    let mut chart_fs = fs::fs_from_file(&path)?;
    crate::apple_platform::debug_log(&format!(
        "render: path={} chart={:?} music={:?} illustration={:?}",
        path.display(),
        info.chart,
        info.music,
        info.illustration
    ));
    fs::fix_info(chart_fs.deref_mut(), &mut info)
        .await
        .context("failed to infer the chart files")?;
    crate::apple_platform::debug_log(&format!(
        "render: fixed chart={:?} music={:?} illustration={:?}",
        info.chart, info.music, info.illustration
    ));
    let (chart, ..) = GameScene::load_chart(chart_fs.deref_mut(), &info)
        .await
        .context("failed to load the chart")?;
    crate::apple_platform::debug_log("render: chart loaded");
    let music = AudioClip::new(
        chart_fs
            .load_file(&info.music)
            .await
            .with_context(|| format!("failed to read music {:?}", info.music))?,
    )
    .context("failed to decode the chart music")?;
    crate::apple_platform::debug_log("render: music decoded");
    let rhythm_strip = if params.config.rhythm_analysis {
        let cover = chart_fs.load_file(&info.illustration).await?;
        Some(RhythmStrip::from_chart_bytes_with_audio(
            &chart, RhythmNoteSelection::from(&config), &cover, &music, config.rhythm_auto_bpm,
            chart.offset + config.offset + info.offset,
        )?.with_speed(config.rhythm_speed).with_colors(config.rhythm_colors.as_ref()))
    } else { None };
    macro_rules! ld {
        ($path:literal) => {
            AudioClip::new(load_file($path).await?).context(concat!("failed to load ", $path))?
        };
    }
    let ending = ld!("ending.mp3");
    let sfx_click = ld!("click.ogg");
    let sfx_drag = ld!("drag.ogg");
    let sfx_flick = ld!("flick.ogg");

    mark!("chart + audio load");
    let volume_music = config.volume_music;
    let volume_sfx = config.volume_sfx;
    config.volume_music = 0.;
    config.volume_sfx = 0.;

    let track_length = music.length() as f64;
    const O: f64 = LoadingScene::TOTAL_TIME as f64 + GameScene::BEFORE_TIME as f64;
    const A: f64 = 1.0;
    let length = track_length - chart.offset.min(0.) as f64 + 1.;
    let video_length = O + length + A + params.config.ending_length;
    let offset = chart.offset.max(0.);

    let fps = params.config.fps.max(1);
    crate::apple_platform::debug_log(&format!("render: fps={fps}"));
    let fps_f64 = fps as f64;
    let frame_duration = 1.0 / fps_f64;
    let audio_delay = params.config.audio_delay_frames as f64 * frame_duration;

    crate::apple_platform::debug_log(&format!(
        "render: track_length={track_length:.3} chart_offset={:.3} length={length:.3} O={O:.3} A={A} ending={:.3} video_length={video_length:.3}",
        chart.offset, params.config.ending_length
    ));
    if !video_length.is_finite() || video_length <= 0. {
        bail!("render duration must be positive and finite");
    }
    let audio_buffer_length = video_length + audio_delay.abs();
    let mut output = vec![0.0_f32; (audio_buffer_length * SAMPLE_RATE as f64).ceil() as usize * 2];

    on_progress(RenderProgress::Mixing(0.));
    let ratio = 1.0 / SAMPLE_RATE as f64;
    let music_start = Instant::now();
    if volume_music != 0.0 {
        let pos = O - chart.offset.min(0.) as f64 + audio_delay;
        let start_index = (pos * SAMPLE_RATE as f64).round() as usize * 2;
        if start_index < output.len() {
            let output_ptr = output.as_mut_ptr();
            let max_i = (output.len() - start_index) / 2;
            let effective = ((music.length() as f64 * SAMPLE_RATE as f64) as usize).min(max_i);
            let mut time = 0.0_f64;
            for i in 0..effective {
                if i % 16_384 == 0 {
                    check_cancel()?;
                    on_progress(RenderProgress::Mixing(0.6 * i as f32 / effective as f32));
                }
                let frame = music.sample(time as f32).unwrap_or_default();
                unsafe {
                    let idx = start_index + i * 2;
                    *output_ptr.add(idx) += frame.0 * volume_music;
                    *output_ptr.add(idx + 1) += frame.1 * volume_music;
                }
                time += ratio;
            }
        }
    }

    on_progress(RenderProgress::Mixing(0.6));
    info!("music Time:{:?}", music_start.elapsed());
    let mut place = |pos: f64, clip: &AudioClip, volume: f32, pan: f32| {
        let position = (pos * SAMPLE_RATE as f64).round() as usize * 2;
        if position >= output.len() {
            return 0;
        }
        let len = clip.frame_count();
        let output_len = output.len() - position;
        let valid = (output_len / 2).min(len);
        let output_ptr = unsafe { output.as_mut_ptr().add(position) };
        let frames_ptr = clip.frames().as_ptr();
        let (left_gain, right_gain) = stereo_gains(pan);
        for i in 0..valid {
            unsafe {
                let sample = (*frames_ptr.add(i)).0 * volume;
                *output_ptr.add(i * 2) += sample * left_gain;
                *output_ptr.add(i * 2 + 1) += sample * right_gain;
            }
        }
        valid
    };

    let sfx_start = Instant::now();
    if volume_sfx != 0.0 {
        let o_offset = O + offset as f64 + audio_delay;
        let sfx = [
            &sfx_click as *const _,
            &sfx_drag as *const _,
            &sfx_click as *const _,
            &sfx_flick as *const _,
        ];
        let hit_positions = params.config.stereo_enabled.then(||
            chart.note_hit_positions(&config, game_width as f32 / game_height as f32)
        );
        unsafe {
            let mut note_offset = 0;
            for line in chart.lines.iter() {
                for (note_index, note) in line.notes.iter().enumerate() {
                    if note.fake {
                        continue;
                    }
                    let clip = &*sfx[note.kind.order() as usize];
                    let pan = hit_positions.as_ref().map_or(0.0, |positions| {
                        stereo_pan(positions[note_offset + note_index].x, params.config.stereo_strength)
                    });
                    place(o_offset + note.time as f64, clip, volume_sfx, pan);
                }
                note_offset += line.notes.len();
            }
        }
    }

    info!("sfx Time:{:?}", sfx_start.elapsed());
    let mut pos = O + length + A + audio_delay;
    info!("Ending music start: {:.6}s", pos);
    if params.config.ending_length > 0.1 {
        while place(pos, &ending, volume_music, 0.0) != 0 {
            pos += ending.length() as f64;
        }
    }
    on_progress(RenderProgress::Mixing(0.85));
    mark!("mixing");
    activity.checkpoint(check_cancel, finish_gpu)?;

    let sample_rate = params.config.target_audio.max(8000) as usize;
    let ss = if params.config.disable_loading { O } else { 0.1 };
    let first_frame = (ss * sample_rate as f64).round() as usize;
    let last_frame = (video_length * sample_rate as f64) as usize;
    let pcm = mix_to_pcm(&output, SAMPLE_RATE, sample_rate, first_frame..last_frame,
        audio_codec.bits_per_sample(), check_cancel)?;
    drop(output);
    let frames = pcm.len() / audio_codec.bytes_per_frame();
    anyhow::ensure!(frames > 0, "render duration contains no audio frames");
    let audio = pcm.as_slice();
    let audio_log = match audio_codec {
        AudioCodec::Aac => "AAC 192 kb/s".to_owned(),
        AudioCodec::Alac24 => "ALAC 24-bit".to_owned(),
        codec => format!("LPCM {}-bit", codec.bits_per_sample()),
    };
    crate::apple_platform::debug_log(&format!(
        "audio: {audio_log}, {sample_rate} Hz stereo, {frames} frames ({:.3}s), skipped {ss:.3}s",
        frames as f64 / sample_rate as f64,
    ));

    on_progress(RenderProgress::Mixing(1.));
    on_progress(RenderProgress::Preparing);
    let bitrate = if prores.is_some() { 0 } else { bitrate_bps(&params.config)? };
    activity.checkpoint(check_cancel, finish_gpu)?;
    crate::mobile_diagnostics::record_render_stage(&format!("opening Apple media writer ({audio_log})"));
    let mut encoder = Encoder::new_with_audio(
        &request.output_path,
        vw,
        vh,
        fps,
        bitrate,
        sample_rate as u32,
        transfer,
        prores,
        params.config.color_space.eq_ignore_ascii_case("srgb"),
        audio_codec,
    ).with_context(|| format!("creating Apple media writer ({audio_log})"))?;
    let size = (game_width, game_height);
    let target = Rc::new(if transfer.is_some() {
        MSRenderTarget::new_hdr(size, 1)
    } else if prores.is_some() {
        MSRenderTarget::new_rgba(size, params.config.sample_count)
    } else {
        MSRenderTarget::new(size, params.config.sample_count)
    });
    let rhythm = if transfer.is_some() {
        RhythmComposite::new_hdr_with_settings(game_width, game_height, rhythm_strip, 1, alpha, config.hdr_settings.rhythm.clone())?
    } else {
        RhythmComposite::new_with_alpha(game_width, game_height, rhythm_strip, 1, alpha)?
    };
    let mut hdr = transfer.filter(|_| prores.is_none()).map(|transfer| P010::new(vw, vh, transfer));
    let mut p010 = if hdr.is_some() { vec![0; vw as usize * vh as usize * 3] } else { Vec::new() };
    initialize_render_target(
        miniquad_context()
            .metal_context()
            .context("Metal context is unavailable")?,
        target.input().render_pass,
    );
    let my_time = Rc::new(RefCell::new(0.));
    let tm = TimeManager::manual(Box::new({
        let clock = Rc::clone(&my_time);
        move || *clock.borrow()
    }));
    let player = build_player(&params.config).await?;
    let skip = (ss * fps_f64 - 1e-6).ceil().max(0.) as u64;
    let frames = (video_length * fps_f64).ceil() as u64;
    let output_frames = frames.saturating_sub(skip);
    if output_frames == 0 {
        bail!("render duration contains no output frames");
    }
    crate::render::set_background_video_interval(&mut config, fps, skip, frames);
    let mut main = Main::new(
        Box::new(
            LoadingScene::new(
                GameMode::Normal,
                info.clone(),
                config,
                chart_fs,
                Some(player),
                None,
                None,
            )
            .await?,
        ),
        tm,
        {
            let target = Rc::clone(&target);
            move || Some(target.input())
        },
    )
    .await?;
    main.top_level = false;
    main.viewport = Some((0, 0, game_width as i32, game_height as i32));
    main.update()?;
    let metal = miniquad_context()
        .metal_context()
        .context("Metal context is unavailable")?;
    let mut gpu_frames = match prores {
        Some(profile) => MetalFrames::new_with_prores(metal, vw, vh, profile, transfer)?,
        None => MetalFrames::new(metal, vw, vh)?,
    };
    let mut fps_timer = Instant::now();
    let mut fps_frames = 0;
    let mut realtime_fps = 0.;
    let render_start = fps_timer;
    on_progress(RenderProgress::Encoding { fraction: 0., fps: 0. });
    for frame in 0..frames {
        objc::rc::autoreleasepool(|| -> Result<()> {
            if prepare_encoder(
                &activity,
                &mut gpu_frames,
                &mut encoder,
                audio,
                check_cancel,
            )? {
                fps_timer = Instant::now();
                fps_frames = encoder.encoded_frames();
                realtime_fps = 0.;
            }
            *my_time.borrow_mut() = frame as f64 * frame_duration;
            if frame != 0 {
                main.update()?;
            }
            if frame < skip {
                return Ok(());
            }
            unsafe { get_internal_gl() }
                .quad_gl
                .render_pass(Some(target.input().render_pass));
            if alpha {
                clear_background(BLANK);
            }
            main.render(&mut painter)?;
            let rendered = rhythm.compose(0, &target,
                main.scenes.last().and_then(|scene| scene.chart_time()), &mut painter);
            unsafe { get_internal_gl() }.flush();
            let texture = rendered.texture.raw_miniquad_texture_handle();
            let output_index = frame - skip;
            gpu_frames.drain_ready(&mut encoder, audio)?;
            if gpu_frames.at_capacity() {
                gpu_frames.drain_one(&mut encoder, audio)?;
            }
            // The pool bounds both queues. Drain a completed GPU lease before
            // acquiring the next one; VT owns every surface after frame_pixel.
            let pixel = loop {
                if prepare_encoder(
                    &activity,
                    &mut gpu_frames,
                    &mut encoder,
                    audio,
                    check_cancel,
                )? {
                    fps_timer = Instant::now();
                    fps_frames = encoder.encoded_frames();
                    realtime_fps = 0.;
                }
                match encoder.pixel_buffer(audio) {
                    Ok(pixel) => break pixel,
                    Err(_) if encoder.needs_resume()? => continue,
                    Err(error) => return Err(error),
                }
            };
            if let Some(hdr) = &mut hdr {
                texture.read_pixels(miniquad_context(), &mut hdr.rgba);
                hdr.convert(&mut p010);
                encoder.write_hdr_pixel(&pixel, &p010)?;
                encoder.frame_pixel(pixel, output_index, audio)?;
            } else {
                gpu_frames
                .enqueue(
                    miniquad_context()
                        .metal_context()
                        .context("Metal context is unavailable")?,
                    texture,
                    pixel,
                    output_index,
                )
                .with_context(|| {
                    format!(
                        "Metal video frame {output_index}/{output_frames}, {vw}x{vh} @ {fps} fps"
                    )
                })?;
            }
            let encoded = encoder.encoded_frames();
            let elapsed = fps_timer.elapsed();
            if elapsed >= Duration::from_millis(250) {
                realtime_fps = (encoded - fps_frames) as f64 / elapsed.as_secs_f64();
                fps_frames = encoded;
                fps_timer = Instant::now();
            }
            on_progress(RenderProgress::Encoding { fraction: encoded as f32 / output_frames as f32, fps: realtime_fps });
            Ok(())
        })?;
    }
    on_progress(RenderProgress::Finalizing);
    loop {
        prepare_encoder(
            &activity,
            &mut gpu_frames,
            &mut encoder,
            audio,
            check_cancel,
        )?;
        gpu_frames.drain_all(&mut encoder, audio)?;
        if encoder
            .try_finish(audio)
            .context("Apple media finalization")?
        {
            break;
        }
    }
    let encoding_seconds = render_start.elapsed().as_secs_f64();
    let average_fps = output_frames as f64 / encoding_seconds.max(1e-9);
    info!(
        "Metal export complete: {output_frames} frames in {encoding_seconds:.2}s ({average_fps:.1} fps, including encoder drain)"
    );
    Ok(crate::common::RenderStats {
        frames: output_frames,
        duration: process_start.elapsed().as_secs_f64(),
    })
}

fn check_canceled(cancel: &Option<Arc<AtomicBool>>) -> Result<()> {
    if cancel
        .as_ref()
        .is_some_and(|value| value.load(Ordering::Relaxed))
    {
        bail!("render canceled");
    }
    Ok(())
}

fn finish_gpu() -> Result<()> {
    unsafe { get_internal_gl() }.flush();
    miniquad_context()
        .metal_context()
        .context("Metal context is unavailable")?
        .try_finish()
        .map_err(anyhow::Error::msg)
}

fn prepare_encoder(
    activity: &RenderActivity,
    frames: &mut MetalFrames,
    encoder: &mut Encoder,
    audio: &[u8],
    check_cancel: impl Fn() -> Result<()> + Copy,
) -> Result<bool> {
    let mut resumed = false;
    let mut retry_since = Instant::now();
    loop {
        if activity.checkpoint(check_cancel, || {
            frames.wait_all()?;
            finish_gpu()?;
            encoder.suspend(audio)?;
            frames.defer_all(encoder, audio)
        })? {
            resumed = true;
            retry_since = Instant::now();
        }
        if !encoder.needs_resume()? {
            return Ok(resumed);
        }
        frames.wait_all()?;
        finish_gpu()?;
        encoder.suspend(audio)?;
        frames.defer_all(encoder, audio)?;
        encoder.resume(audio)?;
        if !encoder.needs_resume()? {
            return Ok(true);
        }
        // Activation and VideoToolbox availability can arrive separately. A
        // foreground retry never advances the chart or its output frame index.
        check_cancel()?;
        anyhow::ensure!(
            retry_since.elapsed().as_secs() < 30,
            "VideoToolbox session is still unavailable in the foreground"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// Resample directly into the selected stereo PCM representation, after
/// choosing the same trim interval as the video. Do not quantize to i16 first.
fn mix_to_pcm(
    input: &[f32],
    from: usize,
    to: usize,
    keep: std::ops::Range<usize>,
    bits: u32,
    check_cancel: impl Fn() -> Result<()>,
) -> Result<Vec<u8>> {
    anyhow::ensure!(matches!(bits, 16 | 24 | 32), "invalid Apple PCM depth");
    let frames = input.len() / 2;
    let ratio = from as f64 / to as f64;
    let out_frames = (frames as f64 / ratio) as usize;
    let start = keep.start.min(out_frames);
    let end = keep.end.min(out_frames).max(start);
    let bytes_per_sample = (bits / 8) as usize;
    let byte_count = (end - start).checked_mul(bytes_per_sample * 2)
        .context("Apple audio buffer size overflow")?;
    let mut pcm = Vec::new();
    pcm.try_reserve_exact(byte_count).context("allocating Apple PCM buffer")?;
    let scale = ((1u64 << (bits - 1)) - 1) as f64;
    for index in start..end {
        if index % 4096 == 0 { check_cancel()?; }
        let position = index as f64 * ratio;
        let base = position.floor() as usize;
        let frac = (position - base as f64) as f32;
        let next = (base + 1).min(frames - 1);
        for channel in 0..2 {
            let a = input.get(base * 2 + channel).copied().unwrap_or(0.);
            let b = input[next * 2 + channel];
            let value = (a + (b - a) * frac).clamp(-1., 1.);
            let sample = if bits == 16 {
                // Match the previous AAC source quantization.
                (value * 32767.).round() as i32
            } else {
                (f64::from(value) * scale).round() as i32
            };
            pcm.extend_from_slice(&sample.to_le_bytes()[..bytes_per_sample]);
        }
    }
    check_cancel()?;
    Ok(pcm)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apple_pcm_preserves_stereo_trim_and_low_level_detail() {
        let input = [0.5, -0.5, 1.0 / 131_072., -1.0 / 131_072., 2., -2.];
        let pcm = |bits| mix_to_pcm(&input, 48_000, 48_000, 1..3, bits, || Ok(())).unwrap();
        assert_eq!(pcm(16), [0, 0, 0, 0, 255, 127, 1, 128]);
        assert_eq!(pcm(24), [64, 0, 0, 192, 255, 255, 255, 255, 127, 1, 0, 128]);
        assert_eq!(pcm(32), [0, 64, 0, 0, 0, 192, 255, 255, 255, 255, 255, 127, 1, 0, 0, 128]);
        assert_eq!(mix_to_pcm(&[0., 1., 1., 0.], 1, 2, 1..2, 16, || Ok(())).unwrap(), [0, 64, 0, 64]);
        assert!(mix_to_pcm(&[], 44_100, 48_000, 0..10, 24, || Ok(())).unwrap().is_empty());
    }
}

fn normalize_config(config: &mut crate::render::RenderConfig) -> Result<()> {
    config.target_audio = 48_000;
    if let Some(profile) = ProRes::parse(&config.video_codec) {
        if config.is_hdr() && profile.alpha {
            bail!("HDR output is not supported with alpha ProRes profiles");
        }
        return Ok(());
    }
    if config.bitrate.trim().is_empty() || config.bitrate_control.eq_ignore_ascii_case("CRF") {
        config.bitrate = "8M".to_owned();
    }
    config.bitrate_control = "CBR".to_owned();
    config.video_codec = if config.is_hdr() { "hevc" } else { "h264" }.to_owned();
    bitrate_bps(config)?;
    Ok(())
}

fn bitrate_bps(config: &crate::render::RenderConfig) -> Result<u32> {
    let value = parse_bitrate_bps(&config.bitrate).context("invalid target bitrate")?;
    if !(200_000.0..=i32::MAX as f64).contains(&value) {
        bail!("target bitrate must be between 200000 and {} bps", i32::MAX);
    }
    Ok(value.round() as u32)
}

fn parse_bitrate_bps(raw: &str) -> Option<f64> {
    let s = raw.trim().to_ascii_lowercase().replace(' ', "");
    if s.is_empty() {
        return None;
    }
    let (num, mult) = if let Some(v) = s.strip_suffix("kbps") {
        (v, 1e3)
    } else if let Some(v) = s.strip_suffix("mbps") {
        (v, 1e6)
    } else if let Some(v) = s.strip_suffix("bps") {
        (v, 1.0)
    } else if let Some(v) = s.strip_suffix('k') {
        (v, 1e3)
    } else if let Some(v) = s.strip_suffix('m') {
        (v, 1e6)
    } else {
        (s.as_str(), 1.0)
    };
    if num.is_empty()
        || num.bytes().filter(|&value| value == b'.').count() > 1
        || !num
            .bytes()
            .all(|value| value.is_ascii_digit() || value == b'.')
        || !num.as_bytes().first()?.is_ascii_digit()
        || !num.as_bytes().last()?.is_ascii_digit()
    {
        return None;
    }
    let num: f64 = num.parse().ok()?;
    (num.is_finite() && num > 0.0 && (num * mult).is_finite()).then_some(num * mult)
}

/// Peak-memory model for the Apple native pipeline.
///
/// Every layer stays alive for the whole render: the app's own multisampled
/// target, prpr's chart target, the HDR layer targets, the rhythm composite,
/// the frames handed to the encoder and the chart-driven noise-skin frames.
/// On a 3 GB iPad the OS kills the app long before the GPU runs out of memory,
/// so the iOS build refuses a configuration whose estimate exceeds the budget
/// and says which parameter to lower.
#[allow(dead_code)]
mod memory_budget {
    use crate::render::RenderConfig;
    use anyhow::{bail, Result};

    /// Deliberate ceiling for a 3 GB device: the WebView, the decoded chart
    /// audio and the mixed PCM buffers already take a few hundred megabytes.
    pub const IOS_BUDGET_BYTES: u64 = 768 * 1024 * 1024;
    /// Apple GPUs top out at 4x MSAA.
    pub const IOS_MAX_SAMPLES: u32 = 4;

    const SDR_BYTES: u64 = 4;
    const HDR_BYTES: u64 = 8;
    const DEPTH_BYTES: u64 = 4;
    /// GPU frames MetalFrames keeps in flight plus the encoder's pixel pool.
    const FRAME_BUFFERS: u64 = 6;
    /// Chart-driven frames the app cannot count before parsing: every RPE noise
    /// skin allocates a front/back pair per declared target plus a mask, and a
    /// pair may keep a history frame.
    const CHART_RESERVE_FRAMES: u64 = 6;

    /// One `MSRenderTarget`: two ping-pong textures plus, above 1x, a
    /// multisampled colour and depth pair.
    fn ms_target(pixels: u64, bytes: u64, samples: u64) -> u64 {
        2 * pixels * bytes
            + if samples > 1 {
                pixels * samples * (bytes + DEPTH_BYTES)
            } else {
                0
            }
    }

    pub fn estimate(config: &RenderConfig, game: (u32, u32), output: (u32, u32), hdr: bool) -> u64 {
        let samples = u64::from(config.sample_count.max(1));
        let color = if hdr { HDR_BYTES } else { SDR_BYTES };
        let game_pixels = u64::from(game.0) * u64::from(game.1);
        let output_pixels = u64::from(output.0) * u64::from(output.1);

        // The app's target and prpr's chart target.
        let mut total = 2 * ms_target(game_pixels, color, samples);
        if hdr {
            // background, UI, scene, hit and block layers, plus the line layer
            // that keeps the chart's MSAA.
            total += 5 * ms_target(game_pixels, HDR_BYTES, 1);
            total += ms_target(game_pixels, HDR_BYTES, samples);
            if config.hand_split {
                total += 2 * ms_target(game_pixels, HDR_BYTES, 1);
            }
        }
        total += CHART_RESERVE_FRAMES * game_pixels * color;
        if config.rhythm_analysis {
            // Rhythm composite strip and output targets.
            total += 4 * output_pixels * color;
        }
        total += FRAME_BUFFERS * output_pixels * color;
        if hdr {
            // P010 staging buffer read back on the CPU.
            total += 3 * output_pixels;
        }
        total
    }

    pub fn enforce(
        config: &RenderConfig,
        game: (u32, u32),
        output: (u32, u32),
        hdr: bool,
    ) -> Result<()> {
        if config.sample_count > IOS_MAX_SAMPLES {
            crate::apple_platform::debug_log(&format!(
                "render: rejected sample_count={} (iOS maximum is {IOS_MAX_SAMPLES}x)",
                config.sample_count
            ));
            bail!(
                "iOS cannot render with {}-x MSAA; lower the sample count to {IOS_MAX_SAMPLES} or less",
                config.sample_count
            );
        }
        let estimate = estimate(config, game, output, hdr);
        let game_pixels = u64::from(game.0) * u64::from(game.1);
        let mib = |bytes: u64| bytes as f64 / (1024. * 1024.);
        crate::apple_platform::debug_log(&format!(
            "render: memory estimate {:.0} MiB (budget {:.0} MiB) for {}x{} canvas, {}x{} output, {}x MSAA, hdr={hdr}, rhythm={}",
            mib(estimate),
            mib(IOS_BUDGET_BYTES),
            game.0,
            game.1,
            output.0,
            output.1,
            config.sample_count,
            config.rhythm_analysis,
        ));
        if estimate > IOS_BUDGET_BYTES {
            let safe_pixels = IOS_BUDGET_BYTES.saturating_mul(game_pixels) / estimate.max(1);
            bail!(
                "this render needs about {:.0} MiB of render memory, over the {:.0} MiB iOS limit \
                 ({}x{} canvas, {}x MSAA, HDR {}, rhythm analysis {}); lower the resolution to about \
                 {} megapixels or less, reduce MSAA, or turn off HDR or rhythm analysis",
                mib(estimate),
                mib(IOS_BUDGET_BYTES),
                game.0,
                game.1,
                config.sample_count,
                if hdr { "on" } else { "off" },
                if config.rhythm_analysis { "on" } else { "off" },
                safe_pixels as f64 / 1e6,
            );
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn config(samples: u32, rhythm: bool, hand_split: bool) -> RenderConfig {
            let mut config = RenderConfig::default();
            config.sample_count = samples;
            config.rhythm_analysis = rhythm;
            config.hand_split = hand_split;
            config
        }

        #[test]
        fn small_sdr_render_fits_the_budget() {
            assert!(enforce(&config(1, false, false), (320, 180), (320, 180), false).is_ok());
        }

        #[test]
        fn eight_k_multisampled_render_is_refused() {
            assert!(enforce(&config(4, false, false), (7680, 4320), (7680, 4320), false).is_err());
        }

        #[test]
        fn sample_count_above_the_device_maximum_is_refused() {
            assert!(enforce(&config(8, false, false), (320, 180), (320, 180), false).is_err());
        }

        #[test]
        fn hdr_and_rhythm_cost_more_than_plain_sdr() {
            let sdr = estimate(&config(4, false, false), (1920, 1080), (1920, 1080), false);
            let hdr = estimate(&config(4, false, false), (1920, 1080), (1920, 1080), true);
            let rhythm = estimate(&config(4, true, false), (1920, 1080), (1920, 1080), false);
            assert!(hdr > sdr && rhythm > sdr);
        }
    }
}
