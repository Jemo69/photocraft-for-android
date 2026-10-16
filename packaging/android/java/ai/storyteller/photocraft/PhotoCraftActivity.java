// PhotoCraft for Android: the NativeActivity subclass that owns the Storage Access Framework
// picker. Everything else (the UI, documents, encoding) is the Rust library this activity loads.
//
// Android delivers an activity result to the Activity's Java `onActivityResult`; the NDK does not
// forward it, so the Rust side cannot receive a picker answer without this class. It is kept as
// small as possible: start the system document picker, hand its URIs back, and expose the three
// ContentResolver calls the Rust file service needs (read, write, stat).

package ai.storyteller.photocraft;

import android.app.NativeActivity;
import android.content.ClipData;
import android.content.Intent;
import android.database.Cursor;
import android.net.Uri;
import android.provider.DocumentsContract;
import android.provider.DocumentsContract.Document;
import android.provider.OpenableColumns;

import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.util.ArrayList;

public class PhotoCraftActivity extends NativeActivity {
    // NativeActivity loads the Rust library for android_main, but the JVM associates native
    // methods with the class loader's own list: load it here too (idempotent) so
    // nativePickResult below resolves. Without this the picker result throws
    // UnsatisfiedLinkError and takes the app down.
    static {
        System.loadLibrary("photocraft_android");
    }

    /** The picker answered: code is the request code, uris/names are empty when cancelled. */
    private static native void nativePickResult(int code, int resultCode, String[] uris, String[] names);

    @Override
    protected void onActivityResult(int requestCode, int resultCode, Intent data) {
        super.onActivityResult(requestCode, resultCode, data);
        ArrayList<String> uris = new ArrayList<>();
        ArrayList<String> names = new ArrayList<>();
        if (data != null && resultCode == RESULT_OK) {
            int flags = data.getFlags() & (Intent.FLAG_GRANT_READ_URI_PERMISSION | Intent.FLAG_GRANT_WRITE_URI_PERMISSION);
            ClipData clip = data.getClipData();
            if (clip != null) {
                for (int i = 0; i < clip.getItemCount(); i++) {
                    add(clip.getItemAt(i).getUri(), uris, names, flags);
                }
            } else if (data.getData() != null) {
                add(data.getData(), uris, names, flags);
            }
        }
        nativePickResult(requestCode, resultCode, uris.toArray(new String[0]), names.toArray(new String[0]));
    }

    private void add(Uri uri, ArrayList<String> uris, ArrayList<String> names, int flags) {
        if (uri == null) {
            return;
        }
        try {
            // Keeps access across restarts, so Open Recent and Save work on the same document later.
            getContentResolver().takePersistableUriPermission(uri, flags);
        } catch (Throwable ignored) {
            // Some providers grant only for the session; the document still opens now.
        }
        uris.add(uri.toString());
        names.add(displayName(uri));
    }

    private String displayName(Uri uri) {
        try (Cursor c = getContentResolver().query(uri, new String[] { OpenableColumns.DISPLAY_NAME }, null, null, null)) {
            if (c != null && c.moveToFirst()) {
                String name = c.getString(0);
                if (name != null && !name.isEmpty()) {
                    return name;
                }
            }
        } catch (Throwable ignored) {
            // Fall through to the URI's last segment.
        }
        String last = uri.getLastPathSegment();
        return last == null || last.isEmpty() ? "untitled" : last;
    }

    /** Called from Rust through JNI, on the Java main thread. */
    public void startPick(int code, String action, String[] mimeTypes, String name, String initialUri, boolean multiple) {
        Intent intent = new Intent(action);
        intent.addCategory(Intent.CATEGORY_OPENABLE);
        boolean creating = Intent.ACTION_CREATE_DOCUMENT.equals(action);
        if (creating && mimeTypes != null && mimeTypes.length > 0) {
            // A create dialog names the document's type; the file manager then offers that
            // extension. Open starts wide and filters with EXTRA_MIME_TYPES instead.
            intent.setType(mimeTypes[0]);
        } else {
            intent.setType("*/*");
            if (mimeTypes != null && mimeTypes.length > 0) {
                intent.putExtra(Intent.EXTRA_MIME_TYPES, mimeTypes);
            }
        }
        if (creating) {
            if (name != null && !name.isEmpty()) {
                intent.putExtra(Intent.EXTRA_TITLE, name);
            }
        } else if (multiple) {
            intent.putExtra(Intent.EXTRA_ALLOW_MULTIPLE, true);
        }
        if (initialUri != null && !initialUri.isEmpty()) {
            try {
                intent.putExtra(DocumentsContract.EXTRA_INITIAL_URI, Uri.parse(initialUri));
            } catch (Throwable ignored) {
                // An older provider or an unparseable last document: start wherever the picker does.
            }
        }
        startActivityForResult(intent, code);
    }

    /** The whole document's bytes, for `Files::read`. */
    public byte[] readUri(String uri) throws IOException {
        try (InputStream in = getContentResolver().openInputStream(Uri.parse(uri))) {
            if (in == null) {
                throw new IOException("the provider returned no input stream");
            }
            ByteArrayOutputStream out = new ByteArrayOutputStream();
            byte[] buffer = new byte[64 * 1024];
            int read;
            while ((read = in.read(buffer)) != -1) {
                out.write(buffer, 0, read);
            }
            return out.toByteArray();
        }
    }

    /** Replace the document with `bytes`, for `Files::write` (a save truncates). */
    public void writeUri(String uri, byte[] bytes) throws IOException {
        try (OutputStream out = getContentResolver().openOutputStream(Uri.parse(uri), "wt")) {
            if (out == null) {
                throw new IOException("the provider returned no output stream");
            }
            out.write(bytes);
            out.flush();
        }
    }

    /** {exists, size, lastModifiedMillis} for `Files::exists` and `file_stamp`; null if unknown. */
    public long[] statUri(String uri) {
        Uri parsed = Uri.parse(uri);
        long size = -1;
        long modified = 0;
        try (Cursor c = getContentResolver().query(parsed, new String[] { OpenableColumns.SIZE, Document.COLUMN_LAST_MODIFIED }, null, null, null)) {
            if (c != null && c.moveToFirst()) {
                if (!c.isNull(0)) {
                    size = c.getLong(0);
                }
                if (!c.isNull(1)) {
                    modified = c.getLong(1);
                }
                return new long[] { 1, Math.max(size, 0), modified };
            }
        } catch (Throwable ignored) {
            // No LAST_MODIFIED/SIZE column: test readability below instead.
        }
        try (InputStream in = getContentResolver().openInputStream(parsed)) {
            if (in == null) {
                return null;
            }
            return new long[] { 1, Math.max(size, 0), modified };
        } catch (Throwable ignored) {
            return null;
        }
    }
}
