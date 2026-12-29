<script>
  import { untrack } from "svelte";
  import {
    api,
    appSettings,
    isPlayingSource,
    navigate,
    playback,
    setPageTitle,
    settingsState,
    togglePlay,
    ui,
  } from "../lib/state.svelte.js";
  import { AI_DJ_CONTEXT, AI_DJ_ID, isDjSegmentUri } from "../lib/dj.js";
  import { soloist, setPlaybackBackend } from "../lib/soloist.svelte.js";
  import { detailArtSize } from "../lib/layout.js";
  import { coverTone, paletteFor } from "../lib/covertone.svelte.js";
  import DetailShell from "../components/DetailShell.svelte";
  import DjMark from "../components/DjMark.svelte";
  import DjRequestButton from "../components/DjRequestButton.svelte";
  import DjRequestPanel from "../components/DjRequestPanel.svelte";
  import Cover from "../components/Cover.svelte";
  import Icon from "../components/Icon.svelte";
  import TrackList from "../components/TrackList.svelte";
  import TrackMenu from "../components/TrackMenu.svelte";

  let trackMenu;
  const DJ_TONE = paletteFor(210, 0.11);
  const artSize = $derived(detailArtSize(ui.paneWidth));
  const playingDj = $derived(isPlayingSource(AI_DJ_CONTEXT));
  const current = $derived(
    playingDj && playback.current_index >= 0
      ? (playback.queue[playback.current_index] ?? null)
      : null,
  );
  const upNext = $derived(
    playingDj
      ? (playback.upcoming ?? []).map((qi) => playback.queue[qi]).filter(Boolean)
      : [],
  );
  const activeCover = $derived(
    current && !isDjSegmentUri(current.uri) && current.cover_url ? current.cover_url : "",
  );
  const tone = $derived(
    activeCover ? coverTone(activeCover, current?.album_id || current?.uri || AI_DJ_ID) : DJ_TONE,
  );

  const localOutput = $derived(!playback.output_device_id);
  const soloistBackend = $derived(appSettings.playback_backend === "soloist");
  const soloistState = $derived(soloist.status?.state ?? "off");
  const canStartLocal = $derived(!localOutput || (soloistBackend && soloistState === "ready"));

  let busy = $state(false);
  let switching = $state(false);
  let skipBusy = $state(false);
  let error = $state("");

  $effect(() => {
    untrack(() => setPageTitle("DJ"));
  });

  async function startOrToggle() {
    if (busy) return;
    error = "";
    if (playingDj) {
      togglePlay();
      return;
    }
    busy = true;
    try {
      await api.playDj();
    } catch (reason) {
      error = String(reason?.message ?? reason ?? "Could not start Spotify AI DJ.");
    } finally {
      busy = false;
    }
  }

  async function skipNext() {
    if (!playingDj || busy) return;
    error = "";
    try {
      await api.next();
    } catch (reason) {
      error = String(reason?.message ?? reason ?? "Could not skip to the next DJ track.");
    }
  }

  async function switchToSoloist() {
    if (switching) return;
    switching = true;
    error = "";
    try {
      await setPlaybackBackend("soloist");
    } catch (reason) {
      error = String(reason?.message ?? reason ?? "Could not switch to Spotify Soloist.");
    } finally {
      switching = false;
    }
  }

  async function toggleSkipCommentary() {
    if (skipBusy) return;
    skipBusy = true;
    error = "";
    try {
      await api.setDjSkipCommentary(!appSettings.dj_skip_commentary);
    } catch (reason) {
      error = String(reason?.message ?? reason ?? "Could not update DJ commentary setting.");
    } finally {
      skipBusy = false;
    }
  }
</script>

<DetailShell {tone} class="dj-page">
  <header class="detail-head">
    {#if activeCover}
      <Cover src={activeCover} id={current?.album_id || AI_DJ_ID} name={current?.name || "DJ"} size={artSize} lg raised />
    {:else}
      <DjMark size={artSize} active={playingDj && playback.playing} />
    {/if}
    <div>
      <span class="tag">Made for you</span>
      <h1 class="detail-title">DJ</h1>
      <p class="detail-meta">
        <span class="who">Spotify</span>
        <span class="sep">/</span>
        <span>Personalized AI mix with commentary</span>
      </p>
      <div class="actions">
        <button
          class="play-lg"
          title={playingDj ? (playback.playing ? "Pause DJ" : "Resume DJ") : "Start DJ"}
          aria-busy={busy}
          disabled={busy || (!playingDj && !canStartLocal)}
          onclick={startOrToggle}
        >
          <Icon name={playingDj && playback.playing ? "pause" : "play"} size={22} />
        </button>
        {#if playingDj}
          <button
            class="btn-round lg"
            title="Next track"
            aria-label="Next track"
            onclick={skipNext}
          >
            <Icon name="next" size={20} />
          </button>
        {/if}
        <DjRequestButton surface="page" />
        {#if localOutput}
          <button
            type="button"
            class="pill dj-skip-toggle"
            class:on={appSettings.dj_skip_commentary}
            aria-pressed={appSettings.dj_skip_commentary}
            disabled={skipBusy || !settingsState.loaded}
            title="Automatically skip DJ voice commentary on Spotify Soloist"
            onclick={toggleSkipCommentary}
          >
            <Icon name={appSettings.dj_skip_commentary ? "skipped" : "podcast"} size={14} />
            Skip commentary
          </button>
        {/if}
      </div>
      {#if error}<p class="inline-error" role="alert">{error}</p>{/if}
    </div>
  </header>

  <DjRequestPanel surface="page" />

  {#if localOutput && !soloistBackend}
    <section class="dj-notice glass-card">
      <div class="dj-notice-copy">
        <h2>Spotify Soloist required for AI DJ</h2>
        <p>
          Spotify's AI DJ streams dynamic commentary and sets through Spotify's official Soloist
          engine (or an active Spotify Connect device).
        </p>
      </div>
      <div class="dj-notice-actions">
        <button class="pill accent" disabled={switching} onclick={switchToSoloist}>
          {switching ? "Switching…" : "Switch to Spotify Soloist"}
        </button>
        <button class="pill" onclick={() => navigate("settings", "playback-engine")}>
          Playback settings
        </button>
      </div>
    </section>
  {:else if localOutput && soloistBackend && soloistState !== "ready"}
    <section class="dj-notice glass-card">
      <div class="dj-notice-copy">
        <h2>
          {#if soloistState === "setup_required"}Soloist API key required
          {:else if soloistState === "needs_pairing"}Waiting to pair "{soloist.status?.device_name || "Spotifine"}"
          {:else if soloistState === "downloading"}Downloading Spotify Soloist…
          {:else if soloistState === "updating"}Updating Spotify Soloist…
          {:else if soloistState === "starting"}Starting Spotify Soloist…
          {:else if soloistState === "error"}Spotify Soloist needs attention
          {:else}Spotify Soloist is connecting…{/if}
        </h2>
        <p>
          {#if soloistState === "setup_required"}
            Add your personal Soloist API key in Settings → Playback to stream AI DJ.
          {:else if soloistState === "needs_pairing"}
            Open the official Spotify app once and select "{soloist.status?.device_name || "Spotifine"}" in the Devices menu.
          {:else if soloist.error}
            {soloist.error}
          {:else}
            DJ playback becomes available as soon as Soloist is ready.
          {/if}
        </p>
      </div>
      <div class="dj-notice-actions">
        <button class="pill" onclick={() => navigate("settings", "playback-engine")}>
          Open Playback settings
        </button>
      </div>
    </section>
  {/if}

  {#if playingDj && current}
    <div class="section dj-now">
      <div class="section-head"><h2 class="section-title">Now in your DJ session</h2></div>
      <div class="dj-current glass-card" role="group" aria-label="Current track"
        oncontextmenu={(event) => trackMenu.open(event, current)}>
        <Cover
          src={current.cover_url}
          id={current.album_id || current.uri}
          name={current.name}
          size={56}
        />
        <div class="dj-current-copy">
          <strong class="dj-current-name">{current.name}</strong>
          <span class="dj-current-sub">
            {(current.artist_names ?? []).filter(Boolean).join(", ") || "Spotify DJ"}
            {#if current.album_name} · {current.album_name}{/if}
          </span>
        </div>
      </div>
    </div>
  {/if}

  {#if upNext.length}
    <div class="section dj-upcoming">
      <div class="section-head"><h2 class="section-title">Up next</h2></div>
      <TrackList
        tracks={upNext}
        playFrom={(i) => { if (i === 0) skipNext(); }}
        queueContext={AI_DJ_CONTEXT}
        showAlbum={true}
        showCachedMark={false}
      />
    </div>
  {:else if !playingDj && canStartLocal}
    <div class="empty">
      <p class="h">Ready when you are</p>
      <p class="sub">Press Play to start a personalized Spotify AI DJ session with commentary and curated sets.</p>
    </div>
  {/if}
</DetailShell>

<TrackMenu bind:this={trackMenu} source={current} queueSource={AI_DJ_CONTEXT} />

<style>
  .dj-notice {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    justify-content: space-between;
    gap: var(--s4);
    margin-top: var(--s6);
    padding: var(--s5);
    border-radius: var(--r3);
  }
  .dj-notice-copy { min-width: 240px; flex: 1; }
  .dj-notice-copy h2 { font-size: var(--t-15); font-weight: var(--w-semi); color: var(--fg); }
  .dj-notice-copy p { margin-top: var(--s1); font-size: var(--t-13); color: var(--fg-2); line-height: 1.45; }
  .dj-notice-actions { display: flex; flex-wrap: wrap; gap: var(--s2); }
  .dj-skip-toggle.on {
    color: var(--fg);
    background: color-mix(in srgb, var(--accent) 18%, var(--raise-2));
    box-shadow: inset 0 0 0 1px color-mix(in srgb, var(--accent) 60%, transparent), var(--catch);
  }
  .dj-current {
    display: flex;
    align-items: center;
    gap: var(--s4);
    padding: var(--s3) var(--s4);
    border-radius: var(--r2);
  }
  .dj-current-copy { min-width: 0; display: flex; flex-direction: column; gap: 3px; }
  .dj-current-name { font-size: var(--t-15); color: var(--fg); overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .dj-current-sub { font-size: var(--t-13); color: var(--fg-2); overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
</style>
