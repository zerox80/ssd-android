package local.ssdleser;

import android.content.Context;
import android.content.SharedPreferences;
import android.hardware.usb.UsbConstants;
import android.hardware.usb.UsbDevice;
import android.hardware.usb.UsbDeviceConnection;
import android.hardware.usb.UsbEndpoint;
import android.hardware.usb.UsbInterface;
import android.hardware.usb.UsbManager;
import android.os.SystemClock;
import android.provider.DocumentsContract;
import android.provider.Settings;
import android.util.Log;

import java.io.BufferedReader;
import java.io.FileReader;
import java.io.IOException;
import java.nio.ByteBuffer;
import java.nio.ByteOrder;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.List;
import java.util.Map;

/** The open drive. There is at most one. */
final class Drive {
    static final String AUTHORITY = "local.ssdleser.dateien";
    static final String ROOT_ID = "ssd";
    /** The log only contains numbers and error messages, no file names. */
    static final String TAG = "SsdReader";

    /** Android's own check ends after 45 s at the latest, plus some margin. */
    private static final long SYSTEM_CHECK_MS = 50_000;

    static final class Entry {
        final boolean isDirectory;
        final int attributes;
        final long size;
        final long modified;
        final String name;

        private Entry(ByteBuffer b) {
            isDirectory = b.get() != 0;
            attributes = b.getShort();
            size = b.getLong();
            modified = b.getLong();
            byte[] utf8 = new byte[b.getInt()];
            b.get(utf8);
            name = new String(utf8, StandardCharsets.UTF_8);
        }
    }

    static final class Listing {
        final List<Entry> entries = new ArrayList<>();
        int damaged;
    }

    private static Drive current;
    private static final Map<String, Long> attachedAt = new HashMap<>();

    private final String deviceName;
    private final UsbDeviceConnection connection;
    private final long id;
    final String label;
    final long size;
    final boolean dirty;

    private Drive(String deviceName, UsbDeviceConnection connection, long id) throws IOException {
        this.deviceName = deviceName;
        this.connection = connection;
        this.id = id;
        String[] info = new String(Core.info(id), StandardCharsets.UTF_8).split("\n", -1);
        label = info[0].isEmpty() ? "SSD" : info[0];
        size = Long.parseLong(info[1]);
        dirty = info[3].equals("1");
    }

    // ---- Finding and opening the device ----

    /** The "Bulk-Only" mode; the app does not need the faster UAS mode. */
    private static UsbInterface storageInterface(UsbDevice device) {
        for (int i = 0; i < device.getInterfaceCount(); i++) {
            UsbInterface u = device.getInterface(i);
            if (u.getInterfaceClass() == UsbConstants.USB_CLASS_MASS_STORAGE
                    && u.getInterfaceSubclass() == 6 && u.getInterfaceProtocol() == 80) {
                return u;
            }
        }
        return null;
    }

    static UsbDevice find(Context context) {
        for (UsbDevice d : context.getSystemService(UsbManager.class).getDeviceList().values()) {
            if (storageInterface(d) != null) return d;
        }
        return null;
    }

    static synchronized Drive current() {
        return current;
    }

    static synchronized Drive open(Context context, UsbDevice device) throws IOException {
        if (current != null) return current;
        long start = SystemClock.elapsedRealtime();
        refuseIfMounted();
        UsbInterface storage = storageInterface(device);
        if (storage == null) throw new IOException("This is not a USB drive");
        UsbEndpoint in = null;
        UsbEndpoint out = null;
        for (int i = 0; i < storage.getEndpointCount(); i++) {
            UsbEndpoint e = storage.getEndpoint(i);
            if (e.getType() != UsbConstants.USB_ENDPOINT_XFER_BULK) continue;
            if (e.getDirection() == UsbConstants.USB_DIR_IN) in = e; else out = e;
        }
        if (in == null || out == null) throw new IOException("The USB drive does not respond as expected");

        UsbDeviceConnection c = context.getSystemService(UsbManager.class).openDevice(device);
        if (c == null) throw new IOException("Android does not hand over the USB drive");
        long id = 0;
        try {
            if (!c.claimInterface(storage, true) || !c.setInterface(storage)) {
                throw new IOException("The USB drive is currently in use");
            }
            int maxTransfer = in.getMaxPacketSize() >= 1024 ? 1 << 20 : 64 << 10;
            id = Core.open(c.getFileDescriptor(), storage.getId(), in.getAddress(), out.getAddress(), maxTransfer);
            current = new Drive(device.getDeviceName(), c, id);
        } finally {
            if (current == null) {
                if (id != 0) Core.close(id);
                c.close();
            }
        }
        prefs(context).edit().putString("opened", attachKey(context, device)).apply();
        Log.i(TAG, "opened in " + (SystemClock.elapsedRealtime() - start) + " ms, " + current.size + " bytes");
        rootsChanged(context);
        return current;
    }

    /**
     * Reopens a drive that the user has already opened since plugging it in,
     * for example after Android has killed the app.
     */
    static synchronized Drive currentOrReopen(Context context) {
        if (current != null) return current;
        UsbDevice device = find(context);
        if (device == null
                || !context.getSystemService(UsbManager.class).hasPermission(device)
                || !attachKey(context, device).equals(prefs(context).getString("opened", null))) {
            return null;
        }
        try {
            return open(context, device);
        } catch (IOException e) {
            return null;
        }
    }

    static synchronized void close(Context context) {
        prefs(context).edit().remove("opened").apply();
        if (current == null) return;
        Drive old = current;
        current = null;
        try {
            Core.close(old.id);
        } catch (IOException ignored) {
            // There is nothing left to rescue while closing.
        }
        old.connection.close();
        rootsChanged(context);
    }

    /**
     * If a USB drive is mounted normally, Android may still be writing to it.
     * In that case the app does not take it away.
     */
    private static void refuseIfMounted() throws IOException {
        try (BufferedReader r = new BufferedReader(new FileReader("/proc/self/mounts"))) {
            for (String line; (line = r.readLine()) != null; ) {
                if (line.startsWith("/dev/block/vold/public:")) {
                    throw new IOException("Android has already mounted a drive. "
                            + "Open it directly in Files, or eject it there first.");
                }
            }
        }
    }

    // ---- Waiting for Android's own check ----

    static synchronized void noteAttached(UsbDevice device) {
        attachedAt.putIfAbsent(device.getDeviceName(), SystemClock.elapsedRealtime());
    }

    static void noteDetached(Context context, UsbDevice device) {
        synchronized (Drive.class) {
            attachedAt.remove(device.getDeviceName());
            if (current == null || !current.deviceName.equals(device.getDeviceName())) return;
        }
        close(context);
    }

    /** Remaining wait in ms, or -1 if it is unknown when the drive was plugged in. */
    static synchronized long remainingCheckTime(UsbDevice device) {
        Long at = attachedAt.get(device.getDeviceName());
        return at == null ? -1 : Math.max(0, at + SYSTEM_CHECK_MS - SystemClock.elapsedRealtime());
    }

    /** Android assigns a new name on every plug-in, but starts over after a reboot. */
    private static String attachKey(Context context, UsbDevice device) {
        int boot = Settings.Global.getInt(context.getContentResolver(), Settings.Global.BOOT_COUNT, 0);
        return boot + ":" + device.getDeviceName();
    }

    private static SharedPreferences prefs(Context context) {
        return context.getSharedPreferences("drive", Context.MODE_PRIVATE);
    }

    private static void rootsChanged(Context context) {
        context.getContentResolver().notifyChange(DocumentsContract.buildRootsUri(AUTHORITY), null);
    }

    // ---- Reading ----

    private static byte[] utf8(String path) {
        return path.getBytes(StandardCharsets.UTF_8);
    }

    private static ByteBuffer buffer(byte[] data) {
        return ByteBuffer.wrap(data).order(ByteOrder.LITTLE_ENDIAN);
    }

    Entry stat(String path) throws IOException {
        return new Entry(buffer(Core.stat(id, utf8(path))));
    }

    Listing list(String path) throws IOException {
        long start = SystemClock.elapsedRealtime();
        ByteBuffer b = buffer(Core.list(id, utf8(path)));
        Listing listing = new Listing();
        listing.damaged = b.getInt();
        while (b.hasRemaining()) listing.entries.add(new Entry(b));
        Log.i(TAG, "directory: " + listing.entries.size() + " entries, " + listing.damaged + " unreadable, "
                + (SystemClock.elapsedRealtime() - start) + " ms");
        return listing;
    }

    long openFile(String path) throws IOException {
        return Core.openFile(id, utf8(path));
    }
}
