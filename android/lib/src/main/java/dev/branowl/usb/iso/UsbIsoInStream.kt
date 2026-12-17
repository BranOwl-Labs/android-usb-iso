package dev.branowl.usb.iso

import java.io.Closeable
import java.io.IOException
import java.nio.ByteBuffer
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger

/**
 * Generic USB Isochronous IN stream over an Android `UsbDeviceConnection` file descriptor.
 *
 * Ownership & ordering contract:
 *  1. Caller MUST call `UsbDeviceConnection.claimInterface(vsInterface, true)` BEFORE [start].
 *  2. Class-specific control negotiation (e.g. UVC `VS_PROBE` / `VS_COMMIT`) MUST complete
 *     while `altSetting == 0` BEFORE calling [start].
 *  3. Caller owns `UsbDeviceConnection` and MUST keep it open until [close] returns.
 *  4. `UsbIsoInStream` NEVER closes the underlying file descriptor.
 */
class UsbIsoInStream(
    fd: Int,
    interfaceNumber: Int,
    altSetting: Int,
    endpointAddress: Int,
    maxPacketSize: Int,
    packetsPerUrb: Int = DEFAULT_PACKETS_PER_URB,
    numUrbs: Int = DEFAULT_NUM_URBS,
) : Closeable {

    data class StreamStats(
        val reapedUrbs: Long,
        val completedPackets: Long,
        val errorPackets: Long,
        val zeroLenPackets: Long,
        val lastErrno: Int,
    )

    private val handle: Long
    private val closed = AtomicBoolean(false)
    // Reference count guarding `nativeDestroy(handle)`: starts at 1 (owned by lifecycle/close),
    // incremented during active JNI calls so concurrent close() can never use-after-free.
    private val activeRefs = AtomicInteger(1)

    init {
        ensureNativeLoaded()
        handle = nativeCreate(
            fd = fd,
            interfaceNumber = interfaceNumber,
            altSetting = altSetting,
            endpointAddress = endpointAddress,
            maxPacketSize = maxPacketSize,
            packetsPerUrb = packetsPerUrb,
            numUrbs = numUrbs,
        )
        if (handle == 0L) {
            throw IllegalStateException("Failed to initialize native UsbIsoInStream")
        }
    }

    /**
     * Activates `altSetting` via `USBDEVFS_SETINTERFACE` and submits the initial URB ring.
     *
     * @throws IOException if the kernel rejects `SETINTERFACE` or `SUBMITURB` (e.g. `ENOSPC`/`ENODEV`).
     */
    @Throws(IOException::class)
    fun start() {
        if (!tryAcquireRef()) throw IOException("UsbIsoInStream is already closed")
        try {
            nativeStart(handle)
        } finally {
            releaseRef()
        }
    }

    /**
     * Blocks up to [timeoutMs] for the next completed ISO URB and copies all valid
     * (`status == 0 && actualLength > 0`) packet slices into [outData] (must be a DirectByteBuffer).
     *
     * Writes interleaved `[offset, length]` pairs into [outPacketMeta] (length >= `2 * packetsPerUrb`).
     *
     * @return number of valid packets copied (`>= 0`, `0` on timeout or empty ISO frame),
     * or `-1` when closed or the USB device is disconnected.
     */
    @Throws(IOException::class)
    fun readBatch(
        outData: ByteBuffer,
        outPacketMeta: IntArray,
        timeoutMs: Int = 250,
    ): Int {
        require(outData.isDirect) { "outData must be allocated with ByteBuffer.allocateDirect()" }
        if (!tryAcquireRef()) return -1
        return try {
            nativeReadBatch(handle, outData, outPacketMeta, timeoutMs)
        } finally {
            releaseRef()
        }
    }

    /** Returns live native diagnostic counters. */
    fun getStats(): StreamStats {
        if (!tryAcquireRef()) {
            return StreamStats(0L, 0L, 0L, 0L, 0)
        }
        return try {
            val raw = nativeGetStats(handle)
            StreamStats(
                reapedUrbs = raw.getOrElse(0) { 0L },
                completedPackets = raw.getOrElse(1) { 0L },
                errorPackets = raw.getOrElse(2) { 0L },
                zeroLenPackets = raw.getOrElse(3) { 0L },
                lastErrno = raw.getOrElse(4) { 0L }.toInt(),
            )
        } finally {
            releaseRef()
        }
    }

    /**
     * Thread-safe, idempotent shutdown: wakes any blocked [readBatch] via `eventfd`,
     * discards and reaps all in-flight URBs safely, and resets the interface to `altSetting = 0`.
     */
    override fun close() {
        if (!closed.compareAndSet(false, true)) return
        nativeClose(handle)
        releaseRef()
    }

    private fun tryAcquireRef(): Boolean {
        while (true) {
            val cur = activeRefs.get()
            if (cur <= 0 || closed.get()) return false
            if (activeRefs.compareAndSet(cur, cur + 1)) return true
        }
    }

    private fun releaseRef() {
        if (activeRefs.decrementAndGet() == 0) {
            nativeDestroy(handle)
        }
    }

    private external fun nativeCreate(
        fd: Int,
        interfaceNumber: Int,
        altSetting: Int,
        endpointAddress: Int,
        maxPacketSize: Int,
        packetsPerUrb: Int,
        numUrbs: Int,
    ): Long

    private external fun nativeStart(handle: Long)

    private external fun nativeReadBatch(
        handle: Long,
        outData: ByteBuffer,
        outPacketMeta: IntArray,
        timeoutMs: Int,
    ): Int

    private external fun nativeGetStats(handle: Long): LongArray

    private external fun nativeClose(handle: Long)

    private external fun nativeDestroy(handle: Long)

    companion object {
        const val DEFAULT_PACKETS_PER_URB: Int = 16
        const val DEFAULT_NUM_URBS: Int = 8

        @Volatile
        private var nativeLoaded: Boolean = false

        private fun ensureNativeLoaded() {
            if (nativeLoaded) return
            synchronized(this) {
                if (!nativeLoaded) {
                    System.loadLibrary("usb_iso")
                    nativeLoaded = true
                }
            }
        }
    }
}
