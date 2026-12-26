//! Access through the USB file descriptor that Android hands to the app once
//! the user has granted permission.

use crate::scsi::{Pipe, PipeError};
use std::ffi::{c_int, c_void};
use std::io;
use std::mem::size_of;
use std::os::fd::{AsRawFd, BorrowedFd, OwnedFd};

const TIMEOUT_MS: u32 = 15_000;

#[repr(C)]
struct Bulk {
    ep: u32,
    len: u32,
    timeout: u32,
    data: *mut c_void,
}

#[repr(C)]
struct Control {
    request_type: u8,
    request: u8,
    value: u16,
    index: u16,
    length: u16,
    timeout: u32,
    data: *mut c_void,
}

const fn request(dir: u32, nr: u32, size: usize) -> u32 {
    dir << 30 | (size as u32) << 16 | (b'U' as u32) << 8 | nr
}
const USBDEVFS_CONTROL: u32 = request(3, 0, size_of::<Control>());
const USBDEVFS_BULK: u32 = request(3, 2, size_of::<Bulk>());
const USBDEVFS_CLEAR_HALT: u32 = request(2, 21, size_of::<u32>());

extern "C" {
    #[cfg(target_os = "android")]
    fn ioctl(fd: c_int, request: c_int, ...) -> c_int;
    #[cfg(not(target_os = "android"))]
    fn ioctl(fd: c_int, request: std::ffi::c_ulong, ...) -> c_int;
}

pub struct UsbFs {
    fd: OwnedFd,
    interface: u16,
    ep_in: u8,
    ep_out: u8,
    /// Size per kernel call; shrinks if the kernel runs short of memory.
    chunk: usize,
}

impl UsbFs {
    /// Duplicates `fd`; the original still belongs to the caller.
    pub fn new(fd: BorrowedFd<'_>, interface: u8, ep_in: u8, ep_out: u8) -> io::Result<Self> {
        Ok(UsbFs {
            fd: fd.try_clone_to_owned()?,
            interface: interface.into(),
            ep_in,
            ep_out,
            chunk: 128 << 10,
        })
    }

    fn call<T>(&self, req: u32, arg: *mut T) -> Result<usize, PipeError> {
        // SAFETY: We own the descriptor, and `arg` points to the structure
        // that matches the request and stays valid during the call.
        let rc = unsafe { ioctl(self.fd.as_raw_fd(), req as _, arg) };
        if rc >= 0 {
            return Ok(rc as usize);
        }
        Err(match io::Error::last_os_error().raw_os_error().unwrap_or(0) {
            32 => PipeError::Stall,             // EPIPE
            110 => PipeError::Timeout,          // ETIMEDOUT
            2 | 9 | 19 | 108 => PipeError::Gone, // ENOENT, EBADF, ENODEV, ESHUTDOWN
            e => PipeError::Os(e),
        })
    }

    fn bulk(&self, ep: u8, data: *mut u8, len: usize) -> Result<usize, PipeError> {
        let mut b = Bulk { ep: ep.into(), len: len as u32, timeout: TIMEOUT_MS, data: data.cast() };
        self.call(USBDEVFS_BULK, &mut b)
    }

    fn clear_halt(&self, ep: u8) -> Result<(), PipeError> {
        let mut ep = u32::from(ep);
        self.call(USBDEVFS_CLEAR_HALT, &mut ep).map(drop)
    }
}

impl Pipe for UsbFs {
    fn send_command(&mut self, cbw: &[u8; 31]) -> Result<(), PipeError> {
        // The kernel only reads from this buffer.
        match self.bulk(self.ep_out, cbw.as_ptr().cast_mut(), cbw.len())? {
            31 => Ok(()),
            _ => Err(PipeError::Protocol),
        }
    }

    fn receive(&mut self, buf: &mut [u8]) -> Result<usize, PipeError> {
        const ENOMEM: i32 = 12;
        let mut done = 0;
        while done < buf.len() {
            let want = self.chunk.min(buf.len() - done);
            match self.bulk(self.ep_in, buf[done..].as_mut_ptr(), want) {
                Ok(n) => {
                    done += n;
                    if n < want {
                        break;
                    }
                }
                Err(PipeError::Os(ENOMEM)) if self.chunk > 16 << 10 => self.chunk /= 2,
                Err(e) => return Err(e),
            }
        }
        Ok(done)
    }

    fn send_data(&mut self, data: &[u8]) -> Result<usize, PipeError> {
        const ENOMEM: i32 = 12;
        let mut done = 0;
        while done < data.len() {
            let want = self.chunk.min(data.len() - done);
            // The kernel only reads from this buffer.
            match self.bulk(self.ep_out, data[done..].as_ptr().cast_mut(), want) {
                Ok(n) => {
                    done += n;
                    if n < want {
                        break;
                    }
                }
                Err(PipeError::Os(ENOMEM)) if self.chunk > 16 << 10 => self.chunk /= 2,
                Err(e) => return Err(e),
            }
        }
        Ok(done)
    }

    fn clear_halt_in(&mut self) -> Result<(), PipeError> {
        self.clear_halt(self.ep_in)
    }

    fn clear_halt_out(&mut self) -> Result<(), PipeError> {
        self.clear_halt(self.ep_out)
    }

    /// "Reset Recovery" from the Bulk-Only specification: resets the transport
    /// only, not any data.
    fn reset_recovery(&mut self) -> Result<(), PipeError> {
        let mut c = Control {
            request_type: 0x21,
            request: 0xFF,
            value: 0,
            index: self.interface,
            length: 0,
            timeout: TIMEOUT_MS,
            data: std::ptr::null_mut(),
        };
        self.call(USBDEVFS_CONTROL, &mut c)?;
        self.clear_halt(self.ep_in)?;
        self.clear_halt(self.ep_out)
    }
}
