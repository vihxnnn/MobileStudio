# Bulk asset export (uncompiled source modification)

Open a place, sign in, open Asset Manager > In Experience, then select **Export All Assets**. The worker deduplicates referenced IDs, requests asset metadata in batches and exports supported assets returned by the existing authenticated Roblox delivery API. There is no additional creator-ID or creator-kind filter. Missing metadata, access failures and unsupported formats are skipped. Export only assets you have permission to reuse. No permission changes or cached third-party data are used.

Output: `Download/Rustudio/asset-export-<timestamp>/` on Android (existing MediaStore writer may fall back to Downloads root); `~/Downloads/Rustudio/asset-export-<timestamp>/` on desktop. Files retain original recognizable payload formats, not converted GLB; model/decal references are not rewritten or recursively resolved. A TSV report records each attempted ID. Cancel stops between requests, not during an active network or storage operation. Completed files are retained.

## Build

The supplied project already includes `.github/workflows/android-apk.yml` with `workflow_dispatch`. Put this source tree (including hidden files) in a GitHub repository you control, enable Actions, and run Android APK Build from Actions. Download the APK artifact if the workflow succeeds. For local desktop checks use `cargo test --workspace` with the upstream prerequisites; see `AGENTS.md` and `docs/DEVELOPING.md`.

This patch was not compiled or run on Android; the environment lacks Rust and Android SDK/NDK. The format-recognition unit test is provided but has not been executed. Original project license and files are retained.
