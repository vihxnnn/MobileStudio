# MobileStudio 1.1.2-r3 — Android stability preview

Based on Rustudio Android 1.1.2-r2 and the bulk asset exporter V2. Upstream credits and licenses are retained. No map files or uploaded assets are changed.

## Changes
- Team Create: client QUIC idle timeout 30 → 120 seconds (server can negotiate a shorter value); a 50 ms scheduling budget between outbound edit commands so large bursts do not monopolize application keepalives. Individual in-progress sends retain the original timeout. Active Android live replication frame budget reduced to 8 ms; individual incoming batches may exceed this budget. No automatic reconnection or replay of uncertain edits; preserve a local copy before rejoining.
- Modelling: Android editor draws bounding boxes for mesh selections/hover and selections larger than 32 parts, avoiding expensive synchronous silhouette rasterization. Geometry and edit semantics unchanged. Watchdog now monitors editing frames and requests foreground redraw once per second. Stalls longer than five seconds are logged to `diagnostics/frame-stalls.log` under the app's external data folder (Android/data/com.logosforgestudios.rustudio/files; the actual data_dir may include rustudio). This is mitigation, not a verified resolution of all freezes.
- Discord: clear actionable message on missing SDK, stop repeating failed initialization, disable the integration on missing-library error without clearing saved credentials. Rich Presence text uses MobileStudio. SDK is not bundled in this source archive; the upstream APK contains a library but its SDK licensing/access and matching Java artifacts have not been established. Do not use unauthorized SDK binaries or app credentials.
- Branding: launcher, main title, start page, settings header, panel titles, storage-provider display names and CI APK artifact names updated. Internal package ID, JNI names, settings keys, cache paths, upstream license/credits and existing `Download/Rustudio` exporter path retained for compatibility. Android upstream automatic update checks disabled so the fork cannot accidentally install an upstream release. The Discord application registration and remote service branding are unchanged and must be configured by its authorized owner.

## Build
Push the contents of `Rustudio-Android-main` to the existing GitHub repository main branch or run Android APK Build manually. Use the final `MobileStudio-v1.1.2-r3-arm64-v8a-release` artifact, not the raw APK. Keep the same signing key as your existing installation. Back up local places first; uninstalling wipes app-private data.

## Discord SDK build setup (optional)
Get an authorized compatible Android Discord Social SDK from the Discord developer portal. The existing CI requires SDK layout `arm64-v8a/libdiscord_partner_sdk.so`, `x86_64/libdiscord_partner_sdk.so`, `discord_partner_sdk.jar` and optional `libwebrtc.jar` in a private repository. Set GitHub Actions repository variable `DISCORD_SDK_REPOSITORY` to its owner/name and secret `DISCORD_SDK_TOKEN` to a token with read access. Do not place tokens in source. The fork currently retains the upstream Discord application ID and OAuth redirect, so use only if authorized to use that application; otherwise configure your own registered application ID and matching manifest redirect before enabling Discord. No live Discord test has been performed.

## Device verification
1. Save a local RBXL backup. Open a test place and edit single parts, meshes and groups. Verify move/rotate/scale, duplication and undo. Check for stall diagnostics.
2. Open a non-production Team Create test place and idle for 15 minutes, edit several models, then test transient connectivity loss. Verify edits on a second client and version history. The server may still close sessions; do not replay uncertain edits automatically.
3. Verify the Asset Manager Export All Assets button and old export folder.
4. On an SDK-enabled APK, authorize your registered Discord application and confirm Rich Presence; on a build without SDK verify a single useful error and no repeated connection spam.

## Validation status
Source-level checks and archive integrity only. Android toolchain and a live test device are not available here, so compilation, APK installation, connectivity and GPU behavior are unverified.
