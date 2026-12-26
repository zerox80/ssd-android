package local.ssdleser;

import android.content.Context;
import android.database.Cursor;
import android.database.MatrixCursor;
import android.os.Bundle;
import android.os.CancellationSignal;
import android.os.Handler;
import android.os.HandlerThread;
import android.os.ParcelFileDescriptor;
import android.os.ProxyFileDescriptorCallback;
import android.os.SystemClock;
import android.os.storage.StorageManager;
import android.provider.DocumentsContract;
import android.provider.DocumentsContract.Document;
import android.provider.DocumentsContract.Root;
import android.provider.DocumentsProvider;
import android.system.ErrnoException;
import android.system.OsConstants;
import android.util.Log;
import android.webkit.MimeTypeMap;
import android.widget.Toast;

import java.io.FileNotFoundException;
import java.io.IOException;
import java.util.Locale;

/**
 * Shows the drive in Android's Files app. A document's ID is its path; the root
 * directory is "/". If the user allows it, new files and folders can be created.
 * Existing ones cannot be changed, renamed or deleted.
 */
public final class SsdProvider extends DocumentsProvider {
    private static final String[] ROOT_COLUMNS = {
            Root.COLUMN_ROOT_ID, Root.COLUMN_DOCUMENT_ID, Root.COLUMN_TITLE, Root.COLUMN_SUMMARY,
            Root.COLUMN_FLAGS, Root.COLUMN_ICON, Root.COLUMN_CAPACITY_BYTES, Root.COLUMN_AVAILABLE_BYTES,
            Root.COLUMN_MIME_TYPES};
    private static final String[] DOCUMENT_COLUMNS = {
            Document.COLUMN_DOCUMENT_ID, Document.COLUMN_DISPLAY_NAME, Document.COLUMN_MIME_TYPE,
            Document.COLUMN_SIZE, Document.COLUMN_LAST_MODIFIED, Document.COLUMN_FLAGS};
    private static final int HIDDEN_AND_SYSTEM = 0x02 | 0x04;

    private Handler reader;
    private Handler writer;

    @Override
    public boolean onCreate() {
        reader = handler("ssd-read");
        writer = handler("ssd-write");
        return true;
    }

    private static Handler handler(String name) {
        HandlerThread thread = new HandlerThread(name);
        thread.start();
        return new Handler(thread.getLooper());
    }

    private Drive drive() throws FileNotFoundException {
        Drive d = Drive.currentOrReopen(getContext());
        if (d == null) throw new FileNotFoundException("The drive is not open");
        return d;
    }

    private static FileNotFoundException notFound(IOException e) {
        FileNotFoundException f = new FileNotFoundException(e.getMessage());
        f.initCause(e);
        return f;
    }

    @Override
    public Cursor queryRoots(String[] projection) {
        MatrixCursor c = new MatrixCursor(projection != null ? projection : ROOT_COLUMNS);
        c.setNotificationUri(getContext().getContentResolver(), DocumentsContract.buildRootsUri(Drive.AUTHORITY));
        Drive d = Drive.currentOrReopen(getContext());
        if (d != null) {
            long free = d.freeSpace();
            int flags = Root.FLAG_LOCAL_ONLY | Root.FLAG_SUPPORTS_IS_CHILD;
            if (free >= 0) flags |= Root.FLAG_SUPPORTS_CREATE;
            MatrixCursor.RowBuilder row = c.newRow()
                    .add(Root.COLUMN_ROOT_ID, Drive.ROOT_ID)
                    .add(Root.COLUMN_DOCUMENT_ID, "/")
                    .add(Root.COLUMN_TITLE, d.label)
                    .add(Root.COLUMN_SUMMARY, free >= 0 ? "New files allowed" : "Read-only")
                    .add(Root.COLUMN_FLAGS, flags)
                    .add(Root.COLUMN_ICON, R.mipmap.ic_launcher)
                    .add(Root.COLUMN_CAPACITY_BYTES, d.size)
                    .add(Root.COLUMN_MIME_TYPES, "*/*");
            if (free >= 0) row.add(Root.COLUMN_AVAILABLE_BYTES, free);
        }
        return c;
    }

    @Override
    public Cursor queryDocument(String documentId, String[] projection) throws FileNotFoundException {
        MatrixCursor c = new MatrixCursor(projection != null ? projection : DOCUMENT_COLUMNS);
        Drive d = drive();
        try {
            addRow(c, documentId, d.stat(documentId), d, d.writable());
        } catch (IOException e) {
            throw notFound(e);
        }
        return c;
    }

    @Override
    public Cursor queryChildDocuments(String parentId, String[] projection, String sortOrder)
            throws FileNotFoundException {
        MatrixCursor c = new MatrixCursor(projection != null ? projection : DOCUMENT_COLUMNS);
        c.setNotificationUri(getContext().getContentResolver(),
                DocumentsContract.buildChildDocumentsUri(Drive.AUTHORITY, parentId));
        Drive d = drive();
        boolean writable = d.writable();
        try {
            Drive.Listing listing = d.list(parentId);
            for (Drive.Entry e : listing.entries) {
                // Windows internals such as "System Volume Information"
                if ((e.attributes & HIDDEN_AND_SYSTEM) == HIDDEN_AND_SYSTEM) continue;
                addRow(c, child(parentId, e.name), e, d, writable);
            }
            if (listing.damaged > 0) {
                Bundle extras = new Bundle();
                extras.putString(DocumentsContract.EXTRA_INFO,
                        listing.damaged + " entries in this folder cannot be read");
                c.setExtras(extras);
            }
        } catch (IOException e) {
            throw notFound(e);
        }
        return c;
    }

    private static String child(String parentId, String name) {
        return parentId.endsWith("/") ? parentId + name : parentId + "/" + name;
    }

    private static void addRow(MatrixCursor c, String id, Drive.Entry e, Drive d, boolean writable) {
        int flags = 0;
        if (writable && e.isDirectory) flags = Document.FLAG_DIR_SUPPORTS_CREATE;
        // Only a new file without content can still be written.
        if (writable && !e.isDirectory && e.size == 0) flags = Document.FLAG_SUPPORTS_WRITE;
        MatrixCursor.RowBuilder row = c.newRow()
                .add(Document.COLUMN_DOCUMENT_ID, id)
                .add(Document.COLUMN_DISPLAY_NAME, id.equals("/") ? d.label : e.name)
                .add(Document.COLUMN_MIME_TYPE, e.isDirectory ? Document.MIME_TYPE_DIR : mimeType(e.name))
                .add(Document.COLUMN_FLAGS, flags);
        if (!e.isDirectory) row.add(Document.COLUMN_SIZE, e.size);
        if (e.modified > 0) row.add(Document.COLUMN_LAST_MODIFIED, e.modified);
    }

    private static String mimeType(String name) {
        int dot = name.lastIndexOf('.');
        String type = dot < 0 ? null : MimeTypeMap.getSingleton()
                .getMimeTypeFromExtension(name.substring(dot + 1).toLowerCase(Locale.ROOT));
        return type != null ? type : "application/octet-stream";
    }

    @Override
    public String getDocumentType(String documentId) throws FileNotFoundException {
        try {
            Drive.Entry e = drive().stat(documentId);
            return e.isDirectory ? Document.MIME_TYPE_DIR : mimeType(e.name);
        } catch (IOException e) {
            throw notFound(e);
        }
    }

    @Override
    public boolean isChildDocument(String parentId, String documentId) {
        return documentId.startsWith(parentId.endsWith("/") ? parentId : parentId + "/");
    }

    @Override
    public ParcelFileDescriptor openDocument(String documentId, String mode, CancellationSignal signal)
            throws FileNotFoundException {
        Drive d = drive();
        try {
            if (!mode.equals("r")) return openNew(d, documentId, mode.startsWith("rw"));
            long size = d.stat(documentId).size;
            long file = d.openFile(documentId);
            try {
                return getContext().getSystemService(StorageManager.class).openProxyFileDescriptor(
                        ParcelFileDescriptor.MODE_READ_ONLY, new FileReader(file, size), reader);
            } catch (IOException | RuntimeException e) {
                Core.closeFile(file);
                throw e;
            }
        } catch (IOException e) {
            throw notFound(e);
        }
    }

    @Override
    public String createDocument(String parentId, String mimeType, String displayName) throws FileNotFoundException {
        try {
            boolean directory = Document.MIME_TYPE_DIR.equals(mimeType);
            String name = drive().create(parentId, displayName, directory);
            Log.i(Drive.TAG, "created: " + (directory ? "folder" : "file"));
            Drive.childrenChanged(getContext(), parentId);
            return child(parentId, name);
        } catch (IOException e) {
            Log.w(Drive.TAG, "create failed: " + e.getMessage());
            throw notFound(e);
        }
    }

    private ParcelFileDescriptor openNew(Drive d, String documentId, boolean read) throws IOException {
        long file = d.openNew(documentId);
        try {
            return getContext().getSystemService(StorageManager.class).openProxyFileDescriptor(
                    read ? ParcelFileDescriptor.MODE_READ_WRITE : ParcelFileDescriptor.MODE_WRITE_ONLY,
                    new FileWriter(getContext(), d, file, documentId), writer);
        } catch (IOException | RuntimeException e) {
            Core.closeNew(file);
            throw e;
        }
    }

    private static final class FileWriter extends ProxyFileDescriptorCallback {
        private final Context context;
        private final Drive drive;
        private final long file;
        private final String documentId;
        private long nanos;

        FileWriter(Context context, Drive drive, long file, String documentId) {
            this.context = context;
            this.drive = drive;
            this.file = file;
            this.documentId = documentId;
        }

        private ErrnoException failed(String what, IOException e) {
            Log.w(Drive.TAG, what + " failed: " + e.getMessage());
            drive.noteProblem("A file could not be saved: " + e.getMessage());
            return new ErrnoException(what, OsConstants.EIO, e);
        }

        @Override
        public long onGetSize() throws ErrnoException {
            try {
                return Core.newSize(file);
            } catch (IOException e) {
                throw failed("size", e);
            }
        }

        @Override
        public int onRead(long offset, int length, byte[] data) throws ErrnoException {
            try {
                return Core.readNew(file, offset, data, length);
            } catch (IOException e) {
                throw failed("read", e);
            }
        }

        @Override
        public int onWrite(long offset, int length, byte[] data) throws ErrnoException {
            long start = SystemClock.elapsedRealtimeNanos();
            boolean saved;
            try {
                saved = Core.write(file, offset, data, length);
            } catch (IOException e) {
                throw failed("write", e);
            }
            if (!saved) throw new ErrnoException("write", OsConstants.ENOSPC);
            nanos += SystemClock.elapsedRealtimeNanos() - start;
            return length;
        }

        @Override
        public void onFsync() throws ErrnoException {
            try {
                Core.sync(file);
            } catch (IOException e) {
                throw failed("save", e);
            }
        }

        /** The other app does not learn about errors here, so tell the user. */
        @Override
        public void onRelease() {
            try {
                long start = SystemClock.elapsedRealtimeNanos();
                long size = Core.newSize(file);
                Core.closeNew(file);
                nanos += SystemClock.elapsedRealtimeNanos() - start;
                Log.i(Drive.TAG, "file: wrote " + size + " bytes, USB time " + nanos / 1_000_000 + " ms");
            } catch (IOException e) {
                failed("save", e);
                context.getMainExecutor().execute(() -> Toast.makeText(context,
                        "SSD Reader: the file could not be saved", Toast.LENGTH_LONG).show());
            }
            Drive.childrenChanged(context, documentId.substring(0, Math.max(1, documentId.lastIndexOf('/'))));
        }
    }

    private static final class FileReader extends ProxyFileDescriptorCallback {
        private final long file;
        private final long size;
        private long bytes;
        private long nanos;

        FileReader(long file, long size) {
            this.file = file;
            this.size = size;
        }

        @Override
        public long onGetSize() {
            return size;
        }

        @Override
        public int onRead(long offset, int length, byte[] data) throws ErrnoException {
            try {
                long start = SystemClock.elapsedRealtimeNanos();
                int n = Core.read(file, offset, data, length);
                nanos += SystemClock.elapsedRealtimeNanos() - start;
                bytes += n;
                return n;
            } catch (IOException e) {
                Log.w(Drive.TAG, "read failed: " + e.getMessage());
                throw new ErrnoException("read", OsConstants.EIO, e);
            }
        }

        @Override
        public void onRelease() {
            Log.i(Drive.TAG, "file: read " + bytes + " of " + size + " bytes, USB time " + nanos / 1_000_000 + " ms");
            try {
                Core.closeFile(file);
            } catch (IOException ignored) {
                // The file is closed afterwards in any case.
            }
        }
    }
}
