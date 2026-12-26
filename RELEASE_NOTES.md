## Guided setup screen

First-run setup now guides you step by step with **Spotify Soloist** selected by default (5 steps with Soloist, 4 with Built-in):

- **Account & Playback**: Sign in via your browser, compare Spotify Soloist and Built-in side by side (including pros and cons for Built-in), and keep the setup view open across login.
- **Pair Soloist**: Dedicated pairing step explaining the API key setup, one-time Connect pairing (with a note to use the official Spotify desktop app on the same device), clear visual paired confirmation, and short troubleshooting tips.
- **Extras & Quick preferences**: Optional personal Spotify Web API app setup with **Skip** next to **Continue**, followed by quick toggles for startup, tray, Animated Canvas, volume normalization (Built-in), audio cache limit, and Soloist streaming quality. You can reopen the guide anytime from Login or Settings.

## Streaming quality control for Spotify Soloist

Change Spotify Soloist streaming quality directly inside **Settings → Playback engine** and the final setup step (**Automatic**, **Low**, **Normal**, **High**, **Very high**, and **Lossless**):

- Defaults to **Very high (320 kbps)** and automatically sends it to Spotify Soloist after first-time pairing, without overwriting a manual choice made during setup.
- Syncs both ways with Spotify and reflects changes made on your phone (reading Soloist's live `device_settings` cache with `GetSettingsDeviceSelection` fallback using Soloist's direct device ID).
- Sends `WriteDeviceValue` without client `changed_at_ms` timestamps so Spotify accepts updates reliably instead of returning HTTP `503`.
- Guards saved settings against stale Soloist startup cache resets to `Normal`, with startup and active-device reconciliation and clear diagnostic logging.

## Fixes

- **Soloist UI sync when changing tracks on your phone** keeps the playing track, queue, and transport controls aligned with Spotify Soloist when you switch songs from your phone (including paused switches, AI DJ transitions, and switching back to local playlists).
- **Lossless stream check reliability** handles `null` Connect flags and `hifi_24` / `hifi-24` aliases, falls back to the gateway endpoint on regional errors, checks as soon as Soloist is logged in, retries transient `Unknown` states faster (`2.5 s` / `5 s` / `15 s`), and logs diagnostic failures without spam.
- **Re-pair confirmation dialog** warns in both Settings and Setup before clearing an active Spotify Soloist pairing (your saved API key stays intact).
- **Fullscreen lyrics credit** moves the LRCLIB attribution to the bottom of the lyrics list so it no longer stays pinned on screen.
- **Memory breakdown cleanup** removes the misleading `private commit` subtitle under **Memory → Spotifine Extended and playback helpers**.
