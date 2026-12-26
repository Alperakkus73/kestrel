package dev.kestrel.browser

import android.annotation.SuppressLint
import android.app.Activity
import android.app.DownloadManager
import android.content.ActivityNotFoundException
import android.content.Context
import android.content.Intent
import android.content.pm.ActivityInfo
import android.graphics.Bitmap
import android.net.Uri
import android.os.Bundle
import android.os.Environment
import android.os.Handler
import android.os.Looper
import android.os.Message
import android.util.Log
import android.view.View
import android.view.ViewGroup
import android.view.WindowManager
import android.webkit.CookieManager
import android.webkit.URLUtil
import android.webkit.ValueCallback
import android.webkit.WebChromeClient
import android.webkit.WebResourceError
import android.webkit.WebResourceRequest
import android.webkit.WebResourceResponse
import android.webkit.WebSettings
import android.webkit.WebView
import android.webkit.WebViewClient
import android.widget.FrameLayout
import android.widget.Toast
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.WindowInsetsControllerCompat
import androidx.webkit.WebSettingsCompat
import androidx.webkit.WebViewFeature
import org.json.JSONObject
import java.io.ByteArrayInputStream
import java.util.concurrent.ExecutorService
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger

/**
 * Strictly lazy single-WebView Full-Web engine guarded on EVERY request by Kestrel's `<1 µs`
 * native Rust AdBlock Shield and Cosmetic CSS injector.
 *
 * KEY CAPABILITIES:
 * - Zero initialization until the first real `http://` or `https://` load (0 MB RAM on Start Page).
 * - First-class YouTube, Reddit, X, GitHub, OAuth, and Cloudflare compatibility via a clean
 *   Chrome-compatible Mobile UA (strips `; wv)` and `Version/4.0 `) + Desktop Linux Chrome UA toggle.
 * - `shouldInterceptRequest` invokes `engine.shouldBlockRequest(...)` on WebView's IO threads and
 *   returns an instant HTTP 204 empty `WebResourceResponse` for blocked ads/trackers.
 * - Injects Rust Cosmetic CSS (`nativeGetCosmeticCss`) on `onPageCommitVisible` & `onPageFinished`.
 * - Fullscreen HTML5 video (`onShowCustomView` / `onHideCustomView`), file uploads
 *   (`onShowFileChooser`), and Android `DownloadManager` downloads.
 * - Clean `saveState(Bundle)` + `destroyWebView()` lifecycle for aggressive tab hibernation.
 */
class FullWebEngineController(
    private val activity: Activity,
    private val webViewContainer: FrameLayout,
    private val fullscreenContainer: FrameLayout,
    private val engine: KestrelEngine,
    private val engineExecutor: ExecutorService,
    private val listener: Listener,
) {

    interface Listener {
        fun onPageStarted(url: String)
        fun onPageFinished(url: String, title: String, canGoBack: Boolean, canGoForward: Boolean)
        fun onTitleUpdated(title: String)
        fun onProgressChanged(progress: Int)
        fun onBlockedCountChanged(pageBlockedCount: Int)
        fun onOpenNewTabRequested(url: String)
        fun onFileChooserRequested(intent: Intent, callback: ValueCallback<Array<Uri>>)
        fun onKestrelSearchFallbackNeeded(failedUrl: String)
        fun onFullscreenStateChanged(isFullscreen: Boolean)
    }

    private val mainHandler = Handler(Looper.getMainLooper())

    private var webView: WebView? = null
    private var desktopMode: Boolean = false
    private var adBlockEnabled: Boolean = true

    @Volatile
    private var currentMainFrameUrl: String = ""

    private val pageBlockedCount = AtomicInteger(0)
    private val blockedNotifyPending = AtomicBoolean(false)

    // Lazily resolved User-Agents (never queried at startup so WebView isn't woken early)
    private var cachedMobileUa: String? = null
    private var cachedDesktopUa: String? = null

    // Fullscreen video state (YouTube / Reddit)
    private var fullscreenView: View? = null
    private var fullscreenCallback: WebChromeClient.CustomViewCallback? = null

    val hasLiveWebView: Boolean
        get() = webView != null

    val isFullscreenVideoActive: Boolean
        get() = fullscreenView != null

    val currentUrl: String
        get() = webView?.url ?: currentMainFrameUrl

    fun setAdBlockEnabled(enabled: Boolean) {
        adBlockEnabled = enabled
    }

    fun setDesktopMode(enabled: Boolean, reloadIfLive: Boolean = false) {
        val changed = desktopMode != enabled
        desktopMode = enabled
        val wv = webView ?: return
        applyUserAgent(wv, enabled)
        if (changed && reloadIfLive) {
            val url = wv.url
            if (!url.isNullOrBlank()) {
                wv.loadUrl(url)
            }
        }
    }

    /**
     * Loads a URL in the lazily created single WebView.
     */
    fun loadUrl(url: String, desktop: Boolean = desktopMode) {
        desktopMode = desktop
        pageBlockedCount.set(0)
        currentMainFrameUrl = url
        val wv = ensureWebView()
        applyUserAgent(wv, desktopMode)
        wv.loadUrl(url)
    }

    /**
     * Restores a hibernated tab from its saved `Bundle`, falling back cleanly to `loadUrl`
     * if the bundle is null or WebView cannot reconstruct a back/forward entry.
     */
    fun restoreOrLoad(savedState: Bundle?, fallbackUrl: String, desktop: Boolean) {
        desktopMode = desktop
        pageBlockedCount.set(0)
        currentMainFrameUrl = fallbackUrl
        val wv = ensureWebView()
        applyUserAgent(wv, desktopMode)
        val restored = if (savedState != null && !savedState.isEmpty) {
            wv.restoreState(savedState) != null
        } else {
            false
        }
        if (!restored && fallbackUrl.isNotBlank()) {
            wv.loadUrl(fallbackUrl)
        }
    }

    /**
     * Serializes the live WebView's back/forward state into a lightweight `Bundle` for tab hibernation.
     */
    fun saveState(): Bundle? {
        val wv = webView ?: return null
        val bundle = Bundle()
        val list = wv.saveState(bundle)
        return if (list != null && !bundle.isEmpty) bundle else null
    }

    fun canGoBack(): Boolean = webView?.canGoBack() == true

    fun canGoForward(): Boolean = webView?.canGoForward() == true

    fun goBack(): Boolean {
        val wv = webView ?: return false
        if (wv.canGoBack()) {
            wv.goBack()
            return true
        }
        return false
    }

    fun goForward(): Boolean {
        val wv = webView ?: return false
        if (wv.canGoForward()) {
            wv.goForward()
            return true
        }
        return false
    }

    fun reload() {
        pageBlockedCount.set(0)
        webView?.reload()
    }

    fun isAtScrollTop(): Boolean {
        val wv = webView ?: return true
        return wv.scrollY <= 0
    }

    fun onPause() {
        webView?.onPause()
    }

    fun onResume() {
        webView?.onResume()
    }

    /**
     * Clears WebView's in-memory RAM cache without touching disk cookies/history.
     */
    fun clearRamCache() {
        webView?.clearCache(false)
    }

    /**
     * Exits HTML5 fullscreen video cleanly (e.g., when user presses hardware Back).
     */
    fun exitFullscreen(): Boolean {
        if (fullscreenView == null) return false
        hideCustomViewInternal()
        return true
    }

    /**
     * Completely detaches and destroys the single live `WebView`, reclaiming renderer & DOM memory.
     */
    fun destroyWebView() {
        if (fullscreenView != null) {
            hideCustomViewInternal()
        }
        val wv = webView ?: return
        webView = null
        currentMainFrameUrl = ""
        pageBlockedCount.set(0)
        try {
            wv.stopLoading()
            wv.onPause()
            wv.webChromeClient = null
            wv.webViewClient = WebViewClient()
            wv.setDownloadListener(null)
            (wv.parent as? ViewGroup)?.removeView(wv)
            wv.clearHistory()
            wv.clearCache(false)
            wv.loadUrl("about:blank")
            wv.removeAllViews()
            wv.destroy()
        } catch (e: Exception) {
            Log.w(TAG, "WebView destroy warning: ${e.message}")
        }
    }

    // -------------------------------------------------------------------------
    // Strict Lazy Single-WebView Initialization
    // -------------------------------------------------------------------------

    @SuppressLint("SetJavaScriptEnabled")
    private fun ensureWebView(): WebView {
        webView?.let { return it }

        val wv = WebView(activity).apply {
            layoutParams = FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.MATCH_PARENT,
            )
            overScrollMode = View.OVER_SCROLL_NEVER
            setBackgroundColor(android.graphics.Color.parseColor("#0B1120"))
        }

        configureWebSettings(wv)
        configureCookies(wv)
        wv.webViewClient = createWebViewClient()
        wv.webChromeClient = createWebChromeClient()
        wv.setDownloadListener { url, userAgent, contentDisposition, mimeType, _ ->
            handleDownload(url, userAgent, contentDisposition, mimeType)
        }

        webViewContainer.removeAllViews()
        webViewContainer.addView(wv)
        webView = wv
        return wv
    }

    @SuppressLint("SetJavaScriptEnabled")
    private fun configureWebSettings(wv: WebView) {
        val settings = wv.settings
        settings.javaScriptEnabled = true
        settings.domStorageEnabled = true
        @Suppress("DEPRECATION")
        settings.databaseEnabled = true
        settings.mediaPlaybackRequiresUserGesture = false
        settings.useWideViewPort = true
        settings.loadWithOverviewMode = true
        settings.builtInZoomControls = true
        settings.displayZoomControls = false
        settings.mixedContentMode = WebSettings.MIXED_CONTENT_COMPATIBILITY_MODE
        settings.setSupportMultipleWindows(true)
        settings.javaScriptCanOpenWindowsAutomatically = true
        settings.allowFileAccess = false
        settings.allowContentAccess = true
        settings.cacheMode = WebSettings.LOAD_DEFAULT

        if (WebViewFeature.isFeatureSupported(WebViewFeature.ALGORITHMIC_DARKENING)) {
            WebSettingsCompat.setAlgorithmicDarkeningAllowed(settings, true)
        }

        applyUserAgent(wv, desktopMode)
    }

    private fun configureCookies(wv: WebView) {
        try {
            val cookieManager = CookieManager.getInstance()
            cookieManager.setAcceptCookie(true)
            // First-party cookies allowed for logins (YouTube/Reddit/GitHub); 3P cookies blocked by default
            cookieManager.setAcceptThirdPartyCookies(wv, false)
        } catch (e: Exception) {
            Log.w(TAG, "CookieManager configuration skipped: ${e.message}")
        }
    }

    private fun applyUserAgent(wv: WebView, desktop: Boolean) {
        if (cachedMobileUa == null || cachedDesktopUa == null) {
            val rawUa = try {
                WebSettings.getDefaultUserAgent(activity)
            } catch (_: Exception) {
                FALLBACK_MOBILE_UA
            }
            // Strip "; wv)" and "Version/4.0 " so YouTube, Reddit, Google OAuth & Cloudflare
            // treat Kestrel as genuine Chrome Mobile rather than an embedded WebView.
            cachedMobileUa = rawUa
                .replace("; wv)", ")")
                .replace("Version/4.0 ", "")
                .replace(Regex("\\s{2,}"), " ")
                .trim()

            val chromeToken = CHROME_VERSION_REGEX.find(rawUa)?.value ?: "Chrome/131.0.0.0"
            cachedDesktopUa =
                "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) $chromeToken Safari/537.36"
        }

        wv.settings.userAgentString = if (desktop) cachedDesktopUa else cachedMobileUa
        wv.settings.useWideViewPort = true
        wv.settings.loadWithOverviewMode = true
    }

    // -------------------------------------------------------------------------
    // WebViewClient — Hot-Path Rust Shield + Cosmetic CSS + Intent Handling
    // -------------------------------------------------------------------------

    private fun createWebViewClient(): WebViewClient = object : WebViewClient() {

        override fun shouldOverrideUrlLoading(
            view: WebView,
            request: WebResourceRequest,
        ): Boolean {
            val uri = request.url ?: return false
            val scheme = uri.scheme?.lowercase().orEmpty()
            if (scheme == "http" || scheme == "https") {
                if (request.isForMainFrame) {
                    currentMainFrameUrl = uri.toString()
                }
                return false
            }
            return handleExternalScheme(uri)
        }

        override fun shouldInterceptRequest(
            view: WebView,
            request: WebResourceRequest,
        ): WebResourceResponse? {
            if (!adBlockEnabled) return null
            val uri = request.url ?: return null
            val scheme = uri.scheme?.lowercase() ?: return null
            if (scheme != "http" && scheme != "https") return null

            val reqUrl = uri.toString()
            val resourceType = inferResourceType(request, uri)
            val pageUrl = currentMainFrameUrl
            val category = engine.shouldBlockRequest(reqUrl, pageUrl, resourceType)
            if (category > 0) {
                val totalBlockedOnPage = pageBlockedCount.incrementAndGet()
                notifyBlockedThrottled(totalBlockedOnPage)
                return WebResourceResponse(
                    "text/plain",
                    "utf-8",
                    204,
                    "Blocked by Kestrel",
                    emptyMap(),
                    ByteArrayInputStream(EMPTY_BYTES),
                )
            }
            return null
        }

        override fun onPageStarted(view: WebView, url: String?, favicon: Bitmap?) {
            val safeUrl = url.orEmpty()
            if (safeUrl.startsWith("http://") || safeUrl.startsWith("https://")) {
                currentMainFrameUrl = safeUrl
                pageBlockedCount.set(0)
            }
            listener.onPageStarted(safeUrl)
        }

        override fun onPageCommitVisible(view: WebView, url: String?) {
            val safeUrl = url.orEmpty()
            if (safeUrl.startsWith("http://") || safeUrl.startsWith("https://")) {
                injectCosmeticCssAsync(view, safeUrl)
            }
        }

        override fun onPageFinished(view: WebView, url: String?) {
            val safeUrl = url.orEmpty()
            val safeTitle = view.title.orEmpty().ifBlank { safeUrl }
            if (safeUrl.startsWith("http://") || safeUrl.startsWith("https://")) {
                currentMainFrameUrl = safeUrl
                injectCosmeticCssAsync(view, safeUrl)
                engineExecutor.execute {
                    engine.recordVisit(safeUrl, safeTitle)
                }
            }
            listener.onPageFinished(
                url = safeUrl,
                title = safeTitle,
                canGoBack = view.canGoBack(),
                canGoForward = view.canGoForward(),
            )
        }

        override fun onReceivedError(
            view: WebView,
            request: WebResourceRequest,
            error: WebResourceError,
        ) {
            if (request.isForMainFrame) {
                val failedUrl = request.url?.toString().orEmpty()
                if (failedUrl.isNotBlank()) {
                    listener.onKestrelSearchFallbackNeeded(failedUrl)
                }
            }
        }
    }

    // -------------------------------------------------------------------------
    // WebChromeClient — Progress, Fullscreen Video, File Upload, Popups
    // -------------------------------------------------------------------------

    private fun createWebChromeClient(): WebChromeClient = object : WebChromeClient() {

        override fun onProgressChanged(view: WebView?, newProgress: Int) {
            listener.onProgressChanged(newProgress)
        }

        override fun onReceivedTitle(view: WebView?, title: String?) {
            if (!title.isNullOrBlank()) {
                listener.onTitleUpdated(title)
            }
        }

        override fun onShowCustomView(view: View?, callback: CustomViewCallback?) {
            if (view == null) {
                callback?.onCustomViewHidden()
                return
            }
            if (fullscreenView != null) {
                hideCustomViewInternal()
            }
            fullscreenView = view
            fullscreenCallback = callback

            fullscreenContainer.removeAllViews()
            fullscreenContainer.addView(
                view,
                FrameLayout.LayoutParams(
                    ViewGroup.LayoutParams.MATCH_PARENT,
                    ViewGroup.LayoutParams.MATCH_PARENT,
                ),
            )
            fullscreenContainer.visibility = View.VISIBLE
            activity.window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
            activity.requestedOrientation = ActivityInfo.SCREEN_ORIENTATION_SENSOR_LANDSCAPE

            val controller = WindowCompat.getInsetsController(activity.window, activity.window.decorView)
            controller.systemBarsBehavior =
                WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
            controller.hide(WindowInsetsCompat.Type.systemBars())

            listener.onFullscreenStateChanged(true)
        }

        override fun onHideCustomView() {
            hideCustomViewInternal()
        }

        override fun onShowFileChooser(
            webView: WebView?,
            filePathCallback: ValueCallback<Array<Uri>>?,
            fileChooserParams: FileChooserParams?,
        ): Boolean {
            if (filePathCallback == null || fileChooserParams == null) return false
            val intent = try {
                fileChooserParams.createIntent().apply {
                    if (fileChooserParams.mode == FileChooserParams.MODE_OPEN_MULTIPLE) {
                        putExtra(Intent.EXTRA_ALLOW_MULTIPLE, true)
                    }
                }
            } catch (_: Exception) {
                Intent(Intent.ACTION_GET_CONTENT).apply {
                    addCategory(Intent.CATEGORY_OPENABLE)
                    type = "*/*"
                    if (fileChooserParams.mode == FileChooserParams.MODE_OPEN_MULTIPLE) {
                        putExtra(Intent.EXTRA_ALLOW_MULTIPLE, true)
                    }
                }
            }
            listener.onFileChooserRequested(intent, filePathCallback)
            return true
        }

        override fun onCreateWindow(
            view: WebView?,
            isDialog: Boolean,
            isUserGesture: Boolean,
            resultMsg: Message?,
        ): Boolean {
            val transport = resultMsg?.obj as? WebView.WebViewTransport ?: return false
            // Ephemeral transport WebView captures the popup target URL, opens it cleanly,
            // and destroys itself immediately so we never violate the max-1-WebView invariant.
            val tempWebView = WebView(activity)
            tempWebView.webViewClient = object : WebViewClient() {
                override fun shouldOverrideUrlLoading(
                    popupView: WebView,
                    request: WebResourceRequest,
                ): Boolean {
                    val targetUrl = request.url?.toString()
                    if (!targetUrl.isNullOrBlank() &&
                        (targetUrl.startsWith("http://") || targetUrl.startsWith("https://"))
                    ) {
                        listener.onOpenNewTabRequested(targetUrl)
                    }
                    popupView.destroy()
                    return true
                }
            }
            transport.webView = tempWebView
            resultMsg.sendToTarget()
            return true
        }
    }

    private fun hideCustomViewInternal() {
        val view = fullscreenView ?: return
        fullscreenContainer.removeView(view)
        fullscreenContainer.visibility = View.GONE
        fullscreenView = null

        val cb = fullscreenCallback
        fullscreenCallback = null
        cb?.onCustomViewHidden()

        activity.window.clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        activity.requestedOrientation = ActivityInfo.SCREEN_ORIENTATION_UNSPECIFIED

        val controller = WindowCompat.getInsetsController(activity.window, activity.window.decorView)
        controller.show(WindowInsetsCompat.Type.systemBars())

        listener.onFullscreenStateChanged(false)
    }

    private fun injectCosmeticCssAsync(targetView: WebView, pageUrl: String) {
        if (!adBlockEnabled) return
        engineExecutor.execute {
            val css = engine.getCosmeticCss(pageUrl)
            if (css.isBlank()) return@execute
            val quotedCss = JSONObject.quote(css)
            val script =
                "(function(){var i='kestrel-cosmetic',c=$quotedCss,e=document.getElementById(i);" +
                    "if(!e){e=document.createElement('style');e.id=i;" +
                    "(document.head||document.documentElement).appendChild(e);}" +
                    "if(e.textContent!==c){e.textContent=c;}})();"
            mainHandler.post {
                if (webView === targetView) {
                    targetView.evaluateJavascript(script, null)
                }
            }
        }
    }

    private fun notifyBlockedThrottled(latestCount: Int) {
        if (blockedNotifyPending.compareAndSet(false, true)) {
            mainHandler.postDelayed(
                {
                    blockedNotifyPending.set(false)
                    listener.onBlockedCountChanged(pageBlockedCount.get().coerceAtLeast(latestCount))
                },
                180L,
            )
        }
    }

    private fun handleExternalScheme(uri: Uri): Boolean {
        val raw = uri.toString()
        if (raw.startsWith("intent://", ignoreCase = true)) {
            return try {
                val parsed = Intent.parseUri(raw, Intent.URI_INTENT_SCHEME)
                val fallbackUrl = parsed.getStringExtra("browser_fallback_url")
                if (!fallbackUrl.isNullOrBlank() &&
                    (fallbackUrl.startsWith("http://") || fallbackUrl.startsWith("https://"))
                ) {
                    loadUrl(fallbackUrl)
                    return true
                }
                activity.startActivity(parsed)
                true
            } catch (_: Exception) {
                true
            }
        }
        if (raw.startsWith("mailto:", ignoreCase = true) ||
            raw.startsWith("tel:", ignoreCase = true) ||
            raw.startsWith("sms:", ignoreCase = true)
        ) {
            return try {
                activity.startActivity(Intent(Intent.ACTION_VIEW, uri))
                true
            } catch (_: ActivityNotFoundException) {
                true
            }
        }
        return false
    }

    private fun handleDownload(
        url: String,
        userAgent: String?,
        contentDisposition: String?,
        mimeType: String?,
    ) {
        try {
            val uri = Uri.parse(url)
            val fileName = URLUtil.guessFileName(url, contentDisposition, mimeType)
            val request = DownloadManager.Request(uri).apply {
                setMimeType(mimeType)
                val cookies = CookieManager.getInstance().getCookie(url)
                if (!cookies.isNullOrBlank()) {
                    addRequestHeader("Cookie", cookies)
                }
                if (!userAgent.isNullOrBlank()) {
                    addRequestHeader("User-Agent", userAgent)
                }
                setTitle(fileName)
                setDescription("Downloading via Kestrel")
                setNotificationVisibility(DownloadManager.Request.VISIBILITY_VISIBLE_NOTIFY_COMPLETED)
                setDestinationInExternalPublicDir(Environment.DIRECTORY_DOWNLOADS, fileName)
            }
            val dm = activity.getSystemService(Context.DOWNLOAD_SERVICE) as? DownloadManager
            dm?.enqueue(request)
            Toast.makeText(activity, "Downloading $fileName", Toast.LENGTH_SHORT).show()
        } catch (e: Exception) {
            Toast.makeText(activity, "Download failed: ${e.message}", Toast.LENGTH_SHORT).show()
        }
    }

    /**
     * Zero-regex hot-path resource type classifier matching Rust `nativeShouldBlockRequest`:
     * 0=Document, 1=Script, 2=Stylesheet, 3=Image, 4=Font, 5=Xhr/Fetch, 6=Media, 7=Other.
     */
    private fun inferResourceType(request: WebResourceRequest, uri: Uri): Int {
        if (request.isForMainFrame) return KestrelEngine.RESOURCE_DOCUMENT

        val headers = request.requestHeaders
        val secDest = headers["Sec-Fetch-Dest"] ?: headers["sec-fetch-dest"]
        if (secDest != null) {
            when (secDest.lowercase()) {
                "document", "iframe", "frame", "fencedframe" -> return KestrelEngine.RESOURCE_DOCUMENT
                "script", "worker", "sharedworker", "serviceworker" -> return KestrelEngine.RESOURCE_SCRIPT
                "style" -> return KestrelEngine.RESOURCE_STYLESHEET
                "image" -> return KestrelEngine.RESOURCE_IMAGE
                "font" -> return KestrelEngine.RESOURCE_FONT
                "empty" -> return KestrelEngine.RESOURCE_XHR
                "audio", "video", "track" -> return KestrelEngine.RESOURCE_MEDIA
            }
        }

        val path = uri.encodedPath?.lowercase().orEmpty()
        if (path.endsWith(".js") || path.endsWith(".mjs") || path.endsWith(".cjs")) {
            return KestrelEngine.RESOURCE_SCRIPT
        }
        if (path.endsWith(".css")) {
            return KestrelEngine.RESOURCE_STYLESHEET
        }
        if (path.endsWith(".png") || path.endsWith(".jpg") || path.endsWith(".jpeg") ||
            path.endsWith(".webp") || path.endsWith(".gif") || path.endsWith(".svg") ||
            path.endsWith(".ico") || path.endsWith(".avif")
        ) {
            return KestrelEngine.RESOURCE_IMAGE
        }
        if (path.endsWith(".woff2") || path.endsWith(".woff") || path.endsWith(".ttf") ||
            path.endsWith(".otf") || path.endsWith(".eot")
        ) {
            return KestrelEngine.RESOURCE_FONT
        }
        if (path.endsWith(".mp4") || path.endsWith(".webm") || path.endsWith(".m3u8") ||
            path.endsWith(".mpd") || path.endsWith(".ts") || path.endsWith(".m4s") ||
            path.endsWith(".mp3") || path.endsWith(".m4a") || path.endsWith(".ogg")
        ) {
            return KestrelEngine.RESOURCE_MEDIA
        }

        val accept = (headers["Accept"] ?: headers["accept"])?.lowercase().orEmpty()
        return when {
            accept.startsWith("image/") -> KestrelEngine.RESOURCE_IMAGE
            accept.contains("text/css") -> KestrelEngine.RESOURCE_STYLESHEET
            accept.contains("javascript") -> KestrelEngine.RESOURCE_SCRIPT
            accept.contains("font/") -> KestrelEngine.RESOURCE_FONT
            accept.startsWith("video/") || accept.startsWith("audio/") -> KestrelEngine.RESOURCE_MEDIA
            accept.contains("application/json") || headers.containsKey("X-Requested-With") ->
                KestrelEngine.RESOURCE_XHR
            accept.startsWith("text/html") -> KestrelEngine.RESOURCE_DOCUMENT
            else -> KestrelEngine.RESOURCE_OTHER
        }
    }

    companion object {
        private const val TAG = "FullWebEngine"
        private val EMPTY_BYTES = ByteArray(0)
        private val CHROME_VERSION_REGEX = Regex("Chrome/[\\d.]+")
        private const val FALLBACK_MOBILE_UA =
            "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Mobile Safari/537.36"
    }
}
