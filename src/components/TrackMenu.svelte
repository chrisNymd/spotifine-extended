<script module>
  export const SKIP_HELP = "Skipped when this playlist advances. You can still play it directly.";
</script>

<script>
  import { untrack } from "svelte";
  import {
    api, navigate, navigateArtist, openCredits, openTrackEditor, presentation,
    promotePlaylist, session, ui, writablePlaylists,
  } from "../lib/state.svelte.js";
  import { personalConnected, setLiked } from "../lib/personal.svelte.js";
  import { spotifyLink } from "../lib/spotify-link.js";
  import { scrollbar } from "../lib/scrollbar.js";
  import { isDjSegmentUri } from "../lib/dj.js";
  import Icon from "./Icon.svelte";
  import Menu, { placeAnchoredPopover, placeSubmenuPopover } from "./Menu.svelte";
  import CopyLinkItem from "./CopyLinkItem.svelte";

  let { source, queueSource = "", playlistId = null, rowSkipped, onSetExcluded, onnavigate } = $props();

  const MENU_MAX_H = 268;
  const MENU_W = 264;
  // Keep the original row and source identities, including duplicate songs in a virtual list.
  let target = $state.raw(null);
  let menu = $state(null);
  const canAddToPlaylist = $derived(!presentation.name && writablePlaylists().length > 0);
  let menuEl = $state(null);
  let picker = $state.raw(null);
  let artistPicker = $state.raw(null);

  const menuIsTrack = $derived(!!target?.track.uri?.startsWith("spotify:track:"));
  const menuIsEpisode = $derived(!!target?.track.uri?.startsWith("spotify:episode:"));
  const menuLink = $derived(spotifyLink(menuIsEpisode ? "episode" : "track", target?.track.id || target?.track.uri));

  export function activeIndex() {
    return target?.index ?? -1;
  }

  function closeMenus(returnFocus = false) {
    if (returnFocus && menuEl?.contains(document.activeElement)) {
      target?.returnTo?.focus({ preventScroll: true });
    }
    target = null;
    picker = artistPicker = null;
  }

  function isCurrent(opened) {
    return target === opened && opened.epoch === session.accountEpoch &&
      opened.source === source && opened.playlistId === playlistId &&
      (opened.index < 0 || source[opened.index] === opened.track);
  }

  $effect(() => {
    if (target && !isCurrent(target)) untrack(closeMenus);
  });
  $effect(() => () => { target = null; });

  export function open(event, track, index = -1) {
    if (!track) return;
    event.preventDefault();
    event.stopPropagation();
    if (isDjSegmentUri(track.uri)) return;
    const anchor = event.type === "click" ? event.currentTarget : null;
    if (anchor && target?.anchor === anchor) {
      closeMenus();
      return;
    }

    // Only the three-dot button toggles the menu. A context click uses the
    // pointer as its origin and keeps the row clickable while the menu is up.
    const returnTo = event.target.closest("button, [tabindex]") ?? event.currentTarget;
    const rect = anchor ? anchor.getBoundingClientRect()
      : event.type === "keydown" ? returnTo.getBoundingClientRect()
      : { left: event.clientX, top: event.clientY, bottom: event.clientY };
    const placement = placeAnchoredPopover(rect, MENU_MAX_H, { width: MENU_W, align: anchor ? "end" : "start" });
    // A mixed queue can contain songs from several different playlists.
    const context = queueSource || track.context || "queue";
    const opened = { track, index, source, playlistId, context, epoch: session.accountEpoch, anchor, returnTo, placement };
    target = opened;
    menu = {
      skipPending: false, skipError: "", editError: "", liked: null, likeBusy: false,
      editDefined: false, editEnabled: false, editLoading: !!playlistId && menuIsTrack && !!track.id,
    };
    picker = artistPicker = null;
    if (personalConnected() && menuIsTrack) {
      api.getTrackPlaylists(track.uri)
        .then((refs) => {
          if (isCurrent(opened)) {
            menu.liked = (refs ?? []).some((ref) => ref.id === "liked");
          }
        })
        .catch(() => {});
    }
    if (menu.editLoading) {
      api.getTrackEdit(track.id, playlistId)
        .then((status) => {
          if (!isCurrent(opened)) return;
          menu.editDefined = !!status?.definition;
          menu.editEnabled = !!status?.enabled;
        })
        .catch((reason) => {
          if (isCurrent(opened)) {
            menu.editError = String(reason || "Could not load edit status.");
          }
        })
        .finally(() => {
          if (isCurrent(opened)) menu.editLoading = false;
        });
    }
  }

  async function toggleLiked() {
    const opened = target;
    const { track } = opened;
    const { liked } = menu;
    if (!track?.uri || liked === null || menu.likeBusy) return;
    menu.likeBusy = true;
    try {
      await setLiked([track.uri], !liked);
      if (isCurrent(opened)) menu.liked = !liked;
    } catch (reason) {
      ui.error = `Could not ${liked ? "remove from" : "save to"} Liked Songs. ${reason instanceof Error ? reason.message : String(reason ?? "")}`.trim();
    } finally {
      if (isCurrent(opened)) menu.likeBusy = false;
    }
  }

  async function toggleEditedVersion() {
    if (!playlistId || !target.track?.id || !menu.editDefined || menu.editLoading) return;
    const opened = target;
    const track = opened.track;
    const enabled = !menu.editEnabled;
    menu.editLoading = true;
    menu.editError = "";
    try {
      await api.setPlaylistTrackEditEnabled(playlistId, track.id, enabled);
      if (isCurrent(opened)) menu.editEnabled = enabled;
    } catch (reason) {
      if (isCurrent(opened)) {
        menu.editError = String(reason || "Could not update this playlist.");
      }
    } finally {
      if (isCurrent(opened)) menu.editLoading = false;
    }
  }

  async function toggleRowSkip() {
    const opened = target;
    const track = opened.track;
    if (!onSetExcluded || !track?.id || !playlistId || menu.skipPending) return;
    const id = String(track.id);
    menu.skipPending = true;
    menu.skipError = "";
    try {
      await onSetExcluded(id, !rowSkipped(track));
    } catch (reason) {
      if (isCurrent(opened)) {
        menu.skipError = String(reason || "Could not update this playlist.");
      }
      return;
    } finally {
      if (isCurrent(opened)) menu.skipPending = false;
    }
    if (isCurrent(opened)) closeMenus();
  }

  function openPicker(e) {
    artistPicker = null;
    const placed = placeSubmenuPopover(e.currentTarget, 360, { width: 224, preferLeft: true, respectTopbar: true });
    picker = { ...placed, trigger: e.currentTarget };
  }

  function goToArtist(e) {
    if (menuArtists.length === 1) {
      const artist = menuArtists[0];
      goTo(() => navigateArtist(artist.id, artist.name));
      return;
    }
    picker = null;
    const placed = placeSubmenuPopover(e.currentTarget, 40 * menuArtists.length, { width: 224, preferLeft: true, respectTopbar: true });
    artistPicker = { ...placed, trigger: e.currentTarget };
  }

  const menuArtists = $derived.by(() => {
    const track = target?.track;
    if (!track) return [];
    const names = track.artist_names ?? [];
    const ids = track.artist_ids ?? [];
    const linkable = names.map((name, i) => ({ name, id: ids[i] ?? "" })).filter((a) => a.id && a.name);
    if (linkable.length) return linkable;
    return track.artist_id ? [{ name: names[0] ?? "artist", id: track.artist_id }] : [];
  });

  async function addToPlaylist(playlist) {
    const uri = target.track.uri;
    closeMenus();
    try {
      await api.addPlaylistTracks(playlist.id, [uri]);
      promotePlaylist(playlist.id);
      api.touchPlaylistActivity(playlist.id).catch(() => {});
    } catch (reason) {
      ui.error = `Could not add to ${playlist.name}. ${reason instanceof Error ? reason.message : String(reason ?? "")}`.trim();
    }
  }

  function runMenuAction(fn) {
    const { track, context } = target;
    closeMenus();
    fn(track, context);
  }

  function goTo(fn) {
    onnavigate?.();
    runMenuAction(fn);
  }
</script>

{#if target}
  {#key target}
    <Menu class="track-menu" placement={target.placement} anchor={target.anchor} returnTo={target.returnTo} group bind:element={menuEl} label="Track actions" onclose={closeMenus}>
      <div class="menu-scroll" use:scrollbar style:max-height="{target.placement.maxH}px">
        <button
          class="menu-item"
          disabled={!!target.track?.unavailable}
          onclick={() => runMenuAction((t, context) => api.playNext(t, context).catch((reason) => {
            ui.error = String(reason?.message || reason || "Could not queue this track next.");
          }))}
        >
          <Icon name="play-next" size={16} /><span class="menu-label">Play next</span>
        </button>
        <button class="menu-item" onclick={() => runMenuAction((t, context) => api.addQueue(t, context).catch(() => {}))}>
          <Icon name="queue-add" size={16} /><span class="menu-label">Add to queue</span>
        </button>
        {#if canAddToPlaylist && menuIsTrack}
          <button class="menu-item" aria-haspopup="menu" aria-expanded={!!picker} onclick={openPicker}>
            <Icon name="playlist-add" size={16} /><span class="menu-label">Add to playlist</span>
            <span class="chev"><Icon name="forward" size={14} /></span>
          </button>
        {/if}
        {#if personalConnected() && menuIsTrack}
          <button
            class="menu-item"
            class:liked={menu.liked === true}
            role="menuitemcheckbox"
            aria-checked={menu.liked === true}
            aria-busy={menu.liked === null || menu.likeBusy}
            onclick={toggleLiked}
          >
            <Icon name={menu.liked ? "heart-f" : "heart"} size={16} />
            <span class="menu-label">{menu.liked ? "Remove from Liked Songs" : "Add to Liked Songs"}</span>
          </button>
        {/if}
        {#if menuLink}
          <CopyLinkItem link={menuLink} close={closeMenus} />
        {/if}
        {#if menuIsTrack}
          <button class="menu-item" onclick={() => goTo((t) => openCredits(t))}>
            <Icon name="credits" size={16} /><span class="menu-label">View credits</span>
          </button>
          <button class="menu-item" onclick={() => goTo((t) => openTrackEditor(t, playlistId))}>
            <Icon name="scissors" size={16} /><span class="menu-label">Edit playback…</span>
          </button>
          {#if playlistId && menu.editDefined}
            <button
              class="menu-item"
              role="menuitemcheckbox"
              aria-checked={menu.editEnabled}
              disabled={menu.editLoading}
              onclick={toggleEditedVersion}
            >
              <Icon name="waveform" size={16} /><span class="menu-label">Use edited version</span>
              {#if menu.editEnabled}<span class="mark edit-check"><Icon name="check" size={14} /></span>{/if}
            </button>
          {/if}
        {/if}
        {#if menu.editError}
          <p class="menu-error" role="alert">{menu.editError}</p>
        {/if}
        {#if menuIsTrack && onSetExcluded && target.track?.id}
          <button class="menu-item" disabled={menu.skipPending} title={SKIP_HELP} onclick={toggleRowSkip}>
            <Icon name={rowSkipped(target.track) ? "restore" : "skipped"} size={16} />
            <span class="menu-label">{rowSkipped(target.track) ? "Include in playlist playback" : "Skip during playlist playback"}</span>
          </button>
        {/if}
        {#if menu.skipError}
          <p class="menu-error" role="alert">{menu.skipError}</p>
        {/if}
        {#if menuIsTrack}
          <button class="menu-item" onclick={() => goTo((t) => navigate("radio", t.id))}>
            <Icon name="radio" size={16} /><span class="menu-label">Go to song radio</span>
          </button>
        {/if}
        {#if menuIsEpisode && target.track?.album_id}
          <button class="menu-item" onclick={() => goTo((t) => navigate("show", t.album_id))}>
            <Icon name="podcast" size={16} /><span class="menu-label">Go to podcast</span>
          </button>
        {/if}
        {#if menuIsTrack && target.track?.album_id}
          <button class="menu-item" onclick={() => goTo((t) => navigate("album", t.album_id))}>
            <Icon name="album" size={16} /><span class="menu-label">Go to album</span>
          </button>
        {/if}
        {#if menuIsTrack && menuArtists.length}
          <button
            class="menu-item"
            aria-haspopup={menuArtists.length > 1 ? "menu" : undefined}
            aria-expanded={menuArtists.length > 1 ? !!artistPicker : undefined}
            onclick={goToArtist}
          >
            <Icon name="artist" size={16} /><span class="menu-label">Go to artist</span>
            {#if menuArtists.length > 1}<span class="chev"><Icon name="forward" size={14} /></span>{/if}
          </button>
        {/if}
        {#if menuIsTrack && playlistId}
          <div class="menu-sep"></div>
          <button
            class="menu-item danger"
            onclick={() => runMenuAction((t) => api.removePlaylistTracks(playlistId, [t.uri]).catch(() => {}))}
          >
            <Icon name="trash" size={16} /><span class="menu-label">Remove from this playlist</span>
          </button>
        {/if}
      </div>
    </Menu>
  {/key}
{/if}

{#if picker}
  <Menu class="track-submenu submenu" placement={picker} returnTo={picker.trigger} group label="Add to playlist" onclose={() => (picker = null)}>
    <div class="menu-scroll" use:scrollbar style:max-height="{picker.maxH}px">
      {#each writablePlaylists() as pl (pl.id)}
        <button class="menu-item" title={pl.name} onclick={() => addToPlaylist(pl)}><span class="menu-label">{pl.name}</span></button>
      {/each}
    </div>
  </Menu>
{/if}

{#if artistPicker}
  <Menu class="track-submenu submenu" placement={artistPicker} returnTo={artistPicker.trigger} group label="Go to artist" onclose={() => (artistPicker = null)}>
    <div class="menu-scroll" use:scrollbar style:max-height="{artistPicker.maxH}px">
      {#each menuArtists as artist (artist.id)}
        <button class="menu-item" title={artist.name} onclick={() => goTo(() => navigateArtist(artist.id, artist.name))}>
          <span class="menu-label">{artist.name}</span>
        </button>
      {/each}
    </div>
  </Menu>
{/if}

<style>
  :global(.menu.track-menu), :global(.menu.track-submenu) { padding: 0; }
  /* Must match MENU_W in script. */
  :global(.menu.track-menu) { width: 264px; min-width: 0; max-width: calc(100vw - 16px); }
  .menu-scroll { padding: var(--s1); overflow-y: auto; overscroll-behavior: contain; }
  .menu-error { max-width: 240px; margin: 4px 10px 7px; color: var(--rose-ink); font-size: var(--t-11); line-height: 1.35; }
  .menu-item .edit-check { color: var(--accent); }
</style>
