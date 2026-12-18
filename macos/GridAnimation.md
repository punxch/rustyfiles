# Check animated video grids on macOS

Use a macOS 26 test account with the Rust, Swift, and Node tools on the path.
Start in the RustyFiles checkout with the matching M0 video, JPEG, and AVIF in the paths below.
The AVIF must be the 852 by 480 motion sample with 30 distinct frames.

```sh
export RF_GRID_TEST_PROGRAM="$PWD/tests/gridthumb/mock.mjs"
export RF_GRID_TEST_VIDEO="$PWD/../fixtures/sample.mp4"
export GRID_MOCK_IMAGE="$PWD/../evidence/grid.jpg"
export GRID_MOCK_AVIF="$PWD/../evidence/grid.avif"
export RF_GRID_ANIMATION_TEST=1
bash macos/build.sh debug
swift test --package-path macos --filter GridPreviewTests
for scenario in progressive direct-hit broken-hit broken-upgrade failed-upgrade
do
	GRID_MOCK_CASE="$scenario" swift test --package-path macos --filter GridPreviewTests.testService || exit 1
done
```

`testRealGridSequence` uses the app's ImageIO decoder and compares rendered pixels.
If ImageIO returns the cover alone, record the failure and keep the Mac on JPEG.
The mock checks the interim JPEG, a direct animation hit, and fallback after a damaged artifact or failed upgrade.
To test a real service, set `RF_GRID_TEST_PROGRAM` to the packaged Mac executable and rerun `testService` without `GRID_MOCK_CASE`.

Install the test add-on. In Settings, open Appearance and turn on **Video contact sheets with Gridthumb**.
Turn on **Animate Gridthumb previews** and select the sample.
Check the JPEG and the loop, then select another file and return to test the warm cache.
Capture two distinct frames and check that the loop restarts every 1.5 seconds.
Switch panes, hide the preview, and change windows during generation and playback.
Check in Instruments that frame updates stop while inactive and measure drawing on a Retina display.
Repeat with software capture and run T03, T04, T07, T09, T10, and T11.

Release builds leave both switches off by default. The test flag only changes the default
for animation in debug builds. With the same selection, turn animation off to return to
JPEG. Turn off contact sheets to restore Quick Look. Quit and check that the service
and its session directory have gone away.
