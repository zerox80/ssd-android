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
}
