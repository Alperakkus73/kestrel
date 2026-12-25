package dev.kestrel.browser

import android.content.Context
import android.content.Intent
import android.content.res.ColorStateList
import android.os.Bundle
import android.view.KeyEvent
import android.view.View
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputMethodManager
import android.widget.Toast
import androidx.activity.OnBackPressedCallback
import androidx.appcompat.app.AppCompatActivity
import androidx.core.content.ContextCompat
import androidx.core.view.ViewCompat
import androidx.core.view.WindowInsetsCompat
import dev.kestrel.browser.databinding.ActivityMainBinding
import java.util.Locale
import java.util.concurrent.ExecutorService
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicBoolean

/**
 * Main mobile shell for Kestrel Browser:
 * - Zero Android WebView; all HTML/CSS/JS/Layout/Paint runs in Rust (`libkestrel_android.so`).
 * - Ergonomic bottom omnibox (URLs + direct Kestrel Global Search) and navigation bar.
 * - Live Performance HUD, Ad-Shield badge, Tab Switcher sheet, and Search Server settings.
 */
class MainActivity : AppCompatActivity(), BrowserCanvasView.InteractionListener {

    private lateinit var binding: ActivityMainBinding
    private val engine = KestrelEngine()

    // Dedicated single-threaded engine queue so every JNI session call is strictly serialized
    // and never stalls Android's UI/RenderThread.
    private val engineExecutor: ExecutorService = Executors.newSingleThreadExecutor { runnable ->
        Thread(runnable, "KestrelEngineThread").apply { isDaemon = true }
    }

    // Scroll coalescing buffer for smooth 60/120Hz touch input
    private val scrollLock = Any()
    private var pendingScrollDx: Float = 0f
    private var pendingScrollDy: Float = 0f
    private val scrollFlushScheduled = AtomicBoolean(false)

    private var currentUrl: String = START_PAGE_URL
    private var adBlockEnabled: Boolean = true
    private var hudVisible: Boolean = true
    private var searchEndpoint: String = BuildConfig.DEFAULT_SEARCH_ENDPOINT
    private var lastFps: Int = 60
    private var pendingExternalUrl: String? = null
    private var viewportInitialized: Boolean = false

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        binding = ActivityMainBinding.inflate(layoutInflater)
        setContentView(binding.root)

        loadPreferences()
        applyWindowInsets()
        bindControls()
        registerBackNavigation()

        binding.browserCanvas.interactionListener = this
        pendingExternalUrl = extractIntentUrl(intent)

        applyHudVisibility()
        applyAdShieldUi(blockedCount = 0)
        updateNavigationButtons(canGoBack = false, canGoForward = false)
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        val url = extractIntentUrl(intent)
        if (!url.isNullOrBlank()) {
            if (viewportInitialized) {
                navigateTo(url)
            } else {
                pendingExternalUrl = url
            }
        }
    }

    override fun onDestroy() {
        engineExecutor.execute { engine.destroy() }
        engineExecutor.shutdown()
        super.onDestroy()
    }

    // -------------------------------------------------------------------------
    // BrowserCanvasView.InteractionListener
    // -------------------------------------------------------------------------

    override fun onViewportReady(logicalWidth: Int, logicalHeight: Int, effectiveDpr: Float) {
        val cacheDirPath = cacheDir.absolutePath
        val initialTarget = pendingExternalUrl ?: if (!viewportInitialized) START_PAGE_URL else null
        pendingExternalUrl = null

        engineExecutor.execute {
            if (!viewportInitialized) {
                viewportInitialized = true
                engine.createSession(
                    width = logicalWidth,
                    height = logicalHeight,
                    dpr = effectiveDpr,
                    searchEndpoint = searchEndpoint,
                    cacheDir = cacheDirPath,
                    adBlockEnabled = adBlockEnabled,
                )
                if (!initialTarget.isNullOrBlank()) {
                    setLoadingState(true)
                    val nav = engine.navigate(initialTarget)
                    renderAndSyncUi(nav)
                    setLoadingState(false)
                } else {
                    renderAndSyncUi()
                }
            } else {
                engine.resize(logicalWidth, logicalHeight, effectiveDpr)
                renderAndSyncUi()
            }
        }
    }

    override fun onScrollDelta(deltaX: Float, deltaY: Float) {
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
                    engine.scroll(dx, dy)
                    renderAndSyncUi(updateOmnibox = false, syncTabs = false)
                }
            }
        }
    }

    override fun onTap(x: Float, y: Float) {
        hideKeyboardAndClearOmniboxFocus()
        engineExecutor.execute {
            val result = engine.tap(x, y)
            if (result.navigated || result.action != "none") {
                setLoadingState(true)
                renderAndSyncUi(result)
                setLoadingState(false)
            } else {
                renderAndSyncUi(updateOmnibox = false, syncTabs = false)
            }
        }
    }

    override fun onFpsUpdated(fps: Int) {
        lastFps = fps
        binding.tvHudFps.text = "$fps fps"
    }

    // -------------------------------------------------------------------------
    // UI Setup & User Actions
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

    private fun bindControls() {
        binding.etOmnibox.setOnEditorActionListener { _, actionId, event ->
            val isEnter = event?.keyCode == KeyEvent.KEYCODE_ENTER && event.action == KeyEvent.ACTION_DOWN
            if (actionId == EditorInfo.IME_ACTION_GO || actionId == EditorInfo.IME_ACTION_SEARCH || isEnter) {
                val query = binding.etOmnibox.text?.toString()?.trim().orEmpty()
                if (query.isNotEmpty()) {
                    hideKeyboardAndClearOmniboxFocus()
                    navigateTo(query)
                }
                true
            } else {
                false
            }
        }

        binding.btnReload.setOnClickListener {
            hideKeyboardAndClearOmniboxFocus()
            engineExecutor.execute {
                setLoadingState(true)
                val nav = engine.reload()
                renderAndSyncUi(nav)
                setLoadingState(false)
            }
        }

        binding.btnBack.setOnClickListener {
            engineExecutor.execute {
                if (engine.back()) {
                    runOnUiThread { binding.browserCanvas.resetZoom() }
                    renderAndSyncUi()
                }
            }
        }

        binding.btnForward.setOnClickListener {
            engineExecutor.execute {
                if (engine.forward()) {
                    runOnUiThread { binding.browserCanvas.resetZoom() }
                    renderAndSyncUi()
                }
            }
        }

        binding.btnAdShield.setOnClickListener {
            adBlockEnabled = !adBlockEnabled
            savePreferences()
            engineExecutor.execute {
                engine.setAdBlockEnabled(adBlockEnabled)
                val snapshot = engine.getMetrics()
                runOnUiThread {
                    applyAdShieldUi(snapshot.metrics.blockedRequests)
                    Toast.makeText(
                        this,
                        if (adBlockEnabled) "Kestrel Ad & Tracker Shield ON" else "Ad & Tracker Shield PAUSED",
                        Toast.LENGTH_SHORT,
                    ).show()
                }
            }
        }

        binding.btnHudToggle.setOnClickListener {
            hudVisible = !hudVisible
            savePreferences()
            applyHudVisibility()
        }

        binding.btnTabs.setOnClickListener {
            engineExecutor.execute {
                val tabs = engine.listTabs().ifEmpty {
                    listOf(
                        TabInfo(
                            id = 0,
                            title = getString(R.string.new_tab_title),
                            url = currentUrl,
                            isActive = true,
                        ),
                    )
                }
                runOnUiThread {
                    TabSwitcherBottomSheet.show(
                        context = this,
                        tabs = tabs,
                        onSelectTab = { tabId ->
                            engineExecutor.execute {
                                if (engine.switchTab(tabId)) {
                                    runOnUiThread { binding.browserCanvas.resetZoom() }
                                    renderAndSyncUi()
                                }
                            }
                        },
                        onCloseTab = { tabId ->
                            engineExecutor.execute {
                                engine.closeTab(tabId)
                                renderAndSyncUi()
                            }
                        },
                        onNewTab = {
                            engineExecutor.execute {
                                engine.newTab()
                                runOnUiThread { binding.browserCanvas.resetZoom() }
                                renderAndSyncUi()
                            }
                        },
                    )
                }
            }
        }

        binding.btnSettings.setOnClickListener {
            SearchSettingsDialog.show(
                context = this,
                currentEndpoint = searchEndpoint,
                adBlockEnabled = adBlockEnabled,
                hudVisible = hudVisible,
            ) { result ->
                val endpointChanged = result.searchEndpoint != searchEndpoint
                searchEndpoint = result.searchEndpoint
                adBlockEnabled = result.adBlockEnabled
                hudVisible = result.hudVisible
                savePreferences()
                applyHudVisibility()

                engineExecutor.execute {
                    if (endpointChanged) {
                        setLoadingState(true)
                        engine.reconfigureSearchEndpoint(searchEndpoint, currentUrl)
                        renderAndSyncUi()
                        setLoadingState(false)
                    } else {
                        engine.setAdBlockEnabled(adBlockEnabled)
                        renderAndSyncUi(updateOmnibox = false, syncTabs = false)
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
                    if (binding.etOmnibox.hasFocus()) {
                        hideKeyboardAndClearOmniboxFocus()
                        return
                    }
                    engineExecutor.execute {
                        val wentBack = engine.back()
                        if (wentBack) {
                            runOnUiThread { binding.browserCanvas.resetZoom() }
                            renderAndSyncUi()
                        } else {
                            runOnUiThread {
                                isEnabled = false
                                onBackPressedDispatcher.onBackPressed()
                            }
                        }
                    }
                }
            },
        )
    }

    private fun navigateTo(input: String) {
        engineExecutor.execute {
            setLoadingState(true)
            runOnUiThread { binding.browserCanvas.resetZoom() }
            val result = engine.navigate(input)
            renderAndSyncUi(result)
            setLoadingState(false)
        }
    }

    /**
     * Pulls the current Rust RGBA framebuffer and telemetry snapshot on the engine thread,
     * uploads pixels to `BrowserCanvasView`, and synchronizes Chrome UI on the main thread.
     */
    private fun renderAndSyncUi(
        navResult: NavigationResult? = null,
        updateOmnibox: Boolean = true,
        syncTabs: Boolean = true,
    ) {
        val t0 = System.nanoTime()
        val rgba = engine.renderRgba()
        val renderBridgeMs = (System.nanoTime() - t0) / 1_000_000.0
        val snapshot = engine.getMetrics()
        val tabs = if (syncTabs) engine.listTabs() else emptyList()
        val activeTab = tabs.firstOrNull { it.isActive } ?: tabs.firstOrNull()

        val (physW, physH) = binding.browserCanvas.getPhysicalFramebufferSize()
        val (logW, logH) = binding.browserCanvas.getLogicalSize()

        val (frameW, frameH) = when {
            snapshot.width > 0 && snapshot.height > 0 &&
                rgba.size == snapshot.width * snapshot.height * 4 -> snapshot.width to snapshot.height
            navResult != null && navResult.width > 0 && navResult.height > 0 &&
                rgba.size == navResult.width * navResult.height * 4 -> navResult.width to navResult.height
            physW > 0 && physH > 0 && rgba.size == physW * physH * 4 -> physW to physH
            logW > 0 && logH > 0 && rgba.size == logW * logH * 4 -> logW to logH
            else -> physW to physH
        }

        if (rgba.isNotEmpty() && frameW > 0 && frameH > 0) {
            binding.browserCanvas.presentRgbaFrame(frameW, frameH, rgba)
        }

        val resolvedUrl = navResult?.url?.takeIf { it.isNotBlank() }
            ?: snapshot.url.takeIf { it.isNotBlank() }
            ?: activeTab?.url?.takeIf { it.isNotBlank() }
            ?: currentUrl
        val metrics = if (navResult != null && navResult.metrics.totalPipelineMs > 0.0) {
            navResult.metrics
        } else {
            snapshot.metrics
        }
        val canBack = navResult?.canGoBack ?: snapshot.canGoBack ?: activeTab?.canGoBack
        val canForward = navResult?.canGoForward ?: snapshot.canGoForward ?: activeTab?.canGoForward
        val tabCount = snapshot.tabCount ?: tabs.size.takeIf { it > 0 }

        runOnUiThread {
            currentUrl = resolvedUrl
            if (updateOmnibox && !binding.etOmnibox.hasFocus()) {
                val displayText = if (resolvedUrl == START_PAGE_URL) "" else resolvedUrl
                if (binding.etOmnibox.text?.toString() != displayText) {
                    binding.etOmnibox.setText(displayText)
                }
            }
            updateSecurityIcon(resolvedUrl)
            if (canBack != null && canForward != null) {
                updateNavigationButtons(canBack, canForward)
            }
            applyAdShieldUi(metrics.blockedRequests)
            if (tabCount != null) {
                binding.tvTabCount.text = tabCount.coerceAtLeast(1).toString()
            }
            updateHud(metrics, renderBridgeMs)

            if (navResult != null && !navResult.ok && !navResult.error.isNullOrBlank()) {
                Toast.makeText(this, navResult.error, Toast.LENGTH_SHORT).show()
            }
        }
    }

    private fun updateHud(metrics: PageMetrics, jniCopyMs: Double) {
        val ramStr = String.format(Locale.US, "%.1f MB", metrics.memoryMb)
        binding.tvHudRam.text = "RAM     : $ramStr"
        binding.tvHudParseLayout.text = String.format(
            Locale.US,
            "Parse   : %.1fms | Layout: %.1fms",
            metrics.parseMs,
            metrics.layoutMs,
        )
        binding.tvHudPaintFetch.text = String.format(
            Locale.US,
            "Paint   : %.1fms | Fetch : %.1fms",
            metrics.paintMs,
            metrics.fetchMs,
        )
        binding.tvHudDomBlocked.text = String.format(
            Locale.US,
            "DOM     : %-5d | Shield: %d",
            metrics.domNodes,
            metrics.blockedRequests,
        )
        binding.tvHudEngineMode.text = if (KestrelEngine.isNativeLoaded) {
            String.format(Locale.US, "Engine  : Rust JNI (%.1fms copy)", jniCopyMs)
        } else {
            "Engine  : Fallback (.so missing)"
        }
        binding.tvHudFps.text = "$lastFps fps"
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

    private fun updateSecurityIcon(url: String) {
        val isHttps = url.startsWith("https://", ignoreCase = true)
        binding.ivSecurityIcon.setImageResource(
            if (isHttps) R.drawable.ic_lock else R.drawable.ic_search,
        )
    }

    private fun updateNavigationButtons(canGoBack: Boolean, canGoForward: Boolean) {
        binding.btnBack.isEnabled = canGoBack
        binding.btnBack.alpha = if (canGoBack) 1.0f else 0.35f
        binding.btnForward.isEnabled = canGoForward
        binding.btnForward.alpha = if (canGoForward) 1.0f else 0.35f
    }

    private fun setLoadingState(loading: Boolean) {
        runOnUiThread {
            binding.progressLoading.visibility = if (loading) View.VISIBLE else View.GONE
        }
    }

    private fun hideKeyboardAndClearOmniboxFocus() {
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

    private fun loadPreferences() {
        val prefs = getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
        searchEndpoint = prefs.getString(KEY_SEARCH_ENDPOINT, BuildConfig.DEFAULT_SEARCH_ENDPOINT)
            ?: BuildConfig.DEFAULT_SEARCH_ENDPOINT
        adBlockEnabled = prefs.getBoolean(KEY_AD_BLOCK, true)
        hudVisible = prefs.getBoolean(KEY_HUD_VISIBLE, true)
    }

    private fun savePreferences() {
        getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            .edit()
            .putString(KEY_SEARCH_ENDPOINT, searchEndpoint)
            .putBoolean(KEY_AD_BLOCK, adBlockEnabled)
            .putBoolean(KEY_HUD_VISIBLE, hudVisible)
            .apply()
    }

    companion object {
        private const val START_PAGE_URL = "kestrel://start"
        private const val PREFS_NAME = "kestrel_browser_prefs"
        private const val KEY_SEARCH_ENDPOINT = "search_endpoint"
        private const val KEY_AD_BLOCK = "ad_block_enabled"
        private const val KEY_HUD_VISIBLE = "hud_visible"
    }
}
