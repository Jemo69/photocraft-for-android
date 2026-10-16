//! The JNI side of the Storage Access Framework service: launching Android's document picker and
//! reading/writing `content://` documents through `ContentResolver`.
//!
//! The Java activity (`packaging/android/java/.../PhotoCraftActivity.java`) is a `NativeActivity`
//! subclass with three jobs: override `onActivityResult` and call back into
//! [`Java_ai_storyteller_photocraft_PhotoCraftActivity_nativePickResult`], start the picker intent
//! from [`start_pick`], and do the `Cursor`/stream work [`read_uri`], [`write_uri`] and
//! [`stat_uri`] need. The picker starts on the Java main thread; reads and writes run on whichever
//! thread calls them (a background save worker included) and attach themselves.
//!
//! Handles: `AndroidApp::vm_as_ptr` is the `JavaVM*`, and `activity_as_ptr` is an unowned JNI
//! global reference to the live Activity. Both live as long as the Activity, so the process keeps
//! the two words and borrows them for one JNI call at a time (the same pattern as the old
//! permission request).

// This module is the JNI glue: the unsafe blocks below are borrowed raw references documented with
// a SAFETY note, and only the `from_raw` calls use it.
#![allow(unsafe_code)]

use std::sync::OnceLock;

use android_activity::AndroidApp;
use jni::objects::{JObject, JObjectArray, JString};
use jni::{Env, EnvUnowned, JValue, JValueOwned, JavaVM};

use super::{OCTET, Request, STATE};

/// The Activity glue (cheap to clone: an `Arc` inside) and the raw (vm, activity) words.
static APP: OnceLock<AndroidApp> = OnceLock::new();
static JNI: OnceLock<(usize, usize)> = OnceLock::new();

/// Startup: keep what JNI calls need for the life of the Activity.
pub fn init(app: &AndroidApp) {
    let _ = JNI.set((app.vm_as_ptr() as usize, app.activity_as_ptr() as usize));
    let _ = APP.set(app.clone());
}

/// Launch the picker on the Java main thread. `android_main` runs on the glue's own thread; the
/// Activity's intents and the result callback belong to the Java main thread, which is also where
/// the app's JNI frame is safe to nest (the same reason permissions were asked there).
pub fn launch(request: Request) {
    let Some(app) = APP.get().cloned() else {
        log::warn!("photocraft-android: the picker needs the Activity");
        if let Some(state) = STATE.get() {
            state.fail(request.code, "the Android activity is not ready".into());
        }
        return;
    };
    let code = request.code;
    app.run_on_java_main_thread(Box::new(move || {
        if let Err(e) = start_pick(&request) {
            log::warn!("photocraft-android: cannot show the file picker: {e}");
            if let Some(state) = STATE.get() {
                state.fail(code, e);
            }
        }
    }));
}

/// `Activity.startPick(...)`: build and launch `ACTION_OPEN_DOCUMENT` or `ACTION_CREATE_DOCUMENT`.
fn start_pick(request: &Request) -> Result<(), String> {
    with_activity(|env, activity| {
        let (action, multiple) = match request.request.kind {
            craft::host::PickKind::Save => ("android.intent.action.CREATE_DOCUMENT", false),
            craft::host::PickKind::Folder => ("android.intent.action.OPEN_DOCUMENT_TREE", false),
            craft::host::PickKind::Open => ("android.intent.action.OPEN_DOCUMENT", false),
            craft::host::PickKind::OpenMany => ("android.intent.action.OPEN_DOCUMENT", true),
        };
        let jaction = env.new_string(action)?;
        // Open shows every file: a document provider often reports an unknown type for PSD,
        // pcraft and raw files, and a MIME filter would hide exactly the files PhotoCraft opens.
        // A create dialog gets a generic type too: a specific type makes the provider append its
        // extension to the name the user typed (a typed "art.pcraft" turned into "art.pcraft.png"),
        // and the app chooses the format from that name.
        let mimes: Vec<String> = if request.request.kind == craft::host::PickKind::Save { vec![OCTET.to_string()] } else { Vec::new() };
        let empty = env.new_string("")?;
        let jmimes = env.new_object_array(mimes.len() as jni::sys::jsize, jni::jni_str!("java/lang/String"), &empty)?;
        for (i, mime) in mimes.iter().enumerate() {
            let s = env.new_string(mime)?;
            jmimes.set_element(env, i, &s)?;
        }
        let name = env.new_string(super::save_title(&request.request))?;
        let initial = env.new_string(STATE.get().and_then(|s| s.last_uri(&request.request.purpose)).unwrap_or_default())?;
        let args = [
            JValue::Int(request.code),
            JValue::Object(&jaction),
            JValue::Object(&jmimes),
            JValue::Object(&name),
            JValue::Object(&initial),
            JValue::Bool(multiple),
        ];
        env.call_method(
            &activity,
            jni::jni_str!("startPick"),
            jni::jni_sig!("(ILjava/lang/String;[Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;Z)V"),
            &args,
        )
        .map(|_| ())
    })
    .map_err(|e| format!("startPick: {e}"))
}

/// Read a `content://` document: Java's `readUri` returns the bytes (the whole file, as the
/// `Files::read` contract asks).
pub fn read_uri(uri: &str) -> Result<Vec<u8>, String> {
    let label = uri.to_string();
    let uri = uri.to_string();
    with_activity(move |env, activity| {
        let juri = env.new_string(&uri)?;
        let value = env.call_method(activity, jni::jni_str!("readUri"), jni::jni_sig!("(Ljava/lang/String;)[B"), &[JValue::Object(&juri)])?;
        let JValueOwned::Object(obj) = value else { return Err(jni::errors::Error::NullPtr("readUri returned no bytes")) };
        // SAFETY: `readUri` is declared to return a byte array; the object is owned by this frame
        // and is immediately consumed by `convert_byte_array`.
        let bytes = unsafe { jni::objects::JByteArray::from_raw(env, obj.into_raw() as jni::sys::jarray) };
        Ok(env.convert_byte_array(&bytes)?)
    })
    .map_err(|e| format!("{label}: {e}"))
}

/// Write a `content://` document, truncating it (`"wt"`, as `ContentResolver` documents).
pub fn write_uri(uri: &str, bytes: &[u8]) -> Result<(), String> {
    let label = uri.to_string();
    let uri = uri.to_string();
    let bytes = bytes.to_vec();
    with_activity(move |env, activity| {
        let juri = env.new_string(&uri)?;
        let array = env.byte_array_from_slice(&bytes)?;
        env.call_method(activity, jni::jni_str!("writeUri"), jni::jni_sig!("(Ljava/lang/String;[B)V"), &[JValue::Object(&juri), JValue::Object(&array)])?;
        Ok(())
    })
    .map_err(|e| format!("{label}: {e}"))
}

/// The document's size and modification time, `None` when the provider does not answer (removed,
/// permission lost). This also answers `exists` (`Files::exists`).
pub fn stat_uri(uri: &str) -> Option<(u64, Option<std::time::SystemTime>)> {
    let uri = uri.to_string();
    with_activity(move |env, activity| {
        let juri = env.new_string(&uri)?;
        let value = env.call_method(activity, jni::jni_str!("statUri"), jni::jni_sig!("(Ljava/lang/String;)[J"), &[JValue::Object(&juri)])?;
        let JValueOwned::Object(obj) = value else { return Ok(None) };
        // SAFETY: `statUri` is declared to return a long array; the object is owned by this frame
        // and read once, at once.
        let array = unsafe { jni::objects::JLongArray::from_raw(env, obj.into_raw() as jni::sys::jarray) };
        let mut values = [0_i64; 3];
        array.get_region(env, 0, &mut values)?;
        if values[0] == 0 {
            return Ok(None);
        }
        let size = u64::try_from(values[1]).unwrap_or(0);
        let modified = u64::try_from(values[2]).ok().and_then(|ms| std::time::UNIX_EPOCH.checked_add(std::time::Duration::from_millis(ms)));
        Ok(Some((size, modified)))
    })
    .ok()
    .flatten()
}

/// Run `f` with the borrowed Activity on the calling thread. A Java exception is cleared so a
/// failed read can't poison later JNI calls.
fn with_activity<T>(f: impl FnOnce(&mut Env<'_>, &JObject<'_>) -> jni::errors::Result<T>) -> Result<T, String> {
    let &(vm, activity) = JNI.get().ok_or("no JavaVM/Activity")?;
    // SAFETY preconditions: `vm` is the `JavaVM*` from `AndroidApp::vm_as_ptr`, and `activity` is
    // the unowned JNI global reference `AndroidApp::activity_as_ptr` documents. Neither is freed
    // here; the Activity owns it, and this thread is attached for the duration of the call.
    let vm_ptr = std::ptr::NonNull::new(vm as *mut jni::sys::JavaVM).ok_or("no JavaVM")?;
    let vm = unsafe { JavaVM::from_raw(vm_ptr.as_ptr()) };
    vm.attach_current_thread(|env| -> jni::errors::Result<T> {
        // SAFETY: see above: an unowned global reference, borrowed for this call, never freed.
        let activity = unsafe { JObject::from_raw(env, activity as jni::sys::jobject) };
        match f(env, &activity) {
            Ok(value) => Ok(value),
            Err(e) => {
                let _ = env.exception_clear();
                Err(e)
            }
        }
    })
    .map_err(|e| e.to_string())
}

/// `PhotoCraftActivity.nativePickResult`: the picker's answer, called on the Java main thread.
///
/// SAFETY: this is the exact JNI symbol the Java activity declares
/// (`private static native void nativePickResult(int, int, String[], String[])`); `EnvUnowned`
/// is the JNI environment the JVM passes to a native method.
#[unsafe(no_mangle)]
#[allow(unsafe_code)]
pub extern "system" fn Java_ai_storyteller_photocraft_PhotoCraftActivity_nativePickResult<'local>(
    mut env: EnvUnowned<'local>,
    _class: jni::objects::JClass<'local>,
    code: jni::sys::jint,
    result: jni::sys::jint,
    uris: JObjectArray<'local, JString<'local>>,
    names: JObjectArray<'local, JString<'local>>,
) {
    env.with_env(|env| -> jni::errors::Result<()> {
        let uris = strings(env, &uris)?;
        let names = strings(env, &names)?;
        if let Some(state) = STATE.get() {
            state.finish(code, result, uris, names);
        } else {
            log::warn!("photocraft-android: a file picker answered before the file service existed");
        }
        Ok(())
    })
    .resolve::<jni::errors::ThrowRuntimeExAndDefault>();
}

/// A Java `String[]` as Rust strings (a null element is skipped).
fn strings(env: &mut Env<'_>, array: &JObjectArray<'_, JString<'_>>) -> jni::errors::Result<Vec<String>> {
    let len = array.len(env)?;
    let mut out = Vec::with_capacity(len.min(64));
    for i in 0..len {
        let element: JString = array.get_element(env, i)?;
        if element.is_null() {
            continue;
        }
        out.push(element.try_to_string(env)?);
    }
    Ok(out)
}
