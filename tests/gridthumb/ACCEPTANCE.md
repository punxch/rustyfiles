# Gridthumb preview acceptance

This record covers the R2 host builds for the Gridthumb 0.3.2
add-on. The tested source revisions are RustyFiles `bcfeff48` on `dev` and
[VIMG `3580f05`](https://github.com/punxch/vimg/commit/3580f051c5ddecaff68388d03d49b0c1d3000dc7)
on `gridthumb`. The service reports Cargo version 0.2.0. The installer uses
the add-on version.

The remaining checks are deferred. The results below cover local candidates
on Windows 11 x64 and macOS 26.4.1 on Apple M4. Both settings default to off.
With only the main setting enabled, the pane shows a JPEG. With animation
enabled, the pane can upgrade to a silent AVIF loop.

## Verified scope

| Plan item | Windows | macOS |
| --- | --- | --- |
| T01 Defaults | No service observed before installation, with the setting off, or after disabling it. | Separate launches covered missing, installed but disabled, enabled, and disabled again. |
| T02 Routing | Local MP4, MKV, MOV, AVI, and WebM samples worked. A Windows Cloud Files placeholder stayed online-only. A regular file at the same path produced a grid. Archive members and non-video controls stayed on native routes. | The Swift eligibility check and service both rejected a read-only WebDAV video. The same local clip passed. The application stalled while listing the mount, before selection. |
| T03 Layout and playback | Right, bottom, hidden details, resize, Space, and two-file comparison worked. In one window, audio output stopped during grid playback and resumed on return to the native player. | Right, bottom, hidden details, resizing, and switching between the grid and Quick Look were exercised in AppKit. |
| T04 Stale results | The mock returned A, B, A replies in reverse order. A separate trace showed no late paint during 100 rapid selections. In a warm-cache run, all 100 later screenshots matched the selected orientation. | The client rejected a late result for the same path. After 100 alternating selections, switching to PDF hid the grid and bound the Quick Look item. |
| T05 Shared work | Closing one of two windows during generation left the other able to display its result. | Withdrawing one of two pane requests left the other pane able to display the grid. |
| T06 Cache | Repeated selections, replacement, modification time changes, truncated results, and incomplete manifests were checked. | Repeats, replacement, restart, corruption, and recovery after a full cache volume were checked. |
| T07 Failures | Corrupt media, missing tools, locked input, mock timeouts, and a terminated child exercised fallback or a bounded retry. | The host recovered after a service interruption. A separate service test filled a small disk image and verified that a failed upgrade preserved the JPEG. |
| T08 Protocol and privacy | Shared rejection cases passed. In a shared parent directory the revised session, subfolders, images, manifests, and lock granted access only to the current account. | Shared rejection cases, directory and file links, hard links, and truncated images were checked. The session directory was owned by the test account with mode 0700. |
| T09 Yazi | HTTP worked without Yazi and before and after starting Yazi. DDS continued after HTTP closed. | Both startup orders worked. Interrupting only the DDS parent also removed its listener. |
| T10 Animation | Distinct frames, looping, inactivity, disabling animation, and decoder fallback were observed. | ImageIO decoded 30 distinct frames. The view looped, stopped while inactive, and switched between static and animated previews on the same selection. |
| T11 Shutdown | Idle exit, parent shutdown, cache removal, and exclusive access to all 31 sample copies after exit were verified. | Idle exit, parent shutdown, immediate stop and restart, normal application exit, and session removal were verified. |
| T12 Installation | Isolated installs covered a bad digest, upgrade, removal, and rollback between 0.3.1 and 0.3.2. | The same version pair passed. The app launched through LaunchServices with a restricted PATH. |

The matrix combines integration runs across the candidate builds. The final
host revision passed 23 focused Windows tests and 14 Swift tests. The Windows
application library run passed 2,002 tests and skipped 24. The focused tests
overlap that suite. Both hosts also completed the handshake when the mock
wrote 256 KiB to standard error first.

## Performance scope

The earlier 0.3.1 add-on runs used 31 paths with identical 1080p H.264
content. After warmup, each run covered 30 first selections and 30 repeats.
In animation mode the repeat-selection P95 for the first image was 171.9 ms
on Windows and 162.3 ms on Mac. Windows used the host paint trace. Mac used
AppKit display calls. These measurements exclude monitor scanout.

At 144 DPI the revised Windows host used 1.31 CPU seconds for a static grid
and 4.20 CPU seconds for animation in separate 45-second observations. The
Mac soak covered 320 selections of two alternating clips in ten minutes.
The service exited during the subsequent idle period.

## Deferred checks and investigation

| Area | Next acceptance criterion |
| --- | --- |
| Storage | Verify that a mapped Windows network drive and an undownloaded Mac cloud item stay on the native route without a service submission. Check native fallback on a Windows volume without persistent ACLs and recovery when the Windows cache volume is full. |
| Mac network window | Open a test share that the application can list. Select its video and confirm no service request. With Gridthumb disabled, the prior WebDAV run also waited in the system directory open call. The cause remains unknown. |
| Interaction | Check the remaining Mac keyboard, double-click, comparison, and audio cases. Confirm playback in the Windows external player after its sign-in screen and check third-party Quick Look. |
| Display and timing | Measure native Mac Quick Look readiness when a reliable signal is available. The previous run could bind the item but could not observe the first frame. Physical Retina and manual Finder launch are deferred by agreement. A 2× offscreen capture and LaunchServices launch were verified separately. |
| Robustness | Investigate the two intermittent Mac failures below. Check transient frames during rapid selection, interruption during publication, and sustained browsing of a larger library. |
| Distribution | Validate on clean systems before public release. Windows x64 builds are unsigned. Windows ARM64 passed a compile check only. Intel Mac binaries were not tested. Mac builds have ad hoc signatures. Distribution signing, notarization, and third-party source delivery remain open. |

One static two-window test reported `InvalidTransition`. One upgrade run
reported `failed` on the first preview after reinstalling. Five subsequent
pane runs and two complete installation runs passed on the earlier candidate.
Neither cause is known. Three Windows PDF size assertions also failed on the
unmodified baseline. They remain separate from the focused preview results.

See the [reproduction guide](README.md), [protocol samples](v1.json),
[Mac animation checks](../../macos/GridAnimation.md), and
[service acceptance record](https://github.com/punxch/vimg/blob/gridthumb/docs/rustyfiles-acceptance.md).
