<script>
  import { onMount, tick } from "svelte";
  import { listen } from "@tauri-apps/api/event";
  import { api, appSettings, playback, sessionInvoke } from "../lib/state.svelte.js";
  import { setPlaybackBackend } from "../lib/soloist.svelte.js";
  import { matchLocalFiles } from "../lib/local-files.js";
  import { formatTime } from "../lib/time.js";
  import Cover from "../components/Cover.svelte";
  import Icon from "../components/Icon.svelte";
  import SearchField from "../components/SearchField.svelte";

  let data = $state.raw(null), busy = $state(false), message = $state(""), error = $state("");
  let query = $state(""), editing = $state.raw(null), tags = $state({}), cover = $state(null);
  let dialog = $state(null), generation = 0;
  const rows = $derived(matchLocalFiles(data ?? {}));
  const remote = $derived(!!playback.output_device_id);
  const builtin = $derived(appSettings.playback_backend === "builtin");
  const matches = row => [row.tags.title, row.tags.artist, row.tags.album, ...row.lists]
    .some(field => field?.toLowerCase().includes(query.trim().toLowerCase()));
  const files = $derived(rows.files.filter(matches));
  const missing = $derived(rows.missing.filter(matches));
  const key = row => row.track.id.slice("local-".length);

  async function reload() {
    const seq = ++generation;
    try {
      const result = await sessionInvoke("local_library");
      if (seq === generation) data = result;
    } catch (e) { if (seq === generation) error = String(e); }
  }
  onMount(() => {
    const unsubscribe = listen("memberships_changed", reload);
    reload();
    return () => { generation++; unsubscribe.then(stop => stop()); };
  });

  async function run(task) {
    if (busy) return;
    busy = true;
    message = error = "";
    try { await task(); } catch (e) { error = String(e); }
    finally { busy = false; }
  }
  function add() {
    run(async () => {
      const result = await sessionInvoke("import_local_files");
      if (!result.added && !result.duplicates && !result.errors.length) return;
      message = result.added + " imported · " + result.duplicates + " already here";
      error = result.errors.join("\n");
      if (result.added) { query = ""; await reload(); }
    });
  }
  async function edit(row) {
    editing = row;
    tags = { ...row.tags };
    cover = null;
    error = message = "";
    await tick();
    dialog.showModal();
  }
  function selectCover(event) {
    const file = event.target.files?.[0];
    if (!file) return;
    if (file.size > 8388608 || !["image/jpeg","image/png"].includes(file.type)) {
      error = "Choose a JPEG or PNG up to 8 MB.";
      return;
    }
    const reader = new FileReader();
    const row = editing;
    reader.onload = () => { if (editing === row) { cover = reader.result; error = ""; } };
    reader.onerror = () => error = "Could not read the image.";
    reader.readAsDataURL(file);
  }
  function save(event) {
    event.preventDefault();
    run(async () => {
      await sessionInvoke("save_local_tags", {
        id: key(editing), tags: { ...tags, year: tags.year || null, number: tags.number || null },
        cover: cover ? cover.split(",")[1] : cover,
      });
      dialog.close();
      message = "Tags saved. Play the track again to refresh the queue.";
      await reload();
    });
  }
</script>

<section class="view page local">
  <header class="page-head top">
    <h1 class="page-title">Local files</h1>
    <button class="pill accent" disabled={busy} onclick={add}><Icon name="plus" size={16}/> Import files</button>
  </header>
  <p>MP3 and FLAC · 44.1 kHz stereo. Edits are saved to a private copy on this computer.</p>
  {#if remote}
    <p>Select This computer in Devices to play local files.</p>
  {:else if !builtin}
    <div class="notice">
      <span>Local playback requires the built-in player. Switching stops Soloist.</span>
      <button class="pill sm" disabled={busy} onclick={() => run(() => setPlaybackBackend("builtin"))}>Use built-in player</button>
    </div>
  {/if}
  {#if message}<p role="status">{message}</p>{/if}
  {#if error && !editing}<p role="alert">{error}</p>{/if}
  {#if data}
    <div class="top tools">
      <h2>On this computer · {rows.files.length}</h2>
      <SearchField bind:value={query} ariaLabel="Filter local files" placeholder="Filter files and playlists" />
    </div>
    {#each files as row, i (row.track.id)}
      <div class="line" class:current={row.track.uri === playback.current_uri}>
        <button class="play" disabled={busy || remote || !builtin} aria-label={"Play " + row.tags.title}
          onclick={() => run(() => api.playQueue(files.map(f => f.track), i, "local"))}>
          <span class="artwork">
            <Cover src={row.track.cover_url} name={row.tags.title} id={row.track.id} size={42} />
            <span class="go"><Icon name="play" size={18}/></span>
          </span>
          <span class="copy">
            <strong>{row.tags.title}</strong>
            <small>{row.tags.artist || "Unknown artist"}{row.tags.album ? " · " + row.tags.album : ""} · {row.format.toUpperCase()}</small>
          </span>
        </button>
        <span class="lists" title={row.lists.join(", ")}>{row.lists.length ? "In " + row.lists.join(", ") : "No playlist match"}</span>
        <small>{formatTime(row.track.duration_ms)}</small>
        <button class="pill sm" disabled={busy} onclick={() => edit(row)}>Edit tags</button>
        <button class="pill sm" disabled={busy} onclick={() => run(async () => {
          if (await sessionInvoke("export_local_file", {id:key(row)})) message = "Copy exported.";
        })}>Export</button>
      </div>
    {:else}
      <p>{query ? "No files match your filter." : "Import audio from this computer to play it here and edit its tags."}</p>
    {/each}
    <h2>From your playlists · {rows.missing.length}</h2>
    <p>Spotify shares local entries in your own synced playlists. Match by title, artist, album and length. Files stored only on your phone need to be copied here first.</p>
    {#each missing as row (row.uri)}
      <div class="line">
        <span class="copy">
          <strong>{row.tags.title}</strong>
          <small>{row.tags.artist || "Unknown artist"}{row.tags.album ? " · " + row.tags.album : ""}</small>
        </span>
        <span class="lists">{row.lists.join(", ")}</span>
        <small>{formatTime(row.tags.seconds * 1000)}</small>
        <small>{row.ambiguous ? "Multiple matches" : "No confirmed match"}</small>
      </div>
    {/each}
  {:else if !error}<p>Loading files…</p>{/if}
</section>

{#if editing}
  <dialog class="glass-overlay editor" bind:this={dialog} aria-label="Edit tags"
    oncancel={e => { if (busy) e.preventDefault(); }} onclose={() => { editing = null; }}>
    <form onsubmit={save}>
      <h2>Edit tags</h2>
      <div class="cover">
        {#if cover}<img src={cover} alt="New cover" width="84" height="84"/>
        {:else}<Cover src={cover ?? editing.track.cover_url} id={editing.track.id} name={tags.title} size={84} />{/if}
        <label class="pill sm">Choose cover<input type="file" accept="image/png,image/jpeg" onchange={selectCover}/></label>
        {#if cover || (cover === null && editing.track.cover_url)}
          <button type="button" class="pill sm" onclick={() => cover = ""}>Remove</button>
        {/if}
      </div>
      <label>Title<input required maxlength="400" bind:value={tags.title}/></label>
      <label>Artist<input maxlength="400" bind:value={tags.artist}/></label>
      <label>Album<input maxlength="400" bind:value={tags.album}/></label>
      <div class="fields">
        <label>Genre<input maxlength="400" bind:value={tags.genre}/></label>
        <label>Year<input type="number" min="1" max="9999" bind:value={tags.year}/></label>
        <label>Track no.<input type="number" min="1" max="9999" bind:value={tags.number}/></label>
      </div>
      {#if error}<p role="alert">{error}</p>{/if}
      <div class="top">
        <button type="button" class="pill" disabled={busy} onclick={() => dialog.close()}>Cancel</button>
        <button class="pill accent" disabled={busy || !tags.title?.trim()}>Save tags</button>
      </div>
    </form>
  </dialog>
{/if}

<style>
  .local { font-size:var(--t-13); }
  .top, .line, .notice, .cover { display:flex; align-items:center; gap:var(--s3); }
  .notice,.top { justify-content:space-between; flex-wrap:wrap; }
  .notice { margin:var(--s3) 0; color:var(--fg-1); }
  .page-head { padding-bottom:var(--s2); }
  p, small, .lists { color:var(--fg-2); line-height:1.55; }
  p { margin:var(--s2) 0; max-width:76ch; }
  [role="alert"] { color:var(--danger); white-space:pre-line; }
  [role="status"],.current strong { color:var(--accent); }
  h2 { font-size:var(--t-16); margin:0; }
  .tools,.local > h2 { margin:var(--s7) 0 var(--s3); }
  .line { padding:var(--s2); border-bottom:1px solid var(--line); }
  .line:hover { background:var(--hover); border-radius:var(--r2); }
  .play, .copy, .lists { flex:1; min-width:0; }
  .play { display:flex; text-align:left; align-items:center; gap:var(--s3); }
  .copy > * { display:block; white-space:nowrap; text-overflow:ellipsis; overflow:hidden; }
  .lists { flex:0.65; overflow-wrap:anywhere; }
  small,.lists { font-size:var(--t-12); }
  strong { font-weight:var(--w-med); }
  .artwork { position:relative; }
  .go { display:none; position:absolute; inset:0; place-items:center; color:white; background:#0008; }
  .play:enabled:hover .go { display:grid; }
  .editor { margin:auto; width:min(440px,90vw); padding:var(--s6); border:1px solid var(--line-2); border-radius:var(--r4); color:var(--fg); }
  .editor::backdrop { background:#0008; }
  form,label:not(.pill) { display:grid; gap:var(--s2); font-size:var(--t-12); min-width:0; }
  form { gap:var(--s3); }
  .cover img { object-fit:cover; border-radius:var(--r2); }
  .fields { display:grid; grid-template-columns:2fr 1fr 1fr; gap:var(--s3); }
  input { min-width:0; padding:var(--s2); color:var(--fg); background:var(--hover-2); border:1px solid var(--line-2); border-radius:var(--r2); }
  .cover label { position:relative; cursor:pointer; }
  input[type=file] { position:absolute; inset:0; width:100%; opacity:0; cursor:pointer; }
  .cover label:focus-within { outline:2px solid var(--accent); }
</style>
