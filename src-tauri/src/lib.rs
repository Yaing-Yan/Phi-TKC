// Prevents additional console window on Windows in release, DO NOT REMOVE!!
// #![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

prpr::tl_file!("main" mtl);

mod av1_level;
mod asset_path;
mod frame_handoff;
mod common;
mod chart_archive;
mod gpu_info;
mod encoder_probe;
#[cfg(desktop)]
mod desktop_commands;
#[cfg(desktop)]
pub mod desktop_diagnostics;
#[cfg(desktop)]
mod desktop_storage;
pub mod ipc;
pub mod logger;
mod log_limit;
#[cfg(any(mobile, test, feature = "apple-render-check"))]
mod mobile_diagnostics;
#[cfg(mobile)]
mod mobile_log_commands;
#[cfg(any(target_os = "ios", all(test, unix)))]
mod mobile_native_crash;
mod preview;
#[cfg(any(target_os = "android", target_os = "ios", feature = "apple-render-check"))]
mod native_preview;
mod process_output;
mod output_guard;
mod prores_gpu;
mod render_control;
pub mod render;
pub mod server;
mod server_auth;
mod task;
#[cfg(any(target_os = "ios", feature = "apple-render-check"))]
mod apple_media;
#[cfg(any(target_os = "ios", feature = "apple-render-check"))]
mod apple_frames;
#[cfg(any(target_os = "ios", feature = "apple-render-check"))]
mod apple_prores_gpu;
#[cfg(all(test, feature = "apple-render-check"))]
#[path = "../../scripts/apple-prores-smoke.rs"]
mod apple_prores_smoke;
#[cfg(any(target_os = "ios", feature = "apple-render-check"))]
mod apple_lifecycle;
#[cfg(any(target_os = "ios", feature = "apple-render-check", test))]
mod apple_platform;
#[cfg(any(target_os = "ios", feature = "apple-render-check"))]
mod apple_render;
#[cfg(all(
    test,
    feature = "apple-render-check",
    any(target_os = "macos", target_os = "ios")
))]
#[path = "../../scripts/apple-gpu-smoke.rs"]
mod apple_gpu_smoke;
#[cfg(all(
    test,
    feature = "apple-render-check",
    any(target_os = "macos", target_os = "ios")
))]
#[path = "../../scripts/rhythm-gpu-smoke.rs"]
mod rhythm_gpu_smoke;
#[cfg(all(
    test,
    feature = "apple-render-check",
    any(target_os = "macos", target_os = "ios")
))]
#[path = "../../scripts/apple-block-shader-smoke.rs"]
mod apple_block_shader_smoke;
mod vulkan_encode;
mod vulkan_readback;
mod vulkan_video;

// The Android build renders in-process with the NDK MediaCodec/MediaMuxer
// pipeline instead of spawning `render` + ffmpeg (Android forbids fork/exec).
#[cfg(target_os = "android")]
mod android_media;
#[cfg(all(test, not(target_os = "android")))]
#[path = "android_media_io.rs"]
mod android_media_io_tests;
#[cfg(target_os = "android")]
mod android_preview_hdr;
#[cfg(target_os = "android")]
pub mod android_render;
#[cfg(target_os = "android")]
pub mod android_uri;

use anyhow::{bail, Context, Result};
use common::{ensure_dir, output_dir, respack_dir, CONFIG_DIR, DATA_DIR};
use fs4::tokio::AsyncFileExt;
use gpu_info::get_msaa_sample_counts;
use macroquad::prelude::set_pc_assets_folder;
use prpr::{
    fs::{self, FileSystem},
    info::ChartInfo,
};
use render::{RenderConfig, RenderParams};
use serde::Serialize;
use std::{
    collections::HashMap,
    fs::File,
    future::Future,
    io::{BufRead, BufReader},
    ops::DerefMut,
    path::{Path, PathBuf},
    process::Stdio,
    sync::OnceLock,
    time::SystemTime,
};
use task::{TaskQueue, TaskView};
use tauri::{ipc::InvokeError, Manager, State, WindowEvent};
use tokio::{io::AsyncWriteExt, process::Command};

static ASSET_PATH: OnceLock<PathBuf> = OnceLock::new();
static LOCK_FILE: OnceLock<tokio::fs::File> = OnceLock::new();

#[inline]
async fn wrap_async<R>(f: impl Future<Output = Result<R>>) -> Result<R, InvokeError> {
    f.await.map_err(|e| {
        log::error!("{e:?}");
        InvokeError::from_anyhow(e)
    })
}

pub async fn run_wrapped(f: impl Future<Output = Result<()>>) -> ! {
    if let Err(err) = f.await {
        log::error!("{err:?}");
        std::process::exit(1);
    }
    std::process::exit(0);
}

/// Write a line to logcat (`adb logcat -s Phi-TKC`). On Android the process has no
/// stderr anyone can read, so panics and early-startup failures would otherwise be
/// invisible — this mirrors what Winamin/Phi-TK does on its `android` branch.
#[cfg(target_os = "android")]
fn android_log(message: &str) {
    use std::ffi::CString;

    extern "C" {
        fn __android_log_write(
            prio: i32,
            tag: *const std::os::raw::c_char,
            text: *const std::os::raw::c_char,
        ) -> i32;
    }

    if let Ok(text) = CString::new(message) {
        unsafe {
            __android_log_write(4, b"Phi-TKC\0".as_ptr() as _, text.as_ptr());
        }
    }
}

#[cfg(target_os = "android")]
fn install_panic_logger() {
    std::panic::set_hook(Box::new(|info| {
        android_log(&format!("PANIC {info}"));
    }));
}

/// `miniquad`'s legacy Android backend references an external `quad_main` symbol
/// (`src/native/android.rs`), even though Tauri/wry never calls it. Without a
/// definition the dynamic loader refuses to load `libapp_lib.so`:
///
///   UnsatisfiedLinkError: dlopen failed: cannot locate symbol "quad_main"
///
/// Winamin/Phi-TK's android branch defines it for its native preview; we keep a
/// no-op so the library loads. Nothing in the Tauri app calls it.
#[cfg(target_os = "android")]
#[no_mangle]
pub extern "C" fn quad_main() {}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub async fn run() -> Result<()> {
    #[cfg(not(mobile))]
    logger::init();
    #[cfg(mobile)]
    {
        logger::init();
        #[cfg(target_os = "android")]
        install_panic_logger();
        mobile_diagnostics::install_panic_hook();
    }

    //dynamic cpu core
    let num_workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(num_workers)
        .enable_all()
        .build()?;
    let _guard = rt.enter();

    // Android may hand the process argv values it never asked for (and there is no
    // CLI there anyway); dispatching on them could start a render on the UI thread.
    #[cfg(not(mobile))]
    {
        match std::env::args().skip(1).next().as_deref() {
            Some("render") => {
                run_wrapped(render::main()).await;
            }
            Some("preview") => {
                run_wrapped(preview::main()).await;
            }
            // Not an internal subcommand: fall through to the GUI. On macOS Finder may
            // pass `-psn_...`; CLI flags are handled by main.rs before reaching here.
            _ => {}
        }
    }

    let app = tauri::Builder::default()
        .plugin(tauri_plugin_os::init())
        .plugin(tauri_plugin_fs::init())
        .plugin(tauri_plugin_http::init())
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_chart_picker::init())
        .setup(|app| {
            #[cfg(target_os = "ios")]
            apple_platform::register_app(app.handle().clone());
            #[cfg(any(target_os = "android", target_os = "ios"))]
            let cover_dir = Some(app.path().app_cache_dir()?.join("task-covers"));
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            let cover_dir = None;
            app.manage(TaskQueue::new(cover_dir));
            #[cfg(mobile)]
            {
                let handle = app.handle().clone();
                // Android path resolution and exit-history JNI require the event loop.
                tauri::async_runtime::spawn(async move { let _ = mobile_log_commands::prepare(handle).await; });
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            is_the_only_instance,
            exit_program,
            show_folder,
            show_in_folder,
            preview_chart,
            parse_chart,
            pick_chart,
            pick_chart_folder,
            pick_background_video,
            batch_add_tasks,
            post_render,
            get_tasks,
            cancel_task,
            remove_task,
            get_respacks,
            open_respack_folder,
            get_presets,
            add_preset,
            remove_preset,
            #[cfg(desktop)]
            desktop_commands::desktop_load_settings,
            #[cfg(desktop)]
            desktop_commands::desktop_write_settings,
            #[cfg(desktop)]
            desktop_commands::desktop_logging_status,
            #[cfg(desktop)]
            desktop_commands::desktop_set_logging,
            #[cfg(desktop)]
            desktop_commands::desktop_report_ui_error,
            #[cfg(desktop)]
            desktop_commands::set_log_limit,
            #[cfg(mobile)]
            mobile_log_commands::set_log_limit,
            #[cfg(mobile)]
            mobile_log_commands::mobile_logging_status,
            #[cfg(mobile)]
            mobile_log_commands::mobile_set_logging,
            #[cfg(mobile)]
            mobile_log_commands::mobile_export_log,
            #[cfg(mobile)]
            mobile_log_commands::mobile_acknowledge_crash,
            #[cfg(mobile)]
            mobile_log_commands::mobile_report_ui_error,
            set_rpe_dir,
            unset_rpe_dir,
            get_rpe_charts,
            open_app_folder,
            list_chart_files,
            save_text_file,
            save_binary_file,
            load_chart_illustration,
            extract_rhythm_colors,
            sample_rhythm_color,
            get_msaa_sample_counts,
            render::get_encoder_availability,
            remote_status,
            remote_jobs,
            remote_post_render,
            remote_cancel,
            start_render_server,
            stop_render_server,
            render_server_status,
        ])
        .on_window_event(|_, event| match event {
            //WindowEvent::CloseRequested { api, .. } => {
            WindowEvent::CloseRequested { .. } => {
                /*event
                .window()
                .app_handle()
                .tray_handle()
                .get_item("toggle")
                .set_title(mtl!("tray-show"))
                .unwrap();*/
                exit_program();
                //event.window().hide().unwrap();
                //api.prevent_close();
            }
            _ => {}
        })
        .build(tauri::generate_context!())
        .expect("error while running tauri application");

    let resolver = app.path();
    let exe = std::env::current_exe()?;
    let exe_dir = exe.parent().unwrap();

    let cache_dir = ensure_dir(
        resolver
            .app_cache_dir()
            .unwrap_or_else(|_| exe_dir.to_owned()),
    );
    let lock_file = tokio::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .open(cache_dir.join("app.lock"))
        .await?;
    if lock_file.try_lock_exclusive().is_ok() {
        LOCK_FILE.set(lock_file).unwrap();
    } else {
        log::warn!("Lock failed");
    }

    CONFIG_DIR
        .set(ensure_dir(
            resolver
                .app_config_dir()
                .unwrap_or_else(|_| exe_dir.to_owned()),
        ))
        .unwrap();
    DATA_DIR
        .set(ensure_dir(
            resolver
                .app_data_dir()
                .unwrap_or_else(|_| exe_dir.to_owned()),
        ))
        .unwrap();

    // Resolve the renderer's assets. The layout differs per packaging:
    //   1. normal Tauri bundle / deb / rpm / AppImage -> <resource_dir>/assets
    //   2. legacy Phi-TKC deb -> /usr/lib/ptkc-assets
    //   3. `pnpm tauri dev` -> src-tauri/assets
    //   4. iOS -> resource_dir() is <app>/assets; bundle resources named "assets"
    //      are copied into <app>/assets/assets, while older bundles may be flat.
    //   5. Android -> assets inside the APK are imported by the native renderer.
    let mut candidates: Vec<PathBuf> = Vec::new();
    #[cfg(not(mobile))]
    if exe_dir.join("assets/ending.mp3").is_file() {
        candidates.push(exe_dir.join("assets"));
    }
    if let Ok(dir) = resolver.resource_dir() {
        candidates.push(dir.join("assets"));
        #[cfg(target_os = "ios")]
        candidates.push(dir);
    }
    #[cfg(target_os = "linux")]
    candidates.push(PathBuf::from("/usr/lib/ptkc-assets"));
    candidates.push(exe_dir.join("assets"));
    #[cfg(target_os = "ios")]
    candidates.push(exe_dir.to_owned());
    candidates.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets"));

    if let Some(asset_dir) = asset_path::find_renderer_assets(candidates.iter().cloned()) {
        log::info!("Renderer assets: {}", asset_dir.display());
        ASSET_PATH.set(asset_dir.clone()).ok();
        // Native mobile renderers set this on their own graphics context/thread.
        #[cfg(not(any(target_os = "ios", target_os = "android")))]
        set_pc_assets_folder(&asset_dir.display().to_string());
    } else {
        log::error!("资源目录未找到或缺少字体／音频／资源包，已检查：{candidates:?}");
        // Mobile builds must still start so the settings/tasks/about pages work even if
        // the resource layout is unexpected; never make that a fatal error there.
        #[cfg(not(any(target_os = "ios", target_os = "android")))]
        bail!("资源目录未找到或缺少必要文件，请检查安装路径");
    }

    app.run(|_, _event| {
        #[cfg(target_os = "macos")]
        if matches!(_event, tauri::RunEvent::Exit) {
            desktop_diagnostics::mark_expected_exit();
        }
        #[cfg(mobile)]
        if matches!(_event, tauri::RunEvent::Exit) {
            mobile_diagnostics::mark_expected_exit();
        }
    });

    Ok(())
}

#[tauri::command]
fn is_the_only_instance() -> bool {
    // Mobile apps have no multi-instance concept, and a failed `flock` in the sandbox would
    // make the frontend call `exit_program()` and kill the app on launch.
    #[cfg(mobile)]
    {
        true
    }
    #[cfg(not(mobile))]
    {
        LOCK_FILE.get().is_some()
    }
}

#[tauri::command]
fn exit_program() {
    #[cfg(mobile)]
    mobile_diagnostics::mark_expected_exit();
    #[cfg(target_os = "macos")]
    desktop_diagnostics::mark_expected_exit();
    std::process::exit(0);
}

#[tauri::command]
fn show_folder() -> Result<(), InvokeError> {
    let dir = output_dir().unwrap();
    show_in_folder(&dir)
}

#[tauri::command]
fn show_in_folder(path: &Path) -> Result<(), InvokeError> {
    (move || {
        #[cfg(target_os = "windows")]
        {
            Command::new("explorer")
                .args(["/select,", &path.display().to_string()]) // The comma after select is not a typo
                .spawn()?;
        }

        #[cfg(target_os = "linux")]
        {
            Command::new("gdbus")
                .args([
                    "call",
                    "--session",
                    "--dest",
                    "org.freedesktop.FileManager1",
                    "--object-path",
                    "/org/freedesktop/FileManager1",
                    "--method",
                    "org.freedesktop.FileManager1.ShowItems",
                    &format!("['file://{}']", path.canonicalize()?.display()),
                    "",
                ])
                .spawn()?;
        }

        #[cfg(target_os = "macos")]
        {
            Command::new("open")
                .args(["-R", &path.display().to_string()])
                .spawn()?;
        }

        Ok(())
    })()
    .map_err(InvokeError::from_anyhow)
}

/// Turn a picker result into a real file path.
///
/// Native pickers import into the app cache. Also accept legacy picker results:
/// Android `content://` URIs and Apple percent-encoded `file://` URLs.
fn localize_chart_path(path: &Path) -> Result<PathBuf> {
    #[cfg(target_os = "android")]
    {
        crate::android_uri::resolve(path)
    }
    #[cfg(not(target_os = "android"))]
    {
        if let Some(url) = path.to_str().filter(|value| value.starts_with("file:")) {
            return url.parse::<tauri_plugin_fs::FilePath>()?
                .into_path().context("Invalid chart file URL");
        }
        Ok(path.to_path_buf())
    }
}

#[tauri::command]
async fn pick_chart(app: tauri::AppHandle) -> Result<Option<String>, InvokeError> {
    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        return tokio::task::spawn_blocking(move || {
            app.state::<tauri_plugin_chart_picker::ChartPicker<tauri::Wry>>()
                .pick().map_err(|error| InvokeError::from(error.to_string()))
        }).await.map_err(|error| InvokeError::from(error.to_string()))?;
    }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        let _ = app;
        Err(InvokeError::from("The document picker is only used on mobile"))
    }
}

#[tauri::command]
async fn pick_background_video(app: tauri::AppHandle) -> Result<Option<String>, InvokeError> {
    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        return tokio::task::spawn_blocking(move || {
            app.state::<tauri_plugin_chart_picker::ChartPicker<tauri::Wry>>()
                .pick_video().map_err(|error| InvokeError::from(error.to_string()))
        }).await.map_err(|error| InvokeError::from(error.to_string()))?;
    }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        let _ = app;
        Err(InvokeError::from("Use the desktop file dialog to select a background video"))
    }
}

#[tauri::command]
async fn pick_chart_folder(app: tauri::AppHandle) -> Result<Option<String>, InvokeError> {
    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        return tokio::task::spawn_blocking(move || {
            app.state::<tauri_plugin_chart_picker::ChartPicker<tauri::Wry>>()
                .pick_folder().map_err(|error| InvokeError::from(error.to_string()))
        }).await.map_err(|error| InvokeError::from(error.to_string()))?;
    }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        let _ = app;
        Err(InvokeError::from("The folder picker is only used on mobile"))
    }
}

#[tauri::command]
async fn parse_chart(path: &Path) -> Result<ChartInfo, InvokeError> {
    wrap_async(async move {
        let path = localize_chart_path(path)?;
        let mut fs: Box<dyn FileSystem + Send + Sync + 'static> =
            fs::fs_from_file(&path).with_context(|| mtl!("read-chart-failed"))?;
        let info = fs::load_info(fs.deref_mut())
            .await
            .with_context(|| mtl!("load-info-failed"))?;
        Ok(info)
    })
    .await
}

#[tauri::command]
async fn preview_chart(app: tauri::AppHandle, mut params: RenderParams, show_fps: Option<bool>) -> Result<(), InvokeError> {
    prepare_platform_assets(app.clone(), false).await?;
    wrap_async(async move {
        params.path = localize_chart_path(&params.path)?;
        if let Some(background) = params.config.background_video.clone() {
            params.config.background_video = Some(
                localize_chart_path(Path::new(&background))?.to_string_lossy().into_owned(),
            );
        }
        #[cfg(any(target_os = "android", target_os = "ios"))]
        {
            let assets = ASSET_PATH.get().cloned().context("Renderer assets are unavailable")?;
            return native_preview::start(app, params, assets, show_fps.unwrap_or(false)).await;
        }
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        {
        let mut command = Command::new(std::env::current_exe()?);
        if show_fps.unwrap_or(false) {
            command.env("PHI_TKC_PREVIEW_SHOW_FPS", "1");
        } else {
            command.env_remove("PHI_TKC_PREVIEW_SHOW_FPS");
        }
        if params.config.is_hdr() {
            command.env("PRPR_PREVIEW_HDR", &params.config.color_space);
        } else {
            command.env_remove("PRPR_PREVIEW_HDR");
        }
        #[cfg(target_os = "windows")]
        command.creation_flags(0x08000000);
        let mut child = command
            .arg("preview")
            .arg(ASSET_PATH.get().unwrap())
            .stdin(Stdio::piped())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn()?;

        let mut stdin = child.stdin.take().unwrap();
        stdin
            .write_all(format!("{}\n", serde_json::to_string(&params)?).as_bytes())
            .await?;

        Ok(())
        }
    })
    .await
}
#[tauri::command]
async fn post_render(app: tauri::AppHandle, queue: State<'_, TaskQueue>, mut params: RenderParams, output_path: Option<String>) -> Result<u32, InvokeError> {
    prepare_platform_assets(app, true).await?;
    wrap_async(async move {
        params.path = localize_chart_path(&params.path)?;
        if let Some(background) = params.config.background_video.clone() {
            params.config.background_video = Some(
                localize_chart_path(Path::new(&background))?.to_string_lossy().into_owned(),
            );
        }
        // Mobile output lives in the app's accessible output directory. A stale
        // desktop setting cannot grant Files/SAF access to an external folder.
        #[cfg(any(target_os = "android", target_os = "ios"))]
        let output_path: Option<String> = None;
        let output_path = output_path.map(PathBuf::from);
        Ok(queue.post(params, output_path).await?)
    })
    .await
}

#[tauri::command]
async fn get_tasks(queue: State<'_, TaskQueue>) -> Result<Vec<TaskView>, InvokeError> {
    wrap_async(async move { Ok(queue.tasks().await) }).await
}

#[tauri::command]
async fn cancel_task(queue: State<'_, TaskQueue>, id: u32) -> Result<(), InvokeError> {
    queue.cancel(id).await;
    Ok(())
}

#[tauri::command]
async fn remove_task(queue: State<'_, TaskQueue>, id: u32) -> Result<(), InvokeError> {
    wrap_async(async move { queue.remove_completed(id).await }).await
}

#[derive(Serialize)]
struct RespackInfo {
    name: String,
    path: String,
}
#[tauri::command]
fn get_respacks() -> Result<Vec<RespackInfo>, InvokeError> {
    (|| {
        let dir = respack_dir()?;
        let mut names: Vec<RespackInfo> = dir
            .read_dir()?
            .filter_map(|it| {
                let it = it.ok()?;
                if !it.path().is_file() {
                    return None;
                }
                Some(RespackInfo {
                    name: it.file_name().to_str()?.to_owned(),
                    path: it.path().canonicalize().ok()?.display().to_string(),
                })
            })
            .collect();
        names.sort_by(|x, y| x.name.cmp(&y.name));
        Ok(names)
    })()
    .map_err(InvokeError::from_anyhow)
}

#[tauri::command]
async fn batch_add_tasks(
    app: tauri::AppHandle,
    queue: State<'_, TaskQueue>,
    tasks: Vec<(String, String, Option<String>)> // (path, preset_name, output_path)
) -> Result<(), InvokeError> {
    prepare_platform_assets(app, true).await?;
    wrap_async(async move {
        let presets = get_presets().await.map_err(|e| anyhow::anyhow!("Failed to get presets: {:?}", e))?;
        for (path, preset_name, output_path) in tasks {
            let config = presets.get(&preset_name).cloned().unwrap_or_else(create_default_render_config);
            let params = RenderParams {
                path: localize_chart_path(Path::new(&path))?,
                config,
                info: ChartInfo::default(),
            };
            let output_path = output_path.map(PathBuf::from);
            queue.post(params, output_path).await.map_err(|e| anyhow::anyhow!("Failed to post task: {:?}", e))?;
        }
        Ok(())
    }).await
}

#[tauri::command]
async fn list_chart_files(path: PathBuf) -> Result<Vec<String>, InvokeError> {
    wrap_async(async move {
        let mut files = Vec::new();
        let mut dirs = vec![path];
        while let Some(dir) = dirs.pop() {
            let mut entries = tokio::fs::read_dir(dir).await?;
            while let Some(entry) = entries.next_entry().await? {
                let path = entry.path();
                if path.is_dir() {
                    dirs.push(path);
                } else if let Some(ext) = path.extension().and_then(|s| s.to_str()) {
                    if ["zip", "json", "pez"].contains(&ext.to_ascii_lowercase().as_str()) {
                        files.push(path.to_str().context("Invalid path")?.to_owned());
                    }
                }
            }
        }
        Ok(files)
    })
        .await
}

pub fn create_default_render_config() -> RenderConfig {
    RenderConfig::default()
}

async fn prepare_platform_assets(app: tauri::AppHandle, for_render: bool) -> Result<(), InvokeError> {
    #[cfg(target_os = "android")]
    {
        let path = tokio::task::spawn_blocking(move || {
            app.state::<tauri_plugin_chart_picker::ChartPicker<tauri::Wry>>().assets(for_render)
                .map_err(|error| InvokeError::from(error.to_string()))
        }).await.map_err(|error| InvokeError::from(error.to_string()))??;
        ASSET_PATH.set(PathBuf::from(path)).ok();
    }
    #[cfg(not(target_os = "android"))]
    let _ = (app, for_render);
    Ok(())
}

/// Keep imported packs as archives so local rendering and remote uploads use
/// the same persistent app-owned file. Never publish an incomplete copy or
/// replace a pack that an existing preset may still reference.
#[cfg(any(target_os = "ios", test))]
fn import_respacks(source: &Path, destination: &Path) -> Result<Vec<String>> {
    let metadata = std::fs::symlink_metadata(source)?;
    let is_zip = |path: &Path| path.extension().and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"));
    let mut sources = if (metadata.is_file() && is_zip(source))
        || (metadata.is_dir() && source.join("info.yml").is_file())
    {
        vec![source.to_path_buf()]
    } else if metadata.is_dir() {
        let mut packs = Vec::new();
        for entry in source.read_dir()? {
            let entry = entry?;
            let path = entry.path();
            let kind = entry.file_type()?;
            if (kind.is_file() && is_zip(&path))
                || (kind.is_dir() && path.join("info.yml").is_file())
            {
                packs.push(path);
            }
        }
        packs
    } else {
        bail!("Choose a ZIP resource pack or folder");
    };
    if sources.is_empty() {
        bail!("The folder contains no resource packs. Choose a pack with info.yml or a folder containing ZIP packs");
    }
    sources.sort();
    let destination = destination.canonicalize()?;
    let staging = tempfile::tempdir_in(&destination)?;
    let mut pending = Vec::new();
    for path in sources {
        let (_, mut archive) = chart_archive::open_upload(&path)?;
        // The renderer reads ZIPs directly. Validate their directory before
        // copying, and leave extraction to its existing filesystem support.
        let zip = zip::ZipArchive::new(archive.try_clone()?)?;
        if !zip.file_names().any(|name| name == "info.yml" || name.ends_with("/info.yml")) {
            bail!("Resource pack is missing info.yml: {}", path.display());
        }
        drop(zip);
        // Cloned file handles share their cursor on Unix, including iOS.
        std::io::Seek::rewind(&mut archive)?;
        let name = path.file_name()
            .and_then(|name| name.to_str())
            .context("The resource pack has an invalid filename")?;
        let stem = if path.is_dir() {
            name
        } else {
            path.file_stem()
                .and_then(|name| name.to_str())
                .context("The resource pack has an invalid filename")?
        };
        let mut file = tempfile::NamedTempFile::new_in(staging.path())?;
        std::io::copy(&mut archive, file.as_file_mut())?;
        file.as_file().sync_all()?;
        pending.push((stem.to_owned(), file));
    }
    let mut imported = Vec::new();
    for (stem, mut file) in pending {
        let mut suffix = 0u32;
        loop {
            let name = if suffix == 0 {
                format!("{stem}.zip")
            } else {
                format!("{stem} ({suffix}).zip")
            };
            let target = destination.join(name);
            match file.persist_noclobber(&target) {
                Ok(_) => {
                    imported.push(target.display().to_string());
                    break;
                }
                Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {
                    file = error.file;
                    suffix = suffix.checked_add(1)
                        .context("Too many resource packs with the same name")?;
                }
                Err(error) => return Err(error.error.into()),
            }
        }
    }
    Ok(imported)
}

#[tauri::command]
async fn open_respack_folder(app: tauri::AppHandle) -> Result<Vec<String>, InvokeError> {
    #[cfg(target_os = "ios")]
    {
        return tokio::task::spawn_blocking(move || {
            let source = app.state::<tauri_plugin_chart_picker::ChartPicker<tauri::Wry>>()
                .pick_resource_pack().map_err(|error| InvokeError::from(error.to_string()))?;
            let Some(source) = source else { return Ok(Vec::new()); };
            (|| import_respacks(&localize_chart_path(Path::new(&source))?, &respack_dir()?))()
                .map_err(InvokeError::from_anyhow)
        }).await.map_err(|error| InvokeError::from(error.to_string()))?;
    }
    #[cfg(not(target_os = "ios"))]
    {
        let _ = app;
        (|| {
            open::that_detached(respack_dir()?)?;
            Ok(Vec::new())
        })().map_err(InvokeError::from_anyhow)
    }
}

#[cfg(desktop)]
fn desktop_legacy_config_dir() -> Result<&'static Path, InvokeError> {
    CONFIG_DIR.get().map(PathBuf::as_path)
        .context("App config directory is not ready").map_err(InvokeError::from_anyhow)
}

#[cfg(mobile)]
fn get_presets_file() -> Result<PathBuf> {
    let file = CONFIG_DIR.get().unwrap().join("presets.json");
    if file.exists() && !file.is_file() {
        bail!("presets.json is not a file");
    }
    Ok(file)
}

#[tauri::command]
async fn get_presets() -> Result<HashMap<String, RenderConfig>, InvokeError> {
    #[cfg(desktop)]
    {
        desktop_storage::load_presets(desktop_legacy_config_dir()?)
            .map_err(InvokeError::from_anyhow)
    }
    #[cfg(mobile)]
    (|| {
        let file = get_presets_file()?;
        Ok(if !file.exists() {
            HashMap::new()
        } else {
            serde_json::from_reader(BufReader::new(File::open(file)?))?
        })
    })()
    .map_err(InvokeError::from_anyhow)
}

#[cfg(mobile)]
async fn save_presets(presets: &HashMap<String, RenderConfig>) -> Result<()> {
    serde_json::to_writer(std::io::BufWriter::new(File::create(get_presets_file()?)?), presets)?;
    Ok(())
}

#[tauri::command]
async fn add_preset(name: String, config: RenderConfig) -> Result<(), InvokeError> {
    let add = move |presets: &mut HashMap<String, RenderConfig>| -> Result<()> {
        if presets.contains_key(&name) {
            bail!(mtl!("preset-exists"));
        }
        presets.insert(name, config);
        Ok(())
    };
    #[cfg(desktop)]
    return desktop_storage::update_presets(desktop_legacy_config_dir()?, add)
        .map_err(InvokeError::from_anyhow);
    #[cfg(mobile)]
    {
        let mut presets = get_presets().await?;
        wrap_async(async move {
            add(&mut presets)?;
            save_presets(&presets).await
        }).await
    }
}

#[tauri::command]
async fn remove_preset(name: String) -> Result<(), InvokeError> {
    let remove = |presets: &mut HashMap<String, RenderConfig>| -> Result<()> {
        if presets.remove(&name).is_none() {
            bail!(mtl!("preset-not-found"));
        }
        Ok(())
    };
    #[cfg(desktop)]
    return desktop_storage::update_presets(desktop_legacy_config_dir()?, remove)
        .map_err(InvokeError::from_anyhow);
    #[cfg(mobile)]
    {
        let mut presets = get_presets().await?;
        wrap_async(async move {
            remove(&mut presets)?;
            save_presets(&presets).await
        }).await
    }
}

fn rpe_dir() -> Result<Option<PathBuf>> {
    let config_dir = CONFIG_DIR.get().context("App config directory is not ready")?;
    #[cfg(desktop)]
    return Ok(desktop_storage::load_rpe_path(config_dir)?.filter(|dir| dir.exists()));
    #[cfg(mobile)]
    {
        let file = config_dir.join("rpe_path.txt");
        if file.exists() {
            if !file.is_file() {
                bail!("rpe_path.txt is not a file");
            }
        } else {
            return Ok(None);
        }
        let dir: PathBuf = std::fs::read_to_string(file)?.into();
        Ok(dir.exists().then_some(dir))
    }
}

#[derive(Serialize)]
pub struct RPEChartInfo {
    name: String,
    id: String,
    path: String,
    illustration: String,
    charter: String,
    #[serde(skip)]
    modified: SystemTime,
}

#[tauri::command]
fn set_rpe_dir(path: PathBuf) -> Result<(), InvokeError> {
    (|| {
        if !path.is_dir()
            || ["PhiEdit.exe", "Resources"]
                .iter()
                .any(|it| !path.join(*it).exists())
        {
            bail!(mtl!("not-valid-rpe"));
        }
        let path = path.canonicalize()?;
        #[cfg(desktop)]
        desktop_storage::set_rpe_path(Some(&path))?;
        #[cfg(mobile)]
        std::fs::write(
            CONFIG_DIR.get().unwrap().join("rpe_path.txt"),
            path.display().to_string().as_bytes(),
        )?;
        Ok(())
    })()
    .map_err(InvokeError::from_anyhow)
}

#[tauri::command]
fn unset_rpe_dir() -> Result<(), InvokeError> {
    (|| {
        #[cfg(desktop)]
        desktop_storage::set_rpe_path(None)?;
        #[cfg(mobile)]
        std::fs::remove_file(CONFIG_DIR.get().unwrap().join("rpe_path.txt"))?;
        Ok(())
    })()
    .map_err(InvokeError::from_anyhow)
}

#[tauri::command]
fn get_rpe_charts() -> Result<Option<Vec<RPEChartInfo>>, InvokeError> {
    (|| {
        let Some(dir) = rpe_dir()? else {
            return Ok(None);
        };
        let mut results = Vec::new();
        let mut name = None;
        let mut id = None;
        let mut chart = None;
        let mut illustration = None;
        let mut charter = None;
        macro_rules! commit {
            () => {
                (|| {
                    let id = id.take()?;
                    let path = dir.join("Resources").join(&id);
                    let metadata = path.join(chart.take()?).metadata();
                    results.push(RPEChartInfo {
                        name: name.take()?,
                        id,
                        path: path.display().to_string(),
                        illustration: path.join(illustration.take()?).display().to_string(),
                        charter: charter.take()?,
                        modified: metadata
                            .and_then(|it| it.modified())
                            .unwrap_or(SystemTime::UNIX_EPOCH),
                    });
                    Some(())
                })()
            };
        }
        if dir.join("Chartlist.txt").exists() {
            for line in BufReader::new(File::open(dir.join("Chartlist.txt"))?).lines() {
                let line = line?;
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                if line == "#" {
                    commit!();
                    continue;
                }
                let Some((key, value)) = line.split_once(':') else {
                    continue;
                };
                *(match key {
                    "Name" => &mut name,
                    "Path" => &mut id,
                    "Chart" => &mut chart,
                    "Picture" => &mut illustration,
                    "Charter" => &mut charter,
                    _ => continue,
                }) = Some(value.trim().to_owned());
            }
            commit!();
        } else {
            use regex::Regex;
            let onely_num = Regex::new(r"^\d+$").unwrap();
            let mut folders = Vec::new();
            let path = dir.join("Resources");
            for entry in std::fs::read_dir(path)? {
                let entry = entry?;
                let path = entry.path();
                if path.is_dir() {
                    if let Some(folder_name) = path.file_name() {
                        if onely_num.is_match(folder_name.to_str().unwrap_or("")) {
                            folders.push(path);
                        }
                    }
                }
            }
            for folder in folders {
                log::debug!("Found numeric folder: {:?}", folder);
                for line in BufReader::new(File::open(folder.join("info.txt"))?).lines() {
                    let line = line?;
                    let line = line.trim();
                    if line.is_empty() {
                        continue;
                    }
                    if line == "#" {
                        commit!();
                        continue;
                    }
                    let Some((key, value)) = line.split_once(':') else {
                        continue;
                    };
                    *(match key {
                        "Name" => &mut name,
                        "Path" => &mut id,
                        "Chart" => &mut chart,
                        "Picture" => &mut illustration,
                        "Charter" => &mut charter,
                        _ => continue,
                    }) = Some(value.trim().to_owned());
                }
                commit!();
            }
        }

        results.sort_by_key(|it| it.modified);
        results.reverse();

        Ok(Some(results))
    })()
    .map_err(InvokeError::from_anyhow)
}

#[tauri::command]
fn open_app_folder() -> Result<(), InvokeError> {
    (|| {
        open::that_detached(std::env::current_exe()?.parent().unwrap())?;
        Ok(())
    })()
    .map_err(InvokeError::from_anyhow)
}

#[tauri::command]
fn save_text_file(path: PathBuf, content: String) -> Result<(), InvokeError> {
    std::fs::write(path, content).map_err(|e| InvokeError::from_anyhow(e.into()))
}

#[tauri::command]
fn save_binary_file(path: PathBuf, data: Vec<u8>) -> Result<(), InvokeError> {
    std::fs::write(path, data).map_err(|e| InvokeError::from_anyhow(e.into()))
}

/// Copy a chart's illustration into the app cache and return the cached path,
/// so the webview can display covers that live inside a `.pez`/`.zip`.
#[tauri::command]
async fn load_chart_illustration(
    app: tauri::AppHandle,
    path: PathBuf,
    illustration: String,
) -> Result<String, InvokeError> {
    wrap_async(async move {
        use std::hash::{Hash, Hasher};
        let path = localize_chart_path(&path)?;
        let mut fs: Box<dyn FileSystem + Send + Sync + 'static> =
            fs::fs_from_file(&path).with_context(|| mtl!("read-chart-failed"))?;
        let data = fs
            .load_file(&illustration)
            .await
            .with_context(|| format!("Failed to load chart illustration: {illustration}"))?;

        let cache_dir = ensure_dir(app.path().app_cache_dir()?.join("chart-covers"));
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        path.hash(&mut hasher);
        illustration.hash(&mut hasher);
        let extension = Path::new(&illustration)
            .extension()
            .and_then(|value| value.to_str())
            .filter(|value| value.chars().all(|ch| ch.is_ascii_alphanumeric()))
            .unwrap_or("img");
        let cover_path = cache_dir.join(format!("{:016x}.{extension}", hasher.finish()));
        tokio::fs::write(&cover_path, data).await?;
        Ok(cover_path.display().to_string())
    })
    .await
}

/// Use the same artwork and palette routine as the exported rhythm strip.
#[tauri::command]
async fn extract_rhythm_colors(path: PathBuf) -> Result<[String; 3], InvokeError> {
    wrap_async(async move {
        let path = localize_chart_path(&path)?;
        let mut fs: Box<dyn FileSystem + Send + Sync + 'static> =
            fs::fs_from_file(&path).with_context(|| mtl!("read-chart-failed"))?;
        let info = fs::load_info(fs.deref_mut())
            .await
            .with_context(|| mtl!("load-info-failed"))?;
        let data = fs.load_file(&info.illustration)
            .await
            .with_context(|| format!("Failed to load chart illustration: {}", info.illustration))?;
        tokio::task::spawn_blocking(move || prpr::core::rhythm::extract_cover_palette(&data)).await?
    })
    .await
}

#[tauri::command]
async fn sample_rhythm_color(path: PathBuf, x: u32, y: u32) -> Result<String, InvokeError> {
    wrap_async(async move {
        let path = localize_chart_path(&path)?;
        let mut fs: Box<dyn FileSystem + Send + Sync + 'static> =
            fs::fs_from_file(&path).with_context(|| mtl!("read-chart-failed"))?;
        let info = prpr::fs::load_info(fs.as_mut()).await.with_context(|| mtl!("load-info-failed"))?;
        let data = fs.load_file(&info.illustration)
            .await
            .with_context(|| format!("Failed to load chart illustration: {}", info.illustration))?;
        tokio::task::spawn_blocking(move || prpr::core::rhythm::sample_cover_color(&data, x, y)).await?
    })
    .await
}

/// Use Rust HTTP rather than the mobile WebView for native/cleartext access.
fn renderer_url(base: &str, api_path: &str) -> Result<reqwest::Url> {
    let mut url = reqwest::Url::parse(base.trim()).context("Invalid render server address")?;
    if !matches!(url.scheme(), "http" | "https") || url.host().is_none()
        || !url.username().is_empty() || url.password().is_some() || url.query().is_some() || url.fragment().is_some()
    {
        bail!("Render server address must be HTTP(S) without credentials, a query, or a fragment");
    }
    let path = format!("{}{api_path}", url.path().trim_end_matches('/'));
    url.set_path(&path);
    Ok(url)
}

fn renderer_client(seconds: u64) -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder().no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(seconds)).build()?)
}

fn renderer_request(client: &reqwest::Client, method: reqwest::Method, url: reqwest::Url,
    access_token: Option<String>, managed_server_id: Option<String>) -> reqwest::RequestBuilder {
    let token = managed_server_id.and_then(|id| server::managed_access_token(&id, &url))
        .or_else(|| access_token.filter(|token| !token.is_empty()));
    let req = client.request(method, url).header(reqwest::header::ACCEPT, "application/json");
    if let Some(token) = token { req.bearer_auth(token) } else { req }
}

async fn renderer_response(mut response: reqwest::Response) -> Result<Option<serde_json::Value>> {
    let status = response.status();
    if status == reqwest::StatusCode::NO_CONTENT { return Ok(None); }
    const MAX_RESPONSE: usize = 2 * 1024 * 1024;
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if chunk.len() > MAX_RESPONSE - body.len() { bail!("Render server response is too large"); }
        body.extend_from_slice(&chunk);
    }
    if !status.is_success() {
        // A remote endpoint controls this body; do not relay it into logs or UI
        // errors (it may include the request's Authorization header).
        let reason = match status {
            reqwest::StatusCode::UNAUTHORIZED => "Check the render server access token",
            reqwest::StatusCode::TOO_MANY_REQUESTS => "The render server is busy; try again shortly",
            reqwest::StatusCode::PAYLOAD_TOO_LARGE => "The upload exceeds the server's size limit",
            reqwest::StatusCode::INSUFFICIENT_STORAGE => "The render server is out of working space",
            reqwest::StatusCode::BAD_REQUEST => "The render server rejected the upload or render options",
            _ => "The render server could not handle the request",
        };
        bail!("HTTP {status}: {reason}");
    }
    Ok(Some(serde_json::from_slice(&body)?))
}

async fn renderer_get(base: String, path: &str, access_token: Option<String>, managed_server_id: Option<String>) -> Result<serde_json::Value> {
    let url = renderer_url(&base, path)?;
    let response = renderer_request(&renderer_client(6)?, reqwest::Method::GET, url, access_token, managed_server_id).send().await?;
    renderer_response(response).await?.context("Render server returned an empty response")
}

#[tauri::command]
async fn remote_status(base: String, access_token: Option<String>, managed_server_id: Option<String>) -> Result<serde_json::Value, InvokeError> {
    wrap_async(renderer_get(base, "/api/status", access_token, managed_server_id)).await
}

#[tauri::command]
async fn start_render_server(host: String, port: u16, access_token: Option<String>) -> Result<server::ServerStatus, InvokeError> {
    wrap_async(server::start_managed(host, port, access_token)).await
}

#[tauri::command]
fn stop_render_server() -> bool { server::stop_managed() }

#[tauri::command]
fn render_server_status() -> server::ServerStatus { server::managed_status() }

#[tauri::command]
async fn remote_jobs(base: String, access_token: Option<String>, managed_server_id: Option<String>) -> Result<serde_json::Value, InvokeError> {
    wrap_async(renderer_get(base, "/api/jobs", access_token, managed_server_id)).await
}

#[tauri::command]
async fn remote_post_render(base: String, params: RenderParams, access_token: Option<String>) -> Result<serde_json::Value, InvokeError> {
    wrap_async(remote_render_upload(base, params, access_token)).await
}

/// Send a bounded multipart stream. Local directory charts are archived to an
/// anonymous temporary file, and all uploaded files remain off the JS heap.
async fn remote_render_upload(base: String, params: RenderParams, access_token: Option<String>) -> Result<serde_json::Value> {
    use futures::StreamExt;
    use std::{io::Cursor, pin::Pin};
    use tokio::io::{AsyncRead, AsyncReadExt};
    const MIB: u64 = 1024 * 1024;
    const MAX_REQUEST: u64 = 256 * MIB;
    let url = renderer_url(&base, "/api/render")?;
    let mut nonce = [0u8; 16];
    getrandom::fill(&mut nonce).map_err(|e| anyhow::anyhow!("OS randomness unavailable: {e}"))?;
    let boundary = format!("----PhiTKC{:032x}", u128::from_be_bytes(nonce));
    type Piece = Pin<Box<dyn AsyncRead + Send>>;
    let mut pieces: Vec<Piece> = Vec::new();
    let posted = serde_json::to_string(&serde_json::json!({ "info": params.info, "config": params.config }))?;
    if posted.len() > 32 * 1024 { bail!("Render parameters exceed the 32 KiB upload limit"); }
    let text = format!("--{boundary}\r\nContent-Disposition: form-data; name=\"params\"\r\n\r\n{posted}\r\n");
    let mut total = text.len() as u64;
    pieces.push(Box::pin(Cursor::new(text.into_bytes())));

    let path = localize_chart_path(&params.path)?;
    let (name, chart) = tokio::task::spawn_blocking(move || chart_archive::open_upload(&path)).await??;
    let mut files = vec![("file", name, tokio::fs::File::from_std(chart), chart_archive::MAX_CHART_BYTES)];
    for (field, source, max) in [
        ("respack", params.config.res_pack_path.as_deref(), 48 * MIB),
        ("avatar", params.config.player_avatar.as_deref(), 8 * MIB),
        ("backgroundVideo", if params.config.background_mode == "video" {
            Some(params.config.background_video.as_deref().context("Choose a background video")?)
        } else { None }, 192 * MIB),
    ] {
        let Some(source) = source else { continue };
        let path = localize_chart_path(Path::new(source))?;
        let name = path.file_name().and_then(|name| name.to_str()).unwrap_or(field).to_owned();
        let file = tokio::fs::File::open(&path).await.with_context(|| format!("Cannot read {field}"))?;
        files.push((field, name, file, max));
    }
    for (field, name, file, max) in files {
        let metadata = file.metadata().await?;
        let size = metadata.len();
        if !metadata.is_file() || size > max { bail!("{field} must be a regular file up to {} MiB", max / MIB); }
        let name = name.replace(['\\', '"', '\r', '\n'], "_");
        if name.len() > 1024 { bail!("Upload file name is too long"); }
        let prefix = format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{field}\"; filename=\"{name}\"\r\nContent-Type: application/octet-stream\r\n\r\n");
        total += prefix.len() as u64 + size + 2;
        pieces.push(Box::pin(Cursor::new(prefix.into_bytes())));
        pieces.push(Box::pin(file.take(size)));
        pieces.push(Box::pin(Cursor::new(b"\r\n")));
    }
    let end = format!("--{boundary}--\r\n");
    total += end.len() as u64;
    if total > MAX_REQUEST { bail!("Combined upload exceeds 256 MiB"); }
    pieces.push(Box::pin(Cursor::new(end.into_bytes())));
    let stream = futures::stream::iter(pieces).flat_map(tokio_util::io::ReaderStream::new);
    let response = renderer_request(&renderer_client(120)?, reqwest::Method::POST, url, access_token, None)
        .header(reqwest::header::CONTENT_TYPE, format!("multipart/form-data; boundary={boundary}"))
        .header(reqwest::header::CONTENT_LENGTH, total)
        .body(reqwest::Body::wrap_stream(stream)).send().await?;
    renderer_response(response).await?.context("Render server returned an empty response")
}

#[tauri::command]
async fn remote_cancel(base: String, id: String, access_token: Option<String>, managed_server_id: Option<String>) -> Result<(), InvokeError> {
    wrap_async(async move {
        if !(1..=96).contains(&id.len()) || !id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')) {
            bail!("Invalid render job ID");
        }
        let url = renderer_url(&base, &format!("/api/jobs/{id}/cancel"))?;
        let response = renderer_request(&renderer_client(6)?, reqwest::Method::POST, url, access_token, managed_server_id).send().await?;
        renderer_response(response).await?;
        Ok(())
    }).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn respack_folder_import_preserves_files_and_existing_packs() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("资源 包");
        let destination = root.path().join("respack");
        std::fs::create_dir_all(source.join("nested")).unwrap();
        std::fs::create_dir(&destination).unwrap();
        std::fs::write(source.join("info.yml"), "name: pack").unwrap();
        std::fs::write(source.join("nested/贴图.png"), b"texture").unwrap();
        let first = import_respacks(&source, &destination).unwrap();
        let second = import_respacks(Path::new(&first[0]), &destination).unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(second.len(), 1);
        assert_ne!(first, second);
        assert!(Path::new(&second[0]).file_name().unwrap()
            .to_str().unwrap().ends_with(" (1).zip"));
        for path in first.iter().chain(&second) {
            let mut zip = zip::ZipArchive::new(File::open(path).unwrap()).unwrap();
            let mut bytes = Vec::new();
            std::io::Read::read_to_end(&mut zip.by_name("nested/贴图.png").unwrap(), &mut bytes).unwrap();
            assert_eq!(bytes, b"texture");
        }
        assert_eq!(destination.read_dir().unwrap().count(), 2);
    }

    #[test]
    fn respack_collection_import_validates_before_publishing() {
        let root = tempfile::tempdir().unwrap();
        let pack = root.path().join("pack");
        let collection = root.path().join("collection");
        let destination = root.path().join("respack");
        for path in [&pack, &collection, &destination] {
            std::fs::create_dir(path).unwrap();
        }
        std::fs::write(pack.join("info.yml"), "name: pack").unwrap();
        let (_, mut archive) = chart_archive::open_upload(&pack).unwrap();
        std::io::copy(&mut archive, &mut File::create(collection.join("pack.ZIP")).unwrap()).unwrap();
        std::fs::write(collection.join("z-invalid.zip"), b"invalid archive").unwrap();
        assert!(import_respacks(&collection, &destination).is_err());
        assert_eq!(destination.read_dir().unwrap().count(), 0);
        std::fs::rename(collection.join("z-invalid.zip"), collection.join("ignored.txt")).unwrap();
        let imported = import_respacks(&collection, &destination).unwrap();
        assert_eq!(imported.len(), 1);
        assert!(zip::ZipArchive::new(File::open(&imported[0]).unwrap()).unwrap().by_name("info.yml").is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn respack_folder_import_rejects_symlinks_without_partial_files() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("pack");
        let destination = root.path().join("respack");
        std::fs::create_dir(&source).unwrap();
        std::fs::create_dir(&destination).unwrap();
        std::fs::write(source.join("info.yml"), "name: pack").unwrap();
        std::os::unix::fs::symlink(root.path(), source.join("outside")).unwrap();
        assert!(import_respacks(&source, &destination).is_err());
        assert_eq!(destination.read_dir().unwrap().count(), 0);
    }

    #[test]
    fn apple_bundled_hand_model_matches_render_core() {
        let packaged = include_bytes!("../assets/phitk_ai_model.bin");
        assert_eq!(packaged.as_slice(), prpr::hand::bundled_hand_model());
        assert!(packaged.starts_with(b"PHITKHP\0"));
    }

    #[test]
    fn apple_hand_split_assigns_both_sides_without_gpu_readback() {
        use prpr::{core::{note::Hand, Note, NoteKind, Object, Vector}, judge::JudgeStatus};
        let note = Note {
            time: 1.0, kind: NoteKind::Click, height: 1.0, object: Object::default(),
            speed: 1.0, end_speed: 1.0, start_height: 0.0, hand: Hand::Left,
            above: true, multiple_hint: false, fake: false,
            judge: JudgeStatus::NotJudged, format: false,
        };
        let mut notes = vec![note.clone(), note];
        let config = prpr::config::Config { hand_split: true, ..Default::default() };
        prpr::hand::assign_hands_unified_perspective(
            &mut notes, &config, 0, 0.0, 0.0,
            &[Vector::new(-0.5, 0.0), Vector::new(0.5, 0.0)],
            || panic!("hand splitting must not read the GPU framebuffer"),
        );
        assert_eq!(notes[0].hand, Hand::Left);
        assert_eq!(notes[1].hand, Hand::Right);
    }

    #[test]
    fn rhythm_auto_bpm_legacy_defaults_and_explicit_disable_reach_core() {
        let legacy: RenderConfig = serde_json::from_str("{}").unwrap();
        assert!(legacy.rhythm_auto_bpm);
        assert!(legacy.to_config().rhythm_auto_bpm);
        let disabled: RenderConfig = serde_json::from_str(r#"{"rhythmAutoBpm":false}"#).unwrap();
        assert!(!disabled.to_config().rhythm_auto_bpm);
        let restored: RenderConfig = serde_json::from_value(serde_json::to_value(&disabled).unwrap()).unwrap();
        assert!(!restored.rhythm_auto_bpm);
    }

    #[tokio::test]
    async fn rhythm_colors_extract_the_named_artwork_from_archive_and_directory() {
        // Three authored colors in a 96x16 PNG; an invalid decoy must be ignored.
        const COVER: &[u8] = &[
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 96,
            0, 0, 0, 16, 8, 2, 0, 0, 0, 102, 216, 237, 174, 0, 0, 0, 61, 73, 68, 65,
            84, 120, 156, 237, 208, 65, 13, 0, 32, 12, 4, 176, 105, 57, 11, 88, 192,
            36, 22, 176, 128, 185, 169, 216, 135, 52, 169, 130, 214, 77, 70, 229, 236,
            89, 235, 141, 42, 65, 130, 4, 9, 18, 36, 72, 144, 32, 65, 130, 4, 9, 18,
            36, 72, 144, 160, 191, 130, 26, 36, 93, 250, 76, 205, 238, 128, 33, 0, 0,
            0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
        ];
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("chart");
        std::fs::create_dir_all(root.join("images")).unwrap();
        std::fs::write(root.join("info.yml"), "chart: chart.json\nmusic: music.ogg\nillustration: images/artwork.png\n").unwrap();
        std::fs::write(root.join("chart.json"), b"{}").unwrap();
        std::fs::write(root.join("music.ogg"), b"").unwrap();
        std::fs::write(root.join("images/artwork.png"), COVER).unwrap();
        std::fs::write(root.join("decoy.png"), b"not the illustration").unwrap();
        let (_, mut zipped) = chart_archive::open_upload(&root).unwrap();
        let archive = directory.path().join("chart.pez");
        std::io::copy(&mut zipped, &mut File::create(&archive).unwrap()).unwrap();
        let from_directory = extract_rhythm_colors(root).await.unwrap();
        let from_archive = extract_rhythm_colors(archive).await.unwrap();
        assert_eq!(from_directory, from_archive);
        let mut sorted = from_archive;
        sorted.sort();
        assert_eq!(sorted, ["#2233BB", "#229944", "#AA2222"]);
    }

    /// End-to-end smoke test for the phone → server upload path.
    ///
    /// Ignored by default because it needs a real `phi-tkc server` on 127.0.0.1:6787
    /// started with PHI_TKC_SERVER_TOKEN, and the test chart. Run with:
    ///   cargo test --offline remote_render_upload -- --ignored --nocapture
    #[tokio::test]
    #[ignore]
    async fn remote_render_upload_smoke() {
        let Ok(chart) = std::env::var("PHI_TKC_TEST_CHART") else {
            eprintln!("PHI_TKC_TEST_CHART is not set; skipping");
            return;
        };
        let chart = std::path::Path::new(&chart);
        assert!(chart.exists(), "test chart is missing");

        let mut config = RenderConfig::default();
        config.resolution = (320, 180);
        config.fps = 10;
        config.bitrate = "45".to_owned();
        let mut info = ChartInfo::default();
        info.name = "remote-upload-test".to_owned();

        let params = RenderParams {
            path: chart.to_path_buf(),
            info,
            config,
        };
        let token = std::env::var("PHI_TKC_SERVER_TOKEN").expect("set the test server access token");
        let response = remote_render_upload("http://127.0.0.1:6787".to_owned(), params, Some(token.clone()))
            .await
            .expect("upload failed");
        let id = response.get("id").and_then(|id| id.as_str()).expect("no job id");
        println!("submitted job {id}");

        // Wait for the job to finish and make sure it actually rendered.
        let client = reqwest::Client::new();
        for _ in 0..120 {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            let jobs: serde_json::Value = client
                .get("http://127.0.0.1:6787/api/jobs")
                .bearer_auth(&token)
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            let job = jobs
                .as_array()
                .unwrap()
                .iter()
                .find(|job| job.get("id").and_then(|id| id.as_str()) == Some(id))
                .expect("job disappeared");
            match job.get("status").and_then(|s| s.as_str()).unwrap_or("") {
                "done" => {
                    println!("done: {}", job.get("duration").unwrap_or(&serde_json::Value::Null));
                    return;
                }
                "failed" | "canceled" => panic!("job ended as {}", job["status"]),
                _ => {}
            }
        }
        panic!("job did not finish in time");
    }
}
