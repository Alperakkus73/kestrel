package dev.kestrel.browser

import android.app.Application
import android.content.ComponentCallbacks2
import java.lang.ref.WeakReference
import java.util.concurrent.CopyOnWriteArrayList

/**
 * Ultra-lean Application entry point for Kestrel Hybrid Browser.
 *
 * CRITICAL MEMORY INVARIANT:
 * - Never touch `WebView`, `CookieManager`, or `Bitmap` inside `onCreate()`, so cold launch
 *   to the native Start Page stays under ~60-80 MB RSS with 0 Chromium processes loaded.
 * - Forwards OS `onTrimMemory` and `onLowMemory` signals to active browser controllers so Rust
 *   caches, Lite DirectByteBuffers, and background WebView memory are reclaimed immediately.
 */
class KestrelApplication : Application() {

    fun interface MemoryTrimListener {
        fun onAppTrimMemory(level: Int)
    }

    private val trimListeners = CopyOnWriteArrayList<WeakReference<MemoryTrimListener>>()

    fun registerMemoryTrimListener(listener: MemoryTrimListener) {
        pruneDeadListeners()
        if (trimListeners.none { it.get() === listener }) {
            trimListeners.add(WeakReference(listener))
        }
    }

    fun unregisterMemoryTrimListener(listener: MemoryTrimListener) {
        trimListeners.removeAll { ref ->
            val target = ref.get()
            target == null || target === listener
        }
    }

    override fun onTrimMemory(level: Int) {
        super.onTrimMemory(level)
        dispatchTrim(level)
    }

    @Deprecated("Deprecated in Java")
    override fun onLowMemory() {
        @Suppress("DEPRECATION")
        super.onLowMemory()
        dispatchTrim(ComponentCallbacks2.TRIM_MEMORY_BACKGROUND)
    }

    private fun dispatchTrim(level: Int) {
        var needsPrune = false
        for (ref in trimListeners) {
            val listener = ref.get()
            if (listener != null) {
                listener.onAppTrimMemory(level)
            } else {
                needsPrune = true
            }
        }
        if (needsPrune) {
            pruneDeadListeners()
        }
    }

    private fun pruneDeadListeners() {
        trimListeners.removeAll { it.get() == null }
    }
}
