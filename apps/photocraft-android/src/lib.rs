//! PhotoCraft for Android tablets.
//!
//! The NativeActivity shell: [`android_main`] starts eframe with the same
//! [`photocraft_ui_egui::PhotocraftApp`] the desktop and web shells use, wired to Android
//! platform services: Android's own document picker through the Storage Access Framework
//! (`saf.rs`, so imports and exports reach Downloads, Photos, Drive or an SD card), app-private
//! preferences and recovery, and an in-process image clipboard.
//!
//! Touch input (pinch to zoom, two-finger pan, long-press context menus, touch-sized targets)
//! lives in `photocraft_ui_egui::touch` so every shell that sees a touchscreen benefits.
//!
//! Everything except the Activity glue (`android-activity`, `jni`, `ndk-sys`, all
//! `[target.'cfg(target_os = "android")']`) compiles for a desktop host, so
//! `cargo clippy/test --workspace` in CI exercises the file queue, services and shell helpers
//! without an NDK.

#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]
// On a desktop host this crate only builds the shell's testable pieces (the Activity entry and
// its wiring are Android-only), so whole modules look unused; on Android the strict check stays.
#![cfg_attr(not(target_os = "android"), allow(dead_code))]

mod crash_guard;
mod logging;
mod paths;
mod saf;
mod services;
#[cfg(target_os = "android")]
mod shell;
mod ui_state;

/// The main-loop entry point `android-activity` calls on a dedicated thread once the Activity is
/// created (`android.app.lib_name` points NativeActivity at `libphotocraft_android.so`, which
/// exports `ANativeActivity_onCreate` from `android-activity`).
///
/// Never calls `std::process::exit`: the Activity owns the process, so this returns when the
/// event loop ends (the window is gone) and lets the glue finish the lifecycle.
#[cfg(target_os = "android")]
#[allow(unsafe_code)]
// SAFETY: android-activity documents this exact signature for the exported,
// unmangled `android_main` symbol it declares as `extern "Rust"`; no raw pointers are involved.
#[unsafe(no_mangle)]
fn android_main(app: android_activity::AndroidApp) {
    paths::init_from_activity(&app);
    saf::init_from_activity(&app);
    logging::init();
    log::info!("photocraft-android: started (data {:?}, files {:?})", paths::config_dir(), paths::documents_dir());
    shell::run(app);
}
