## AI DJ commentary skip

Toggle **Skip commentary** in the DJ view (on Spotify Soloist) to automatically skip AI DJ voice segments (`Welcome`, `Up next`, and other `spotify:media:` commentary items) without touching your music queue. The setting persists across restarts, highlights its active state clearly, and retries natural song-end transitions when Soloist delays or swallows the first skip.

> Note: Skipping a commentary segment uses `skip_next`, which performs a direct cut instead of a crossfade. Normal crossfades between songs without commentary are unchanged.

## Local listening history for Spotify Soloist

Listening history now records confirmed Spotify Soloist plays locally — including pause/buffering, skips, gapless/crossfade completions, repeat, queue ends, and AI DJ tracks (excluding DJ commentary segments) — without interfering with Spotify's own play reporting.

## Fixes

- **Windows 11 custom taskbar icon** writes content-hashed icon files and matching per-icon AppUserModelIDs (plus `SWP_FRAMECHANGED` refresh and legacy migration) so Windows stops keeping stale cached icons when you switch images.
- **DJ session card border** keeps the glass border aligned tightly around "Now in your DJ session" instead of wrapping the section header.
- **DJ segment handling** recognizes Soloist `spotify:media:` commentary URIs consistently across the DJ view, player controls, Now Playing panel, full-screen player, queue, and track menu.
- **RAM benchmark & docs** add `dev/measure-ram.ps1` and updated RAM comparison details in `README.md`.
