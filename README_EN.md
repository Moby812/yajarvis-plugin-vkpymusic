# yajarvis-plugin-vkpymusic

[![Downloads across all releases](https://img.shields.io/github/downloads/Moby812/yajarvis-plugin-vkpymusic/total.svg)](https://github.com/Moby812/yajarvis-plugin-vkpymusic/releases)

**[YaJarvis](https://github.com/newfpv/YaJarvis)** plugin (`kind: "rust"`, `api: 1`) that can **search for and play VK music right on the speaker**. It is a Rust package (a standalone binary), so unlike a Lua plugin it can download and decode audio itself and output sound through ALSA (`aplay`) — the same way the YaJarvis core does.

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

## Installation

In the YaJarvis web panel open **Connections → Plugins → Unofficial (community)**, find the `vkpymusic` plugin and install it, or upload `jarvis-plugin-arm64.zip` manually (release archives already contain everything needed — "plug and play").

## Requirements

- YaJarvis **0.10.28 or newer** (contract `provides: ["music"]`).
- A VK token for audio (see below).
- Music is output through `aplay` into the same ALSA mixer as Jarvis's voice. If something is playing simultaneously via Alice/YouTube, a sound-device conflict is possible.

## VK sign-in

The plugin has **two alternative ways to authorize**. Use only one: either fill in **login and password** (+ confirmation code if needed), or provide a **ready token**. You do not need to fill both at the same time.

1. **Login and password.** Fill in both fields (and `otp_code` with 2FA). On the first music request the plugin tries to sign in and get a token. If two-factor authentication is enabled, VK requests a code — you can enter it by voice command **«вк код <число>»** (or the `vk_submit_code` tool), or pre-fill the **«Код подтверждения входа (OTP)»** setting and the plugin enters it itself on the first music request.
2. **Ready token.** Leave the login and password fields empty, and paste into the **Ready VK audio token** field (bottom of settings) a token obtained via the vkpymusic library (class `TokenReceiver`). Use this option if login/password auth did not work (for example, VK asked for a captcha):
   ```bash
   pip install vkpymusic
   ```
   ```python
   from vkpymusic import TokenReceiver

   tr = TokenReceiver(login, password)
   if tr.auth():
       print(tr.get_token())  # copy this token
   ```

> **Why you can't just take a browser token.** VK opens the music API only to mobile-client tokens (the ones `TokenReceiver` issues). A regular browser token has no access to the `audio.*` methods.
>
> **Why curl-impersonate is needed.** VK rejects requests whose TLS fingerprint (JA3/JA4) and HTTP/2 headers look like a bot (regular `curl.exe`, `ureq`). The vkpymusic library bypasses this via `curl_cffi` with `impersonate="chrome110"`. The plugin does the same but bundles the **`curl-impersonate`** binary from the [curl-impersonate](https://github.com/lwthiker/curl-impersonate) project and calls it for all requests to oauth and the audio API. On devices without system CA certificates, certificate verification is disabled (`--insecure`) — this does not change the TLS fingerprint, so the Chrome 110 impersonation is preserved.
>
> **Captcha note.** The vkpymusic library solves VK-captcha by opening a browser (Selenium). There is no browser on the speaker, so if VK requests a captcha (usually after a suspicious sign-in or frequent attempts), auto-login will not work — you must paste a ready token obtained on a computer via `TokenReceiver`. This is a rare scenario.

## How music plays (HLS)

VK does not serve music as a direct mp3 but as an **HLS stream** (m3u8 playlist + MPEG-TS segments of ~5 seconds), sometimes encrypted with **AES-128**. Since there is no ffmpeg on the speaker and GStreamer is baked into a closed system library, the plugin parses the stream itself:

- parses m3u8 (including master → media playlists);
- downloads and, if needed, decrypts segments (AES-128-CBC);
- demuxes MPEG-TS (PAT → PMT → audio PID);
- decodes mp3 (via `minimp3`) or AAC (via `symphonia`);
- resamples to mono PCM and outputs it to `aplay`.

**Streaming start.** HLS tracks do not play "download everything → then play" but stream instead: the plugin quickly downloads only the playlist and the first (~5-second) segment, starts sound right away, and downloads/decodes the remaining segments on the fly. So the track starts almost instantly, without a ~10-second pause for a full download.

**Audio cache.** The plugin keeps compressed audio for the current track, one previous track and the selected upcoming tracks in RAM. It loads whole HLS segments or 64 KiB MP3 blocks, so a preview can slightly exceed 30 seconds. When playback switches tracks, downloads resume at the next segment or byte. If the server ignores HTTP Range, the plugin skips the cached prefix in the full response. The cache holds up to 20 MiB. Low memory can cause evictions or stop preloading. A full stop or account change clears the audio cache.

## Jarvis player

The plugin is declared as a music source (`provides: ["music"]`), so it connects to the **core's standard player** through the `music` RPC contract:

- starting music goes through the standard `play_music` tool (VK source); the track appears in the web player on the main page / `/player` and via `/api/music`;
- quick voice commands and the physical pause button work;
- automatic pause during Jarvis's speech (`volume`-ducking) and mutual pause with Alice.

A separate `vk_play` tool is not needed: when music is requested, the model uses `play_music`, which the core routes to our source itself.

### Player features

- **Queue and auto-advance.** If an artist/group is requested (e.g. «включи в вк группу кино»), the plugin builds a queue of up to 44 most popular tracks: the first plays immediately, the rest play in order — tracks replace each other automatically, without silence. A specific song («Кино Кукушка») plays on its own, without a queue.
- **Genres.** The command «включи [жанр]» (jazz, rock, classical, etc.) plays popular tracks of that genre as a queue via `audio.getPopular`.
- **My Mix.** The command «включи мой микс» starts VK's personal endless recommendation stream (see below).
- **Seeking.** `seek` commands from the web panel and voice work across the whole track, taking the duration into account.
- **Covers.** The playing track's poster is shown in the web panel; covers of "recently played" (up to 12 tracks) and the queue are also loaded into cache.
- **Liked tracks.** On the command «включи понравившиеся» the plugin takes VK "My Audio", shuffles them and builds a full queue.
- **Likes.** The like button in the panel and the voice commands «поставь/убери лайк» set a like via `likes.add` + `audio.add` (saving to "My Music") and remove it via `likes.delete`. The real like state is reflected in the web panel.
- **Recently played.** The history of the last played tracks (up to 12) is shown in the panel and bounded in memory so the cache does not grow forever.

### "My Mix" (personal recommendations)

The command «включи мой микс» (also «мой микс», «включи микс») starts the personal VK mix that the VK app shows as "Мой микс".

Unlike a regular playlist, the mix has **no fixed track list**: VK serves it in batches and keeps generating it on the fly. So the plugin:

1. finds the user's mix;
2. fills the queue up to the `mix_queue` setting (20 tracks by default) — the first one plays immediately, the rest go into the queue;
3. when the queue runs out, it fetches the next batch — music keeps playing without stopping.

VK is not obliged to honour the requested batch size and often returns 2–3 tracks instead of 25. So the plugin **tops up**: it requests further batches (`append` = 0, 1, 2, …) until it has enough tracks or VK starts returning empty pages/duplicates. This is why the queue used to contain only three tracks. How many tracks to keep is configurable (`mix_queue`, see "Plugin settings").

The mix is located like this: explicit ids accepted by VK (`common`, `my_music`) are tried first, then the VK catalog ("Главная"/"Моя музыка" sections), whose blocks carry mix cards. From the cards the plugin picks "Мой микс" by title, and if no title matches — the first card.

The mix uses VK's **internal music API** (`api.vk.ru`, `v=8.154`, Android client headers, POST), because the public 5.x API does not expose mixes. Note:

- this is a closed interface, not a guaranteed public contract — VK may change it without notice;
- if the token is rejected by the internal API (error 5), the plugin says so; re-signing in («проверь вк токен») or a token from the VK Music app helps;
- refilling is disabled by regular search, "liked", genres and the «стоп музыка» command.

### Tools (for the LLM)
- `vk_search` — search music in VK and return a list (without playback).
- `vk_login` — sign in with login and password and get a token.
- `vk_submit_code` — enter a sign-in confirmation code (SMS/app/digit phone call).

> The mix is started **not by a separate tool** but by the standard `play_music` (query "мой микс"), which the core routes to our source. That way the Jarvis player shows the track and controls it — just like regular music.

### Quick voice commands
- «стоп музыка» / «останови музыку» — stop.
- «пауза» — pause.
- «продолжи музыку» / «продолжить» — resume.
- «что играет» / «какая музыка» — status.
- «вк код <число>» — enter a two-factor confirmation code.
- «проверь вк токен» — check the token and show the profile.
- «включи [артист]» — play the artist's popular tracks as a queue.
- «включи [артист] [песня]» — play a specific song.
- «включи [жанр]» («джаз», «рок», «классика»...) — play popular tracks of a genre as a queue.
- «включи понравившиеся» / «любимые» — play liked tracks shuffled as a queue.
- «включи мой микс» / «мой микс» / «включи микс» / «микс» — start VK's personal endless mix. A bare «микс» is understood as the mix, not as a track title; genre qualifiers like «микс рока» remain a regular search.
- «следующий» / «дальше» / «другой трек» / «переключи» — switch to the next track in the queue.
- «поставь лайк» / «убери лайк» — like/unlike the current track.

## Plugin settings

Field order in the settings (in the YaJarvis panel):

- `login` (text) — VK login (with the password).
- `password` (password) — VK password.
- `otp_code` (password) — sign-in confirmation code (the last 4 digits of the number VK will call on the first music request, or SMS/app code). Filled only for login+password auth with 2FA enabled.
- `preload_tracks` (0–20, default 1) controls how many upcoming tracks to preload. Set `0` to disable background loading, `1` for the first 30 seconds of the next track, or `2` for the full next track and the first 30 seconds of the second. For higher values all selected positions before the last are loaded in full and the last gets a 30-second preview. Existing configurations may keep `cache_tracks`. The plugin ignores it.
- `autoplay` controls playback when YaJarvis requests music without a specific search. Choose My Mix (default), shuffled liked songs, or resume the current queue. An empty queue falls back to My Mix. Stopping playback or restarting the plugin clears the queue.
- `mix_queue` (number, default 20) — how many "My Mix" tracks to keep in the queue. VK serves the mix in batches and often less than requested, so the plugin keeps fetching batches until it reaches this number. Larger — less frequent refills but more VK requests at start; allowed range 1–50.
- `pause_on_talk` (bool, enabled by default) — pause music while Jarvis is talking. Without it Jarvis's reply is inaudible over the music.
- `token` (password, at the very bottom) — ready VK audio token, an alternative to the login+password pair.

## Building from source

```sh
scripts/release.sh            # build jarvis-plugin-arm64.zip (default)
```

The script needs: `rustup` with the `aarch64-unknown-linux-musl` target, `cargo-zigbuild`, `zig`, `jq`, `zip`. The script builds `jarvis-plugin-arm64.zip`.

> **About the curl-impersonate bundle.** For requests to VK the plugin needs the `curl-impersonate` binary with a Chrome 110 fingerprint (and the `curl_chrome110` wrapper). In **GitHub Actions** (workflow `release.yml`) they are downloaded automatically and included in the archive — the release zip is "plug and play", nothing needs to be added manually.
>
> For a local build `scripts/release.sh` calls `scripts/fetch_curl.sh arm64` itself, which downloads and unpacks a ready static (musl) binary into the `curl-impersonate-arm64/` directory. Then at the packaging stage the binary is stripped so the archive stays small (~3–4 MB, ~6–7 MB installed). So for arm64 one command is enough:
>
> ```sh
> scripts/release.sh arm64     # downloads curl-impersonate + curl_chrome110, builds and packages the archive
> ```
>
> Only **arm64** is supported (the architecture of most speakers). armv7 was removed from the build.

The repository also contains the GitHub Actions workflow `.github/workflows/release.yml` — on a push of a `v*` tag GitHub builds the archive itself and publishes it in a Release.

## Publishing to the catalog

- The repository is **public**, **not archived** and **not a fork**.
- The repository name is `yajarvis-vkpymusic` (matches the `id` in `plugin.json`).
- Under **About → Topics** the topics `yajarvis-plugin` and `yajarvis-media` are added.
- A regular (not Draft / not Pre-release) **GitHub Release** with the `jarvis-plugin-arm64.zip` asset is published.

## Limitations

- Requires `aplay` on the speaker (present in the YaJarvis core).
- Playback comes from a VK HLS link: if the link expires, the track will not play (a fresh search is needed).
- A sound conflict with Alice/YouTube is possible during simultaneous playback.
- "My Mix" relies on VK's **internal** music API (`v=8.154`), not the public one. VK may change it without notice — the mix would then stop starting, while the rest of the music keeps working.
- If the token is rejected by the mix's internal API (error 5), re-signing in («проверь вк токен») or a token from the VK Music app helps.

## License

MIT (the original vkpymusic library is distributed under MIT, see [LICENSE](LICENSE)).
