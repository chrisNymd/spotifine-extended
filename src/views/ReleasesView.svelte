<script module>
  let cachedFeed = null;
  let cachedEpoch = null;
  let inflightLoad = null;
</script>

<script>
  import { untrack } from "svelte";
  import { api, navigate, playback, session } from "../lib/state.svelte.js";
  import { playAlbumById, cardPlay } from "../lib/play.js";
  import {
    RELEASE_FILTERS,
    filterAndGroupReleases,
    formatUpdatedAgo,
    releaseSubtitle,
  } from "../lib/releases.js";
  import { observeStuck } from "../lib/sticky.js";
  import BrowseCard from "./BrowseCard.svelte";
  import Icon from "../components/Icon.svelte";
  import SearchField from "../components/SearchField.svelte";

  let feed = $state.raw(cachedEpoch === session.accountEpoch ? cachedFeed : null);
  let loading = $state(false);
  let refreshing = $state(false);
  let error = $state("");
  let playError = $state("");
  let filter = $state("all");
  let query = $state("");
  let controlSentinel = $state(null);
  let controlsStuck = $state(false);
  let generation = 0;
  const busy = $state({ id: "" });

  $effect(() => observeStuck(controlSentinel, (stuck) => (controlsStuck = stuck)));
  $effect(() => () => { generation += 1; });

  const canLoad = $derived(playback.auth_state === "ready" && playback.ready === true);
  const view = $derived(filterAndGroupReleases(feed?.items ?? [], filter, query));
  const updatedLabel = $derived(feed ? formatUpdatedAgo(feed.fetched_at_ms) : "");
  const totalCount = $derived(feed?.items?.length ?? 0);
  const filtering = $derived(filter !== "all" || query.trim().length > 0);

  async function load({ force = false } = {}) {
    const epoch = session.accountEpoch;
    if (!canLoad) return;
    if (!force && cachedEpoch === epoch && cachedFeed) {
      feed = cachedFeed;
      error = "";
      return;
    }
    if (!force && inflightLoad && inflightLoad.epoch === epoch) {
      loading = !feed;
      refreshing = !!feed;
      try {
        const result = await inflightLoad.promise;
        if (epoch === session.accountEpoch) {
          feed = result;
          error = "";
        }
      } catch (reason) {
        if (epoch === session.accountEpoch) error = String(reason || "Could not load new releases.");
      } finally {
        if (epoch === session.accountEpoch) {
          loading = false;
          refreshing = false;
        }
      }
      return;
    }

    const seq = ++generation;
    loading = !feed;
    refreshing = !!feed;
    error = "";
    const promise = api.browseNewReleases({ force });
    inflightLoad = { epoch, promise };
    try {
      const result = await promise;
      if (epoch !== session.accountEpoch) return;
      cachedEpoch = epoch;
      cachedFeed = result;
      if (seq === generation) {
        feed = result;
        error = "";
      }
    } catch (reason) {
      if (seq === generation && epoch === session.accountEpoch) {
        error = String(reason || "Could not load new releases.");
      }
    } finally {
      if (inflightLoad?.promise === promise) inflightLoad = null;
      if (seq === generation && epoch === session.accountEpoch) {
        loading = false;
        refreshing = false;
      }
    }
  }

  $effect(() => {
    const epoch = session.accountEpoch;
    if (cachedEpoch !== epoch) {
      cachedEpoch = epoch;
      cachedFeed = null;
      feed = null;
      error = "";
      playError = "";
    }
    if (!canLoad) return;
    untrack(() => { void load(); });
  });

  async function playRelease(id) {
    playError = "";
    playError = await cardPlay(busy, id, () => playAlbumById(id), "Could not play this release.");
  }

  function clearFilters() {
    filter = "all";
    query = "";
  }
</script>

<section class="view page releases-page">
  <header class="page-head releases-head">
    <div>
      <h1 class="page-title">New releases</h1>
      <p class="sub">
        From artists you follow
        {#if feed}
          <span aria-live="polite">
            · {totalCount} {totalCount === 1 ? "release" : "releases"}
            {#if feed.artist_count}
              · {feed.artist_count} {feed.artist_count === 1 ? "artist" : "artists"}
            {/if}
            {#if updatedLabel}· {updatedLabel}{/if}
          </span>
        {/if}
      </p>
    </div>
    <button
      class="pill"
      type="button"
      disabled={!canLoad || loading || refreshing}
      onclick={() => load({ force: true })}
    >
      <span class="rel-refresh-icon" class:spinning={refreshing}><Icon name="refresh" size={14} /></span>
      {refreshing ? "Refreshing…" : "Refresh"}
    </button>
  </header>

  <div class="releases-sentinel" bind:this={controlSentinel} aria-hidden="true"></div>
  <div class="releases-controls" class:stuck={controlsStuck}>
    <div class="seg" role="tablist" aria-label="Release type filter">
      {#each RELEASE_FILTERS as option (option.id)}
        <button
          class="seg-btn"
          class:on={filter === option.id}
          role="tab"
          aria-selected={filter === option.id}
          onclick={() => (filter = option.id)}
        >
          {option.label}
          {#if feed}<span class="seg-n tnum">{view.counts[option.id]}</span>{/if}
        </button>
      {/each}
    </div>
    <div class="releases-filter">
      <SearchField
        bind:value={query}
        placeholder="Filter releases or artists"
        ariaLabel="Filter new releases"
        clearTitle="Clear filter"
        clearLabel="Clear filter"
        disabled={!feed && loading}
        onkeydown={(e) => e.key === "Escape" && (query = "")}
      />
    </div>
  </div>

  {#if playError}
    <p class="rel-note rel-error" role="alert">{playError}</p>
  {/if}
  {#if feed?.truncated}
    <p class="rel-note" role="status">
      Scanned the first {feed.scanned_artists} of {feed.artist_count} followed artists.
    </p>
  {/if}
  {#if feed?.failed_artists}
    <p class="rel-note rel-warn" role="status">
      Could not check {feed.failed_artists} followed {feed.failed_artists === 1 ? "artist" : "artists"}. Try refreshing.
    </p>
  {/if}
  {#if error && feed}
    <p class="rel-note rel-error" role="alert">{error}</p>
  {/if}

  {#if !canLoad && !feed}
    <div class="empty releases-empty">
      <p class="h">Waiting for Spotify…</p>
      <p class="sub">New releases from artists you follow appear once connected.</p>
    </div>
  {:else if error && !feed}
    <div class="empty releases-empty failed">
      <p class="h">Could not load new releases</p>
      <p class="why">{error}</p>
      <div class="actions"><button class="pill" onclick={() => load({ force: true })}>Try again</button></div>
    </div>
  {:else if loading && !feed}
    <p class="rel-note">Scanning followed artists for recent releases…</p>
    <div class="grid rel-grid" aria-hidden="true">
      {#each Array.from({ length: 10 }) as _, i (i)}
        <div class="card rel-sk-card">
          <div class="card-art"><span class="skeleton rel-sk-art"></span></div>
          <div class="card-copy">
            <span class="skeleton line" style="width:{78 - ((i * 11) % 28)}%"></span>
            <span class="skeleton line sm" style="width:{56 - ((i * 7) % 20)}%"></span>
          </div>
        </div>
      {/each}
    </div>
  {:else if feed && feed.artist_count === 0}
    <div class="empty releases-empty">
      <p class="h">No followed artists yet</p>
      <p class="sub">Follow artists on Spotify or in Spotifine to see their latest albums, EPs, and singles here.</p>
      <div class="actions"><button class="pill" onclick={() => navigate("search")}><Icon name="search" size={14} />Search artists</button></div>
    </div>
  {:else if feed && !totalCount}
    <div class="empty releases-empty">
      <p class="h">No releases found</p>
      <p class="sub">Nothing came back from the artists you follow.</p>
    </div>
  {:else if feed && !view.groups.length}
    <div class="empty releases-empty">
      <p class="h">No releases match that</p>
      <p class="sub">Try a different release type or clear your filter.</p>
      {#if filtering}
        <div class="actions"><button class="pill" onclick={clearFilters}><Icon name="x" size={13} />Clear filters</button></div>
      {/if}
    </div>
  {:else if feed}
    <div class="rel-sections">
      {#each view.groups as group (group.id)}
        <section class="rel-section">
          <div class="rel-section-head">
            <h2>{group.label}</h2>
            <span class="section-count tnum">{group.items.length}</span>
          </div>
          <div class="grid rel-grid">
            {#each group.items as item (item.id)}
              <BrowseCard
                {item}
                sub={releaseSubtitle(item)}
                busyId={busy.id}
                onOpen={() => navigate("album", item.id)}
                onPlay={() => playRelease(item.id)}
              />
            {/each}
          </div>
        </section>
      {/each}
    </div>
  {/if}
</section>

<style>
  .releases-page { padding-top: var(--s3); }
  .releases-head {
    display: flex; align-items: flex-end; justify-content: space-between;
    gap: var(--s4); flex-wrap: wrap; padding-bottom: var(--s2);
  }
  .releases-head .sub { margin-top: var(--s2); color: var(--fg-2); font-size: var(--t-13); line-height: 1.45; }
  .rel-refresh-icon { display: inline-flex; }
  .rel-refresh-icon.spinning { animation: rel-spin 0.9s linear infinite; }
  @keyframes rel-spin { to { transform: rotate(360deg); } }
  .releases-sentinel { height: 0; pointer-events: none; }
  .releases-controls {
    position: sticky; top: var(--topbar-h); z-index: 21;
    display: flex; align-items: center; justify-content: space-between;
    gap: var(--s3) var(--s4); flex-wrap: wrap;
    padding: var(--s3) 0; margin-bottom: var(--s3);
    background: transparent;
    transition: box-shadow var(--d2) var(--ease);
  }
  .releases-controls.stuck { box-shadow: inset 0 -1px 0 var(--line-2); }
  .releases-filter { flex: 0 1 280px; min-width: 180px; display: flex; }
  .releases-filter :global(.field) { flex: 1; }
  .rel-note { margin: var(--s2) 0 var(--s3); font-size: var(--t-12); color: var(--fg-2); }
  .rel-warn { color: var(--gold); }
  .rel-error { color: var(--rose-ink); }
  .releases-empty { max-width: none; min-height: 160px; margin: 0; padding: var(--s6) var(--s3); }
  .rel-sections { display: grid; gap: var(--s7); padding-bottom: var(--s6); }
  .rel-section-head { display: flex; align-items: baseline; gap: var(--s3); margin-bottom: var(--s4); }
  .rel-section-head h2 {
    margin: 0; font-family: var(--font-display); font-size: var(--t-20);
    font-weight: var(--w-bold); letter-spacing: -0.015em;
  }
  .rel-sk-card { pointer-events: none; }
  .rel-sk-art { display: block; width: 100%; aspect-ratio: 1 / 1; border-radius: var(--r3); }
  @media (prefers-reduced-motion: reduce) {
    .rel-refresh-icon.spinning { animation: none; }
  }
</style>
