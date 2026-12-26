# Preserve Kestrel Rust JNI bridge class and all native entry points
-keep class dev.kestrel.browser.KestrelEngine {
    native <methods>;
}
-keepclassmembers class dev.kestrel.browser.KestrelEngine {
    *;
}

# Preserve java.nio.ByteBuffer used in zero-copy DirectByteBuffer JNI bridge
-keep class java.nio.ByteBuffer { *; }

# Keep AndroidX WebKit boundary interfaces safely
-dontwarn org.chromium.**
