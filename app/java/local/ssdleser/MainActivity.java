package local.ssdleser;

import android.app.Activity;
import android.app.AlertDialog;
import android.app.PendingIntent;
import android.content.ActivityNotFoundException;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.content.IntentFilter;
import android.hardware.usb.UsbDevice;
import android.hardware.usb.UsbManager;
import android.os.Build;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.provider.DocumentsContract;
import android.text.format.Formatter;
import android.util.Log;
import android.util.TypedValue;
import android.view.Gravity;
import android.view.View;
import android.view.WindowInsets;
import android.widget.Button;
import android.widget.LinearLayout;
import android.widget.TextView;

import java.io.IOException;

public final class MainActivity extends Activity {
    private static final String ACTION_PERMISSION = "local.ssdleser.USB_PERMISSION";

    private final Handler main = new Handler(Looper.getMainLooper());
    private TextView status;
    private Button primary;
    private Button disconnect;
    private boolean opening;
    private long waitUntil;

    private final BroadcastReceiver usbEvents = new BroadcastReceiver() {
        @Override
        public void onReceive(Context context, Intent intent) {
            if (ACTION_PERMISSION.equals(intent.getAction())) {
                UsbDevice device = Drive.find(context);
                if (device != null && getSystemService(UsbManager.class).hasPermission(device)) {
                    begin(device);
                } else {
                    refresh("The app cannot read the drive without your permission.");
                }
            } else {
                // Give Drive a moment to process the unplugging itself.
                main.postDelayed(() -> refresh(null), 300);
            }
        }
    };

    @Override
    protected void onCreate(Bundle state) {
        super.onCreate(state);
        setContentView(buildLayout());

        IntentFilter filter = new IntentFilter(ACTION_PERMISSION);
        filter.addAction(UsbManager.ACTION_USB_DEVICE_ATTACHED);
        filter.addAction(UsbManager.ACTION_USB_DEVICE_DETACHED);
        if (Build.VERSION.SDK_INT >= 33) {
            registerReceiver(usbEvents, filter, Context.RECEIVER_NOT_EXPORTED);
        } else {
            registerReceiver(usbEvents, filter);
        }
        if (state == null) handleAttach(getIntent());
    }

    @Override
    protected void onNewIntent(Intent intent) {
        super.onNewIntent(intent);
        handleAttach(intent);
    }

    @Override
    protected void onResume() {
        super.onResume();
        if (!opening && waitUntil == 0) refresh(null);
    }

    @Override
    protected void onDestroy() {
        main.removeCallbacksAndMessages(null);
        unregisterReceiver(usbEvents);
        super.onDestroy();
    }

    /** Android started the app because the drive was just plugged in. */
    private void handleAttach(Intent intent) {
        if (!UsbManager.ACTION_USB_DEVICE_ATTACHED.equals(intent.getAction())) return;
        UsbDevice device = intent.getParcelableExtra(UsbManager.EXTRA_DEVICE);
        if (device == null) return;
        Drive.noteAttached(device);
        begin(device);
    }

    private View buildLayout() {
        int pad = dp(24);
        LinearLayout box = new LinearLayout(this);
        box.setOrientation(LinearLayout.VERTICAL);
        box.setGravity(Gravity.CENTER);
        box.setOnApplyWindowInsetsListener((v, insets) -> {
            if (Build.VERSION.SDK_INT >= 30) {
                android.graphics.Insets i = insets.getInsets(
                        WindowInsets.Type.systemBars() | WindowInsets.Type.displayCutout());
                v.setPadding(pad + i.left, pad + i.top, pad + i.right, pad + i.bottom);
            }
            return insets;
        });
        box.setPadding(pad, pad, pad, pad);

        TextView title = new TextView(this);
        title.setText(R.string.app_name);
        title.setTextSize(TypedValue.COMPLEX_UNIT_SP, 28);
        title.setGravity(Gravity.CENTER);
        box.addView(title);

        status = new TextView(this);
        status.setTextSize(TypedValue.COMPLEX_UNIT_SP, 17);
        status.setGravity(Gravity.CENTER);
        status.setPadding(0, pad, 0, pad);
        status.setAccessibilityLiveRegion(View.ACCESSIBILITY_LIVE_REGION_POLITE);
        box.addView(status);

        primary = new Button(this);
        box.addView(primary, new LinearLayout.LayoutParams(dp(260), LinearLayout.LayoutParams.WRAP_CONTENT));

        disconnect = new Button(this);
        disconnect.setText("Disconnect");
        disconnect.setOnClickListener(v -> {
            Drive.close(this);
            refresh("Disconnected. You can unplug the drive now.");
        });
        box.addView(disconnect, new LinearLayout.LayoutParams(dp(260), LinearLayout.LayoutParams.WRAP_CONTENT));
        return box;
    }

    private int dp(int value) {
        return Math.round(value * getResources().getDisplayMetrics().density);
    }

    private void button(String text, View.OnClickListener action) {
        primary.setVisibility(text == null ? View.GONE : View.VISIBLE);
        primary.setText(text);
        primary.setOnClickListener(action);
    }

    /** Shows the current state; {@code message} replaces the usual text. */
    private void refresh(String message) {
        waitUntil = 0;
        main.removeCallbacks(tick);
        Drive drive = Drive.current();
        UsbDevice device = Drive.find(this);
        disconnect.setVisibility(drive != null ? View.VISIBLE : View.GONE);
        if (drive != null) {
            String text = drive.label + "\n" + Formatter.formatFileSize(this, drive.size) + ", read-only";
            if (drive.dirty) {
                text += "\n\nThe drive is marked as not cleanly ejected. Android's aborted "
                        + "check can cause this. It does not mean that files are damaged.";
            }
            status.setText(message != null ? message : text);
            button("Open in Files", v -> showFiles());
        } else if (device != null) {
            status.setText(message != null ? message : "USB drive found.\nThe app only reads and changes nothing.");
            button("Open drive", v -> requestAndBegin(device));
        } else {
            status.setText(message != null ? message : "No USB drive found. Plug in your SSD.");
            button(null, null);
        }
    }

    private void requestAndBegin(UsbDevice device) {
        UsbManager usb = getSystemService(UsbManager.class);
        if (usb.hasPermission(device)) {
            begin(device);
            return;
        }
        // Android adds the result to the intent, hence MUTABLE.
        int flags = Build.VERSION.SDK_INT >= 31 ? PendingIntent.FLAG_MUTABLE : 0;
        Intent answer = new Intent(ACTION_PERMISSION).setPackage(getPackageName());
        usb.requestPermission(device, PendingIntent.getBroadcast(this, 0, answer, flags));
    }

    private void begin(UsbDevice device) {
        if (opening || Drive.current() != null) {
            refresh(null);
            return;
        }
        long wait = Drive.remainingCheckTime(device);
        if (wait < 0) {
            new AlertDialog.Builder(this)
                    .setTitle("When did you plug in the drive?")
                    .setMessage("After you plug it in, Android checks the drive for up to 45 seconds. "
                            + "The app should only access it after that.")
                    .setPositiveButton("Over a minute ago", (d, w) -> openNow(device))
                    .setNegativeButton("Just now", (d, w) -> {
                        Drive.noteAttached(device);
                        begin(device);
                    })
                    .show();
        } else if (wait > 0) {
            waitUntil = System.nanoTime() + wait * 1_000_000;
            disconnect.setVisibility(View.GONE);
            button("Cancel", v -> refresh(null));
            main.removeCallbacks(tick);
            tick.run();
        } else {
            openNow(device);
        }
    }

    private final Runnable tick = new Runnable() {
        @Override
        public void run() {
            long left = (waitUntil - System.nanoTime()) / 1_000_000_000 + 1;
            UsbDevice device = Drive.find(MainActivity.this);
            if (device == null) {
                refresh(null);
            } else if (left <= 0) {
                waitUntil = 0;
                openNow(device);
            } else {
                status.setText("Android is still checking the drive.\nContinuing in " + left + " s");
                main.postDelayed(this, 1000);
            }
        }
    };

    private void openNow(UsbDevice device) {
        opening = true;
        status.setText("Opening drive …");
        button(null, null);
        Context app = getApplicationContext();
        new Thread(() -> {
            String problem = null;
            try {
                Drive.open(app, device);
            } catch (IOException | RuntimeException e) {
                Log.w(Drive.TAG, "open failed", e);
                problem = "That did not work:\n" + e.getMessage();
            }
            String message = problem;
            main.post(() -> {
                opening = false;
                if (!isDestroyed()) refresh(message);
            });
        }, "ssd-open").start();
    }

    private void showFiles() {
        Intent view = new Intent(Intent.ACTION_VIEW)
                .setDataAndType(DocumentsContract.buildRootUri(Drive.AUTHORITY, Drive.ROOT_ID),
                        DocumentsContract.Root.MIME_TYPE_ITEM)
                .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION);
        try {
            startActivity(view);
        } catch (ActivityNotFoundException e) {
            refresh("Android's Files app is missing on this phone.");
        }
    }
}
