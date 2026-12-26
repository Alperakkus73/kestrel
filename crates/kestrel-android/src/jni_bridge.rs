//! Panic-safe JNI entry points matching all 23 `dev.kestrel.browser.KestrelEngine`
//! external methods byte-for-byte.
//!
//! Every exported `Java_dev_kestrel_browser_KestrelEngine_*` symbol:
//! - Wraps execution in [`std::panic::catch_unwind`] so a Rust panic never unwinds across FFI.
//! - Safely validates null/zero handles (`handle == 0`, ARM64 TBI/MTE safe) and null JNI args.
//! - Keeps hot-path `nativeShouldBlockRequest` & `nativeGetCosmeticCss` completely free of
//!   Lite-pipeline mutexes (and zero Rust heap allocations on the adblock check path).
//! - Renders Lite frames directly into caller-owned `java.nio.ByteBuffer` native memory via
//!   `GetDirectBufferAddress` / `GetDirectBufferCapacity` (zero intermediate copies).

#![allow(non_snake_case)]

use std::borrow::Cow;
use std::panic::{catch_unwind, AssertUnwindSafe};

use jni::objects::{JByteBuffer, JObject, JString};
use jni::sys::{jboolean, jfloat, jint, jlong, jstring, JNI_FALSE, JNI_TRUE};
use jni::JNIEnv;

use crate::session::{resource_type_from_code, HybridBrowserSession};
use crate::telemetry::{LiteRenderResultJson, NavigationEnvelope, TapEnvelope};

/// Converts a non-zero `jlong` opaque handle back into a shared `&HybridBrowserSession`.
///
/// Note: Checks `handle == 0` (NOT `handle <= 0`) because Android ARM64 pointer tagging
/// (TBI/MTE) can set top bits on valid heap addresses.
///
/// # Safety
/// `handle` must either be `0` or a live pointer returned by `nativeCreateSession` and not yet
/// destroyed by `nativeDestroySession` (guaranteed by Kotlin's `ReentrantReadWriteLock`).
#[inline]
unsafe fn session_ref<'a>(handle: jlong) -> Option<&'a HybridBrowserSession> {
    if handle == 0 {
        return None;
    }
    let ptr = handle as usize as *const HybridBrowserSession;
    ptr.as_ref()
}

fn read_jstring(env: &mut JNIEnv<'_>, s: &JString<'_>) -> String {
    if s.is_null() {
        return String::new();
    }
    match env.get_string(s) {
        Ok(java_str) => java_str.to_string_lossy().into_owned(),
        Err(err) => {
            tracing::warn!(error = %err, "failed to read JString across JNI");
            String::new()
        }
    }
}

fn to_jstring(env: &JNIEnv<'_>, text: &str) -> jstring {
    match env.new_string(text) {
        Ok(js) => js.into_raw(),
        Err(err) => {
            tracing::error!(error = %err, "failed to allocate Java String across JNI");
            std::ptr::null_mut()
        }
    }
}

#[inline]
fn to_jbool(v: bool) -> jboolean {
    if v {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

// =============================================================================
// Core Lifecycle & Memory (4 JNI entry points)
// =============================================================================

/// 1. `nativeCreateSession (IIFLjava/lang/String;Ljava/lang/String;)J`
#[no_mangle]
pub extern "system" fn Java_dev_kestrel_browser_KestrelEngine_nativeCreateSession<'local>(
    mut env: JNIEnv<'local>,
    _this: JObject<'local>,
    width: jint,
    height: jint,
    dpr: jfloat,
    search_endpoint: JString<'local>,
    cache_dir: JString<'local>,
) -> jlong {
    let result = catch_unwind(AssertUnwindSafe(|| {
        let w = width.max(1) as u32;
        let h = height.max(1) as u32;
        let endpoint = read_jstring(&mut env, &search_endpoint);
        let cache = read_jstring(&mut env, &cache_dir);

        match HybridBrowserSession::new(w, h, dpr, endpoint, cache) {
            Ok(session) => Box::into_raw(Box::new(session)) as usize as jlong,
            Err(err) => {
                tracing::error!(error = %err, "nativeCreateSession failed");
                0
            }
        }
    }));

    result.unwrap_or_else(|_| {
        tracing::error!("panic caught in nativeCreateSession");
        0
    })
}

/// 2. `nativeDestroySession (J)V`
#[no_mangle]
pub extern "system" fn Java_dev_kestrel_browser_KestrelEngine_nativeDestroySession<'local>(
    _env: JNIEnv<'local>,
    _this: JObject<'local>,
    handle: jlong,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if handle == 0 {
            return;
        }
        let ptr = handle as usize as *mut HybridBrowserSession;
        // SAFETY: `ptr` was allocated via `Box::into_raw` in `nativeCreateSession` and
        // Kotlin `KestrelEngine.destroy()` holds `sessionLock.write` and zeroes `sessionHandle`.
        unsafe {
            drop(Box::from_raw(ptr));
        }
    }));
}

/// 3. `nativeTrimMemory (JI)J`
#[no_mangle]
pub extern "system" fn Java_dev_kestrel_browser_KestrelEngine_nativeTrimMemory<'local>(
    _env: JNIEnv<'local>,
    _this: JObject<'local>,
    handle: jlong,
    level: jint,
) -> jlong {
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Caller holds a valid session handle guarded by Kotlin `sessionLock.read`.
        match unsafe { session_ref(handle) } {
            Some(session) => session.trim_memory(level) as jlong,
            None => 0,
        }
    }))
    .unwrap_or(0)
}

/// 4. `nativeGetTelemetryJson (J)Ljava/lang/String;`
#[no_mangle]
pub extern "system" fn Java_dev_kestrel_browser_KestrelEngine_nativeGetTelemetryJson<'local>(
    env: JNIEnv<'local>,
    _this: JObject<'local>,
    handle: jlong,
) -> jstring {
    let json = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Caller holds a valid session handle guarded by Kotlin `sessionLock.read`.
        match unsafe { session_ref(handle) } {
            Some(session) => session.get_telemetry_json(),
            None => "{}".to_string(),
        }
    }))
    .unwrap_or_else(|_| {
        tracing::error!("panic caught in nativeGetTelemetryJson");
        "{}".to_string()
    });

    to_jstring(&env, &json)
}

// =============================================================================
// Hybrid Full-Web Native Rust Interception Hooks — HOT PATH (6 JNI entry points)
// =============================================================================

/// 5. `nativeShouldBlockRequest (JLjava/lang/String;Ljava/lang/String;I)I`
#[no_mangle]
pub extern "system" fn Java_dev_kestrel_browser_KestrelEngine_nativeShouldBlockRequest<'local>(
    mut env: JNIEnv<'local>,
    _this: JObject<'local>,
    handle: jlong,
    url: JString<'local>,
    page_url: JString<'local>,
    resource_type: jint,
) -> jint {
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Caller holds a valid session handle guarded by Kotlin `sessionLock.read`.
        let Some(session) = (unsafe { session_ref(handle) }) else {
            return 0;
        };
        if url.is_null() {
            return 0;
        }
        // Borrow JNI UTF-8 buffer directly without cloning into a Rust String on the hot path.
        let Ok(url_jstr) = env.get_string(&url) else {
            return 0;
        };
        let url_cow: Cow<'_, str> = (&url_jstr).into();

        let page_jstr = if page_url.is_null() {
            None
        } else {
            env.get_string(&page_url).ok()
        };
        let page_cow: Option<Cow<'_, str>> = page_jstr.as_ref().map(Into::into);
        let page_opt = page_cow.as_deref().filter(|s| !s.is_empty());

        session.should_block_request(
            url_cow.as_ref(),
            page_opt,
            resource_type_from_code(resource_type),
        ) as jint
    }))
    .unwrap_or(0)
}

/// 6. `nativeGetCosmeticCss (JLjava/lang/String;)Ljava/lang/String;`
#[no_mangle]
pub extern "system" fn Java_dev_kestrel_browser_KestrelEngine_nativeGetCosmeticCss<'local>(
    mut env: JNIEnv<'local>,
    _this: JObject<'local>,
    handle: jlong,
    url: JString<'local>,
) -> jstring {
    let css = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Caller holds a valid session handle guarded by Kotlin `sessionLock.read`.
        let Some(session) = (unsafe { session_ref(handle) }) else {
            return String::new();
        };
        if url.is_null() {
            return String::new();
        }
        let Ok(url_jstr) = env.get_string(&url) else {
            return String::new();
        };
        let url_cow: Cow<'_, str> = (&url_jstr).into();
        session.get_cosmetic_css(url_cow.as_ref())
    }))
    .unwrap_or_default();

    to_jstring(&env, &css)
}

/// 7. `nativeResolveOmnibox (JLjava/lang/String;Ljava/lang/String;)Ljava/lang/String;`
#[no_mangle]
pub extern "system" fn Java_dev_kestrel_browser_KestrelEngine_nativeResolveOmnibox<'local>(
    mut env: JNIEnv<'local>,
    _this: JObject<'local>,
    handle: jlong,
    input: JString<'local>,
    search_provider: JString<'local>,
) -> jstring {
    let json = catch_unwind(AssertUnwindSafe(|| {
        let input_str = read_jstring(&mut env, &input);
        let provider_str = read_jstring(&mut env, &search_provider);
        // SAFETY: Caller holds a valid session handle guarded by Kotlin `sessionLock.read`.
        match unsafe { session_ref(handle) } {
            Some(session) => session.resolve_omnibox_json(&input_str, &provider_str),
            None => String::new(),
        }
    }))
    .unwrap_or_default();

    to_jstring(&env, &json)
}

/// 8. `nativeRecordVisit (JLjava/lang/String;Ljava/lang/String;)V`
#[no_mangle]
pub extern "system" fn Java_dev_kestrel_browser_KestrelEngine_nativeRecordVisit<'local>(
    mut env: JNIEnv<'local>,
    _this: JObject<'local>,
    handle: jlong,
    url: JString<'local>,
    title: JString<'local>,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Caller holds a valid session handle guarded by Kotlin `sessionLock.read`.
        if let Some(session) = unsafe { session_ref(handle) } {
            let url_str = read_jstring(&mut env, &url);
            let title_str = read_jstring(&mut env, &title);
            session.record_visit(&url_str, &title_str);
        }
    }));
}

/// 9. `nativeSearchLocalJson (JLjava/lang/String;I)Ljava/lang/String;`
#[no_mangle]
pub extern "system" fn Java_dev_kestrel_browser_KestrelEngine_nativeSearchLocalJson<'local>(
    mut env: JNIEnv<'local>,
    _this: JObject<'local>,
    handle: jlong,
    query: JString<'local>,
    limit: jint,
) -> jstring {
    let json = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Caller holds a valid session handle guarded by Kotlin `sessionLock.read`.
        let Some(session) = (unsafe { session_ref(handle) }) else {
            return "[]".to_string();
        };
        let query_str = read_jstring(&mut env, &query);
        let max_items = limit.max(0) as usize;
        session.search_local_json(&query_str, max_items)
    }))
    .unwrap_or_else(|_| "[]".to_string());

    to_jstring(&env, &json)
}

/// 10. `nativeSetAdBlockEnabled (JZ)V`
#[no_mangle]
pub extern "system" fn Java_dev_kestrel_browser_KestrelEngine_nativeSetAdBlockEnabled<'local>(
    _env: JNIEnv<'local>,
    _this: JObject<'local>,
    handle: jlong,
    enabled: jboolean,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Caller holds a valid session handle guarded by Kotlin `sessionLock.read`.
        if let Some(session) = unsafe { session_ref(handle) } {
            session.set_adblock_enabled(enabled != JNI_FALSE);
        }
    }));
}

// =============================================================================
// Tab Metadata Management — Rust-backed ~1 KiB/tab (5 JNI entry points)
// =============================================================================

/// 11. `nativeNewTab (JZ)I`
#[no_mangle]
pub extern "system" fn Java_dev_kestrel_browser_KestrelEngine_nativeNewTab<'local>(
    _env: JNIEnv<'local>,
    _this: JObject<'local>,
    handle: jlong,
    lite_mode: jboolean,
) -> jint {
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Caller holds a valid session handle guarded by Kotlin `sessionLock.read`.
        match unsafe { session_ref(handle) } {
            Some(session) => session.new_tab(lite_mode != JNI_FALSE) as jint,
            None => -1,
        }
    }))
    .unwrap_or(-1)
}

/// 12. `nativeSwitchTab (JI)Z`
#[no_mangle]
pub extern "system" fn Java_dev_kestrel_browser_KestrelEngine_nativeSwitchTab<'local>(
    _env: JNIEnv<'local>,
    _this: JObject<'local>,
    handle: jlong,
    tab_id: jint,
) -> jboolean {
    let switched = catch_unwind(AssertUnwindSafe(|| {
        if tab_id < 0 {
            return false;
        }
        // SAFETY: Caller holds a valid session handle guarded by Kotlin `sessionLock.read`.
        unsafe { session_ref(handle) }.is_some_and(|s| s.switch_tab(tab_id as u32))
    }))
    .unwrap_or(false);

    to_jbool(switched)
}

/// 13. `nativeCloseTab (JI)Z`
#[no_mangle]
pub extern "system" fn Java_dev_kestrel_browser_KestrelEngine_nativeCloseTab<'local>(
    _env: JNIEnv<'local>,
    _this: JObject<'local>,
    handle: jlong,
    tab_id: jint,
) -> jboolean {
    let closed = catch_unwind(AssertUnwindSafe(|| {
        if tab_id < 0 {
            return false;
        }
        // SAFETY: Caller holds a valid session handle guarded by Kotlin `sessionLock.read`.
        unsafe { session_ref(handle) }.is_some_and(|s| s.close_tab(tab_id as u32))
    }))
    .unwrap_or(false);

    to_jbool(closed)
}

/// 14. `nativeSetTabMeta (JILjava/lang/String;Ljava/lang/String;Z)V`
#[no_mangle]
pub extern "system" fn Java_dev_kestrel_browser_KestrelEngine_nativeSetTabMeta<'local>(
    mut env: JNIEnv<'local>,
    _this: JObject<'local>,
    handle: jlong,
    tab_id: jint,
    url: JString<'local>,
    title: JString<'local>,
    lite_mode: jboolean,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if tab_id < 0 {
            return;
        }
        // SAFETY: Caller holds a valid session handle guarded by Kotlin `sessionLock.read`.
        if let Some(session) = unsafe { session_ref(handle) } {
            let url_str = read_jstring(&mut env, &url);
            let title_str = read_jstring(&mut env, &title);
            session.set_tab_meta(tab_id as u32, &url_str, &title_str, lite_mode != JNI_FALSE);
        }
    }));
}

/// 15. `nativeListTabsJson (J)Ljava/lang/String;`
#[no_mangle]
pub extern "system" fn Java_dev_kestrel_browser_KestrelEngine_nativeListTabsJson<'local>(
    env: JNIEnv<'local>,
    _this: JObject<'local>,
    handle: jlong,
) -> jstring {
    let json = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Caller holds a valid session handle guarded by Kotlin `sessionLock.read`.
        match unsafe { session_ref(handle) } {
            Some(session) => session.list_tabs_json(),
            None => "[]".to_string(),
        }
    }))
    .unwrap_or_else(|_| "[]".to_string());

    to_jstring(&env, &json)
}

// =============================================================================
// Zero-Copy Pure-Rust Ultra-Lite Mode Hooks (8 JNI entry points)
// =============================================================================

/// 16. `nativeLiteNavigate (JLjava/lang/String;)Ljava/lang/String;`
#[no_mangle]
pub extern "system" fn Java_dev_kestrel_browser_KestrelEngine_nativeLiteNavigate<'local>(
    mut env: JNIEnv<'local>,
    _this: JObject<'local>,
    handle: jlong,
    input: JString<'local>,
) -> jstring {
    let json = catch_unwind(AssertUnwindSafe(|| {
        let input_str = read_jstring(&mut env, &input);
        // SAFETY: Caller holds a valid session handle guarded by Kotlin `sessionLock.read`.
        match unsafe { session_ref(handle) } {
            Some(session) => session.lite_navigate_json(&input_str),
            None => serde_json::to_string(&NavigationEnvelope::error_fallback(
                input_str,
                "Invalid or destroyed Kestrel session handle",
            ))
            .unwrap_or_else(|_| {
                r#"{"ok":false,"action":"error","error":"Invalid session handle"}"#.to_string()
            }),
        }
    }))
    .unwrap_or_else(|_| {
        tracing::error!("panic caught in nativeLiteNavigate");
        serde_json::to_string(&NavigationEnvelope::error_fallback(
            "",
            "Internal panic recovered during Lite navigation",
        ))
        .unwrap_or_else(|_| r#"{"ok":false,"action":"error","error":"Internal panic"}"#.to_string())
    });

    to_jstring(&env, &json)
}

/// 17. `nativeLiteResize (JIIF)V`
#[no_mangle]
pub extern "system" fn Java_dev_kestrel_browser_KestrelEngine_nativeLiteResize<'local>(
    _env: JNIEnv<'local>,
    _this: JObject<'local>,
    handle: jlong,
    width: jint,
    height: jint,
    dpr: jfloat,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Caller holds a valid session handle guarded by Kotlin `sessionLock.read`.
        if let Some(session) = unsafe { session_ref(handle) } {
            session.lite_resize(width.max(1) as u32, height.max(1) as u32, dpr);
        }
    }));
}

/// 18. `nativeLiteScroll (JFF)V`
#[no_mangle]
pub extern "system" fn Java_dev_kestrel_browser_KestrelEngine_nativeLiteScroll<'local>(
    _env: JNIEnv<'local>,
    _this: JObject<'local>,
    handle: jlong,
    delta_x: jfloat,
    delta_y: jfloat,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Caller holds a valid session handle guarded by Kotlin `sessionLock.read`.
        if let Some(session) = unsafe { session_ref(handle) } {
            session.lite_scroll(delta_x, delta_y);
        }
    }));
}

/// 19. `nativeLiteTap (JFF)Ljava/lang/String;`
#[no_mangle]
pub extern "system" fn Java_dev_kestrel_browser_KestrelEngine_nativeLiteTap<'local>(
    env: JNIEnv<'local>,
    _this: JObject<'local>,
    handle: jlong,
    x: jfloat,
    y: jfloat,
) -> jstring {
    let json = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Caller holds a valid session handle guarded by Kotlin `sessionLock.read`.
        match unsafe { session_ref(handle) } {
            Some(session) => session.lite_tap_json(x, y),
            None => serde_json::to_string(&TapEnvelope::none_fallback())
                .unwrap_or_else(|_| r#"{"ok":true,"navigated":false,"action":"none"}"#.to_string()),
        }
    }))
    .unwrap_or_else(|_| {
        tracing::error!("panic caught in nativeLiteTap");
        serde_json::to_string(&TapEnvelope::none_fallback())
            .unwrap_or_else(|_| r#"{"ok":true,"navigated":false,"action":"none"}"#.to_string())
    });

    to_jstring(&env, &json)
}

/// 20. `nativeLiteBack (J)Z`
#[no_mangle]
pub extern "system" fn Java_dev_kestrel_browser_KestrelEngine_nativeLiteBack<'local>(
    _env: JNIEnv<'local>,
    _this: JObject<'local>,
    handle: jlong,
) -> jboolean {
    let moved = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Caller holds a valid session handle guarded by Kotlin `sessionLock.read`.
        unsafe { session_ref(handle) }.is_some_and(HybridBrowserSession::lite_back)
    }))
    .unwrap_or(false);

    to_jbool(moved)
}

/// 21. `nativeLiteForward (J)Z`
#[no_mangle]
pub extern "system" fn Java_dev_kestrel_browser_KestrelEngine_nativeLiteForward<'local>(
    _env: JNIEnv<'local>,
    _this: JObject<'local>,
    handle: jlong,
) -> jboolean {
    let moved = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Caller holds a valid session handle guarded by Kotlin `sessionLock.read`.
        unsafe { session_ref(handle) }.is_some_and(HybridBrowserSession::lite_forward)
    }))
    .unwrap_or(false);

    to_jbool(moved)
}

/// 22. `nativeLiteRenderIntoBuffer (JLjava/nio/ByteBuffer;II)Ljava/lang/String;`
#[no_mangle]
pub extern "system" fn Java_dev_kestrel_browser_KestrelEngine_nativeLiteRenderIntoBuffer<'local>(
    env: JNIEnv<'local>,
    _this: JObject<'local>,
    handle: jlong,
    direct_buffer: JByteBuffer<'local>,
    buffer_width: jint,
    buffer_height: jint,
) -> jstring {
    let json = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Caller holds a valid session handle guarded by Kotlin `sessionLock.read`.
        let Some(session) = (unsafe { session_ref(handle) }) else {
            return serde_json::to_string(&LiteRenderResultJson::error("Invalid session handle"))
                .unwrap_or_else(|_| r#"{"ok":false}"#.to_string());
        };
        if direct_buffer.is_null() || buffer_width <= 0 || buffer_height <= 0 {
            return serde_json::to_string(&LiteRenderResultJson::error(
                "Null DirectByteBuffer or non-positive dimensions",
            ))
            .unwrap_or_else(|_| r#"{"ok":false}"#.to_string());
        }

        let buf_w = buffer_width as u32;
        let buf_h = buffer_height as u32;
        let Some(required_bytes) = (buf_w as usize)
            .checked_mul(buf_h as usize)
            .and_then(|n| n.checked_mul(4))
        else {
            return serde_json::to_string(&LiteRenderResultJson::error(
                "Framebuffer byte size overflow",
            ))
            .unwrap_or_else(|_| r#"{"ok":false}"#.to_string());
        };

        let ptr = match env.get_direct_buffer_address(&direct_buffer) {
            Ok(p) if !p.is_null() => p,
            _ => {
                return serde_json::to_string(&LiteRenderResultJson::error(
                    "ByteBuffer is not a valid direct buffer",
                ))
                .unwrap_or_else(|_| r#"{"ok":false}"#.to_string());
            }
        };

        let capacity = match env.get_direct_buffer_capacity(&direct_buffer) {
            Ok(cap) if cap >= required_bytes => cap,
            Ok(cap) => {
                return serde_json::to_string(&LiteRenderResultJson::error(format!(
                    "DirectByteBuffer capacity {cap} < required {required_bytes} bytes"
                )))
                .unwrap_or_else(|_| r#"{"ok":false}"#.to_string());
            }
            Err(_) => {
                return serde_json::to_string(&LiteRenderResultJson::error(
                    "Failed to query DirectByteBuffer capacity",
                ))
                .unwrap_or_else(|_| r#"{"ok":false}"#.to_string());
            }
        };

        // SAFETY: `ptr` is a non-null direct JNI buffer address with at least `capacity` valid
        // writable bytes, and `BrowserCanvasView.renderWithDirectBuffer` holds `bufferLock`
        // exclusively for the duration of this JNI call.
        let out_slice = unsafe { std::slice::from_raw_parts_mut(ptr, capacity) };
        session.lite_render_into_slice_json(out_slice, buf_w, buf_h)
    }))
    .unwrap_or_else(|_| {
        tracing::error!("panic caught in nativeLiteRenderIntoBuffer");
        r#"{"ok":false,"error":"Internal panic recovered during Lite render"}"#.to_string()
    });

    to_jstring(&env, &json)
}

/// 23. `nativeLiteRelease (J)V`
#[no_mangle]
pub extern "system" fn Java_dev_kestrel_browser_KestrelEngine_nativeLiteRelease<'local>(
    _env: JNIEnv<'local>,
    _this: JObject<'local>,
    handle: jlong,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Caller holds a valid session handle guarded by Kotlin `sessionLock.read`.
        if let Some(session) = unsafe { session_ref(handle) } {
            session.lite_release();
        }
    }));
}
