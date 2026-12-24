-keep class io.github.madeye.meow.core.MeowCore { *; }

# Called by name over JNI from meow-android-ffi.
-keepclassmembers class io.github.madeye.meow.bg.VpnService {
    void onTunExit(long);
    int connectionOwnerUid(int, byte[], int, byte[], int);
    java.lang.String packageForUid(int);
}
