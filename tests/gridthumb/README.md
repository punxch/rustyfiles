# Test Gridthumb previews

See the [acceptance record](ACCEPTANCE.md) for the Windows and Mac results, known failures, and deferred checks.

## Test the shared queue

Use a separate RustyFiles test profile and matching builds of Gridthumb and its desktop panel. Enable the preview pane and the Gridthumb add-on. The host discovers the service in the current user's Gridthumb directory under LocalAppData on Windows or Library/Caches on macOS. For an isolated run, give both processes the same private `GRIDTHUMB_RUNTIME_DIR`. Never log the contents of `service-v1.json`.

1. With Yazi closed, start the panel and select a video in RustyFiles. Check that the service is online and the history shows RustyFiles.
2. Pause scheduling, start Yazi and select a different video in each app. After more than eight seconds both should still be queued. Change the selection in RustyFiles and verify only its old ticket is withdrawn.
3. Disable intake from the tray and resume. Existing jobs should finish, new jobs should be refused. Re-enable intake and verify a cold JPEG followed by an animation counts as one completed preview.
4. Restart the service. Verify a new selection uses the new process. Quit from the tray and check that RustyFiles does not launch a private renderer to bypass the stop.
5. Try starting `gridthumb serve` first. Opening the panel should preserve its PID and history. Without a shared service a fresh RustyFiles process can still launch its private HTTP add-on. It switches on the next selection after the shared service appears.

The Windows and macOS clients share [protocol fixtures](v1.json). `invalidReady` contains changes to merge into `ready.result`, including nested artifact fields. Static mode accepts final JPEGs only. Auto mode accepts an interim JPEG followed by a timed AVIF sequence, or a cached sequence directly.

## Test persistent previews

On macOS, follow the [AppKit checks](../../macos/GridAnimation.md). Both clients consult memory before waiting or submitting a preview. With a complete hit, the panel's service counters should stay unchanged.

Use a fresh, private `GRIDTHUMB_RUNTIME_DIR` for the service and both hosts. Enable animation, preview one sample, then another, then the first again. On Windows with `RUSTYFILES_PREVIEW_TRACE=1`, the first animated preview should show `frames_decode`. If both animations fit in memory, selecting the first again should show `memory_hit` and `animation_start` without `debounced`, `submit` or `frames_decode` for that selection. A `memory_poster` means only the still was available and the pane is waiting for motion. With animation off, expect `memory_hit` followed by `paint`.

Try both the right and bottom preview panes. A switch between videos holds the last painted frame for up to 300 ms. A slower request should show the new video's native thumbnail or icon until the grid arrives. Switching to a document, changing tabs or replacing the video at the same path must not carry the grid over. In the desktop panel save a new disk and frame budget. Exit both programs and reopen the same source. Expect `animation_hit` followed by one fresh decode, with the settings unchanged.

Clear the test cache from the panel. Check that the current picture stays visible, the persistent entry count falls to zero, and reselecting the source regenerates its preview. Use an updated provider binary when testing the private HTTP fallback. Its startup message requests `persistentCache`.

## Prepare local media

Run these commands from the RustyFiles root. Use a fresh directory, Node.js 22 or later and FFmpeg with drawtext, libx264 and libx265. On macOS, install Arial and use an FFmpeg build with libfreetype.

```sh
node tests/gridthumb/fixtures.mjs ../fixtures
```

Build the Gridthumb binary and local package using the VIMG repository's `docs/rustyfiles.md`. Keep the ZIP and its manifest together. The probe exercises bundled FFmpeg tools with a restricted PATH, changes the input modification time between cold runs and checks the cache flag on each repeat. Its measurements end at reading the JPEG. Use the host's paint trace for UI latency.

```sh
node tests/gridthumb/probe.mjs /absolute/path/to/gridthumb ../fixtures 30
node tests/gridthumb/probe.mjs /absolute/path/to/gridthumb ../fixtures 30 0 --motion
```

Pass a fourth argument of `600` for ten minutes of repeat selections and an idle shutdown check.

## Windows

Use a test profile separate from your own. The installer test needs two locally built, compatible versions with different digests. It installs the older one, rejects a broken upgrade, installs the newer one, uninstalls it and restores the previous one. It removes the test add-on at the end.

```powershell
$env:RUSTYFILES_CONFIG_DIR = Join-Path ([IO.Path]::GetTempPath()) ("rf-grid-test-" + [guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path $env:RUSTYFILES_CONFIG_DIR
$env:RUSTYFILES_MULTI_INSTANCE = "1"
$env:RUSTYFILES_PREVIEW_TRACE = "1"
$env:RUSTYFILES_ADDONS_MANIFEST = (Resolve-Path ../artifacts/animated/addons.json).Path
$env:RF_GRID_PREVIOUS_MANIFEST = (Resolve-Path ../artifacts/candidate/addons.json).Path
$env:RF_GRID_TEST_PROGRAM = (Resolve-Path ../artifacts/animated/stage/gridthumb.exe).Path
$env:RF_GRID_TEST_VIDEO = (Resolve-Path ../fixtures/sample.mp4).Path
$env:GRID_MOCK_IMAGE = Join-Path $env:RUSTYFILES_CONFIG_DIR grid.jpg
$env:GRID_MOCK_AVIF = Join-Path $env:RUSTYFILES_CONFIG_DIR grid.avif
& $env:RF_GRID_TEST_PROGRAM vcs -c3 -H160 -n9 -f1 --capture-backend ffmpeg --output $env:GRID_MOCK_IMAGE $env:RF_GRID_TEST_VIDEO
& $env:RF_GRID_TEST_PROGRAM vcs -c3 -H160 -n9 --capture-backend auto --output $env:GRID_MOCK_AVIF $env:RF_GRID_TEST_VIDEO
node --test tests/gridthumb/mock.test.mjs
cargo +1.100.0 test --locked -p rf-app --lib gridthumb -- --include-ignored --test-threads=1
cargo +1.100.0 build --release --locked -p rf-app -p rf-dialog
./target/release/rustyfiles.exe --select $env:RF_GRID_TEST_VIDEO
```

In Settings, install Gridthumb under Add-ons and enable **Preview videos with Gridthumb** in the preview section. Check right and bottom placement, hide file details and switch to a text file. Space should open the usual viewer. Turn off the switch and verify the native player returns. Inspect `preview-trace.log` in the test profile for the selected, submit, cache_hit, ready, paint and fallback events.

With the preview switch on, enable the animation option below it. Wait for `animation_start`, `animation_second` and `animation_loop` in the trace. The second event requires different pixels. Reselect the same file and look for `animation_hit`. An in-memory poster can appear while the host decodes a warm sequence. Cover the pane, hide it and change the selection during an upgrade. The previous video must stop refreshing.

## macOS

Use a separate test account. Generate the Rust bindings before running Swift tests. Set the executable path to your packaged program to repeat the integration test with the real service.

```sh
bash macos/build.sh debug
export GRID_MOCK_IMAGE="$PWD/../grid.jpg"
export RF_GRID_TEST_VIDEO="$PWD/../fixtures/sample.mp4"
export RF_GRID_TEST_PROGRAM="$PWD/tests/gridthumb/mock.mjs"
node --test tests/gridthumb/mock.test.mjs
swift test --package-path macos --filter GridPreviewTests
```

Use a JPEG generated by the static command above. For fault injection set `GRID_MOCK_CASE` to `bad-version`, `exit`, `slow`, `error`, `oversize`, `redirect` or `traversal`. Unset it before switching to the real service. For an app test, point `RF_ADDONS_MANIFEST` at the local Mac manifest. See [Mac animation checks](../../macos/GridAnimation.md) for both the debug tests and the independent animation switch in Settings.

## Session privacy and diagnostics

With a preview showing, inspect the session directory under the profile's `gridthumb` folder on Windows or the user's `Library/Caches/rustyfiles/gridthumb` on macOS. The Mac session should have mode 0700. The Windows session must have a protected DACL granting access to the current account alone. Check the generated JPEG, AVIF, manifest and lock as well. On volumes without persistent file permissions, expect native preview.

The `diagnostics` mock writes 256 KiB to stderr before the handshake. Both clients must still show the grid without copying diagnostic text into the application log. The Windows mock transport test includes this case. On Mac run `GRID_MOCK_CASE=diagnostics swift test --package-path macos --filter GridPreviewTests.testService` with the mock set up as above.
