//! Chart-shader regression through the real Apple pipeline.
//!
//! The desktop regression (`scripts/check-block-shaders.py`) needs the desktop
//! CLI, an external FFmpeg and Vulkan, none of which exist on an iOS build. This
//! test renders the same fixtures through `apple_render` (Metal + prpr) on an
//! Apple host, so the shader path that ships in the .ipa is exercised before
//! anyone signs it. `scripts/check-apple-block-shaders.py` builds the fixtures,
//! runs this test and checks the encoded videos with FFmpeg.
use crate::apple_render::{self, RenderRequest};
use crate::render::{RenderConfig, RenderParams};
use prpr::fs;
use std::{
    ops::DerefMut,
    path::{Path, PathBuf},
};

#[allow(clippy::too_many_arguments)]
fn render(
    runtime: &tokio::runtime::Runtime,
    chart: &Path,
    assets: &Path,
    output: &Path,
    fps: u32,
    samples: u32,
    particle: bool,
    disable_effect: bool,
    block_area_ui: bool,
    dim: Option<f32>,
) {
    let mut config = RenderConfig::default();
    config.resolution = (320, 180);
    config.fps = fps;
    config.sample_count = samples;
    config.particle = particle;
    config.disable_effect = disable_effect;
    config.block_area_ui = block_area_ui;
    config.audio_format = "aac".to_owned();
    config.ending_length = -2.0;
    // The desktop regression hides every HUD element; 噪域 (`ui_block_area`) is
    // the block-area switch itself and has to stay on.
    config.ui_score = false;
    config.ui_combo = false;
    config.ui_name = false;
    config.ui_level = false;
    config.ui_line = false;
    config.ui_pb = false;
    config.ui_pause = false;

    let mut chart_fs = fs::fs_from_file(chart).expect("open the fixture chart");
    let mut info = runtime
        .block_on(fs::load_info(chart_fs.deref_mut()))
        .expect("read the fixture chart info");
    if let Some(dim) = dim {
        info.background_dim = dim;
    }

    let request = RenderRequest {
        params: RenderParams {
            path: chart.to_path_buf(),
            info,
            config,
        },
        output_path: output.to_path_buf(),
        asset_dir: assets.to_path_buf(),
        request_cancel: None,
    };
    apple_render::run(request, |_| {}).expect("the Apple renderer finished");
}

/// Render one fixture on its own thread, exactly like the app: every render
/// runs on a fresh `native-render` thread. Reusing one thread would carry
/// prpr's thread-local GPU caches (the block-effect textures, material
/// handles, HDR scratch target) across miniquad's per-render Metal context
/// swap; the second render then indexes a texture the new context never
/// created.
#[allow(clippy::too_many_arguments)]
fn render_on_fresh_thread(
    chart: &Path, assets: &Path, output: &Path, fps: u32, samples: u32,
    particle: bool, disable_effect: bool, block_area_ui: bool, dim: Option<f32>,
) {
    let chart = chart.to_path_buf();
    let assets = assets.to_path_buf();
    let output = output.to_path_buf();
    std::thread::Builder::new()
        .name("apple-shader-fixture".into())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("build a tokio runtime");
            let _guard = runtime.enter();
            render(&runtime, &chart, &assets, &output, fps, samples, particle, disable_effect, block_area_ui, dim);
        })
        .expect("spawn the fixture render thread")
        .join()
        .expect("the fixture render thread panicked");
}

#[test]
fn apple_metal_block_shader_fixtures() {
    let chart = PathBuf::from(std::env::var("PHI_TKC_APPLE_SHADER_CHART").expect("PHI_TKC_APPLE_SHADER_CHART"));
    let hit_chart = PathBuf::from(std::env::var("PHI_TKC_APPLE_SHADER_HIT_CHART").expect("PHI_TKC_APPLE_SHADER_HIT_CHART"));
    let fragcoord_chart = PathBuf::from(
        std::env::var("PHI_TKC_APPLE_SHADER_FRAGCOORD_CHART").expect("PHI_TKC_APPLE_SHADER_FRAGCOORD_CHART"),
    );
    let assets = PathBuf::from(std::env::var("PHI_TKC_APPLE_SHADER_ASSETS").expect("PHI_TKC_APPLE_SHADER_ASSETS"));
    let out = PathBuf::from(std::env::var("PHI_TKC_APPLE_SHADER_OUT").expect("PHI_TKC_APPLE_SHADER_OUT"));
    std::fs::create_dir_all(&out).expect("create the output directory");

    // The same three cases scripts/check-block-shaders.py renders on the desktop.
    render_on_fresh_thread(&chart, &assets, &out.join("test-0.mp4"), 15, 1, false, false, false, None);
    render_on_fresh_thread(&chart, &assets, &out.join("test-1.mp4"), 15, 4, false, false, true, None);
    render_on_fresh_thread(&chart, &assets, &out.join("test-2.mp4"), 15, 4, false, true, false, None);
    // Off-centre hit placement: particles must land on the chart viewport.
    render_on_fresh_thread(&hit_chart, &assets, &out.join("hit-off.mp4"), 30, 4, false, false, true, Some(0.95));
    render_on_fresh_thread(&hit_chart, &assets, &out.join("hit-on.mp4"), 30, 4, true, false, true, Some(0.95));
    // 噪域 derives its uv from gl_FragCoord, so the Metal conversion has to
    // keep GLSL's bottom-left origin or every noise skin renders mirrored.
    render_on_fresh_thread(&fragcoord_chart, &assets, &out.join("fragcoord.mp4"), 15, 1, false, false, false, None);
}