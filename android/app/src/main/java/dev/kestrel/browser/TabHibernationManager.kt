package dev.kestrel.browser

import android.os.Bundle

/**
 * Aggressive Single-WebView Tab Hibernation Manager.
 *
 * MEMORY INVARIANT:
 * - At most ONE live `WebView` exists across all open tabs at any moment.
 * - Background tabs retain ONLY lightweight metadata + their serialized `Bundle` from
 *   `WebView.saveState(bundle)` (~10-50 KB) while their `WebView` is immediately destroyed
 *   (~0 MB RAM per background tab!).
 * - Keeps tab metadata mirrored in Rust via `nativeNewTab`, `nativeSwitchTab`, `nativeCloseTab`,
 *   and `nativeSetTabMeta` (~1 KB per tab).
 */
class TabHibernationManager {

    data class ManagedTab(
        val id: Int,
        var url: String = KestrelEngine.START_PAGE_URL,
        var title: String = "Kestrel Start",
        var liteMode: Boolean = false,
        var desktopMode: Boolean = false,
        var savedWebViewState: Bundle? = null,
        var isHibernated: Boolean = false,
        var blockedCount: Int = 0,
        var canGoBack: Boolean = false,
        var canGoForward: Boolean = false,
    ) {
        val isStartPage: Boolean
            get() = url.isBlank() || url.equals(KestrelEngine.START_PAGE_URL, ignoreCase = true)
    }

    private val tabs = mutableListOf<ManagedTab>()
    private var nextLocalId: Int = 1
    private var activeTabId: Int = 0

    init {
        tabs.add(ManagedTab(id = 0))
        activeTabId = 0
    }

    fun activeTab(): ManagedTab {
        return tabs.firstOrNull { it.id == activeTabId }
            ?: tabs.firstOrNull()
            ?: ManagedTab(id = 0).also {
                tabs.add(it)
                activeTabId = it.id
            }
    }

    fun getTab(tabId: Int): ManagedTab? = tabs.firstOrNull { it.id == tabId }

    fun tabCount(): Int = tabs.size

    fun hibernatedCount(): Int = tabs.count { it.id != activeTabId && it.isHibernated }

    /**
     * Hibernates a tab by saving its WebView state Bundle and marking it hibernated.
     */
    fun hibernateTab(tabId: Int, savedState: Bundle?) {
        val tab = getTab(tabId) ?: return
        if (!tab.isStartPage && !tab.liteMode) {
            if (savedState != null && !savedState.isEmpty) {
                tab.savedWebViewState = savedState
            }
            tab.isHibernated = true
        } else {
            tab.savedWebViewState = null
            tab.isHibernated = false
        }
    }

    fun markActiveRestored(tabId: Int) {
        getTab(tabId)?.isHibernated = false
    }

    /**
     * Creates a new tab (using the Rust-assigned ID when available, or a monotonic local fallback ID)
     * and switches active focus to it.
     */
    fun createTab(rustTabId: Int, liteMode: Boolean): ManagedTab {
        val id = if (rustTabId >= 0 && tabs.none { it.id == rustTabId }) {
            rustTabId
        } else {
            while (tabs.any { it.id == nextLocalId }) {
                nextLocalId++
            }
            nextLocalId++
        }
        val tab = ManagedTab(
            id = id,
            url = KestrelEngine.START_PAGE_URL,
            title = "Kestrel Start",
            liteMode = liteMode,
            isHibernated = false,
        )
        tabs.add(tab)
        activeTabId = tab.id
        return tab
    }

    /**
     * Switches the active tab ID if the target tab exists.
     */
    fun switchTab(tabId: Int): ManagedTab? {
        val target = getTab(tabId) ?: return null
        activeTabId = target.id
        return target
    }

    /**
     * Closes a tab and frees its saved WebView state Bundle. If the last tab is closed,
     * resets it cleanly to a fresh Start Page tab so there is always at least 1 tab.
     */
    fun closeTab(tabId: Int): ManagedTab {
        val index = tabs.indexOfFirst { it.id == tabId }
        if (index < 0) return activeTab()

        if (tabs.size == 1) {
            val sole = tabs[0]
            sole.url = KestrelEngine.START_PAGE_URL
            sole.title = "Kestrel Start"
            sole.savedWebViewState = null
            sole.isHibernated = false
            sole.blockedCount = 0
            sole.canGoBack = false
            sole.canGoForward = false
            activeTabId = sole.id
            return sole
        }

        val removed = tabs.removeAt(index)
        removed.savedWebViewState = null

        if (activeTabId == tabId) {
            val nextIndex = (index - 1).coerceAtLeast(0).coerceAtMost(tabs.lastIndex)
            activeTabId = tabs[nextIndex].id
        }
        return activeTab()
    }

    fun updateActiveMeta(
        url: String? = null,
        title: String? = null,
        liteMode: Boolean? = null,
        desktopMode: Boolean? = null,
        canGoBack: Boolean? = null,
        canGoForward: Boolean? = null,
        blockedCount: Int? = null,
    ): ManagedTab {
        val tab = activeTab()
        if (url != null) tab.url = url
        if (title != null) tab.title = title.ifBlank { if (tab.isStartPage) "Kestrel Start" else tab.url }
        if (liteMode != null) tab.liteMode = liteMode
        if (desktopMode != null) tab.desktopMode = desktopMode
        if (canGoBack != null) tab.canGoBack = canGoBack
        if (canGoForward != null) tab.canGoForward = canGoForward
        if (blockedCount != null) tab.blockedCount = blockedCount
        return tab
    }

    fun clearSavedState(tabId: Int) {
        getTab(tabId)?.let {
            it.savedWebViewState = null
            it.isHibernated = false
        }
    }

    fun toTabInfoList(): List<TabInfo> {
        return tabs.map { tab ->
            TabInfo(
                id = tab.id,
                title = tab.title.ifBlank { if (tab.isStartPage) "Kestrel Start" else tab.url },
                url = tab.url.ifBlank { KestrelEngine.START_PAGE_URL },
                isActive = tab.id == activeTabId,
                liteMode = tab.liteMode,
                isHibernated = tab.id != activeTabId && tab.isHibernated,
                canGoBack = tab.canGoBack,
                canGoForward = tab.canGoForward,
                blockedRequests = tab.blockedCount,
            )
        }
    }
}
