## Spotify AI DJ requests

Ask DJ for a change of pace from the **DJ page**, the **player bar** or the **fullscreen player**. During a DJ session on Soloist or Spotify Connect, click the waveform icon to open the request panel.

- Type a request of up to 500 characters and press **Enter**, click one of three suggestions to send it immediately, or choose **Let DJ pick**.
- Press **Escape** to close the panel. Your draft stays with you as you switch views or tracks in the same session.
- With **Skip commentary** enabled on Soloist, Spotifine tries to jump to the first song of the new set. You may still hear part of the reply while Spotify prepares the music.

DJ requests depend on your Spotify account and playback device.

## Local files

Turn on **Settings → Library & cache → Show Local files** to import MP3 and FLAC files in **44.1 kHz stereo**. Choose **Built-in** and **This computer** to play them.

- Import several files at once, filter your library and skip duplicate imports.
- Edit tags and cover art on a private copy, then export the edited file. Your originals stay untouched.
- Spotifine matches imported tracks to local entries in your own Spotify playlists when the metadata and duration identify a single match.

## Sleep timer

Right-click an empty area of the player bar and choose **Sleep timer**. Pick a preset or enter any duration from **1 minute to 24 hours**. You can add 5 or 15 minutes, replace the timer or cancel it.

The timer pauses the current output, including a selected Connect device. Keep Spotifine running, even if minimized to the tray. Under **Settings → Playback**, you can show the clock while the timer runs or keep it visible all the time.

## Exclusive audio mode

**Soloist 2.1 or later** can reserve an audio device for music. Leave this off for everyday listening, including Lossless. On Windows, **Settings → Playback → Exclusive output** lets you choose a separate device and check whether its driver supports exclusive playback at 44.1 kHz.

## Settings and Spotify Connect

- **Settings** now has seven sections and a compact menu for narrow windows. Find the **Setup guide** at the bottom of **Diagnostics**.
- A **green Connect bar** shows where playback is active or paused. Click it to switch devices. The device picker marks the active device with a checkmark and shows **Play here** if the next Play command targets a different device.
- With device access enabled, Spotifine follows switches made in Spotify. Choose **This computer** to bring a Soloist session back from your phone.

## Fixes

- **Playback on startup** now waits for the saved queue and position before handling an early press of Play, fixing the `queue index 0 is out of range` error.
- **Device switching** handles delayed confirmations after repeated transfers or a restart and preserves the play or pause state. Fixed a lockup that could leave playback controls unresponsive when returning to the window.
- **Soloist updates on Windows** handle locked files more reliably and keep the previous version available if installation fails.
- **Fullscreen DJ** no longer shows the same heading twice.
