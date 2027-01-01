<script>
  import { tick, untrack } from "svelte";
  import {
    navigate,
    playback,
    isPlayingSource,
    togglePlay,
    writablePlaylists,
    ui,
    isCached,
    session,
    sessionEpoch,
    presentation,
  } from "../lib/state.svelte.js";
  import Icon from "./Icon.svelte";
  import Cover from "./Cover.svelte";
  import TrackMenu, { SKIP_HELP } from "./TrackMenu.svelte";
  import ArtistLinks from "./ArtistLinks.svelte";
  import { formatTime } from "../lib/time.js";
  import { isDjSegmentUri } from "../lib/dj.js";
  import { observeStuck } from "../lib/sticky.js";
  import { createRowWindow, collectIndices } from "../lib/virtual.svelte.js";
  import { vuMeter } from "../lib/vu-meter.js";
  import { coverTone } from "../lib/covertone.svelte.js";
  import { frame } from "../lib/window-frame.svelte.js";
  import { pressTrack, justDragged, registerReorderZone, trackDrag } from "../lib/dnd.svelte.js";
  import { occurrenceKeys, occurrences } from "../lib/occurrence-keys.js";

  let {
    tracks = [],
    trackKeys = null,
    projectedCurrent = null,
    playFrom,
    showAlbum = true,
    showArt = true,
    showHead = true,
    playlistId = null,
    excludedTrackIds = null,
    onSetExcluded = null,
    queueContext = null,
    showAdded = false,
    showPlays = false,
    allowPlaylistDrag = true,
    disableWindowing = false,
    nearbyWindow = false,
    layoutKey = null,
    sortKey = null,
    sortDirection = "asc",
    onSort = null,
    rowActionLabel = null,
    onRowAction = null,
    rowActionDisabled = null,
    onReorder = null,
    rowActions = null,
    trailingWidth = null,
    playTitle = "Play",
    showCachedMark = true,
    showArtistHead = true,
    focusOwnerKey = null,
    class: extraClass = "",
  } = $props();

  const queueSource = $derived(
    String(queueContext || (playlistId ? `playlist:${playlistId}` : "")).trim(),
  );

  // Per-playlist skip projection (page-owned).
  const skipsTracked = $derived(!!playlistId && Array.isArray(excludedTrackIds));
  const skippedIds = $derived.by(() => new Set(skipsTracked ? excludedTrackIds.map(String) : []));
  const rowSkipped = (track) => !!track?.id && skippedIds.has(String(track.id));

  // Drag source & reorder target.
  const canReorder = $derived(!!onReorder);
  const dragEnabled = $derived(canReorder || (allowPlaylistDrag && !presentation.name && writablePlaylists().length > 0));
  const zoneEl = $derived(bodyEl);
  const engaged = $derived(trackDrag.active && !!zoneEl && trackDrag.listEl === zoneEl);

  function rowDragTransform(i) {
    if (!engaged || !canReorder || trackDrag.slot < 0) return null;
    const from = trackDrag.sourceIndex;
    if (i === from) return null;
    if (i > from && i <= trackDrag.slot) return "translateY(calc(var(--row-h) * -1))";
    if (i < from && i >= trackDrag.slot) return "translateY(var(--row-h))";
    return null;
  }

  const rowIsSource = (i) => engaged && canReorder && trackDrag.sourceIndex === i;

  const insertion = $derived.by(() => {
    if (!engaged || !canReorder || trackDrag.slot < 0 || trackDrag.slot === trackDrag.sourceIndex) return null;
    return trackDrag.slot * ROW_H;
  });

  $effect(() => {
    if (!zoneEl) return;
    queueSource; playlistId; session.username; sortKey; sortDirection; tracks; trackKeys;
    return registerReorderZone(zoneEl, () => ({
      length: tracks.length,
      source: `${queueSource}\u0000${playlistId ?? ""}\u0000${sessionEpoch()}`,
      canReorder: !!onReorder,
      indexOf: occurrenceIndex,
      run: onReorder,
    }));
  });

  function onBodyPointerDown(event) {
    if (!dragEnabled) return;
    if (event.target.closest("button, a, input, textarea")) return;
    const row = event.target.closest(".tl-row");
    if (!row) return;
    const index = Number(row.dataset.i);
    if (row.dataset.rowKey !== rowKeys[index]) return;
    if (!tracks[index]?.uri?.startsWith("spotify:track:")) return;
    pressTrack({
      event,
      rowEl: row,
      ownerEl: zoneEl,
      source: `${queueSource}\u0000${playlistId ?? ""}\u0000${sessionEpoch()}`,
      occurrence: rowKeys[index],
      multiplicity: keyMultiplicity(rowKeys[index]),
      index,
      track: tracks[index],
      playlistId: playlistId ?? null,
    });
  }

  // Responsive column template computed from the same booleans that render the cells.
  const COL = { idx: "28px", art: "36px", plays: "108px", time: "52px", more: "28px" };
  const NEEDS = { album: 640, added: 544, plays: 540, art: 430 };
  const pane = $derived(ui.paneWidth || 1200);
  const colArt = $derived(showArt && pane >= NEEDS.art);
  const colAlbum = $derived(showAlbum && pane >= NEEDS.album);
  const colAdded = $derived(showAdded && pane >= NEEDS.added);
  const colPlays = $derived(showPlays && pane >= NEEDS.plays);
  const dense = $derived(pane < 780);

  const cols = $derived.by(() => {
    const list = [COL.idx];
    if (colArt) list.push(COL.art);
    list.push((colAlbum || colAdded) ? "minmax(0, 2.2fr)" : "minmax(0, 1fr)");
    if (colAlbum) list.push("minmax(0, 1.6fr)");
    if (colAdded) list.push("minmax(84px, 0.8fr)");
    if (colPlays) list.push(COL.plays);
    list.push(COL.time, trailingWidth ?? (rowActionLabel ? "56px" : COL.more));
    return list.join(" ");
  });

  const addedDateFormatter = new Intl.DateTimeFormat(undefined, { year: "numeric", month: "short", day: "numeric" });
  const playCountFormatter = new Intl.NumberFormat();

  function formatAddedAt(value) {
    const ts = Number(value);
    if (!Number.isFinite(ts) || ts <= 0) return "—";
    const date = new Date(ts);
    return Number.isFinite(date.getTime()) ? addedDateFormatter.format(date) : "—";
  }

  function formatPlayCount(value) {
    const count = Number(value);
    return Number.isFinite(count) && count > 0 ? playCountFormatter.format(count) : "";
  }

  function sortAriaLabel(key, label) {
    if (sortKey !== key) return `Sort by ${label}`;
    return `Sort by ${label}, currently ${sortDirection === "asc" ? "ascending" : "descending"}`;
  }

  let trackMenu = $state(null);

  const currentRow = $derived.by(() => {
    if (projectedCurrent !== null) return projectedCurrent;
    const uri = playback.current_uri;
    if (!uri || !isPlayingSource(queueSource)) return -1;
    const i = playback.current_index;
    if (i >= 0 && i < tracks.length && tracks[i]?.uri === uri) return i;
    return tracks.findIndex((t) => t.uri === uri);
  });

  function onRowDblClick(e, i) {
    if (justDragged() || e.target?.closest?.("button, a")) return;
    onPlayIconClick(i);
  }

  const remoteFile = track => !!playback.output_device_id && track?.uri?.startsWith("spotify:local:");

  function onPlayIconClick(i) {
    if (tracks[i]?.unavailable || remoteFile(tracks[i])) return;
    if (i === currentRow) togglePlay();
    else playFrom(i);
  }

  // Windowed rendering via shared createRowWindow.
  const ROW_H = 48; // must track --row-h
  let bodyEl = $state(null);

  const rowKeys = $derived(trackKeys ?? occurrenceKeys(tracks));
  const rowIdentity = $derived(occurrences(rowKeys));
  const keyMultiplicity = (key) => rowIdentity.multiplicity(key);
  function occurrenceIndex(key, multiplicity) {
    if (multiplicity !== undefined && keyMultiplicity(key) !== multiplicity) return -1;
    return rowIdentity.indexOf(key);
  }

  let focusedKey = $state(null);
  let focusedMultiplicity = $state(0);
  let focusedTrack = null;
  const focusedRow = $derived(focusedKey === null ? -1 : occurrenceIndex(focusedKey, focusedMultiplicity));

  const win = createRowWindow({
    body: () => bodyEl,
    rowHeight: ROW_H,
    overscan: 6,
    length: () => tracks.length,
    enabled: () => !disableWindowing,
    sourceKey: () => `${queueSource}\u0000${playlistId ?? ""}`,
    deps: () => [tracks, playlistId, layoutKey],
    noScrollerShowsAll: true,
    nearbyOnly: () => nearbyWindow,
  });

  const renderedIndices = $derived.by(() => {
    const extra = [];
    if (focusedRow >= 0 && focusedRow < tracks.length) extra.push(focusedRow);
    const menuIndex = trackMenu?.activeIndex();
    if (menuIndex >= 0) extra.push(menuIndex);
    return collectIndices(win.first, win.last, tracks.length, extra);
  });
  const visible = $derived(disableWindowing ? tracks : renderedIndices.map((i) => tracks[i]));

  function retainRowFocus(event) {
    const row = event.target.closest(".tl-row");
    if (row) {
      focusedKey = row.dataset.rowKey;
      focusedMultiplicity = keyMultiplicity(focusedKey);
      focusedTrack = tracks[Number(row.dataset.i)];
    }
  }

  let focusOwner = null;
  $effect.pre(() => {
    const owner = focusOwnerKey ?? `${queueSource}\u0000${playlistId ?? ""}\u0000${session.username ?? ""}`;
    if (owner === focusOwner) return;
    focusOwner = owner;
    untrack(() => {
      if (zoneEl?.contains(document.activeElement)) document.activeElement.blur();
      focusedKey = null;
    });
  });
  $effect.pre(() => {
    rowKeys;
    const owner = focusOwner;
    const body = zoneEl;
    const active = untrack(() => document.activeElement);
    if (!body?.contains(active)) return;
    if (untrack(() => focusedKey !== null && (
      focusedRow < 0 || (focusedMultiplicity > 1 && tracks[focusedRow] !== focusedTrack)
    ))) {
      active.blur();
      focusedKey = null;
      return;
    }
    tick().then(() => {
      if (owner === focusOwner && active.isConnected && document.activeElement === document.body) {
        active.focus({ preventScroll: true });
      }
    });
  });
  function releaseRowFocus(event) {
    if (event.relatedTarget && !bodyEl?.contains(event.relatedTarget)) focusedKey = null;
  }

  let headSentinel = $state(null);
  let headStuck = $state(false);
  $effect(() => observeStuck(headSentinel, (stuck) => (headStuck = stuck)));
</script>

{#snippet sortHead(key, label, ariaName, cls = "", iconOnly = false)}
  {#if onSort}
    <button
      class="tl-sort-btn {cls}"
      class:active={sortKey === key}
      aria-label={sortAriaLabel(key, ariaName)}
      aria-pressed={sortKey === key}
      onclick={() => onSort(key)}
    >
      {#if iconOnly}
        <span class="tl-sort-duration-label">{label}</span><Icon name="clock" size={13} />
      {:else}
        {label}
      {/if}
      {#if sortKey === key}
        <span class="tl-sort-indicator" aria-hidden="true">{sortDirection === "asc" ? "↑" : "↓"}</span>
      {/if}
    </button>
  {:else if iconOnly}
    <span class="tl-head-label {cls}" aria-label={label}><Icon name="clock" size={13} /></span>
  {:else}
    <span class="tl-head-label {cls}">{label}</span>
  {/if}
{/snippet}

{#snippet trackRows(items, start, indices = null)}
  {#each items as track, k (rowKeys[indices ? indices[k] : start + k])}
    {@const i = indices ? indices[k] : start + k}
    {@const blocked = remoteFile(track) ? "Select This computer to play local files." : track.unavailable ? (track.unavailable_reason || "Unavailable") : null}
    {@const showMeter = i === currentRow && frame.visible}
    {@const rowTone = showMeter ? coverTone(track.cover_url, track.album_id || track.uri) : null}
    <div
      class="tl-row"
      class:current={i === currentRow}
      class:unavailable={!!blocked}
      class:skipped={rowSkipped(track)}
      class:drag-source={rowIsSource(i)}
      data-i={i}
      data-row-key={rowKeys[i]}
      style:--mark={rowTone?.mark ?? null}
      style:transform={rowDragTransform(i)}
      style:position={indices ? "absolute" : null}
      style:top={indices ? `${i * ROW_H}px` : null}
      style:left={indices ? "0" : null}
      style:right={indices ? "0" : null}
      role="button"
      aria-disabled={blocked ? "true" : undefined}
      title={blocked ?? undefined}
      tabindex="-1"
      oncontextmenu={(e) => remoteFile(track) ? e.preventDefault() : trackMenu.open(e, track, i)}
      ondblclick={(e) => onRowDblClick(e, i)}
    >
      <span class="c-idx">
        <span class="n">{i + 1}</span>
        {#if showMeter}
          <canvas class="eq" use:vuMeter={rowTone?.mark}></canvas>
        {/if}
        <button
          class="go"
          title={blocked ?? playTitle}
          disabled={!!blocked}
          onclick={() => onPlayIconClick(i)}
        >
          <Icon name={i === currentRow && playback.playing ? "pause" : "play"} size={12} />
        </button>
      </span>

      {#if colArt}
        <Cover
          src={track.cover_url}
          id={track.album_id || track.uri}
          name={track.album_name || track.name}
          size={36}
          class="c-art"
        />
      {/if}

      <span class="c-title">
        <span class="t-name">{track.name}</span>
        <span class="t-sub">
          {#if track.uri?.startsWith("spotify:local:")}
            <span class="t-cached" title={blocked ?? "Local file on this computer"}>
              <Icon name="folder" size={13} />
              <span class="sr-only">Local file</span>
            </span>
          {:else if showCachedMark && isCached(track)}
            <span class="t-cached" title="Downloaded — this plays from the local cache">
              <Icon name="cached" size={13} />
              <span class="sr-only">Downloaded</span>
            </span>
          {/if}
          {#if rowSkipped(track)}
            <span class="t-skip" title={SKIP_HELP}>
              <Icon name="skipped" size={13} />
              <span class="sr-only">Skipped during playlist playback</span>
            </span>
          {/if}
          <ArtistLinks class="t-artists" {track} />
        </span>
      </span>

      {#if colAlbum}
        <button class="c-album" onclick={() => track.album_id && navigate(track.uri?.startsWith("spotify:episode:") ? "show" : "album", track.album_id)}>
          {track.album_name}
        </button>
      {/if}

      {#if colAdded}
        <span class="c-added">{formatAddedAt(track.added_at)}</span>
      {/if}

      {#if colPlays}
        <span class="c-plays">{formatPlayCount(track.play_count)}</span>
      {/if}

      <span class="c-time">{formatTime(track.duration_ms)}</span>

      {#if rowActions}
        {@render rowActions(track, i)}
      {:else}
        <span class="c-more">
          {#if rowActionLabel && onRowAction}
            <button
              style="width:56px;opacity:1"
              title={rowActionDisabled?.(track, i) ? "Adding…" : rowActionLabel}
              disabled={!!rowActionDisabled?.(track, i)}
              onclick={() => onRowAction(track, i)}
            >{rowActionDisabled?.(track, i) ? "Adding…" : rowActionLabel}</button>
          {:else if !isDjSegmentUri(track.uri) && !remoteFile(track)}
            <button title="More options" onclick={(e) => trackMenu.open(e, track, i)}>
              <Icon name="more" size={15} />
            </button>
          {/if}
        </span>
      {/if}
    </div>
  {/each}
{/snippet}

<div
  class="tl {extraClass}"
  class:head-stuck={headStuck}
  class:dense
  class:reordering={engaged}
  style="overflow-anchor: none"
  style:--cols={cols}
>
  {#if showHead}
    <div class="tl-head-sentinel" bind:this={headSentinel} aria-hidden="true"></div>
    <div class="tl-head" class:stuck={headStuck}>
      {@render sortHead("order", "#", "original/custom order")}
      {#if colArt}<span></span>{/if}
      <span class="tl-title-head">
        {@render sortHead("title", "Title", "title")}
        {#if showArtistHead}
          <span class="tl-head-sep" aria-hidden="true"></span>
          {@render sortHead("artist", "Artist", "artist", "tl-artist-sort")}
        {/if}
      </span>
      {#if colAlbum}{@render sortHead("album", "Album", "album")}{/if}
      {#if colAdded}{@render sortHead("added", "Added", "date added")}{/if}
      {#if colPlays}<span class="tl-plays-head">Plays</span>{/if}
      {@render sortHead("duration", "Duration", "duration", "tl-sort-duration", true)}
      <span></span>
    </div>
  {/if}

  <div
    bind:this={bodyEl}
    role="presentation"
    style="overflow-anchor: none; position: relative"
    style:contain={disableWindowing ? undefined : "size layout style"}
    style:height={disableWindowing ? undefined : `${tracks.length * ROW_H}px`}
    onpointerdown={onBodyPointerDown}
    onfocusin={disableWindowing ? undefined : retainRowFocus}
    onfocusout={disableWindowing ? undefined : releaseRowFocus}
  >
    {#if disableWindowing}
      {@render trackRows(visible, 0)}
    {:else}
      <div style="position: absolute; inset: 0 0 auto">
        {@render trackRows(visible, 0, renderedIndices)}
      </div>
    {/if}
    {#if insertion !== null}<div class="tl-insert" style:top="{insertion}px"></div>{/if}
  </div>
</div>

<TrackMenu bind:this={trackMenu} source={tracks} {queueSource} {playlistId}
  {rowSkipped} onSetExcluded={skipsTracked ? onSetExcluded : null} />
