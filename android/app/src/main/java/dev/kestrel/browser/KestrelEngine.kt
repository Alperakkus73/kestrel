package dev.kestrel.browser

import android.util.Log

/**
 * JNI bridge to the pure-Rust Kestrel browser engine (`libkestrel_android.so`).
 *
 * Every `external fun` is declared directly on `dev.kestrel.browser.KestrelEngine` without
 * overloads so that the exported C/Rust JNI symbols are unconditionally:
 * `Java_dev_kestrel_browser_KestrelEngine_<methodName>`.
 *
 * Coordinate contract (matches `kestrel_types::Viewport` & `DisplayList`):
 * - `width` / `height` are logical viewport dimensions in CSS pixels.
 * - `dpr` is the effective device pixel ratio (`physicalPx = round(logicalPx * dpr)`).
 * - `nativeRenderRgba` returns straight RGBA8888 bytes (`physicalWidth * physicalHeight * 4`).
 * - `x`, `y`, `deltaX`, `deltaY` are expressed in CSS logical pixel coordinates
 *   (positive `deltaY` scrolls downward toward the bottom of the document).
 *
 * Thread safety:
 * - All public methods guard the native session handle with `sessionLock` and are designed to be
 *   invoked from a dedicated single-threaded engine dispatcher off the Android UI thread.
 */
class KestrelEngine {

    private val sessionLock = Any()

    @Volatile
    private var sessionHandle: Long = 0L

    private var lastWidth: Int = 0
    private var lastHeight: Int = 0
    private var lastDpr: Float = 1f
    private var lastSearchEndpoint: String = BuildConfig.DEFAULT_SEARCH_ENDPOINT
    private var lastCacheDir: String = ""
    private var lastAdBlockEnabled: Boolean = true

    val isSessionActive: Boolean
        get() = isNativeLoaded && sessionHandle != 0L

    // -------------------------------------------------------------------------
    // Exact Rust JNI entry points (implemented by `crates/kestrel-android`)
    // -------------------------------------------------------------------------

    external fun nativeCreateSession(
        width: Int,
        height: Int,
        dpr: Float,
        searchEndpoint: String,
        cacheDir: String,
    ): Long

    external fun nativeDestroySession(handle: Long)

    external fun nativeNavigate(handle: Long, input: String): String

    external fun nativeResize(handle: Long, width: Int, height: Int, dpr: Float)

    external fun nativeScroll(handle: Long, deltaX: Float, deltaY: Float)

    external fun nativeTap(handle: Long, x: Float, y: Float): String

    external fun nativeBack(handle: Long): Boolean

    external fun nativeForward(handle: Long): Boolean

    external fun nativeReload(handle: Long): String

    external fun nativeRenderRgba(handle: Long): ByteArray

    external fun nativeGetMetricsJson(handle: Long): String

    external fun nativeNewTab(handle: Long): Int

    external fun nativeSwitchTab(handle: Long, tabId: Int): Boolean

    external fun nativeCloseTab(handle: Long, tabId: Int): Boolean

    external fun nativeListTabsJson(handle: Long): String

    external fun nativeSetAdBlockEnabled(handle: Long, enabled: Boolean)

    // -------------------------------------------------------------------------
    // Safe Kotlin facade
    // -------------------------------------------------------------------------

    fun createSession(
        width: Int,
        height: Int,
        dpr: Float,
        searchEndpoint: String,
        cacheDir: String,
        adBlockEnabled: Boolean = true,
    ): Boolean = synchronized(sessionLock) {
        lastWidth = width.coerceAtLeast(1)
        lastHeight = height.coerceAtLeast(1)
        lastDpr = dpr.coerceAtLeast(0.5f)
        lastSearchEndpoint = searchEndpoint
        lastCacheDir = cacheDir
        lastAdBlockEnabled = adBlockEnabled

        if (!isNativeLoaded) return false

        if (sessionHandle != 0L) {
            nativeDestroySession(sessionHandle)
            sessionHandle = 0L
        }

        val handle = nativeCreateSession(
            lastWidth,
            lastHeight,
            lastDpr,
            lastSearchEndpoint,
            lastCacheDir,
        )
        sessionHandle = handle
        if (handle != 0L) {
            nativeSetAdBlockEnabled(handle, adBlockEnabled)
        }
        handle != 0L
    }

    fun reconfigureSearchEndpoint(newEndpoint: String, currentUrl: String? = null): Boolean =
        synchronized(sessionLock) {
            lastSearchEndpoint = newEndpoint
            if (!isNativeLoaded || lastWidth <= 0 || lastHeight <= 0) return false
            val recreated = createSession(
                width = lastWidth,
                height = lastHeight,
                dpr = lastDpr,
                searchEndpoint = newEndpoint,
                cacheDir = lastCacheDir,
                adBlockEnabled = lastAdBlockEnabled,
            )
            if (recreated && !currentUrl.isNullOrBlank()) {
                nativeNavigate(sessionHandle, currentUrl)
            }
            recreated
        }

    fun destroy() = synchronized(sessionLock) {
        if (isNativeLoaded && sessionHandle != 0L) {
            nativeDestroySession(sessionHandle)
        }
        sessionHandle = 0L
    }

    fun navigate(input: String): NavigationResult = synchronized(sessionLock) {
        val handle = sessionHandle
        if (!isNativeLoaded || handle == 0L) {
            return NavigationResult(
                ok = false,
                url = input,
                title = "Kestrel Native Engine Offline",
                action = "error",
                error = nativeLoadError ?: "Session not initialized",
            )
        }
        NavigationResult.parse(nativeNavigate(handle, input))
    }

    fun resize(width: Int, height: Int, dpr: Float) = synchronized(sessionLock) {
        val safeW = width.coerceAtLeast(1)
        val safeH = height.coerceAtLeast(1)
        val safeDpr = dpr.coerceAtLeast(0.5f)
        lastWidth = safeW
        lastHeight = safeH
        lastDpr = safeDpr
        val handle = sessionHandle
        if (isNativeLoaded && handle != 0L) {
            nativeResize(handle, safeW, safeH, safeDpr)
        }
    }

    fun scroll(deltaX: Float, deltaY: Float) = synchronized(sessionLock) {
        val handle = sessionHandle
        if (isNativeLoaded && handle != 0L) {
            nativeScroll(handle, deltaX, deltaY)
        }
    }

    fun tap(x: Float, y: Float): NavigationResult = synchronized(sessionLock) {
        val handle = sessionHandle
        if (!isNativeLoaded || handle == 0L) {
            return NavigationResult(ok = false, action = "none")
        }
        NavigationResult.parse(nativeTap(handle, x, y))
    }

    fun back(): Boolean = synchronized(sessionLock) {
        val handle = sessionHandle
        isNativeLoaded && handle != 0L && nativeBack(handle)
    }

    fun forward(): Boolean = synchronized(sessionLock) {
        val handle = sessionHandle
        isNativeLoaded && handle != 0L && nativeForward(handle)
    }

    fun reload(): NavigationResult = synchronized(sessionLock) {
        val handle = sessionHandle
        if (!isNativeLoaded || handle == 0L) {
            return NavigationResult(ok = false, action = "error", error = nativeLoadError)
        }
        NavigationResult.parse(nativeReload(handle))
    }

    fun renderRgba(): ByteArray = synchronized(sessionLock) {
        val handle = sessionHandle
        if (!isNativeLoaded || handle == 0L) return ByteArray(0)
        nativeRenderRgba(handle)
    }

    fun getMetrics(): EngineMetricsSnapshot = synchronized(sessionLock) {
        val handle = sessionHandle
        if (!isNativeLoaded || handle == 0L) return EngineMetricsSnapshot()
        EngineMetricsSnapshot.parse(nativeGetMetricsJson(handle))
    }

    fun newTab(): Int = synchronized(sessionLock) {
        val handle = sessionHandle
        if (!isNativeLoaded || handle == 0L) return -1
        nativeNewTab(handle)
    }

    fun switchTab(tabId: Int): Boolean = synchronized(sessionLock) {
        val handle = sessionHandle
        isNativeLoaded && handle != 0L && nativeSwitchTab(handle, tabId)
    }

    fun closeTab(tabId: Int): Boolean = synchronized(sessionLock) {
        val handle = sessionHandle
        isNativeLoaded && handle != 0L && nativeCloseTab(handle, tabId)
    }

    fun listTabs(): List<TabInfo> = synchronized(sessionLock) {
        val handle = sessionHandle
        if (!isNativeLoaded || handle == 0L) return emptyList()
        TabInfo.parseList(nativeListTabsJson(handle))
    }

    fun setAdBlockEnabled(enabled: Boolean) = synchronized(sessionLock) {
        lastAdBlockEnabled = enabled
        val handle = sessionHandle
        if (isNativeLoaded && handle != 0L) {
            nativeSetAdBlockEnabled(handle, enabled)
        }
    }

    companion object {
        private const val TAG = "KestrelEngine"
        private const val NATIVE_LIB_NAME = "kestrel_android"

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
                Log.w(TAG, "Native Rust engine library not loaded: ${nativeLoadError}")
            }
        }
    }
}
