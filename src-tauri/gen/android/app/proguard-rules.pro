# Add project specific ProGuard rules here.
# You can control the set of applied configuration files using the
# proguardFiles setting in build.gradle.
#
# For more details, see
#   http://developer.android.com/guide/developing/tools/proguard.html

# If your project uses WebView with JS, uncomment the following
# and specify the fully qualified class name to the JavaScript interface
# class:
#-keepclassmembers class fqcn.of.javascript.interface.for.webview {
#   public *;
#}

# Uncomment this to preserve the line number information for
# debugging stack traces.
#-keepattributes SourceFile,LineNumberTable

# If you keep the line number information, uncomment this to
# hide the original source file name.
#-renamesourcefileattribute SourceFile

# ── JNI 辅助类（必须保留全名与静态方法名）──
#
# Rust 侧通过 JNI 用**字符串**找类和方法（见 src-tauri/src/android.rs 的
# APK_HELPER_CLASS 等常量），Java/Kotlin 侧没有任何引用。R8 看不到这种反射式
# 调用，release 构建会把方法整段删掉／改名：真机上的表现就是
# 「查询安装权限失败: Java exception was thrown」（NoSuchMethodError），
# 以及「打开文件夹失败」。
# 实测 0.5.0 的 release APK：ApkInstaller 类只剩类名，四个方法全没了；
# FolderOpener.open 被改名为 a/b。
-keep class com.felldl.app.ApkInstaller { public static *; }
-keep class com.felldl.app.FolderOpener { public static *; }
-keep class com.felldl.app.StorageAccess { public static *; }
-keep class com.felldl.app.NetworkState { public static *; }
-keep class com.felldl.app.DownloadService { public static *; }