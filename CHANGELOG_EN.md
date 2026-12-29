# VKpyMusic changelog

[Back to the guide](README_EN.md) · [Русский](CHANGELOG.md)

## Version 2.4.0

- Full compatibility with the **YaJarvis 0.11.9+ Bluetooth mixer** (#262):
  - Fixed playback progress, pause position, and next-track preload readiness when core plays directly to a Bluetooth speaker (`music.pcm` returns `paced: true, pcm: ""`), and ensured any open local `aplay` process is cleanly closed when switching to core-mixed Bluetooth output.
  - Added `"mixed": true` reporting in `remote_state` / `music.state` when streaming through the Bluetooth mixer in Duck or Unchanged modes so Jarvis speaks over smoothly ducked VK music instead of hard-pausing (while Pause mode continues to pause as configured).
- Added **dynamic plugin card state (`provides: ["panel_state"]`, YaJarvis 0.11.9+)**: shows only **«Войти в VK»** and **«Токен VK»** before sign-in, and displays the account status (with cached profile name) alongside **«Проверить статус VK»** and **«Выйти из VK»** once signed in.
- Added a **“VK Музыка” Home screen widget (`widgets`, YaJarvis 0.11.9+)** with current status, one-click launchers for My Mix, Liked tracks, and track radio, pause/resume, queue summary, and a live loudness-normalization toggle.
- Added **`"types": ["music", "widget"]`** in `plugin.json` for YaJarvis 0.11.9+ catalog filtering.
- Added VK **`Album`** metadata (`album.title`) to track payloads so YaJarvis 0.11.8+ can report the album name when asked what is playing.
- Minimum YaJarvis version remains **0.11.2**, and permissions remain minimal (`["music.pcm"]`).

## Version 2.3.0

- Improved `music.pcm` output resilience (YaJarvis 0.11.3+ / 3+ speaker multiroom in 0.11.7+):
  - On transient multiroom / stereo pair errors or timeouts, the plugin no longer disables `music.pcm` for the remainder of the track; it temporarily plays locally and automatically reconnects to the group/EQ after 350 ms with a fresh `first: true`.
  - When an external output device (such as Bluetooth A2DP) drops mid-track, playback seamlessly falls back to the local `default` output without aborting the song.
  - Fixed playback position tracking and preload readiness when core returns empty local PCM with `paced: false`, while avoiding double-counting during `paced: true` multiroom startup buffering.
- Added a custom monochrome outline VK SVG icon (`icon.svg`) displayed on the plugin card, sidebar menu, and search in YaJarvis 0.11.6+.
- Added explicit handling for the `uninstall` RPC (YaJarvis 0.11.6+): cleanly stops playback, releases the audio output, and scrubs the saved token from memory and `data/vk_token.txt` before process termination.
- Updated the GitHub Actions release workflow to extract version notes from `CHANGELOG.md` so YaJarvis 0.11.7+'s “What’s changed” panel displays readable release notes before updating.

## Version 2.2.0

- Added **inter-track loudness normalization (EBU R128 / ITU-R BS.1770-4)** in pure Rust with no extra dependencies — `normalize` setting under “Queue and playback” with three modes: **Off** (`Выкл`, default), **Standard (−14 LUFS)** (matching YouTube Music / Spotify), and **Louder (−11 LUFS)**.
  - Uses a hybrid pipeline: persistent LRU cache in `data/vk_loudness.json` (up to 1,000 tracks), background pre-analysis of preloaded queue tracks (`preload_tracks`), zero-latency initial estimate from the first HLS segment / MP3 buffer, smooth cumulative gated LUFS refinement (no pumping), and a stereo-linked 5 ms lookahead peak limiter (C¹ S-curve attack, zero overshoot, minimal harmonic distortion).
  - Runs before `music.pcm`, so it works for local `aplay`, multiroom, stereo pair, Room EQ, and Bluetooth A2DP alike. Completely bypassed with zero CPU overhead when set to Off.
- Added interception of **“Моя волна” / “Мою волну”** (“My Wave”) voice requests into **My Mix** (useful on YaJarvis 0.11.5+ when Yandex Music is not installed or VK is explicitly selected). Plain “волна”, “новая волна”, and “моя волна кино” continue to use regular search.
- Streamlined the plugin card: removed `login`, `password`, `token`, and `otp_code` from the settings form and moved sign-in into three interactive card actions:
  - **«Войти в VK»** — step-by-step login and password prompt (2FA/OTP is only requested if VK asks for it); when already signed in, immediately checks and shows the profile status. Passwords are no longer stored on disk.
  - **«Токен VK»** — prompts to paste and verify a ready token when missing or expired; verifies and shows the profile when already saved.
  - **«Выйти из VK»** — asks for confirmation, then deletes the saved token, stops playback, clears the queue/cache, and prevents legacy settings from resurrecting the session after reboot. Upgrading from `<= 2.1.0` seamlessly migrates the existing token without forcing re-login.

## Version 2.1.0

- Switched output to **48 kHz stereo S16_LE** (`aplay -c 2`) and added reverse-RPC audio routing via **`music.pcm`** (`permissions: ["music.pcm"]`, YaJarvis **0.11.3+**): VK music now supports **multiroom, stereo pair, Room EQ / custom equalizer, and Bluetooth A2DP** output. On YaJarvis 0.11.2, the plugin gracefully falls back to direct local `aplay` playback.
- Added instant **`music.state`** and **`music.play`** push notifications to core on track change, pause, resume, seek, repeat, and stop, updating the web panel, history, LED ring, and Home Assistant immediately without waiting for the polling interval.
- Updated `plugin.json` settings for YaJarvis 0.11.3+: added `min`/`max`/`step`/`unit` to `preload_tracks` (0–20) and `mix_queue` (1–50) so they render as sliders (while staying backwards-compatible with 0.11.2), and grouped secondary fields into collapsible sections (`section`).
- Updated `jarvis-plugin-sdk` to tag `v0.11.3` and refreshed the `talk_mode` hint for `0.11.2+`. Minimum YaJarvis version remains **0.11.2**.

## Version 2.0.1

- Switched VK `audio.search` from date-added sorting (`sort=0`) to popularity sorting (`sort=2`); `play_result` now prioritizes official catalog tracks with cover art, supports matching across all query words (normalizing `ё`/`е` and punctuation), and filters garbled mojibake entries (`?4?...`, `\u{FFFD}`) out of fallback results.
- The currently playing track now starts immediately from its first segment (~5 s) and downloads the rest of the track completely in the background into the compressed cache (for both HLS and direct MP3, respecting the 20 MiB cache limit and free-RAM reserve).
- Increased the HLS lookahead queue from 1 to 3 segments (~15 s ahead of playback) so transient network stalls and segment retries do not cause audio dropouts.
- Increased the `aplay` pipe buffer in Duck mode from 8 KiB (~85 ms) to 32 KiB (~340 ms) and reduced PCM write chunks to 4 KiB (~43 ms) to keep the pipe steadily topped up.
- Removed `-q` from `aplay` so `vk-aplay-stderr` actually receives and logs ALSA `underrun!!!` events (while filtering the benign startup banner and expected `Aborted by signal` on stop).
- Added a best-effort priority boost (`nice -5`) for the `aplay` child process to reduce resampling jitter under load.

## Version 2.0.0

- Upgraded to `jarvis-plugin-sdk` 0.11.2 and **API 2** (`serve_rpc`, minimum YaJarvis version **0.11.2**). Network and blocking operations now run on `spawn_blocking`, keeping pause, stop, volume and dialog events responsive during playlist and library fetches.
- Removed network calls from fast voice commands (`command`, 2 s timeout) so My Mix, 2FA code submission and token checks can no longer trigger supervisor restarts. Added the `vk_check_token` tool.
- Added interactive plugin card actions (`panel.action`): **«Войти в VK»** (with a modal 2FA code prompt) and **«Проверить токен»**.
- Hardened `curl-impersonate` requests: restored TLS verification via a bundled `cacert.pem` (`--cacert` instead of `--insecure`), and moved URLs and POST bodies (passwords, tokens, signed CDN links) to stdin (`--config -`) so secrets never appear in `/proc/<pid>/cmdline`. Cached binary resolution and `+x` check via `OnceLock`, and removed the unused `curl_chrome110` wrapper from release archives.
- Removed local cover resizing (`artwork.rs`) along with 5 heavy dependencies (`image`, `ureq`, `rustls`, `base64`), delegating cover decoding up to 2400×2400 px directly to YaJarvis core.
- Improved audio quality and runtime efficiency: switched resampling from nearest-neighbor to linear interpolation, moved cancellation checks from per-sample to per-chunk, avoided spawning the `vk-pcm-diag` thread when `/proc/asound/card0/pcm0p/sub0/status` is absent, and supplied a fallback `PATH` for `aplay`.
- Fixed bugs in `vk::genre_id` (aligned with VK's official `audio.getPopular` genre table) and `hls::join_url` (no double slashes; proper handling of root-relative, protocol-relative and query-bearing base URLs).
- Cleaned up unused legacy Python `vkpymusic` files from the repository.

## Version 1.5.1

- The player downloads and decodes the next HLS segment while the current one plays. This reduces gaps between segments. Repeated `aplay` underruns are grouped into a summary.
- Liking a track saves it to My Music in VK. Unliking removes the copy by its saved ID. For older tracks, the plugin looks for a unique match in the library. It reports when VK does not confirm a save or removal.
- Added repeat one and repeat all for finite queues. Next still skips the current song in repeat one mode.
- Liked songs use the same list as the VK library, up to 600 entries. Start at a selected song, shuffle or append songs to the queue without replacing the current track.
- History now includes playback timestamps for up to 50 distinct songs. Seeking preserves the original timestamp.
- A single selector lets you pause, gradually lower the volume or leave playback unchanged during conversations. Ducking supports MP3 and HLS. The plugin honors previous settings until the first save.
- When you wake YaJarvis 0.11.2, the core pauses VK before the conversation starts. In ducking and unchanged modes, the plugin logs this command.

## Version 1.5.0

This version includes the changes from builds 1.4.3 and 1.4.4. For users upgrading from 1.4.2, the main player change is background preloading for MP3 and HLS.

- By default the plugin prepares the first 30 seconds of the next track. Set `preload_tracks = 2` to prepare the entire next track and the beginning of the second. Set it to `0` to disable preloading.
- The plugin keeps up to 20 MiB of compressed audio in memory for one previous track, the current song and upcoming tracks. Existing configurations may keep `cache_tracks`. The plugin ignores it.
- Switching accounts clears the previous session. Selecting a queued song preserves the other tracks, and background mix and radio requests no longer delay Stop.

The minimum YaJarvis version remains **0.10.28**.

## Version 1.4.4

- The plugin preloads upcoming tracks during playback, updates its plan when the queue changes and gives network priority to the playing track.
- One setting controls audio preloading. The default prepares the first 30 seconds of the next track. YaJarvis 0.10.28 remains the minimum version.

## Version 1.4.3

- Switching VK accounts stops playback and clears the queue, history and caches. Changing the queue size or OTP preserves the session. On first launch the plugin associates a legacy saved token with the current login. Upgrade with your previous login before switching accounts.
- A single song replaces the old queue. Picking a queued track keeps the rest. Background refills no longer delay Stop. Radio excludes the seed and the last 512 recommendations.
- Playback position follows audio written to the player and accounts for buffering. The panel receives metadata without direct stream URLs.
- YaJarvis 0.10.28 remains the minimum version. Legacy track IDs still work. If different owners share a numeric ID, refresh the list and select the track again.

## Version 1.4.2

Play similar tracks starts a radio queue based on the current VK recording. The first recommendation starts playing and replaces the previous queue only after VK returns playable results. Further pages use the same seed until VK runs out of new tracks. Next and voice skips still advance the current queue.

## Version 1.4.1

Previous steps back through up to 12 tracks and puts the current track at the front of the queue. The player makes up to three attempts to fetch and decode each HLS segment. If all attempts fail, playback pauses with the queue intact. Resume to retry or skip to the next track.

## Version 1.4.0

The minimum core version remains 0.10.28. Panels that support `can_reorder` can move or play queued tracks without interrupting mix refills. Refresh the queue if it changes during a move.

The plugin reports when playback releases the audio device and shares known likes from the loaded library and current session. Search suggestions use history and cached tracks locally. The YaJarvis 0.11.0-dev.68 panel only requests suggestions for YouTube.
