# android-usb-iso

Tiny, clean-room, **16 KB page-size aligned** Rust `usbdevfs` USB Isochronous IN transport for Android — with zero `libusb` / LGPL dependencies.

## Why?
Android's `UsbDeviceConnection` exposes Control, Bulk, and Interrupt USB transfers, but omits **Isochronous** transfers needed by UVC webcams, UAC audio interfaces, thermal cameras, and SDRs. Legacy Android UVC libraries bundle ~2+ MB of unmaintained 4 KB-aligned C binaries (`libusb100.so`, `libuvc.so`, `libjpeg-turbo1500.so`) that fail Google Play's Android 15/16 16 KB page-size requirement.

`android-usb-iso` fills only that missing OS primitive:
- **~150 KB** single `libusb_iso.so` per ABI (`arm64-v8a`, `armeabi-v7a`, `x86_64`), compiled with NDK r28 and `-Wl,-z,max-page-size=16384`.
- **Unplug-safe & DMA-safe:** Uses `poll(usb_fd, cancel_eventfd)` + non-blocking `USBDEVFS_REAPURBNDELAY`, reaps discarded URBs cleanly before freeing memory, and resets `altSetting = 0` on `close()`.
- **Zero-allocation hot path:** Copies completed ISO packet slices directly into a caller-owned `DirectByteBuffer`.
- **Dual-licensed `MIT OR Apache-2.0`** (clean-room Linux UAPI `usbdevfs` implementation; zero LGPL).

## Usage (Kotlin)
```kotlin
val connection = usbManager.openDevice(usbDevice)
connection.claimInterface(vsInterface, true)
// Run any class-specific control negotiation (e.g. UVC VS_PROBE/VS_COMMIT) while altSetting == 0!

val dataBuf = ByteBuffer.allocateDirect(maxPacketSize * 16)
val meta = IntArray(16 * 2)

UsbIsoInStream(
    fd = connection.fileDescriptor,
    interfaceNumber = vsInterface.id,
    altSetting = chosenAltSetting,
    endpointAddress = endpoint.address,
    maxPacketSize = effectiveMaxPacketSize,
).use { stream ->
    stream.start()
    while (running) {
        val count = stream.readBatch(dataBuf, meta, timeoutMs = 250)
        if (count < 0) break // closed or device unplugged
        for (i in 0 until count) {
            val offset = meta[i * 2]
            val length = meta[i * 2 + 1]
            // consume dataBuf[offset .. offset + length)
        }
    }
}
connection.releaseInterface(vsInterface)
connection.close()
```

## Companion Library
See [`BranOwl-Labs/kotlin-uvc-camera`](https://github.com/BranOwl-Labs/kotlin-uvc-camera) for a 100% pure-Kotlin UVC webcam consumer built on `android-usb-iso`.

## License
Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
