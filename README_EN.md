# VKpyMusic for YaJarvis

**Version 1.5.0** · [Changelog](CHANGELOG_EN.md) · [Русский](README_RU.md)

[![Downloads across all releases](https://img.shields.io/github/downloads/Moby812/yajarvis-plugin-vkpymusic/total.svg)](https://github.com/Moby812/yajarvis-plugin-vkpymusic/releases)

VKpyMusic searches for and plays VK music on a speaker running [YaJarvis](https://github.com/newfpv/YaJarvis). Use voice commands or the built-in web player to play a song, artist, genre, My Mix, liked tracks or a radio station based on the current song.

## Installation

You need an **ARM64** speaker with YaJarvis **0.10.28 or newer**, `aplay` and a VK account with music access.

1. In the web panel, open **Connections → Plugins → Unofficial (community)** and install `vkpymusic`. For manual installation, download `jarvis-plugin-arm64.zip` from [Releases](https://github.com/Moby812/yajarvis-plugin-vkpymusic/releases) and upload the ZIP intact.
2. Choose one sign-in method below.
3. Say “Включи в ВК группу Кино” and open the player to see the current track and queue.

## VK sign-in

- **Login and password.** Fill in `login` and `password`. The plugin attempts to sign in on the first music request. If VK asks for a code, enter it in `otp_code` or say “ВК код” followed by the digits.
- **Existing token.** Leave login and password blank and paste a token with access to `audio.*` into `token`. Use this option if VK requires a captcha on a computer.

Say “Проверь ВК токен” to check the token. Switching accounts stops playback and clears the queue, history and cache. If you are upgrading from a version before 1.4.3 and plan to switch accounts, first start the updated plugin with your previous login.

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
| “Включи мой микс” or “Микс” | Start personalized VK recommendations |
| “Включи понравившиеся” | Shuffle songs from My Music |
| “Назад” or “Дальше” | Go to the previous or next track |
| “Пауза”, “Продолжи музыку”, “Стоп музыка” | Pause, resume or stop playback |
| “Что играет?” | Get the current title and artist |
| “Поставь лайк” or “Убери лайк” | Like or unlike the current track |

The player supports cover art, seeking and a history of the last 12 tracks. Panels with queue editing let you reorder tracks or play a queued song while keeping the remaining entries.

**Play similar tracks** starts a radio queue based on the current song. The new queue replaces the old one when VK returns playable recommendations. If the request fails or VK finds no matches, the queue stays intact.

## Plugin settings

| Setting | Default | Effect |
| --- | --- | --- |
| `preload_tracks` | 1 | Number of upcoming tracks to preload, from 0 to 20 |
| `mix_queue` | 20 | My Mix selection and queue size, from 1 to 50 |
| `autoplay` | Мой микс | What to play without a query. Choose My Mix, liked tracks or resume queue. An empty queue falls back to My Mix |
| `pause_on_talk` | On | Pause music while Jarvis speaks |

**Queue size and preloading.** VK supplies My Mix in batches. The plugin requests more tracks as playback continues. The `mix_queue` setting controls the My Mix queue size. The `preload_tracks` setting controls background audio downloads for any queue.

- `0` disables preloading.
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

- The plugin runs as a standalone Rust process using API 1. YaJarvis routes `play_music` to the VK source via the `music` RPC. The `vk_search`, `vk_login` and `vk_submit_code` tools handle search without playback, sign-in and confirmation codes.
- The player supports direct MP3 and HLS. For HLS, it parses M3U8 playlists, decrypts AES-128-CBC segments when needed and extracts MP3 or AAC from MPEG-TS. The plugin uses `minimp3` and `symphonia` to decode audio for mono output via `aplay`.
- Preloading uses whole HLS segments or 64 KiB MP3 blocks, so a preview can slightly exceed 30 seconds. Downloads resume at the next segment or byte. If the server ignores HTTP Range, the player skips the cached prefix in the full response.
- The archive includes `curl-impersonate` and `curl_chrome110`. For requests through this client, the plugin passes `--insecure`, which disables server certificate verification.
- Pushing a `v*` tag triggers the [GitHub Actions workflow](.github/workflows/release.yml) to build and publish the archive. The catalog requires a public repository with the `yajarvis-plugin` and `yajarvis-media` topics and a regular release with the `jarvis-plugin-arm64.zip` asset.

</details>

## License

[MIT](LICENSE).
