# Called from the Rust core through JNI (client/mobile/src/android.rs).
-keep class dev.nuvirahub.app.Native { *; }
-keep class dev.nuvirahub.app.NuviraException { <init>(java.lang.String); }
-keep interface dev.nuvirahub.app.ViewListener { *; }
-keep class * implements dev.nuvirahub.app.ViewListener {
    void onEvent(java.lang.String);
    void onFrame(byte[], byte[], byte[], boolean);
}
-keep interface dev.nuvirahub.app.ShareListener { *; }
-keep class * implements dev.nuvirahub.app.ShareListener {
    void onEvent(java.lang.String);
}
