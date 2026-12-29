<script>
  import { tick, untrack } from "svelte";
  import {
    playback,
    appSettings,
    settingsState,
    api,
    togglePlay,
    navigate,
    library,
    positionMs,
    currentPositionMs,
    playheadVisible,
    playheadEpoch,
    playheadHeartbeat,
    playbackIdentity,
    ui,
    nowSaved,
    canvasLookups,
    setCanvasPreferCover,
    session,
  } from "../lib/state.svelte.js";
  import { personalConnected, setLiked } from "../lib/personal.svelte.js";
  import { coverTone } from "../lib/covertone.svelte.js";
  import { frame } from "../lib/window-frame.svelte.js";
  import { AI_DJ_CONTEXT, isDjSegmentUri } from "../lib/dj.js";
  import { LYRICS_CREDIT, fetchTrackLyrics, lyricLineIndex, nextLyricDelayMs } from "../lib/lyrics.js";
  import { formatTime } from "../lib/time.js";
  import Cover from "./Cover.svelte";
  import DjMark from "./DjMark.svelte";
  import DjRequestButton from "./DjRequestButton.svelte";
  import DjRequestPanel from "./DjRequestPanel.svelte";
  import { djRequest } from "../lib/dj-request.svelte.js";
  import ArtistLinks from "./ArtistLinks.svelte";
  import TrackMenu from "./TrackMenu.svelte";
  import Icon from "./Icon.svelte";
  import Slider from "./Slider.svelte";

  let { open = false, onexit = () => {} } = $props();
  let trackMenu = $state(null);

  const LYRIC_RAF_LEAD_MS = 24;
  const IDLE_HIDE_MS = 3200;

  const current = $derived(
    playback.current_index >= 0 ? (playback.queue[playback.current_index] ?? null) : null,
  );
  const next = $derived(playback.queue[playback.upcoming?.[0]] ?? null);
  const menuTracks = $derived([current, next]);
  const isEpisode = $derived(Boolean(current?.uri?.startsWith("spotify:episode:")));
  const isTrack = $derived(Boolean(current?.uri?.startsWith("spotify:track:")));
  const isDjSegment = $derived(isDjSegmentUri(current?.uri));
  const trackId = (uri) => (uri?.startsWith("spotify:track:") ? uri.slice("spotify:track:".length) : "");
  const canvasTrackKey = $derived(trackId(current?.uri));

  const tone = $derived(
    current ? coverTone(current.cover_url ?? "", current.album_id || current.uri || "") : null,
  );

  const contextLabel = $derived.by(() => {
    const ctx = String(playback.context ?? "");
    if (!ctx) return current?.album_name ? { kind: "Album", name: current.album_name } : null;
    if (ctx === AI_DJ_CONTEXT) return { kind: "Spotify AI DJ", name: "" };
    if (ctx === "liked") return { kind: "Collection", name: "Liked Songs" };
    if (ctx === "queue") return { kind: "Playback", name: "Queue" };
    if (ctx.startsWith("playlist:")) {
      const id = ctx.slice("playlist:".length);
      const match = library.find((row) => row.id === id);
      return { kind: "Playlist", name: match?.name || "Playlist" };
    }
    if (ctx.startsWith("album:")) {
      return { kind: "Album", name: current?.album_name || "Album" };
    }
    if (ctx.startsWith("artist:")) {
      return { kind: "Artist", name: current?.artist_names?.[0] || "Artist" };
    }
    if (ctx.startsWith("radio:")) return { kind: "Radio", name: "Track Radio" };
    return current?.album_name ? { kind: "Album", name: current.album_name } : null;
  });

  // Canvas background loop
  let canvasUrl = $state("");
  let videoEl = $state(null);
  let videoReady = $state(false);

  const canvasActive = $derived(
    settingsState.loaded && appSettings.animated_canvas && !ui.canvasPreferCover,
  );
  const canvasEnabled = $derived(
    canvasActive && !frame.reducedMotion && isTrack && !isDjSegment,
  );
  const canToggleCanvas = $derived(settingsState.loaded && isTrack && !isDjSegment);

  function toggleCanvas() {
    if (!settingsState.loaded) return;
    if (!appSettings.animated_canvas) {
      api.enableAccountCanvas().catch(() => {});
      void api.setAnimatedCanvas(true);
      setCanvasPreferCover(false);
      return;
    }
    setCanvasPreferCover(!ui.canvasPreferCover);
  }

  function holdVideo(node) {
    if (node.readyState >= 2) videoReady = true;
    return {
      destroy() {
        node.pause();
        node.removeAttribute("src");
        node.load();
      },
    };
  }

  $effect(() => {
    videoReady = false;
    const id = canvasTrackKey;
    if (!open || !canvasEnabled || !id) {
      canvasUrl = "";
      return;
    }
    const known = canvasLookups.peek(id);
    if (known !== undefined) {
      canvasUrl = known || "";
      return;
    }
    canvasUrl = "";
    let cancelled = false;
    canvasLookups.lookup(id).then((url) => {
      if (!cancelled && canvasTrackKey === id && canvasEnabled) {
        canvasUrl = url || "";
      }
    }).catch(() => {
      if (!cancelled && canvasTrackKey === id) canvasUrl = "";
    });
    return () => {
      cancelled = true;
    };
  });

  const canvasPlaying = $derived(
    open && canvasEnabled && Boolean(canvasUrl) && videoReady && frame.visible
    && (ui.windowFocused || appSettings.canvas_background_playback) && playback.playing,
  );

  $effect(() => {
    const video = videoEl;
    if (!video || !canvasEnabled || !canvasUrl) return;
    if (canvasPlaying) {
      void video.play().catch(() => {});
    } else {
      video.pause();
    }
  });

  // Lyrics
  let showLyrics = $state(true);
  let lyrics = $state.raw([]);
  let lyricsStatus = $state("idle");
  let lyricsSynced = $state(true);
  let lyricsTrackKey = "";
  let lyricsAbort = null;
  let currentLyricIndex = $state(-1);
  let lyricsListEl = $state(null);
  let activeLyricEl = null;

  $effect(() => () => {
    lyricsAbort?.abort();
    lyricsAbort = null;
  });

  $effect(() => {
    const track = current;
    const key = track?.uri || "";
    const eligible = isTrack && !isDjSegment && Boolean(track?.name) && Boolean(track.artist_names?.length);
    if (!eligible) {
      lyricsAbort?.abort();
      lyricsAbort = null;
      lyricsTrackKey = "";
      lyrics = [];
      lyricsSynced = true;
      lyricsStatus = "idle";
      return;
    }
    if (key !== lyricsTrackKey) {
      lyricsAbort?.abort();
      lyricsAbort = null;
      lyricsTrackKey = key;
      lyrics = [];
      lyricsSynced = true;
      lyricsStatus = "idle";
    }
    if (!open || !frame.visible || !showLyrics || lyricsStatus !== "idle") return;

    const controller = new AbortController();
    lyricsAbort = controller;
    lyricsStatus = "loading";
    fetchTrackLyrics(track, controller.signal).then((result) => {
      if (controller.signal.aborted || lyricsTrackKey !== key) return;
      lyrics = result.rows;
      lyricsSynced = result.synced;
      lyricsStatus = result.status;
    }).catch(() => {
      if (!controller.signal.aborted && lyricsTrackKey === key) lyricsStatus = "missing";
    }).finally(() => {
      if (lyricsAbort === controller) lyricsAbort = null;
    });
  });

  $effect(() => {
    const rows = lyrics;
    const active = open && frame.visible && showLyrics && lyricsSynced && lyricsStatus === "ready" && rows.length > 0;
    if (!active) {
      currentLyricIndex = lyricsSynced ? -1 : 0;
      return;
    }
    playheadEpoch();
    playheadHeartbeat();
    const playing = playback.playing && !playback.buffering;
    const speed = Number(playback.audible_playback_speed) > 0 ? Number(playback.audible_playback_speed) : 1;
    const duration = playback.duration_ms;

    let timer = null;
    let raf = 0;
    let cancelled = false;

    const clearPending = () => {
      if (timer !== null) { clearTimeout(timer); timer = null; }
      if (raf) { cancelAnimationFrame(raf); raf = 0; }
    };

    const scheduleNext = () => {
      clearPending();
      if (cancelled) return;
      const pos = currentPositionMs();
      const index = lyricLineIndex(rows, pos);
      if (currentLyricIndex !== index) currentLyricIndex = index;
      if (!playing) return;
      const delayMs = nextLyricDelayMs(rows, index, pos, speed, duration);
      if (delayMs === null) return;
      if (delayMs <= LYRIC_RAF_LEAD_MS) {
        raf = requestAnimationFrame(onFrame);
      } else {
        timer = setTimeout(() => {
          timer = null;
          if (!cancelled) raf = requestAnimationFrame(onFrame);
        }, Math.floor(delayMs - LYRIC_RAF_LEAD_MS));
      }
    };

    const onFrame = () => {
      raf = 0;
      if (cancelled) return;
      const pos = currentPositionMs();
      const index = lyricLineIndex(rows, pos);
      if (index !== currentLyricIndex) {
        currentLyricIndex = index;
        scheduleNext();
        return;
      }
      const delayMs = nextLyricDelayMs(rows, index, pos, speed, duration);
      if (delayMs === null) return;
      if (delayMs <= LYRIC_RAF_LEAD_MS + 8) {
        raf = requestAnimationFrame(onFrame);
      } else {
        scheduleNext();
      }
    };

    untrack(scheduleNext);
    return () => { cancelled = true; clearPending(); };
  });

  function markActiveLyric(node, active) {
    if (active) activeLyricEl = node;
    return {
      update(nextActive) {
        if (activeLyricEl === node) activeLyricEl = null;
        active = nextActive;
        if (active) activeLyricEl = node;
      },
      destroy() { if (activeLyricEl === node) activeLyricEl = null; },
    };
  }

  $effect(() => {
    if (!open || !frame.visible || !showLyrics || !lyricsSynced || lyricsStatus !== "ready") return;
    const index = currentLyricIndex;
    let live = true;
    tick().then(() => {
      if (!live || index !== currentLyricIndex || !activeLyricEl || !lyricsListEl) return;
      const listRect = lyricsListEl.getBoundingClientRect();
      const lineRect = activeLyricEl.getBoundingClientRect();
      const lineTop = lyricsListEl.scrollTop + lineRect.top - listRect.top;
      const centeredTop = lineTop - (lyricsListEl.clientHeight - activeLyricEl.offsetHeight) / 2;
      lyricsListEl.scrollTo({ top: Math.max(0, centeredTop), behavior: "smooth" });
    });
    return () => { live = false; };
  });

  function seekLyric(position) {
    if (!lyricsSynced) return;
    const duration = current?.duration_ms > 0 ? current.duration_ms : position;
    api.seek(Math.min(duration, Math.max(0, Math.round(position)))).catch(() => {});
  }

  // Seek & Volume controls
  let dragPos = $state(null);
  const pos = $derived(dragPos !== null ? dragPos : positionMs());
  const seekMotion = $derived({
    active: open && playback.playing && !playback.buffering && playheadVisible() && dragPos === null,
    getPosition: currentPositionMs,
    speed: playback.audible_playback_speed,
    syncEpoch: `${playbackIdentity()}:${playheadEpoch()}`,
    heartbeat: playheadHeartbeat(),
  });

  let restoreVolume = $state(70);
  let volumeDraft = $state(null);
  let volumeTimer = null;
  const volumePercent = $derived(volumeDraft ?? playback.volume);

  $effect(() => { if (playback.volume > 0) restoreVolume = playback.volume; });
  $effect(() => () => clearTimeout(volumeTimer));

  function changeVolume(percent, final = false) {
    if (!Number.isFinite(percent)) return;
    const nextVal = Math.min(100, Math.max(0, Math.round(percent)));
    volumeDraft = nextVal;
    clearTimeout(volumeTimer);
    if (final) {
      api.setVolume(nextVal).catch(() => {}).finally(() => { volumeDraft = null; });
    } else {
      volumeTimer = setTimeout(() => {
        api.setVolume(nextVal).catch(() => {}).finally(() => { volumeDraft = null; });
      }, 45);
    }
  }

  function toggleMute() {
    if (volumePercent > 0) { restoreVolume = volumePercent; changeVolume(0, true); }
    else changeVolume(restoreVolume, true);
  }

  function cycleRepeat() {
    const order = ["off", "context", "track"];
    api.setRepeat(order[(order.indexOf(playback.repeat) + 1) % order.length]).catch(() => {});
  }
  const repeatTitle = $derived(
    playback.repeat === "track" ? "Repeat one" : playback.repeat === "context" ? "Repeat all" : "Repeat off",
  );

  let liking = $state(false);
  const inLiked = $derived(nowSaved.refs.some((ref) => ref.id === "liked"));
  async function toggleLike() {
    const uri = current?.uri;
    if (!uri || liking || !personalConnected()) return;
    liking = true;
    try { await setLiked([uri], !inLiked); }
    catch (err) { ui.error = String(err || "Could not update Liked Songs."); }
    finally { liking = false; }
  }

  function jumpTo(name, id) {
    onexit();
    navigate(name, id);
  }

  // Auto-hide chrome when idle during playback
  let idle = $state(false);
  let idleTimer = null;

  function wakeChrome() {
    idle = false;
    clearTimeout(idleTimer);
    if (!open || !playback.playing || dragPos !== null || djRequest.surface === "fullscreen") return;
    idleTimer = setTimeout(() => {
      if (open && playback.playing && dragPos === null) idle = true;
    }, IDLE_HIDE_MS);
  }

  $effect(() => {
    if (!open || !playback.playing || dragPos !== null) {
      clearTimeout(idleTimer);
      idle = false;
      return;
    }
    wakeChrome();
    return () => clearTimeout(idleTimer);
  });

  const lyricsPaneShown = $derived(
    showLyrics && isTrack && !isDjSegment && lyricsStatus === "ready" && lyrics.length > 0,
  );
  const canToggleLyrics = $derived(isTrack && !isDjSegment);
</script>

{#if open}
  <div
    class="fs-root"
    class:idle
    class:with-lyrics={lyricsPaneShown}
    style:--fs-glow={tone?.glow ?? "#5b7a94"}
    style:--fs-tint={tone?.tint ?? "#23303d"}
    role="dialog"
    aria-modal="true"
    aria-label="Fullscreen player"
    tabindex="-1"
    onpointermove={wakeChrome}
    onpointerdown={wakeChrome}
    onkeydown={wakeChrome}
  >
    <div class="fs-backdrop" aria-hidden="true">
      <div class="fs-glow"></div>
      {#if canvasEnabled && canvasUrl}
        {#key canvasUrl}
          <video
            bind:this={videoEl}
            use:holdVideo
            class="fs-video"
            class:ready={videoReady}
            src={canvasUrl}
            muted
            loop
            playsinline
            preload="auto"
            oncanplay={() => (videoReady = true)}
            onerror={() => (videoReady = false)}
          ></video>
        {/key}
      {/if}
      <div class="fs-vignette"></div>
    </div>

    <header class="fs-top">
      <div class="fs-context">
        {#if contextLabel}
          <span class="fs-context-kind">{contextLabel.kind}</span>
          {#if contextLabel.name}
            <span class="fs-context-name">{contextLabel.name}</span>
          {/if}
        {:else}
          <span class="fs-context-kind">Spotifine Extended</span>
          <span class="fs-context-name">Now Playing</span>
        {/if}
      </div>

      <div class="fs-top-actions">
        <DjRequestButton surface="fullscreen" />
        {#if canToggleCanvas}
          <button
            type="button"
            class="btn-round fs-icon-btn"
            class:on={canvasActive}
            title={canvasActive ? "Canvas off (show cover)" : "Canvas on"}
            aria-label={canvasActive ? "Disable Canvas" : "Enable Canvas"}
            aria-pressed={canvasActive}
            onclick={toggleCanvas}
          >
            <Icon name="swap" size={18} />
          </button>
        {/if}
        {#if canToggleLyrics}
          <button
            type="button"
            class="btn-round fs-icon-btn"
            class:on={showLyrics}
            title={showLyrics ? "Hide lyrics" : "Show lyrics"}
            aria-pressed={showLyrics}
            onclick={() => (showLyrics = !showLyrics)}
          >
            <Icon name="lyrics" size={18} />
          </button>
        {/if}
        <button
          type="button"
          class="btn-round fs-icon-btn"
          title="Exit fullscreen (Esc)"
          aria-label="Exit fullscreen"
          onclick={onexit}
        >
          <Icon name="fullscreen-exit" size={18} />
        </button>
      </div>
    </header>

    <div class="fs-requests">
      <DjRequestPanel surface="fullscreen" />
    </div>

    <main class="fs-stage">
      {#if current}
        <section class="fs-hero" role="group" aria-label="Now playing" class:compact={lyricsPaneShown}
          oncontextmenu={(event) => trackMenu.open(event, current, 0)}>
          <button
            type="button"
            class="fs-art-wrap"
            title={isDjSegment ? "Go to DJ" : current.album_id ? (isEpisode ? "Go to podcast" : "Go to album") : current.name}
            onclick={() => {
              if (isDjSegment) jumpTo("dj");
              else if (current.album_id) jumpTo(isEpisode ? "show" : "album", current.album_id);
            }}
          >
            {#if isDjSegment && !current.cover_url}
              <DjMark fill active={playback.playing} />
            {:else}
              <Cover
                src={current.cover_url}
                id={current.album_id || current.uri}
                name={current.album_name || current.name}
                size={512}
                hint={512}
                fill
                class="fs-cover"
              />
            {/if}
          </button>

          <div class="fs-track-meta">
            {#if isDjSegment}
              <button type="button" class="fs-title link" onclick={() => jumpTo("dj")}>{current.name}</button>
            {:else if current.album_id}
              <button
                type="button"
                class="fs-title link"
                onclick={() => jumpTo(isEpisode ? "show" : "album", current.album_id)}
              >{current.name}</button>
            {:else}
              <h1 class="fs-title">{current.name}</h1>
            {/if}

            <div class="fs-artists">
              <ArtistLinks class="fs-artist-links" track={current} onnavigate={onexit} />
            </div>

            {#if current.album_name && !isDjSegment}
              <p class="fs-album">{current.album_name}</p>
            {/if}

            {#if next && !next.unavailable}
              <button
                type="button"
                class="fs-next-pill"
                oncontextmenu={(event) => trackMenu.open(event, next, 1)}
                title="Play next: {next.name}"
                onclick={() => {
                  const index = playback.upcoming?.[0];
                  if (index == null) return;
                  if (playback.context === AI_DJ_CONTEXT) api.next().catch(() => {});
                  else api.playQueueIndex(index).catch(() => {});
                }}
              >
                <span class="fs-next-label">Up next</span>
                <span class="fs-next-title">{next.name}</span>
              </button>
            {/if}
          </div>
        </section>

        {#if lyricsPaneShown}
          <section class="fs-lyrics-wrap" aria-label="Lyrics">
            <div class="fs-lyrics-list" bind:this={lyricsListEl}>
              {#if lyricsSynced}
                {#each lyrics as line, index (`${line.timeMs}:${index}`)}
                  {@const active = index === currentLyricIndex}
                  {@const past = currentLyricIndex >= 0 && index < currentLyricIndex}
                  <button
                    type="button"
                    class="fs-lyric-line"
                    class:active
                    class:past
                    use:markActiveLyric={active}
                    onclick={() => seekLyric(line.timeMs)}
                  >
                    {line.text}
                  </button>
                {/each}
              {:else}
                {#each lyrics as line, index (`plain:${index}`)}
                  <p class="fs-lyric-plain">{line.text}</p>
                {/each}
              {/if}
              <small class="lyrics-credit fs-lyrics-credit">{LYRICS_CREDIT}</small>
            </div>
          </section>
        {/if}
      {:else}
        <div class="fs-empty">
          <p>Nothing playing</p>
          <span>Start a track or playlist to enjoy fullscreen mode.</span>
        </div>
      {/if}
    </main>

    <TrackMenu bind:this={trackMenu} source={menuTracks} onnavigate={onexit} />

    <footer class="fs-bottom">
      <div class="fs-seek">
        <span class="p-time l">{formatTime(pos)}</span>
        <div class="fs-seek-slider">
          <Slider
            min={0}
            max={playback.duration_ms || 0}
            value={pos}
            motion={seekMotion}
            label="Seek"
            step={5000}
            formatValue={formatTime}
            gestureKey={playbackIdentity}
            onCommit={(v) => { dragPos = null; api.seek(v).catch(() => {}); }}
            onDragStart={(v) => (dragPos = v)}
            onDragChange={(v) => (dragPos = v)}
            onDragCancel={() => (dragPos = null)}
          />
        </div>
        <span class="p-time r">{formatTime(playback.duration_ms)}</span>
      </div>

      <div class="fs-controls">
        <div class="fs-controls-left">
          {#if current?.uri?.startsWith("spotify:track:") && personalConnected()}
            <button
              type="button"
              class="btn-round fs-like"
              class:liked={inLiked}
              disabled={liking}
              title={inLiked ? "Remove from Liked Songs" : "Save to Liked Songs"}
              aria-label={inLiked ? "Remove from Liked Songs" : "Save to Liked Songs"}
              onclick={toggleLike}
            >
              <Icon name={inLiked ? "heart-f" : "heart"} size={19} />
            </button>
          {/if}
        </div>

        <div class="fs-transport">
          <button
            type="button"
            class="ctl"
            class:on={playback.shuffle}
            title={playback.shuffle ? "Disable shuffle" : "Enable shuffle"}
            onclick={() => api.setShuffle(!playback.shuffle).catch(() => {})}
          >
            <Icon name="shuffle" size={18} />
          </button>
          <button
            type="button"
            class="ctl"
            title="Previous"
            onclick={() => api.previous().catch(() => {})}
          >
            <Icon name="previous" size={22} />
          </button>
          <button
            type="button"
            class="play-btn fs-play"
            title={playback.playing ? "Pause" : "Play"}
            disabled={!playback.queue.length}
            onclick={togglePlay}
          >
            <Icon name={playback.playing ? "pause" : "play"} size={24} />
          </button>
          <button
            type="button"
            class="ctl"
            title="Next"
            onclick={() => api.next().catch(() => {})}
          >
            <Icon name="next" size={22} />
          </button>
          <button
            type="button"
            class="ctl"
            class:on={playback.repeat !== "off"}
            title={repeatTitle}
            onclick={cycleRepeat}
          >
            <Icon name={playback.repeat === "track" ? "repeat-one" : "repeat"} size={18} />
          </button>
        </div>

        <div class="fs-controls-right">
          <div class="fs-volume">
            <button
              type="button"
              class="btn-round"
              class:on={volumePercent === 0}
              title={volumePercent === 0 ? `Unmute (${restoreVolume}%)` : `Mute (${volumePercent}%)`}
              aria-label={volumePercent === 0 ? `Unmute to ${restoreVolume}%` : "Mute"}
              onclick={toggleMute}
            >
              <Icon name="volume" size={18} />
            </button>
            <Slider
              min={0}
              max={100}
              value={volumePercent}
              label="Volume"
              step={5}
              kind="vol"
              formatValue={(v) => `${Math.round(v)}%`}
              onDragStart={(v) => changeVolume(v)}
              onDragChange={(v) => changeVolume(v)}
              onCommit={(v) => changeVolume(v, true)}
            />
          </div>
          <button
            type="button"
            class="btn-round"
            title="Exit fullscreen (Esc)"
            aria-label="Exit fullscreen"
            onclick={onexit}
          >
            <Icon name="fullscreen-exit" size={18} />
          </button>
        </div>
      </div>
    </footer>
  </div>
{/if}

<style>
  .fs-root {
    position: fixed;
    inset: 0;
    width: 100vw;
    height: 100vh;
    z-index: 120;
    display: grid;
    grid-template-rows: auto auto minmax(0, 1fr) auto;
    padding: clamp(20px, 3vh, 36px) clamp(24px, 4vw, 56px);
    color: var(--fg);
    background: #08090c;
    overflow: hidden;
    user-select: none;
    animation: fs-in 240ms var(--ease) both;
  }
  .fs-root.idle {
    cursor: none;
  }
  @keyframes fs-in {
    from { opacity: 0; transform: scale(1.015); }
  }

  .fs-backdrop {
    position: absolute;
    inset: 0;
    z-index: 0;
    pointer-events: none;
    overflow: hidden;
  }
  .fs-glow {
    position: absolute;
    inset: -12%;
    background:
      radial-gradient(64% 64% at 24% 38%, color-mix(in srgb, var(--fs-glow) 52%, transparent), transparent 72%),
      radial-gradient(56% 58% at 78% 66%, color-mix(in srgb, var(--fs-tint) 62%, transparent), transparent 74%),
      linear-gradient(160deg, #0b0d12 0%, #07080b 100%);
    transition: background 700ms var(--ease);
  }
  .fs-video {
    position: absolute;
    inset: 0;
    width: 100%;
    height: 100%;
    object-fit: cover;
    opacity: 0;
    filter: blur(2px) saturate(1.15);
    transform: scale(1.03);
    transition: opacity 700ms var(--ease);
  }
  .fs-video.ready {
    opacity: 0.42;
  }
  .fs-vignette {
    position: absolute;
    inset: 0;
    background:
      linear-gradient(180deg, rgb(6 7 10 / 0.58) 0%, rgb(6 7 10 / 0.16) 24%, rgb(6 7 10 / 0.28) 72%, rgb(6 7 10 / 0.78) 100%),
      radial-gradient(110% 95% at 50% 45%, transparent 40%, rgb(4 5 8 / 0.52) 100%);
  }

  .fs-top, .fs-requests, .fs-stage, .fs-bottom {
    position: relative;
    z-index: 1;
  }

  .fs-top {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: var(--s4);
    min-height: 36px;
    transition: opacity 260ms var(--ease);
  }
  .fs-root.idle .fs-top {
    opacity: 0;
  }
  .fs-context {
    display: flex;
    flex-direction: column;
    gap: 2px;
    min-width: 0;
  }
  .fs-context-kind {
    font-family: var(--font-small);
    font-size: 11px;
    font-weight: var(--w-bold);
    letter-spacing: 0.1em;
    text-transform: uppercase;
    color: var(--fg-2);
  }
  .fs-context-name {
    font-size: var(--t-14);
    font-weight: var(--w-semi);
    color: var(--fg-1);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .fs-top-actions {
    display: flex;
    align-items: center;
    gap: var(--s2);
  }
  .fs-icon-btn {
    background: rgb(255 255 255 / 0.08);
    color: var(--fg-1);
  }
  .fs-icon-btn:hover {
    background: rgb(255 255 255 / 0.16);
    color: var(--fg);
  }
  .fs-icon-btn.on {
    color: var(--accent);
    background: color-mix(in srgb, var(--accent) 18%, rgb(255 255 255 / 0.08));
  }

  .fs-stage {
    display: grid;
    grid-template-columns: minmax(0, 1fr);
    align-items: center;
    justify-items: center;
    gap: clamp(24px, 4vw, 64px);
    min-height: 0;
    padding: clamp(16px, 3vh, 32px) 0;
  }
  .fs-root.with-lyrics .fs-stage {
    grid-template-columns: minmax(260px, 0.9fr) minmax(320px, 1.1fr);
    justify-items: stretch;
  }

  .fs-hero {
    display: flex;
    flex-direction: column;
    align-items: center;
    text-align: center;
    gap: clamp(16px, 2.6vh, 28px);
    max-width: min(560px, 86vw);
    min-width: 0;
  }
  .fs-hero.compact {
    align-items: flex-start;
    text-align: left;
    justify-self: center;
    max-width: 440px;
  }

  .fs-art-wrap {
    position: relative;
    container-type: inline-size;
    --tile: 100cqw;
    width: clamp(200px, 36vmin, 400px);
    aspect-ratio: 1;
    border-radius: var(--r3);
    overflow: hidden;
    box-shadow:
      0 26px 64px -18px rgb(0 0 0 / 0.88),
      0 32px 90px -28px color-mix(in srgb, var(--fs-glow) 65%, transparent);
    transition: transform var(--d2) var(--ease), filter var(--d2) var(--ease);
    cursor: pointer;
  }
  .fs-hero.compact .fs-art-wrap {
    width: clamp(180px, 32vmin, 340px);
  }
  .fs-requests:not(:empty) + .fs-stage {
    container: dj-stage / size;
    grid-template-rows: minmax(0, 1fr);
  }
  @container dj-stage (min-height: 300px) {
    .fs-hero .fs-art-wrap { max-width: calc(100cqh - 190px); }
  }
  @container dj-stage (max-height: 299.99px) {
    .fs-hero, .fs-hero.compact {
      flex-direction: row;
      align-items: center;
      text-align: left;
      max-width: 100%;
    }
    .fs-hero .fs-art-wrap, .fs-hero.compact .fs-art-wrap {
      width: min(19cqw, 74cqh, 220px);
      flex: none;
    }
    .fs-hero .fs-next-pill { align-self: flex-start; }
    .fs-hero .fs-title {
      font-size: clamp(20px, 2.4vw, 30px);
    }
  }
  @container dj-stage (min-height: 0px) {
    .fs-hero .fs-title {
      display: -webkit-box;
      -webkit-line-clamp: 2;
      -webkit-box-orient: vertical;
      overflow: hidden;
    }
    .fs-hero .fs-artists {
      white-space: nowrap;
      overflow: hidden;
      text-overflow: ellipsis;
    }
  }
  @container dj-stage (max-height: 168px) {
    .fs-hero .fs-next-pill { display: none; }
  }
  .fs-art-wrap:hover {
    transform: scale(1.015);
    filter: brightness(1.05);
  }
  .fs-art-wrap :global(.fs-cover) {
    width: 100%;
    height: 100%;
    border-radius: inherit;
  }

  .fs-track-meta {
    display: flex;
    flex-direction: column;
    gap: 8px;
    min-width: 0;
    width: 100%;
  }
  .fs-title {
    font-family: var(--font-display);
    font-size: clamp(24px, 2.8vw, 42px);
    font-weight: var(--w-bold);
    letter-spacing: -0.025em;
    line-height: 1.1;
    color: var(--fg);
    text-align: inherit;
    overflow-wrap: anywhere;
    text-shadow: 0 2px 24px rgb(0 0 0 / 0.55);
  }
  .fs-title.link {
    cursor: pointer;
  }
  .fs-title.link:hover {
    color: var(--accent);
  }
  .fs-artists {
    font-size: clamp(15px, 1.3vw, 20px);
    color: var(--fg-1);
    text-shadow: 0 1px 12px rgb(0 0 0 / 0.55);
  }
  .fs-artists :global(.fs-artist-links) {
    color: inherit;
  }
  .fs-album {
    margin: 0;
    font-family: var(--font-small);
    font-size: var(--t-13);
    color: var(--fg-2);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .fs-next-pill {
    display: inline-flex;
    align-items: center;
    gap: var(--s2);
    align-self: center;
    max-width: 100%;
    margin-top: var(--s2);
    padding: 6px 12px;
    border-radius: var(--rf);
    background: rgb(255 255 255 / 0.08);
    color: var(--fg-1);
    font-size: var(--t-12);
    cursor: pointer;
    transition: background-color var(--d1) var(--ease), color var(--d1) var(--ease);
  }
  .fs-hero.compact .fs-next-pill {
    align-self: flex-start;
  }
  .fs-next-pill:hover {
    background: rgb(255 255 255 / 0.14);
    color: var(--fg);
  }
  .fs-next-label {
    font-family: var(--font-small);
    font-size: 10px;
    font-weight: var(--w-bold);
    letter-spacing: 0.08em;
    text-transform: uppercase;
    color: var(--fg-2);
    flex: none;
  }
  .fs-next-title {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .fs-lyrics-wrap {
    height: 100%;
    max-height: min(64vh, 620px);
    min-height: 0;
    display: flex;
    flex-direction: column;
  }
  .fs-lyrics-list {
    flex: 1;
    min-height: 0;
    overflow-y: auto;
    overscroll-behavior: contain;
    padding: 28vh var(--s3);
    scrollbar-width: none;
    scroll-behavior: smooth;
    mask-image: linear-gradient(180deg, transparent, #000 18%, #000 82%, transparent);
  }
  .fs-lyrics-list::-webkit-scrollbar {
    display: none;
  }
  .fs-lyric-line {
    display: block;
    width: 100%;
    padding: 10px 14px;
    border: 0;
    border-radius: var(--r3);
    background: transparent;
    color: rgb(255 255 255 / 0.42);
    font-family: var(--font-display);
    font-size: clamp(20px, 2.2vw, 30px);
    font-weight: var(--w-bold);
    line-height: 1.32;
    letter-spacing: -0.015em;
    text-align: left;
    text-wrap: pretty;
    cursor: pointer;
    transform-origin: left center;
    transition: color 180ms var(--ease), transform 220ms var(--ease), background-color 180ms var(--ease);
  }
  .fs-lyric-line.past {
    color: rgb(255 255 255 / 0.34);
  }
  .fs-lyric-line:hover {
    color: rgb(255 255 255 / 0.78);
    background: rgb(255 255 255 / 0.05);
  }
  .fs-lyric-line.active {
    color: #ffffff;
    transform: scale(1.02);
    text-shadow: 0 2px 24px rgb(0 0 0 / 0.55);
  }
  .fs-lyric-plain {
    margin: 0;
    padding: 8px 14px;
    color: rgb(255 255 255 / 0.85);
    font-family: var(--font-display);
    font-size: clamp(18px, 1.8vw, 24px);
    font-weight: var(--w-semi);
    line-height: 1.45;
  }
  .fs-lyrics-credit {
    margin-top: var(--s5);
    padding: 0 14px;
    text-align: left;
    color: rgb(255 255 255 / 0.42);
  }

  .fs-empty {
    text-align: center;
    color: var(--fg-2);
  }
  .fs-empty p {
    font-family: var(--font-display);
    font-size: var(--t-23);
    color: var(--fg);
  }
  .fs-empty span {
    display: block;
    margin-top: var(--s2);
    font-size: var(--t-13);
  }

  .fs-bottom {
    display: flex;
    flex-direction: column;
    gap: var(--s3);
    width: 100%;
    max-width: 1120px;
    margin: 0 auto;
    transition: opacity 280ms var(--ease);
  }
  .fs-root.idle .fs-bottom {
    opacity: 0.32;
  }
  .fs-seek {
    display: flex;
    align-items: center;
    gap: var(--s3);
    width: 100%;
  }
  .fs-seek-slider {
    position: relative;
    display: flex;
    align-items: center;
    flex: 1;
    min-width: 0;
    height: 16px;
  }
  .fs-controls {
    display: grid;
    grid-template-columns: 1fr auto 1fr;
    align-items: center;
    gap: var(--s4);
  }
  .fs-controls-left {
    display: flex;
    align-items: center;
    justify-content: flex-start;
  }
  .fs-like.liked {
    color: var(--rose-ink);
  }
  .fs-transport {
    display: flex;
    align-items: center;
    justify-content: center;
    gap: clamp(16px, 2.4vw, 32px);
  }
  .fs-play {
    width: 50px;
    height: 50px;
  }
  .fs-controls-right {
    display: flex;
    align-items: center;
    justify-content: flex-end;
    gap: var(--s2);
  }
  .fs-volume {
    display: flex;
    align-items: center;
    gap: var(--s2);
    width: 132px;
  }

  @media (max-width: 820px) {
    .fs-root.with-lyrics .fs-stage {
      grid-template-columns: minmax(0, 1fr);
    }
    .fs-hero.compact {
      align-items: center;
      text-align: center;
    }
    .fs-hero.compact .fs-art-wrap {
      width: clamp(140px, 24vmin, 220px);
    }
    .fs-lyrics-wrap {
      max-height: 36vh;
    }
    .fs-controls {
      grid-template-columns: auto 1fr auto;
    }
    .fs-volume :global(.vol) {
      display: none;
    }
    .fs-volume {
      width: auto;
    }
  }
</style>
