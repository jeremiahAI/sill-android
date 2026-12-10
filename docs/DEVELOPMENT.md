# Sill for Android: development notes

These are Omar Marei's original notes from [Saffsanity/sill#89](https://github.com/Saffsanity/sill/pull/89), with the paths adjusted for this repository, where the Android project is at the root. References to Swift files (`Sources/StreamProtocol`, `StreamClient`, …) point at the upstream [Sill](https://github.com/Saffsanity/sill) repository.

The client half of Sill for Android phones, tablets and foldables: a Mac window, or the whole
Desktop, on the device, used with touch, a trackpad, a keyboard, a mouse or the S Pen. It speaks
the same wire protocol as the iPhone and iPad app (`Sources/StreamProtocol`), so **Sill for Mac
needs no change to serve it**: any Sill for Mac from 0.4.0 on (TLS doors with pairing); the clipboard, the Mac's sound, the locked Mac's
cover and key repeat need Sill for Mac 0.6.0, and your own desktop while another user has the screen 0.6.1.

## Using it over Tailscale

1. On the Mac: Sill for Mac with **Remote Access** on (Sill › Settings › Remote Access), and
   Tailscale running.
2. On the Android device: the Tailscale app, signed in to the same tailnet.
3. On the Mac, choose **Pair iPhone or iPad…** in Sill's menu. Its window shows a QR code, a
   12-digit code and the address to type (the Mac's MagicDNS name, `mac.tailXXXX.ts.net`, with
   its `100.x` address under it).
4. In Sill on Android, **Add a Mac**: tap **Scan Code**, or type the address and the code, then
   **Pair**. The device pairs once and connects; from then on a tap on the Mac connects, from
   anywhere on the tailnet.

At home, on the Mac's own Wi‑Fi, the paired Mac's row reads **Wi‑Fi** and the session goes
through the Mac's home door (home quality, the LAN's latency), Tailscale only when that does not
answer. A Mac on the same Wi‑Fi that this device has not paired with is listed under **On this
network**: a tap asks the Mac to show its code (as on iOS), then type it.

Away from home the Mac streams at its **away quality** (Low · Standard unless changed); Settings on
the device changes it like the Mac's own menu does.

## Building

Needs a JDK 17 or later and the Android SDK with platform 37 (`sdkmanager "platforms;android-37.0"`).

```
./gradlew assembleDebug                 # app/build/outputs/apk/debug/app-debug.apk
adb install -r app/build/outputs/apk/debug/app-debug.apk
./gradlew testDebugUnitTest             # the pairing vectors, framing, JSON shapes, ledger, menus
./gradlew assembleRelease               # minified; signed with the debug key unless SILL_KEYSTORE_FILE is set (see README)
```

The generation 1 QUIC library lives in `quic/` (quinn 0.11 + rustls/ring, Apache-2.0/MIT).
Install Rust, `cargo install cargo-ndk --version 4.1.2 --locked`,
`rustup target add aarch64-linux-android i686-linux-android x86_64-linux-android`, and
`sdkmanager "ndk;27.1.12297006"`. Once online, run `cargo fetch --locked --manifest-path quic/Cargo.toml`.
The variant JNI source API attaches `buildQuic` to native merging/packaging (JVM unit tests do not build Rust):
`cargo ndk -t arm64-v8a -t x86 -t x86_64 --platform 29
-o app/build/generated/quicJniLibs build --release --locked` from `quic/`
(the output path is absolute). Source/manifest/lockfile/NDK inputs and the JNI output directory let
Gradle skip it when up to date. No Maven dependencies were added. Release uses size optimisation,
LTO, stripped symbols and abort-on-panic; the same library is packaged in debug and R8 release.
`--offline` is added only when Gradle is offline. `CARGO` can override the cargo executable;
`ANDROID_NDK_HOME` overrides the NDK, otherwise AGP resolves `ndkVersion` from the Android SDK.
The existing APK ships four ABIs. QUIC builds the three with installed cargo-ndk Rust targets;
`armv7-linux-androideabi` is missing (`thumbv7neon-linux-androideabi` is different), so
`armeabi-v7a` uses TCP in Automatic. A missing native library disables QUIC for
that dial: Automatic continues on TCP, while QUIC mode shows its connection failure message.

Bonjour’s `q` stays in memory on the home route; only verified signed kind 18 updates the saved
UDP port. The first-picture watchdog starts at this session’s parameter sets, never at connect
or an active window list alone, and pauses while the host reports locked/idle. Independent
control/video arrival order is handled by the per-session picture policy and host timestamps;
a rendered unlock keyframe can arrive before its window list.

`net/SessionLink.kt` adapts TCP's existing socket unchanged or QUIC's control/input streams.
The JNI surface in `net/QuicNative.kt` allocates a cancellable connection handle, connects with
an SPKI pin and a Keystore signing callback, opens control/input, accepts host streams, reads
bytes, writes all bytes, returns basic stats, releases streams and closes. Its blocking methods
run on the app's dial/reader/writer threads; Rust has two Tokio workers. Each host stream reader
consumes one channel byte then uses the existing MessageReader, accepting all kinds on every
stream. The control stream or connection ending ends the session; a host uni FIN releases that
stream. Any received bytes count for liveness. Pairing always uses TCP. Route failures are persisted per
Mac (`lan`, `vpn`, `internet`); a decoded first frame clears them, while a handshake without a
usable picture retains them. A QUIC path that produces no decoded frame in three seconds, or
goes silent, counts a failure and Automatic's reconnect uses TCP. Explicit QUIC never falls back.
An old host and a host that has never advertised QUIC while switched off send the same absent
fields; the "turned off" note uses a previously observed generation to distinguish them.

Android 10 (API 29) or later: TLS 1.3 and ALPN on `SSLSocket` are what the Mac's doors require.

## How it maps to the iOS app

| Android | iOS / shared |
|---|---|
| `protocol/Wire.kt`, `Payloads.kt`, `Blobs.kt` | `StreamMessage.swift` and the JSON of `Switcher`, `Input`, `Viewport`, `HostSettings`, `Remote`, `Compatibility`, `Pointer`, `MacMenu`, `Gesture` |
| `crypto/Pairing.kt` | `Pairing.swift`, `RemoteIdentity.swift` (Mac ID, SPKI pins, Damm code, PBKDF2 and HMAC proofs, the recognition tag, `sill://pair`) |
| `crypto/Identity.kt` | `DeviceIdentity`, `RemoteTLS.swift`: a P-256 key in the Android Keystore, TLS 1.3, one ALPN, SNI `sill`, the Mac's key pinned inside the handshake |
| `net/Pairer.kt`, `Session.kt`, `SavedMacs.kt`, `HomeDiscovery.kt` | `StreamClient`, `StreamClient+Remote`, `StreamClient+Home`, `RemoteConnector`, `RemoteDialPolicy`, `SavedMacs`, `MessageReader` |
| `client/SillClient.kt` | `StreamClient`: the session's life, the catalog, kinds 0–28, `GoodbyePolicy`, the reconnect |
| `client/SettingsLedger.kt`, `MenuState.kt`, `Keys.kt` | `HostSettingsLedger`, `MacMenuState`, `KeyChords` |
| `video/VideoDecoder.kt` | `HEVCDisplayView`: MediaCodec HEVC, Annex B, rendered as decoded |
| `ui/input/*` | `InputOverlay`, `TrackpadView`, `TrackpadGestures`, `ScrollMomentum` (the same thresholds) |
| `ui/StreamScreen.kt`, `Panels.kt`, `VideoPanel.kt`, `ConnectScreen.kt` | `StreamScreen`, `PortraitStreamScreen`, `HostSettingsPanel`, `MacMenuButton`, `ContentView` |

## Not like iOS (yet)

- **Decoder size.** Android phones' HEVC decoders often stop below a Retina capture (the Galaxy A15:
  2560×1440). When the Mac's stream is larger than this device decodes, Sill asks the Mac for
  Standard resolution by itself and says so.
- No USB-cable pairing, Direct Wireless (AWDL is Apple's) or moving a live session between paths:
  a session that loses its path reconnects (home door first, then Tailscale).
- No first-run tour, and no window reordering in the strip.
- A touchpad on Android 13 and earlier scrolls as fingers do (its scroll events need Android 14).
- The Mac's sound follows AudioPlayout's rules, timed from AudioTrack's timestamps instead of
  AVAudioPlayerNode's render time; no audio focus is requested (iOS mixes with other apps too).
- The clipboard has no change count: the chip keys on the clip's timestamp, and Android 13+ shows its
  own notice when Sill writes text from the Mac. Paste reads the clipboard on the tap, so Android
  12+ shows its "pasted" toast.
- A foldable's laptop pose is read with Jetpack WindowManager (FoldingFeature), not iOS's hinge API.

## What Sill for Mac 0.6 added, and where it lives here

| Android | iOS / shared |
|---|---|
| `protocol/Policies.kt` | `ViewportBounds`, `TextScale`, `LockedMac`, `ScrollDirection`, `AwayCopy` |
| `client/Modules.kt` | the two modules' interfaces, which `SillClient` drives |
| `client/KeyframeRecovery.kt` | `KeyframeRecovery.swift` (kind 44) and `DeviceIdlePolicy.swift` |
| `audio/*` | `Audio.swift` (kind 43), `AudioDecoder`, `AudioPlayout`, `AudioOutput`, `StreamClient+Audio` |
| `clipboard/*` | `Clipboard.swift`, `ClipboardPolicy.swift` (kind 32), `StreamClient+Clipboard`, `ClipboardChip` |
| `ui/input/StreamZoom.kt`, `StreamZoomState.kt` | `StreamZoom.swift` and InputOverlay's use of it |
| `ui/input/TextComposition.kt` | `TextComposition.swift` |
| `ui/input/HardwareKeys.kt` | `HardwareKeyboardPolicy.swift`, KeyChords' `ForwardedKeys` and `KeyTyping` |
| `net/ConnectionList.kt`, `net/MacSnapshots.kt`, `ui/MacTiles.kt` | `ConnectionList.swift`, the tiles' pictures and groups |
| `net/DiscoveryPolicy.kt` | `DiscoveryPolicy.swift` (#69: browsing again, the reconnect's clock) |

## Testing without a Mac app (DEBUG builds)

A synthetic host on loopback, reached through `adb reverse` (no firewall prompt, nothing posted):

```
mkdir -m 700 /tmp/sillhost
SILL_TEST_LOOPBACK=1 SILL_TEST_SOFTWARE_ENCODER=1 SILL_TEST_NO_ROUTER=1 SILL_TEST_ORIGIN=vpn \
SILL_TEST_REMOTE_DIR=/tmp/sillhost SILL_TEST_INPUT_LOG=1 .build/release/SillHost --synthetic --remote=47455
adb reverse tcp:47455 tcp:47455
adb shell am start -n me.saffer.sill.android/.MainActivity --es pairAddress 127.0.0.1:47455 --es pairCode <the code it printed>
```

DEBUG-only extras: `pairUrl` (a `sill://pair` link, no confirmation), `pairAddress` with `pairCode`,
`connect` (the first saved Mac), `forget`, `hud`, `connectionMode` (`auto|quic|tcp`, writes
Settings › Advanced › Connection), `quicPort` (Int, overrides the UDP offer for the first saved
Mac, or the host in `pairAddress`, including the session after asynchronous pairing), and for
the home door `serviceType`
(`_silltest._tcp`), `homeOverride` (`127.0.0.1:PORT`, what the browser lists is reached there),
`tapHome` and `homeCode`. `SILL_TEST_MENU_PID` (with `Scripts/menufixture.swift`) and
`SILL_TEST_POINTER_PATH` exercise the menus and the Mac's pointer as on iOS.

QUIC tests need a directly reachable UDP host; `adb reverse` forwards TCP only. For example,
use `--es connectionMode quic --ei quicPort 47461 --es pairAddress HOST:TCPPORT` with the pairing
extras above, or `--es connectionMode auto --ei quicPort 47461 --ez connect true` for a saved Mac.
A fresh signed kind 18 without `quicPort` clears the saved hint; the debug override remains for
this process. The `Sill` log has one `transport: quic|tcp ready in … ms (race: …)` line per
successful dial and `first frame in … ms` once per session, timed from dial start to decoded
output. Native RTT/UDP byte/loss counters are available through `Session.conn.stats()`; they add
no periodic log output. Actual stream interoperability, Keystore signing, path loss/silence,
NSD and the settings layout must be checked on a device against the matching Mac host.

## QUIC step 2 (generation 2)

The exact wire contract is `~/Code/sill-quic-spikes/step2/step2-contract.md`; it takes precedence
over `notes/quic/design.md`. Hello advertises 2 by default. The first window list selects the
connection's generation; generation 1 keeps its unchanged StreamMessages and TCP stays unchanged.
Both generations enable RFC 9221 datagrams. Generation 2 reassembles type-1 video with Cauchy
Reed–Solomon parity in Rust, then feeds the existing MessageReader and video handler. Reliable
input gets a sequence prefix and a type-5 copy 4 ms after its write; unpressed pointer moves use
type 6 and retain the 8 ms coalescing interval.

DEBUG-only intent extras: `quicGeneration=1` forces the old hello for comparison (2 is the default),
and `inputScript=N` sends exactly N F15 key events through the normal input path at roughly 200/s
once the first picture decodes. Use N=10000 for the host's ordering/duplicate measurement. Events
are down/up pairs; odd N starts with a key-up, followed by pairs. Existing `connectionMode` and
`quicPort` extras still apply. No test extra is accepted in release builds.

Once per second, logcat tag `SillQuic` reports:
`video: completed C parity P lost L expected E received R maxGapMs G`.
G measures gaps between frames handed to the decoder, with a gap spanning reporting boundaries
attributed to the second in which the next frame arrives. ClientStats adds optional `videoLoss`
only on generation 2: 100 × (E − R) / E, or 0 when E is zero.

Implementation choices where the contract leaves an edge unspecified: the one-byte block limits
N to 25,600, tighter than the stated u16 bound. An entirely absent frame contributes to frames
lost but cannot contribute an unknown packet count. Packet counts are attributed when a frame
is handed on or retired; receipt bitmaps accept late original packets until the next report
(up to 256 retired frames), so parity repair itself is not counted as reception. A completed
keyframe abandons earlier incomplete frames without requesting another keyframe. Epoch comparison
uses wrapping u16 serial arithmetic. Scroll gesture phase records use the scroll count of one.

Host checks require no device: `cd quic && cargo test --locked --offline`. Android builds use the
same three-target cargo-ndk command above. Run `./gradlew testDebugUnitTest` and
`./gradlew assembleDebug -PsillIdSuffix=.quic` to verify the JVM suite and build an isolated APK;
no installation is needed. No Rust crates or Gradle dependencies were added.
