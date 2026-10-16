//! The eframe shell: starts [`PhotocraftApp`] on eframe's Android event loop with the Android
//! services (the SAF file service, app-private preferences, recovery).
//!
//! Lifecycle: eframe/winit own the Activity's `android_main` loop; the surface is (re)created on
//! every `Resumed` (eframe's Android path) and dropped on `Suspended`, so a backgrounded tablet
//! doesn't hold a stale GPU surface.

use std::sync::Arc;

use photocraft_engine::Session;
use photocraft_ui_egui::PhotocraftApp;
use photocraft_ui_egui::Prefix;
use photocraft_ui_egui::theme::AppTheme;
use photocraft_ui_egui::window_policy::{self, Backend, TitleBarPref};

/// Start the event loop. Returns when the Activity's window is gone; never calls `process::exit`.
pub fn run(app: android_activity::AndroidApp) {
    crate::crash_guard::install_hook();
    let mut options = eframe::NativeOptions::default();
    options.android_app = Some(app);
    if let Some(dir) = crate::paths::config_dir() {
        options.persistence_path = Some(dir.join("ui.ron"));
        crate::ui_state::sanitize(options.persistence_path.as_deref());
    }
    // wgpu backend: Vulkan, the path every current Android tablet ships (the emulator's
    // SwiftShader Vulkan works too — see the InstanceFlags note below). Two overrides for a
    // device where Vulkan misbehaves: the app-data file `config/gpu-backend` (`gl`/`vulkan`)
    // or `PHOTOCRAFT_GPU=gl|vulkan` (`WGPU_BACKEND`, egui-winit's own, wins over both).
    // Known issue: on the GL backend the compositor's shaders don't translate and the canvas
    // never draws the document (the emulator's GL path); see docs/hardware-parity.md.
    if std::env::var_os("WGPU_BACKEND").is_none() {
        let from_file = crate::paths::config_dir().and_then(|d| std::fs::read_to_string(d.join("gpu-backend")).ok()).map(|s| s.trim().to_ascii_lowercase());
        let backends = match from_file.as_deref() {
            Some("gl") => eframe::wgpu::Backends::GL,
            Some("vulkan") => eframe::wgpu::Backends::VULKAN,
            _ => match std::env::var("PHOTOCRAFT_GPU").ok().as_deref() {
                Some("gl") => eframe::wgpu::Backends::GL,
                Some("vulkan") => eframe::wgpu::Backends::VULKAN,
                _ => eframe::wgpu::Backends::VULKAN,
            },
        };
        if let eframe::egui_wgpu::WgpuSetup::CreateNew(create) = &mut options.wgpu_options.wgpu_setup {
            create.instance_descriptor.backends = backends;
            // Debug info in shaders makes naga emit `OpSource` with a SPIR-V 1.6 source language
            // that the emulator's SwiftShader SPIR-V reader rejects — it then segfaults the
            // host. Keep validation, drop the debug metadata on Android.
            create.instance_descriptor.flags.remove(eframe::wgpu::InstanceFlags::DEBUG);
        }
        log::info!("photocraft-android: wgpu backends {backends:?}");
    }
    // The adapter's real texture limits (egui asks for 8192 px), so big documents stay on the
    // GPU — the same device descriptor the desktop and web shells use.
    photocraft_ui_egui::gpu_canvas::use_adapter_limits(&mut options.wgpu_options.wgpu_setup);
    // No OS window chrome: Android never draws a title bar. `System` keeps the framework from
    // painting caption buttons or resize areas the platform cannot use.
    let decision = window_policy::decide_for(Prefix::new("PHOTOCRAFT"), Backend::from_env(), TitleBarPref::System);
    let result = eframe::run_native(
        "PhotoCraft",
        options,
        Box::new(move |cc| {
            let settings_dir = crate::paths::config_dir();
            PhotocraftApp::setup_window(&cc.egui_ctx, AppTheme::default(), decision, settings_dir.as_deref());
            let wake = craft::host::Wake::new({
                let ctx = cc.egui_ctx.clone();
                move || ctx.request_repaint()
            });
            let files = Arc::new(crate::saf::AndroidFiles::new(wake.clone()));
            let mut services = crate::services::android(files);
            services.preset_store = settings_dir.map(|d| photocraft_engine::preset_store::open_dir_async(d.join("Presets")));
            let mut app = PhotocraftApp::with_context(cc.egui_ctx.clone(), Session::new(), services);
            // Long commands and file opens run as background jobs with progress and Cancel.
            app.background_jobs = true;
            if let Some(rs) = cc.wgpu_render_state.clone() {
                log::info!("photocraft-android: wgpu adapter {:?}", rs.adapter.get_info());
                app.set_wgpu(rs);
            }
            Ok(app)
        }),
    );
    match result {
        Ok(()) => log::info!("photocraft-android: event loop ended"),
        Err(e) => log::error!("photocraft-android: could not start: {e}"),
    }
}
