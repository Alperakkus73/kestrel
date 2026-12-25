//! Panic-safe JNI entry points matching `dev.kestrel.browser.KestrelEngine` byte-for-byte.
//!
//! Every exported `Java_dev_kestrel_browser_KestrelEngine_*` function:
//! - Wraps execution in [`std::panic::catch_unwind`] so a Rust panic can never unwind across FFI.
//! - Safely validates null/zero session handles (`handle == 0`) and null `JString` arguments.
//! - Manages native session lifetime cleanly via `Box::into_raw` / `Box::from_raw`.

#![allow(non_snake_case)]

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Once;

use jni::objects::{JObject, JString};
use jni::sys::{jboolean, jbyteArray, jfloat, jint, jlong, jstring, JNI_FALSE, JNI_TRUE};
use jni::JNIEnv;

use crate::session::BrowserSession;
use crate::telemetry::{NavigationEnvelope, TapEnvelope};

static INIT_TRACING: Once = Once::new();

fn init_logging_once() {
    INIT_TRACING.call_once(|| {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn,kestrel=info")),
            )
            .with_ansi(false)
            .try_init();
    });
}

/// Converts a non-zero `jlong` opaque handle back into a shared `&BrowserSession`.
///
/// Note: We intentionally check `handle == 0` (NOT `handle <= 0`) because Android ARM64
/// pointer tagging (TBI/MTE) can set top bits on valid heap addresses.
///
/// # Safety
/// `handle` must either be `0` or a live pointer previously returned by
/// `Java_dev_kestrel_browser_KestrelEngine_nativeCreateSession` and not yet destroyed.
#[inline]
unsafe fn session_ref<'a>(handle: jlong) -> Option<&'a BrowserSession> {
    if handle == 0 {
        return None;
    }
    let ptr = handle as usize as *const BrowserSession;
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

fn to_jbyte_array(env: &JNIEnv<'_>, bytes: &[u8]) -> jbyteArray {
    match env.byte_array_from_slice(bytes) {
        Ok(arr) => arr.into_raw(),
        Err(err) => {
            tracing::error!(error = %err, "failed to allocate Java byte[] across JNI");
            std::ptr::null_mut()
        }
    }
}

// =============================================================================
// 1. nativeCreateSession (IIFLjava/lang/String;Ljava/lang/String;)J
// =============================================================================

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
        init_logging_once();
        let w = width.max(1) as u32;
        let h = height.max(1) as u32;
        let endpoint = read_jstring(&mut env, &search_endpoint);
        let cache = read_jstring(&mut env, &cache_dir);

        match BrowserSession::new(w, h, dpr, endpoint, cache) {
            Ok(session) => Box::into_raw(Box::new(session)) as usize as jlong,
            Err(err) => {
                tracing::error!(error = %err, "nativeCreateSession failed");
                0
            }
        }
    }));

    match result {
        Ok(handle) => handle,
        Err(_) => {
            tracing::error!("panic caught in nativeCreateSession");
            0
        }
    }
}

// =============================================================================
// 2. nativeDestroySession (J)V
// =============================================================================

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
        let ptr = handle as usize as *mut BrowserSession;
        // SAFETY: `ptr` was created via `Box::into_raw` in `nativeCreateSession` and
        // Android's `KestrelEngine` guards destruction under `sessionLock` and zeroes `sessionHandle`.
        unsafe {
            drop(Box::from_raw(ptr));
        }
    }));
}

// =============================================================================
// 3. nativeNavigate (JLjava/lang/String;)Ljava/lang/String;
// =============================================================================

#[no_mangle]
pub extern "system" fn Java_dev_kestrel_browser_KestrelEngine_nativeNavigate<'local>(
    mut env: JNIEnv<'local>,
    _this: JObject<'local>,
    handle: jlong,
    input: JString<'local>,
) -> jstring {
    let json = catch_unwind(AssertUnwindSafe(|| {
        let input_str = read_jstring(&mut env, &input);
        // SAFETY: Caller holds a valid session handle guarded by Kotlin `sessionLock`.
        match unsafe { session_ref(handle) } {
            Some(session) => session.navigate_json(&input_str),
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
        tracing::error!("panic caught in nativeNavigate");
        serde_json::to_string(&NavigationEnvelope::error_fallback(
            "",
            "Internal panic recovered during navigation",
        ))
        .unwrap_or_else(|_| r#"{"ok":false,"action":"error","error":"Internal panic"}"#.to_string())
    });

    to_jstring(&env, &json)
}

// =============================================================================
// 4. nativeResize (JIIF)V
// =============================================================================

#[no_mangle]
pub extern "system" fn Java_dev_kestrel_browser_KestrelEngine_nativeResize<'local>(
    _env: JNIEnv<'local>,
    _this: JObject<'local>,
    handle: jlong,
    width: jint,
    height: jint,
    dpr: jfloat,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Caller holds a valid session handle guarded by Kotlin `sessionLock`.
        if let Some(session) = unsafe { session_ref(handle) } {
            session.resize(width.max(1) as u32, height.max(1) as u32, dpr);
        }
    }));
}

// =============================================================================
// 5. nativeScroll (JFF)V
// =============================================================================

#[no_mangle]
pub extern "system" fn Java_dev_kestrel_browser_KestrelEngine_nativeScroll<'local>(
    _env: JNIEnv<'local>,
    _this: JObject<'local>,
    handle: jlong,
    delta_x: jfloat,
    delta_y: jfloat,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Caller holds a valid session handle guarded by Kotlin `sessionLock`.
        if let Some(session) = unsafe { session_ref(handle) } {
            session.scroll(delta_x, delta_y);
        }
    }));
}

// =============================================================================
// 6. nativeTap (JFF)Ljava/lang/String;
// =============================================================================

#[no_mangle]
pub extern "system" fn Java_dev_kestrel_browser_KestrelEngine_nativeTap<'local>(
    env: JNIEnv<'local>,
    _this: JObject<'local>,
    handle: jlong,
    x: jfloat,
    y: jfloat,
) -> jstring {
    let json = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Caller holds a valid session handle guarded by Kotlin `sessionLock`.
        match unsafe { session_ref(handle) } {
            Some(session) => session.tap_json(x, y),
            None => serde_json::to_string(&TapEnvelope::none_fallback())
                .unwrap_or_else(|_| r#"{"ok":false,"navigated":false,"action":"none"}"#.to_string()),
        }
    }))
    .unwrap_or_else(|_| {
        tracing::error!("panic caught in nativeTap");
        serde_json::to_string(&TapEnvelope::none_fallback())
            .unwrap_or_else(|_| r#"{"ok":false,"navigated":false,"action":"none"}"#.to_string())
    });

    to_jstring(&env, &json)
}

// =============================================================================
// 7. nativeBack (J)Z
// =============================================================================

#[no_mangle]
pub extern "system" fn Java_dev_kestrel_browser_KestrelEngine_nativeBack<'local>(
    _env: JNIEnv<'local>,
    _this: JObject<'local>,
    handle: jlong,
) -> jboolean {
    let moved = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Caller holds a valid session handle guarded by Kotlin `sessionLock`.
        unsafe { session_ref(handle) }.is_some_and(BrowserSession::back)
    }))
    .unwrap_or(false);

    if moved {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

// =============================================================================
// 8. nativeForward (J)Z
// =============================================================================

#[no_mangle]
pub extern "system" fn Java_dev_kestrel_browser_KestrelEngine_nativeForward<'local>(
    _env: JNIEnv<'local>,
    _this: JObject<'local>,
    handle: jlong,
) -> jboolean {
    let moved = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Caller holds a valid session handle guarded by Kotlin `sessionLock`.
        unsafe { session_ref(handle) }.is_some_and(BrowserSession::forward)
    }))
    .unwrap_or(false);

    if moved {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

// =============================================================================
// 9. nativeReload (J)Ljava/lang/String;
// =============================================================================

#[no_mangle]
pub extern "system" fn Java_dev_kestrel_browser_KestrelEngine_nativeReload<'local>(
    env: JNIEnv<'local>,
    _this: JObject<'local>,
    handle: jlong,
) -> jstring {
    let json = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Caller holds a valid session handle guarded by Kotlin `sessionLock`.
        match unsafe { session_ref(handle) } {
            Some(session) => session.reload_json(),
            None => serde_json::to_string(&NavigationEnvelope::error_fallback(
                "",
                "Invalid or destroyed Kestrel session handle",
            ))
            .unwrap_or_else(|_| {
                r#"{"ok":false,"action":"error","error":"Invalid session handle"}"#.to_string()
            }),
        }
    }))
    .unwrap_or_else(|_| {
        tracing::error!("panic caught in nativeReload");
        serde_json::to_string(&NavigationEnvelope::error_fallback(
            "",
            "Internal panic recovered during reload",
        ))
        .unwrap_or_else(|_| r#"{"ok":false,"action":"error","error":"Internal panic"}"#.to_string())
    });

    to_jstring(&env, &json)
}

// =============================================================================
// 10. nativeRenderRgba (J)[B
// =============================================================================

#[no_mangle]
pub extern "system" fn Java_dev_kestrel_browser_KestrelEngine_nativeRenderRgba<'local>(
    env: JNIEnv<'local>,
    _this: JObject<'local>,
    handle: jlong,
) -> jbyteArray {
    let rgba = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Caller holds a valid session handle guarded by Kotlin `sessionLock`.
        match unsafe { session_ref(handle) } {
            Some(session) => session.render_rgba(),
            None => Vec::new(),
        }
    }))
    .unwrap_or_else(|_| {
        tracing::error!("panic caught in nativeRenderRgba");
        Vec::new()
    });

    to_jbyte_array(&env, &rgba)
}

// =============================================================================
// 11. nativeGetMetricsJson (J)Ljava/lang/String;
// =============================================================================

#[no_mangle]
pub extern "system" fn Java_dev_kestrel_browser_KestrelEngine_nativeGetMetricsJson<'local>(
    env: JNIEnv<'local>,
    _this: JObject<'local>,
    handle: jlong,
) -> jstring {
    let json = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Caller holds a valid session handle guarded by Kotlin `sessionLock`.
        match unsafe { session_ref(handle) } {
            Some(session) => session.get_metrics_json(),
            None => "{}".to_string(),
        }
    }))
    .unwrap_or_else(|_| {
        tracing::error!("panic caught in nativeGetMetricsJson");
        "{}".to_string()
    });

    to_jstring(&env, &json)
}

// =============================================================================
// 12. nativeNewTab (J)I
// =============================================================================

#[no_mangle]
pub extern "system" fn Java_dev_kestrel_browser_KestrelEngine_nativeNewTab<'local>(
    _env: JNIEnv<'local>,
    _this: JObject<'local>,
    handle: jlong,
) -> jint {
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Caller holds a valid session handle guarded by Kotlin `sessionLock`.
        match unsafe { session_ref(handle) } {
            Some(session) => session.new_tab() as jint,
            None => -1,
        }
    }))
    .unwrap_or(-1)
}

// =============================================================================
// 13. nativeSwitchTab (JI)Z
// =============================================================================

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
        // SAFETY: Caller holds a valid session handle guarded by Kotlin `sessionLock`.
        unsafe { session_ref(handle) }.is_some_and(|s| s.switch_tab(tab_id as u32))
    }))
    .unwrap_or(false);

    if switched {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

// =============================================================================
// 14. nativeCloseTab (JI)Z
// =============================================================================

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
        // SAFETY: Caller holds a valid session handle guarded by Kotlin `sessionLock`.
        unsafe { session_ref(handle) }.is_some_and(|s| s.close_tab(tab_id as u32))
    }))
    .unwrap_or(false);

    if closed {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

// =============================================================================
// 15. nativeListTabsJson (J)Ljava/lang/String;
// =============================================================================

#[no_mangle]
pub extern "system" fn Java_dev_kestrel_browser_KestrelEngine_nativeListTabsJson<'local>(
    env: JNIEnv<'local>,
    _this: JObject<'local>,
    handle: jlong,
) -> jstring {
    let json = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Caller holds a valid session handle guarded by Kotlin `sessionLock`.
        match unsafe { session_ref(handle) } {
            Some(session) => session.list_tabs_json(),
            None => "[]".to_string(),
        }
    }))
    .unwrap_or_else(|_| {
        tracing::error!("panic caught in nativeListTabsJson");
        "[]".to_string()
    });

    to_jstring(&env, &json)
}

// =============================================================================
// 16. nativeSetAdBlockEnabled (JZ)V
// =============================================================================

#[no_mangle]
pub extern "system" fn Java_dev_kestrel_browser_KestrelEngine_nativeSetAdBlockEnabled<'local>(
    _env: JNIEnv<'local>,
    _this: JObject<'local>,
    handle: jlong,
    enabled: jboolean,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Caller holds a valid session handle guarded by Kotlin `sessionLock`.
        if let Some(session) = unsafe { session_ref(handle) } {
            session.set_adblock_enabled(enabled != JNI_FALSE);
        }
    }));
}
