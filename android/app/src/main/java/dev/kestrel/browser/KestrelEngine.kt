package dev.kestrel.browser

import android.net.Uri
import android.util.Log
import java.nio.ByteBuffer
import java.util.concurrent.locks.ReentrantReadWriteLock
import kotlin.concurrent.read
import kotlin.concurrent.write

/**
 * Hybrid JNI bridge to the Rust Kestrel engine (`libkestrel_android.so`).
 *
 * Every `external fun` is declared directly on `dev.kestrel.browser.KestrelEngine` with NO
 * overloads so that the exported Rust/C JNI symbol names are unconditionally:
 * `Java_dev_kestrel_browser_KestrelEngine_<methodName>`.
 *
 * Concurrency model:
 * - `sessionLock.read` allows WebView's IO threads (`nativeShouldBlockRequest`,
 *   `nativeGetCosmeticCss`) and UI/engine threads to call into Rust concurrently with zero
 *   mutual exclusion against each other, while `sessionLock.write` serializes `createSession`
 *   and `destroy` so no JNI call can ever observe a freed handle.
 * - All pure-Rust Ultra-Lite methods (`nativeLite*`) are additionally serialized on the caller's
 *   single-threaded `engineExecutor`.
 */
class KestrelEngine {

    private val sessionLock = ReentrantReadWriteLock()

    @Volatile
    private var sessionHandle: Long = 0L

    private var lastWidth: Int = 360
    private var lastHeight: Int = 780
    private var lastDpr: Float = 1.5f
    private var lastSearchEndpoint: String = BuildConfig.DEFAULT_SEARCH_ENDPOINT
    private var lastCacheDir: String = ""

    @Volatile
    private var lastAdBlockEnabled: Boolean = true

    val isSessionActive: Boolean
        get() = isNativeLoaded && sessionHandle != 0L

    // -------------------------------------------------------------------------
    // Core Lifecycle & Memory (4 JNI entry points)
    // -------------------------------------------------------------------------

    external fun nativeCreateSession(
        width: Int,
        height: Int,
        dpr: Float,
        searchEndpoint: String,
        cacheDir: String,
    ): Long

    external fun nativeDestroySession(handle: Long)

    external fun nativeTrimMemory(handle: Long, level: Int): Long

    external fun nativeGetTelemetryJson(handle: Long): String

    // -------------------------------------------------------------------------
    // Hybrid Full-Web Native Rust Interception Hooks — HOT PATH (6 JNI entry points)
    // -------------------------------------------------------------------------

    external fun nativeShouldBlockRequest(
        handle: Long,
        url: String,
        pageUrl: String,
        resourceType: Int,
    ): Int

    external fun nativeGetCosmeticCss(handle: Long, url: String): String

    external fun nativeResolveOmnibox(
        handle: Long,
        input: String,
        searchProvider: String,
    ): String

    external fun nativeRecordVisit(handle: Long, url: String, title: String)

    external fun nativeSearchLocalJson(handle: Long, query: String, limit: Int): String

    external fun nativeSetAdBlockEnabled(handle: Long, enabled: Boolean)

    // -------------------------------------------------------------------------
    // Tab Metadata Management — Rust-backed ~1 KB/tab (5 JNI entry points)
    // -------------------------------------------------------------------------

    external fun nativeNewTab(handle: Long, liteMode: Boolean): Int

    external fun nativeSwitchTab(handle: Long, tabId: Int): Boolean

    external fun nativeCloseTab(handle: Long, tabId: Int): Boolean

    external fun nativeSetTabMeta(
        handle: Long,
        tabId: Int,
        url: String,
        title: String,
        liteMode: Boolean,
    )

    external fun nativeListTabsJson(handle: Long): String

    // -------------------------------------------------------------------------
    // Zero-Copy Pure-Rust Ultra-Lite Mode Hooks (8 JNI entry points)
    // -------------------------------------------------------------------------

    external fun nativeLiteNavigate(handle: Long, input: String): String

    external fun nativeLiteResize(handle: Long, width: Int, height: Int, dpr: Float)

    external fun nativeLiteScroll(handle: Long, deltaX: Float, deltaY: Float)

    external fun nativeLiteTap(handle: Long, x: Float, y: Float): String

    external fun nativeLiteBack(handle: Long): Boolean

    external fun nativeLiteForward(handle: Long): Boolean

    external fun nativeLiteRenderIntoBuffer(
        handle: Long,
        directBuffer: ByteBuffer,
        bufferWidth: Int,
        bufferHeight: Int,
    ): String

    external fun nativeLiteRelease(handle: Long)

    // -------------------------------------------------------------------------
    // Safe Kotlin Facade (panic-safe & UnsatisfiedLinkError-resilient)
    // -------------------------------------------------------------------------

    fun createSession(
        width: Int,
        height: Int,
        dpr: Float,
        searchEndpoint: String,
        cacheDir: String,
        adBlockEnabled: Boolean = true,
    ): Boolean = sessionLock.write {
        lastWidth = width.coerceAtLeast(1)
        lastHeight = height.coerceAtLeast(1)
        lastDpr = dpr.coerceIn(0.75f, MAX_LITE_DPR)
        lastSearchEndpoint = searchEndpoint
        lastCacheDir = cacheDir
        lastAdBlockEnabled = adBlockEnabled

        if (!isNativeLoaded) return false

        if (sessionHandle != 0L) {
            safeNativeCall { nativeDestroySession(sessionHandle) }
            sessionHandle = 0L
        }

        val handle = safeNativeCall(0L) {
            nativeCreateSession(
                lastWidth,
                lastHeight,
                lastDpr,
                lastSearchEndpoint,
                lastCacheDir,
            )
        }
        sessionHandle = handle
        if (handle != 0L) {
            safeNativeCall { nativeSetAdBlockEnabled(handle, adBlockEnabled) }
        }
        handle != 0L
    }

    fun reconfigureSearchEndpoint(newEndpoint: String): Boolean = sessionLock.write {
        lastSearchEndpoint = newEndpoint
        if (!isNativeLoaded) return false
        createSession(
            width = lastWidth,
            height = lastHeight,
            dpr = lastDpr,
            searchEndpoint = newEndpoint,
            cacheDir = lastCacheDir,
            adBlockEnabled = lastAdBlockEnabled,
        )
    }

    fun destroy() = sessionLock.write {
        val handle = sessionHandle
        sessionHandle = 0L
        if (isNativeLoaded && handle != 0L) {
            safeNativeCall { nativeDestroySession(handle) }
        }
    }

    fun trimMemory(level: Int): Long = sessionLock.read {
        val handle = sessionHandle
        if (!isNativeLoaded || handle == 0L) return 0L
        safeNativeCall(0L) { nativeTrimMemory(handle, level) }
    }

    fun getTelemetry(): TelemetrySnapshot = sessionLock.read {
        val handle = sessionHandle
        if (!isNativeLoaded || handle == 0L) {
            return TelemetrySnapshot.parse("")
        }
        val json = safeNativeCall("") { nativeGetTelemetryJson(handle) }
        TelemetrySnapshot.parse(json)
    }

    fun shouldBlockRequest(url: String, pageUrl: String, resourceType: Int): Int {
        if (!lastAdBlockEnabled) return 0
        return sessionLock.read {
            val handle = sessionHandle
            if (!isNativeLoaded || handle == 0L) return 0
            safeNativeCall(0) { nativeShouldBlockRequest(handle, url, pageUrl, resourceType) }
        }
    }

    fun getCosmeticCss(url: String): String {
        if (!lastAdBlockEnabled) return ""
        return sessionLock.read {
            val handle = sessionHandle
            if (!isNativeLoaded || handle == 0L) return ""
            safeNativeCall("") { nativeGetCosmeticCss(handle, url) }
        }
    }

    fun resolveOmnibox(input: String, searchProvider: SearchProvider): OmniboxResolution {
        val trimmed = input.trim()
        val nativeRes = sessionLock.read {
            val handle = sessionHandle
            if (!isNativeLoaded || handle == 0L) {
                null
            } else {
                val json = safeNativeCall("") {
                    nativeResolveOmnibox(handle, trimmed, searchProvider.id)
                }
                OmniboxResolution.parse(json)
            }
        }
        return nativeRes ?: fallbackResolveOmnibox(trimmed, searchProvider)
    }

    fun recordVisit(url: String, title: String) = sessionLock.read {
        val handle = sessionHandle
        if (isNativeLoaded && handle != 0L && url.isNotBlank()) {
            safeNativeCall { nativeRecordVisit(handle, url, title) }
        }
    }

    fun searchLocal(query: String, limit: Int = 5): List<LocalSearchSuggestion> = sessionLock.read {
        val handle = sessionHandle
        if (!isNativeLoaded || handle == 0L || query.isBlank()) return emptyList()
        val json = safeNativeCall("") { nativeSearchLocalJson(handle, query, limit) }
        LocalSearchSuggestion.parseList(json)
    }

    fun setAdBlockEnabled(enabled: Boolean) = sessionLock.read {
        lastAdBlockEnabled = enabled
        val handle = sessionHandle
        if (isNativeLoaded && handle != 0L) {
            safeNativeCall { nativeSetAdBlockEnabled(handle, enabled) }
        }
    }

    fun newTab(liteMode: Boolean): Int = sessionLock.read {
        val handle = sessionHandle
        if (!isNativeLoaded || handle == 0L) return -1
        safeNativeCall(-1) { nativeNewTab(handle, liteMode) }
    }

    fun switchTab(tabId: Int): Boolean = sessionLock.read {
        val handle = sessionHandle
        if (!isNativeLoaded || handle == 0L) return false
        safeNativeCall(false) { nativeSwitchTab(handle, tabId) }
    }

    fun closeTab(tabId: Int): Boolean = sessionLock.read {
        val handle = sessionHandle
        if (!isNativeLoaded || handle == 0L) return false
        safeNativeCall(false) { nativeCloseTab(handle, tabId) }
    }

    fun setTabMeta(tabId: Int, url: String, title: String, liteMode: Boolean) = sessionLock.read {
        val handle = sessionHandle
        if (isNativeLoaded && handle != 0L) {
            safeNativeCall { nativeSetTabMeta(handle, tabId, url, title, liteMode) }
        }
    }

    fun listTabs(): List<TabInfo> = sessionLock.read {
        val handle = sessionHandle
        if (!isNativeLoaded || handle == 0L) return emptyList()
        val json = safeNativeCall("") { nativeListTabsJson(handle) }
        TabInfo.parseList(json)
    }

    // --- Pure-Rust Ultra-Lite Mode ---

    fun liteNavigate(input: String): NavigationResult = sessionLock.read {
        val handle = sessionHandle
        if (!isNativeLoaded || handle == 0L) {
            return NavigationResult(
                ok = false,
                url = input,
                title = "Kestrel Lite Offline",
                action = "error",
                error = nativeLoadError ?: "Native engine unavailable",
            )
        }
        val json = safeNativeCall("") { nativeLiteNavigate(handle, input) }
        NavigationResult.parse(json)
    }

    fun liteResize(width: Int, height: Int, dpr: Float) = sessionLock.read {
        val safeW = width.coerceAtLeast(1)
        val safeH = height.coerceAtLeast(1)
        val safeDpr = dpr.coerceIn(0.75f, MAX_LITE_DPR)
        lastWidth = safeW
        lastHeight = safeH
        lastDpr = safeDpr
        val handle = sessionHandle
        if (isNativeLoaded && handle != 0L) {
            safeNativeCall { nativeLiteResize(handle, safeW, safeH, safeDpr) }
        }
    }

    fun liteScroll(deltaX: Float, deltaY: Float) = sessionLock.read {
        val handle = sessionHandle
        if (isNativeLoaded && handle != 0L) {
            safeNativeCall { nativeLiteScroll(handle, deltaX, deltaY) }
        }
    }

    fun liteTap(x: Float, y: Float): NavigationResult = sessionLock.read {
        val handle = sessionHandle
        if (!isNativeLoaded || handle == 0L) {
            return NavigationResult(ok = false, navigated = false, action = "none")
        }
        val json = safeNativeCall("") { nativeLiteTap(handle, x, y) }
        NavigationResult.parse(json)
    }

    fun liteBack(): Boolean = sessionLock.read {
        val handle = sessionHandle
        isNativeLoaded && handle != 0L && safeNativeCall(false) { nativeLiteBack(handle) }
    }

    fun liteForward(): Boolean = sessionLock.read {
        val handle = sessionHandle
        isNativeLoaded && handle != 0L && safeNativeCall(false) { nativeLiteForward(handle) }
    }

    fun liteRenderIntoBuffer(
        directBuffer: ByteBuffer,
        bufferWidth: Int,
        bufferHeight: Int,
    ): LiteRenderResult = sessionLock.read {
        val handle = sessionHandle
        if (!isNativeLoaded || handle == 0L || !directBuffer.isDirect) {
            return LiteRenderResult(ok = false)
        }
        val json = safeNativeCall("") {
            nativeLiteRenderIntoBuffer(handle, directBuffer, bufferWidth, bufferHeight)
        }
        LiteRenderResult.parse(json)
    }

    fun liteRelease() = sessionLock.read {
        val handle = sessionHandle
        if (isNativeLoaded && handle != 0L) {
            safeNativeCall { nativeLiteRelease(handle) }
        }
    }

    // -------------------------------------------------------------------------
    // Pure-Kotlin Resilient Fallback (if .so is absent or older during dev)
    // -------------------------------------------------------------------------

    private fun fallbackResolveOmnibox(
        input: String,
        provider: SearchProvider,
    ): OmniboxResolution {
        if (input.isEmpty() || input.equals(START_PAGE_URL, ignoreCase = true)) {
            return OmniboxResolution(action = "internal", url = START_PAGE_URL)
        }
        if (input.startsWith("kestrel://", ignoreCase = true)) {
            return OmniboxResolution(action = "internal", url = input)
        }
        val looksLikeUrl = input.startsWith("http://", ignoreCase = true) ||
            input.startsWith("https://", ignoreCase = true) ||
            (!input.contains(' ') && (input.contains('.') || input.startsWith("localhost")))

        if (looksLikeUrl) {
            val normalized = if (
                input.startsWith("http://", ignoreCase = true) ||
                input.startsWith("https://", ignoreCase = true)
            ) {
                input
            } else {
                "https://$input"
            }
            val (cleaned, stripped) = stripTrackingParamsFallback(normalized)
            return OmniboxResolution(
                action = "url",
                url = cleaned,
                strippedTrackers = stripped,
            )
        }

        val usedKestrel = provider == SearchProvider.KESTREL &&
            (lastSearchEndpoint.startsWith("http://") || lastSearchEndpoint.startsWith("https://"))
        return OmniboxResolution(
            action = "search",
            url = provider.buildQueryUrl(input, lastSearchEndpoint),
            query = input,
            usedKestrelSearch = usedKestrel,
        )
    }

    private fun stripTrackingParamsFallback(rawUrl: String): Pair<String, Int> {
        return try {
            val uri = Uri.parse(rawUrl)
            val paramNames = uri.queryParameterNames
            if (paramNames.isEmpty()) return rawUrl to 0
            var stripped = 0
            val builder = uri.buildUpon().clearQuery()
            for (name in paramNames) {
                val lower = name.lowercase()
                if (lower.startsWith("utm_") || lower in TRACKING_PARAMS) {
                    stripped++
                } else {
                    for (value in uri.getQueryParameters(name)) {
                        builder.appendQueryParameter(name, value)
                    }
                }
            }
            if (stripped > 0) builder.build().toString() to stripped else rawUrl to 0
        } catch (_: Exception) {
            rawUrl to 0
        }
    }

    private inline fun safeNativeCall(block: () -> Unit) {
        try {
            block()
        } catch (e: UnsatisfiedLinkError) {
            Log.w(TAG, "Native JNI symbol unavailable: ${e.message}")
        }
    }

    private inline fun <T> safeNativeCall(defaultValue: T, block: () -> T): T {
        return try {
            block()
        } catch (e: UnsatisfiedLinkError) {
            Log.w(TAG, "Native JNI symbol unavailable: ${e.message}")
            defaultValue
        }
    }

    companion object {
        private const val TAG = "KestrelEngine"
        private const val NATIVE_LIB_NAME = "kestrel_android"
        const val START_PAGE_URL = "kestrel://start"
        const val MAX_LITE_DPR = 1.5f

        // Resource type IDs matching Rust `nativeShouldBlockRequest`
        const val RESOURCE_DOCUMENT = 0
        const val RESOURCE_SCRIPT = 1
        const val RESOURCE_STYLESHEET = 2
        const val RESOURCE_IMAGE = 3
        const val RESOURCE_FONT = 4
        const val RESOURCE_XHR = 5
        const val RESOURCE_MEDIA = 6
        const val RESOURCE_OTHER = 7

        private val TRACKING_PARAMS = setOf(
            "fbclid", "gclid", "dclid", "msclkid", "yclid", "mc_cid", "mc_eid",
            "igshid", "si", "ref_src", "ref_url", "spm", "vero_id", "_hsenc", "_hsmi",
        )

        @Volatile
        var isNativeLoaded: Boolean = false
            private set

        @Volatile
        var nativeLoadError: String? = null
            private set

        init {
            try {
                System.loadLibrary(NATIVE_LIB_NAME)
                isNativeLoaded = true
                nativeLoadError = null
            } catch (e: UnsatisfiedLinkError) {
                isNativeLoaded = false
                nativeLoadError = e.message ?: "lib$NATIVE_LIB_NAME.so not bundled"
                Log.w(TAG, "Native Rust engine library not loaded: $nativeLoadError")
            }
        }
    }
}
