package dev.slmmap.core

/**
 * Result of `dc_session_new`: either a non-zero session handle paired with the raw JSON envelope,
 * or `handle == 0L` paired with the raw error JSON envelope.
 */
data class SessionNewResult(
    val handle: Long,
    val envelope: ByteArray,
) {
    override fun equals(other: Any?): Boolean {
        if (this === other) return true
        if (other !is SessionNewResult) return false
        return handle == other.handle && envelope.contentEquals(other.envelope)
    }

    override fun hashCode(): Int {
        var result = handle.hashCode()
        result = 31 * result + envelope.contentHashCode()
        return result
    }
}

/**
 * Pure-JVM ByteArray boundary for the Rust `dc_*` C ABI v1 functions (docs 02 §2.1, 04 §3.2).
 *
 * Production uses [JniCoreApi] (backed by [DcNative] / `libdc_core.so`); JVM tests inject a fake
 * implementation without loading any native library or Android SDK.
 *
 * Stateful methods (`tick`, `routeCommit`, `avoidOfferEval`, `planCandidates`, `validateOverride`,
 * `sessionFree`) are NOT thread-safe and must only be called from the single [NavigationSession]
 * actor.
 */
interface CoreApi {
    fun abiVersion(): Int = EXPECTED_ABI_VERSION

    fun sessionNew(configJson: ByteArray): SessionNewResult

    fun sessionFree(handle: Long)

    fun tick(handle: Long, inputJson: ByteArray): ByteArray

    fun routeCommit(handle: Long, inputJson: ByteArray): ByteArray

    fun rank(inputJson: ByteArray): ByteArray

    fun avoidOfferEval(handle: Long, inputJson: ByteArray): ByteArray

    fun planCandidates(handle: Long, inputJson: ByteArray): ByteArray

    fun validateOverride(handle: Long, inputJson: ByteArray): ByteArray

    fun tripScore(inputJson: ByteArray): ByteArray =
        throw UnsupportedOperationException("dc_trip_score not implemented on this CoreApi")

    fun exchangeValidate(inputJson: ByteArray): ByteArray =
        throw UnsupportedOperationException("dc_exchange_validate not implemented on this CoreApi")

    companion object {
        const val EXPECTED_ABI_VERSION: Int = 0x0001_0001
    }
}

/**
 * Production JNI implementation of [CoreApi] backed by [DcNative].
 *
 * `DcNative`'s `init` (`System.loadLibrary("dc_core")`) runs only when a method on [JniCoreApi] is
 * actually called, keeping JVM tests free of native library loading.
 */
object JniCoreApi : CoreApi {
    override fun abiVersion(): Int = DcNative.abiVersion()

    override fun sessionNew(configJson: ByteArray): SessionNewResult {
        val outHandle = LongArray(1)
        val env = DcNative.sessionNew(configJson, outHandle)
            ?: throw OutOfMemoryError("dc_core: sessionNew result allocation failed")
        return SessionNewResult(handle = outHandle[0], envelope = env)
    }

    override fun sessionFree(handle: Long) {
        DcNative.sessionFree(handle)
    }

    override fun tick(handle: Long, inputJson: ByteArray): ByteArray =
        requireBytes("tick", DcNative.tick(handle, inputJson))

    override fun routeCommit(handle: Long, inputJson: ByteArray): ByteArray =
        requireBytes("routeCommit", DcNative.routeCommit(handle, inputJson))

    override fun rank(inputJson: ByteArray): ByteArray =
        requireBytes("rank", DcNative.rank(inputJson))

    override fun avoidOfferEval(handle: Long, inputJson: ByteArray): ByteArray =
        requireBytes("avoidOfferEval", DcNative.avoidOfferEval(handle, inputJson))

    override fun planCandidates(handle: Long, inputJson: ByteArray): ByteArray =
        requireBytes("planCandidates", DcNative.planCandidates(handle, inputJson))

    override fun validateOverride(handle: Long, inputJson: ByteArray): ByteArray =
        requireBytes("validateOverride", DcNative.validateOverride(handle, inputJson))

    override fun tripScore(inputJson: ByteArray): ByteArray =
        requireBytes("tripScore", DcNative.tripScore(inputJson))

    override fun exchangeValidate(inputJson: ByteArray): ByteArray =
        requireBytes("exchangeValidate", DcNative.exchangeValidate(inputJson))

    private fun requireBytes(op: String, bytes: ByteArray?): ByteArray =
        bytes ?: throw OutOfMemoryError("dc_core: $op result ByteArray allocation failed")
}
