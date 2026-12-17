//! JNI entrypoints for `dev.branowl.usb.iso.UsbIsoInStream`.

pub mod iso_stream;
pub mod usbdevfs;

use crate::iso_stream::UsbIsoInStream;
use jni::objects::{JByteBuffer, JClass, JIntArray};
use jni::sys::{jint, jlong, jlongArray};
use jni::JNIEnv;

fn throw_io(env: &mut JNIEnv, msg: &str) {
    let _ = env.throw_new("java/io/IOException", msg);
}

fn throw_illegal_arg(env: &mut JNIEnv, msg: &str) {
    let _ = env.throw_new("java/lang/IllegalArgumentException", msg);
}

#[no_mangle]
pub extern "system" fn Java_dev_branowl_usb_iso_UsbIsoInStream_nativeCreate(
    mut env: JNIEnv,
    _class: JClass,
    fd: jint,
    interface_number: jint,
    alt_setting: jint,
    endpoint_address: jint,
    max_packet_size: jint,
    packets_per_urb: jint,
    num_urbs: jint,
) -> jlong {
    match UsbIsoInStream::new(
        fd,
        interface_number,
        alt_setting,
        endpoint_address,
        max_packet_size,
        packets_per_urb,
        num_urbs,
    ) {
        Ok(stream) => Box::into_raw(Box::new(stream)) as jlong,
        Err(msg) => {
            throw_illegal_arg(&mut env, &msg);
            0
        }
    }
}

#[no_mangle]
pub extern "system" fn Java_dev_branowl_usb_iso_UsbIsoInStream_nativeStart(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
) {
    if handle == 0 {
        throw_io(&mut env, "UsbIsoInStream handle is closed");
        return;
    }
    // SAFETY: Caller guarantees `handle` stays alive until `nativeDestroy` via atomic refcount.
    let stream = unsafe { &*(handle as *const UsbIsoInStream) };
    if let Err(msg) = stream.start() {
        throw_io(&mut env, &msg);
    }
}

#[no_mangle]
pub extern "system" fn Java_dev_branowl_usb_iso_UsbIsoInStream_nativeReadBatch<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
    out_data: JByteBuffer<'local>,
    out_meta: JIntArray<'local>,
    timeout_ms: jint,
) -> jint {
    if handle == 0 {
        return -1;
    }
    let buf_ptr = match env.get_direct_buffer_address(&out_data) {
        Ok(ptr) if !ptr.is_null() => ptr,
        _ => {
            throw_illegal_arg(&mut env, "outData must be a non-null DirectByteBuffer");
            return -1;
        }
    };
    let buf_cap = match env.get_direct_buffer_capacity(&out_data) {
        Ok(cap) => cap,
        Err(_) => {
            throw_illegal_arg(&mut env, "Failed to query DirectByteBuffer capacity");
            return -1;
        }
    };
    let meta_len = match env.get_array_length(&out_meta) {
        Ok(len) if len >= 0 => len as usize,
        _ => {
            throw_illegal_arg(&mut env, "outPacketMeta must be a non-null IntArray");
            return -1;
        }
    };

    // SAFETY: DirectByteBuffer memory is valid for the duration of this JNI call.
    let data_slice = unsafe { core::slice::from_raw_parts_mut(buf_ptr, buf_cap) };
    // Stack buffer (max 32 packets * 2 ints = 64) for zero heap allocations on the hot path.
    let mut meta_tmp = [0i32; 64];
    let usable_meta = meta_len.min(meta_tmp.len());

    let stream = unsafe { &*(handle as *const UsbIsoInStream) };
    match stream.read_batch(data_slice, &mut meta_tmp[..usable_meta], timeout_ms) {
        Ok(count) => {
            if count > 0 {
                let ints_to_write = (count as usize) * 2;
                if let Err(e) = env.set_int_array_region(&out_meta, 0, &meta_tmp[..ints_to_write]) {
                    throw_io(&mut env, &format!("Failed to write packet metadata: {e}"));
                    return -1;
                }
            }
            count
        }
        Err(msg) => {
            throw_io(&mut env, &msg);
            -1
        }
    }
}

#[no_mangle]
pub extern "system" fn Java_dev_branowl_usb_iso_UsbIsoInStream_nativeGetStats<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> jlongArray {
    let arr = match env.new_long_array(5) {
        Ok(a) => a,
        Err(_) => return core::ptr::null_mut(),
    };
    if handle != 0 {
        let stream = unsafe { &*(handle as *const UsbIsoInStream) };
        let s = stream.stats();
        let vals = [
            s.reaped_urbs as i64,
            s.completed_packets as i64,
            s.error_packets as i64,
            s.zero_len_packets as i64,
            s.last_errno as i64,
        ];
        let _ = env.set_long_array_region(&arr, 0, &vals);
    }
    arr.into_raw()
}

#[no_mangle]
pub extern "system" fn Java_dev_branowl_usb_iso_UsbIsoInStream_nativeClose(
    _env: JNIEnv,
    _class: JClass,
    handle: jlong,
) {
    if handle != 0 {
        let stream = unsafe { &*(handle as *const UsbIsoInStream) };
        stream.close();
    }
}

#[no_mangle]
pub extern "system" fn Java_dev_branowl_usb_iso_UsbIsoInStream_nativeDestroy(
    _env: JNIEnv,
    _class: JClass,
    handle: jlong,
) {
    if handle != 0 {
        // SAFETY: Called exactly once after Kotlin refcount drops to 0.
        unsafe {
            drop(Box::from_raw(handle as *mut UsbIsoInStream));
        }
    }
}
