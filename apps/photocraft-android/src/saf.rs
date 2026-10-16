//! The Storage Access Framework file service: Android's system document picker, and content
//! `content://` reads and writes for the documents it returns.
//!
//! This is the Android implementation of [`craft::host::Files`], the same seam the desktop uses
//! for `rfd` dialogs and the web for file inputs. A pick launches Android's own picker
//! (`ACTION_OPEN_DOCUMENT` / `ACTION_CREATE_DOCUMENT`, through the Java activity in
//! `packaging/android/java`), the user may choose any provider — Downloads, Photos, Drive, an SD
//! card, another app's folder — and the answer comes back as a persistable `content://` URI. The
//! app then treats that URI as the file's path: [`Files::read`] and [`Files::write`] route it
//! through `ContentResolver`, while the app's own `Documents/` and `config/` folders keep using
//! ordinary paths. Nothing needs a runtime storage permission: the picker grants access to exactly
//! what the user chose, and `takePersistableUriPermission` keeps it across restarts (Open Recent
//! and Save both work later).
//!
//! The Java side is deliberately tiny (a `NativeActivity` subclass overriding `onActivityResult`,
//! plus `readUri`/`writeUri`/`statUri` helpers); all PhotoCraft behaviour lives here.
//!
//! Host builds (CI, `cargo test`) compile this module without an NDK: picks answer
//! [`Picked::Unavailable`] and ordinary paths use `std::fs`, so the queue logic and the MIME
//! mapping stay testable.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use craft::host::{FileError, Files, PendingPick, PickAnswer, PickId, PickKind, PickRequest, Picked, WriteIntent};

/// A SAF URI, the only "path" that is not a real file-system path.
pub fn is_content(path: &Path) -> bool {
    path.to_str().is_some_and(|s| s.starts_with("content:"))
}

/// A content path and the file name the picker gave it, when the app attached one
/// (`content://…/document/42#art.png`).
///
/// The app chooses the export format from the path's extension, and a document URI carries none:
/// the picker's display name rides along as a fragment so `Path::extension` sees `.png`, `.psd`
/// or `.pcraft`. ContentResolver never sees it — every call strips it first.
pub fn split_content(path: &Path) -> (String, Option<String>) {
    let s = path.to_string_lossy();
    if let Some(rest) = s.strip_prefix("content:")
        && let Some((uri, name)) = rest.split_once('#')
    {
        return (format!("content:{uri}"), Some(name.to_string()));
    }
    (s.into_owned(), None)
}

/// The base `content://` URI of a content path (the display-name fragment removed).
pub fn content_uri(path: &Path) -> String {
    split_content(path).0
}

/// One pick waiting for its answer (queued or on screen).
#[derive(Clone)]
struct Request {
    id: PickId,
    /// The `startActivityForResult` code the Java activity hands back.
    code: i32,
    request: PickRequest,
    /// A [`Files::save`]: the bytes are written to the chosen document when the answer comes.
    bytes: Option<Vec<u8>>,
}

impl std::fmt::Debug for Request {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Request").field("id", &self.id).field("code", &self.code).field("request", &self.request).finish()
    }
}

/// The shared pick queue. [`AndroidFiles`] holds it; the JNI result callback finds it through
/// [`STATE`] (one activity, one service per process).
pub struct State {
    inner: Mutex<Inner>,
    wake: craft::host::Wake,
}

#[derive(Default)]
struct Inner {
    next_id: u64,
    next_code: i32,
    queue: VecDeque<Request>,
    showing: Option<Request>,
    answers: Vec<PickAnswer>,
    /// The last document each purpose picked, used as the next request's starting point.
    last: std::collections::HashMap<String, String>,
}

impl State {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn enqueue(&self, request: PickRequest, bytes: Option<Vec<u8>>) -> PickId {
        let id = {
            let mut inner = self.lock();
            inner.next_id = inner.next_id.wrapping_add(1);
            inner.next_code = inner.next_code.wrapping_add(1);
            let id = PickId(inner.next_id);
            let code = inner.next_code;
            inner.queue.push_back(Request { id, code, request, bytes });
            id
        };
        self.pump();
        id
    }

    /// Show the next queued pick when none is on screen.
    fn pump(&self) {
        let next = {
            let mut inner = self.lock();
            if inner.showing.is_some() {
                return;
            }
            let Some(request) = inner.queue.pop_front() else { return };
            inner.showing = Some(request.clone());
            request
        };
        launch(next, self);
    }

    /// The user answered (or the picker was cancelled). `uris`/`names` are empty on cancel.
    fn finish(&self, code: i32, result: i32, uris: Vec<String>, names: Vec<String>) {
        let request = {
            let mut inner = self.lock();
            match inner.showing.as_ref() {
                Some(r) if r.code == code => inner.showing.take(),
                _ => None,
            }
        };
        let Some(request) = request else {
            log::warn!("photocraft-android: a SAF result for an unknown request {code} (result {result})");
            return;
        };
        let picked = answer(&request, result, uris, names);
        {
            let mut inner = self.lock();
            if let Some(uri) = picked.first_path().filter(|p| is_content(p)) {
                inner.last.insert(request.request.purpose.clone(), content_uri(&uri));
            }
            inner.answers.push(PickAnswer { id: request.id, request: request.request, picked });
        }
        self.wake.wake();
        self.pump();
    }

    /// The picker could not be shown: its answer is [`Picked::Unavailable`], not a silent hang.
    fn fail(&self, code: i32, why: String) {
        let request = {
            let mut inner = self.lock();
            if inner.showing.as_ref().is_some_and(|r| r.code == code) { inner.showing.take() } else { None }
        };
        let Some(request) = request else { return };
        log::warn!("photocraft-android: no file picker: {why}");
        let mut inner = self.lock();
        inner.answers.push(PickAnswer { id: request.id, request: request.request, picked: Picked::Unavailable(why) });
        drop(inner);
        self.wake.wake();
        self.pump();
    }

    fn take(&self, id: PickId) -> Option<Picked> {
        let mut inner = self.lock();
        let at = inner.answers.iter().position(|a| a.id == id)?;
        Some(inner.answers.remove(at).picked)
    }

    fn forget(&self, id: PickId) {
        let mut inner = self.lock();
        inner.answers.retain(|a| a.id != id);
        inner.queue.retain(|r| r.id != id);
    }

    fn pending(&self) -> Option<PendingPick> {
        let inner = self.lock();
        let r = inner.showing.as_ref().or_else(|| inner.queue.front())?;
        Some(PendingPick { request: r.request.clone(), sheet: false })
    }

    fn last_folder(&self, purpose: &str) -> Option<PathBuf> {
        self.lock().last.get(purpose).map(PathBuf::from)
    }

    fn last_uri(&self, purpose: &str) -> Option<String> {
        self.lock().last.get(purpose).cloned()
    }
}

/// The queue's process-wide instance, for the JNI result callback (which the Java thread calls).
static STATE: OnceLock<Arc<State>> = OnceLock::new();

/// The Android file service. One per process, installed in `Services::files`.
pub struct AndroidFiles {
    state: Arc<State>,
}

impl AndroidFiles {
    pub fn new(wake: craft::host::Wake) -> Self {
        let state = Arc::new(State { inner: Mutex::new(Inner::default()), wake });
        let _ = STATE.set(state.clone());
        Self { state }
    }
}

impl AndroidFiles {
    /// Size and modification time of a document (a plain path, or a SAF URI the provider
    /// reports). `None` when it can't be read.
    pub fn stamp(&self, path: &Path) -> Option<(u64, Option<std::time::SystemTime>)> {
        if is_content(path) {
            #[cfg(target_os = "android")]
            return android::stat_uri(&content_uri(path));
            #[cfg(not(target_os = "android"))]
            return None;
        }
        let meta = std::fs::metadata(path).ok()?;
        Some((meta.len(), meta.modified().ok()))
    }
}

impl Files for AndroidFiles {
    fn pick(&self, request: PickRequest) -> PickId {
        self.state.enqueue(request, None)
    }

    fn take_answer(&self, id: PickId) -> Option<Picked> {
        self.state.take(id)
    }

    fn forget(&self, id: PickId) {
        self.state.forget(id);
    }

    fn pending_pick(&self) -> Option<PendingPick> {
        self.state.pending()
    }

    fn read(&self, path: &Path) -> Result<Vec<u8>, FileError> {
        if !is_content(path) {
            return std::fs::read(path).map_err(|e| io_error(e, path));
        }
        #[cfg(target_os = "android")]
        return android::read_uri(&content_uri(path)).map_err(FileError::Other);
        #[cfg(not(target_os = "android"))]
        Err(FileError::Unsupported)
    }

    fn write(&self, path: &Path, bytes: &[u8], _intent: WriteIntent) -> Result<bool, FileError> {
        if !is_content(path) {
            let tmp = path.with_extension(format!("{}.tmp", path.extension().and_then(|e| e.to_str()).unwrap_or("")));
            std::fs::write(&tmp, bytes).map_err(|e| io_error(e, path))?;
            std::fs::rename(&tmp, path).map_err(|e| io_error(e, path))?;
            return Ok(false);
        }
        #[cfg(target_os = "android")]
        {
            android::write_uri(&content_uri(path), bytes).map_err(FileError::Other)?;
            Ok(false)
        }
        #[cfg(not(target_os = "android"))]
        Err(FileError::Unsupported)
    }

    fn exists(&self, path: &Path) -> bool {
        if !is_content(path) {
            return path.exists();
        }
        #[cfg(target_os = "android")]
        return android::stat_uri(&content_uri(path)).is_some();
        #[cfg(not(target_os = "android"))]
        false
    }

    fn last_folder(&self, purpose: &str) -> Option<PathBuf> {
        self.state.last_folder(purpose)
    }

    fn save(&self, request: PickRequest, bytes: Vec<u8>) -> PickId {
        self.state.enqueue(request, Some(bytes))
    }

    fn can_pick(&self) -> bool {
        cfg!(target_os = "android")
    }

    fn browser_saves(&self) -> bool {
        false
    }

    fn answer_next(&self, _picked: Picked) -> Result<(), FileError> {
        Err(FileError::Unsupported)
    }
}

/// The answer to one pick, and the write a [`Files::save`] performs before answering.
fn answer(request: &Request, result: i32, uris: Vec<String>, names: Vec<String>) -> Picked {
    if result != ANDROID_RESULT_OK || uris.is_empty() {
        return Picked::Cancelled;
    }
    // Carry the picker's display name on every content path (`content://…/42#art.png`): the app
    // names documents and chooses formats by the extension, and a document URI has none.
    let named = |i: usize| {
        let name = names.get(i).filter(|n| !n.is_empty()).map(|n| {
            // A bare typed name gets the request's extension, so the format is still known.
            if Path::new(n).extension().is_none()
                && let Some(ext) = &request.request.suggested_extension
            {
                return format!("{n}.{ext}");
            }
            n.clone()
        });
        match name {
            Some(name) => PathBuf::from(format!("{}#{name}", uris[i])),
            None => PathBuf::from(&uris[i]),
        }
    };
    let paths: Vec<PathBuf> = (0..uris.len()).map(named).collect();
    // A save writes the bytes to the chosen document now, as the desktop file service does.
    if let Some(bytes) = &request.bytes {
        let path = paths[0].clone();
        let uri = content_uri(&path);
        return match write_bytes(&uri, bytes) {
            Ok(()) => Picked::Saved { path, file_type: None },
            Err(e) => Picked::Failed(e),
        };
    }
    if request.request.kind == PickKind::Save {
        return Picked::Saved { path: paths[0].clone(), file_type: None };
    }
    if request.request.kind == PickKind::Open && paths.len() == 1 {
        return Picked::Paths(paths);
    }
    // OpenMany (and an Open that unexpectedly answered several): the app opens each in name order.
    Picked::Paths(paths)
}

fn write_bytes(uri_or_path: &str, bytes: &[u8]) -> Result<(), String> {
    let path = Path::new(uri_or_path);
    if is_content(path) {
        #[cfg(target_os = "android")]
        return android::write_uri(&content_uri(path), bytes);
        #[cfg(not(target_os = "android"))]
        let _ = bytes;
        #[cfg(not(target_os = "android"))]
        return Err("not available on this platform".into());
    }
    let tmp = path.with_extension(format!("{}.tmp", path.extension().and_then(|e| e.to_str()).unwrap_or("")));
    std::fs::write(&tmp, bytes).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())
}

fn io_error(e: std::io::Error, path: &Path) -> FileError {
    match e.kind() {
        std::io::ErrorKind::NotFound => FileError::NotFound(path.to_path_buf()),
        std::io::ErrorKind::PermissionDenied => FileError::PermissionDenied(path.to_path_buf()),
        _ => FileError::Other(e.to_string()),
    }
}

/// Android's `Activity.RESULT_OK`.
const ANDROID_RESULT_OK: i32 = -1;

const OCTET: &str = "application/octet-stream";

/// The name a create dialog shows: the request's file name without any folder (and without the
/// display-name fragment of a content path), so the provider's title field reads "art.psd" rather
/// than the document's whole URI.
pub fn save_title(request: &PickRequest) -> String {
    let Some(name) = &request.file_name else {
        return request.suggested_extension.as_ref().map(|ext| format!("Untitled.{ext}")).unwrap_or_default();
    };
    // The app forms the suggestion from the open document's path, so it can arrive as a content
    // path whose last segment is the provider's document id (`…/document/msf%3A1000000065#art.png`)
    // or with the display-name fragment alone. The name the user edits is the part after `#`.
    let name = if let Some((_, display)) = name.rsplit_once('#') {
        display.to_string()
    } else if name.starts_with("content:") {
        split_content(Path::new(name)).0.rsplit('/').next().unwrap_or(name).to_string()
    } else {
        Path::new(name).file_name().and_then(|n| n.to_str()).unwrap_or(name).to_string()
    };
    if name.is_empty() { request.suggested_extension.as_ref().map(|ext| format!("Untitled.{ext}")).unwrap_or_default() } else { name }
}

/// Startup (Android): keep the Activity for the picker and the result callback.
#[cfg(target_os = "android")]
pub fn init_from_activity(app: &android_activity::AndroidApp) {
    android::init(app);
}

/// The Java-side picker and content I/O, called on the Java main thread.
#[cfg(target_os = "android")]
mod android;

/// Host builds have no picker: every pick answers [`Picked::Unavailable`] instead of hanging.
#[cfg(not(target_os = "android"))]
fn launch(request: Request, state: &State) {
    state.fail(request.code, "the file picker needs Android".into());
}

#[cfg(target_os = "android")]
fn launch(request: Request, _state: &State) {
    android::launch(request);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_uris_are_recognised_and_plain_paths_are_not() {
        assert!(is_content(Path::new("content://com.android.providers.downloads/document/42")));
        assert!(!is_content(Path::new("/storage/emulated/0/Download/art.png")));
    }

    #[test]
    fn a_save_title_is_a_plain_file_name() {
        assert_eq!(save_title(&PickRequest::save("document").file_name("/home/me/art.psd")), "art.psd");
        assert_eq!(save_title(&PickRequest::save("document").file_name("content://docs/42#art.pcraft")), "art.pcraft");
        assert_eq!(save_title(&PickRequest::save("document").file_name("content://docs/42")), "42");
        // The suggestion can be the provider's document id (percent-encoded) with the name attached.
        assert_eq!(save_title(&PickRequest::save("document").file_name("msf%3A1000000065#art.png")), "art.png");
        let bare = PickRequest::save("document").suggested_extension("png");
        assert_eq!(save_title(&bare), "Untitled.png");
    }

    #[test]
    fn a_cancel_answers_cancelled_not_a_path() {
        let request = Request { id: PickId(1), code: 1, request: PickRequest::open("document"), bytes: None };
        assert_eq!(answer(&request, 0, vec![], vec![]), Picked::Cancelled);
        assert_eq!(answer(&request, ANDROID_RESULT_OK, vec![], vec![]), Picked::Cancelled);
    }

    #[test]
    fn a_save_answer_records_the_content_path() {
        let request = Request { id: PickId(1), code: 1, request: PickRequest::save("document").file_name("art.png"), bytes: None };
        let picked = answer(&request, ANDROID_RESULT_OK, vec!["content://docs/1".into()], vec!["art.png".into()]);
        assert_eq!(picked, Picked::Saved { path: PathBuf::from("content://docs/1#art.png"), file_type: None });
        assert!(picked.records_file());
        // The name fragment is how the format is chosen, and `Path` reads it as an extension.
        assert_eq!(Path::new("content://docs/1#art.png").extension().and_then(|e| e.to_str()), Some("png"));
        assert_eq!(content_uri(Path::new("content://docs/1#art.png")), "content://docs/1");
    }

    #[test]
    fn an_open_answers_every_chosen_file() {
        let request = Request { id: PickId(1), code: 1, request: PickRequest::open_many("document"), bytes: None };
        let picked = answer(&request, ANDROID_RESULT_OK, vec!["content://a".into(), "content://b".into()], vec![]);
        assert_eq!(picked.paths(), [PathBuf::from("content://a"), PathBuf::from("content://b")]);
    }

    #[test]
    fn the_queue_keeps_one_pick_on_screen_and_answers_in_order() {
        // Host builds answer Unavailable immediately, so the queue drains; the ids still count up.
        let files = AndroidFiles::new(craft::host::Wake::none());
        let a = files.pick(PickRequest::open("document"));
        let b = files.pick(PickRequest::open("document"));
        assert_ne!(a, b);
        assert!(files.take_answer(a).is_some());
        assert!(files.take_answer(b).is_some());
        assert!(files.take_answer(a).is_none(), "an answer is taken once");
    }

    #[test]
    fn forgetting_a_pick_drops_its_answer() {
        let files = AndroidFiles::new(craft::host::Wake::none());
        let id = files.pick(PickRequest::open("document"));
        files.forget(id);
        assert!(files.take_answer(id).is_none());
    }
}
