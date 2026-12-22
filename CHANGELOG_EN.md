# VKpyMusic changelog

[Back to the guide](README_EN.md) · [Русский](CHANGELOG.md)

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
