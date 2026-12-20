# Vendored crates

## i-slint-backend-android-activity 1.18.1

Slint's Android backend from crates.io (GPL-3.0-only OR the Slint licenses,
see its LICENSES), with local changes marked `DUORAY`. In `lib.rs` and `vsync.rs`
a pending redraw waits for the next display vsync (the Choreographer thread the
backend already runs for animations) instead of rendering at once.

Rendered at once on every touch event, a scroll queued two or three frames
ahead of the display: SurfaceFlinger showed each frame 40–44 ms after it was
posted at 60 Hz, and the list trailed the finger.

On Huawei and Honor, MainActivity uses a SurfaceView inside the window so
Android can draw its floating-window caption. In `androidwindowadapter.rs`,
`Native.surfaceFrame` receives the measured position of the surface. The
adapter converts window input and insets into surface coordinates and leaves
gestures starting in the caption to Android. On other devices the activity
still renders directly to the window.

When updating Slint, reapply both changes as needed. Keep the JNI method
in sync with `Native.kt` for as long as MainActivity uses the SurfaceView.
