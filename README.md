# SSD Reader

A small Android app that opens exFAT USB drives **without root**, even when Android itself refuses to mount them. It can also add new files and folders. It has its own USB and exFAT driver, written in Rust.

## Why

Android runs `fsck.exfat` before it mounts an exFAT drive and kills the check after 45 seconds. On large, healthy drives the check can take longer. Android then treats the drive as unmountable and may offer to format it.

- Google issue tracker: [592763554](https://issuetracker.google.com/issues/592763554), [593748675](https://issuetracker.google.com/issues/593748675)
- exfatprogs: [#384](https://github.com/exfatprogs/exfatprogs/issues/384)

SSD Reader bypasses the system mount. It talks to the drive through Android's USB host API and shows the files in Android's own Files app.

## Safety and privacy

- **Read-only until you allow more.** The app sends no write command to the drive before you tap **Allow writing**.
- **Existing files stay as they are.** With writing allowed, you can create folders and save new files. The app has no code to delete or rename anything, and it refuses to change files that already have content.
- **Checks before it writes.** The app first checks the whole file system. If anything is inconsistent, the drive stays read-only.
- **Ordered changes.** A new file's data is written before the entry that makes it visible. The tests simulate pulling the plug after every write command and check that all existing files are intact.
- **No permissions.** The app requests none, so it has no internet access. You only confirm access to the USB drive.
- **No third-party libraries.** Neither the Rust core nor the Java code has external dependencies.
- **Leaves mounted drives alone.** If Android has already mounted a USB drive, the app does not take it away.

## Download

Get the APK from the [releases page](https://github.com/zerox80/ssd-android/releases). It needs a 64-bit ARM phone with Android 10 or newer. Open the file on your phone and allow the installation when Android asks.

## Usage

1. Plug in the drive and open SSD Reader.
2. Tap **Open drive** and allow USB access. If the drive was just plugged in, the app first waits for Android's own check to finish.
3. Tap **Open in Files**. The drive also shows up in the file picker of other apps.
4. To save files on the drive, tap **Allow writing**. The app remembers this until you switch back.
5. Tap **Disconnect** before you unplug the drive.

Back up important files before you allow writing. This feature is new.

Do not tap "Format" or "Set up" in Android's own notification. That can erase the drive.

## Status

Early version. It opens a 1.2 TB exFAT partition on a Samsung T7 with a Pixel 9 (Android 17) in about 0.4 seconds. Read speed with large files has not been measured yet. Other drives and phones are untested.

Writing has been tested with a simulated drive and with image files on a Pixel 9, up to 1.2 TB. `fsck.exfat` 1.3.2 and 1.4.5 found no errors in them afterwards. On the Samsung T7, the app then saved several hundred files (1.3 GB in total) without an error, at about 45 MB/s. That drive has not been checked with `fsck.exfat` or Windows since.

Known limits:

- No deleting, renaming or changing of existing files.
- A new file can be written once. After it has been closed, it cannot be changed.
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

They use a simulated USB drive. `core/tests/fsck.rs` compares the results with `fsck.exfat` on Linux or Android; how to run it is described in the file.

## Layout

| Path | Contents |
|---|---|
| `core/src/scsi.rs` | USB mass storage protocol |
| `core/src/usbfs.rs` | USB access through Android's file descriptor |
| `core/src/partition.rs` | GPT and MBR |
| `core/src/exfat.rs` | Reading exFAT |
| `core/src/write.rs` | Checking exFAT and creating files and folders |
| `core/src/jni.rs` | Bridge between Java and Rust |
| `app/` | Android app and the documents provider for the Files app |

## License

[MIT](LICENSE)
