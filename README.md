# SSD Reader

A small Android app that reads exFAT USB drives **without root**, even when Android itself refuses to mount them. It has its own read-only USB and exFAT driver, written in Rust.

## Why

Android runs `fsck.exfat` before it mounts an exFAT drive and kills the check after 45 seconds. On large, healthy drives the check can take longer. Android then treats the drive as unmountable and may offer to format it.

- Google issue tracker: [592763554](https://issuetracker.google.com/issues/592763554), [593748675](https://issuetracker.google.com/issues/593748675)
- exfatprogs: [#384](https://github.com/exfatprogs/exfatprogs/issues/384)

SSD Reader bypasses the system mount. It talks to the drive through Android's USB host API and shows the files in Android's own Files app.

## Safety and privacy

- **Read-only by design.** The core only knows SCSI commands that read. The interface to the USB device has no function for sending data blocks to the drive.
- **No permissions.** The app requests none, so it has no internet access. You only confirm access to the USB drive.
- **No third-party libraries.** Neither the Rust core nor the Java code has external dependencies.
- **Leaves mounted drives alone.** If Android has already mounted a USB drive, the app does not take it away.

## Download

Get the APK from the [releases page](https://github.com/zerox80/ssd-android/releases). It needs a 64-bit ARM phone with Android 10 or newer. Open the file on your phone and allow the installation when Android asks.

## Usage

1. Plug in the drive and open SSD Reader.
2. Tap **Open drive** and allow USB access. If the drive was just plugged in, the app first waits for Android's own check to finish.
3. Tap **Open in Files**. The drive also shows up in the file picker of other apps.
4. Tap **Disconnect** before you unplug it.

Do not tap "Format" or "Set up" in Android's own notification. That can erase the drive.

## Status

Early version. It opens a 1.2 TB exFAT partition on a Samsung T7 with a Pixel 9 (Android 17) in about 0.4 seconds. Read speed with large files has not been measured yet. Other drives and phones are untested.

Known limits:

- exFAT only. If a drive has several exFAT partitions, the app opens the largest one.
- Logical partitions inside an extended MBR partition are not supported.
- The drive must support USB Bulk-Only Transport, which almost all do.
- No thumbnails and no search yet.
- 64-bit ARM phones with Android 10 or newer.

## Building

The build script runs on Windows and does not use Gradle. You need:

- Rust with the Android target: `rustup target add aarch64-linux-android`
- Android SDK with NDK, build tools and a platform (built with NDK 30, build tools 37.0.0 and platform 37.0)
- JDK 21

```powershell
.\build.ps1 -Sdk C:\path\to\android-sdk -Jdk C:\path\to\jdk
```

The result is `ssd-reader.apk`, signed with a test key that is created on the first build. Your key differs from the one used for the releases, so uninstall one version before you install the other.

Run the tests of the Rust core with:

```sh
cd core
cargo test
```

They use a simulated USB drive that fails the test if any command other than a read arrives.

## Layout

| Path | Contents |
|---|---|
| `core/src/scsi.rs` | USB mass storage protocol, read commands only |
| `core/src/usbfs.rs` | USB access through Android's file descriptor |
| `core/src/partition.rs` | GPT and MBR |
| `core/src/exfat.rs` | exFAT file system |
| `core/src/jni.rs` | Bridge between Java and Rust |
| `app/` | Android app and the documents provider for the Files app |

## License

[MIT](LICENSE)
