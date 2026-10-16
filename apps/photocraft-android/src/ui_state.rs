//! The saved window geometry and egui layout (`ui.ron`, written by eframe's persistence).
//!
//! Same hazard as the desktop shell (`apps/photocraft/src/ui_state.rs`): eframe restores this
//! state before any PhotoCraft code runs, and some values it doesn't check abort startup (a zero
//! or NaN zoom factor fails a `dpi` assertion). [`sanitize`] removes a file holding such values,
//! so the worst case is default panels, not a crash loop. A file that isn't RON at all is left
//! alone: eframe already ignores it.

use std::path::Path;

/// Coordinates beyond this many points or pixels are corrupt.
const MAX_COORD: f64 = 1.0e6;
/// egui's zoom factor is the UI scale over the display scale.
const ZOOM: std::ops::RangeInclusive<f64> = 0.1..=10.0;

/// Remove `path` if it holds state that would crash startup. Never fails: errors are logged.
pub fn sanitize(path: Option<&Path>) {
    let Some(path) = path else { return };
    let Ok(text) = std::fs::read_to_string(path) else { return };
    if let Err(why) = check(&text) {
        log::warn!("ignoring saved window layout {}: {why}", path.display());
        if let Err(e) = std::fs::remove_file(path) {
            log::warn!("could not remove {}: {e}", path.display());
        }
    }
}

/// `Err` names the first value that would crash startup.
fn check(text: &str) -> Result<(), String> {
    let Ok(kv) = ron::from_str::<std::collections::HashMap<String, String>>(text) else { return Ok(()) };
    for (key, value) in &kv {
        let Ok(v) = ron::from_str::<ron::Value>(value) else { continue };
        floats_sane(&v, 0).map_err(|e| format!("{key}: {e}"))?;
        let zoom = (key == "egui").then(|| field(&v, "options").and_then(|o| field(o, "zoom_factor")).and_then(as_f64)).flatten();
        if let Some(z) = zoom.filter(|z| !ZOOM.contains(z)) {
            return Err(format!("egui: zoom factor {z}"));
        }
    }
    Ok(())
}

/// Every float finite and within [`MAX_COORD`]; depth-limited (the file is untrusted).
fn floats_sane(v: &ron::Value, depth: usize) -> Result<(), String> {
    if depth > 64 {
        return Err("nested too deeply".into());
    }
    match v {
        ron::Value::Number(_) => match as_f64(v) {
            Some(f) if !f.is_finite() || f.abs() > MAX_COORD => Err(format!("value {f}")),
            _ => Ok(()),
        },
        ron::Value::Option(Some(inner)) => floats_sane(inner, depth + 1),
        ron::Value::Seq(items) => items.iter().try_for_each(|i| floats_sane(i, depth + 1)),
        ron::Value::Map(m) => m.iter().try_for_each(|(k, v)| floats_sane(k, depth + 1).and_then(|()| floats_sane(v, depth + 1))),
        _ => Ok(()),
    }
}

fn as_f64(v: &ron::Value) -> Option<f64> {
    match v {
        ron::Value::Number(ron::value::Number::F32(f)) => Some(f64::from(f.get())),
        ron::Value::Number(ron::value::Number::F64(f)) => Some(f.get()),
        _ => None,
    }
}

/// The `name` field of a map value, if it is a map that has it.
fn field<'a>(v: &'a ron::Value, name: &str) -> Option<&'a ron::Value> {
    match v {
        ron::Value::Map(m) => m.get(&ron::Value::String(name.into())),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The shape eframe writes: a JSON-ish map of key → RON string (same fixture style as the
    /// desktop shell's `ui_state` tests, against the same `ron` version).
    fn file(window: &str, zoom: &str) -> String {
        let egui = format!("(options:(zoom_factor:{zoom},max_passes:2),data:([(18446744073709551615,(ron:\"(x:1.0)\"))]))");
        format!("{{\"window\":{window:?},\"egui\":{egui:?}}}")
    }

    const WINDOW: &str = "(inner_position_pixels:Some((x:616.0,y:430.0)),fullscreen:false,inner_size_points:Some((x:1100.0,y:760.0)))";

    fn temp(text: &str) -> std::path::PathBuf {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let p = std::env::temp_dir().join(format!("photocraft-android-ui-{}-{}", std::process::id(), N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
        std::fs::write(&p, text).unwrap();
        p
    }

    #[test]
    fn a_corrupt_zoom_is_removed() {
        let p = temp(&file(WINDOW, "0.0"));
        sanitize(Some(&p));
        assert!(!p.exists(), "a zero zoom factor must not reach eframe");
        // …and the other values that aborted startup at launch.
        for zoom in ["NaN", "1e30", "-1.0"] {
            let p = temp(&file(WINDOW, zoom));
            sanitize(Some(&p));
            assert!(!p.exists(), "zoom {zoom}");
        }
    }

    #[test]
    fn sane_state_survives() {
        let p = temp(&file(WINDOW, "1.0"));
        sanitize(Some(&p));
        assert!(p.exists(), "normal layouts are kept");
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn non_ron_and_missing_files_are_left_alone() {
        // eframe ignores files and entries it can't parse, so they can't crash it.
        for text in ["not ron {{{", "{\"window\":\"(((\"}", "[1,2,3]"] {
            let p = temp(text);
            sanitize(Some(&p));
            assert!(p.exists(), "{text:?}");
            let _ = std::fs::remove_file(p);
        }
        sanitize(None); // no path: no panic
        sanitize(Some(Path::new("/definitely/missing/ui.ron")));
    }
}
