<script>
  import { untrack } from "svelte";
  import { connectStatus, deviceKind, mergeConnectDevices, remotePlaybackInfo, reportedOutput } from "../lib/connect-devices.js";
  import { personalApi, personalDevicesActive } from "../lib/personal.svelte.js";
  import { soloist } from "../lib/soloist.svelte.js";
  import { api, appSettings, playback, session } from "../lib/state.svelte.js";
  import { frame } from "../lib/window-frame.svelte.js";
  import Icon from "./Icon.svelte";
  import Menu, { placeAnchoredPopover } from "./Menu.svelte";

  let { remoteInfo = $bindable(null) } = $props();

  let placement = $state.raw(null);
  let button = $state(null);
  let discovery = $state.raw(null);
  let reported = $state.raw(undefined);
  let loading = $state("");
  let error = $state("");
  let readError = $state("");
  let transferring = $state("");
  let generation = 0;
  let recheck = false;

  const open = $derived(!!placement);
  const active = $derived(personalDevicesActive());
  const devices = $derived(discovery?.devices ?? []);
  const remote = $derived(playback.output_device_id);
  const localPlaying = $derived(!remote && playback.playing && !playback.buffering);
  const soloistActive = $derived(appSettings.playback_backend === "soloist" && soloist.status?.is_active === true);
  const output = $derived(connectStatus(reported, playback));

  $effect(() => {
    remoteInfo = remotePlaybackInfo(reported, playback);
  });
  $effect(() => () => { remoteInfo = null; });

  function deviceLabel(key, kind = "") {
    if (output.active === output.target) return kind;
    if (key === output.active) return "Active";
    return key === output.target ? "Play here" : kind;
  }

  $effect(() => {
    session.accountEpoch;
    active;
    untrack(dismiss);
    discovery = null;
    reported = undefined;
  });

  $effect(() => {
    if (localPlaying) reported = null;
  });

  // Only opening the picker or pressing Refresh searches the LAN. Outside
  // the picker, refresh the tooltip on focus and Soloist ownership changes.
  const refreshCloud = () => refresh(true);
  function checkOutput() {
    // A LAN scan can outlast a transfer. Keep its receivers and read the
    // active device again once, even if several events arrived meanwhile.
    if (loading) recheck = true;
    else refreshCloud();
  }
  $effect(() => {
    if (!active || !frame.visible) return;
    if (soloistActive) reported = null;
    untrack(checkOutput);
    window.addEventListener("focus", checkOutput);
    return () => window.removeEventListener("focus", checkOutput);
  });
  $effect(() => {
    // Refresh device kind/icon whenever the backend auto-follows another device.
    void remote;
    if (!active || !frame.visible || transferring) return;
    untrack(checkOutput);
  });
  $effect(() => {
    if (!open || !active || !frame.visible) return;
    const timer = setInterval(refreshCloud, 5000);
    return () => clearInterval(timer);
  });

  async function refresh(cloudOnly = false) {
    if (!active || !frame.visible || transferring || (cloudOnly ? loading : !open)) return;
    const current = ++generation;
    recheck = false;
    loading = cloudOnly ? "cloud" : "full";
    if (!cloudOnly) error = readError = "";
    try {
      const result = await personalApi.devices(cloudOnly);
      if (current !== generation) return;
      discovery = mergeConnectDevices(result, cloudOnly ? discovery : null);
      if (!recheck) reported = reportedOutput(result, localPlaying && appSettings.playback_backend === "builtin");
      readError = "";
    } catch (reason) {
      if (current === generation && open) readError = String(reason);
    } finally {
      if (current === generation) {
        loading = "";
        if (recheck) refreshCloud();
      }
    }
  }

  export function openPicker() {
    if (button) toggle();
  }

  function toggle() {
    if (open) return dismiss();
    placement = placeAnchoredPopover(button.getBoundingClientRect(), 320, { width: 280 });
    refresh();
  }

  function dismiss() {
    placement = null;
    generation++;
    loading = "";
    if (transferring) reported = undefined;
    transferring = "";
    if (recheck) refreshCloud();
  }

  async function select(device = null) {
    if ((device && (!device.id || device.is_restricted)) || transferring) return;
    const current = ++generation;
    loading = "";
    transferring = device?.id ?? "local";
    error = readError = "";
    try {
      await api.selectOutput(device?.id ?? null);
      if (current !== generation) return;
      reported = undefined;
      transferring = "";
      await refreshCloud();
    } catch (reason) {
      if (current === generation) {
        error = String(reason);
        transferring = "";
      }
    }
  }

  const kind = deviceKind;
</script>

{#snippet row(device, glyph, label, selected, busy, unusable, title, onclick)}
  <button
    class="menu-item device-row"
    class:selected
    role="menuitemradio"
    aria-checked={selected}
    aria-busy={busy}
    disabled={unusable || !!transferring}
    {title}
    {onclick}
  >
    <Icon name={glyph} size={16} />
    <span class="device-name">{device}</span>
    <span class="device-kind">{busy ? "Connecting…" : label}</span>
    <span class="device-state">{#if selected}<Icon name="check" size={14} />{/if}</span>
  </button>
{/snippet}

{#if active || remote}
  <button
    class="btn-round device-btn"
    class:on={!!output.active}
    bind:this={button}
    title={output.title}
    aria-label="Spotify Connect devices"
    aria-haspopup="menu"
    aria-expanded={open}
    onclick={toggle}
  >
    <Icon name="devices" size={18} />
  </button>
  {#if open}
    <Menu anchor={button} {placement} label="Spotify Connect devices" class="device-menu" onclose={dismiss}>
      {#snippet children()}
        <div class="device-list" style:max-height="{placement.maxH}px">
          <div class="device-head">
            <span class="device-title" title="Spotify devices play the original audio: speed and song edits apply only on this computer.">Devices</span>
            <button
              class="btn-round device-refresh"
              class:spinning={loading === "full"}
              title="Refresh devices"
              aria-label="Refresh devices"
              disabled={loading === "full" || !!transferring || !active}
              onclick={() => refresh()}
            >
              <Icon name="refresh" size={15} />
            </button>
          </div>
          {@render row(
            "This computer", "computer", deviceLabel(null), !output.active, transferring === "local", false,
            remote
              ? (appSettings.playback_backend === "soloist" ? "Switch playback to this computer" : "Bring playback back here, paused")
              : "Play on this computer",
            () => select(),
          )}
          {#if devices.length}
            <div class="menu-sep" role="separator"></div>
          {/if}
          {#each devices as device (device.id || device)}
            {@const [glyph, label] = kind(device.type)}
            {@const key = device.id || device}
            {@render row(
              device.name, glyph, deviceLabel(key, label), output.active === key, transferring === key,
              !active || !device.id || device.is_restricted,
              device.is_restricted || !device.id ? `${device.name} can't be controlled` : `Play on ${device.name}`,
              () => select(device),
            )}
          {/each}
          {#if !devices.length && !error && !readError}
            <p class="device-note">{loading ? "Looking for devices…" : "No other devices found"}</p>
          {/if}
          {#if discovery?.discoveryError}
            <p class="device-error" role="alert" title={discovery.discoveryError}>Local discovery: {discovery.discoveryError}</p>
          {/if}
          {#if error || readError || (remote && playback.error)}
            <p class="device-error" role="alert" title={error || readError || playback.error}>{error || readError || playback.error}</p>
          {/if}
        </div>
      {/snippet}
    </Menu>
  {/if}
{/if}

<style>
  /* Playing elsewhere should be immediately unmistakable, matching Spotify Connect. */
  .device-btn { position: relative; }
  .device-btn.on, .device-btn.on:hover:not(:disabled) {
    color: #1ed760;
    background: rgb(30 215 96 / 0.16);
  }
  .device-btn.on:hover:not(:disabled), .device-btn.on[aria-expanded="true"] {
    background: rgb(30 215 96 / 0.24);
  }
  .device-btn.on::after {
    content: ""; position: absolute; bottom: 2px; left: 50%; margin-left: -2px;
    width: 4px; height: 4px; border-radius: 50%; background: #1ed760;
  }

  /* A device list, not a form: a caps label with its one action, then the
     rows — this computer first, the account's other devices under a
     hairline. A row is the menu's item with a device glyph in the leading
     column, the name, and the kind in quiet small type at the end. */
  :global(.menu.device-menu) { width: 280px; }
  .device-list { overflow-y: auto; overscroll-behavior: contain; }
  .device-head {
    display: flex; align-items: center; justify-content: space-between;
    height: 32px; padding: 0 0 0 var(--s3); margin-bottom: 2px;
  }
  .device-title {
    font-family: var(--font-small); font-size: var(--t-caps); font-weight: var(--w-semi);
    letter-spacing: var(--track-caps); text-transform: uppercase; color: var(--label);
    cursor: default;
  }
  .device-refresh { width: 28px; height: 28px; }
  .device-refresh:disabled { opacity: 1; color: var(--fg-3); }
  /* Turns only while a lookup is in flight, so it costs nothing at rest. */
  .device-refresh.spinning :global(.icon) { animation: device-spin 0.9s linear infinite; }
  @keyframes device-spin { to { transform: rotate(360deg); } }

  .device-row { height: 36px; }
  .device-name { min-width: 0; overflow: hidden; text-overflow: ellipsis; }
  .device-kind {
    flex: none; margin-left: auto; color: var(--fg-3);
    font-family: var(--font-small); font-size: var(--t-11);
  }
  .device-state { display: grid; place-items: center; width: 14px; flex: none; margin-left: calc(var(--s2) - var(--s3)); color: var(--accent); }
  /* Where Spotifine plays now is foam, glyph and name, with a check at the
     end: the one row that says "here". */
  .device-row.selected { color: var(--accent); }
  .device-row.selected > :global(.icon:first-child) { color: var(--accent); }
  .device-row:disabled:not([aria-busy="true"]) { opacity: 0.45; }
  .device-row[aria-busy="true"] { opacity: 1; }
  .device-row[aria-busy="true"] .device-kind { color: var(--fg-2); }

  .device-note {
    margin: 0; padding: var(--s2) var(--s3) var(--s1) calc(var(--s3) + 16px + var(--s3));
    color: var(--fg-3); font-family: var(--font-small); font-size: var(--t-11);
  }
  /* One line; the whole text is on the tooltip. */
  .device-error {
    margin: var(--s1) 0 var(--s1); padding: 0 var(--s3);
    color: var(--love); font-family: var(--font-small); font-size: var(--t-11); line-height: 1.4;
    overflow: hidden; text-overflow: ellipsis; white-space: nowrap;
  }
</style>
