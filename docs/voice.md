# DM and server voice

The standard build implements native audio calls in existing one-to-one and group Discord DMs and guild voice channels. It uses the owner's existing account, Discord signaling/voice servers, Opus and DAVE version 1. There is no bot, project relay, separate account, recording service or webview call UI. **Live Discord interoperability and physical microphone/speaker behavior have not been tested; milestone 4 has not passed.**

```sh
cargo run --locked
cargo run --locked -- --demo  # offline UI; calling/device access disabled
cargo xtask package                     # standard artifact under dist
```

Voice is included in every build without a feature flag. Source builds require CMake for bundled static libopus; Linux needs ALSA development headers. See [platform requirements](platform-support.md) and the [voice adapter README](../crates/discord-voice/README.md) for dependencies, exact resource limits and protocol tests.

## Implemented behavior and limits

Resizing the DM or group call stage keeps a conversation following the newest message
anchored above its composer on every frame. Reading older messages retains the existing
scroll position instead of forcing the conversation back to the newest message.
The stage never grows into the composer: its height is capped so the composer, its
pending files and reply bar, plus a strip of the timeline, stay on screen at any window size.
The file drop hint floats above the composer instead of pushing it.

Guild voice channels have a chat icon with a **Show chat / Hide chat** tooltip in the channel header.
Hovering a voice channel row in the sidebar shows a chat button that opens that channel with
its chat showing, and an invite button where the account may create invites, in place of the
call timer. Unread voice chat lifts the row name and adds the unread pill; mentions add a badge.
Chat uses the existing message timeline, composer, drafts and permission checks without
requiring a voice connection. Wide windows place chat beside the stage; narrow windows
show chat in the main area until Hide chat restores the stage. The existing bounded
history/cache and message transports are shared. Normal-account interoperability remains
unofficial and live-unverified. The offline debug check is
`cargo run --locked -p ui --example voice_chat`.

The Audio menu provides saved Microphone gain and Speaker volume controls from 0% to
200%, initially 100%. Reset levels restores both to 100%. Changes apply to the active call
without reopening devices and survive restart/logout through device preferences. Demo edits
remain session-only. Zero silences that signal; values above 100% boost, and a limiter
looks 1 ms ahead so that loud parts are turned down instead of cut off.
These are software levels, not system mixer settings or automatic gain control. Existing mute,
deafen, push-to-talk, permission and encrypted-readiness gates continue taking precedence.
Opening settings or changing a level never starts a call or opens a microphone.

Right-click another participant's voice-row name, avatar, or stage card for
**User volume**, from 0% to 200%, and **Reset volume** (100%). Keyboard users can focus
an avatar/name and press Shift+F10. This changes only that person's voice playback before
mixing; the global speaker level and deafen still apply. Speaking indicators remain based on
the received signal. Screen-share audio has its own mix and is unaffected. Overrides are saved
in device preferences and restored before the first UI frame,
so they carry across calls, device changes, restart and logout. Demo edits remain session-only.
At most 64 custom levels are retained; a full table replaces its first retained entry.
Nothing is sent to Discord. The same limiter covers a boosted person and several people at
once. Physical listening and
native slider interaction remain unverified.

Guild voice participant menus also offer **Server mute / Server unmute**, **Move to**,
and **Disconnect** when the account has the corresponding channel permissions.
Sidebar participants can be dragged onto another available voice channel; the Move to
menu provides the same action for keyboard users. Source membership and permissions
are checked again before dispatch. Moving requires Move Members in the source and
Connect in the destination; server mute requires Mute Members. These actions use the
existing single outstanding administration request and bounded REST response. Failures
remain visible in the status bar. Live participant state continues to come from Gateway
events; offline fixtures simulate those events locally. Live moderation remains unverified.

Device-free tests cover gain, clipping, invalid PCM, independent live changes and gates. Actual
gain perception, microphone/speaker hardware, native slider interaction and callback latency
remain unverified. Owner-controlled live checks should include 0/100/200% on each control,
Reset levels, mute/deafen/PTT precedence and changing devices while custom levels are selected.

Start calls the selected existing DM; incoming calls require Answer or Decline. One active call is retained while navigating text conversations. A new private call rings its recipients once its media first connects; joining a call that already exists, or answering, never rings. Hanging up while recipients still ring stops their ringing.

### Call lifecycle (rebuilt October 15, 2026)

One controller in `client_core::voice::phone` owns every call decision; the Gateway, the
desktop media workers and the interface only carry its inputs and actions.

- **Intent first.** Join, leave, switch, mute, deafen, camera, share and watch change the
  wanted state at once and are never refused because older work is still finishing.
  Leaving closes local media immediately; joining again, or joining another call, follows
  without waiting for Discord's departure acknowledgment.
- **One voice operation in flight.** Gateway opcode 4 always carries the newest wanted state.
  The next operation goes out when Discord echoes the previous one, or after three seconds,
  so bursts of joins, leaves and toggles collapse into the last choice. Switching channels
  is a full leave followed by a fresh join, so every later event belongs to the new call.
- **Media follows credentials.** A media run exists exactly while the wanted call, the
  session and the voice server agree. Its id changes whenever any of them does, so the
  desktop starts and stops workers by comparing ids and late reports from old runs are
  ignored. The screen share and a watched stream are Discord stream keys with the same
  one-operation pacing (unofficial opcodes 18, 19 and 20); they are created only while the
  call's media is connected and are cleaned up when the call ends.
- **Recovery.** A resumed main Gateway keeps the call and resends an operation that was
  still unanswered. A fresh session joins the wanted call again. A voice server move, or a
  dropped media connection, reconnects with fresh credentials (backoff 1, 2 and 4 seconds;
  the call ends after a fourth failure). The same happens when an answered join still has
  no voice server after 8 seconds, or when the voice connection is not secured within
  20 seconds. Own voice states show what Discord holds; when one shows that an operation
  was lost, such as a leave dropped in a burst of joins and leaves, it is sent again (at
  most three times), and a join for a channel Discord still holds leaves first so Discord
  sends a new voice server. A moderator move is followed. Another device of the
  account joining a call ends it here without a hangup; joining again takes it back.
  A disconnect by Discord or a moderator ends the call with a notice.
- **Ownership.** Discord does not document that a voice state's session is the main Gateway
  session that joined. Once an own voice state names this Gateway session, that alone
  decides which device holds voice. Until then, a state counts as this device's when it
  answers this device's own operation, names the voice session it already accepted, or is in
  the channel it asked for. With `LEECH_VOICE_DIAGNOSTICS=1` the desktop prints
  `voice_session_is_gateway_session=` once per call; the live gate records the value.

`client_core::voice::sim` is a simulated Discord: Gateway signaling, voice and stream
servers, and media workers, with seeded latency and optional chaos (socket drops and
resumes, fresh sessions, kicks, server moves, another device taking the call, media
failures, recipients answering). It answers the controller as Discord would and refuses
media whose credentials are not current, as a voice server would. Unit tests drive it
through 1,500 random sessions with and without chaos (half of them in a world where voice
states never name the Gateway session), plus 400 sessions with multi-second latency; after
each step no two voice operations overlap and no media runs without its call, and once
nobody acts, Discord and the client agree on the call, its flags, the share and the watched
stream. `SIM_RUNS=n` runs more sessions, `SIM_SEED=n` replays one and `SIM_TRACE=1` prints
its timeline. The offline demo runs its calls against the same simulator.

Opening a one-to-one or group DM also requests its existing call state. An ongoing call shows a
**Call in progress** banner and **Join call**, even after ringing stops or this device leaves.
Join uses the existing connection flow without ringing again; browsing never joins or opens
audio devices. Incoming ringing retains Answer/Decline. Join is disabled while offline or in a voice-unavailable session. Joining or answering another
call asks **Switch calls?** before leaving the current call. Ended/unavailable calls disappear.
This uses the existing unofficial Gateway opcode 13 and CALL_CREATE/UPDATE/DELETE contract,
checked against [discord.py-self's Gateway implementation](https://github.com/dolfies/discord.py-self/blob/master/discord/gateway.py)
and [call dispatch handling](https://github.com/dolfies/discord.py-self/blob/master/discord/state.py)
on September 11, 2026. Local WebSocket and reducer/UI tests establish the implementation;
discovery of a real existing Discord call remains unverified.

`cargo run --locked -- --demo --demo-existing-call` shows a synthetic
ongoing DM call with no local media session. In the demo, Join connects to the simulated
Discord; nothing reaches a network or a device.
For the owner-controlled live gate, leave the peer connected in a private DM call, open that
DM in Leech, wait for the banner, then explicitly Join. Verify no new ring, actual two-way
audio, leaving/rejoining while the peer stays, and disappearance after the peer ends the call.

Mute/deafen, saved input/output selection and focused V push-to-talk are implemented. Remappable mute and deafen bindings use global native registration when supported and when a modifier is present; they fall back to focused input on Wayland or when registration is unavailable. Settings → Keybinds offers **Enable global keybinds**, saved on this device and enabled by default. Turning it off unregisters global voice shortcuts; mute, deafen and push-to-talk still work while Leech is focused, with the existing text-entry guards. Push-to-talk releases when focus is lost and is disabled while text entry has focus. It remains focused-only by default. Push to Mute is unassigned by default; once bound, holding it mutes the microphone during a call and releasing it restores the previous state, and it registers globally like push-to-talk. Voice and other remappable actions can also use mouse 3, 4 or 5, optionally with modifiers; left and right click cancel recording instead. A bound mouse button no longer starts middle-click autoscroll or back/forward navigation. Mouse bindings work while Leech is focused on every platform and, with global keybinds enabled, are polled globally on Windows only; macOS, X11 and the Wayland portal have no global mouse-button registration. Devices are initialized only following an explicit call with authenticated empty-room waiting or encrypted readiness, or an explicit local microphone test; no microphone test runs at startup. Acoustic echo cancellation follows the selected input profile; see below for its limits. A microphone that fails to open or start, reports a fatal callback error, or delivers no audio callbacks for five seconds is disabled with a visible warning. The call and speaker playback remain connected, and the client periodically retries microphone setup in the background while selecting another input immediately retries. Transient buffer discontinuities and non-fatal stream glitches do not disable the microphone. Ordinary silence does not trigger the warning. Selected speaker failures can fall back to the default output; an unusable output can still fail the call.

One-to-one DM calls accept only their expected peer. Group DM and server calls support up to 64 total participants, with independent bounded decoder/jitter state and mixed mono playback. Only DAVE version 1 is accepted; encryption downgrades and group identities outside the authenticated participant roster fail closed. Stage channels and recording are unsupported. Outgoing screen sharing and macOS camera support is described below. Voice WebSocket resumption has a finite retry budget; after that the call reconnects as described under Call lifecycle. Voice credentials, ephemeral DAVE identities and audio stay in bounded session memory. The displayed privacy code applies to the current group epoch; identities are not remembered across calls. Comparing codes does not establish long-term identity verification or text-message encryption.

Discord's voice endpoint is bounded to 256 bytes after trimming. Since December 2026 Discord
routes calls with a path (`seas.discord.media:443/<route>`); before, it sent a bare
`host:port`, and Leech 0.1.25 and older refuse the routed form ("Invalid Discord voice
endpoint", every call stuck reconnecting). The transport now accepts bare authorities, `wss://`
URLs and scheme-relative ones, keeps the path and adds protocol version 8. The host must stay
under `discord.media`; other schemes, user information, queries, fragments, backslashes and
whitespace or control characters are refused, and the journal notes the refused endpoint's
shape with letters and digits masked. Ported from upstream Serein (ViceVerse-cz/Serein#1361).

## Group DM calls

Connected one-to-one and group DM stages also show recipients who have not joined,
with **Ringing…** or **Not in call** status rather than an invented microphone state.
Right-click an absent recipient's avatar to **Stop ringing** that recipient or
**Ring again** after ringing has stopped. These explicit actions target one current
recipient of the joined call; they never join a conversation or start media.
The initial call still rings only once after transport allocation. Recipient write
failures remain visible in the stage while the call continues; no uncertain write
automatically retries. Leaving, changing calls, disconnecting, and changes to DM
membership cancel the one pending recipient write. Guild calls have no ringing
controls. This uses the existing unofficial normal-user call HTTP routes; synthetic
tests do not establish live Discord acceptance.

Existing group conversations expose the same Start/Answer/Decline/Join controls, call stage,
mute/deafen, audio device and gain controls, focused push-to-talk, noise suppression,
privacy code, camera, screen sharing and stream viewing as one-to-one calls. Opening the
conversation only requests call presence. Starting a new call rings the group once; joining
or answering an existing call does not ring again. Group avatars identify incoming calls.
The shared grid fits the participant tiles in the stage while text chat remains available.

Group membership uses the authenticated voice-server roster and the existing DAVE transition
validation, rather than pinning the first recipient as a one-to-one peer. Call metadata admits
only this account and known group recipients, rejects duplicate participants, and is bounded
to 64 participants per call. Recipient removal drops stale participant/watch UI state; removal
of this account closes local media and revokes subsequent call actions.

The offline debug command is `cargo run --locked -p leech --features demo --example group_call`.
Group signaling remains unofficial and live-unverified. For owner-controlled verification,
repeat the one-to-one gate below in a private group whose participating clients the owner
controls, including simultaneous speech, additions/removals, ringing/decline/join, camera,
sharing/viewing, last-peer departure/rejoin, and removal of this account. This local `!fast`
implementation pass does not establish production readiness or physical media behavior.

## Protocol classification

| Area | Evidence / classification | Verification here |
|---|---|---|
| DM entry, incoming call events and ringing | [discord.py-self Gateway](https://github.com/dolfies/discord.py-self/blob/master/discord/gateway.py), [dispatch](https://github.com/dolfies/discord.py-self/blob/master/discord/state.py), [HTTP](https://github.com/dolfies/discord.py-self/blob/master/discord/http.py): unofficial normal-user behavior | Real local WebSocket op13/op4 join/leave and local HTTP ring/decline tests; no Discord call |
| Voice WebSocket, UDP discovery, RTP and codec negotiation | [Discord voice documentation](https://docs.discord.com/developers/topics/voice-connections): documented transport, not an approval of normal-user clients | Synthetic loopback voice event loop, authenticated RTP and Opus tests |
| Required end-to-end encryption | [Discord DAVE protocol](https://daveprotocol.com/): documented; [Davey](https://github.com/Snazzah/davey): unofficial implementation, not an independent security-audit claim | Synthetic two-party MLS/DAVE exchange, tamper/replay rejection and encrypted audio across local sockets |
| Microphone, playback, resampling and devices | CPAL/native platform APIs | Device-free capture/resampling tests only; physical audio and permission dialogs unverified |

The [compatibility matrix](discord-compatibility.md) distinguishes this from restricted OAuth/RPC capabilities. No OAuth voice grant or bot connection substitutes for the user's session.

## Owner-controlled live gate

Run only when the owner explicitly elects to test and controls both sides of a private one-to-one DM. Ordinary tests/CI never access Discord or audio devices. Do not put credentials in chat, command-line arguments, screenshots, fixtures or reports.

1. Build `cargo run --locked`. Complete the [normal-user text gate](authentication.md) with the owner's Leech session and an official Discord client. Prefer Leech's own official-login webview; do not extract another application's credential.
2. With headphones on both sides, open the existing private DM and deliberately select Start. Verify that the official client rings, Answer there, and wait for encrypted audio readiness. Compare the displayed current-epoch privacy codes where available. If login, transport, DAVE or permissions fail, record the redacted failure and stop that attempt; do not bypass it.
3. Speak short test phrases in both directions. Confirm intelligibility, latency and absence of unexpected echo. A connected label, participant list or socket handshake alone is not success. Check mute, deafen, focused V press/release, focus loss and navigation to another text conversation.
4. Hang up and verify both clients leave, microphone access ends and another call can start after departure acknowledgment. Reverse direction: call from the official client, test Decline, then a separate Answer. Confirm there is no automatic answer or retry.
5. Deliberately test selected device changes/loss, network interruption and bounded resume, logout during a call, normal exit and repeated join/leave. Check audio-device/task cleanup and retained memory. An abrupt process exit still needs real service departure and platform-cleanup verification.
6. Record date, OS/hardware/build features, which cases passed, redacted failures and measured resource use. Do not retain voices or private conversation contents. Record only observed behavior in the task PR description; Windows, macOS and Linux require separate physical tests.

Until actual two-way official-client audio and the relevant encryption/teardown cases pass, the release voice gate remains blocked. Offline encrypted transport tests are useful implementation evidence, not that gate.


## Server channel workflow and live gate

Select an existing server voice channel to inspect its roster, then explicitly Join. Browsing alone never opens media devices. Participant rows show names/avatars and separate mute/deafen states; the connected channel shows elapsed local connection time. Mute/deafen, audio settings and Leave remain available while reading other channels. Server-enforced mute/deafen cannot be overridden locally. To switch rooms, select the next room and Join, then confirm **Switch call**. The current call closes immediately and the new one joins right after it, without waiting for Discord's departure acknowledgment. Cancelling keeps the current call. A pending choice is dropped on disconnect, account change or lost target access. A rejected/full/inaccessible room fails visibly after the bounded allocation deadline.

An authenticated empty room displays “Connected · waiting for others”; audio devices open for local microphone detection, respecting mute, deafen, push-to-talk and SPEAK permission. Captured audio is consumed locally while alone; transmission waits until another participant joins and DAVE is secured. The client does not transmit unencrypted microphone audio to make an empty room appear connected. A voice server move, a changed session or a fresh main Gateway session reconnects the call; see Call lifecycle. The roster is session-only, bounded to 4,096 entries and 1 MiB (rows past that are left out, the current call's channel last; the session and the call go on), and is cleared on fresh login/resync and relevant access invalidation; during a resumable disconnect it is labeled last-known until missed events replay. Missing user details use a fallback identity rather than fetching a whole guild directory.

Hovering a participant marked LIVE opens a compact still preview when Discord supplies one.
**Watch Stream** joins that voice channel when no call is active, then starts the existing
receive-only stream path after the call connects. It never silently switches an active call;
hidden or unavailable previews remain explicit. The preview request requires current roster
state plus VIEW_CHANNEL and CONNECT. This normal-user route remains unofficial and live-unverified.

Picture-in-picture (October 24, 2026) pops the watched share out of the enlarged stage. It opens
in a borderless native window of its own that shows only the picture, letterboxed on black, with
no roster or call bar.
- The OS moves the window from anywhere on the picture, resizes it from its edges and snaps it
  (drag to a screen edge, or Win+Arrow).
- It opens without taking focus and, while pinned (the default), stays above other windows. It
  keeps playing while the main window is covered, minimized or showing another channel.
- Hovering shows the window's buttons on the right (pin or unpin, back to the call window,
  close) and the picture's on the left:
  - **Stretch to fill** draws the picture over the whole window instead of letterboxing it.
  - **Reset size** returns the window to 480 pt wide at the stream's aspect. A window on the
    primary screen keeps the screen corner it sits nearest.
- The window's position and size and the pin and stretch choices last for the session only.
- Video textures carry mipmaps, each level a Lanczos-2 reduction in linear light, sampled
  trilinearly with 16x anisotropy. A picture drawn smaller than the stream (picture-in-picture,
  a stage tile, a stretched axis) stays sharp without moire. Enlarging still filters bilinearly.
- Stopping the watch, the streamer leaving or leaving the call closes it. Media is unchanged: it
  draws the same decoded texture as the stage.

`cargo run --locked -- --demo --demo-voice` shows a separately labeled synthetic roster/call scene, including long names and mute/deafen states. It cannot connect, ring, or access devices. The ordinary `--demo` fixture remains the before/after comparison scenario.

For live verification, the owner must explicitly enable `voice` and control a private guild voice channel and the participating official clients. In addition to the DM gate above: join empty then add two official-client participants; verify actual intelligible audio in every direction and simultaneous speech; exercise encrypted joins/leaves and the last peer leaving/rejoining; check self mute/deafen, server mute/deafen, denied Connect/Speak, full room, deliberate switching, a server move/disconnect and voice region migration; verify devices/keys/tasks are released on Leave/logout/exit. Never record participants or publish private account/channel data. None of these live outcomes is established by the synthetic roster screenshot.

Permission-aware continuation: known VIEW_CHANNEL and CONNECT are required for guild joining;
SPEAK is required before initial or sustained microphone capture, and missing/denied USE_VAD
requires enabled, focused, held push-to-talk. A listen-only join stays muted. Lost CONNECT
ends the active call; merely regaining access never rejoins. The failed-call state remains
visible after Gateway disconnect. These gates are covered by offline permission and
device-free capture tests; owner-operated live permission changes/audio remain unverified.


## Connection and playback recovery

Default-device polling and microphone retries reuse the audio host that opened the
active streams. In particular, the one-second poll no longer creates a new
PulseAudio connection and reactor thread. A failed default-device lookup leaves
healthy streams running; only a successfully identified different default triggers
a switch. Explicit selections and inputs that are not open skip default lookup.
Actual stream failure still uses bounded recovery and creates a replacement host.
This addresses a device-restart path consistent with issue #569's repeated audio
resets; the reporter's Linux/PipeWire call still requires a live retest.

A voice-server crash (WebSocket close 4015) uses the existing two-attempt resume budget,
retaining the UDP connection, acknowledged signaling cursor and encrypted group. Terminal
closes, including 4014, still require an explicit new call. Bounded proposals arriving before
DAVE has a local group are ignored as required by its initial-group procedure; established
groups retain strict proposal validation and no early proposal enables audio.

Somebody Discord still announces may be gone: a client that crashed or restarts sends no
key package, so there is nobody to agree on keys with. When the time to secure the call runs
out and nobody asked for anything, the call waits with media off, as it does for a sole
member, and sends its key package once more. It is secured as soon as they ask. Media from
somebody while the call is unsecured, or a commit or proposal without its welcome, means that
they are there: the client then starts over once with a new key package, and ends the
connection with a plain error if that hangs too within five minutes. Media runs only while
the encrypted group holds an announced member on the device that joined it; a member who left
and is back on a new device counts again once that device is in the group. A share keeps
running for the viewers who stay and waits when the last one leaves.

These rules are covered by `test_call.rs`, a two-person call against a scripted voice server.
The journal notes each step with counts only. No live Discord call has confirmed them yet.

Device readiness belongs to the current device configuration. A rapid encryption pause while
devices are opening invalidates old readiness even when both events reach one UI frame;
late readiness cannot mark the call connected. Once opened, devices stay open across a brief
rekey while callbacks are silenced and old PCM is discarded.

A watched screen share keeps its separate transport during these call rekeys and voice
resumption. Another participant leaving no longer sends Stop Watching just because the
call briefly leaves the connected phase. Explicit Stop Watching, the streamer's departure,
call failure and a changed call/account still close the view. Synthetic lifecycle coverage
does not establish live Discord behavior.

Received short Opus packets are combined into the normal 20 ms playback frame. The encoded
reorder queue remains bounded to eight packets per speaker; a full queue starts playout early
instead of overflowing while waiting for its usual two-tick startup delay.

These behaviors have synthetic regression coverage. Physical devices and Discord calls still
require the owner-operated live gate above.

Denied SPEAK now opens playback without selecting or initializing a microphone. Regaining
SPEAK prepares input under the current encryption and mute/PTT gates; mute/PTT alone does not
reopen devices. Lost VIEW_CHANNEL drops the stored roster and hides participant rows, including
when no call is active; late updates cannot repopulate an inaccessible channel.


## Stream lag and viewer timeouts (October 3, 2026)

Discord identifies error 2012 as a [video viewer timeout](https://support.discord.com/hc/en-us/articles/30952914470807-Discord-Audio-and-Video-Error-Codes-Troubleshooting-Guide),
which does not identify whether capture, encoding, forwarding or viewer decoding failed.
The Linux-focused code audit corrected these reproducible failures:

- Call, camera and stream UDP writes never wait for socket capacity. A congested
  socket drops the current datagram; continuous send errors retain the existing
  ten-second failure policy. Signaling, audio ticks and feedback can keep running.
- An established stream that loses DAVE transition execution or its new group
  response gets a 30-second recovery deadline. Heartbeat acknowledgments cannot
  keep a stalled rekey waiting forever. Authenticated sole-member waiting remains
  unlimited; a pending transition is not treated as idle waiting.
- Audio resumes at the nearest buffered packet after three concealment packets,
  preserving valid successors across larger loss bursts and sequence wraparound.
  A call tick delayed by at least 80 ms discards old decoded audio, as stream
  playback already did.
- The Linux native video decoder admits at most four compressed access units /
  8,650,752 bytes before the native pipeline. Overflow enters the existing keyframe
  recovery path. GStreamer older than 1.20 uses the bounded software fallback.

Offline checks reproduce the old lost recovery packets, uncapped native queue,
indefinite rekey wait and successful fixed behavior. They do not establish that
Linux-to-official-client error 2012 is resolved. Native portal/GPU behavior and
physical or live media still require owner-controlled verification. A large
keyframe at a very low feedback bitrate can still take seconds to drain; the
current controller does not adapt resolution or implement sender-clock A/V sync.
Use the existing opt-in diagnostics on a deliberate failed attempt to distinguish
capture stalls, decoder failures, loss and transport timing before changing those
policies. No automatic capture, account test or diagnostic logging was added.

## Diagnosing a call that never opens audio

Windows call playback uses the selected speaker's default shared-mode mix format,
with the existing resampler converting 48 kHz call audio when needed. This avoids
choosing a converted format solely by enumeration order. Speaker-open errors
distinguish busy, disconnected, unsupported-format and permission failures when
the audio backend identifies them. This fast local change still needs a retry on
an affected Windows device; it does not establish that every reported failure is fixed.

Call progress distinguishes requesting allocation, connecting to the voice server, checking the
UDP network path, securing audio, and opening audio devices. Negotiation errors identify the
missing server Hello/Ready, transport key, DAVE group or transition execution. These are bounded,
static status messages; no identifiers, tokens, audio or raw signaling are logged.

Audio-device opening has a 20-second deadline after encrypted readiness, including device changes.
If a system device API stalls, local audio is disabled and departure is requested. The existing
worker must retire before another call can open devices; a driver that never returns can require
restarting Leech. The watchdog cannot forcibly cancel an operating-system driver call.

The outgoing DAVE key-package encoding was corrected to match reference implementations; see
[the adapter's source comparison](../crates/discord-voice/README.md#key-package-interoperability-correction).
Actual two-way audio still requires the owner-operated test above.

## Investigating high CPU during a call

Failed calls show their first safe failure reason, with a **Copy failure reason**
button, in both the sidebar and call stage. The reason remains until the call is
dismissed, including after departure acknowledgments or a later gateway disconnect.
Audio/transport worker failures use a separate fixed slot so a full progress queue
cannot discard the cause. Copying includes only the failure text, not participants,
channel identifiers, credentials or media. The timing summaries below do not explain
a terminal failure; copy the failed-call reason as well when troubleshooting.
`cargo run --locked -p leech -- --demo --demo-voice-failed` previews a synthetic
failure and checks that subsequent cleanup/progress events retain its original reason.

Set `LEECH_VOICE_DIAGNOSTICS=1` before launching Leech to get aggregate voice
timings on stderr every five seconds and a best-effort final summary on teardown.
`StreamSend` reports the active screen encoder; `Transport` reports camera encoding
and call video decoding; `StreamReceive` reports its own video decoding. Values are
`hardware`, `software`, `mixed` for simultaneously active backends, or `unknown`
when no backend is active. A fallback replaces the hardware indication with software.
On macOS, live VideoToolbox sessions require hardware acceleration; failures use
the software fallback after keyframe recovery.
For example, launch an already-built macOS app from a terminal:

```sh
LEECH_VOICE_DIAGNOSTICS=1 LEECH_FRAME_DIAGNOSTICS=1 /Applications/Leech.app/Contents/MacOS/leech 2> leech-voice.log
```

On Windows PowerShell, set `$env:LEECH_VOICE_DIAGNOSTICS="1"` and
`$env:LEECH_FRAME_DIAGNOSTICS="1"`, then launch `leech.exe 2> leech-voice.log`.
On Linux, use the same environment assignments as macOS with the installed executable.
Quit an already-running instance first. Join/leave the call yourself; diagnostics never
enable capture, join a call or send media. Quit normally to obtain the existing UI frame
summary. Remove the environment variables to disable diagnostics on the next launch.

Each voice stage reports `[calls, total_us, max_us]` over `window_ms`:
`echo_render` processes speaker reference; `echo_capture` includes the selected microphone
processing; `noise` isolates DeepFilterNet or RNNoise inference within `echo_capture`
(WebRTC suppression remains inside the combined processor timing);
`encode` includes Opus and outgoing encryption; `mix` includes remote Opus decoding; `receive` measures accepted packet decryption/queueing.
`noise_frames` identifies capture frames processed with suppression enabled.
Audio `wakes` counts worker iterations; Transport `wakes` counts 20 ms timer ticks.
`resets` counts AEC resets from mute transitions or callback overruns; `drops` counts
full capture/playback worker queues; `stalls` counts transport gaps of at least 80 ms.
Stage timings exclude device callbacks, socket waits, device opening and UI rendering.
These are elapsed times, including scheduler preemption, **not process CPU percentages**.
`debug=true` identifies a build with debug assertions. Development builds optimize the
Sonora echo-processing crates, DeepFilterNet, RNNoise (`nnnoiseless` and its FFT chain) and libopus
while keeping application code unoptimized and debuggable; release builds remain the reference for overall performance. Rebuild and
restart to apply this change. Compare speaking, muted and noise-suppression-on/off windows to narrow
the cause; UI frame diagnostics help identify excessive rendering separately.

Logging is off by default. Fixed numeric reports go through an eight-slot queue to a
separate writer; media workers never wait for stderr. Output stops after 128 reports
or 64 KiB per process, shared by all calls, so restart for another capture. A full queue
drops summaries. No IDs, device names, endpoints, keys, audio or signaling payloads
are logged; upstream cryptographic tracing remains disabled. No files are created by
Leech. Shell redirection is owner-managed and may include unrelated framework logs.
The device-free check is `cargo run --locked -p discord-voice --example voice_diagnostics`.
Instrumentation alone does not establish the cause of a reported CPU spike or a speedup.

## Acoustic echo cancellation

When enabled by the input profile, Sonora 0.2.0 (a Rust port of WebRTC AEC3) runs on
the audio worker, before denoising, microphone gain and Opus encoding. It uses mixed
speaker output after software volume and resampling, including silence on
underrun/deafen, as the echo reference. Devices and encryption changes recreate
the processor; mute transitions and dropped callback frames reset its history.
Echo cancellation can be changed independently in Custom and is bypassed in Studio.
No SDK account, model downloads or additional device access are needed.
Optional digital automatic gain control follows denoising, with a maximum 20 dB gain;
it never changes system microphone gain. Krisp SDK embedding requires a
[commercial license](https://sdk-docs.krisp.ai/docs/licensing-information).

The device-free debug command is `cargo run --locked -p discord-voice --example echo`.
It checks synthetic delayed/reflected echo reduction and preservation of a local
signal. It does not establish real-room quality or Discord interoperability.
AEC needs time to adapt after resets. Bluetooth latency, separate device clocks,
very loud/clipped speakers, simultaneous speech and non-48 kHz hardware need
owner-operated listening checks. The existing linear resampling fallback remains.

## macOS microphone permission

Before opening a microphone for an explicitly joined, secured call, Leech checks
AVFoundation authorization and requests access if undecided. Denied/restricted
access produces a visible error directing the owner to System Settings > Privacy
& Security > Microphone. The worker waits at most 20 seconds, checks call/device
cancellation while waiting, and never opens input after an obsolete grant.
Listen-only calls do not request microphone access. Windows/Linux are unchanged.

Voice-enabled macOS executables embed the same Info.plist used by the packaged
app, including NSMicrophoneUsageDescription, so cargo-run builds also supply the
required explanation. Terminal-launched builds can have permission attributed to
the launching terminal; an existing denial must be changed by the owner in macOS
settings. Restart a rebuilt app before retrying. Actual prompt/capture behavior
still requires the owner-operated check; a successful build is not that check.

## Microphone packet pacing

Outgoing audio preserves callback batches in order instead of retaining only
the newest frame each network tick. One 20 ms lookahead frame smooths normal
callback/worker scheduling variation. Mute, deafen, encryption pauses and a
transport stall of at least 80 ms discard queued capture rather than replaying
stale speech. The existing eight-frame capture channel plus lookahead retains
at most nine frames (34,560 PCM bytes). This adds 20 ms of intentional buffering.
The offline echo example also checks alternating two-frame/no-frame arrivals
and mute/stall flushing; physical cutout resolution still needs a listening check.

Speaking indicators use post-processing outgoing microphone audio and each remote
participant's decoded playout audio. Local activity follows the configured sensitivity,
or −70 dBFS for an open microphone; remote activity retains its display-only −45 dBFS
threshold. Both hold for 200 ms. These detect sound, not speech. Activity snapshots
contain at most 64 IDs (512 bytes), update at most ten times per second, and replace
the previous value rather than queueing UI events. Mute, deafen, permission and call
lifecycle gates hide ineligible activity, including while alone.

## Input profiles and noise suppression

Voice & Video settings offers three saved profiles:

- **Voice Isolation:** DeepFilterNet suppression, AEC3 echo cancellation, digital automatic
  gain control (maximum 20 dB), and automatic input sensitivity.
- **Studio:** bypasses processing and sensitivity gating. Manual gain, mute, deafen,
  push-to-talk and permission/security gates still apply.
- **Custom:** Off, DeepFilterNet, RNNoise, or WebRTC (four suppression strengths);
  independent echo cancellation and automatic gain controls; and an open microphone,
  automatic sensitivity or a threshold from −80 to 0 dBFS. The gate uses 3 dB hysteresis,
  a 300 ms release hold and a 5 ms ramp. This controls transmitted audio, not just the
  speaking glow.

**Noise reduction** (0 to 40 dB, default 24) is the most DeepFilterNet and RNNoise turn
anything down: that share of the original stays in the output, aligned with it, so 0 dB only
delays. Voice Isolation and Custom share the value.

**Sensitivity** judges the microphone after echo cancellation but before noise suppression, so
a word is no longer reduced first and then cut for being quiet. Automatic opens when the
suppressor hears a voice (DeepFilterNet's speech-to-noise estimate above −10 dB, RNNoise's
voice probability above 0.5) at any level; with WebRTC or no suppression it falls back to the
−55 dBFS threshold. DeepFilterNet's output is 30 ms behind that decision, which opens the gate
before the first sound of a word comes out. The level meter shows the same level the
threshold is compared with, after the input volume.

Switching profiles retains Custom settings; editing a preset starts from its visible
values. Saved preferences without a profile migrate to Custom with their prior
on/off choice, echo cancellation enabled, and gain control/sensitivity gating off.
Settings saved while RNNoise was the default (before December 22, 2026) name it `RnNoise` and
load as DeepFilterNet, and their untouched −55 dBFS threshold as automatic; a chosen threshold
stays. RNNoise picked since is saved as `RnNoiseChosen`.

The worker processes AEC/WebRTC suppression, then optional DeepFilterNet or RNNoise,
then digital automatic gain, manual gain, the local meter, and sensitivity gating.
Calls and microphone preview share this path; playback audio is not denoised.
No DSP runs in rendering or native audio callbacks. Settings replace one fixed-size
worker snapshot and do not add a queue. Native PCM queues remain eight frames each.

DeepFilterNet3 runs in `audio/deepfilter.rs`, written for this app: the published network and
libDF's signal path, without an inference runtime, and checked against ONNX Runtime (−68 dB
difference or less). It runs every stage on every frame, where libDF skips stages by its noise
estimate; that costs little and scored better. The network misses speech much below −40 dBFS
and turns some loud voices down, so it is shown a copy brought to one loudness while its gains
apply to the original. The weights add 4.3 MB to the executable and 8.5 MB of memory while a
call or test runs. They unpack in about 3 ms on a thread of their own; RNNoise runs until they
are ready or if that thread cannot start, and the journal notes which one runs.

Measured offline on December 22, 2026 on a Ryzen 5 7500X3D, release build, with Windows
text-to-speech and one recorded voice mixed with synthetic keys, fan and music and one
recorded room at 20, 10 and 0 dB:

| | DeepFilterNet3, 24 dB | RNNoise (before) |
|---|---|---|
| Time per 10 ms | 0.15 ms (0.21 without AVX2) | 0.04 ms |
| Added delay | 30 ms | 10 ms |
| SI-SDR at 10 dB (input 7.2) | 13.9 dB | 8.7 dB |
| ESTOI at 0 dB (input 0.57) | 0.78 | 0.63 |
| Keyboard noise in pauses | −23 dB | −6 dB |

RNNoise uses bundled nnnoiseless 0.5.2. These processors keep bounded session state,
with no audio recordings or remote processing. Quality, CPU cost, physical latency and
cross-platform behavior require owner-operated checks; this local implementation does
not establish production readiness or superiority over Discord's processing.

## Microphone recovery and loss protection — November 6, 2026

The owner reported calls where a friend heard them badly until they rejoined. The cause is
not established; these changes cover the states that previously recovered only on rejoin:

- **Opus:** in-band FEC on, a 10 % expected-loss hint and complexity 10 (libopus defaults
  were FEC off, 0 % and 9). Bitrate stays 64 kbps VOIP. FEC helps receivers that decode it;
  whether Discord's clients do is unverified.
- **Silent microphone:** callbacks that carry only exact-zero samples for 8 s, while an
  unmuted call microphone is open, reopen the device at once, at most once per silent
  stretch and never within 30 s of the last such reopen. A virtual microphone whose gate
  outputs exact zeros between sentences gets one quick reopen after a long pause.
- **Device changes:** a device-changed error reopens the input like a stall. On Windows,
  WASAPI already reported these as invalidated streams, which already reopened.
- **Encryption readiness:** while the call is neither ready nor waiting for a peer, a
  30 s deadline is armed if none is. A transition that never completes then ends the voice
  connection, and the call controller reconnects with fresh credentials (backing off 1, 2
  and 4 s), instead of staying silent until a manual rejoin.
- **Encryption messages that do not fit:** Discord can execute a transition this device did
  not prepare (its own "invalid commit" answer already dropped it), prepare a second one
  before the first executes, or repeat an id. Up to eight prepared ids are kept; an unknown or
  already executed one is noted in the journal and ignored, and executing the newest drops the
  older ones. A group change announced to the members before this device has been let in is
  ignored too: answering it threw away the key package its own welcome was made for. Three
  encryption restarts are allowed per minute, not per call. Nothing is sent or played outside
  the encryption the group agreed on, and a downgrade to version 0 stays refused. An unknown
  voice opcode is noted and ignored. Checked with a real MLS group and the loopback voice
  server; which of these sequences ended the reported calls is inferred, not seen live.
- **UDP discovery:** the probe is repeated every second until the answer, within the same
  eight-second deadline, for calls and streams.
- **Pictures after a stall:** a stream or camera picture that already decodes is no longer
  held back when the receive loop falls behind; only a keyframe is asked for.
- Each microphone reopen writes one fixed journal line (`reopening the microphone:
  stall | device changed | device error | digital silence`), at most once a minute per
  reason, with no device names or audio.

## Stream to yourself — November 6, 2026

The screen-share picker has a second tab. It shows a screen or window, a video, a GIF or an
image (from a file or the clipboard) in a borderless window that stays above other windows.
The picture is stretched to the window unless fitted, and is zoomed by holding the left mouse
button and scrolling. At most 8 windows show at once.

Nothing is encoded or sent. Screens and windows are captured in memory at up to 30 fps
through the share capture path without its encoder, system audio or the mouse pointer
(from November 8, 2026; Go Live keeps its own cursor setting); only the newest picture is
kept. Videos play silently on a loop on their own thread (audio is decoded only
so the reader does not queue it). Animations keep at most 1,200 frames and 192 MB decoded,
and are scaled down until they fit. Stills keep at most a 3840 px edge. A shared screen
shows these windows like any other window, so on one monitor they work as an overlay.
Showing a screen or window to yourself is Windows-only; files and the clipboard work
everywhere.

From 0.1.21 (November 7, 2026):

- **Minimized windows keep drawing.** Windows sends no pictures for a minimized window, and
  many apps (browsers, Spotify) stop painting while hidden. While a minimized window is
  shown to yourself, Leech parks it: restored without activation, see-through (layered
  alpha 1 of 255), click-through and topmost, so it paints and the capture sees it whole.
  Activating it from the taskbar or Alt+Tab gives it back as it was; minimizing parks it
  again; closing the view minimizes it again with its old placement. A window that fills its
  display when restored (a game) and one drawing its own per-pixel alpha are never parked
  and say so instead. Parked windows carry window properties, so a Leech that crashed gives
  them back at its next start.

  Fixed on November 8, 2026: in 0.1.21 any other Leech starting or ending (a restart, an
  update, a second build) gave back every parked window, including ones a running Leech still
  showed, and a parked window minimized again (that, Show desktop, the app itself) was never
  parked again, so the picture froze until the window was brought up. The marks now name the
  parking process (id and start time) and only windows of this process or of a Leech that has
  ended are given back; a parked window minimized again, or whose see-through style was undone,
  is parked again within 200 ms. A minimized window that is still the active one waits until
  another window is active, so its taskbar button keeps showing it. A parked window is also
  no-activate, with its taskbar button kept (`WS_EX_APPWINDOW`, unowned windows only): as the
  topmost window, 0.1.21's was the one Windows activated when the user minimized the active
  window with nothing under it, which gave it back onto the screen. The taskbar, a dock or
  Alt+Tab still give it back (`SetForegroundWindow`/`SwitchToThisWindow` measured; Alt+Tab
  itself unverified), with its own extended style restored exactly. Measured on a Chromium
  (Thorium 138) window drawing every frame: 30 changed pictures a second while minimized,
  through Show desktop, another Leech starting and its style being undone; 0.1.21 froze at
  the first of these.
- **Crop** (chrome button and menu) keeps part of the picture, chosen over the whole one
  with corner and side handles; the texture is only sampled differently, so nothing is
  rescaled. Picture-in-picture streams crop the same way.
- **Opacity** (menu, 20–100 %) fades the whole window, in picture-in-picture too. On
  Windows every window now presents through DirectComposition so its alpha reaches the
  desktop; the main window still paints opaque pixels unless its own transparency is on.
- **Moving windows.** From 0.1.23 Leech moves these windows itself, so they go past the
  screen's edges and never snap to an edge, half the screen or maximized, and Windows 11's
  border, rounded corners and shadow are turned off for them (a see-through picture showed
  them as an outline). The end of a move is never a click, so it cannot maximize the window.
- **Remove background** (chrome button and menu, images and GIFs only). A GIF or PNG with
  see-through pixels opens without a backdrop. An opaque one cuts out the plain colour most
  of its border shares, flood-filled from the border so the same colour inside the subject
  stays, with a soft edge; a picture without a plain border (a photo) stays whole. Masks
  are made once on a worker thread.
- **Pasting links.** Ctrl+V on the Stream to yourself page goes there, not to the message
  behind the dialog. A browser's Copy image pastes the address it came from, so a GIF
  arrives whole instead of as its first frame (the copied bitmap is the fallback); a copied
  Giphy page link becomes its GIF, and other pages give their `og:image`/`og:video`. One
  download at a time, at most 96 MB (2 MB for a page), 30 s and 5 redirects.
- **Zoom** moves a tenth per wheel notch (100 %, 110 %, 120 %…), in shares too.

## Remote control — November 8, 2026

From 0.1.22 one Leech user can control another's PC while both are in the same call. The
call bar has a remote control button between screen share and More. Left click offers only
**Access** (ask to control their PC). With one other person in the call it asks them at
once; with more, a second menu lists them by avatar and name. From 0.1.23 nobody can offer
control of their own PC: the one controlled always answers a request. While a session runs,
left click on the button ends it on either side, and right click opens the keys (pause key,
the key hiding the label) and, for the one controlled, what the other may do.

**Signalling.** The two Leech clients trade connection offers through their direct
message: silent messages (`@silent`) carrying a marker (`U+2063 lr1 <kind> <session> <offer>`)
that Leech never shows, never notifies and never counts as unread
(`client-core/src/remote.rs`). Each sender deletes its own signal as soon as Discord confirms
it, so other clients may show it for a moment. Signals are accepted only from someone in this
device's connected call, through their one-to-one DM; a missing DM is opened without
navigating to it. Kinds: `ask`, `give`, `yes` (with the responder's offer) and `no`.

**Flow.** The asker's dialog animates while the other side gets Leech's own notification
(bottom right, always on top, a 15 second countdown ring; it declines when the countdown
ends, the × declines too). A click opens the answer in Leech. Accepting connects at once and
opens the setup: keyboard only, mouse only or full control, whether the PC's sound goes
along, and one pause key, then a warning to remember it ("don't warn me again" skips it next
time). The asker's dialog follows along (connecting, then "choosing what you can do") and
can be closed; left click on the button brings it back. The asker gives up after 60 seconds.

**Requests that got lost (0.1.29).** With Leech minimized or in the tray nothing is drawn, and
two things went wrong there before 0.1.29. The notification only showed (and ran out) where the
interface draws, and times were measured on egui's clock, which stands still meanwhile: a
request could neither be seen nor expire, and every later one was refused as busy until Leech
restarted. Requests now expire in the desktop's logic on a clock of their own
(`ui::remote::clock`), the window is asked to draw while the notification shows, and someone who
asks again replaces whatever is left of their older request. When both ask each other at once,
the lower session id goes on, on both sides. A request plays the message sound once, if that is
on (the call ring before 0.1.30). eframe also panics when a window is made and filled in the same frame
while the main one is hidden, so every window beside the main one is made hidden first
(`ui::overlay::viewport`).

**While controlled.** The pause key works from anywhere (a low-level keyboard hook) and
pauses or resumes the controller at once; the controller is told. Right click shows
Pause/Resume, the permission (full, keyboard, mouse, or Disable, which ends control) and
the PC's sound. The permission only changes while paused: a click on it before that keeps
it and says to pause first, naming the pause key.

The take-over key (0.1.25, set in the Keys part of the right-click menu, not set by default)
is held, not toggled: while it is down this PC's own mouse and keyboard work and the
controller's input is dropped, and everything the controller held is let go; releasing it
hands control back. The hook thread flips it directly (`remote::Hand`), so it does not wait
for a frame. The controller sees "They took over" in its label and no status card, so it can
watch. Older viewers see it as a pause. The pause key wins when both are the same key.

Leech on the controlled PC never takes the controller's presses: a click, wheel or key that
would go to one of Leech's own windows (the window under the pointer, or the one in front
for keys) is dropped, so the controller cannot leave the call, hang up or change settings
there. Moving over Leech, Shift, Ctrl, Alt and Alt+Tab still pass, so the controller can
switch away. From 0.1.36 Leech's window minimizes when control starts, because it is in front right
after accepting, and again when the controller presses into it while the host's hand rests. Input for a program running as administrator is noted too: Windows drops it
when Leech is not elevated (UIPI). Each kind tells the controller at most every 30 s.

**Admin apps (0.1.27).** Windows' User Interface Privilege Isolation drops input that a
program sends to one running with a higher integrity level, so a controller could not use an
app the host runs as administrator (Task Manager, an installer, a game started elevated;
Roblox was on the owner's PC). An elevated copy of Leech now replays the input for one session
(`platform/src/remote_input/helper.rs`):

- **Acknowledged on accept.** The answer dialog says that accepting gives the controller this
  PC's mouse and keyboard in every app, also ones running as administrator. Accepting starts
  `leech.exe --remote-input-helper <pipe>` through `ShellExecuteEx` "runas", before capture
  begins. Nothing starts before the answer. Windows' own UAC prompt usually asks too, but not
  on every PC (with `ConsentPromptBehaviorAdmin=0` it elevates silently), so the dialog is the
  acknowledgement that counts. If the prompt is declined, control goes on without admin apps.
  Before 0.1.36 a switch in the dialog and in the right-click menu could leave them out.
- **The controller cannot turn it on.** Leech refuses their presses into its own windows, and
  the UAC prompt runs at System integrity, usually on the secure desktop, which screen capture
  does not show. `SendInput` does not reach it, from the helper either.
- **The host's keys still work.** Windows does not call a normal program's keyboard hook while
  an elevated program has focus, so Leech alone would miss the pause and take-over keys there.
  The helper runs a hook of its own for those two keys. It swallows and reports them on a
  second pipe, one byte per event ("pause", "take over down", "take over up"), and passes every
  other key on without reporting it. Leech's own hook stays: whichever Windows calls first
  swallows the key, so it never counts twice. When the helper ends with the take-over key
  down, Leech takes the release as given.
- **What runs elevated.** The same executable, which checks for the switch first thing in
  `main` and does nothing else: no window, no network, no Discord, no files.
- **The pipes.** Their name carries 128 random bits. Each is the only instance
  (`FILE_FLAG_FIRST_PIPE_INSTANCE`, one instance at most), local only
  (`PIPE_REJECT_REMOTE_CLIENTS`) and one-way, and its DACL lets in only the account the parent
  runs as. The integrity label is Medium, so the non-elevated Leech may use them.
- **Each side checks the other.** Leech uses a pipe only when its server process
  (`GetNamedPipeServerProcessId`) is the process the launch returned, so a program that
  grabbed the name first never receives anything. The helper takes one client per pipe, and
  only its parent (`GetNamedPipeClientProcessId` against the parent id that UAC records for the
  requesting process); it holds the parent open so that id cannot pass to another process,
  and any other client ends it.
- **Only finished input.** Each message is 1 to 256 records of 20 bytes, each one an `INPUT`
  of exactly the shapes the injector builds: an absolute move over the virtual desktop or a
  relative one, one button going down or up, a wheel step, or a key by scan code without a
  virtual key or Unicode text. The only other message names the two keys to watch. The helper
  sets `dwExtraInfo` itself, so both keyboard hooks know the controller's keys and ignore them.
  Anything else (hardware input, extra flags, a short or oversized message) ends the helper. It
  makes no decisions: the injector in Leech still checks every press, so Leech's own windows
  still refuse them and the permission works as before. With the helper running, elevated
  windows count as any other and the controller is no longer told about them.
- **Lifetime.** The helper belongs to the session. Declining the setup,
  ending control, losing the connection, quitting Leech or Leech crashing closes the pipe and
  the helper exits; a helper nobody connects to within 10 s, or whose parent is gone first,
  exits too. Whatever the controller still held when the pipe closed goes up first: a Leech that
  crashed or was ended cannot let go of it. If a write fails, Leech drops the helper, goes back to
  its own `SendInput` and tells the host; it does not ask again in that session.

What remains: while the helper runs, the controller can do anything an administrator at this PC
can, and any program that can drive the non-elevated Leech (programs of the same user can)
could type into elevated windows. That is the reason for the acknowledgement on every accept and
the exit with the session. The UAC prompt, the lock screen and programs running at System
integrity stay out of reach. Games whose anti-cheat ignores injected input still ignore it. A
per-user install keeps `leech.exe` in a folder its user can write, as every self-elevating
per-user app does. Demo builds never start the helper; `--demo --demo-call
--demo-remote=answer` shows the acknowledgement and `=access` the menu.

**Controlling.** When the other side finishes the setup, their screen grows out of the request
dialog to fullscreen (0.1.29; `=opening` previews it). That happens in a see-through window of
its own over a darkening desktop, with the first picture already in it, and Leech's window goes
fullscreen underneath once everything is covered. Until then the dialog is all there is: the
call shows the other screen only after it was fullscreen once. Nothing is over it but a small label at the top right ("Full control · Name's PC"),
which the key chosen with right click on the button hides, and, for the first seconds, how
to get out. The picture keeps the other screen's shape: a smaller monitor here sees it scaled
down, the encoder's black bars never show, and the pointer maps exactly onto the other
screen. A tap on Escape goes to the other PC like any key; holding it for a second is a
pause for yourself only: Leech comes back, the held keys there are let go, and the other
side waits (with the keyboard not allowed, a tap is enough). Their screen stays
first on the call stage ("Name's PC"); a double-click on it, or Take control in the
right-click menu, returns to control. Before 0.1.25 a tap left and only Shift+Escape went
through. While a game there hides its pointer, raw motion drives it and this pointer is
confined and hidden (after a quarter second, so typing does not flicker it).

**Turning the camera with a mouse button (0.1.30).** Some games keep the pointer visible and put it
back where the button went down after every motion, as Roblox does with the right button. The
host sent each motion as a place on the screen, which such a game reads as a jump, and the
controller's pointer wandered off. The host now notices during a drag that the pointer is back at
an earlier place although a later one had arrived, sends plain motion from then on and tells the
controller (`pinned` in the state, at once instead of with the next 100 ms tick). The controller's
pointer stays where the button went down, still visible, until the button is up.

**Two pointers (0.1.36, in games since 0.1.37).** Windows has one cursor, and two hands use it here
(`platform/src/peer_cursor.rs`, `remote_input.rs`). The rule is the same on every PC and in every
app and game: whoever holds a button has the cursor, or the view, until they let go, and the other
hand moves only its own pointer. While nobody holds one, the hand that moves has it, and the host's
own hand wins.

- **The host's hand rests** (350 ms without its mouse). The cursor follows the controller, so
  everything under their pointer answers as it does to a mouse: hover, menus, tooltips, the text
  cursor. A stand-in shows the host's own pointer where they left it.
- **The host touches the mouse.** The mouse hook brings the cursor home to the stand-in before the
  first motion, press or wheel step counts. If the controller was holding a button, it goes up
  first, where it is. A line over a canvas goes on from there later (see below); any other drag is
  over until they press again.
- **Both hands move.** The cursor is the host's. The controller's pointer is drawn, and it borrows
  the cursor for a press, the wheel or a drag only, then gives it back 60 ms later. The host's
  motion moves the stand-in meanwhile.
- **Both hold a button (0.1.39).** The host's goes on as if nobody else were there, and what the
  controller does waits whole (see below).
- **The controller turns a view with a button.** The game hides the cursor or holds it in place and
  gets the controller's motion. The host's motion moves the stand-in and nothing else. After the
  button goes up the cursor goes home as soon as the game shows it again.
- **The host turns a view with a button.** The controller's motion moves their drawn pointer and
  never reaches the game, and their presses and wheel wait. Their own pointer is not locked: `State`
  says `relative_mouse` only for the controller's own view.
- **A game always hides the cursor**, as a shooter does (for more than 250 ms with no button down,
  because typing hides it too). There is no pointer to draw. The host's hand turns the view while it
  moves or holds a button, the controller's when it rests, and a button the controller holds keeps
  the view theirs. The cursor is never moved there.

A host's press always takes the cursor back, also from a drag. Fewer than 4 px in a row are a bumped
desk and take nothing.

**Strokes that wait (0.1.39).** Two people drawing at once in one program used to cut each other
off: a program follows one drag at a time, and the controller's was lifted by the host's press or
never began. Now each press of the controller that meets one of the host's is kept from down to up
(`Stroke` in `remote_input.rs`) and made as soon as the host lets go, the oldest first. Meanwhile
their pointer moves on freely, and the way is shown in pink over the screen. That layer is in the
picture on purpose, so both see it. The way is thinned to its corners and the middle of each bend,
never more than a pixel off, and made one point per picture of the screen, because browsers look at
the mouse once per picture. A web page may look only 60 times a second, so sharp corners and the end
stay for 34 ms. A stroke the controller is still holding is made up to their pointer and then follows
it live. A host's press in the middle pauses it.

- Only the left button waits with its way. With the others a click waits, but a drag begins where
  the pointer is by then: made later it would turn a view all by itself.
- A line that was cut goes on only when the cursor was a picture of the program's own or the cross,
  as over a canvas, and still is where it goes on. It begins again 34 ms before the cut: a browser
  leaves out motion that came just before the button went up. A dragged file has been dropped by
  then, and must not be picked up again.
- The host may be about to click a second time or to turn the wheel on: strokes begin only when the
  time for a double click is over (25 ms after a drag, 200 ms after a wheel step).
- Before its press each stroke is checked like a new one, so it never lands on Leech or the power
  button. It is forgotten when another window is in its place, when the controller no longer holds
  the Ctrl, Shift or Alt it was made with, and 15 s after the controller finished it.
- When a game hides the cursor or holds it in place, a button the controller still holds turns its
  view from there on, and everything else that waits is forgotten.
- The controller's motion or press that was on its way when the host pressed is held back by the
  hook (`late`): it would land inside the host's drag, and nobody would lift the button.
- Motion of the host may be on its way when the controller takes the cursor. Windows worked it out
  from where the cursor was, so `moved_by` also looks at the places before, the host's own included.
  Until 0.1.38 it did not: measured, the host's pointer jumped by up to 569 pixels.
- The hook never sends input itself. `SendInput` inside a hook waits for one another thread is in,
  which waits for the hook. Until 0.1.38 a host's press in the middle of the controller's drag ran
  into that: measured, Windows held up every mouse for 300 to 600 ms and the start of the host's own
  stroke was lost. A thread of its own (`replayer`) lifts the controller's buttons, brings the cursor
  home and presses for the host. What the host does before that arrived queues behind it (`follows`):
  a quick click would otherwise let go first and leave the button down.

Windows does have a second pointer: an injected pen (`CreateSyntheticPointerDevice`). Measured on
December 29, 2026 (Windows 11, 26200), it draws beside the mouse without moving the cursor or
pressing its button in a window that handles pointer messages, and Firefox takes both lines at
once. It is not used here. JS Paint, the program this began with, takes a second pointer as a pinch
and throws both lines away; windows that know only the mouse get the pen as mouse input, which moves
the cursor; and a pen drag scrolls a page where a mouse selects text.

`cargo run -p platform --example two_hands` draws with both hands for real. It moves the mouse of the
PC it runs on.

**Games that read the mouse themselves (0.1.37).** A low-level hook keeps an event from the cursor
and from windows, but raw input has it already: of 20 motions the hook held back, raw input saw all
20. While the controller holds a button, Leech therefore reads the host's mouse as raw input too and
sends the exact opposite counts after each motion and wheel step (`UNDO_MARK`). The hook holds
those back as well, so the cursor stays, and in the game the two cancel out.

In 0.1.36 both hands reached such a game at once, as two mice on one PC do. In practice that was a
fight: each one's motion turned the other one's view, and holding the right button pulled the
host's pointer along.

The stand-in and the controller's pointer are click-through windows that no capture shows. The
controller's is their own arrow, in their scheme and size (`POINTER`, its premultiplied pixels in
pieces of 1152 bytes, again every two seconds; at most 128 px a side), without a name since 0.1.37,
and fades 2.5 s after it rests. The cursor moves by `SetCursorPos`, which no hook reports, so what
the hook reports without the injector's mark is the host's hand, also when mouse software replays
it. Where Windows skips the hook (a program running as administrator under the pointer), a cursor
that is not where the controller put it counts as the host's hand too. The session ends with a
journal line of how often the host pressed and took the cursor back, and how many strokes waited. It has a connection of its
own, so it goes on while the call reconnects.

The picture no longer contains the host's cursor. Its place and the look of the cursor under the
controller go out beside it (`PLACE`, 12 bytes, up to every 8 ms while something changes and every
250 ms otherwise), and its picture as `POINTER` in the other direction. The viewer draws it, so it
keeps up with the hand and costs no picture. The viewer's own pointer takes the shape the cursor has
there. A viewer before 0.1.36 does not see the host's pointer.

**Turning the PC off (0.1.37).** The controller cannot (`platform/src/power_guard.rs`). A press on
the Start menu's power button is refused, by mouse and by Enter or Space; UI Automation finds it by
its `PowerButton` id, which is the same in every language. So are the power and sleep keys. Every
other way to shut down, restart or sign out ends in `WM_QUERYENDSESSION`, which Leech refuses with a
reason when the controller pressed something within the last minute and the host did not press a
mouse button since. Windows then asks the host, on a screen no remote input reaches. A forced
shutdown (`shutdown /f`) cannot be refused, nor can sleep by another way than the button or the key.

**Another window (0.1.29).** Alt+Tab and the Windows key switch windows on the controller's own
PC, and control waits until they come back; before 0.1.29 the Windows key ended it. Before 0.1.30
keys could stay dead after that. Windows calls no hook while an admin app or the lock screen has the
keyboard, so Leech missed Alt going up and kept every key to this PC: it now asks Windows whether
that key is still down. Windows also drops a hook for good when its thread was kept waiting, as
while a game loads. The hook is now installed again each time control comes back to the front, and
whenever a key reaches Leech that the hook should have taken. Alt goes to
both PCs, because Alt+F4 and the like are the other one's. When Tab follows, the hook taps F24
and lets Alt go over there (so no menu opens) and leaves every key to this PC until Alt is up.
The viewer tells the host (`VIEW`, on change and every 100 ms) whenever its fullscreen picture is
not in front, holding Escape included. The host then lets go of everything, drops input and says
"Paused · they are in another window". This is separate from the host's own pause: with both, the
controller comes back to a screen the host paused.

**Mouse feel (0.1.29).** A game turns by the counts a mouse sends, so one set to 1600 counts per
inch turned twice as far as the host's own at 800. Both sides now know their mouse's DPI, the
host sends its own with every state (`MOUSE`), and the controller's motion is multiplied by
theirs / own, with the rest of each division carried over. The same hand movement then turns
the game as far as the owner's would. Only motion in a game is scaled: on the desktop the pointer
maps onto the other screen directly. Without both numbers nothing is scaled.

**Reading the DPI (0.1.30).** Windows does not know a mouse's DPI and there is no common way to ask
for it, so `platform::mouse_dpi` asks each maker's mice in their own language. The exact number
comes back, whatever it is. A small mouse button in the request dialog, the setup and the
right-click menu is green once the mouse answered and shows the number beside it under the pointer.
It is red for a mouse that does not say; a click then takes the number by hand.

| Mice | How | Seen on a real mouse here |
| --- | --- | --- |
| Logitech (HID++ 2.0: G and MX since about 2010) | features 0x2201, 0x2202 | yes, 1600 |
| Razer | 90-byte feature report, 0x04/0x85 | no |
| Pulsar, VXE, ATK, Lamzu (Compx/Nordic) | 17-byte reports, settings read 0x08 | no |
| Pulsar (Sonix) | 64-byte feature report, 05 82 05 | no |
| Glorious Model O and D, others with SinoWealth 258A | feature reports 5 and 4 | no |
| ASUS ROG and TUF models libratbag lists | 12 00, 12 04 | no |
| Endgame Gear | feature reports A1 and A0 | no |

All of it is unofficial and comes from open-source projects that read the same mice (openrazer,
libratbag, Solaar, pulsar-mouse-linux, PulsarBattery, libatk, lamzu-cfg,
egg-mouse-battery-indicator). Only questions are sent and only to devices known to understand them;
answers must carry the question back and pass their checksum where the maker has one. Where the
meaning depends on a sensor Leech cannot tell apart, it gives no number rather than a guess. Not
read: SteelSeries, HyperX, Zowie, Microsoft and Finalmouse, where nobody has documented a way to
ask, and Corsair and Roccat, which only give what is stored and not what is in use. With several
mice connected, the one that moved last counts once control has started. The mouse is asked when
someone is there to control, then every 5 s while remote control is in use (every 2 s while it does
not answer), because a button on it may change the DPI.

**Keys while controlling (0.1.28).** No key reached the other PC before 0.1.28. Windows does not
call a process's low-level keyboard hook while one of its own windows has focus and it takes raw
keyboard input, and winit registers for that at startup. The controller's Leech always has focus,
so its hook heard nothing, and neither did binding keys or the host's pause and take-over keys
with Leech in front. `Hook::start` now drops the keyboard registration (nothing in Leech uses it;
raw mouse input stays). Keys are sent as the scan codes `SendInput` takes, which for Right Shift
and Num Lock are not the ones a hook reports. Pause is not sent: by scan code it would come out
as Num Lock. Two tests that run only on request cover this on a real desktop:
`the_hook_hears_keys_in_this_programs_own_window` (platform) and `keys_end_to_end_on_this_pc`
(discord-voice: controller, loopback, host, `SendInput`).

**Binding keys.** The first key pressed while binding is taken, from the keyboard hook or,
when the hook is not running, from Leech's own key events (physical keys, so any layout
gives the same key); Escape cancels. 0.1.22's hook skipped every injected key, which also
dropped keys from remappers, on-screen and remote keyboards; it now skips only what Leech
itself injects (marked in `dwExtraInfo`). A hook that fails to start says so instead of
failing silently.

**Transport** (`discord-voice/src/remote/`). Direct UDP between the two PCs, never through a
relay or server: each offer carries a session id, an X25519 key and up to eight candidate
addresses. Both sides punch every 50 ms for up to 10 s, and the first authenticated packet
picks the path. Keys per direction come from the shared secret and session id
(ChaCha20-Poly1305, counter nonces, replay window of 64). Keepalives every second; 6 s of
silence ends the session.

From 0.1.24 the candidates come from four sources, gathered at once (at most 2.5 s):

- **Router port.** UPnP IGD (`upnp.rs`): an SSDP search, the router's description, then
  `AddPortMapping` for the socket's port (UDP, a one-hour lease, removed when the session
  ends). A forwarded port on a public address goes first, because it reaches this PC
  whatever the other side's NAT does. A forwarded port behind the provider's NAT (100.64/10
  or private) is still offered for a PC behind that same NAT. Only the router that answered
  the search is asked.
- **STUN.** Three servers at different addresses (`stun.l.google.com`, `stun1.l.google.com`,
  `stun.cloudflare.com`).
  - When a NAT shows them different ports, it picks a new port per destination. The other
    side then also punches the 32 ports above the highest one, every 200 ms, which covers
    NATs that pick ports in order. NATs that pick ports at random are not covered.
- **IPv6.** The socket is dual-stack where IPv6 is on. Its global IPv6 address (not Teredo)
  needs no NAT traversal, only both sides sending at once.
- **Local and VPN addresses**, as before.

Windows Firewall drops UDP from an address the program never sent to, even after the router
forwarded it. Windows never asks about UDP on its own, and no Leech install had a rule (checked
on 2026-11-09: a program without one got nothing through a forwarded port, and an allowed one
got everything). So the first remote control of each run looks for an inbound allow rule for
`leech.exe`. It reads the firewall's rule list from the registry, which needs no elevation.
When no rule lets UDP in on every network, it runs `netsh advfirewall firewall add rule` through
the UAC prompt: name "Leech remote control", UDP, inbound, this executable only
(`platform/src/firewall.rs`). Declining changes nothing else. Demo builds never ask.

The connection journal records the NAT behaviour STUN saw, the router port result, the firewall
result, whether IPv6 was there, and how the session connected (or how many datagrams arrived when it did
not). It never records an address. Two PCs whose NATs both pick random ports per destination,
without a router port or IPv6 on either side, still cannot connect: that needs a relay, which
Leech does not use.

- **Video:** the primary display, captured and encoded like a Go Live share at the display's own
  size (from 0.1.31; before, 1080p or 720p, so a 1440p screen arrived scaled down and blurred),
  up to 3440×1440 worth of pixels, larger displays scaled to fit; at 60 a second, or 120 as
  described under Latency; low-latency CBR without B-frames; no cursor is in the picture. Frames go in datagrams of at most 1200 bytes,
  spread over about 5 ms (8 to 32 a millisecond), because a whole frame at line speed overruns a
  router or Wi-Fi well below the rate they carry. Pointers, states and sound go out in between.
  - *Repairs.* From 0.1.30 one repair (`REPAIR`, XOR) follows for every eight fragments and makes
    up for any one of them. Neighbours belong to different repairs, so a short run of losses is
    covered too.
  - *Resends (0.1.37).* What no repair covers is asked for by number (`RESEND`) 2 ms after
    something later arrived, or after 10 ms of silence; frames after it wait and are decoded in
    order. The host keeps its last 32 frames and sends the pieces again as ordinary `VIDEO`
    under new counters, for at most a quarter of the bitrate, whatever is asked. After two asks
    of 1.25 round trips and 8 ms each (56 ms at a 16 ms round trip, never over 150 ms) the frame
    is given up and a keyframe asked for, at most every 300 ms. Before, any frame that a repair
    could not complete cost a keyframe. Either side may be older: an older host ignores the
    request, and after three frames in vain the viewer stops waiting for it.
  - *Bitrate.* From 8 Mbps up to about 0.16 bits a pixel at 60 a second (20 Mbps at 1080p, 35 at
    1440p, at most 60), decided with the viewer's loss reports every 500 ms by the rate control
    of screen shares (`video::Rate`): it grows until loss or a queue shows a limit, stays just
    under it and tries it again after 10, 20, 40 and 80 s in 2 % steps. The queue is what the
    last two pings (every 200 ms) both took above the quietest one: 15 ms stops growth, 40 ms
    cuts. Before 0.1.37 it grew by a tenth with every report until it lost 3 %, fell by a
    quarter and climbed into the same limit again, every few seconds.
  - The journal's line about a viewing session counts keyframes asked, fragments resent and
    pictures given up.

  `remote/sim.rs` plays the real host and viewer code over a simulated network; its `table` test
  (on request) prints how each kind of network fares.
- **Audio:** the PC's sound as 20 ms Opus frames, only while allowed; the controller plays it
  on the default output with a 60 ms prefill and drops above 200 ms.
- **Input:** batched per frame and sent in the same frame (before 0.1.25 it waited for the
  next one), one move per batch at the pointer's latest position before any press; each
  datagram sent twice and repeating the previous batch;
  the controlled PC applies batches once, in order, through `SendInput` (scan codes, so games
  see keys; absolute moves over the virtual desktop that reach every edge pixel; relative
  moves while its pointer is hidden). Every 100 ms the controller sends what it holds, so a
  lost key-up never leaves a key down. Pausing, a permission change and the end release
  everything held.
- Media and input run on the link's own thread and runtime with the 1 ms timer and MMCSS
  priority, like calls, so a game's load does not delay them.

Not verified on real networks yet: NAT traversal beyond loopback (the router port was checked
against the owner's router only), adding the firewall rule through the UAC prompt, behaviour
under real loss.
Windows only for being controlled; injection reaches elevated windows only while the
helper runs (or Leech itself is elevated), and never the UAC prompt or the lock screen.

**Latency (0.1.25).** Windows Graphics Capture only delivers a picture when the screen
changes. The capture used to drop a picture that came sooner than the frame interval after
the last one, and the encoder dropped one it got early, so the last change before the screen
went still (a window let go, a menu opening) could stay unseen until something else moved.
Now an early picture is kept and sent when its frame time comes; only the newest one waits.
The duplication fallback still drops early pictures.

**Latency (0.1.29).** Measured on the owner's PC over loopback, from a change on the screen to
the decoded picture (`picture_latency_on_this_pc`, on request): about 16 ms while the screen
moves all the time, as in a game (32 ms before), and about 31 ms for a change on a still one (48 ms
before):

- Decoded pictures are read back through one reused staging texture. Media Foundation's own
  read-back made a texture and a copy per picture and took most of the time.
- The controller's mouse is read on a thread of its own (`platform/src/raw_mouse.rs`) and leaves
  within about 2 ms, instead of with the window's next frame. Motion goes out once per datagram,
  since the next one repeats it; presses still go twice.
- Up to 120 pictures a second when the host's display shows at least 90 and the controller's
  decoder takes under about 9 ms per picture. The host falls back to 60 for good when its encoder
  cannot keep up, and so does the controller's side above 11 ms.

The network between the two PCs comes on top and is not measured here.

**Latency (0.1.30).** At 120 pictures a second the encoder runs in its fastest mode, which takes
about 1.3 ms off a moving picture (17.0 to 15.7 ms, two runs each, one PC). Two things these
numbers leave out:

- A lost datagram cost a round trip and a whole new picture, seen as a short freeze. Repairs (see
  Video) cover a single loss per eight fragments at once, for about an eighth more data.
- A picture waited for the one before it to leave the display's queue, up to one refresh (7 ms at
  144 Hz, 17 ms at 60 Hz). While the other screen fills the window, frames now replace each other
  (`PresentMode::Mailbox`, Direct3D 12 only, at most 250 a second) instead of queueing.

**Latency (0.1.36).** Same measurement: about 15 ms while the screen moves and about 20 ms for a
change on a still one, when the PC has a processor to spare. With every processor busy, as under a
heavy game, a change took 66 to 91 ms and up to 12 of 160 never arrived. The hardware encoder
reports its pictures on threads of Windows' own, which MMCSS does not reach, and the decoder
thread had no priority at all. The decoder now joins MMCSS, and while any media loop runs the
process goes one step above normal priority (`timer.rs`): 15 to 27 ms under the same load, none
missed (three runs each way, taking turns, both ends on one PC). The test's own clock runs at the
highest priority since then, so it does not measure its own waiting.

## Who watches your stream — December 13, 2026

While this device shares its screen, the avatars of the people watching stand in a column at the
left edge of the primary display, over the game, for as long as they watch (up to eight, then a
count). When someone comes or goes, "X joined your stream" or "X left your stream" drops in at
the top centre for about three seconds. Both are windows that never take focus
(`ui::stream_viewers`, `ui::overlay`, `platform::overlay_window`), and Windows leaves them out of
every screen capture (`WDA_EXCLUDEFROMCAPTURE`), so viewers never see them. They also show while
Leech is minimized.

**Over games.** A game that goes fullscreen later becomes topmost itself and used to land above
them. `platform::overlay_keeper` looks four times a second, on its own thread, whether another
program's window covers one of them and only then puts it back on top, without focus. That covers
borderless and "fullscreen optimized" games. A game in real exclusive fullscreen shows nothing but
itself, and drawing into it would need a hook that anti-cheat bans, so Leech never tries: where
Windows reports it (`SHQueryUserNotificationState`), the journal says so once per share and the
short share tick tells who came (rising) or went (falling), if notification sounds are on. Tested
with an own topmost window made after the overlay; not with a real game yet.

**Putting a face away.** Hold an avatar for 0.8 seconds while the ring round it fills; letting go
early cancels. It slides into the edge and leaves a slim handle, and a click on that brings it
back. It stays away until the share ends; **Show hidden viewers** in the share button's right-click
menu brings back everyone. Only faces and handles take clicks: the same thread watches the pointer
and lifts the window's click-through only while the pointer is on one of them, and never while a
game hides the pointer.

**Away.** A face turns grey with "away" on it while its owner only hears the stream: Leech is
minimized or covered, or shows something else, with no picture-in-picture. The viewer's Leech
looks every 60 ms (`apps/desktop/src/attention.rs`, `platform::visibility`): the picture counts as
seen while at least 3 of 16 points of it belong to Leech's own window. It tells the call in eight
bytes of Opus padding (`discord-voice/src/attention.rs`, RFC 6716 section 3.2.5), which every
decoder skips: in the next microphone packet, or in an encrypted silent one that sets no speaking
state. A change goes out three times 20 ms apart, and every two seconds again. The streamer's
Leech reads and removes it after decryption; whoever is unheard for 6.5 seconds, or uses another
client, shows in normal colour. Not verified live: whether Discord forwards such packets for
someone who is muted by the server or has never spoken (Leech announces the audio source again when
it starts watching), and that no other client shows a speaking ring for them.

**Show who is watching** in the share dialog, or Show Who Watches My Stream in the call options,
turns them off.

Who watches comes from the stream's own voice connection: opcode 11 names who is connected and
opcode 13 who left (unofficial, already used for DAVE). `--demo --demo-voice --demo-viewers`
previews it, `--demo-viewers=one`, `=many`, `=hold`, `=hidden` and `=away` one state each, and
`--demo-backdrop=dark` or `=bright` paints something behind it; add `--demo-offscreen` to keep the
preview out of sight. Not verified in a live stream yet.

## Asking for a stream — December 22, 2026

Right-click **Share your screen** in a call: **Ask to stream** opens the choice for the other person
at once, or lists who could be asked when there are more; people who share already are left out.
**Stream to yourself** is there too.

**Picking a window (0.1.38).** Whoever asks sees what the other has open as closed windows with a
name, and a **With sound** switch. The other hears nothing of that. Once one is clicked, they get the
same notification as for remote control, for 15 seconds: who asks, which app, with sound or without,
and the window's title, which only their own PC knows. **Accept** starts the stream at 1080p and 60 a
second without bringing Leech up or taking the keyboard; the small **Decline** says no, and only the
two buttons count. Whoever asked sees that it waits, was declined, not answered, closed meanwhile or
could not start, and is taken to the stream when it starts. Before 0.1.38 a yes opened the share
picker of the one asked.

*What is told.* Windows go by their app's name (`platform/src/open_apps.rs`: the program's own
description), never by their title, which would tell the page, chat or file open in them. Programs
that run other apps are the exception, since only the title names those: the part after the last
" - " for Windows' own, before the first for Java and Python. Alt+Tab's rules decide what counts as a
window; minimized ones and Leech's own are left out. Only friends in the same call get app names, and
only while **Let Friends See Which Apps I Have Open** in the call's options is on; anyone else in the
call sees the screens alone. The list goes out at most once a second per person, and only what is on
it can be asked for.

The requests are silent direct messages like remote control's (`client_core::remote`): `showwhat`
asks for the list, `shows` answers with it (hexadecimal, at most 1700 characters), `show` names one
of it by number and says whether with sound, `showyes` and `showno` answer. They are taken only from
people in the same call. Leech before 0.1.38 does not know the first two, so its list never comes and
the choice closes after 12 seconds, saying that they may need the newest version; its own `show`
names nothing and ends as not answered. A person who declined is not asked again by the same sender
for 30 seconds. `--demo --demo-voice --demo-ask=menu`, `=who`, `=listing`, `=pick`, `=waiting`,
`=starting` and `=incoming` preview it. Not verified between two live accounts yet.

## Screen sharing

In a connected call, select **Share your screen**, choose a display/window, 480p, 720p or 1080p, 15/30/60 fps, cursor visibility and optional **Share system audio**, then select **Share screen**. The screen button changes to **Stop sharing** while starting/sharing; it also remains available in the compact call controls. Call microphone controls remain independent. All presets are selectable without Nitro, but Discord acceptance and sustained frame rate are not guaranteed.

480p uses 854×480 pixels and a target video bitrate of 2 Mbps at 15/30 fps or 4 Mbps at 60 fps.

Capture uses macOS 14+ ScreenCaptureKit or Windows Graphics Capture. Windows Graphics
Capture receives almost no frames from a fullscreen game that presents through
independent flip or exclusive mode (Counter-Strike 2 sent 4–8 a second, and nothing once
focused), so while a shared window covers its whole display and is on top, Windows reads
that display through DXGI desktop duplication instead and returns to the window capture
when the game leaves fullscreen, is minimized or is covered. Duplication never runs while
the window is hidden, so nothing else on the display is shared. A window that fills its
display is captured without the cursor. On macOS,
Share Screen offers the native `SCContentSharingPicker` to choose one display or
window. Source discovery only advertises that choice; it does not enumerate private
window titles, request screen-recording permission or open the picker. The owner
confirms quality/audio, then explicitly shares to open the system picker. Cancel,
call teardown and a two-minute choice deadline stop the pending request; no source
is silently selected or retried. Legacy direct display/window filters retain their
existing screen-recording permission requirements. When audio is enabled for a
window, ScreenCaptureKit captures its owning application's audio, which may include
other windows in that application; this is not isolation of one window's audio.
Leech's own playback remains excluded. No microphone is captured by screen sharing.
The native picker has not been opened during synthetic verification.

Source discovery alone does not start streaming. Closing or minimizing a selected source may pause frames or end capture, according to the native API. The initial Windows adapter accepts any source whose pixels fit one 3840×2160 frame (so 5120×1440 and portrait 2160×3840 pass; 3840×2400 and 5K do not); this bound is unverified on such monitors. Changes to screen-server metadata, lost video permission, leaving the call and logout stop sharing. The sender never starts itself after reconnection.

Windows capture requests border removal when the native `IsBorderRequired` API is
supported (Windows 11), and keeps the system's default border on Windows 10 builds
without it or if the capability check fails. This avoids an unsupported border
request aborting capture startup. Native Windows verification of this correction is pending.

Linux uses the desktop ScreenCast portal and PipeWire. Share Screen opens the system
screen/window picker after the quality dialog; source discovery never opens that picker.
The default is 720p30. The worker tries modern VA-API, legacy VA-API with CPU scaling,
NVENC with GPU scaling, NVENC with CPU scaling, then the existing OpenH264 software
encoder. The call stage identifies the active encoder and software fallback.
On Niri, portal frames receive pipeline running-time timestamps before frame-rate
filtering. This handles Niri 26.04's constant presentation timestamps, which otherwise
freeze the preview and prevent video from reaching a viewer who joins later. Detection
uses the colon-separated `XDG_CURRENT_DESKTOP` list; other desktops retain their source
timestamps and all existing hardware/software encoder choices remain available.
Synthetic coverage reproduces the timestamp failure; native/live delivery still needs
verification. Run the offline regression without capturing a desktop or joining a call:

```sh
cargo build --locked -p discord-voice -p platform --features winit/wayland --example linux_screen
target/debug/examples/linux_screen
target/debug/examples/linux_screen --niri-timestamps
```

GPU buffers stay native where driver/plugin
negotiation permits; zero-copy is not guaranteed, especially across GPUs. Local preview
is capped at 640×360/10 fps and suspended when minimized or viewing another channel.
The system picker requires a ScreenCast-capable portal backend. Native X11 sessions
also offer an explicit “Entire X11 desktop · all monitors · no portal” source using
GStreamer's `ximagesrc` (Good plugins). This shares the whole desktop, not an individual
window; cancelling or failing the portal never selects it automatically. The existing
7680×4320 source caps and bounded encoding/preview queues apply. Native X11 capture
remains unverified. AV1/H.265 sending is not included.

The legacy fallback requires an available `vaapih264enc` from GStreamer VAAPI;
`vapostproc` alone does not supply it. It uploads CPU-scaled NV12 frames to the
hardware encoder, so some CPU use remains expected. No legacy plugin or driver is
installed automatically. Missing or failing encoders continue through the existing
fallback sequence. Haswell/i965 encoding and live Discord delivery remain unverified.
On a Linux machine with that encoder, run
`cargo run --locked -p discord-voice --example linux_screen -- --legacy-vaapi`
to check synthetic preview, readiness gating and a decodable H.264 keyframe with
inline parameter sets, without joining a call or capturing a screen or microphone.
The check fails if the legacy encoder cannot start; it does not silently use software.

System audio defaults off on Linux and Windows. It shares other applications' playback,
even when sharing one window, and excludes Leech's own audio, including call playback
and watched streams. Exclusion happens at capture on the sender: a viewer cannot remove
their voice once another sender has mixed it into stream audio. Other apps' notifications
and audio remain included. macOS retains ScreenCaptureKit's current-process exclusion.

Linux captures individual playback streams through PulseAudio's per-stream monitor API,
also implemented by PipeWire's PulseAudio server. It excludes Leech and streams whose
application identity cannot be established; it never falls back to a whole-output monitor
or microphone. The ScreenCast portal grants video only; audio uses the existing desktop
audio access, including Flatpak's PulseAudio socket permission. A separate bounded worker
handles discovery, capture and mixing outside video encoding and rendering. No applications
are moved between outputs and no virtual device is installed.

Windows uses native process loopback with `PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE`,
excluding Leech and its child processes across outputs. This requires Windows build 20348+
(Windows 11 or Windows Server 2022; ordinary Windows 10 22H2 is older). Leech tries float
with native conversion first, then the plain float and 16-bit PCM setups of Microsoft's
sample, after system audio failed to start on a tester's Windows 11 23H2 PC. If none starts, or the
worker stops later, the share continues as video only, a warning names the failing
WASAPI step and HRESULT, and `stream.log` records it. There is no whole-output fallback.
Neither adapter records to disk. Activation runs on the Windows thread pool, so it failed
with `RPC_E_CHANGED_MODE` once CPAL's device-change callbacks had left a pool thread in a
single-threaded apartment; `vendor/cpal` patches those callbacks (see its `SEREIN-PATCH.md`).

Native contracts: [PulseAudio per-stream monitoring](https://www.freedesktop.org/wiki/Software/PulseAudio/Documentation/Developer/Clients/WritingVolumeControlUIs/)
and [Microsoft process-loopback capture](https://learn.microsoft.com/en-us/samples/microsoft/windows-classic-samples/applicationloopbackaudio-sample/).

Both feed the existing stream RTC connection with 48 kHz stereo Opus at 128 kbps and
DAVE/transport encryption, independently of microphone mute. Capture output is gated
by secure readiness. The transport keeps at most 100 ms pending, sends one 20 ms frame
per tick, and clears queued/pending PCM on encryption transitions or a 100 ms stall.
Capture buffers carry their encryption generation; late buffers from an earlier
generation are discarded even if a pause and restart happen between worker iterations.
Stop sharing and call teardown release audio together with the screen capture.

The offline debug command is `cargo run --offline --locked -p discord-voice --example linux_screen`.
It compiles the actual portal/pipeline/worker modules on Linux with GStreamer,
checks pre-cancellation without D-Bus, and exercises synthetic preview, the secure-readiness
gate, stereo audio, bounded slow-consumer behavior, oversized-buffer rejection and software
H.264. It never captures a desktop or opens an audio device. Native Linux portal interaction,
VA-API/NVENC, package installation, performance and Discord viewing remain unverified.
Windows process exclusion, Linux application selection and actual remote sound still
require owner-controlled tests; synthetic samples do not establish those outcomes.
Use two clients with headphones, enable audio on the sender, play another app and speak
from the viewer: the app should be audible without the viewer's voice returning in the
stream. Repeat while starting/stopping apps, changing outputs, rekeying and stopping sharing.

The native demo (`cargo run --locked -p leech -- --demo --demo-voice`) exposes a synthetic picker without OS source discovery or capture. Live screen sharing requires the same owner-controlled login gate as voice testing. See [compatibility and limits](discord-compatibility.md#outgoing-screen-sharing--september-11-2026).

## Camera in calls (macOS, Windows and Linux)

### Windows hardware encoder contracts

Camera and screen sharing use the same Media Foundation hardware encoder. Forced
keyframes use an unsigned `VT_UI4` value, as required by
[`CODECAPI_AVEncVideoForceKeyFrame`](https://learn.microsoft.com/en-us/windows/win32/medfound/codecapi-avencvideoforcekeyframe).
An encoder that rejects a differently typed control causes software fallback.

The MFT's [`cbSize`](https://learn.microsoft.com/en-us/windows/win32/api/mftransform/ns-mftransform-mft_output_stream_info)
is its minimum output-buffer capacity, not the compressed sample length. Caller-owned
output allocations may use up to the larger of one bounded 32-bit raw picture and
the existing encoded-frame cap. The actual sample length is still checked against
the original camera/screen-share encoded-frame limit before it is copied or sent.
Encoders that provide their own samples do not require a caller-owned output allocation.
Synthetic native-buffer tests cover these contracts without opening an encoder or
capture device; hardware acceptance and live Discord delivery remain unverified.

Discovery tries every hardware H.264 encoder the system lists, not only the first. On
multi-GPU machines an integrated encoder ranked first can refuse the configuration, and
NVIDIA's encoder can refuse `ActivateObject` with `MF_E_GRL_VERSION_TOO_LOW` on Windows 11;
its CLSID is then created directly. Before this, such machines streamed 1080p through
OpenH264, built without its x86 assembly: about 39 ms per frame, so 30 and 60 fps both
lagged. `cargo xtask package` now requires NASM on x86, which brings that to about 9 ms.

Windows screen sharing keeps pictures on the GPU. The D3D11 video processor scales each
captured BGRA texture to NV12 at the stream size (BT.601 limited range, letterboxed like
the memory path) on windows-capture's device, and that adapter's hardware encoder reads
the texture in place. The local preview is a small readback every 100 ms. If the video
processor or encoder refuses, capture returns to frames in memory and the fallbacks above;
frames in flight are dropped and the next memory frame starts with a keyframe. Scheduled
IDR pictures are 3,000 frames apart: viewers request others with PLI/FIR, and DAVE
transitions force one. In a synthetic 2560×1440 to 1080p60 test on one Windows 11 desktop
with an NVIDIA GPU, encoding took about 7 ms per frame on this path, 15 ms plus readback on
the memory path, and OpenH264 took 9 ms (39 ms without NASM) after CPU conversion. A synthetic test compares the GPU conversion with
the memory path and decodes an in-place encode; live Discord delivery remains unverified.

A game that saturates the CPU used to starve normal-priority threads, freezing voice and
the stream together. Media loops now join the MMCSS `Audio` task and audio callbacks
`Pro Audio` (priority 13 and 15 instead of 0 on Windows 11), and the capture device asks for
the highest GPU scheduling priority, as OBS does. Windows caps MMCSS threads' share, so
the game keeps most of the machine.

Shares of games still fell to 12-34 encoded frames per second of 60 (owner's statistics,
2026-10-31), with 18 ms average encodes. The hardware encoder's events were polled with
1 ms sleeps, twice per picture, and a busy system stretched each sleep to a 15.6 ms timer
tick. Since 0.1.12 the encoder thread blocks on Media Foundation's event callback
(`BeginGetEvent`) instead, and a share raises the process's GPU scheduling class to HIGH
(REALTIME needs administrator rights). Measured on one RTX 3060 desktop with CS2 running,
1440p to 1080p60, 600 frames per run, two runs each: the polling encoder once fell to
22 fps (p50 15.5 ms, 283 late frames), while the event-driven one held 59-60 fps (p50
3.5-4.7 ms, worst 44-86 ms). A real viewer's frame rate under a game is not yet measured.

A fullscreen window (a game or a video) is shared through DXGI desktop duplication. Its
capture loop waited in `AcquireNextFrame` for up to 100 ms, holding the device the encoder
reads pictures through, so fullscreen shares encoded 4-8 fps at 100-190 ms a picture with
the GPU idle (owner's log, 2026-11-02). Since 0.1.13 it never waits there: it looks with no
timeout and sleeps until pacing admits the next picture, like OBS's duplicator. The live
`duplication_delivers_converted_pictures` test, encoding on another thread as a share does,
went from a 34-35 ms median (worst 200-290 ms) to 1.4 ms (worst 4-20 ms) over 60 pictures
of a playing video on an RTX 3060.

### Camera capture and delivery

The voice build can send a native camera after an explicit camera-on click in a
connected DM or guild call. The camera button remains available in narrow call controls.
A local preview replaces your avatar in both DM and guild call tiles, including when
you are alone or the participant roster has not arrived. Camera and screen-share
controls are available in the connected, waiting-for-others state.
Permission/device errors appear in the call stage.
Guild camera use requires STREAM permission. Camera-off, permission loss, call failure,
leave and logout stop capture. Peer join/leave rekeys preserve an enabled local camera;
outgoing media remains disabled until DAVE is ready. A transport reconnection stops
capture and requires another click. Demo mode never requests camera or microphone access.

An explicitly started screen share also shows a separate local tile while alone.
The worker retains at most one 640×360 RGBA preview (921,600 bytes), updated at
most ten times per second, plus the bounded UI texture and upload copy. Preview
resizing and color conversion run on the capture worker. Native raw-frame limits
still apply; encoding and network transmission wait for secure media readiness.
Stop, source failure, permission loss, leaving and logout release the preview.
These paths have synthetic coverage; native camera/screen capture and live Discord
viewing still require owner-operated validation.

Native capture prefers the closest supported size to the 640×480 encoder, with
a 1280×720 input ceiling (DirectShow preserves its existing 1920×1080 fallback).
macOS and Windows rank native modes by dimension
distance, then distance from 15 fps; macOS explicitly locks the device format
and supported frame duration; AVFoundation aspect fitting preserves nonmatching
native ratios with black bars before the callback. Windows drivers without
frame-rate metadata retain their bounded fallback and rank after known rates at
the same resolution. Linux probes each candidate with its effective
V4L2 interval before ranking it and reapplies the selected interval after the final
format change. Drivers without interval metadata rank last at the same resolution.
Capture is converted to 640×480, capped at 15 encoded frames/second, encoded on a worker with a
600 kbit/s target (not a measured bandwidth guarantee). The worker prefers the platform
hardware H.264 encoder, the same VideoToolbox and Media Foundation encoders screen sharing
uses, and VA-API or NVENC through a private GStreamer pipeline on Linux. OpenH264 remains
the fallback when no hardware encoder is available and when one fails mid-capture, which
switches the remaining capture to software rather than ending it. Every path requests the
Baseline profile and codes each picture as an IDR, so the wire format is unchanged; a
hardware encoder whose output is not independently decodable is rejected in favor of the
software one. macOS retains one pending
BGRA frame (1,228,800 bytes). Windows validates each native buffer against a 3,194,880-byte
ceiling (including row padding), requests one source buffer and queues at most one
921,600-byte RGB frame. Linux requests two mapped buffers, accepts at most four of
4 MiB each, and decodes YUYV or MJPEG on the worker with a 4 MiB JPEG allocation limit.
One RGB preview, one encoded frame (128 KiB), and up to 256 RTP
packets from one bounded frame are retained. Frames are independently decodable to tolerate
drops. DAVE H264 frame encryption precedes RTP fragmentation and the existing authenticated
UDP transport. No camera recording or cache is created; the codec is included on supported platforms.

Video SSRC assignment, H264 selection and opcode 12 announcements follow the
[public interoperability implementation](https://github.com/dank074/Discord-video-stream/blob/master/src/client/voice/BaseMediaConnection.ts)
(checked September 11, 2026); these normal-user video extensions remain unofficial and
live-unverified. This initial sender has no adaptive
bitrate or RTP retransmission. Physical
permission/device behavior, delivery to the official client and network-loss performance
require the owner-controlled live gate; an offline launch does not establish those results.

Windows, macOS and Linux expose a camera picker in Voice & Video settings and beside both call
camera controls. Discovery runs on a worker without starting capture. macOS uses AVFoundation device discovery; Linux queries up to 64 V4L2 nodes without configuring or streaming them. Up to
32 device IDs (4 KiB each) and names (256 bytes each) are retained. The selected
ID is session-local. Refresh discovers added/removed devices; a missing selected
device is reported rather than silently opening another camera. Changing selection
stops active capture and requires another camera-on click.

Voice & Video also offers an explicit **Preview camera / Stop preview** control outside
calls. It reuses the bounded camera worker and latest-frame texture; frames have no
network sender and are never recorded. Closing the voice settings page, changing
camera, joining a call, logout, or an error stops the preview. During a camera-enabled
call, settings show the existing call preview. Demo mode never opens a camera.
Physical capture and native permission behavior still require owner verification.

Media Foundation selects a native mode at or below 1280×720 and uses its
video processor to resize/convert to 640×480 RGB32.
DirectShow discovery/capture additionally covers virtual cameras such as OBS and
NVIDIA Broadcast, which may not appear in Media Foundation enumeration.
Its native input is limited to 1920×1080, converted to RGB24 and fitted into
640×480 with aspect-preserving area averaging (each pixel averages the source pixels it
covers, at most 3×3) and black bars. Windows' converter behind NV12-only sources such as
OBS Virtual Camera reports `biPlanes = 3` on the RGB24 type; that field is ignored, since
it means nothing for packed RGB. Before October 29, 2026 it was rejected, so OBS Virtual
Camera always failed with "Camera did not provide a bounded 640×480 RGB frame". It retains
one callback frame (at most 8,294,400 bytes) and validates the negotiated input
allocator against eight buffers of at most that size each. Vendor-driver and
upstream decoder allocations remain separate from those application limits.
Default selection falls back to DirectShow when Media Foundation lists no devices.
Allow desktop camera access in Windows
Settings > Privacy & security > Camera; Windows N may require the Media Feature
Pack. Linux tries `/dev/video0` through `/dev/video63` and uses the first accessible
progressive, single-plane YUYV/MJPEG streaming camera at or below 1280×720.
Linux fits nonmatching frames into 640×480 with black bars; temporary RGB
allocations are bounded by one 2,764,800-byte native image, one 921,600-byte
fitted image and one 921,600-byte output image. The session or sandbox
must already permit access to its device node; this implementation does not request
camera access through a desktop portal or change device permissions. Cameras
with no supported mode within the input ceiling are rejected before streaming.
The device-free format-selection check is
`cargo run --locked -p discord-voice --example camera_format`; native negotiation
and performance still require owner-operated hardware validation.

Frame waits time out after five seconds without a usable frame. A camera that never sent
one says so and points at virtual cameras, which (like OBS's) send nothing until their app
starts them. Camera status shows in the camera button's tooltip and failures as toasts,
not on the stage, where each line squeezed the DM call's avatars. Stop is checked at
most every 100 ms while waiting. Native driver initialization/teardown has no hard
deadline. The process-wide worker slot stays occupied until cleanup finishes so rapid
toggles cannot accumulate blocked capture workers. Native driver/codec allocations
are separate from application queue limits and are not a measured whole-process bound.

Windows uses the documented [asynchronous source reader](https://learn.microsoft.com/en-us/windows/win32/medfound/using-the-source-reader-in-asynchronous-mode)
and [bounded 2D buffer locking](https://learn.microsoft.com/en-us/windows/win32/api/mfobjects/nf-mfobjects-imf2dbuffer2-lock2dsize).
The virtual-camera fallback uses the documented DirectShow
[device enumerator](https://learn.microsoft.com/en-us/windows/win32/directshow/selecting-a-capture-device)
and [sample grabber](https://learn.microsoft.com/en-us/windows/win32/directshow/using-the-sample-grabber).
Linux follows the kernel's [V4L2 capture interface](https://www.kernel.org/doc/html/latest/userspace-api/media/v4l/capture.c.html).
Both feed the existing camera transport; no Discord wire behavior changed in this extension.

### Screen-share audio diagnostics

The existing opt-in `LEECH_VOICE_DIAGNOSTICS=1` reporter now also emits `StreamSend`
and `StreamReceive` summaries. `StreamSend` encode calls count captured 20 ms audio
frames encoded, encrypted and sent. `StreamReceive` receive calls count accepted
DAVE audio packets; mix calls count decoded frames offered to the parent call's output.
StreamReceive drops count audio/video DAVE decryption failures or a full playback/
decoder handoff queue. `video_send` counts complete encrypted H.264 frames sent;
`video_receive` counts decrypted frames accepted by the decoder queue, not displayed frames.
Each stream report also counts ticks with the transport key, DAVE ready, group ready,
pending transition, waiting, announced, capture ready and audio enabled flags set,
plus audio chunks observed in the capture queue before draining. These distinguish
closed security gates, missing capture data and active outbound video. Tick counts
reset every report; receiver capture-ready and queued-audio counts are always zero.
Windows also emits `ScreenAudio`: `capture_read` counts successful native buffer reads,
`capture_queue` counts chunks handed to the stream, `stalls` counts 50-ms event
timeouts, and `drops` counts packets rejected by the ready/epoch/queue gates. Initial
start and epoch restarts emit bounded checkpoints before/after the native calls;
`capture_restart` counts completed starts/restarts, while `resets` counts attempted
epoch restarts. This separates missing wakeups, empty native buffers and blocked
restart calls without logging audio. Dropped packets before stream readiness are expected.
On an encryption epoch change, Windows recreates the process-loopback client instead
of restarting it with Stop/Reset/Start. Each client's captured audio retains its original
epoch until disposal, so queued samples cannot cross the encryption transition.
Zero sender encode calls means no PCM reached the secure sender; sender activity with
zero receiver receive calls narrows the failure to forwarding, mapping or decryption.
Successful receives/mixes with no sound narrows it to silent source PCM or parent
playback/device gates. These counts do not prove audible sound and do not contain PCM,
participant IDs, credentials or signaling contents. The existing eight-report queue and
8,192-report / 8-MiB process-lifetime limits still apply. Enable it on both endpoints
only for the owner's deliberate test, then disable it after collecting the summaries.

### Remote video diagnostics

Every report line carries `at_ms`, milliseconds since the first reporter started, so
lines from different scopes can be ordered. `Transport` (call camera video) and
`StreamReceive` (watching a screen share) lines append a `video:` group whenever any
remote video counter is non-zero. Each counter names one place a picture can be lost
between the UDP socket and the display, so a frozen viewer is diagnosed from one line:

- `packets` / `rtx`: accepted video RTP packets (including restored retransmissions),
  and received retransmission packets (payload 102). Leech NACKs missing packets and holds
  later ones up to 250 ms, so announced RTX sources repair gaps without a keyframe.
- `open_failed`: packets of any payload rejected by the transport AEAD.
- `not_ready`: video packets received before the DAVE session was ready or from a
  user outside the group; expected briefly after joining or an epoch change.
- `unknown_ssrc`: packets on a video SSRC no sender announced.
- `incomplete` / `complete`: pictures the RFC 6184 depacketizer discarded (sequence gap
  or missing marker) versus intact encrypted access units.
- `decrypt_failed`: access units that failed DAVE decryption.
- `gated`: predicted pictures rejected because a keyframe is still owed after loss.
- `queue_full`: frames dropped because the decoder thread was behind.
- `decode_queue_ms` / `stale_frames`: maximum decoder queue wait and late pictures. A
  picture that waited over 150 ms is still decoded, so the references stay whole, but is
  shown only when no newer picture of its source waits behind it; the decoder catches up
  in a few milliseconds instead of asking the sender for a keyframe. A backlog older than
  500 ms is dropped and refreshed by a keyframe. The native macOS pipeline drains every
  three submissions.
- `keyframes` / `keyframes_without_params`: keyframes handed to the decoder, and how
  many lacked inline SPS/PPS. A rebuilt decoder cannot start from those.
- `pli_sent`: Picture Loss Indications sent (at most one per owed sender per 500 ms).
- `awaiting_ticks`: 20 ms ticks spent waiting for at least one sender's keyframe.
- `decoder_errors`: decoder failures reported by the decoder thread.
- `pictures`: decoded pictures delivered to the display sink.
- `picture_gap_ms`: the longest gap between delivered pictures in the window (a
  maximum, not a sum). Zero until the first picture is delivered.
- `stall_ticks`: ticks where a source was announced but no picture had arrived for a
  second. Each of those ticks asks every announced sender for a keyframe.

A `signal:` group appears on the same lines whenever any signaling counter is non-zero.
It records opcodes only, never their contents, so a handshake that never completes names
its own missing step: `text` and `binary` count all received events, `other` counts text
opcodes without a dedicated slot, and `ready` (2), `session` (4), `clients` (11),
`sender` (12), `prepare_transition` (21), `execute_transition` (22), `prepare_epoch` (24),
`external_sender` (binary 25), `proposals` (binary 27) and `commit` (binary 29/30) count
the negotiation. Outbound messages are `key_package_sent`, `transition_ready_sent` (23),
`subscribe_sent` (12) and `sink_wants_sent` (15). Only `execute_transition` makes DAVE
ready, so a stream that reports a transport key with `dave_ready=0` and no
`execute_transition` stalled in the MLS handshake rather than in media.

Two recovery paths depend on these counters. A viewer refreshes its video sink wants
every five seconds, and every second while stalled, because Discord stops forwarding
video when that subscription lapses. Separately, video that stops cleanly leaves nothing
marked lost, so no per-picture signal would ever request recovery; after a second without
a decoded picture every announced sender is asked for a keyframe until one arrives.
Both are visible as `sink_wants_sent`, `stall_ticks` and `pli_sent`.

When Discord itself ends a stream, its `STREAM_DELETE` carries a `reason`. Both the
sharer's status and the viewer's notice now show a message derived from it (for example
"Discord reported the stream as ended") instead of the same text a local stop shows, and
an unrecognised value still reads "Discord ended the stream". A `user_requested` deletion
stays silent because it is the local stop acknowledging. With the diagnostics variable set,
the bounded raw value is also printed as `[Leech voice Stream] discord_delete_reason=…`.

Linux application audio reports under `ScreenAudio` as well: `capture_restart` counts
completed application enumerations, `capture_read` monitor reads, `capture_queue` chunks
handed to the stream, `resets` epoch or roster resets, `stalls` 100 ms stalls, and
`app_inputs`, `app_captures`, `app_excluded`, `app_chunks` count the applications the
enumeration allowed, monitor captures started, applications excluded after a failed
capture, and mixed chunks sent. `app_inputs=0` across a share means no other application
exposed a PulseAudio stream with `application.process.id` and
`application.process.binary`, so there was nothing to capture; `app_excluded` rising with
`app_captures` means the server refuses the isolated monitor for that application.
`app_captures` rising while `app_chunks` stays zero means captures start but the
enumerate/verify handshake never completes, which `resets` confirms when it matches `wakes`.

`app_ready` counts captures whose monitors all connected, the step before the confirming
enumeration; `app_captures` rising while `app_ready` stays zero means the monitors never
connect, and both rising while `app_chunks` stays zero means the confirmation keeps
restarting.

Per-application capture attaches to one sink input through PulseAudio's monitor-stream
interface. Sink-input indices are recycled as applications restart their streams, so an
attachment can name an index that is already gone; such an attachment never connects and
never fails either. Each attachment is therefore tracked on its own: it is dropped after a
second without connecting and retried from the next listing under a freshly listed index,
and it is only mixed once a later listing shows the same application still holding that
index. Applications are listed every 500 ms regardless of what the server reports, because
a roster that changes continuously must not stop the confirmations. `app_dropped` counts
attachments discarded this way; a steady trickle is normal for an application that keeps
restarting its stream, while `app_dropped` matching `app_captures` with `app_ready` at zero
means no attachment ever connects. Compare against
`parec --monitor-stream=INDEX -d SINK.monitor`, which uses the same interface.

Linux screen capture reports under `ScreenVideo`: `receive` counts pictures taken from the
pipeline, `encode` times the software encoder, `drops` counts pictures left in the pipeline
because the transport had not drained the previous one, and `stalls` counts passes where the
pipeline offered nothing. A share that freezes with `stalls` high and `drops` at zero means
the desktop stopped producing pictures; `drops` rising instead means the encoder or the
transport is behind and the pipeline is being held back, which throttles the capture source
until it drains. Software encoding a desktop is the usual reason for the latter, so compare
`encode` against the frame interval before concluding anything about the network.

A capture source with nothing new to send still emits a keepalive picture once a second, so
a frozen share shows as a run of seconds carrying only that keepalive rather than a gap
between pictures. Such a run is reported once it ends as
`[Leech voice Screen] capture_slow_ms=… withheld=…`. A `withheld` of zero means the desktop
stopped producing pictures while the transport was keeping up, which is a compositor or
portal matter; a non-zero `withheld` means the pipeline was held back waiting for the
transport to drain, which throttles the capture source until it catches up.

Three lines name why a share ended, because the status only shows the most recent message
and a later stop overwrites it: `[Leech voice Screen] capture_stopped=…` from the capture
worker, `stream_transport_stopped=…` from its RTC connection, and `share_stopped=…` for the
message the desktop finally acted on. Read them in that order; the first is the cause and
the others usually follow from it.

Reading a freeze: `packets` rising with `pictures` at zero and `picture_gap_ms` growing
confirms the viewer is starved, not the display. High `incomplete` with `gated` and
`awaiting_ticks` near the full window and `pli_sent` rising but `keyframes` at zero
means the sender is not honoring keyframe requests. `keyframes` rising alongside
`keyframes_without_params` and `decoder_errors` means the decoder cannot restart from
the sender's keyframes. `packets` at zero with `awaiting_ticks` high means the media
server stopped forwarding. These are counts only; no video, identifiers or signaling
contents are recorded.

On Windows, use `Start-Process` to attach stderr to the GUI executable; direct shell
redirection can leave an empty file. After closing the previous test instance, run
the intended build on each endpoint with separate output files:

```powershell
$env:LEECH_VOICE_DIAGNOSTICS="1"
Start-Process .\dist\leech.exe -RedirectStandardError "$PWD\stream-debug-retest.log" -Wait
```

Start sharing promptly after launch so the bounded diagnostic budget covers the test.
Keep these local logs out of commits.

## Local microphone preview

Voice & Video settings has an explicit Start testing / Stop testing control, a live RMS
input meter and local playback through the selected speaker. Use headphones to avoid feedback.
The preview shares native device selection, microphone gain, speaker volume and the
selected processing profile with calls. It opens no Discord transport and records nothing. Opening settings
alone never opens streams. In a call the test borrows the call's own microphone: its frames go
to the speakers instead of the transport, which stays muted, and everyone else's audio waits.
The call's mute and deafen state is not touched, so both are as before when the test ends, and
what was recorded for the test is dropped before the first frame for the call. Leaving the voice
settings page, hiding the window, joining or leaving a call, logout and exit stop the test. The
button always answers: where the test cannot run, as in the offline demo, it says why.
The test inside a call is not checked live yet.
The existing eight-frame rings bound loopback PCM; meter state is one atomic value and is not
persisted. The meter is measured before noise suppression, which is what the sensitivity gate
judges; playback follows the gate.
`cargo run --locked -p leech --features demo -- --demo --demo-check-mic-preview`
checks settings rendering and capture guards without opening devices. Physical loopback and
microphone permission prompts remain owner-verified behavior.

Rapid mute/unmute invalidates partial callback PCM.

Recipient ringing consumes the confirmed local call scope. Session replacement or
local abandonment cancels initial and targeted ringing, clears dispatcher ownership
and rejects queued actions from the previous request. Targeted HTTP work checks the
latest ownership, membership revision and connection availability before polling
the network future; already accepted service writes cannot be undone.

Recipient actions also recheck latest validated service ringing and observed peer
presence when dequeued: Ring again requires an absent, non-ringing peer; Stop
ringing requires current service-confirmed ringing. Unknown ringing disables both
actions until call metadata arrives; relevant target/scope changes cancel pending writes.

Pending targeted ringing revalidates the requested recipient when call metadata
changes. An unrelated participant’s mute/camera update preserves an eligible
request; a target joining during a start, being removed, reaching the requested
service state, or losing its current call scope cancels obsolete work. The UI
continues to show service-confirmed state instead of reporting successful state
changes as failures.
