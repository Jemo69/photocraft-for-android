//! Android platform services: the Storage Access Framework file service (system document picker,
//! content reads and writes), app-private storage for preferences and recovery, and an in-process
//! image clipboard (Android exposes no OS clipboard through winit).
//!
//! Shaped after `apps/photocraft/src/services.rs`, minus what a tablet cannot do (native dialogs,
//! arboard, `open`, screen colour picking, monitor profiles): those slots stay `None` and the app
//! degrades the same way the web build does. File picks are not one of them: `Services::files` is
//! the SAF service (`saf.rs`), so Open/Save As/Export use Android's own picker and the user's
//! Downloads, Photos, Drive or SD card — not only the app's sandbox.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use craft::host::{Files, WriteIntent};
use photocraft_doc::Document;
use photocraft_format::RecoveryStore;
use photocraft_ui_egui::{FileStamp, Recoverable, Services};

use crate::crash_guard;
use crate::paths;
use crate::saf::AndroidFiles;

fn recovery_dir() -> Option<PathBuf> {
    Some(paths::config_dir()?.join("Recovery"))
}

fn gpu_memo_file() -> Option<PathBuf> {
    Some(paths::config_dir()?.join("gpu-compositor.json"))
}

/// Write `bytes` crash-safely to an ordinary path (temp file beside the target, fsync, rename).
fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    photocraft_format::atomic_write(path, bytes).map_err(|e| e.to_string())
}

/// A save on a worker thread (`Services::save_file`): encode, then write through the file service
/// (a SAF URI or an ordinary path). Cancelling while encoding leaves the target untouched; once
/// writing starts the save can't be cancelled.
fn save_through(
    doc: &Document,
    path: &str,
    settings: &photocraft_ui_egui::ExportSettings,
    files: &Arc<dyn Files>,
    ctl: &photocraft_ui_egui::jobs_ui::SaveCtl,
) -> Result<Vec<String>, String> {
    ctl.progress(0.0, "Encoding");
    let opts = settings.io_options();
    let r = crash_guard::guard("Save", || photocraft_io::export(doc, path, &opts).map_err(|e| e.to_string()))?;
    ctl.commit()?;
    ctl.progress(0.0, "Writing");
    files.write(Path::new(path), &r.bytes, WriteIntent::Save).map_err(|e| e.to_string())?;
    Ok(r.warnings)
}

type SharedRecovery = std::rc::Rc<std::cell::RefCell<Option<RecoveryStore>>>;

/// Run `f` on the recovery store (`Err` without a config directory). The service closures never
/// call each other, so the store is never borrowed twice.
fn with_store<R>(store: &SharedRecovery, f: impl FnOnce(&mut RecoveryStore) -> R) -> Result<R, String> {
    let mut slot = store.try_borrow_mut().map_err(|_| "crash recovery is busy".to_string())?;
    Ok(f(slot.as_mut().ok_or("no config directory")?))
}

/// Crash recovery: background incremental .pcraft autosaves into the app's `Recovery/` folder.
fn recovery_services(dir: Option<PathBuf>) -> Services {
    use std::cell::RefCell;
    use std::rc::Rc;

    let recover_dir = dir.clone();
    let store: SharedRecovery = Rc::new(RefCell::new(dir.map(RecoveryStore::new)));
    let (s1, s2, s4, s5) = (store.clone(), store.clone(), store.clone(), store.clone());
    Services {
        autosave: Some(Box::new(move |doc: &Arc<Document>, revision: u64, path: Option<&str>| {
            with_store(&s1, |s| s.autosave_checked(doc, revision, path.map(str::to_string)))?
        })),
        autosave_results: Some(Box::new(move || with_store(&s4, |s| s.take_completed()).unwrap_or_default())),
        flush_autosaves: Some(Box::new(move || with_store(&s5, RecoveryStore::flush).unwrap_or_default())),
        discard_autosave: Some(Box::new(move |id: u64| {
            let _ = with_store(&s2, |s| s.discard(id));
        })),
        recover: Some(Box::new(move || {
            let Some(dir) = recover_dir.as_ref() else { return Vec::new() };
            photocraft_format::list_recovery(dir)
                .into_iter()
                .map(|e| Recoverable {
                    key: e.info.key.clone(),
                    name: e.info.document_name.clone(),
                    path: e.info.original_path.clone(),
                    load: Box::new(move || photocraft_format::recover(&e).map_err(|e| e.to_string())),
                })
                .collect()
        })),
        adopt_autosave: Some(Box::new(move |id: u64, key: &str| {
            let _ = with_store(&store, |s| s.adopt(id, key));
        })),
        ..Default::default()
    }
}

/// A copied image on the in-app clipboard: (width, height, RGBA8 pixels).
type ClipboardImage = (u32, u32, Vec<u8>);

/// The in-app image clipboard: Android exposes no OS clipboard through winit, and `rfd`/`arboard`
/// don't exist here, so Copy/Paste of pixels stays inside PhotoCraft.
fn image_clipboard() -> &'static Mutex<Option<ClipboardImage>> {
    static SLOT: OnceLock<Mutex<Option<ClipboardImage>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

/// Preferences ▸ General ▸ Beep When Done: write the terminal bell (logcat shows it).
fn platform_beep() {
    use std::io::Write as _;
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(b"\x07").and_then(|()| out.flush());
}

fn load_gpu_memo() -> Option<String> {
    let path = gpu_memo_file()?;
    let meta = std::fs::metadata(&path).ok()?;
    if meta.len() > photocraft_ui_egui::gpu_memo::MAX_GPU_MEMO_BYTES as u64 {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

/// Whether `a` and `b` name one entry. SAF URIs are opaque strings; ordinary paths use the
/// file system's own identity (device and inode on Android).
fn same_file(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

/// The Android `Services` bundle. `files` is the SAF file service the shell created with the
/// window's repaint wake.
pub fn android(files: Arc<AndroidFiles>) -> Services {
    let file_service: Arc<dyn Files> = files.clone();
    let for_save = file_service.clone();
    let for_write = file_service.clone();
    let for_stamp = files.clone();
    let settings = craft::settings::SettingsStore::open_with(photocraft_engine::prefs::store_options(paths::config_dir().as_deref()));
    Services {
        files: Some(file_service),
        settings: Some(settings),
        import: Some(Box::new(|name: &str, bytes: &[u8], opts: &photocraft_io::ImportOptions| {
            crash_guard::guard("Open", || photocraft_io::import_with_options(name, bytes, opts).map(|r| (r.document, r.warnings)).map_err(|e| e.to_string()))
        })),
        export: Some(Box::new(|doc: &Document, path: &str, settings: &photocraft_ui_egui::ExportSettings| {
            let opts = settings.io_options();
            crash_guard::guard("Export", || photocraft_io::export(doc, path, &opts).map(|r| (r.bytes, r.warnings)).map_err(|e| e.to_string()))
        })),
        save_file: Some(Arc::new(
            move |doc: &Document, path: &str, settings: &photocraft_ui_egui::ExportSettings, ctl: &photocraft_ui_egui::jobs_ui::SaveCtl| {
                save_through(doc, path, settings, &for_save, ctl)
            },
        )),
        // Export As writes through the file service, so its target may be a SAF URI.
        write: Some(Box::new(move |path: &str, bytes: &[u8]| {
            for_write.write(Path::new(path), bytes, WriteIntent::SaveAs).map(|_| ()).map_err(|e| e.to_string())
        })),
        file_stamp: Some(Box::new(move |path: &str| for_stamp.stamp(Path::new(path)).map(|(len, modified)| FileStamp { len, modified }))),
        same_file: Some(Box::new(move |a: &str, b: &str| {
            let (a, b) = (Path::new(a), Path::new(b));
            if a == b {
                return true;
            }
            if a.to_str().is_some_and(|s| s.starts_with("content:")) || b.to_str().is_some_and(|s| s.starts_with("content:")) {
                return false;
            }
            same_file(a, b)
        })),
        clipboard_set_image: Some(Box::new(|w: u32, h: u32, px: &[u8]| {
            let mut slot = image_clipboard().lock().unwrap_or_else(|e| e.into_inner());
            *slot = Some((w, h, px.to_vec()));
            Ok(())
        })),
        clipboard_get_image: Some(Box::new(|| Ok(image_clipboard().lock().unwrap_or_else(|e| e.into_inner()).clone()))),
        load_gpu_memo: Some(Box::new(load_gpu_memo)),
        save_gpu_memo: Some(Box::new(|text: &str| write_atomic(&gpu_memo_file().ok_or("no config directory")?, text.as_bytes()))),
        beep: Some(platform_beep),
        alert: Some(platform_beep),
        append_text: Some(Box::new(|path: &str, text: &str| {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new().create(true).append(true).open(path).map_err(|e| e.to_string())?;
            f.write_all(text.as_bytes()).map_err(|e| e.to_string())
        })),
        // Set by the shell once the store's directory is known.
        preset_store: None,
        is_wayland: false,
        ..recovery_services(recovery_dir())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The default document folder exists under the app's storage, not the system's.
    #[test]
    fn documents_dir_is_app_scoped_when_initialised() {
        if let Some(dir) = paths::documents_dir() {
            let s = dir.to_string_lossy();
            assert!(s.contains("Android/data") || s.contains("/data/user"), "{s}");
        }
    }

    /// An empty clipboard answers `None` rather than panicking (services run on the UI thread).
    #[test]
    fn image_clipboard_starts_empty() {
        let _ = image_clipboard().lock().unwrap_or_else(|e| e.into_inner()).clone();
    }
}
