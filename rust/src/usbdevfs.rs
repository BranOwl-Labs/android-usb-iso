//! Clean-room Linux kernel UAPI (`linux/usbdevice_fs.h`) structs and ioctl numbers
//! for USB Isochronous transfers over `usbdevfs`.

use core::mem::{align_of, size_of};
use libc::{c_int, c_uint, c_void};

pub const USBDEVFS_URB_TYPE_ISO: u8 = 0;
pub const USBDEVFS_URB_ISO_ASAP: c_uint = 0x02;

#[cfg(target_os = "android")]
pub type IoctlReq = c_int;
#[cfg(not(target_os = "android"))]
pub type IoctlReq = libc::c_ulong;

const IOC_NONE: u32 = 0;
const IOC_WRITE: u32 = 1;
const IOC_READ: u32 = 2;

const fn ioc(dir: u32, ty: u32, nr: u32, size: usize) -> u32 {
    (dir << 30) | ((size as u32) << 16) | (ty << 8) | nr
}

const fn io(ty: u32, nr: u32) -> u32 {
    ioc(IOC_NONE, ty, nr, 0)
}

const fn ior(ty: u32, nr: u32, size: usize) -> u32 {
    ioc(IOC_READ, ty, nr, size)
}

const fn iow(ty: u32, nr: u32, size: usize) -> u32 {
    ioc(IOC_WRITE, ty, nr, size)
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct UsbDevFsSetInterface {
    pub interface: c_uint,
    pub altsetting: c_uint,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct UsbDevFsIsoPacketDesc {
    pub length: c_uint,
    pub actual_length: c_uint,
    pub status: c_uint,
}

/// Base header of `struct usbdevfs_urb` (excluding the trailing flexible array `iso_frame_desc[]`).
///
/// IMPORTANT: `USBDEVFS_SUBMITURB` encodes ONLY `size_of::<UsbDevFsUrb>()` (56 B on 64-bit,
/// 44 B on 32-bit), NOT the trailing `iso_frame_desc` packets.
#[repr(C)]
pub struct UsbDevFsUrb {
    pub urb_type: u8,
    pub endpoint: u8,
    pub status: c_int,
    pub flags: c_uint,
    pub buffer: *mut c_void,
    pub buffer_length: c_int,
    pub actual_length: c_int,
    pub start_frame: c_int,
    pub number_of_packets: c_int,
    pub error_count: c_int,
    pub signr: c_uint,
    pub usercontext: *mut c_void,
}

pub const USBDEVFS_SETINTERFACE: u32 = ior(b'U' as u32, 4, size_of::<UsbDevFsSetInterface>());
pub const USBDEVFS_SUBMITURB: u32 = ior(b'U' as u32, 10, size_of::<UsbDevFsUrb>());
pub const USBDEVFS_DISCARDURB: u32 = io(b'U' as u32, 11);
pub const USBDEVFS_REAPURBNDELAY: u32 = iow(b'U' as u32, 13, size_of::<*mut c_void>());

// Compile-time ABI verification matching Linux kernel <linux/usbdevice_fs.h>
const _: () = {
    assert!(size_of::<UsbDevFsSetInterface>() == 8);
    assert!(size_of::<UsbDevFsIsoPacketDesc>() == 12);
    assert!(align_of::<UsbDevFsUrb>() >= align_of::<UsbDevFsIsoPacketDesc>());
    assert!(USBDEVFS_SETINTERFACE == 0x8008_5504);
    assert!(USBDEVFS_DISCARDURB == 0x0000_550B);

    #[cfg(target_pointer_width = "64")]
    {
        assert!(size_of::<UsbDevFsUrb>() == 56);
        assert!(USBDEVFS_SUBMITURB == 0x8038_550A);
        assert!(USBDEVFS_REAPURBNDELAY == 0x4008_550D);
    }

    #[cfg(target_pointer_width = "32")]
    {
        assert!(size_of::<UsbDevFsUrb>() == 44);
        assert!(USBDEVFS_SUBMITURB == 0x802C_550A);
        assert!(USBDEVFS_REAPURBNDELAY == 0x4004_550D);
    }
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abi_layouts_match_linux_uapi() {
        assert_eq!(size_of::<UsbDevFsSetInterface>(), 8);
        assert_eq!(size_of::<UsbDevFsIsoPacketDesc>(), 12);
        assert_eq!(USBDEVFS_SETINTERFACE, 0x8008_5504);
        assert_eq!(USBDEVFS_DISCARDURB, 0x0000_550B);
        if size_of::<*mut c_void>() == 8 {
            assert_eq!(size_of::<UsbDevFsUrb>(), 56);
            assert_eq!(USBDEVFS_SUBMITURB, 0x8038_550A);
            assert_eq!(USBDEVFS_REAPURBNDELAY, 0x4008_550D);
        } else {
            assert_eq!(size_of::<UsbDevFsUrb>(), 44);
            assert_eq!(USBDEVFS_SUBMITURB, 0x802C_550A);
            assert_eq!(USBDEVFS_REAPURBNDELAY, 0x4004_550D);
        }
    }
}
