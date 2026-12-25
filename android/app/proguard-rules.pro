# Preserve Kestrel Rust JNI bridge class and all native entry points
-keep class dev.kestrel.browser.KestrelEngine {
    native <methods>;
}
-keepclassmembers class dev.kestrel.browser.KestrelEngine {
    *;
}
