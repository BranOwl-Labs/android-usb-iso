//! Unplug-safe, DMA-safe USB Isochronous IN streaming ring over Linux `usbdevfs`.

use crate::usbdevfs::{
    IoctlReq, UsbDevFsIsoPacketDesc, UsbDevFsSetInterface, UsbDevFsUrb, USBDEVFS_DISCARDURB,
    USBDEVFS_REAPURBNDELAY, USBDEVFS_SETINTERFACE, USBDEVFS_SUBMITURB, USBDEVFS_URB_ISO_ASAP,
    USBDEVFS_URB_TYPE_ISO,
};
use core::mem::{align_of, size_of};
use core::ptr;
use libc::{c_int, c_uint, c_void};
use std::alloc::{alloc_zeroed, dealloc, Layout};
use std::io;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Upper bound on total ring DMA memory to stay safely below Linux `usbfs_memory_mb` (16 MiB default).
const MAX_RING_BYTES: usize = 4 * 1024 * 1024;
const MAX_PACKETS_PER_URB: usize = 32;
const MAX_URBS: usize = 32;
const CLOSE_REAP_DEADLINE_MS: u64 = 500;

#[derive(Clone, Copy, Debug, Default)]
pub struct StreamStats {
    pub reaped_urbs: u64,
    pub completed_packets: u64,
    pub error_packets: u64,
    pub zero_len_packets: u64,
    pub last_errno: i32,
}

struct AtomicStats {
    reaped_urbs: AtomicU64,
    completed_packets: AtomicU64,
    error_packets: AtomicU64,
    zero_len_packets: AtomicU64,
    last_errno: AtomicI32,
}

impl AtomicStats {
    fn new() -> Self {
        Self {
            reaped_urbs: AtomicU64::new(0),
            completed_packets: AtomicU64::new(0),
            error_packets: AtomicU64::new(0),
            zero_len_packets: AtomicU64::new(0),
            last_errno: AtomicI32::new(0),
        }
    }

    fn snapshot(&self) -> StreamStats {
        StreamStats {
            reaped_urbs: self.reaped_urbs.load(Ordering::Relaxed),
            completed_packets: self.completed_packets.load(Ordering::Relaxed),
            error_packets: self.error_packets.load(Ordering::Relaxed),
            zero_len_packets: self.zero_len_packets.load(Ordering::Relaxed),
            last_errno: self.last_errno.load(Ordering::Relaxed),
        }
    }
}

/// One heap-allocated `usbdevfs_urb` + trailing `iso_frame_desc[packets_per_urb]` + DMA data buffer.
struct UrbSlot {
    urb_ptr: *mut UsbDevFsUrb,
    urb_layout: Layout,
    data: Vec<u8>,
    packets_per_urb: usize,
    max_packet_size: usize,
    in_flight: bool,
}

// SAFETY: `UrbSlot` is only accessed while holding `UsbIsoInStream::io_mutex`.
unsafe impl Send for UrbSlot {}

impl UrbSlot {
    fn allocate(
        slot_index: usize,
        endpoint: u8,
        max_packet_size: usize,
        packets_per_urb: usize,
    ) -> Result<Self, String> {
        let total_urb_bytes = size_of::<UsbDevFsUrb>()
            .checked_add(
                packets_per_urb
                    .checked_mul(size_of::<UsbDevFsIsoPacketDesc>())
                    .ok_or_else(|| "URB descriptor size overflow".to_string())?,
            )
            .ok_or_else(|| "URB total size overflow".to_string())?;
        let urb_layout = Layout::from_size_align(total_urb_bytes, align_of::<UsbDevFsUrb>())
            .map_err(|e| format!("Invalid URB layout: {e}"))?;

        let data_len = max_packet_size
            .checked_mul(packets_per_urb)
            .ok_or_else(|| "URB data buffer overflow".to_string())?;
        let data = vec![0u8; data_len];

        // SAFETY: `urb_layout` has non-zero size and valid alignment.
        let raw = unsafe { alloc_zeroed(urb_layout) };
        if raw.is_null() {
            return Err("Out of memory allocating usbdevfs_urb".to_string());
        }
        let urb_ptr = raw as *mut UsbDevFsUrb;

        let mut slot = Self {
            urb_ptr,
            urb_layout,
            data,
            packets_per_urb,
            max_packet_size,
            in_flight: false,
        };
        slot.reset_header(slot_index, endpoint);
        Ok(slot)
    }

    fn reset_header(&mut self, slot_index: usize, endpoint: u8) {
        // SAFETY: `self.urb_ptr` points to a valid zeroed allocation of `urb_layout`,
        // and `self.data` stays pinned in place (never resized) for the slot's lifetime.
        unsafe {
            let urb = &mut *self.urb_ptr;
            urb.urb_type = USBDEVFS_URB_TYPE_ISO;
            urb.endpoint = endpoint;
            urb.status = 0;
            urb.flags = USBDEVFS_URB_ISO_ASAP;
            urb.buffer = self.data.as_mut_ptr() as *mut c_void;
            urb.buffer_length = self.data.len() as c_int;
            urb.actual_length = 0;
            urb.start_frame = 0;
            urb.number_of_packets = self.packets_per_urb as c_int;
            urb.error_count = 0;
            urb.signr = 0;
            urb.usercontext = slot_index as *mut c_void;

            let max_pkt = self.max_packet_size as c_uint;
            let descs = self.iso_descs_mut();
            for desc in descs.iter_mut() {
                desc.length = max_pkt;
                desc.actual_length = 0;
                desc.status = 0;
            }
        }
    }

    unsafe fn iso_descs(&self) -> &[UsbDevFsIsoPacketDesc] {
        let base = (self.urb_ptr as *const u8).add(size_of::<UsbDevFsUrb>())
            as *const UsbDevFsIsoPacketDesc;
        core::slice::from_raw_parts(base, self.packets_per_urb)
    }

    unsafe fn iso_descs_mut(&mut self) -> &mut [UsbDevFsIsoPacketDesc] {
        let base =
            (self.urb_ptr as *mut u8).add(size_of::<UsbDevFsUrb>()) as *mut UsbDevFsIsoPacketDesc;
        core::slice::from_raw_parts_mut(base, self.packets_per_urb)
    }

    /// Frees the URB memory ONLY if safe (not in flight). If `in_flight` is still true
    /// after teardown timeout, we intentionally leak the buffer rather than causing a
    /// kernel DMA use-after-free.
    fn free_if_safe(self) {
        if !self.in_flight {
            // SAFETY: `self.urb_ptr` was allocated with `self.urb_layout` and kernel no longer references it.
            unsafe { dealloc(self.urb_ptr as *mut u8, self.urb_layout) };
            drop(self.data);
        } else {
            // Leak both the URB header and its DMA data buffer so kernel DMA never touches freed memory.
            core::mem::forget(self.data);
        }
    }
}

struct StreamState {
    started: bool,
    torn_down: bool,
    alt_activated: bool,
    urbs: Vec<UrbSlot>,
    in_flight_count: usize,
}

pub struct UsbIsoInStream {
    fd: c_int,
    interface_number: c_uint,
    alt_setting: c_uint,
    endpoint_address: u8,
    max_packet_size: usize,
    packets_per_urb: usize,
    num_urbs: usize,
    cancel_fd: c_int,
    closed: AtomicBool,
    stats: AtomicStats,
    io_mutex: Mutex<StreamState>,
}

impl UsbIsoInStream {
    pub fn new(
        fd: i32,
        interface_number: i32,
        alt_setting: i32,
        endpoint_address: i32,
        max_packet_size: i32,
        packets_per_urb: i32,
        num_urbs: i32,
    ) -> Result<Self, String> {
        if fd < 0 {
            return Err(format!("Invalid USB fd: {fd}"));
        }
        if interface_number < 0 || alt_setting < 0 {
            return Err("interfaceNumber and altSetting must be >= 0".to_string());
        }
        if (endpoint_address & 0x80) == 0 || endpoint_address < 0 || endpoint_address > 0xFF {
            return Err(format!(
                "endpointAddress must be an IN endpoint (0x81..0x8F), got 0x{endpoint_address:x}"
            ));
        }
        if max_packet_size <= 0 || max_packet_size > 65536 {
            return Err(format!("Invalid maxPacketSize: {max_packet_size}"));
        }

        let max_pkt = max_packet_size as usize;
        let mut pkts = (packets_per_urb.max(1) as usize).min(MAX_PACKETS_PER_URB);
        let mut urbs = (num_urbs.max(1) as usize).min(MAX_URBS);

        // Clamp total ring buffer <= 4 MiB to stay comfortably under Linux usbfs_memory_mb (16 MiB).
        while urbs > 1 && urbs * pkts * max_pkt > MAX_RING_BYTES {
            urbs -= 1;
        }
        while pkts > 1 && urbs * pkts * max_pkt > MAX_RING_BYTES {
            pkts -= 1;
        }

        // SAFETY: standard Linux eventfd creation.
        let cancel_fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if cancel_fd < 0 {
            let err = last_errno();
            return Err(format!("eventfd() failed: errno={err}"));
        }

        Ok(Self {
            fd,
            interface_number: interface_number as c_uint,
            alt_setting: alt_setting as c_uint,
            endpoint_address: endpoint_address as u8,
            max_packet_size: max_pkt,
            packets_per_urb: pkts,
            num_urbs: urbs,
            cancel_fd,
            closed: AtomicBool::new(false),
            stats: AtomicStats::new(),
            io_mutex: Mutex::new(StreamState {
                started: false,
                torn_down: false,
                alt_activated: false,
                urbs: Vec::new(),
                in_flight_count: 0,
            }),
        })
    }

    pub fn start(&self) -> Result<(), String> {
        if self.closed.load(Ordering::SeqCst) {
            return Err("Stream already closed".to_string());
        }
        let mut state = self.io_mutex.lock().map_err(|_| "Stream mutex poisoned".to_string())?;
        if state.started || state.torn_down {
            return Err("Stream already started or closed".to_string());
        }

        // 1. Switch interface to the negotiated ISO altSetting.
        let set_if = UsbDevFsSetInterface {
            interface: self.interface_number,
            altsetting: self.alt_setting,
        };
        let rc = unsafe {
            libc::ioctl(
                self.fd,
                USBDEVFS_SETINTERFACE as IoctlReq,
                &set_if as *const UsbDevFsSetInterface,
            )
        };
        if rc < 0 {
            let err = last_errno();
            self.stats.last_errno.store(err, Ordering::Relaxed);
            return Err(format!(
                "USBDEVFS_SETINTERFACE(if={}, alt={}) failed: errno={err}",
                self.interface_number, self.alt_setting
            ));
        }
        state.alt_activated = true;

        // 2. Allocate and submit URB ring (tolerating ENOMEM after >= 2 URBs are queued).
        let mut slots = Vec::with_capacity(self.num_urbs);
        let mut submitted = 0usize;
        for idx in 0..self.num_urbs {
            let mut slot = UrbSlot::allocate(
                idx,
                self.endpoint_address,
                self.max_packet_size,
                self.packets_per_urb,
            )?;
            let submit_rc = unsafe {
                libc::ioctl(self.fd, USBDEVFS_SUBMITURB as IoctlReq, slot.urb_ptr)
            };
            if submit_rc < 0 {
                let err = last_errno();
                self.stats.last_errno.store(err, Ordering::Relaxed);
                slot.free_if_safe();
                if err == libc::ENOMEM && submitted >= 2 {
                    // Graceful scale-down under tight usbfs_memory_mb limits.
                    break;
                }
                // Roll back already-submitted URBs safely before returning error.
                state.urbs = slots;
                state.in_flight_count = submitted;
                self.teardown_locked(&mut state);
                return Err(format!(
                    "USBDEVFS_SUBMITURB failed on URB {idx} (ep=0x{:02x}, maxPkt={}, pkts={}): errno={err}",
                    self.endpoint_address, self.max_packet_size, self.packets_per_urb
                ));
            }
            slot.in_flight = true;
            submitted += 1;
            slots.push(slot);
        }

        state.urbs = slots;
        state.in_flight_count = submitted;
        state.started = true;
        Ok(())
    }

    /// Blocks until the next ISO URB completes (or `cancel_fd` / `timeout_ms` fires) and copies
    /// all valid (`status == 0 && actual_length > 0`) packet slices into `out_data`, writing
    /// `[offset, length]` pairs into `out_meta`.
    ///
    /// Returns:
    /// - `>= 0`: number of valid packets copied (0 on timeout or all-empty ISO frame)
    /// - `-1`: stream closed or USB device detached (`ENODEV` / `POLLHUP` / `POLLERR`)
    pub fn read_batch(
        &self,
        out_data: &mut [u8],
        out_meta: &mut [i32],
        timeout_ms: i32,
    ) -> Result<i32, String> {
        if self.closed.load(Ordering::SeqCst) {
            return Ok(-1);
        }
        let mut state = self.io_mutex.lock().map_err(|_| "Stream mutex poisoned".to_string())?;
        if self.closed.load(Ordering::SeqCst) || !state.started || state.torn_down {
            return Ok(-1);
        }
        if state.in_flight_count == 0 {
            return Ok(-1);
        }

        let mut pfds = [
            libc::pollfd {
                fd: self.fd,
                events: libc::POLLOUT,
                revents: 0,
            },
            libc::pollfd {
                fd: self.cancel_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];

        let poll_rc = loop {
            let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, timeout_ms) };
            if rc < 0 {
                let err = last_errno();
                if err == libc::EINTR {
                    if self.closed.load(Ordering::SeqCst) {
                        return Ok(-1);
                    }
                    continue;
                }
                self.stats.last_errno.store(err, Ordering::Relaxed);
                return Err(format!("poll() failed: errno={err}"));
            }
            break rc;
        };

        if poll_rc == 0 {
            return Ok(0); // Clean timeout
        }
        if (pfds[1].revents & libc::POLLIN) != 0 || self.closed.load(Ordering::SeqCst) {
            return Ok(-1);
        }
        if (pfds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
            self.stats.last_errno.store(libc::ENODEV, Ordering::Relaxed);
            return Ok(-1);
        }

        let mut reaped_ptr: *mut c_void = ptr::null_mut();
        let reap_rc = unsafe {
            libc::ioctl(
                self.fd,
                USBDEVFS_REAPURBNDELAY as IoctlReq,
                &mut reaped_ptr as *mut *mut c_void,
            )
        };
        if reap_rc < 0 {
            let err = last_errno();
            if err == libc::EAGAIN {
                return Ok(0);
            }
            self.stats.last_errno.store(err, Ordering::Relaxed);
            if err == libc::ENODEV || err == libc::ESHUTDOWN {
                return Ok(-1);
            }
            return Err(format!("USBDEVFS_REAPURBNDELAY failed: errno={err}"));
        }
        if reaped_ptr.is_null() {
            return Ok(0);
        }

        let urb_ptr = reaped_ptr as *mut UsbDevFsUrb;
        let slot_idx = unsafe { (*urb_ptr).usercontext as usize };
        if slot_idx >= state.urbs.len() || state.urbs[slot_idx].urb_ptr != urb_ptr {
            return Err("Reaped URB pointer mismatch".to_string());
        }

        state.urbs[slot_idx].in_flight = false;
        state.in_flight_count = state.in_flight_count.saturating_sub(1);
        self.stats.reaped_urbs.fetch_add(1, Ordering::Relaxed);

        let max_meta_pairs = out_meta.len() / 2;
        let mut out_offset = 0usize;
        let mut valid_count = 0usize;
        let mut completed_pkts = 0u64;
        let mut error_pkts = 0u64;
        let mut zero_pkts = 0u64;

        {
            let slot = &state.urbs[slot_idx];
            let descs = unsafe { slot.iso_descs() };
            for (i, desc) in descs.iter().enumerate() {
                if desc.status != 0 {
                    error_pkts += 1;
                    continue;
                }
                let actual = desc.actual_length as usize;
                if actual == 0 {
                    zero_pkts += 1;
                    continue;
                }
                completed_pkts += 1;
                let src_offset = i * slot.max_packet_size;
                let src_end = src_offset + actual;
                if src_end > slot.data.len() {
                    error_pkts += 1;
                    continue;
                }
                if valid_count < max_meta_pairs && out_offset + actual <= out_data.len() {
                    out_data[out_offset..out_offset + actual]
                        .copy_from_slice(&slot.data[src_offset..src_end]);
                    out_meta[valid_count * 2] = out_offset as i32;
                    out_meta[valid_count * 2 + 1] = actual as i32;
                    out_offset += actual;
                    valid_count += 1;
                }
            }
        }

        self.stats
            .completed_packets
            .fetch_add(completed_pkts, Ordering::Relaxed);
        self.stats
            .error_packets
            .fetch_add(error_pkts, Ordering::Relaxed);
        self.stats
            .zero_len_packets
            .fetch_add(zero_pkts, Ordering::Relaxed);

        // Immediately re-submit this URB unless closing.
        if !self.closed.load(Ordering::SeqCst) {
            let endpoint = self.endpoint_address;
            let slot = &mut state.urbs[slot_idx];
            slot.reset_header(slot_idx, endpoint);
            let sub_rc =
                unsafe { libc::ioctl(self.fd, USBDEVFS_SUBMITURB as IoctlReq, slot.urb_ptr) };
            if sub_rc == 0 {
                slot.in_flight = true;
                state.in_flight_count += 1;
            } else {
                let err = last_errno();
                self.stats.last_errno.store(err, Ordering::Relaxed);
                if err == libc::ENODEV || err == libc::ESHUTDOWN {
                    return Ok(-1);
                }
            }
        }

        Ok(valid_count as i32)
    }

    pub fn stats(&self) -> StreamStats {
        self.stats.snapshot()
    }

    /// Thread-safe, idempotent close. Wakes any blocked `read_batch()` immediately,
    /// discards and reaps all in-flight URBs safely, and resets `altSetting = 0`.
    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        let one: u64 = 1;
        // SAFETY: waking non-blocking eventfd from any thread is safe.
        unsafe {
            let _ = libc::write(
                self.cancel_fd,
                &one as *const u64 as *const c_void,
                size_of::<u64>(),
            );
        }

        if let Ok(mut state) = self.io_mutex.lock() {
            if !state.torn_down {
                self.teardown_locked(&mut state);
            }
        }
    }

    fn teardown_locked(&self, state: &mut StreamState) {
        // 1. Asynchronously discard every in-flight URB.
        for slot in state.urbs.iter() {
            if slot.in_flight {
                unsafe {
                    let _ = libc::ioctl(self.fd, USBDEVFS_DISCARDURB as IoctlReq, slot.urb_ptr);
                }
            }
        }

        // 2. Reap discarded URBs until all returned, ENODEV (unplugged), or safety deadline.
        let deadline = Instant::now() + Duration::from_millis(CLOSE_REAP_DEADLINE_MS);
        while state.in_flight_count > 0 && Instant::now() < deadline {
            let mut reaped_ptr: *mut c_void = ptr::null_mut();
            let rc = unsafe {
                libc::ioctl(
                    self.fd,
                    USBDEVFS_REAPURBNDELAY as IoctlReq,
                    &mut reaped_ptr as *mut *mut c_void,
                )
            };
            if rc == 0 && !reaped_ptr.is_null() {
                let urb_ptr = reaped_ptr as *mut UsbDevFsUrb;
                let idx = unsafe { (*urb_ptr).usercontext as usize };
                if idx < state.urbs.len() && state.urbs[idx].urb_ptr == urb_ptr {
                    if state.urbs[idx].in_flight {
                        state.urbs[idx].in_flight = false;
                        state.in_flight_count = state.in_flight_count.saturating_sub(1);
                    }
                }
                continue;
            }
            let err = last_errno();
            if err == libc::ENODEV || err == libc::ESHUTDOWN {
                // Device was physically disconnected; kernel has already detached all URBs.
                for slot in state.urbs.iter_mut() {
                    slot.in_flight = false;
                }
                state.in_flight_count = 0;
                break;
            }
            if err == libc::EAGAIN {
                let mut pfd = libc::pollfd {
                    fd: self.fd,
                    events: libc::POLLOUT,
                    revents: 0,
                };
                unsafe {
                    let _ = libc::poll(&mut pfd as *mut libc::pollfd, 1, 25);
                }
                if (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
                    for slot in state.urbs.iter_mut() {
                        slot.in_flight = false;
                    }
                    state.in_flight_count = 0;
                    break;
                }
            } else {
                break;
            }
        }

        // 3. Reset interface altSetting back to 0 so the USB device stops streaming power draw.
        if state.alt_activated {
            let reset_if = UsbDevFsSetInterface {
                interface: self.interface_number,
                altsetting: 0,
            };
            unsafe {
                let _ = libc::ioctl(
                    self.fd,
                    USBDEVFS_SETINTERFACE as IoctlReq,
                    &reset_if as *const UsbDevFsSetInterface,
                );
            }
            state.alt_activated = false;
        }

        // 4. Free every reclaimed URB safely (intentionally leaking any stuck DMA URB past deadline).
        for slot in state.urbs.drain(..) {
            slot.free_if_safe();
        }
        state.in_flight_count = 0;
        state.started = false;
        state.torn_down = true;
    }
}

impl Drop for UsbIsoInStream {
    fn drop(&mut self) {
        self.close();
        if self.cancel_fd >= 0 {
            unsafe {
                let _ = libc::close(self.cancel_fd);
            }
        }
    }
}

#[inline]
fn last_errno() -> i32 {
    io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_invalid_args() {
        assert!(UsbIsoInStream::new(-1, 1, 1, 0x81, 1024, 8, 8).is_err());
        assert!(UsbIsoInStream::new(3, 1, 1, 0x01, 1024, 8, 8).is_err()); // OUT endpoint rejected
        assert!(UsbIsoInStream::new(3, 1, 1, 0x81, 0, 8, 8).is_err());
    }

    #[test]
    fn clamps_ring_buffer_below_4mib() {
        let stream = UsbIsoInStream::new(999, 1, 1, 0x81, 49152, 64, 32).expect("valid config");
        assert!(stream.packets_per_urb <= MAX_PACKETS_PER_URB);
        assert!(stream.num_urbs * stream.packets_per_urb * stream.max_packet_size <= MAX_RING_BYTES);
        stream.close();
    }
}
