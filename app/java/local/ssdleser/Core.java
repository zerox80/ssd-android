package local.ssdleser;

import java.io.IOException;

/** The Rust core (core/src/jni.rs). Paths and names are UTF-8. */
final class Core {
    static {
        System.loadLibrary("ssdcore");
    }

    private Core() {}

    static native long open(int fd, int usbInterface, int endpointIn, int endpointOut, int maxTransfer)
            throws IOException;

    static native void close(long drive) throws IOException;

    static native byte[] info(long drive) throws IOException;

    static native byte[] stat(long drive, byte[] path) throws IOException;

    static native byte[] list(long drive, byte[] path) throws IOException;

    static native long openFile(long drive, byte[] path) throws IOException;

    static native void closeFile(long file) throws IOException;

    static native int read(long file, long offset, byte[] buffer, int length) throws IOException;

    /** Checks the whole file system first, which can take a while. */
    static native int enableWriting(long drive) throws IOException;

    static native int checkedFolders(long drive) throws IOException;

    /** -1 while writing is off. */
    static native long freeSpace(long drive) throws IOException;

    static native int openWriters(long drive) throws IOException;

    /** Saves everything and turns writing off. */
    static native void finish(long drive) throws IOException;

    /** Returns the name of the new file or folder, or null if it exists. */
    static native byte[] create(long drive, byte[] parent, byte[] name, boolean directory) throws IOException;

    /** Opens an empty file for writing. */
    static native long openNew(long drive, byte[] path) throws IOException;

    /** Returns false if the drive is full. */
    static native boolean write(long newFile, long offset, byte[] data, int length) throws IOException;

    static native int readNew(long newFile, long offset, byte[] buffer, int length) throws IOException;

    static native long newSize(long newFile) throws IOException;

    static native void sync(long newFile) throws IOException;

    static native void closeNew(long newFile) throws IOException;
}
