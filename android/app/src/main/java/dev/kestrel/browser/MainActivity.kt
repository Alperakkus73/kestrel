package dev.kestrel.browser

import android.app.Activity
import android.content.ComponentCallbacks2
import android.content.Context
import android.content.Intent
import android.content.res.ColorStateList
import android.graphics.Color
import android.net.Uri
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.text.Editable
import android.text.TextWatcher
import android.view.Gravity
import android.view.KeyEvent
import android.view.LayoutInflater
import android.view.View
import android.view.ViewGroup
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputMethodManager
import android.webkit.ValueCallback
import android.widget.EditText
import android.widget.FrameLayout
import android.widget.MediaController
import android.widget.ProgressBar
import android.widget.Toast
import android.widget.VideoView
import androidx.activity.OnBackPressedCallback
import androidx.activity.result.contract.ActivityResultContracts
import androidx.appcompat.app.AppCompatActivity
import androidx.core.content.ContextCompat
import androidx.core.view.ViewCompat
import androidx.core.view.WindowInsetsCompat
import androidx.recyclerview.widget.LinearLayoutManager
import androidx.recyclerview.widget.RecyclerView
import com.google.android.material.dialog.MaterialAlertDialogBuilder
import dev.kestrel.browser.databinding.ActivityMainBinding
import dev.kestrel.browser.databinding.ItemAutocompleteBinding
import java.util.Locale
import java.util.concurrent.ExecutorService
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicBoolean
import kotlin.math.max
import kotlin.math.min
import kotlin.math.roundToInt

/**
 * Hybrid Dual-Engine Ultra-Low-RAM Android Browser Activity:
 *
 * 1. **Zero-Bloat Native Start Page (Idle)**: 0 WebViews, 0 Framebuffer Bitmaps, 0 DirectByteBuffers.
 * 2. **Full-Web Mode (`Web+Shield`, default for real websites)**: Strictly lazy single System WebView
 *    guarded on EVERY request by native Rust `<1 µs` AdBlock Shield + Cosmetic CSS + tracking param
 *    stripping + aggressive Tab Hibernation (`saveState` Bundle + `destroy()` -> max 1 live WebView).
 * 3. **Ultra-Lite Pure-Rust Mode (`Lite Rust` toggle per tab)**: Zero-WebView `kestrel-engine` +
 *    `tiny-skia` rendered into a SINGLE reusable DirectByteBuffer at capped DPR `<= 1.5f`, freed
 *    immediately on mode switch or return to Start Page.
 */
class MainActivity :
    AppCompatActivity(),
    BrowserCanvasView.InteractionListener,
    FullWebEngineController.Listener,
    KestrelApplication.MemoryTrimListener {

    private lateinit var binding: ActivityMainBinding
    private val engine = KestrelEngine()
    private val tabManager = TabHibernationManager()
    private lateinit var fullWebController: FullWebEngineController

    // Dedicated single-threaded engine dispatcher for session init, Lite mode, and Rust metadata
    private val engineExecutor: ExecutorService = Executors.newSingleThreadExecutor { runnable ->
        Thread(runnable, "KestrelEngineThread").apply { isDaemon = true }
    }

    private val mainHandler = Handler(Looper.getMainLooper())

    // Scroll coalescing for Lite mode
    private val scrollLock = Any()
    private var pendingScrollDx: Float = 0f
    private var pendingScrollDy: Float = 0f
    private val scrollFlushScheduled = AtomicBoolean(false)

    // Autocomplete state
    private val autocompleteAdapter = AutocompleteAdapter { suggestion ->
        hideAutocomplete()
        hideKeyboardAndClearOmniboxFocus()
        navigateOmnibox(suggestion.url)
    }
    private var autocompleteRunnable: Runnable? = null

    // File upload callback for WebView `<input type="file">`
    private var pendingFileCallback: ValueCallback<Array<Uri>>? = null
    private val fileChooserLauncher = registerForActivityResult(
        ActivityResultContracts.StartActivityForResult(),
    ) { result ->
        val callback = pendingFileCallback
        pendingFileCallback = null
        if (callback == null) return@registerForActivityResult

        val uris = extractFileChooserUris(result.resultCode, result.data)
        callback.onReceiveValue(uris)
    }

    // Persisted user preferences
    private var searchProvider: SearchProvider = SearchProvider.DUCKDUCKGO
    private var searchEndpoint: String = BuildConfig.DEFAULT_SEARCH_ENDPOINT
    private var adBlockEnabled: Boolean = true
    private var hudVisible: Boolean = false
    private var defaultLiteMode: Boolean = false

    // Live telemetry & fallback tracking
    private var lastFps: Int = 60
    private var totalStrippedTrackers: Int = 0
    private var lastSearchQueryForFallback: String? = null
    private var lastKestrelSearchUrl: String? = null
    private var lastTelemetry: TelemetrySnapshot = TelemetrySnapshot()
    @Volatile
    private var sessionReady: Boolean = false
    private var activeTabHibernatedOnBackground: Boolean = false
    private var isDestroyedFlag: Boolean = false

    private val telemetryTicker = object : Runnable {
        override fun run() {
            if (isDestroyedFlag) return
            refreshTelemetryAsync()
            mainHandler.postDelayed(this, TELEMETRY_POLL_INTERVAL_MS)
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        binding = ActivityMainBinding.inflate(layoutInflater)
        setContentView(binding.root)

        loadPreferences()
        tabManager.activeTab().liteMode = defaultLiteMode
        (application as? KestrelApplication)?.registerMemoryTrimListener(this)

        fullWebController = FullWebEngineController(
            activity = this,
            webViewContainer = binding.webViewContainer,
            fullscreenContainer = binding.fullscreenContainer,
            engine = engine,
            engineExecutor = engineExecutor,
            listener = this,
        )
        fullWebController.setAdBlockEnabled(adBlockEnabled)

        applyWindowInsets()
        setupSwipeRefresh()
        setupAutocomplete()
        bindStartPageCards()
        bindControls()
        registerBackNavigation()

        binding.browserCanvas.interactionListener = this

        // Start cleanly in zero-WebView, zero-Bitmap Start Page state
        applyHudVisibility()
        applyAdShieldUi(blockedCount = 0)
        syncChromeForActiveTab()
        updateStartPageModeButtons()

        // Initialize lazy Rust session (<2 MiB, zero FontEngine / Pixmap / WebView!)
        initRustSessionAsync(extractIntentUrl(intent))
    }

    override fun onResume() {
        super.onResume()
        if (activeTabHibernatedOnBackground) {
            activeTabHibernatedOnBackground = false
            val active = tabManager.activeTab()
            if (!active.isStartPage) {
                renderActiveTab()
            }
        } else {
            fullWebController.onResume()
        }
        mainHandler.removeCallbacks(telemetryTicker)
        mainHandler.post(telemetryTicker)
    }

    override fun onPause() {
        mainHandler.removeCallbacks(telemetryTicker)
        fullWebController.onPause()
        super.onPause()
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        val url = extractIntentUrl(intent)
        if (!url.isNullOrBlank()) {
            navigateOmnibox(url)
        }
    }

    override fun onTrimMemory(level: Int) {
        super.onTrimMemory(level)
        handleMemoryTrim(level)
    }

    override fun onAppTrimMemory(level: Int) {
        handleMemoryTrim(level)
    }

    override fun onDestroy() {
        isDestroyedFlag = true
        mainHandler.removeCallbacksAndMessages(null)
        (application as? KestrelApplication)?.unregisterMemoryTrimListener(this)
        pendingFileCallback?.onReceiveValue(null)
        pendingFileCallback = null
        fullWebController.destroyWebView()
        binding.browserCanvas.releaseBuffers()
        engineExecutor.execute { engine.destroy() }
        engineExecutor.shutdown()
        super.onDestroy()
    }

    // -------------------------------------------------------------------------
    // Session Bootstrap (Lazy <2 MiB Rust Shield + Metadata)
    // -------------------------------------------------------------------------

    private fun initRustSessionAsync(launchUrl: String?) {
        val dm = resources.displayMetrics
        val rawDpr = dm.density.coerceIn(0.75f, 4.0f)
        val logicalW = max(320, (dm.widthPixels / rawDpr).roundToInt())
        val logicalH = max(480, (dm.heightPixels / rawDpr).roundToInt())
        val liteDpr = min(rawDpr, KestrelEngine.MAX_LITE_DPR)
        val cacheDirPath = cacheDir.absolutePath
        val initialTabId = tabManager.activeTab().id
        val initialLiteMode = defaultLiteMode
        val initialSearchEndpoint = searchEndpoint
        val initialAdBlockEnabled = adBlockEnabled

        engineExecutor.execute {
            engine.createSession(
                width = logicalW,
                height = logicalH,
                dpr = liteDpr,
                searchEndpoint = initialSearchEndpoint,
                cacheDir = cacheDirPath,
                adBlockEnabled = initialAdBlockEnabled,
            )
            engine.setTabMeta(
                tabId = initialTabId,
                url = KestrelEngine.START_PAGE_URL,
                title = "Kestrel Start",
                liteMode = initialLiteMode,
            )
            val telemetry = engine.getTelemetry()
            sessionReady = true

            runOnUiThread {
                if (isDestroyedFlag) return@runOnUiThread
                lastTelemetry = telemetry
                updateTelemetryViews(telemetry)
                if (!launchUrl.isNullOrBlank()) {
                    navigateOmnibox(launchUrl)
                }
            }
        }
    }

    // -------------------------------------------------------------------------
    // Hybrid Dual-Engine Navigation & Mode Switching
    // -------------------------------------------------------------------------

    private fun navigateOmnibox(rawInput: String) {
        val trimmed = rawInput.trim()
        if (trimmed.isEmpty()) return
        hideAutocomplete()

        engineExecutor.execute {
            val resolved = engine.resolveOmnibox(trimmed, searchProvider)
            val targetUrl = resolved.url.ifBlank { trimmed }

            runOnUiThread {
                if (isDestroyedFlag) return@runOnUiThread
                if (resolved.strippedTrackers > 0) {
                    totalStrippedTrackers += resolved.strippedTrackers
                }
                if (resolved.action == "search" && resolved.usedKestrelSearch) {
                    lastSearchQueryForFallback = resolved.query.ifBlank { trimmed }
                    lastKestrelSearchUrl = targetUrl
                } else {
                    lastSearchQueryForFallback = null
                    lastKestrelSearchUrl = null
                }
                openResolvedUrlInActiveTab(targetUrl, resolved.action)
            }
        }
    }

    private fun openResolvedUrlInActiveTab(url: String, action: String) {
        val tab = tabManager.activeTab()
        if (action == "internal" && url.equals(KestrelEngine.START_PAGE_URL, ignoreCase = true)) {
            showStartPageForActiveTab()
            return
        }

        tab.url = url
        tab.title = url
        tab.savedWebViewState = null
        tab.isHibernated = false
        tab.blockedCount = 0

        syncTabMetaToRustAsync(tab)

        if (tab.liteMode) {
            // Leaving Full-Web -> destroy any live WebView immediately!
            fullWebController.destroyWebView()
            showLiteSurface()
            loadUrlInLiteMode(url)
        } else {
            // Leaving Lite -> immediately drop DirectByteBuffer + Bitmap + Rust Lite renderer!
            releaseLiteResourcesAsync()
            showFullWebSurface()
            fullWebController.loadUrl(url, desktop = tab.desktopMode)
        }
        syncChromeForActiveTab()
    }

    private fun showStartPageForActiveTab() {
        val tab = tabManager.activeTab()
        tab.url = KestrelEngine.START_PAGE_URL
        tab.title = "Kestrel Start"
        tab.savedWebViewState = null
        tab.isHibernated = false
        tab.canGoBack = false
        tab.canGoForward = false
        tab.blockedCount = 0

        // CRITICAL RAM WIN: Returning to Start Page destroys WebView AND frees Lite buffers!
        fullWebController.destroyWebView()
        releaseLiteResourcesAsync()

        binding.startPage.root.visibility = View.VISIBLE
        binding.webViewContainer.visibility = View.GONE
        binding.browserCanvas.visibility = View.GONE
        binding.swipeRefresh.isEnabled = false
        binding.swipeRefresh.isRefreshing = false
        setLoadingProgress(0, visible = false)

        syncTabMetaToRustAsync(tab)
        syncChromeForActiveTab()
        updateStartPageModeButtons()
        refreshTelemetryAsync()
    }

    private fun showFullWebSurface() {
        binding.startPage.root.visibility = View.GONE
        binding.browserCanvas.visibility = View.GONE
        binding.webViewContainer.visibility = View.VISIBLE
        binding.swipeRefresh.isEnabled = true
    }

    private fun showLiteSurface() {
        binding.startPage.root.visibility = View.GONE
        binding.webViewContainer.visibility = View.GONE
        binding.browserCanvas.visibility = View.VISIBLE
        binding.swipeRefresh.isEnabled = true
    }

    private fun toggleActiveTabEngineMode(forceLite: Boolean? = null) {
        val tab = tabManager.activeTab()
        val targetLite = forceLite ?: !tab.liteMode
        if (tab.liteMode == targetLite) return

        tab.liteMode = targetLite
        defaultLiteMode = targetLite
        savePreferences()
        syncTabMetaToRustAsync(tab)

        if (tab.isStartPage) {
            updateStartPageModeButtons()
            syncChromeForActiveTab()
            Toast.makeText(
                this,
                if (targetLite) "Mode: Lite (Saf Rust · Zero WebView)" else "Mode: Web+Shield (Full Global Web)",
                Toast.LENGTH_SHORT,
            ).show()
            return
        }

        val rawTargetUrl = if (!targetLite) {
            tab.url
        } else {
            fullWebController.currentUrl.ifBlank { tab.url }
        }
        val currentTargetUrl = unwrapSupportedBrowsersRedirect(rawTargetUrl)
        tab.url = currentTargetUrl
        tab.savedWebViewState = null
        tab.isHibernated = false

        if (targetLite) {
            fullWebController.destroyWebView()
            showLiteSurface()
            loadUrlInLiteMode(currentTargetUrl)
            Toast.makeText(this, "Switched to Lite (Saf Rust · 0 WebView)", Toast.LENGTH_SHORT).show()
        } else {
            releaseLiteResourcesAsync()
            showFullWebSurface()
            fullWebController.loadUrl(currentTargetUrl, desktop = tab.desktopMode)
            Toast.makeText(this, "Switched to Web+Shield (Full Web)", Toast.LENGTH_SHORT).show()
        }
        syncChromeForActiveTab()
        refreshTelemetryAsync()
    }

    private fun unwrapSupportedBrowsersRedirect(url: String): String {
        val parsed = try {
            Uri.parse(url)
        } catch (_: Exception) {
            return url
        }
        if (parsed.path?.contains("supported_browsers", ignoreCase = true) == true) {
            val nextUrl = parsed.getQueryParameter("next_url")?.trim()
            if (!nextUrl.isNullOrEmpty() && (nextUrl.startsWith("https://") || nextUrl.startsWith("http://"))) {
                return nextUrl
            }
        }
        return url
    }

    // -------------------------------------------------------------------------
    // Aggressive Single-WebView Tab Hibernation & Switching
    // -------------------------------------------------------------------------

    private fun hibernateOutgoingActiveTab() {
        val outgoing = tabManager.activeTab()
        if (!outgoing.isStartPage && !outgoing.liteMode && fullWebController.hasLiveWebView) {
            val savedBundle = fullWebController.saveState()
            outgoing.url = fullWebController.currentUrl.ifBlank { outgoing.url }
            outgoing.canGoBack = fullWebController.canGoBack()
            outgoing.canGoForward = fullWebController.canGoForward()
            tabManager.hibernateTab(outgoing.id, savedBundle)
            fullWebController.destroyWebView()
        } else if (outgoing.liteMode) {
            releaseLiteResourcesAsync()
        }
    }

    private fun switchToTab(tabId: Int) {
        val currentId = tabManager.activeTab().id
        if (tabId == currentId) return

        hibernateOutgoingActiveTab()
        val target = tabManager.switchTab(tabId) ?: return
        engineExecutor.execute { engine.switchTab(target.id) }
        renderActiveTab()
    }

    private fun createAndOpenNewTab(initialUrl: String? = null) {
        hibernateOutgoingActiveTab()
        val newLite = defaultLiteMode
        engineExecutor.execute {
            val rustTabId = engine.newTab(newLite)
            runOnUiThread {
                if (isDestroyedFlag) return@runOnUiThread
                val created = tabManager.createTab(rustTabId, liteMode = newLite)
                if (!initialUrl.isNullOrBlank()) {
                    created.url = initialUrl
                    created.title = initialUrl
                    openResolvedUrlInActiveTab(initialUrl, "url")
                } else {
                    showStartPageForActiveTab()
                }
            }
        }
    }

    private fun closeTabById(tabId: Int) {
        val closingActive = tabManager.activeTab().id == tabId
        if (closingActive) {
            fullWebController.destroyWebView()
            releaseLiteResourcesAsync()
        }
        val nextActive = tabManager.closeTab(tabId)
        engineExecutor.execute {
            engine.closeTab(tabId)
            engine.switchTab(nextActive.id)
        }
        if (closingActive) {
            renderActiveTab()
        } else {
            syncChromeForActiveTab()
            refreshTelemetryAsync()
        }
    }

    private fun renderActiveTab() {
        val tab = tabManager.activeTab()
        if (tab.isStartPage) {
            showStartPageForActiveTab()
            return
        }

        if (tab.liteMode) {
            fullWebController.destroyWebView()
            showLiteSurface()
            loadUrlInLiteMode(tab.url)
        } else {
            releaseLiteResourcesAsync()
            showFullWebSurface()
            val saved = tab.savedWebViewState
            tabManager.markActiveRestored(tab.id)
            fullWebController.restoreOrLoad(saved, tab.url, tab.desktopMode)
        }
        syncChromeForActiveTab()
        refreshTelemetryAsync()
    }

    // -------------------------------------------------------------------------
    // Pure-Rust Ultra-Lite Pipeline (Zero-Copy DirectByteBuffer, DPR <= 1.5f)
    // -------------------------------------------------------------------------

    private fun loadUrlInLiteMode(url: String) {
        binding.browserCanvas.resetZoom()
        binding.browserCanvas.resetScrollTracking()
        setLoadingProgress(0, visible = true, indeterminate = true)

        engineExecutor.execute {
            val (logW, logH) = binding.browserCanvas.getLogicalSize()
            if (logW > 0 && logH > 0) {
                engine.liteResize(logW, logH, binding.browserCanvas.getEffectiveDpr())
            }
            val nav = engine.liteNavigate(url)
            renderLiteFrameAndSyncUi(nav)
        }
    }

    private fun renderLiteFrameAndSyncUi(
        navResult: NavigationResult? = null,
        updateOmnibox: Boolean = true,
        syncTabFromRust: Boolean = false,
    ) {
        val renderRes = binding.browserCanvas.renderWithDirectBuffer { directBuf, w, h ->
            engine.liteRenderIntoBuffer(directBuf, w, h)
        }
        val rustActiveTab = if (syncTabFromRust) {
            engine.listTabs().firstOrNull { it.isActive }
        } else {
            null
        }
        val telemetry = engine.getTelemetry()

        runOnUiThread {
            if (isDestroyedFlag) return@runOnUiThread
            binding.swipeRefresh.isRefreshing = false
            setLoadingProgress(100, visible = false)
            lastTelemetry = telemetry

            val tab = tabManager.activeTab()
            if (navResult != null) {
                val isOwnShieldBlock =
                    navResult.error?.contains("Blocked by Kestrel", ignoreCase = true) == true
                val hitWafOrGate = !isOwnShieldBlock &&
                    tab.liteMode &&
                    navResult.url.startsWith("http", ignoreCase = true) &&
                    (
                        navResult.statusCode == 403 ||
                            navResult.statusCode == 401 ||
                            navResult.statusCode == 503 ||
                            navResult.url.contains("supported_browsers", ignoreCase = true)
                        )
                if (hitWafOrGate) {
                    val healedUrl = unwrapSupportedBrowsersRedirect(navResult.url)
                    tab.liteMode = false
                    tab.url = healedUrl
                    tab.title = healedUrl
                    tab.savedWebViewState = null
                    tab.isHibernated = false
                    syncTabMetaToRustAsync(tab)
                    releaseLiteResourcesAsync()
                    showFullWebSurface()
                    fullWebController.loadUrl(healedUrl, desktop = tab.desktopMode)
                    syncChromeForActiveTab()
                    Toast.makeText(
                        this,
                        "WAF/SPA algılandı — Web+Shield (Tam Web + Rust Kalkan) ile açılıyor",
                        Toast.LENGTH_SHORT,
                    ).show()
                    return@runOnUiThread
                }

                if (navResult.url.isNotBlank()) tab.url = navResult.url
                if (navResult.title.isNotBlank()) tab.title = navResult.title
                navResult.canGoBack?.let { tab.canGoBack = it }
                navResult.canGoForward?.let { tab.canGoForward = it }
                tab.blockedCount = navResult.metrics.blockedRequests
                syncTabMetaToRustAsync(tab)
                if (navResult.ok && navResult.url.startsWith("http")) {
                    val recUrl = navResult.url
                    val recTitle = navResult.title.ifBlank { recUrl }
                    engineExecutor.execute { engine.recordVisit(recUrl, recTitle) }
                }
                if (!navResult.ok && !navResult.error.isNullOrBlank()) {
                    Toast.makeText(this, navResult.error, Toast.LENGTH_SHORT).show()
                }
            } else if (rustActiveTab != null) {
                val syncedTab = tabManager.getTab(rustActiveTab.id) ?: tab
                if (rustActiveTab.url.isNotBlank()) syncedTab.url = rustActiveTab.url
                if (rustActiveTab.title.isNotBlank()) syncedTab.title = rustActiveTab.title
                syncedTab.canGoBack = rustActiveTab.canGoBack
                syncedTab.canGoForward = rustActiveTab.canGoForward
                syncedTab.blockedCount = rustActiveTab.blockedRequests
                if (syncedTab.id == tab.id && tab.isStartPage) {
                    showStartPageForActiveTab()
                    return@runOnUiThread
                }
            }

            syncChromeForActiveTab(updateOmnibox = updateOmnibox)
            updateTelemetryViews(telemetry, liteMetrics = renderRes.metrics)
        }
    }

    private fun releaseLiteResourcesAsync() {
        binding.browserCanvas.releaseBuffers()
        engineExecutor.execute {
            engine.liteRelease()
        }
    }

    // -------------------------------------------------------------------------
    // BrowserCanvasView.InteractionListener (Lite Mode Only)
    // -------------------------------------------------------------------------

    override fun onViewportReady(logicalWidth: Int, logicalHeight: Int, effectiveDpr: Float) {
        val tab = tabManager.activeTab()
        if (!tab.liteMode || tab.isStartPage) return
        engineExecutor.execute {
            engine.liteResize(logicalWidth, logicalHeight, effectiveDpr)
            renderLiteFrameAndSyncUi(updateOmnibox = false)
        }
    }

    override fun onScrollDelta(deltaX: Float, deltaY: Float) {
        val tab = tabManager.activeTab()
        if (!tab.liteMode || tab.isStartPage) return
        synchronized(scrollLock) {
            pendingScrollDx += deltaX
            pendingScrollDy += deltaY
        }
        if (scrollFlushScheduled.compareAndSet(false, true)) {
            engineExecutor.execute {
                val dx: Float
                val dy: Float
                synchronized(scrollLock) {
                    dx = pendingScrollDx
                    dy = pendingScrollDy
                    pendingScrollDx = 0f
                    pendingScrollDy = 0f
                    scrollFlushScheduled.set(false)
                }
                if (dx != 0f || dy != 0f) {
                    engine.liteScroll(dx, dy)
                    renderLiteFrameAndSyncUi(updateOmnibox = false)
                }
            }
        }
    }

    override fun onTap(x: Float, y: Float) {
        val tab = tabManager.activeTab()
        if (!tab.liteMode || tab.isStartPage) return
        hideKeyboardAndClearOmniboxFocus()
        engineExecutor.execute {
            val tapRes = engine.liteTap(x, y)
            when (tapRes.action) {
                "play_media" -> {
                    val src = tapRes.mediaUrl ?: tapRes.hitLink
                    val title = tapRes.mediaTitle ?: tapRes.title.ifBlank { "Video Oynatıcı" }
                    runOnUiThread {
                        if (!src.isNullOrBlank()) {
                            showNativeLiteVideoPlayer(src, title)
                        } else {
                            Toast.makeText(
                                this,
                                "Doğrudan video akışı bulunamadı",
                                Toast.LENGTH_SHORT,
                            ).show()
                        }
                    }
                }
                "focus_input" -> {
                    val name = tapRes.inputName ?: "q"
                    val initial = tapRes.inputValue ?: ""
                    val placeholder = tapRes.inputPlaceholder ?: "Ara..."
                    val actionUrl = tapRes.formAction ?: tab.url
                    runOnUiThread {
                        showLiteFormInputDialog(name, initial, placeholder, actionUrl)
                    }
                }
                else -> {
                    if (tapRes.navigated || tapRes.action != "none") {
                        runOnUiThread { setLoadingProgress(0, visible = true, indeterminate = true) }
                        renderLiteFrameAndSyncUi(tapRes)
                    } else {
                        renderLiteFrameAndSyncUi(updateOmnibox = false)
                    }
                }
            }
        }
    }

    /**
     * Native hardware video player (`VideoView` / Android `MediaPlayer`, **0 WebView**) for
     * HTML5 `<video>` streams (including YouTube progressive MP4 & HLS) in Lite Rust mode.
     */
    private fun showNativeLiteVideoPlayer(mediaUrl: String, title: String) {
        if (isDestroyedFlag || isFinishing) return
        val container = FrameLayout(this).apply {
            setBackgroundColor(Color.BLACK)
            val hPx = (resources.displayMetrics.widthPixels * 9 / 16).coerceIn(480, 960)
            layoutParams = ViewGroup.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, hPx)
        }
        val videoView = VideoView(this).apply {
            layoutParams = FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.MATCH_PARENT,
                Gravity.CENTER,
            )
        }
        val spinner = ProgressBar(this).apply {
            isIndeterminate = true
            layoutParams = FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.WRAP_CONTENT,
                ViewGroup.LayoutParams.WRAP_CONTENT,
                Gravity.CENTER,
            )
        }
        container.addView(videoView)
        container.addView(spinner)

        val controller = MediaController(this)
        controller.setAnchorView(videoView)
        videoView.setMediaController(controller)

        val headers = mapOf(
            "User-Agent" to LITE_MEDIA_USER_AGENT,
            "Referer" to "https://m.youtube.com/",
        )
        videoView.setVideoURI(Uri.parse(mediaUrl), headers)

        val dialog = MaterialAlertDialogBuilder(this)
            .setTitle(title)
            .setView(container)
            .setPositiveButton("Kapat", null)
            .setNeutralButton("Web+Shield") { _, _ ->
                toggleActiveTabEngineMode(forceLite = false)
            }
            .create()

        videoView.setOnPreparedListener { mp ->
            spinner.visibility = View.GONE
            mp.isLooping = false
            videoView.start()
        }
        videoView.setOnErrorListener { _, what, extra ->
            spinner.visibility = View.GONE
            Toast.makeText(
                this,
                "Donanım oynatıcı hatası ($what/$extra) — Web+Shield ile deneyebilirsiniz",
                Toast.LENGTH_LONG,
            ).show()
            true
        }
        dialog.setOnDismissListener {
            try {
                videoView.stopPlayback()
            } catch (_: Exception) {
            }
        }
        dialog.show()
    }

    /**
     * Interactive native input dialog for `<form>` / `<input>` controls tapped on the Lite Rust
     * canvas (e.g. YouTube Mobile search bar, Reddit search, Wikipedia search).
     */
    private fun showLiteFormInputDialog(
        inputName: String,
        initialValue: String,
        placeholder: String,
        formAction: String,
    ) {
        if (isDestroyedFlag || isFinishing) return
        val padPx = (18 * resources.displayMetrics.density).roundToInt()
        val wrapper = FrameLayout(this).apply {
            setPadding(padPx, padPx / 2, padPx, 0)
        }
        val editText = EditText(this).apply {
            hint = placeholder
            setText(initialValue)
            setSingleLine(true)
            imeOptions = EditorInfo.IME_ACTION_SEARCH
            setSelection(text.length)
            layoutParams = FrameLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT,
            )
        }
        wrapper.addView(editText)

        var dialogRef: androidx.appcompat.app.AlertDialog? = null
        val submitAction = {
            val entered = editText.text?.toString()?.trim().orEmpty()
            if (entered.isNotEmpty()) {
                val targetUrl = buildLiteFormGetUrl(formAction, inputName, entered)
                dialogRef?.dismiss()
                loadUrlInLiteMode(targetUrl)
            }
        }

        editText.setOnEditorActionListener { _, actionId, event ->
            val isEnter = actionId == EditorInfo.IME_ACTION_SEARCH ||
                actionId == EditorInfo.IME_ACTION_GO ||
                actionId == EditorInfo.IME_ACTION_DONE ||
                (event?.keyCode == KeyEvent.KEYCODE_ENTER && event.action == KeyEvent.ACTION_DOWN)
            if (isEnter) {
                submitAction()
                true
            } else {
                false
            }
        }

        val dialog = MaterialAlertDialogBuilder(this)
            .setTitle(placeholder)
            .setView(wrapper)
            .setPositiveButton("Ara / Gönder") { _, _ -> submitAction() }
            .setNegativeButton("İptal", null)
            .create()
        dialogRef = dialog
        dialog.setOnShowListener {
            editText.requestFocus()
            val imm = getSystemService(Context.INPUT_METHOD_SERVICE) as? InputMethodManager
            imm?.showSoftInput(editText, InputMethodManager.SHOW_IMPLICIT)
        }
        dialog.show()
    }

    private fun buildLiteFormGetUrl(formAction: String, inputName: String, value: String): String {
        val paramName = inputName.ifBlank { "q" }
        return try {
            val parsed = Uri.parse(formAction)
            val builder = parsed.buildUpon().clearQuery()
            for (k in parsed.queryParameterNames) {
                if (k != paramName) {
                    for (v in parsed.getQueryParameters(k)) {
                        builder.appendQueryParameter(k, v)
                    }
                }
            }
            builder.appendQueryParameter(paramName, value)
            builder.build().toString()
        } catch (_: Exception) {
            val sep = if (formAction.contains("?")) "&" else "?"
            "$formAction$sep$paramName=${Uri.encode(value)}"
        }
    }

    override fun onFpsUpdated(fps: Int) {
        lastFps = fps
        if (tabManager.activeTab().liteMode) {
            binding.tvHudFps.text = "$fps fps"
        }
    }

    // -------------------------------------------------------------------------
    // FullWebEngineController.Listener (Full-Web Mode)
    // -------------------------------------------------------------------------

    override fun onPageStarted(url: String) {
        val tab = tabManager.activeTab()
        if (tab.liteMode) return
        if (url.startsWith("http://") || url.startsWith("https://")) {
            tab.url = url
            tab.blockedCount = 0
        }
        setLoadingProgress(15, visible = true, indeterminate = false)
        syncChromeForActiveTab()
    }

    override fun onPageFinished(
        url: String,
        title: String,
        canGoBack: Boolean,
        canGoForward: Boolean,
    ) {
        binding.swipeRefresh.isRefreshing = false
        setLoadingProgress(100, visible = false)

        val tab = tabManager.activeTab()
        if (tab.liteMode) return
        if (url.startsWith("http://") || url.startsWith("https://")) {
            tab.url = url
            tab.title = title.ifBlank { url }
        }
        tab.canGoBack = canGoBack
        tab.canGoForward = canGoForward
        syncTabMetaToRustAsync(tab)
        syncChromeForActiveTab()
        refreshTelemetryAsync()
    }

    override fun onTitleUpdated(title: String) {
        val tab = tabManager.activeTab()
        if (!tab.liteMode && !tab.isStartPage) {
            tab.title = title
            syncTabMetaToRustAsync(tab)
        }
    }

    override fun onProgressChanged(progress: Int) {
        if (tabManager.activeTab().liteMode) return
        if (progress in 1..99) {
            setLoadingProgress(progress, visible = true, indeterminate = false)
        } else {
            binding.swipeRefresh.isRefreshing = false
            setLoadingProgress(100, visible = false)
        }
    }

    override fun onBlockedCountChanged(pageBlockedCount: Int) {
        val tab = tabManager.activeTab()
        tab.blockedCount = pageBlockedCount
        applyAdShieldUi(max(pageBlockedCount, lastTelemetry.blockedTotal.toInt()))
        refreshTelemetryAsync()
    }

    override fun onOpenNewTabRequested(url: String) {
        createAndOpenNewTab(initialUrl = url)
    }

    override fun onFileChooserRequested(intent: Intent, callback: ValueCallback<Array<Uri>>) {
        pendingFileCallback?.onReceiveValue(null)
        pendingFileCallback = callback
        try {
            fileChooserLauncher.launch(intent)
        } catch (_: Exception) {
            pendingFileCallback = null
            callback.onReceiveValue(null)
            Toast.makeText(this, "Unable to open file picker", Toast.LENGTH_SHORT).show()
        }
    }

    override fun onKestrelSearchFallbackNeeded(failedUrl: String) {
        val expectedKestrelUrl = lastKestrelSearchUrl ?: return
        val query = lastSearchQueryForFallback ?: return
        if (failedUrl.startsWith(expectedKestrelUrl.substringBefore("?"), ignoreCase = true)) {
            lastKestrelSearchUrl = null
            lastSearchQueryForFallback = null
            val fallbackUrl = SearchProvider.DUCKDUCKGO.buildQueryUrl(query)
            Toast.makeText(
                this,
                "Kestrel searchd unreachable — falling back to DuckDuckGo",
                Toast.LENGTH_SHORT,
            ).show()
            fullWebController.loadUrl(fallbackUrl, desktop = tabManager.activeTab().desktopMode)
        }
    }

    override fun onFullscreenStateChanged(isFullscreen: Boolean) {
        binding.rootContainer.visibility = if (isFullscreen) View.GONE else View.VISIBLE
    }

    // -------------------------------------------------------------------------
    // Aggressive Memory Trimming (`onTrimMemory` & Manual Trim)
    // -------------------------------------------------------------------------

    private fun handleMemoryTrim(level: Int, showToast: Boolean = false) {
        val active = tabManager.activeTab()

        if (level >= ComponentCallbacks2.TRIM_MEMORY_UI_HIDDEN) {
            fullWebController.clearRamCache()
            if (!active.isStartPage && active.liteMode) {
                binding.browserCanvas.releaseBuffers()
                activeTabHibernatedOnBackground = true
            } else if (active.isStartPage) {
                binding.browserCanvas.releaseBuffers()
            }
        }

        if (level >= ComponentCallbacks2.TRIM_MEMORY_BACKGROUND) {
            // Aggressively hibernate even the active WebView while app is backgrounded
            if (!active.isStartPage && !active.liteMode && fullWebController.hasLiveWebView) {
                val saved = fullWebController.saveState()
                tabManager.hibernateTab(active.id, saved)
                fullWebController.destroyWebView()
                activeTabHibernatedOnBackground = true
            }
            binding.browserCanvas.releaseBuffers()
        }

        engineExecutor.execute {
            if (level >= ComponentCallbacks2.TRIM_MEMORY_UI_HIDDEN) {
                engine.liteRelease()
            }
            val freedBytes = engine.trimMemory(level)
            val telemetry = engine.getTelemetry()
            runOnUiThread {
                if (isDestroyedFlag) return@runOnUiThread
                lastTelemetry = telemetry
                updateTelemetryViews(telemetry)
                if (showToast) {
                    val freedKb = freedBytes / 1024L
                    val msg = String.format(
                        Locale.US,
                        "Trimmed RAM (%d KB Rust freed · VmRSS %.1f MB)",
                        freedKb,
                        telemetry.rssMb,
                    )
                    Toast.makeText(this, msg, Toast.LENGTH_SHORT).show()
                }
            }
        }
    }

    // -------------------------------------------------------------------------
    // UI Setup, Start Page, Autocomplete & Controls
    // -------------------------------------------------------------------------

    private fun applyWindowInsets() {
        ViewCompat.setOnApplyWindowInsetsListener(binding.rootContainer) { view, insets ->
            val systemBars = insets.getInsets(
                WindowInsetsCompat.Type.systemBars() or WindowInsetsCompat.Type.ime(),
            )
            view.setPadding(systemBars.left, systemBars.top, systemBars.right, systemBars.bottom)
            insets
        }
    }

    private fun setupSwipeRefresh() {
        binding.swipeRefresh.setColorSchemeColors(
            ContextCompat.getColor(this, R.color.kestrel_primary),
            ContextCompat.getColor(this, R.color.kestrel_secondary),
        )
        binding.swipeRefresh.setProgressBackgroundColorSchemeColor(
            ContextCompat.getColor(this, R.color.kestrel_surface_omnibox),
        )
        binding.swipeRefresh.setOnChildScrollUpCallback { _, _ ->
            val tab = tabManager.activeTab()
            when {
                tab.isStartPage -> true
                tab.liteMode -> !binding.browserCanvas.isAtScrollTop()
                else -> !fullWebController.isAtScrollTop()
            }
        }
        binding.swipeRefresh.setOnRefreshListener {
            reloadActiveTab()
        }
    }

    private fun setupAutocomplete() {
        binding.rvAutocomplete.layoutManager = LinearLayoutManager(this)
        binding.rvAutocomplete.adapter = autocompleteAdapter

        binding.etOmnibox.addTextChangedListener(object : TextWatcher {
            override fun beforeTextChanged(s: CharSequence?, start: Int, count: Int, after: Int) = Unit
            override fun onTextChanged(s: CharSequence?, start: Int, before: Int, count: Int) = Unit
            override fun afterTextChanged(s: Editable?) {
                if (!binding.etOmnibox.hasFocus()) {
                    hideAutocomplete()
                    return
                }
                val query = s?.toString()?.trim().orEmpty()
                autocompleteRunnable?.let { mainHandler.removeCallbacks(it) }
                if (query.length < 2) {
                    hideAutocomplete()
                    return
                }
                val task = Runnable {
                    engineExecutor.execute {
                        val suggestions = engine.searchLocal(query, limit = 5)
                        runOnUiThread {
                            if (isDestroyedFlag || !binding.etOmnibox.hasFocus()) {
                                hideAutocomplete()
                                return@runOnUiThread
                            }
                            if (suggestions.isEmpty()) {
                                hideAutocomplete()
                            } else {
                                autocompleteAdapter.submit(suggestions)
                                binding.autocompletePanel.visibility = View.VISIBLE
                            }
                        }
                    }
                }
                autocompleteRunnable = task
                mainHandler.postDelayed(task, 60L)
            }
        })

        binding.etOmnibox.setOnFocusChangeListener { _, hasFocus ->
            if (!hasFocus) {
                hideAutocomplete()
            }
        }
    }

    private fun hideAutocomplete() {
        binding.autocompletePanel.visibility = View.GONE
        autocompleteAdapter.submit(emptyList())
    }

    private fun bindStartPageCards() {
        binding.startPage.cardQuickYoutube.setOnClickListener {
            navigateOmnibox("https://m.youtube.com")
        }
        binding.startPage.cardQuickReddit.setOnClickListener {
            navigateOmnibox("https://www.reddit.com")
        }
        binding.startPage.cardQuickWikipedia.setOnClickListener {
            navigateOmnibox("https://en.wikipedia.org")
        }
        binding.startPage.cardQuickGithub.setOnClickListener {
            navigateOmnibox("https://github.com")
        }
        binding.startPage.cardQuickX.setOnClickListener {
            navigateOmnibox("https://x.com")
        }
        binding.startPage.cardQuickBbc.setOnClickListener {
            navigateOmnibox("https://www.bbc.com/turkce")
        }
        binding.startPage.btnStartShieldBadge.setOnClickListener {
            hudVisible = !hudVisible
            savePreferences()
            applyHudVisibility()
            refreshTelemetryAsync()
        }
        binding.startPage.btnStartModeWeb.setOnClickListener {
            toggleActiveTabEngineMode(forceLite = false)
        }
        binding.startPage.btnStartModeLite.setOnClickListener {
            toggleActiveTabEngineMode(forceLite = true)
        }
    }

    private fun bindControls() {
        binding.etOmnibox.setOnEditorActionListener { _, actionId, event ->
            val isEnter = event?.keyCode == KeyEvent.KEYCODE_ENTER && event.action == KeyEvent.ACTION_DOWN
            if (actionId == EditorInfo.IME_ACTION_GO || actionId == EditorInfo.IME_ACTION_SEARCH || isEnter) {
                val query = binding.etOmnibox.text?.toString()?.trim().orEmpty()
                if (query.isNotEmpty()) {
                    hideKeyboardAndClearOmniboxFocus()
                    navigateOmnibox(query)
                }
                true
            } else {
                false
            }
        }

        binding.btnReload.setOnClickListener {
            hideKeyboardAndClearOmniboxFocus()
            reloadActiveTab()
        }

        binding.btnBack.setOnClickListener {
            goBackActiveTab()
        }

        binding.btnForward.setOnClickListener {
            goForwardActiveTab()
        }

        binding.btnModeToggle.setOnClickListener {
            toggleActiveTabEngineMode()
        }

        binding.tvDesktopChip.setOnClickListener {
            val tab = tabManager.activeTab()
            tab.desktopMode = false
            fullWebController.setDesktopMode(false, reloadIfLive = !tab.isStartPage && !tab.liteMode)
            syncChromeForActiveTab()
            Toast.makeText(this, "Mobile Site Mode restored", Toast.LENGTH_SHORT).show()
        }

        binding.btnAdShield.setOnClickListener {
            adBlockEnabled = !adBlockEnabled
            savePreferences()
            fullWebController.setAdBlockEnabled(adBlockEnabled)
            engineExecutor.execute {
                engine.setAdBlockEnabled(adBlockEnabled)
                val telemetry = engine.getTelemetry()
                runOnUiThread {
                    if (isDestroyedFlag) return@runOnUiThread
                    lastTelemetry = telemetry
                    updateTelemetryViews(telemetry)
                    Toast.makeText(
                        this,
                        if (adBlockEnabled) "Rust Ad & Tracker Shield ON" else "Rust Ad & Tracker Shield PAUSED",
                        Toast.LENGTH_SHORT,
                    ).show()
                }
            }
        }

        binding.btnHudToggle.setOnClickListener {
            hudVisible = !hudVisible
            savePreferences()
            applyHudVisibility()
            if (hudVisible) {
                refreshTelemetryAsync()
            }
        }

        binding.btnTabs.setOnClickListener {
            val tabs = tabManager.toTabInfoList()
            TabSwitcherBottomSheet.show(
                context = this,
                tabs = tabs,
                onSelectTab = { tabId -> switchToTab(tabId) },
                onCloseTab = { tabId -> closeTabById(tabId) },
                onNewTab = { createAndOpenNewTab() },
            )
        }

        binding.btnSettings.setOnClickListener {
            val active = tabManager.activeTab()
            SearchSettingsDialog.show(
                context = this,
                currentProvider = searchProvider,
                currentEndpoint = searchEndpoint,
                desktopMode = active.desktopMode,
                liteMode = active.liteMode,
                adBlockEnabled = adBlockEnabled,
                hudVisible = hudVisible,
                onGoHome = { showStartPageForActiveTab() },
                onTrimRamNow = {
                    val current = tabManager.activeTab()
                    val trimLevel = if (!current.isStartPage && current.liteMode) {
                        TRIM_LEVEL_FOREGROUND_LOW
                    } else {
                        ComponentCallbacks2.TRIM_MEMORY_UI_HIDDEN
                    }
                    handleMemoryTrim(trimLevel, showToast = true)
                },
            ) { result ->
                val endpointChanged = result.searchEndpoint != searchEndpoint
                val desktopChanged = result.desktopMode != active.desktopMode
                val liteChanged = result.liteMode != active.liteMode

                searchProvider = result.searchProvider
                searchEndpoint = result.searchEndpoint
                adBlockEnabled = result.adBlockEnabled
                hudVisible = result.hudVisible
                savePreferences()

                fullWebController.setAdBlockEnabled(adBlockEnabled)
                applyHudVisibility()

                if (desktopChanged) {
                    active.desktopMode = result.desktopMode
                    fullWebController.setDesktopMode(
                        enabled = result.desktopMode,
                        reloadIfLive = !active.isStartPage && !result.liteMode,
                    )
                }

                if (liteChanged) {
                    toggleActiveTabEngineMode(forceLite = result.liteMode)
                } else {
                    syncChromeForActiveTab()
                }

                engineExecutor.execute {
                    if (endpointChanged) {
                        engine.reconfigureSearchEndpoint(searchEndpoint)
                    } else {
                        engine.setAdBlockEnabled(adBlockEnabled)
                    }
                    val telemetry = engine.getTelemetry()
                    runOnUiThread {
                        if (!isDestroyedFlag) {
                            lastTelemetry = telemetry
                            updateTelemetryViews(telemetry)
                        }
                    }
                }
            }
        }
    }

    private fun registerBackNavigation() {
        onBackPressedDispatcher.addCallback(
            this,
            object : OnBackPressedCallback(true) {
                override fun handleOnBackPressed() {
                    if (fullWebController.exitFullscreen()) return
                    if (binding.autocompletePanel.visibility == View.VISIBLE) {
                        hideAutocomplete()
                        return
                    }
                    if (binding.etOmnibox.hasFocus()) {
                        hideKeyboardAndClearOmniboxFocus()
                        return
                    }
                    if (goBackActiveTab()) return

                    val tab = tabManager.activeTab()
                    if (!tab.isStartPage) {
                        showStartPageForActiveTab()
                        return
                    }

                    isEnabled = false
                    onBackPressedDispatcher.onBackPressed()
                }
            },
        )
    }

    private fun reloadActiveTab() {
        val tab = tabManager.activeTab()
        if (tab.isStartPage) {
            binding.swipeRefresh.isRefreshing = false
            refreshTelemetryAsync()
            return
        }
        if (tab.liteMode) {
            loadUrlInLiteMode(tab.url)
        } else {
            fullWebController.reload()
        }
    }

    private fun goBackActiveTab(): Boolean {
        val tab = tabManager.activeTab()
        if (tab.isStartPage) return false
        return if (tab.liteMode) {
            if (!tab.canGoBack) return false
            engineExecutor.execute {
                val wentBack = engine.liteBack()
                if (wentBack) {
                    runOnUiThread {
                        if (!isDestroyedFlag) {
                            binding.browserCanvas.resetZoom()
                            binding.browserCanvas.resetScrollTracking()
                        }
                    }
                    renderLiteFrameAndSyncUi(syncTabFromRust = true)
                } else {
                    val rustActive = engine.listTabs().firstOrNull { it.isActive }
                    runOnUiThread {
                        if (isDestroyedFlag) return@runOnUiThread
                        val matchingRust = rustActive?.takeIf { it.id == tab.id }
                        tab.canGoBack = matchingRust?.canGoBack ?: false
                        tab.canGoForward = matchingRust?.canGoForward ?: tab.canGoForward
                        if (!tab.canGoBack && tabManager.activeTab().id == tab.id) {
                            showStartPageForActiveTab()
                        } else {
                            syncChromeForActiveTab()
                        }
                    }
                }
            }
            true
        } else {
            fullWebController.goBack()
        }
    }

    private fun goForwardActiveTab(): Boolean {
        val tab = tabManager.activeTab()
        if (tab.isStartPage) return false
        return if (tab.liteMode) {
            if (!tab.canGoForward) return false
            engineExecutor.execute {
                val wentFwd = engine.liteForward()
                if (wentFwd) {
                    runOnUiThread {
                        if (!isDestroyedFlag) {
                            binding.browserCanvas.resetZoom()
                            binding.browserCanvas.resetScrollTracking()
                        }
                    }
                    renderLiteFrameAndSyncUi(syncTabFromRust = true)
                } else {
                    val rustActive = engine.listTabs().firstOrNull { it.isActive }
                    runOnUiThread {
                        if (isDestroyedFlag) return@runOnUiThread
                        val matchingRust = rustActive?.takeIf { it.id == tab.id }
                        tab.canGoForward = matchingRust?.canGoForward ?: false
                        syncChromeForActiveTab()
                    }
                }
            }
            true
        } else {
            fullWebController.goForward()
        }
    }

    // -------------------------------------------------------------------------
    // Chrome, Telemetry HUD & Start Page Synchronization
    // -------------------------------------------------------------------------

    private fun syncChromeForActiveTab(updateOmnibox: Boolean = true) {
        val tab = tabManager.activeTab()
        if (updateOmnibox && !binding.etOmnibox.hasFocus()) {
            val displayText = if (tab.isStartPage) "" else tab.url
            if (binding.etOmnibox.text?.toString() != displayText) {
                binding.etOmnibox.setText(displayText)
            }
        }

        val isHttps = tab.url.startsWith("https://", ignoreCase = true)
        binding.ivSecurityIcon.setImageResource(
            if (isHttps) R.drawable.ic_lock else R.drawable.ic_search,
        )

        val canBack = when {
            tab.isStartPage -> false
            tab.liteMode -> tab.canGoBack
            else -> fullWebController.canGoBack() || tab.canGoBack
        }
        val canFwd = when {
            tab.isStartPage -> false
            tab.liteMode -> tab.canGoForward
            else -> fullWebController.canGoForward() || tab.canGoForward
        }
        updateNavigationButtons(canBack, canFwd)

        binding.tvDesktopChip.visibility =
            if (!tab.liteMode && tab.desktopMode) View.VISIBLE else View.GONE
        binding.tvTabCount.text = tabManager.tabCount().coerceAtLeast(1).toString()

        // Mode Toggle Pill styling
        if (tab.liteMode) {
            binding.ivModeIcon.setImageResource(R.drawable.ic_bolt)
            binding.tvModeLabel.text = getString(R.string.mode_lite_short)
            val fg = ContextCompat.getColor(this, R.color.kestrel_mode_lite_fg)
            val bg = ContextCompat.getColor(this, R.color.kestrel_mode_lite_bg)
            binding.btnModeToggle.backgroundTintList = ColorStateList.valueOf(bg)
            binding.ivModeIcon.imageTintList = ColorStateList.valueOf(fg)
            binding.tvModeLabel.setTextColor(fg)
        } else {
            binding.ivModeIcon.setImageResource(R.drawable.ic_globe)
            binding.tvModeLabel.text = getString(R.string.mode_web_short)
            val fg = ContextCompat.getColor(this, R.color.kestrel_mode_web_fg)
            val bg = ContextCompat.getColor(this, R.color.kestrel_mode_web_bg)
            binding.btnModeToggle.backgroundTintList = ColorStateList.valueOf(bg)
            binding.ivModeIcon.imageTintList = ColorStateList.valueOf(fg)
            binding.tvModeLabel.setTextColor(fg)
        }

        updateStartPageModeButtons()
        updateTelemetryViews(lastTelemetry)
    }

    private fun updateStartPageModeButtons() {
        val lite = tabManager.activeTab().liteMode
        val webBg = ContextCompat.getColor(
            this,
            if (!lite) R.color.kestrel_mode_web_bg else R.color.kestrel_surface_omnibox,
        )
        val webFg = ContextCompat.getColor(
            this,
            if (!lite) R.color.kestrel_mode_web_fg else R.color.kestrel_on_surface_variant,
        )
        val liteBg = ContextCompat.getColor(
            this,
            if (lite) R.color.kestrel_mode_lite_bg else R.color.kestrel_surface_omnibox,
        )
        val liteFg = ContextCompat.getColor(
            this,
            if (lite) R.color.kestrel_mode_lite_fg else R.color.kestrel_on_surface_variant,
        )
        binding.startPage.btnStartModeWeb.backgroundTintList = ColorStateList.valueOf(webBg)
        binding.startPage.btnStartModeWeb.setTextColor(webFg)
        binding.startPage.btnStartModeLite.backgroundTintList = ColorStateList.valueOf(liteBg)
        binding.startPage.btnStartModeLite.setTextColor(liteFg)
    }

    private fun refreshTelemetryAsync() {
        engineExecutor.execute {
            val telemetry = engine.getTelemetry()
            runOnUiThread {
                if (!isDestroyedFlag) {
                    lastTelemetry = telemetry
                    updateTelemetryViews(telemetry)
                }
            }
        }
    }

    private fun updateTelemetryViews(
        telemetry: TelemetrySnapshot,
        liteMetrics: PageMetrics? = null,
    ) {
        val active = tabManager.activeTab()
        val liveWv = if (fullWebController.hasLiveWebView) 1 else 0
        val blockedDisplay = max(telemetry.blockedTotal.toInt(), active.blockedCount)
        applyAdShieldUi(blockedDisplay)

        val shieldState = if (adBlockEnabled) "Shield ON" else "Shield OFF"
        binding.startPage.tvStartShieldRam.text = String.format(
            Locale.US,
            "%s · %d blk · %.1f MB RSS · %d WebView",
            shieldState,
            blockedDisplay,
            telemetry.rssMb,
            liveWv,
        )

        val rustMemLabel = if (telemetry.rustBytes >= 1024L * 1024L) {
            String.format(Locale.US, "%.1f MB", telemetry.rustMb)
        } else {
            String.format(Locale.US, "%.0f KB", telemetry.rustKb)
        }
        binding.tvHudRam.text = String.format(
            Locale.US,
            "VmRSS  : %.1f MB (Rust %s)",
            telemetry.rssMb,
            rustMemLabel,
        )
        binding.tvHudShield.text = String.format(
            Locale.US,
            "Shield : %d blk | %d KB | %d trk",
            blockedDisplay,
            telemetry.estSavedKb,
            totalStrippedTrackers,
        )
        binding.tvHudTabs.text = String.format(
            Locale.US,
            "Tabs   : %d (%d hib) | WV: %d",
            tabManager.tabCount(),
            tabManager.hibernatedCount(),
            liveWv,
        )

        val modeLabel = when {
            active.isStartPage -> "Start (0 WebView · 0 Bitmap)"
            active.liteMode -> {
                if (liteMetrics != null && liteMetrics.totalPipelineMs > 0.0) {
                    String.format(
                        Locale.US,
                        "Lite Rust (%.1fms | %d DOM)",
                        liteMetrics.totalPipelineMs,
                        liteMetrics.domNodes,
                    )
                } else {
                    "Lite (Saf Rust · 0 WebView)"
                }
            }

            active.desktopMode -> "Web+Shield [Desktop UA]"
            else -> "Web+Shield [Mobile Chrome]"
        }
        binding.tvHudEngineMode.text = "Mode   : $modeLabel"
        binding.tvHudFps.text = when {
            active.isStartPage -> "IDLE"
            active.liteMode -> "$lastFps fps"
            else -> "HW GPU"
        }
    }

    private fun applyHudVisibility() {
        binding.hudPanel.visibility = if (hudVisible) View.VISIBLE else View.GONE
        val tintColor = ContextCompat.getColor(
            this,
            if (hudVisible) R.color.kestrel_primary else R.color.kestrel_on_surface,
        )
        binding.btnHudToggle.imageTintList = ColorStateList.valueOf(tintColor)
    }

    private fun applyAdShieldUi(blockedCount: Int) {
        binding.tvBlockedBadge.text = blockedCount.toString()
        if (adBlockEnabled) {
            binding.ivShieldIcon.setImageResource(R.drawable.ic_shield)
            binding.btnAdShield.backgroundTintList = ColorStateList.valueOf(
                ContextCompat.getColor(this, R.color.kestrel_shield_active_bg),
            )
            binding.tvBlockedBadge.setTextColor(
                ContextCompat.getColor(this, R.color.kestrel_shield_active),
            )
        } else {
            binding.ivShieldIcon.setImageResource(R.drawable.ic_shield_off)
            binding.btnAdShield.backgroundTintList = ColorStateList.valueOf(
                ContextCompat.getColor(this, R.color.kestrel_shield_inactive_bg),
            )
            binding.tvBlockedBadge.setTextColor(
                ContextCompat.getColor(this, R.color.kestrel_shield_inactive),
            )
        }
    }

    private fun updateNavigationButtons(canGoBack: Boolean, canGoForward: Boolean) {
        binding.btnBack.isEnabled = canGoBack
        binding.btnBack.alpha = if (canGoBack) 1.0f else 0.35f
        binding.btnForward.isEnabled = canGoForward
        binding.btnForward.alpha = if (canGoForward) 1.0f else 0.35f
    }

    private fun setLoadingProgress(progress: Int, visible: Boolean, indeterminate: Boolean = false) {
        binding.progressLoading.visibility = if (visible) View.VISIBLE else View.GONE
        if (visible) {
            binding.progressLoading.isIndeterminate = indeterminate
            if (!indeterminate) {
                binding.progressLoading.setProgressCompat(progress.coerceIn(0, 100), true)
            }
        }
    }

    private fun syncTabMetaToRustAsync(tab: TabHibernationManager.ManagedTab) {
        if (!sessionReady) return
        val id = tab.id
        val url = tab.url
        val title = tab.title
        val lite = tab.liteMode
        engineExecutor.execute {
            engine.setTabMeta(id, url, title, lite)
        }
    }

    private fun hideKeyboardAndClearOmniboxFocus() {
        hideAutocomplete()
        binding.etOmnibox.clearFocus()
        val imm = getSystemService(Context.INPUT_METHOD_SERVICE) as? InputMethodManager
        imm?.hideSoftInputFromWindow(binding.etOmnibox.windowToken, 0)
    }

    private fun extractIntentUrl(intent: Intent?): String? {
        if (intent?.action == Intent.ACTION_VIEW) {
            val data = intent.dataString
            if (!data.isNullOrBlank() && (data.startsWith("http://") || data.startsWith("https://"))) {
                return data
            }
        }
        return null
    }

    private fun extractFileChooserUris(resultCode: Int, data: Intent?): Array<Uri>? {
        if (resultCode != Activity.RESULT_OK || data == null) return null
        val clipData = data.clipData
        if (clipData != null && clipData.itemCount > 0) {
            return Array(clipData.itemCount) { idx -> clipData.getItemAt(idx).uri }
        }
        val single = data.data
        return if (single != null) arrayOf(single) else null
    }

    private fun loadPreferences() {
        val prefs = getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
        searchProvider = SearchProvider.fromId(
            prefs.getString(KEY_SEARCH_PROVIDER, SearchProvider.DUCKDUCKGO.id),
        )
        searchEndpoint = prefs.getString(KEY_SEARCH_ENDPOINT, BuildConfig.DEFAULT_SEARCH_ENDPOINT)
            ?: BuildConfig.DEFAULT_SEARCH_ENDPOINT
        adBlockEnabled = prefs.getBoolean(KEY_AD_BLOCK, true)
        hudVisible = prefs.getBoolean(KEY_HUD_VISIBLE, false)
        defaultLiteMode = prefs.getBoolean(KEY_DEFAULT_LITE, false)
    }

    private fun savePreferences() {
        getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            .edit()
            .putString(KEY_SEARCH_PROVIDER, searchProvider.id)
            .putString(KEY_SEARCH_ENDPOINT, searchEndpoint)
            .putBoolean(KEY_AD_BLOCK, adBlockEnabled)
            .putBoolean(KEY_HUD_VISIBLE, hudVisible)
            .putBoolean(KEY_DEFAULT_LITE, defaultLiteMode)
            .apply()
    }

    private class AutocompleteAdapter(
        private val onClick: (LocalSearchSuggestion) -> Unit,
    ) : RecyclerView.Adapter<AutocompleteAdapter.ViewHolder>() {

        private val items = mutableListOf<LocalSearchSuggestion>()

        class ViewHolder(val binding: ItemAutocompleteBinding) :
            RecyclerView.ViewHolder(binding.root)

        fun submit(newItems: List<LocalSearchSuggestion>) {
            items.clear()
            items.addAll(newItems)
            notifyDataSetChanged()
        }

        override fun onCreateViewHolder(parent: ViewGroup, viewType: Int): ViewHolder {
            val binding = ItemAutocompleteBinding.inflate(
                LayoutInflater.from(parent.context),
                parent,
                false,
            )
            return ViewHolder(binding)
        }

        override fun onBindViewHolder(holder: ViewHolder, position: Int) {
            val item = items[position]
            holder.binding.tvSuggestionTitle.text = item.title
            holder.binding.tvSuggestionUrl.text = item.url
            holder.binding.root.setOnClickListener { onClick(item) }
        }

        override fun getItemCount(): Int = items.size
    }

    companion object {
        private const val PREFS_NAME = "kestrel_browser_prefs"
        private const val KEY_SEARCH_PROVIDER = "search_provider"
        private const val KEY_SEARCH_ENDPOINT = "search_endpoint"
        private const val KEY_AD_BLOCK = "ad_block_enabled"
        private const val KEY_HUD_VISIBLE = "hud_visible"
        private const val KEY_DEFAULT_LITE = "default_lite_mode"
        private const val TELEMETRY_POLL_INTERVAL_MS = 3_000L

        // Matches ComponentCallbacks2.TRIM_MEMORY_RUNNING_LOW (10) without compileSdk 35 deprecation warning
        private const val TRIM_LEVEL_FOREGROUND_LOW = 10

        private const val LITE_MEDIA_USER_AGENT =
            "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Mobile Safari/537.36"
    }
}
