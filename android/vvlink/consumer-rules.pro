# Rust（libvv_android.so）按名字调用这些方法，混淆和裁剪时必须保留。
-keep class com.vvremote.android.link.VvBridge { native <methods>; }
-keep interface com.vvremote.android.link.VvBridge$Listener { *; }
-keepclassmembers class * implements com.vvremote.android.link.VvBridge$Listener {
    public void onEvent(java.lang.String);
}
