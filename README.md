# Spotifine Extended

Spotifine Extended is a lightweight Spotify client for Windows and macOS by
[chrisNymd](https://github.com/chrisNymd), based on the original
[Spotifine](https://github.com/EduardR02/spotifine) by [EduardR02](https://github.com/EduardR02).

The goal is to support **every feature of Spotify’s desktop app and more**
while keeping CPU, RAM, disk and network usage low. You can already loop
part of a song or skip tracks without removing them from a playlist.

Missing a Spotify feature or have an idea of your own?
**[Suggest a feature on GitHub][feature-request]**

## RAM usage during playback

Spotifine Extended’s RAM usage was **67–71% lower** in these measurements.
The Spotifine Extended figures come from a short playback test and the Spotify
figures from a separate long-term test.

| Now Playing | Spotifine Extended | Spotify | RAM difference |
| --- | ---: | ---: | ---: |
| Canvas off (album cover) | **218 MiB** | 667 MiB | **67.3% less** |
| Canvas on (video playing) | **231 MiB** | 795 MiB | **70.9% less** |

> **Spotify can use considerably more RAM just after launch.** In a separate
> snapshot shortly after startup, Spotify used about **900 MiB** with playback
> paused. The table covers playback only.

**Spotifine Extended 0.2.1** ran on Windows 11 Pro with 16 GB of RAM. The same
track played with sound on in a maximized window with Now Playing open, first
with the cover and then with Canvas. The [benchmark script](dev/measure-ram.ps1)
measured private RAM across the full process tree, including WebView2 and
Spotify Soloist. Each Spotifine Extended value is the median of 30 samples
taken one second apart after a 10-second warm-up.

## About Spotifine Extended

The original Spotifine was built because the official desktop app used more CPU than a music player
has any business using. On a liquid-cooled Ryzen 9 5950X it would push the
CPU to 80 °C, hotter than all-core benchmarks get it, and every time a song
started the fans spun up loud enough to hear through open-back headphones.

Here are some of the features available today.

- Random shuffle
- Skip selected playlist tracks during normal playback
- Playback speed controls
- Cut out or loop parts of a song
- Crossfade between tracks
- Spotify AI DJ playback, suggestions and text requests
- [Local MP3 and FLAC playback, tag editing and export](#local-files)
- [Sleep timer](#sleep-timer) for this computer and Spotify Connect devices
- Optional exclusive audio output with Spotify Soloist
- Synced lyrics in the Now Playing panel
- Spotify playlist & folder library order
- Audio quality & process memory diagnostics in Settings
- Custom Windows taskbar icon and Canvas background playback toggle
- Open Spotify links directly in the app
- Play an artist’s discography continuously

<p align="center">
  <img src="docs/now-playing.png" alt="A playlist with a video Canvas in the Now Playing panel" width="900">
  <br>
  <sub>The background takes its color from the playing Canvas or album cover. Close the right panel for a compact, darker layout that keeps the adaptive background.</sub>
</p>

## Install

Download the installer or app bundle for your platform from [Releases](../../releases).

You need a Spotify Premium account. On first launch the app opens the Spotify
login in your browser.

- **Windows:** download the Windows setup installer from
  [Releases](../../releases) and run it.
- **macOS 14+ (Apple Silicon):** download the macOS zip from [Releases](../../releases),
  extract `Spotifine Extended.app`, and open it. If the app is ad-hoc signed rather
  than notarized, Gatekeeper may ask you to approve it. Only do that for builds you trust.

Spotifine Extended checks for updates once a day while running. When a new version is
available, a download button appears next to Settings to install it and restart.
You can also check manually under **Settings → About**. To revisit the
first-run setup, open **Settings → Diagnostics → Setup guide**.

## Playback engines

Spotifine Extended can play music through two different engines, switchable anytime in
**Settings → Playback → Playback engine**:

- **Built-in (default):** Plays 320 kbps audio directly inside Spotifine Extended (via
  [librespot](https://github.com/librespot-org/librespot)). Works right away
  with no extra setup, and because Spotifine Extended decodes the audio itself, it
  supports playback speed (0.5×–4×), crossfade, cutting or looping parts of a song, and
  its own volume normalization toggle.
- **Spotify Soloist:** Spotify's own official playback engine. It supports
  **Lossless** audio (up to 24-bit/44.1 kHz FLAC), which the built-in engine
  cannot do. It is also the fallback if Spotify blocks `librespot` playback on
  your account (which happens on some newer or recently migrated accounts). If
  you don't care about playback speed or song cuts/loops, Soloist is a good
  choice just for lossless audio.

Spotifine Extended keeps control of your queue, shuffle, skipped playlist tracks, and
**Resume queue** on both engines. Because Soloist
handles decoding and output itself, playback speed and song cuts/loops only work
on the built-in engine, and Soloist's audio quality (320 kbps vs Lossless) and
volume normalization follow your official Spotify app's Spotify Connect
settings. Soloist also reports plays to Spotify directly as an official Connect
device; Spotifine Extended turns off its own Spotify reporting while Soloist is active so
plays aren't counted twice.

While a track is playing, open **Settings → Diagnostics → Audio quality & data** to check the
stream. The built-in engine identifies the selected audio file. For Soloist and
other Connect devices, the app checks the playback quality Spotify reports for
the current track and device. **Unknown** means the app couldn't confirm it.
The system mixer format is shown separately. This check doesn't verify
bit-perfect output at your speakers or DAC.

To switch to **Spotify Soloist**:

1. Open **Settings → Playback → Playback engine** and choose **Spotify Soloist**.
2. Create a personal Soloist API key in the
   [Spotify developer dashboard](https://developer.spotify.com/dashboard) and
   paste it into Settings (stored in your OS credential store). Spotifine Extended
   downloads Soloist directly from Spotify and updates it when builds expire.
3. Open the official Spotify app once and pick your configured Connect device name
   (default: **Spotifine**) in the device picker to link your account. After that,
   Soloist remembers the session.

**Exclusive audio mode** is optional and requires [Soloist 2.1 or later](https://developer.spotify.com/personal/documentation/soloist/reference/changelog).
If the switch is disabled, choose **Update Soloist** next to it in **Settings → Playback**.
Installing a new version or changing the switch briefly restarts Soloist.
During playback, [exclusive access](https://developer.spotify.com/personal/documentation/soloist/concepts/audio-output)
can silence other apps on the same output. Lossless also works with the switch off.
On Windows, **Exclusive output** lets you choose a device just for this mode.
For music at 44.1 kHz, choose an output marked **44.1 kHz**. That label reflects
driver support for stereo at that rate. Windows must also allow exclusive access.

## Not affiliated with Spotify

This is an unofficial client with no connection to Spotify AB. "Spotify" is
their trademark and is used here only to say what this connects to.

Running an unofficial client very likely breaks Spotify's Terms of Use. This one
authenticates as a desktop client and uses internal endpoints that aren't part of
the public Web API, so it can get your account suspended. It needs your own
Premium account and gives you nothing you aren't already paying for. Your call.
No audio, metadata or artwork ships with this repository.

## Features

Playlists, albums, artist pages, search, the queue, credits, radio, profiles,
audio podcasts, and Spotify AI DJ. The pages only contain the music parts. An artist page has the
discography, popular tracks, bio, monthly listeners and top cities. No merch, no
concert tickets, no home feed, no video podcasts or audiobooks.

While Spotify AI DJ is active on Soloist or a Connect device, click the round
waveform icon in the player bar or fullscreen, or **Ask DJ** on the DJ page.
The controls expand in place. Click a suggestion or **Let DJ pick** to send
immediately. For a custom request, type it and press Enter. Click the same button again
or press Escape to collapse the panel without losing your draft.
Suggestions use the current track when Spotify provides them, with local ideas
to fill gaps. Requests go to Spotify using an internal Connect command.
Availability depends on the account and playback device.

With **Skip commentary** enabled on the DJ page, Spotifine watches for the
first song of a new request on Soloist and asks Spotify Connect to jump to
that song while the reply is playing. You may still hear the voice while
Spotify prepares the set or if the device cannot skip. The setting leaves
audio levels, account preferences and other Connect devices alone.

The interface is frosted glass lit by whatever is playing: a still haze taken
from the song's Canvas or cover. It changes with the song and costs nothing
while the song plays.

Audio is gapless — 320 kbps on the built-in engine, or up to Lossless with
Spotify Soloist. Media keys work when the app isn't focused, and
it shows up in Windows Quick Settings and on the lock screen. Played songs are
cached locally, so replaying them uses no network (the built-in engine also marks
cached tracks in playlists). When the system's audio output
changes, playback follows it. It can launch at login, minimized if you want.
On Windows, turn on **Minimize to tray** in Settings to move the minimized
window out of the taskbar. Click the tray icon to reopen it; Close still quits.

Playlists can be created, renamed, deleted, pinned, and organized in folders.
Songs can be added or reordered by drag and drop, cleaned up in bulk by rules
(artist, album, title, length) with a preview of what goes, and browsed with
Spotify's playlist recommendations underneath. With repeat off, the built-in
player and Soloist continue into **Recommended Songs** after the last playable
song and any queued tracks. Spotify track radio supplies more songs when the
recommendations run out. Autoplay leaves the saved playlist unchanged.

On **This computer**, **Resume queue** in a playlist picks up the suspended run
at the same song and position, with the same remaining shuffle order. The last
10 playlist runs are kept per account, including across restarts. When
playlist changes can be verified, removed songs drop out of the saved run;
added songs wait for a fresh run.

Some extra things I added because we control playback here:

- Paste a shared Spotify link (song, album, artist, playlist, podcast, episode
  or profile) into search, and it opens here instead of the web player.
- Cut a section out of a song, or loop an exact range. Set per playlist, edited
  in a waveform view.
- Playback speed from 0.5× to 4×.
- Listening history for playback on this computer (built-in engine and
  Spotify Soloist), kept locally. Spotify's listening history is not imported.
- A mark on songs that are already in the local audio cache.

The built-in engine reports listening activity to Spotify by default. You can
turn that reporting off in Settings (**Listening history & personalization**)
without affecting local history. Soloist reports directly to Spotify.

Canvas, the short looping video some songs have, is an account setting on
Spotify's side. Spotifine Extended shows it whenever it's on for your account.

Drag the left edge of the now-playing panel to resize it. The width is
remembered; double-click the edge to reset it.

Right-click a song in a list or the current song's cover, title or artist in
the player bar to open the three-dot menu. You can add the song to the queue
or a playlist, copy its link, and more.

Right-click an empty area of the player bar to show or hide speed controls,
the mute button, cover artwork, title and artist, or the library checkmark/heart.

### Sleep timer

Right-click empty space in the player bar and choose **Sleep timer**. Pick a
preset from 5 to 120 minutes or enter 1 to 1440 whole minutes. Reopen the
menu to check the remaining time, add 5 or 15 minutes, replace the timer or
cancel it. Under **Settings → Playback → Sleep timer**, you can show the
clock while the timer is running or keep it visible. The default is
**Right-click only**.

The timer pauses the current Spotifine output, including a selected Connect
device. Leave the app running. Minimizing to the tray is fine. Quitting or
switching accounts clears the timer.

### Local files

The local library is hidden by default. Turn on **Settings → Library & cache → Show Local files**,
then open **Local files → Import files** to select MP3 or FLAC audio in 44.1 kHz
stereo. Select **This computer** to play them with **Built-in** or **Soloist**.
Spotifine keeps a private copy for the current account and skips duplicate
imports of the same file. **Edit tags** changes the title, artist, album,
genre, year, track number and cover on that copy. Choose a JPEG or PNG up to
8 MB. **Export** saves a copy with the edited tags to a new file.

Spotifine compares the original and edited tags with local entries Spotify
supplies for your own playlists. A match needs a title, matching artist and
album fields, and a duration within one second. Ambiguous entries stay
unlinked. Files stored only on another device must be copied to this computer
before import. Reopen the playlist after importing. Matched files play in
their original positions. In Soloist mode Spotifine plays each file through
the system's default audio output, then returns to Soloist for Spotify tracks.
Other Spotify Connect devices skip these files. Spotifine never uploads the
audio or changes the Spotify playlist.

### Likes, follows and devices

Without any setup, Spotifine Extended can read your Liked Songs, the artists you follow
and your saved podcasts, but can't change them. To like songs, follow artists
and people, and play on your other devices, connect a Spotify developer app of
your own. It's free, takes two minutes, and is a second
authorization for the same account, not another account.

1. Open the [Spotify developer dashboard](https://developer.spotify.com/dashboard),
   log in with your Premium account, and choose **Create app**.
2. Give it any name and description. Under **Redirect URIs**, add
   `http://127.0.0.1:5589/personal-api/callback`. Under the APIs you plan to
   use, tick **Web API**. Accept the terms and save.
3. Open the app's settings, copy its **Client ID** and paste it into
   **Settings → Connections** in Spotifine Extended. Never paste the Client Secret.
4. Choose **Connect**. Spotify asks you, in the browser, to allow access to
   your library and follows.
5. To play on other devices, choose **Allow** next to device access. Spotify
   asks once more, for permission to see and control your playback.

The player bar then shows a device button. A green bar shows when another
device is playing or paused. Click it to open the device picker. The checkmark
follows the active Spotify device, even when paused. If the next Play command
would go to a different device, **Play here** marks that target.

With device access enabled, Spotifine can follow a switch you make in the
Spotify app. To bring a Soloist session back from your phone, choose
**This computer**.

When you select a remote output, your queue stays in charge on that
device, and that device's own controls work with it. Other devices play
Spotify's original audio, so playback speed and song edits only apply on the
built-in engine on this computer.

## Limitations

Windows and macOS 14 or later only, and you need Spotify Premium. If Spotify
blocks the built-in engine on your account — or if you want lossless audio —
switch **Playback engine** to **Spotify Soloist** in Settings (see
[Playback engines](#playback-engines)).

## Building

You need [Rust](https://rustup.rs) and [Bun](https://bun.sh). Build on the OS
you intend to run. Cargo compiles every dependency from source, so the build
directory ends up several GB. On macOS, install the Xcode Command Line Tools
(`xcode-select --install`) and use macOS 14 or later.

```bash
bun install
bun tauri build
```

The installer lands in `target/release/bundle/nsis/` on Windows, and the app in
`target/release/bundle/macos/` on macOS. For development, build the playback
engine once with `bun run build:engine`, then run `bun tauri dev`. Pushing a
`vX.Y.Z` tag runs the [release workflow](../../actions/workflows/release.yml)
to build, test, sign, and publish both platforms.

Your login and caches stay on your computer, under `%LOCALAPPDATA%\Spotifine`
on Windows or `~/Library/Application Support/Spotifine` on macOS. The
developer-app authorization is kept in the system's credential store. Neither
sign-in gives this project your Spotify password.

## How it works

It has to be cheap to run while sitting open all day, so a few things follow
from that. While nothing plays, it does nothing: the sound device is closed and
no timers tick. Minimized, the visuals stop and only the music keeps going. The
playhead is animated with a transform instead of a width, so it doesn't force
layout on every tick. Long lists are virtualized. The glass doesn't re-blur the
window as things move: the haze is rendered once per song on the GPU, and the
panes show a pre-frosted copy of it.

The Tauri app runs the playback engine in-process, without serializing state
between a shell and a separate engine process. `engine/` wraps
[librespot](https://github.com/librespot-org/librespot) and handles playback,
while `src-tauri/` serves the Svelte frontend and integrates with the OS.

The audio path has its own resampler. Spotify decodes at 44.1 kHz and most
Windows devices run at 48 kHz, and librespot's stock conversion comes out about
half a percent slow and slightly flat. This one converts exactly, and tests pin
both the timing and the quality.

Tauri and a web frontend are an odd pick for this. I used them because the UI
needed the most iteration and HTML and CSS were much faster to work in.
Rewriting the frontend lower-level would be straightforward to hand to agents
now, but it's already light enough that I'd rather keep it easy to change.

| Path         | What's in it                                                |
| ------------ | ----------------------------------------------------------- |
| `engine/`    | Playback engine: librespot, audio pipeline, browse, history  |
| `src-tauri/` | Tauri app: engine host, caches, commands, OS integration     |
| `src/`       | Svelte 5 frontend                                            |
| `dev/`       | Development harnesses and build helpers                      |

`AGENTS.md` has the conventions the code follows, and is a better starting point
than this file if you want to change something.

## On the code

Nearly all of it was written by AI agents. The decisions about what to build and
how weren't left to them, and plenty of it got thrown out and redone.

## Issues and suggestions

Check the [existing issues](../../issues) to see if someone has already shared
your idea. If they have, add a comment about how you’d use it.

- [Suggest a feature][feature-request] to request a missing Spotify feature or propose something new.
- [Report a bug](../../issues/new) with your operating system, app version and steps to reproduce it.

For now, I prefer GitHub issues over pull requests.

[feature-request]: https://github.com/chrisNymd/spotifine-extended/issues/new?title=%5BFeature%20request%5D%20&body=%23%23%20What%20would%20you%20like%20to%20add%20or%20change%3F%0A%0A%0A%23%23%20How%20would%20you%20use%20it%3F%0A%0A

## Credits

- **Spotifine Extended** by [chrisNymd](https://github.com/chrisNymd)
- **Original Spotifine** by [EduardR02/spotifine](https://github.com/EduardR02/spotifine)
- Lyrics provided by [LRCLIB](https://lrclib.net/)

## License

MIT, see [LICENSE](LICENSE). Covers the code here and nothing belonging to
Spotify AB.
