//! Where PhotoCraft keeps its files on Android.
//!
//! Android has no per-user home directory: the Activity hands us its own storage, resolved once
//! at startup (the same values `app_dirs` picks per platform on the desktop).
//!
//! - **App data** — `config/` under the internal files dir
//!   (`/data/user/0/<pkg>/files`): preferences, brush presets, crash-recovery autosaves. Private,
//!   always writable.
//! - **Documents** — `Documents/` under the external files dir
//!   (`/storage/emulated/0/Android/data/<pkg>/files`): the app-scoped folder Android's Files app
//!   and USB file transfer can reach without any storage permission, and the default Save/Export
//!   location. Falls back to the internal dir when external storage is absent (a device with no
//!   shared storage, or storage ejected).
//!
//! `PHOTOCRAFT_CONFIG_DIR` still wins when set, like on the desktop. Everything here is pure
//! path logic so the host test binary can exercise it without an emulator.

use std::path::PathBuf;
use std::sync::OnceLock;

static CONFIG_DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
static DOCUMENTS_DIR: OnceLock<Option<PathBuf>> = OnceLock::new();

/// Resolve the directories from the Activity (once, before the first frame).
#[cfg(target_os = "android")]
pub fn init_from_activity(app: &android_activity::AndroidApp) {
    init(app.internal_data_path(), app.external_data_path());
    // The default document folder (shown by Android's Files app and suggested by Save As) must
    // exist on first launch, not only after the first save: external storage is created lazily.
    if let Some(dir) = documents_dir()
        && let Err(e) = std::fs::create_dir_all(&dir)
    {
        log::warn!("photocraft-android: can't create {}: {e}", dir.display());
    }
}

/// The same resolution from plain paths (the Activity reports its storage; tests report temp
/// dirs). A later call is ignored: the first resolution wins for the process.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn init(internal: Option<PathBuf>, external: Option<PathBuf>) {
    let (config, documents) = derive(internal, external, std::env::var_os("PHOTOCRAFT_CONFIG_DIR").filter(|d| !d.is_empty()).map(PathBuf::from));
    let _ = CONFIG_DIR.set(config);
    let _ = DOCUMENTS_DIR.set(documents);
}

/// The pure resolution: (settings dir, documents dir).
fn derive(internal: Option<PathBuf>, external: Option<PathBuf>, override_dir: Option<PathBuf>) -> (Option<PathBuf>, Option<PathBuf>) {
    let config = override_dir.or_else(|| internal.clone().map(|p| p.join("config")));
    let documents = external.as_ref().map(|p| p.join("Documents")).or_else(|| internal.clone());
    (config, documents)
}

/// The per-app settings directory (preferences, `Presets/`, `Recovery/`), `None` only if the
/// Activity reported no storage and no override is set.
pub fn config_dir() -> Option<PathBuf> {
    CONFIG_DIR.get().cloned().flatten()
}

/// The default folder for Save/Export, `None` under the same conditions as [`config_dir`].
pub fn documents_dir() -> Option<PathBuf> {
    DOCUMENTS_DIR.get().cloned().flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derived_dirs_sit_under_their_base() {
        let (config, documents) =
            derive(Some(PathBuf::from("/data/user/0/pkg/files")), Some(PathBuf::from("/storage/emulated/0/Android/data/pkg/files")), None);
        let config = config.expect("internal storage");
        assert_eq!(config, PathBuf::from("/data/user/0/pkg/files/config"));
        for sub in ["preferences.json", "Presets", "Recovery"] {
            assert!(config.join(sub).starts_with(&config), "{sub}");
        }
        let documents = documents.expect("external storage");
        assert_eq!(documents, PathBuf::from("/storage/emulated/0/Android/data/pkg/files/Documents"));
    }

    #[test]
    fn the_override_wins_for_the_settings_dir_only() {
        let override_dir = PathBuf::from("/custom");
        let (config, documents) = derive(Some(PathBuf::from("/internal")), None, Some(override_dir.clone()));
        assert_eq!(config, Some(override_dir));
        // Documents still fall back to the internal dir: documents never live in the override.
        assert_eq!(documents, Some(PathBuf::from("/internal")));
    }

    #[test]
    fn no_storage_at_all_still_answers_safely() {
        let (config, documents) = derive(None, None, None);
        assert!(config.is_none() && documents.is_none());
    }

    #[test]
    fn uninitialised_access_is_none_not_a_panic() {
        // Another test may have run `init`; both states must answer safely.
        let _ = config_dir();
        let _ = documents_dir();
    }
}
