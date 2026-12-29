package dev.kestrel.browser

import org.json.JSONArray
import org.json.JSONObject
import java.io.BufferedReader
import java.io.FileReader
import java.net.URLEncoder
import java.nio.charset.StandardCharsets

/**
 * Supported global search providers for Kestrel's hybrid Omnibox.
 */
enum class SearchProvider(
    val id: String,
    val displayName: String,
    private val searchUrlTemplate: String,
) {
    KESTREL("kestrel", "Kestrel Rust Search", ""),
    DUCKDUCKGO("duckduckgo", "DuckDuckGo", "https://duckduckgo.com/?q=%s"),
    BRAVE("brave", "Brave Search", "https://search.brave.com/search?q=%s"),
    MOJEEK("mojeek", "Mojeek", "https://www.mojeek.com/search?q=%s"),
    STARTPAGE("startpage", "Startpage", "https://www.startpage.com/sp/search?query=%s"),
    GOOGLE("google", "Google", "https://www.google.com/search?q=%s");

    fun buildQueryUrl(query: String, kestrelEndpoint: String = ""): String {
        val encoded = URLEncoder.encode(query, StandardCharsets.UTF_8.name())
        if (this == KESTREL) {
            val base = kestrelEndpoint.trim().trimEnd('/')
            if (base.startsWith("http://") || base.startsWith("https://")) {
                return "$base/search?q=$encoded"
            }
            return DUCKDUCKGO.buildQueryUrl(query)
        }
        return searchUrlTemplate.replace("%s", encoded)
    }

    companion object {
        fun fromId(id: String?): SearchProvider =
            entries.firstOrNull { it.id.equals(id, ignoreCase = true) } ?: DUCKDUCKGO
    }
}

/**
 * Process + Rust hybrid telemetry parsed from `nativeGetTelemetryJson`.
 */
data class TelemetrySnapshot(
    val rssKb: Long = 0L,
    val rssMb: Double = 0.0,
    val rustBytes: Long = 0L,
    val blockedTotal: Long = 0L,
    val estSavedKb: Long = 0L,
    val activeTabId: Int = 0,
    val tabCount: Int = 1,
    val liteActive: Boolean = false,
) {
    val rustKb: Double
        get() = rustBytes.toDouble() / 1024.0

    val rustMb: Double
        get() = rustBytes.toDouble() / (1024.0 * 1024.0)

    companion object {
        fun parse(json: String): TelemetrySnapshot {
            val procRssKb = ProcessMemoryReader.readVmRssKb()
            if (json.isBlank()) {
                return TelemetrySnapshot(
                    rssKb = procRssKb,
                    rssMb = procRssKb.toDouble() / 1024.0,
                )
            }
            return try {
                val obj = JSONObject(json)
                val parsedRssKb = obj.optLong("rss_kb", 0L).let { if (it > 0L) it else procRssKb }
                val parsedRssMb = obj.optDouble("rss_mb", -1.0).let {
                    if (it > 0.0) it else parsedRssKb.toDouble() / 1024.0
                }
                TelemetrySnapshot(
                    rssKb = parsedRssKb,
                    rssMb = parsedRssMb,
                    rustBytes = obj.optLong("rust_bytes", 0L),
                    blockedTotal = obj.optLong("blocked_total", 0L),
                    estSavedKb = obj.optLong("est_saved_kb", 0L),
                    activeTabId = obj.optInt("active_tab_id", 0),
                    tabCount = obj.optInt("tab_count", 1).coerceAtLeast(1),
                    liteActive = obj.optBoolean("lite_active", false),
                )
            } catch (_: Exception) {
                TelemetrySnapshot(
                    rssKb = procRssKb,
                    rssMb = procRssKb.toDouble() / 1024.0,
                )
            }
        }
    }
}

/**
 * Omnibox classification + tracking-parameter stripping result parsed from `nativeResolveOmnibox`.
 */
data class OmniboxResolution(
    val action: String = "url",
    val url: String = "",
    val query: String = "",
    val strippedTrackers: Int = 0,
    val usedKestrelSearch: Boolean = false,
) {
    companion object {
        fun parse(json: String): OmniboxResolution? {
            if (json.isBlank()) return null
            return try {
                val obj = JSONObject(json)
                val url = obj.optString("url", "")
                if (url.isBlank()) return null
                OmniboxResolution(
                    action = obj.optString("action", "url"),
                    url = url,
                    query = obj.optString("query", ""),
                    strippedTrackers = obj.optInt("stripped_trackers", 0),
                    usedKestrelSearch = obj.optBoolean("used_kestrel_search", false),
                )
            } catch (_: Exception) {
                null
            }
        }
    }
}

/**
 * Offline local history/bookmark autocomplete item parsed from `nativeSearchLocalJson`.
 */
data class LocalSearchSuggestion(
    val url: String,
    val title: String,
    val visitCount: Int = 1,
    val isBookmark: Boolean = false,
) {
    companion object {
        fun parseList(json: String): List<LocalSearchSuggestion> {
            if (json.isBlank()) return emptyList()
            return try {
                val trimmed = json.trim()
                val arr = if (trimmed.startsWith("[")) {
                    JSONArray(trimmed)
                } else {
                    JSONObject(trimmed).optJSONArray("results")
                        ?: JSONObject(trimmed).optJSONArray("items")
                        ?: JSONArray()
                }
                buildList(arr.length()) {
                    for (i in 0 until arr.length()) {
                        val obj = arr.optJSONObject(i) ?: continue
                        val url = obj.optString("url", "")
                        if (url.isBlank()) continue
                        add(
                            LocalSearchSuggestion(
                                url = url,
                                title = obj.optString("title", "").ifBlank { url },
                                visitCount = obj.optInt("visit_count", obj.optInt("visits", 1)),
                                isBookmark = obj.optBoolean("is_bookmark", false),
                            ),
                        )
                    }
                }
            } catch (_: Exception) {
                emptyList()
            }
        }
    }
}

/**
 * Per-page telemetry mirroring Rust `kestrel_types::PageMetrics` (used in Ultra-Lite Pure-Rust mode).
 */
data class PageMetrics(
    val fetchMs: Double = 0.0,
    val parseMs: Double = 0.0,
    val styleMs: Double = 0.0,
    val layoutMs: Double = 0.0,
    val paintMs: Double = 0.0,
    val jsMs: Double = 0.0,
    val blockedRequests: Int = 0,
    val domNodes: Int = 0,
    val estimatedMemoryBytes: Long = 0L,
) {
    val memoryMb: Double
        get() = estimatedMemoryBytes.toDouble() / (1024.0 * 1024.0)

    val totalPipelineMs: Double
        get() = fetchMs + parseMs + styleMs + layoutMs + paintMs + jsMs

    companion object {
        fun fromJson(obj: JSONObject?): PageMetrics {
            if (obj == null) return PageMetrics()
            return PageMetrics(
                fetchMs = obj.optDouble("fetch_ms", obj.optDouble("fetchMs", 0.0)),
                parseMs = obj.optDouble("parse_ms", obj.optDouble("parseMs", 0.0)),
                styleMs = obj.optDouble("style_ms", obj.optDouble("styleMs", 0.0)),
                layoutMs = obj.optDouble("layout_ms", obj.optDouble("layoutMs", 0.0)),
                paintMs = obj.optDouble("paint_ms", obj.optDouble("paintMs", 0.0)),
                jsMs = obj.optDouble("js_ms", obj.optDouble("jsMs", 0.0)),
                blockedRequests = obj.optInt("blocked_requests", obj.optInt("blockedRequests", 0)),
                domNodes = obj.optInt("dom_nodes", obj.optInt("domNodes", 0)),
                estimatedMemoryBytes = obj.optLong(
                    "estimated_memory_bytes",
                    obj.optLong("estimatedMemoryBytes", 0L),
                ),
            )
        }
    }
}

/**
 * Structured result parsed from JSON returned by `nativeLiteNavigate` and `nativeLiteTap`.
 */
data class NavigationResult(
    val ok: Boolean = true,
    val url: String = "",
    val title: String = "",
    val statusCode: Int = 200,
    val action: String = "navigated",
    val hitLink: String? = null,
    val navigated: Boolean = true,
    val canGoBack: Boolean? = null,
    val canGoForward: Boolean? = null,
    val width: Int = 0,
    val height: Int = 0,
    val metrics: PageMetrics = PageMetrics(),
    val error: String? = null,
    val mediaUrl: String? = null,
    val mediaPoster: String? = null,
    val mediaTitle: String? = null,
    val inputName: String? = null,
    val inputValue: String? = null,
    val inputPlaceholder: String? = null,
    val formAction: String? = null,
) {
    companion object {
        private fun optNullableString(obj: JSONObject, key: String): String? {
            if (!obj.has(key) || obj.isNull(key)) return null
            return obj.optString(key, "").takeIf { it.isNotBlank() }
        }

        fun parse(json: String): NavigationResult {
            if (json.isBlank()) {
                return NavigationResult(ok = false, navigated = false, error = "Empty engine response")
            }
            return try {
                val root = JSONObject(json)
                val nestedNav = root.optJSONObject("navigation")
                val target = nestedNav ?: root
                val metricsObj = target.optJSONObject("metrics") ?: root.optJSONObject("metrics") ?: target

                val resolvedUrl = target.optString("final_url")
                    .ifEmpty { target.optString("url", "") }
                val hitLink = optNullableString(root, "hit_link")
                val didNavigate = if (root.has("navigated")) {
                    root.optBoolean("navigated", false)
                } else {
                    true
                }
                val errVal = target.optString("error", "")
                    .ifEmpty { root.optString("error", "") }
                    .takeIf { it.isNotBlank() && it != "null" }

                val action = when {
                    root.has("action") -> root.optString("action", "navigated")
                    root.has("navigated") && !didNavigate && hitLink == null -> "none"
                    hitLink != null -> "link"
                    errVal != null -> "error"
                    else -> "navigated"
                }

                val canBack = when {
                    target.has("can_go_back") -> target.optBoolean("can_go_back")
                    root.has("can_go_back") -> root.optBoolean("can_go_back")
                    else -> null
                }
                val canFwd = when {
                    target.has("can_go_forward") -> target.optBoolean("can_go_forward")
                    root.has("can_go_forward") -> root.optBoolean("can_go_forward")
                    else -> null
                }

                NavigationResult(
                    ok = target.optBoolean("ok", errVal == null),
                    url = resolvedUrl,
                    title = target.optString("title", ""),
                    statusCode = target.optInt("status_code", 200),
                    action = action,
                    hitLink = hitLink,
                    navigated = didNavigate,
                    canGoBack = canBack,
                    canGoForward = canFwd,
                    width = target.optInt("width", root.optInt("width", 0)),
                    height = target.optInt("height", root.optInt("height", 0)),
                    metrics = PageMetrics.fromJson(metricsObj),
                    error = errVal,
                    mediaUrl = optNullableString(root, "media_url"),
                    mediaPoster = optNullableString(root, "media_poster"),
                    mediaTitle = optNullableString(root, "media_title"),
                    inputName = optNullableString(root, "input_name"),
                    inputValue = if (root.has("input_value") && !root.isNull("input_value")) {
                        root.optString("input_value", "")
                    } else {
                        null
                    },
                    inputPlaceholder = optNullableString(root, "input_placeholder"),
                    formAction = optNullableString(root, "form_action"),
                )
            } catch (e: Exception) {
                NavigationResult(
                    ok = false,
                    navigated = false,
                    action = "error",
                    error = "Invalid engine JSON: ${e.message}",
                )
            }
        }
    }
}

/**
 * Zero-copy DirectByteBuffer render response parsed from `nativeLiteRenderIntoBuffer`.
 */
data class LiteRenderResult(
    val ok: Boolean = false,
    val width: Int = 0,
    val height: Int = 0,
    val metrics: PageMetrics = PageMetrics(),
) {
    companion object {
        fun parse(json: String): LiteRenderResult {
            if (json.isBlank()) return LiteRenderResult()
            return try {
                val obj = JSONObject(json)
                LiteRenderResult(
                    ok = obj.optBoolean("ok", false),
                    width = obj.optInt("width", 0),
                    height = obj.optInt("height", 0),
                    metrics = PageMetrics.fromJson(obj.optJSONObject("metrics") ?: obj),
                )
            } catch (_: Exception) {
                LiteRenderResult()
            }
        }
    }
}

/**
 * Tab descriptor item mirroring Rust `nativeListTabsJson` + local hibernation state.
 */
data class TabInfo(
    val id: Int,
    val title: String,
    val url: String,
    val isActive: Boolean,
    val liteMode: Boolean = false,
    val isHibernated: Boolean = false,
    val canGoBack: Boolean = false,
    val canGoForward: Boolean = false,
    val blockedRequests: Int = 0,
) {
    companion object {
        fun parseList(json: String): List<TabInfo> {
            if (json.isBlank()) return emptyList()
            return try {
                val trimmed = json.trim()
                val arr = if (trimmed.startsWith("[")) {
                    JSONArray(trimmed)
                } else {
                    JSONObject(trimmed).optJSONArray("tabs") ?: JSONArray()
                }
                buildList(arr.length()) {
                    for (i in 0 until arr.length()) {
                        val obj = arr.optJSONObject(i) ?: continue
                        add(
                            TabInfo(
                                id = obj.optInt("id", i),
                                title = obj.optString("title").ifBlank { "Kestrel Start" },
                                url = obj.optString("url", "kestrel://start"),
                                isActive = obj.optBoolean("active", obj.optBoolean("is_active", false)),
                                liteMode = obj.optBoolean("lite_mode", obj.optBoolean("liteMode", false)),
                                isHibernated = obj.optBoolean("hibernated", false),
                                canGoBack = obj.optBoolean("can_go_back", false),
                                canGoForward = obj.optBoolean("can_go_forward", false),
                                blockedRequests = obj.optInt("blocked_requests", 0),
                            ),
                        )
                    }
                }
            } catch (_: Exception) {
                emptyList()
            }
        }
    }
}

/**
 * Lightweight zero-dependency reader for the process's real Linux `VmRSS` from `/proc/self/status`.
 */
object ProcessMemoryReader {
    fun readVmRssKb(): Long {
        return try {
            BufferedReader(FileReader("/proc/self/status")).use { reader ->
                var line: String?
                while (reader.readLine().also { line = it } != null) {
                    val current = line ?: continue
                    if (current.startsWith("VmRSS:")) {
                        val parts = current.substringAfter("VmRSS:").trim().split(Regex("\\s+"))
                        val kb = parts.firstOrNull()?.toLongOrNull()
                        if (kb != null) return kb
                    }
                }
                0L
            }
        } catch (_: Exception) {
            0L
        }
    }
}
