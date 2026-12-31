# VKpyMusic for YaJarvis

**Version 2.4.0** · [Changelog](CHANGELOG_EN.md) · [Русский](README_RU.md)

[![Downloads across all releases](https://img.shields.io/github/downloads/Moby812/yajarvis-plugin-vkpymusic/total.svg)](https://github.com/Moby812/yajarvis-plugin-vkpymusic/releases)

VKpyMusic searches for and plays VK music on a speaker running [YaJarvis](https://github.com/newfpv/YaJarvis). Use voice commands or the built-in web player to play a song, artist, genre, My Mix, liked tracks or a radio station based on the current song.

## Installation

You need an **ARM64** speaker with YaJarvis **0.11.2 or newer** (**0.11.3+** for multiroom, stereo pair, Room EQ, Bluetooth A2DP, and instant state push) and a VK account with music access.

Linux uses `aplay` for local audio. On Android the plugin automatically uses the player included with the YaJarvis station package. Station Max uses `aaudio-sink` (stereo) and Station 1 uses `mini1-pcm` (mono). If the player is missing, update the station package with JarvisSetup. Audio output startup was tested on Station Max with [the max.32 test build](https://github.com/newfpv/YaJarvis/tree/0bb189f5ec75c10f4991facf0283cf25d8dc46d0/android).

1. In the web panel, open **Connections → Plugins → Unofficial (community)** and install `vkpymusic`. For manual installation, download `jarvis-plugin-arm64.zip` from [Releases](https://github.com/Moby812/yajarvis-plugin-vkpymusic/releases) and upload the ZIP intact.
2. Choose one sign-in method below.
3. Say “Включи в ВК группу Кино” and open the player to see the current track and queue.

## VK sign-in

Sign-in is handled interactively through the plugin card action buttons (passwords are never stored on disk; only the token is saved in `data/vk_token.txt` with `0600` permissions):

- **«Войти в VK»** — prompts step-by-step for your login and password, and asks for a 2FA code (call, SMS, or authenticator app) only if VK requests it. If you are already signed in, it verifies and displays your profile name.
- **«Токен VK»** — when no token is saved (or the current one has expired), prompts to paste a ready token with `audio.*` access, verifies it, and saves it (useful if VK requires solving a captcha on a computer). When a token is already saved, it checks and displays the profile.
- **«Проверить статус VK»** — verifies the saved token and displays your profile name (in YaJarvis 0.11.9+, the card dynamically shows only sign-in buttons before login, and status/logout buttons once signed in).
- **«Выйти из VK»** — asks for confirmation, then deletes the saved token, stops playback, and clears the queue, history, and cache.

Upgrading from `<= 2.1.0` migrates your existing token automatically without forcing re-login. You can also say “Проверь ВК токен” to verify the token by voice.

<details>
<summary>How to obtain a token on a computer</summary>

Install the library with `python -m pip install vkpymusic`. Run the following in a local terminal and copy the token into the plugin settings. Keep the token private.

```python
from getpass import getpass
from vkpymusic import TokenReceiver

receiver = TokenReceiver(input("VK login > "), getpass("VK password > "))
if receiver.auth():
    print(receiver.get_token())
```

</details>

## Jarvis player

| Voice command in Russian | Action |
| --- | --- |
| “Включи Кино Кукушка” | Play a specific song and replace the queue |
| “Включи группу Кино” or “Включи джаз” | Queue up to 44 tracks by artist or genre |
| “Включи мой микс”, “Микс” or “Мою волну” | Start personalized VK recommendations |
| “Включи понравившиеся” | Play My Music in order. Add “вперемешку” to shuffle |
| “Включи повтор”, “Выключи повтор” | Repeat the current song or turn repeat off |
| “Назад” or “Дальше” | Go to the previous or next track |
| “Пауза”, “Продолжи музыку”, “Стоп музыка” | Pause, resume or stop playback |
| “Что играет?” | Get the current title and artist |
| “Поставь лайк” | Like the current track and save it to My Music in VK |
| “Убери лайк” | Unlike the track and remove it from My Music in VK |

VK may assign a different ID to a saved track. The plugin keeps up to 512 pairs of original and saved IDs in `data/vk_copies.json` on the speaker. The file contains only account and track IDs. It stores no audio or access tokens. Once full, the oldest pair is replaced first.

For older songs without a stored pair, the plugin looks for a single track in My Music with the same artist, title, duration and audio file path. The search is limited to five seconds and 10,000 tracks. If the scan is incomplete or there is no unique match, the plugin only removes the like. In that case, select the saved track in “Мне нравится” and unlike it there. “Дизлайк” does not delete tracks.

The player supports cover art, seeking and a history of up to 50 distinct tracks. YaJarvis 0.11.0 and later merges history across sources by playback time. You can reorder the queue, start liked songs at a selected track or append them to the queue.

Choose repeat one or repeat all in the panel. Repeat all loops the current song and the remaining queue. My Mix and track radio continue fetching new songs. Next skips a song even when repeat one is active. Stop clears repeat.

**Play similar tracks** starts a radio queue based on the current song. The new queue replaces the old one when VK returns playable recommendations. If the request fails or VK finds no matches, the queue stays intact.

## Plugin settings

| Setting | Default | Effect |
| --- | --- | --- |
| `preload_tracks` | 1 | Number of upcoming tracks to preload, from 0 to 20 |
| `mix_queue` | 20 | My Mix selection and queue size, from 1 to 50 |
| `autoplay` | Мой микс | What to play without a query. Choose My Mix, liked tracks or resume queue. An empty queue falls back to My Mix |
| `normalize` | Выкл | Inter-track EBU R128 loudness normalization: Off («Выкл»), Standard («Стандарт (−14 LUFS)»), or Louder («Погромче (−11 LUFS)») |
| `talk_mode` | Пауза | Choose «Пауза» to pause, «Приглушение» to lower the volume gradually or «Без изменений» to leave playback unchanged |

**When you wake YaJarvis 0.11.2+** on local speaker output, the core sends VK a pause command before the conversation starts in every mode. On **YaJarvis 0.11.9+** with the Bluetooth mixer in Duck mode, the plugin reports `"mixed": true` so VK music smoothly ducks under the assistant's voice instead of pausing.

**YaJarvis 0.11.9+** also unlocks the **“VK Музыка”** Home screen widget (enable in **Settings → Themes → Home widgets**) with one-click My Mix, Liked tracks, and radio launchers, pause/resume, queue info, and a live loudness-normalization toggle.

After upgrading, select your preferred mode and save the settings. Until the first save, the plugin honors your previous settings even though the panel initially displays «Пауза».

**Queue size and preloading.** VK supplies My Mix in batches. The plugin requests more tracks as playback continues. The `mix_queue` setting controls the My Mix queue size. The `preload_tracks` setting controls background audio downloads for any queue.

- `0` disables preloading upcoming songs. During HLS playback the player still prepares one segment ahead within the current song.
- `1` prepares the first 30 seconds of the next track.
- `2` prepares the full next track and the first 30 seconds of the second.
- `3` and higher prepare every selected position before the last in full and the first 30 seconds of the last.

The plugin updates preloading when the queue changes and gives priority to the playing track. It keeps up to 20 MiB of compressed audio in RAM for the current track, one previous track and upcoming tracks. Low memory can stop preloading early. A full stop or account change clears the cache. The plugin ignores the legacy `cache_tracks` setting.

## Troubleshooting

- **Playback paused.** After three failed attempts to fetch or decode an HLS segment, the player retains the queue. Say “Продолжи музыку” to retry or “Дальше” to skip.
- **Expired track URL.** Search for the track again to get a fresh link from VK.
- **My Mix fails to start.** Check the token. My Mix uses an internal VK API that can require different access from regular search.
- **No sound.** Check whether Alice or YouTube is using the audio device.

## Building from source

The ARM64 build requires `rustup` with the `aarch64-unknown-linux-musl` target, `cargo-zigbuild`, Zig, `jq` and `zip`. Run the following from the repository root.

```sh
scripts/release.sh
```

The script fetches the `curl-impersonate` bundle through `scripts/fetch_curl.sh` and creates `jarvis-plugin-arm64.zip`. Install `aarch64-linux-gnu-strip` or `llvm-strip` to reduce the binary size.

<details>
<summary>Plugin internals and catalog publishing</summary>

- The plugin runs as a standalone Rust process using API 2 (concurrent RPC with non-blocking request handling). YaJarvis routes `play_music` to the VK source via the `music` RPC. Card actions `vk-login`, `vk-token` and `vk-logout` use `panel.action`, while `vk_search`, `vk_login`, `vk_submit_code` and `vk_check_token` tools serve the voice assistant.
- The player supports direct MP3 and HLS. For HLS, it parses M3U8 playlists, decrypts AES-128-CBC segments when needed and extracts MP3 or AAC from MPEG-TS. The plugin uses `minimp3` and `symphonia` with linear-interpolation resampling (plus optional EBU R128 loudness normalization with a 5 ms lookahead peak limiter and `data/vk_loudness.json` cache) to route 48 kHz stereo through `music.pcm`. If the core returns audio for local playback, the plugin sends it to the speaker’s player.
- Preloading uses whole HLS segments or 64 KiB MP3 blocks, so a preview can slightly exceed 30 seconds. Downloads resume at the next segment or byte. If the server ignores HTTP Range, the player skips the cached prefix in the full response.
- The archive includes `curl-impersonate` and a `cacert.pem` root CA bundle. TLS certificate verification is enabled via `--cacert`, and URLs and POST bodies (including passwords, tokens and signed CDN links) are passed via stdin (`--config -`) rather than process arguments.
- Pushing a `v*` tag triggers the [GitHub Actions workflow](.github/workflows/release.yml) to build and publish the archive. The catalog requires a public repository with the `yajarvis-plugin` and `yajarvis-media` topics and a regular release with the `jarvis-plugin-arm64.zip` asset.

</details>

## License

[MIT](LICENSE).
