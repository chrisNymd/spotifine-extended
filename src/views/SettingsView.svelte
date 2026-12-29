<script>
  import { tick, untrack } from "svelte";
  import {
    playback,
    route,
    navigate,
    session,
    ui,
    cacheStats,
    refreshCacheStats,
    clearCache,
    api,
    appSettings,
    settingsState,
    openAuthUrl,
    isLoggedOut,
    presentation,
  } from "../lib/state.svelte.js";
  import Icon from "../components/Icon.svelte";
  import Menu from "../components/Menu.svelte";
  import Cover from "../components/Cover.svelte";
  import { openUrl } from "@tauri-apps/plugin-opener";
  import { avatar, loadAvatar } from "../lib/avatar.svelte.js";
  import { writeClipboard } from "../lib/spotify-link.js";
  import ConfirmDialog from "../components/ConfirmDialog.svelte";
  import Select from "../components/Select.svelte";
  import { TIMER_DISPLAY } from "../lib/sleep-timer.js";
  import { timer, setTimerDisplay } from "../lib/sleep-timer.svelte.js";
  import Slider from "../components/Slider.svelte";
  import { formatBytes } from "../lib/time.js";
  import { frame, os } from "../lib/window-frame.svelte.js";
  import UpdateControl from "../components/UpdateControl.svelte";
  import {
    personal, personalConnected, personalDevicesAuthorized, configurePersonal,
    authorizePersonal, disconnectPersonal,
  } from "../lib/personal.svelte.js";
  import {
    soloist, SOLOIST_QUALITIES, setPlaybackBackend, saveSoloistApiKey, clearSoloistApiKey,
    installOrUpdateSoloist, resetSoloistSession, soloistRepairMessage, consumeBannerSoloistSwitch,
  } from "../lib/soloist.svelte.js";
  import { pins, saveSpotifyOrder } from "../lib/pins.svelte.js";

  const REDIRECT_URI = "http://127.0.0.1:5589/personal-api/callback";
  const DASHBOARD = "https://developer.spotify.com/dashboard";
  const SOLOIST_DOCS = "https://developer.spotify.com/documentation/soloist";
  const GUIDE = "https://github.com/chrisNymd/spotifine-extended#likes-follows-and-devices";
  const REPO_URL = "https://github.com/chrisNymd/spotifine-extended";
  const AUTHOR_URL = "https://github.com/chrisNymd";
  const ORIGINAL_REPO_URL = "https://github.com/EduardR02/spotifine";

  const BACKENDS = [
    { value: "soloist", label: "Spotify Soloist (Lossless)" },
    { value: "builtin", label: "Built-in (320 kbps)" },
  ];

  const sections = [
    { id: null, label: "General", icon: "settings" },
    { id: "playback", label: "Playback", icon: "speaker" },
    { id: "connections", label: "Connections", icon: "devices" },
    { id: "appearance", label: "Appearance", icon: "panel" },
    { id: "library", label: "Library & cache", icon: "library" },
    { id: "diagnostics", label: "Diagnostics", icon: "waveform" },
    { id: "about", label: "About", icon: "credits" },
  ];
  // Links from DJ and the playback banner target the engine controls directly.
  const sectionId = $derived(route.id === "playback-engine" ? "playback" : route.id);
  const section = $derived(sections.find(item => item.id === sectionId) ?? sections[0]);
  const narrow = $derived((ui.paneWidth || 1200) < 820);
  let sectionButton = $state(null);
  let menuOpen = $state(false);
  function chooseSection(item) {
    menuOpen = false;
    sectionButton?.focus({ preventScroll: true });
    if (item !== section) navigate("settings", item.id);
  }
  $effect(() => {
    // Close the compact picker when history or a window resize changes the view.
    void route.id;
    void narrow;
    menuOpen = false;
  });

  let soloistKey = $state("");
  let soloistKeyVisible = $state(false);
  let soloistBusy = $state("");
  let soloistError = $state("");
  let soloistUpdateNote = $state(null);
  let soloistUpdateTimer = 0;
  let confirmRepair = $state(false);
  let repairError = $state("");
  let backendSwitching = $state(false);
  let requestedBackend = $state(null);
  let backendError = $state("");
  let soloistDeviceName = $state("Spotifine");
  let playbackEngineSection = $state(null);
  let soloistKeyInput = $state(null);
  let taskbarIconInput = $state(null);
  let taskbarIconBusy = $state(false);
  let taskbarIconError = $state("");
  let spotifyOrderBusy = $state(false);
  let spotifyOrderError = $state("");
  let spotifyOrderMessage = $state("");
  let memorySamples = $state([]);
  let audioDiagnostics = $state(null);
  const averageMemoryBytes = $derived(memorySamples.length
    ? memorySamples.reduce((sum, value) => sum + value.total_working_set_bytes, 0) / memorySamples.length
    : null);
  const currentMemory = $derived(memorySamples.at(-1) ?? null);
  $effect(() => {
    if (section.id !== "diagnostics" || !frame.visible) return;
    memorySamples = [];
    let active = true;
    async function sample() {
      const next = await api.getProcessMemory().catch(() => null);
      if (active && Number.isFinite(next?.total_working_set_bytes)) {
        memorySamples = [...memorySamples, next].slice(-6);
      }
    }
    void sample();
    const timer = setInterval(sample, 10_000);
    return () => { active = false; clearInterval(timer); };
  });
  $effect(() => {
    if (section.id !== "diagnostics" || !frame.visible) return;
    // Invalidate in-flight replies on every change of stream or output.
    void playback.current_uri;
    void playback.current_index;
    void playback.output_device_id;
    void playback.playing;
    void playback.buffering;
    void appSettings.playback_backend;
    void session.accountEpoch;
    audioDiagnostics = null;
    let active = true;
    let unknownRetries = 0;
    let audioDiagnosticsTimer;
    async function refresh() {
      const next = await api.getAudioDiagnostics().catch(() => null);
      if (!active) return;
      audioDiagnostics = next;
      if (next?.lossless_status === "unknown") unknownRetries += 1;
      else unknownRetries = 0;
      const delay = next?.lossless_status === "measuring" ? 2_500
        : next?.lossless_status === "unknown"
          ? (unknownRetries <= 3 ? 2_500 : unknownRetries <= 6 ? 5_000 : 15_000)
          : next?.backend === "builtin" ? 5_000 : 15_000;
      audioDiagnosticsTimer = setTimeout(refresh, delay);
    }
    audioDiagnosticsTimer = setTimeout(refresh, 200);
    return () => {
      active = false;
      clearTimeout(audioDiagnosticsTimer);
    };
  });
  $effect(() => {
    if (section.id !== "playback" || !frame.visible || !soloistActive || !!presentation.name) return;
    if (backendSwitching || !!soloistBusy || !!settingBusy) return;
    void session.accountEpoch;
    let active = true;
    let timer = 0;
    async function syncQuality() {
      await api.refreshSoloistAudioQuality().catch(() => {});
      if (!active) return;
      timer = setTimeout(syncQuality, 5_000);
    }
    void syncQuality();
    return () => {
      active = false;
      clearTimeout(timer);
    };
  });
  $effect(() => {
    if (section.id !== "diagnostics") return;
    return () => { api.resetSoloistIo().catch(() => {}); };
  });
  const losslessVerdictLabel = $derived.by(() => {
    switch (audioDiagnostics?.lossless_status) {
      case "lossless": return "Lossless";
      case "lossy": return "Lossy";
      case "paused": return "Paused";
      case "measuring": return "Checking…";
      case "idle": return "Idle";
      case "unknown": return "Unknown";
      default: return "—";
    }
  });
  const outputDeviceLabel = $derived.by(() => {
    const dev = audioDiagnostics?.output_device;
    if (!dev) return "—";
    const khz = dev.sample_rate_hz % 1000 === 0
      ? `${dev.sample_rate_hz / 1000} kHz`
      : `${(dev.sample_rate_hz / 1000).toFixed(1)} kHz`;
    return `${khz} · ${dev.sample_format}`;
  });
  $effect(() => () => clearTimeout(soloistUpdateTimer));

  async function chooseTaskbarIcon(event) {
    const input = event.currentTarget;
    const file = input.files?.[0];
    input.value = "";
    if (!file) return;
    taskbarIconBusy = true;
    taskbarIconError = "";
    try {
      if (file.size > 2 * 1024 * 1024) throw new Error("Choose an image smaller than 2 MB.");
      await api.setTaskbarIcon(Array.from(new Uint8Array(await file.arrayBuffer())));
    } catch (error) {
      taskbarIconError = String(error || "Could not change the taskbar icon.");
    } finally {
      taskbarIconBusy = false;
    }
  }

  async function resetTaskbarIcon() {
    taskbarIconBusy = true;
    taskbarIconError = "";
    try { await api.resetTaskbarIcon(); }
    catch (error) { taskbarIconError = String(error || "Could not restore the default icon."); }
    finally { taskbarIconBusy = false; }
  }

  async function reloadSpotifyOrder() {
    if (spotifyOrderBusy || !session.username) return;
    spotifyOrderBusy = true;
    spotifyOrderError = "";
    spotifyOrderMessage = "";
    try {
      const tree = await api.refreshLibraryOrder();
      const count = saveSpotifyOrder(tree, session.username);
      spotifyOrderMessage = `Loaded Spotify's order for ${count} playlists.`;
    } catch (error) {
      spotifyOrderError = String(error || "Could not load Spotify's playlist order.");
    } finally {
      spotifyOrderBusy = false;
    }
  }

  $effect(() => {
    if (route.name !== "settings" || route.id !== "playback-engine") return;
    tick().then(() => {
      if (route.id !== "playback-engine") return;
      playbackEngineSection?.scrollIntoView({ block: "nearest" });
      if (soloistNeedsSetup) soloistKeyInput?.focus();
    });
    return () => { consumeBannerSoloistSwitch(); };
  });

  $effect(() => {
    if (route.name !== "settings" || route.id !== "playback-engine" || !settingsState.loaded) return;
    const supported = soloist.status?.supported;
    if (appSettings.playback_backend === "soloist" || presentation.name || supported === false) {
      consumeBannerSoloistSwitch();
    } else if (supported === true && !backendSwitching && !soloistBusy && consumeBannerSoloistSwitch()) {
      untrack(() => switchBackend("soloist"));
    }
  });

  $effect(() => {
    if (soloistState === "ready" || soloistState === "needs_pairing") {
      soloistError = "";
    }
  });

  const currentBackend = $derived(requestedBackend ?? appSettings?.playback_backend ?? "soloist");
  const soloistActive = $derived(currentBackend === "soloist");
  $effect(() => {
    if (settingsState.loaded && !settingBusy) soloistDeviceName = appSettings?.soloist_device_name ?? "Spotifine";
  });
  const soloistState = $derived(
    soloist.status?.state === "off" && backendSwitching && requestedBackend === "soloist"
      ? (soloist.status?.has_api_key ? (soloist.status?.installed ? "starting" : "downloading") : "setup_required")
      : (soloist.status?.state ?? "off"),
  );
  const soloistNeedsSetup = $derived(soloistState === "setup_required" || soloistState === "needs_pairing");
  const soloistPending = $derived(["downloading", "starting", "updating", "needs_pairing"].includes(soloistState));

  async function switchBackend(backend) {
    if (!settingsState.loaded || backendSwitching || !!soloistBusy || backend === currentBackend) return;
    backendSwitching = true;
    requestedBackend = backend;
    backendError = "";
    soloistError = "";
    soloistUpdateNote = null;
    clearTimeout(soloistUpdateTimer);
    try {
      await setPlaybackBackend(backend);
    } catch (error) {
      backendError = String(error || "Could not switch playback engine.");
    } finally {
      requestedBackend = null;
      backendSwitching = false;
    }
  }

  async function soloistAction(kind, action, fromExclusive = false) {
    if (soloistBusy || backendSwitching) return;
    soloistBusy = kind;
    soloistError = "";
    soloistUpdateNote = null;
    clearTimeout(soloistUpdateTimer);
    try {
      const outcome = await action();
      if (kind === "update" && outcome?.message) {
        soloistUpdateNote = { message: outcome.message, fromExclusive };
        soloistUpdateTimer = setTimeout(() => { soloistUpdateNote = null; }, 5000);
      }
    } catch (error) {
      // The old daemon can return to Ready after a failed update. Keep the
      // update error beside the action without marking playback as broken.
      if (kind === "update") soloistUpdateNote = { message: String(error), error: true, fromExclusive };
      else soloistError = String(error);
    } finally {
      if (soloistBusy === kind) soloistBusy = "";
    }
  }

  function requestRepairSoloist() {
    if (soloistBusy || backendSwitching || soloistPending || !!presentation.name) return;
    repairError = "";
    confirmRepair = true;
  }

  async function confirmRepairSoloist() {
    if (!confirmRepair || soloistBusy || backendSwitching || soloistPending || !!presentation.name) return;
    soloistBusy = "repair";
    repairError = "";
    soloistError = "";
    soloistUpdateNote = null;
    clearTimeout(soloistUpdateTimer);
    try {
      await resetSoloistSession();
      confirmRepair = false;
    } catch (error) {
      repairError = String(error || "Could not reset the Spotify Soloist pairing.");
    } finally {
      if (soloistBusy === "repair") soloistBusy = "";
    }
  }

  async function submitSoloistKey() {
    const trimmed = soloistKey.trim();
    if (!trimmed) return;
    await soloistAction("key", async () => {
      await saveSoloistApiKey(trimmed);
      soloistKey = "";
      soloistKeyVisible = false;
    });
  }

  let clientId = $state("");
  let clientIdVisible = $state(false);
  const storedClientId = $derived(personal.status?.client_id ?? "");
  const clientIdDirty = $derived(clientId.trim() !== storedClientId);
  let uriCopied = $state(false);
  let uriTimer = 0;
  $effect(() => () => clearTimeout(uriTimer));
  async function copyRedirect() {
    uriCopied = await writeClipboard(REDIRECT_URI);
    clearTimeout(uriTimer);
    if (uriCopied) uriTimer = setTimeout(() => (uriCopied = false), 1400);
  }

  const compact = $derived((ui.paneWidth || 1200) < 600);
  let personalBusy = $state(false);
  let personalError = $state("");
  $effect(() => {
    const stored = personal.status?.client_id;
    if (stored !== undefined) untrack(() => { clientId = stored; });
  });
  async function personalAction(action) {
    if (personalBusy) return;
    personalBusy = true;
    personalError = "";
    try { await action(); }
    catch (error) { personalError = String(error); }
    finally { personalBusy = false; }
  }

  $effect(() => { if (!section.id) loadAvatar(session.username); });
  $effect(() => {
    if (section.id !== "connections") clientIdVisible = false;
    if (section.id !== "playback") soloistKeyVisible = false;
  });

  let clearTarget = $state(null), clearing = $state(false), clearError = $state("");
  let settingBusy = $state("");
  let crossfadeDrag = $state(null);
  const requestedSettings = $state({});
  const settingErrors = $state({});
  const crossfadeSeconds = $derived(
    Math.min(
      12,
      Math.max(
        0,
        Math.round(crossfadeDrag ?? requestedSettings.crossfadeMs ?? (appSettings?.crossfade_ms ?? 0) / 1000),
      ),
    ),
  );
  const crossfadeDisabled = $derived(!settingsState.loaded || !!settingBusy);

  const exclusiveChecked = $derived(requestedSettings.soloistExclusive ?? appSettings.soloist_exclusive_mode);
  const soloistUpdating = $derived(soloistState === "downloading" || soloistState === "updating" || soloistBusy === "update");
  const updateDisabled = $derived(soloistUpdating || !!soloistBusy || backendSwitching || !!settingBusy || !!presentation.name);
  const exclusiveBuild = $derived(
    section.id === "playback" && soloistActive && !presentation.name && soloist.status?.installed
      && !soloistUpdating
      ? soloist.status.version ?? "" : null,
  );
  let exclusiveSupport = $state("checking");
  let exclusiveRetry = $state(0);
  let exclusiveOutputs = $state(null);
  let outputsRetry = $state(0);
  let outputsError = $state(false);
  const showOutputs = $derived(os === "windows" && exclusiveSupport === "available" && exclusiveBuild !== null);
  const outputId = $derived(requestedSettings.soloistOutput ?? appSettings.soloist_exclusive_output ?? "");
  const selectedOutput = $derived(exclusiveOutputs?.find(device => outputId ? device.id === outputId : device.is_default));
  const outputMissing = $derived(!!outputId && !!exclusiveOutputs && !selectedOutput);
  const outputOptions = $derived([
    { value: "", label: "Windows default" },
    ...(outputId && !selectedOutput ? [{ value: outputId, label: outputMissing ? "Disconnected output" : "Saved output" }] : []),
    ...(exclusiveOutputs ?? []).map(device => ({
      value: device.id,
      label: device.name + (device.supports_44100 === true ? " · 44.1 kHz" : ""),
    })),
  ]);
  $effect(() => {
    void outputsRetry;
    exclusiveOutputs = null;
    outputsError = false;
    if (!showOutputs) return;
    let active = true;
    api.soloistExclusiveOutputs().then(
      devices => { if (active) exclusiveOutputs = devices; },
      () => { if (active) outputsError = true; },
    );
    return () => { active = false; };
  });
  $effect(() => {
    // Recheck after a manual update even when the version string didn't change.
    void exclusiveRetry;
    exclusiveSupport = "checking";
    if (exclusiveBuild === null) return;
    let active = true;
    api.soloistExclusiveSupported().then(
      supported => { if (active) exclusiveSupport = supported === true ? "available" : "unavailable"; },
      () => { if (active) exclusiveSupport = "error"; },
    );
    return () => { active = false; };
  });

  const CACHE_LIMITS = [
    { value: 1024, label: "1 GiB" },
    { value: 2048, label: "2 GiB" },
    { value: 4096, label: "4 GiB" },
    { value: 8192, label: "8 GiB" },
    { value: 0, label: "Unlimited" },
  ];

  const clearCopy = $derived(
    clearTarget === "audio"
      ? { title: "Clear audio cache?", message: "Playback will stop and the current queue will be cleared. Downloaded audio will be fetched again when needed." }
      : { title: "Clear cover cache?", message: "Cached artwork will be removed and downloaded again as pages are opened." },
  );

  function requestClear(kind) {
    clearTarget = kind;
    clearError = "";
  }

  async function confirmClear() {
    if (!clearTarget || clearing) return;
    clearing = true;
    clearError = "";
    try {
      await clearCache(clearTarget);
      clearTarget = null;
    } catch (error) {
      clearError = String(error || "Could not clear the cache.");
    } finally {
      clearing = false;
    }
  }

  const cacheLimitMb = $derived(appSettings?.audio_cache_limit_mb ?? 0);
  const cacheFill = $derived(
    cacheLimitMb > 0 && cacheStats.audio
      ? Math.min(1, cacheStats.audio.bytes / (cacheLimitMb * 1024 * 1024))
      : null,
  );

  async function updateSetting(key, requested, update, fallbackMessage) {
    if (!settingsState.loaded || settingBusy) return;
    settingBusy = key;
    requestedSettings[key] = requested;
    settingErrors[key] = "";
    try {
      await tick();
      await update(requested);
    } catch (error) {
      settingErrors[key] = String(error || fallbackMessage);
    } finally {
      delete requestedSettings[key];
      if (settingBusy === key) settingBusy = "";
    }
  }

  async function allowDevices() {
    await authorizePersonal(true);
    if (appSettings.devices_enabled === false) await api.setDevicesEnabled(true);
  }

  const NORMALISATION = {
    key: "normalisation",
    title: "Volume normalization",
    description: "Match loudness across tracks using Spotify's loudness tags, without compression. Briefly reconnects playback.",
    fallback: "Could not update volume normalization.",
    apply: (v) => api.setNormalisation(v),
  };
  const STARTUP = [
    {
      key: "launchAtLogin",
      field: "launch_at_login",
      title: "Launch at login",
      description: "",
      fallback: "Could not update launch at login.",
      apply: (v) => api.setLaunchAtLogin(v),
    },
    {
      key: "startMinimized",
      field: "start_minimized",
      title: "Start minimized",
      description: "",
      fallback: "Could not update start minimized.",
      apply: (v) => api.setStartMinimized(v),
    },
    ...(os === "windows" ? [{
      key: "minimizeToTray",
      field: "minimize_to_tray",
      title: "Minimize to tray",
      descId: "tray-description",
      description: "",
      fallback: "Could not update minimize to tray.",
      apply: (v) => api.setMinimizeToTray(v),
    }] : []),
  ];
  const CANVAS = [
    {
      key: "animatedCanvas",
      field: "animated_canvas",
      title: "Animated Canvas",
      description: "Show looping Canvas videos in Now Playing. Turning this on also enables Canvas on your Spotify account.",
      fallback: "Could not update animated Canvas.",
      apply: async (v) => {
        let refused = "";
        if (v) await api.enableAccountCanvas().catch((err) => { refused = String(err); });
        await api.setAnimatedCanvas(v);
        if (refused) throw `Shown here, but Spotify didn't turn Canvas on for your account: ${refused}`;
      },
    },
    {
      key: "canvasBackgroundPlayback",
      field: "canvas_background_playback",
      title: "Keep Canvas playing when unfocused",
      description: "Continue Canvas videos while the app window is in the background. Uses more power while playing.",
      fallback: "Could not update background Canvas playback.",
      apply: (v) => api.setCanvasBackgroundPlayback(v),
    },
  ];

  $effect(() => {
    if (section.id === "library") untrack(() => refreshCacheStats().catch(() => {}));
  });
</script>

{#snippet toggleRow({ key, title, description, descId = undefined, checked, fallback, apply })}
  <div class="set-row">
    <div>
      <label class="k" for={"setting-" + key}>{title}</label>
      {#if description}<div class="d" id={descId ?? key + "-description"}>{description}</div>{/if}
      {#if settingErrors[key]}<div class="inline-error" role="alert">{settingErrors[key]}</div>{/if}
    </div>
    <div class="set-ctl">
      <input
        class="set-check"
        type="checkbox"
        id={"setting-" + key}
        aria-describedby={description ? descId ?? key + "-description" : undefined}
        {checked}
        disabled={!settingsState.loaded || !!settingBusy}
        onchange={(event) => updateSetting(key, event.currentTarget.checked, apply, fallback)}
      />
    </div>
  </div>
{/snippet}

{#snippet cacheRow(kind, title, description, stats, meter = null)}
  <div class="set-row" data-cache-stat={kind}>
    <div>
      <div class="k">{title}</div>
      {#if description}<div class="d">{description}</div>{/if}
    </div>
    <div class="set-ctl">
      <span class="v" aria-live="polite">
        {#if stats}
          <span class="tnum">{stats.files}</span> files
          <span class="v-sep" aria-hidden="true"></span>
          <strong class="tnum">{formatBytes(stats.bytes)}</strong>
        {:else if cacheStats.loading}
          Measuring…
        {:else}
          Unavailable
        {/if}
      </span>
      <button class="pill warn" onclick={() => requestClear(kind)}>Clear</button>
    </div>
    {@render meter?.()}
  </div>
{/snippet}

<section class="view page settings-page" class:compact class:narrow>
  <h1 class="page-title">Settings</h1>

  <div class="settings-layout">
    {#if narrow}
      <button class="category-picker" bind:this={sectionButton}
        aria-haspopup="menu" aria-expanded={menuOpen} onclick={() => menuOpen = !menuOpen}>
        <Icon name={section.icon} size={17} />
        <span>{section.label}</span>
        <Icon name={menuOpen ? "chevron-up" : "chevron-down"} size={14} />
      </button>
      {#if menuOpen}
        <Menu anchor={sectionButton} label="Settings" onclose={() => menuOpen = false}>
          {#each sections as item (item.id)}
            <button class="menu-item" role="menuitemradio" aria-checked={item === section}
              class:done={item === section} onclick={() => chooseSection(item)}>
              <Icon name={item.icon} size={16} /><span class="menu-label">{item.label}</span>
              {#if item === section}<span class="mark"><Icon name="check" size={14} /></span>{/if}
            </button>
          {/each}
        </Menu>
      {/if}
    {:else}
      <nav class="categories" aria-label="Settings">
        {#each sections as item (item.id)}
          <button aria-current={item === section ? "page" : undefined}
            class:divider={item.id === "diagnostics"} onclick={() => chooseSection(item)}>
            <Icon name={item.icon} size={17} />
            <span>{item.label}</span>
          </button>
        {/each}
      </nav>
    {/if}

    <section class="set" aria-label={section.label}>
      {#if section.id === "playback"}
        {@render playbackSettings()}
      {:else if section.id === "connections"}
        {@render connections()}
      {:else if section.id === "appearance"}
        {@render appearance()}
      {:else if section.id === "library"}
        {@render librarySettings()}
      {:else if section.id === "diagnostics"}
        {@render diagnostics()}
      {:else if section.id === "about"}
        {@render about()}
      {:else}
        {@render general()}
      {/if}
    </section>
  </div>
</section>

{#snippet general()}
  <div class="set-group">
    <h2>Account</h2>
    {#if isLoggedOut()}
      <div class="set-row">
        <div>
          <div class="k">Not signed in</div>
          <div class="d">{playback.auth_url ? "Opens Spotify in your browser to authorise this device." : "Waiting for Spotify sign-in to be ready…"}</div>
        </div>
        <div class="set-ctl">
          <button class="pill accent" disabled={!playback.auth_url || session.authPending} onclick={openAuthUrl}>
            <Icon name="login" size={15} />{session.authPending ? "Opening…" : "Log in"}
          </button>
        </div>
      </div>
    {:else}
      <div class="set-row account-row">
        <div class="account-who">
          <Cover src={avatar.url} id={session.username || "account"} name={session.displayName || "?"} size={40} circle />
          <div>
            <div class="k">{session.displayName || "Signed in"}</div>
            <div class="d">Spotify account</div>
          </div>
        </div>
        {#if !presentation.name}
          <div class="set-ctl">
            <button class="pill" onclick={() => api.logout().catch(() => {})}><Icon name="logout" size={14} />Log out</button>
          </div>
        {/if}
      </div>
    {/if}
    {#if session.error}
      <div class="set-row">
        <div>
          <div class="k">Last session error</div>
          <div class="inline-error" role="alert">{session.error}</div>
        </div>
        <div class="set-ctl"><span class="dot warn"></span></div>
      </div>
    {/if}
    {@render toggleRow({
      key: "spotifyListening",
      title: "Listening history & personalization",
      descId: "spotify-listening-description",
      description: soloistActive
        ? "Built-in engine only — Soloist reports playback directly to Spotify."
        : "Report plays to Spotify for listening history and recommendations. Local history is unaffected.",
      checked: requestedSettings.spotifyListening ?? appSettings?.spotify_listening_enabled ?? true,
      fallback: "Could not update Spotify listening history.",
      apply: (v) => api.setSpotifyListeningEnabled(v),
    })}
  </div>

  <div class="set-group">
    <h2>Startup</h2>
    {#each STARTUP as spec (spec.key)}
      {@render toggleRow({ ...spec, checked: requestedSettings[spec.key] ?? appSettings[spec.field] ?? false })}
    {/each}
  </div>
{/snippet}

{#snippet updateNotice()}
  {#if soloistUpdateNote?.error}
    {#if soloistUpdateNote.message !== soloist.error}
      <div class="inline-error" role="alert">{soloistUpdateNote.message}</div>
    {/if}
  {:else if soloistUpdateNote}
    <div class="d soloist-note" role="status">{soloistUpdateNote.message}</div>
  {/if}
{/snippet}

{#snippet playbackSettings()}
  <div class="set-group" id="playback-engine" bind:this={playbackEngineSection}>
    <h2>Playback engine</h2>
    <div class="set-row">
      <div>
        <div class="k">Audio backend</div>
        <div class="d">
          {#if soloistActive}
            Official Spotify engine with up to Lossless audio. Volume normalization follows your Spotify app.
          {:else}
            320 kbps via librespot. Supports playback speed, song cuts/loops, and volume normalization. Switch to Soloist for Lossless audio or blocked accounts.
          {/if}
        </div>
        {#if backendError}<div class="inline-error" role="alert">{backendError}</div>{/if}
        {#if soloistActive && soloist.error}<div class="inline-error" role="alert">{soloist.error}</div>{/if}
      </div>
      <div class="set-ctl">
        <Select
          label="Playback engine"
          options={BACKENDS}
          value={currentBackend}
          disabled={!settingsState.loaded || backendSwitching || !!soloistBusy || !!presentation.name || soloist.status?.supported === false}
          onchange={switchBackend}
        />
      </div>
    </div>

    {#if soloistActive}
      <div class="set-row">
        <div>
          <div class="k">Streaming quality</div>
          <div class="d">Lossless requires a Lossless-enabled account.</div>
          {#if settingErrors.soloistAudioQuality}<div class="inline-error" role="alert">{settingErrors.soloistAudioQuality}</div>{/if}
        </div>
        <div class="set-ctl">
          <Select
            label="Streaming quality"
            options={SOLOIST_QUALITIES}
            value={requestedSettings.soloistAudioQuality ?? appSettings?.soloist_audio_quality ?? "very_high"}
            disabled={!settingsState.loaded || backendSwitching || !!soloistBusy || !!settingBusy || !!presentation.name}
            onchange={(quality) => updateSetting("soloistAudioQuality", quality, api.setSoloistAudioQuality, "Could not change streaming quality.")}
          />
        </div>
      </div>
      <div class="set-row">
        <div>
          <label class="k" for="soloist-exclusive">Exclusive audio mode</label>
          <div class="d" id="soloist-exclusive-description">
            Leave this off unless you want to reserve your DAC or speakers for Soloist.
            {#if !presentation.name}
              <div class="exclusive-hint" role="status">
                {#if soloistUpdating}
                  {soloistState === "downloading" ? "Downloading Soloist…" : soloistState === "updating" ? "Updating Soloist…" : "Checking for updates…"}
                {:else if soloist.status && !soloist.status.installed}
                  Set up Soloist below to check availability.
                {:else if exclusiveSupport === "unavailable"}
                  Requires Soloist 2.1 or later.
                  {#if soloist.status?.has_api_key}
                    <button class="inline-link" disabled={updateDisabled}
                      onclick={() => soloistAction("update", installOrUpdateSoloist, true)}>Update Soloist</button>
                  {:else}
                    Add your API key below to update Soloist.
                  {/if}
                  {#if exclusiveChecked}Turn this off to resume playback.{/if}
                {:else if exclusiveSupport === "error"}
                  Couldn’t check Soloist.
                  <button class="inline-link" onclick={() => exclusiveRetry++}>Retry</button>
                {:else if exclusiveSupport === "checking"}
                  Checking availability…
                {/if}
              </div>
            {/if}
          </div>
          {#if soloistUpdateNote?.fromExclusive}{@render updateNotice()}{/if}
          {#if settingErrors.soloistExclusive}<div class="inline-error" role="alert">{settingErrors.soloistExclusive}</div>{/if}
        </div>
        <div class="set-ctl">
          <input id="soloist-exclusive" class="set-check" type="checkbox"
            aria-describedby="soloist-exclusive-description"
            checked={exclusiveChecked}
            disabled={!settingsState.loaded || backendSwitching || !!soloistBusy || !!settingBusy || !!presentation.name
              || (!exclusiveChecked && (exclusiveSupport !== "available" || outputMissing))}
            onchange={(event) => updateSetting("soloistExclusive", event.currentTarget.checked, api.setSoloistExclusiveMode, "Could not change exclusive audio mode.")}
          />
        </div>
      </div>
      {#if showOutputs}
        <div class="set-row exclusive-output">
          <div>
            <label class="k" for="soloist-output">Exclusive output</label>
            <div class="d">
              {#if outputsError}
                Couldn’t check Windows outputs.
              {:else if !exclusiveOutputs}
                Checking Windows outputs…
              {:else if outputMissing || !selectedOutput}
                Output unavailable. Connect a device or choose another output.
              {:else}
                {#if !outputId}{selectedOutput.name} · {/if}
                {#if selectedOutput.supports_44100 === false}
                  <span class="output-warning">This device can’t play 44.1 kHz exclusively. Choose an output marked 44.1 kHz or leave exclusive mode off.</span>
                {:else if selectedOutput.supports_44100 === true}
                  Supports 44.1 kHz in exclusive mode.
                {:else}
                  Couldn’t verify exclusive 44.1 kHz support.
                {/if}
              {/if}
              {#if exclusiveOutputs || outputsError}
                <button class="inline-link" disabled={updateDisabled} onclick={() => outputsRetry++}>Refresh</button>
              {/if}
            </div>
            {#if settingErrors.soloistOutput}<div class="inline-error" role="alert">{settingErrors.soloistOutput}</div>{/if}
          </div>
          <div class="set-ctl">
            <Select id="soloist-output" label="Exclusive output" options={outputOptions} value={outputId}
              disabled={!settingsState.loaded || updateDisabled || (!exclusiveOutputs && !outputsError)}
              onchange={(id) => updateSetting("soloistOutput", id, api.setSoloistExclusiveOutput, "Could not change exclusive output.")} />
          </div>
        </div>
      {/if}
    {/if}
  </div>

  <div class="set-group">
    <h2>Player</h2>
    <div class="set-row" data-crossfade>
      <div>
        <div class="k">Crossfade</div>
        <div class="d">
          {soloistActive
            ? "Saves the duration for Soloist and syncs it with Spotify. Changes may take effect on the next track or after a restart."
            : "Smoothly blend the end of each song into the next on automatic transitions."}
        </div>
        {#if settingErrors.crossfadeMs}<div class="inline-error" role="alert">{settingErrors.crossfadeMs}</div>{/if}
      </div>
      <div class="set-ctl set-crossfade" class:disabled={crossfadeDisabled}>
        <span class="v tnum set-crossfade-value" aria-live="polite">
          <strong>{crossfadeSeconds === 0 ? "Off" : `${crossfadeSeconds} s`}</strong>
        </span>
        <Slider
          kind="vol"
          label="Crossfade duration"
          min={0}
          max={12}
          step={1}
          value={crossfadeSeconds}
          formatValue={(v) => (Math.round(v) === 0 ? "Off" : `${Math.round(v)} s`)}
          gestureKey={() => "settings-crossfade"}
          onDragStart={(v) => { if (!crossfadeDisabled) crossfadeDrag = Math.round(v); }}
          onDragChange={(v) => { if (!crossfadeDisabled) crossfadeDrag = Math.round(v); }}
          onDragCancel={() => { crossfadeDrag = null; }}
          onCommit={(v) => {
            crossfadeDrag = null;
            if (crossfadeDisabled) return;
            const seconds = Math.min(12, Math.max(0, Math.round(v)));
            updateSetting("crossfadeMs", seconds, (s) => api.setCrossfadeMs(s * 1000), "Could not update crossfade.");
          }}
        />
      </div>
    </div>
    {#if !soloistActive}
      {@render toggleRow({ ...NORMALISATION, checked: requestedSettings.normalisation ?? appSettings.normalisation ?? false })}
    {/if}
    {#if !presentation.name}
      <div class="set-row">
        <div>
          <div class="k">Sleep timer</div>
          <div class="d">Right-click empty space in the player bar to set a timer. Choose when to show its button.</div>
        </div>
        <div class="set-ctl">
          <Select label="Sleep timer button" options={TIMER_DISPLAY} value={timer.display} onchange={setTimerDisplay} />
        </div>
      </div>
    {/if}
  </div>

  {#if soloistActive}
    <div class="set-group">
      <h2>Spotify Soloist</h2>
      <div class="set-row">
        <div>
          <label class="k" for="soloist-device-name">Spotify Connect name</label>
          <div class="d">This name appears in Spotify's device list. Saving it restarts Soloist briefly.</div>
          {#if settingErrors.soloistDeviceName}<div class="inline-error" role="alert">{settingErrors.soloistDeviceName}</div>{/if}
        </div>
        <div class="set-ctl client-ctl">
          <span class="field client-field">
            <input id="soloist-device-name" type="text" maxlength="64" bind:value={soloistDeviceName} disabled={!settingsState.loaded || !!settingBusy} />
          </span>
          <button
            class="pill"
            disabled={!settingsState.loaded || !!settingBusy || !soloistDeviceName.trim() || soloistDeviceName.trim() === (appSettings?.soloist_device_name ?? "Spotifine")}
            onclick={() => updateSetting("soloistDeviceName", soloistDeviceName.trim(), api.setSoloistDeviceName, "Could not change the Spotify Connect name.")}
          >
            {settingBusy === "soloistDeviceName" ? "Saving…" : "Save name"}
          </button>
        </div>
      </div>
      {#if soloistNeedsSetup}
        <ol class="setup">
          <li>
            <span class="step">1</span>
            <span class="step-copy">
              Create a personal Soloist API key in the
              <button class="link-more inline-link" onclick={() => openUrl(DASHBOARD).catch(() => {})}>Spotify developer dashboard</button>
              (<button class="link-more inline-link" onclick={() => openUrl(SOLOIST_DOCS).catch(() => {})}>docs</button>)
              and save it below.
            </span>
          </li>
          <li>
            <span class="step">2</span>
            <span class="step-copy">
              Open the official Spotify app once and select <strong>{soloist.status?.device_name || "Spotifine"}</strong> in the Devices menu to pair.
            </span>
          </li>
        </ol>
      {/if}

      <form class="set-row client-row" onsubmit={(e) => { e.preventDefault(); submitSoloistKey(); }}>
        <label class="k" for="soloist-api-key">Soloist API key</label>
        <div class="set-ctl client-ctl">
          <span class="field client-field">
            <input
              id="soloist-api-key"
              bind:this={soloistKeyInput}
              type={soloistKeyVisible ? "text" : "password"}
              bind:value={soloistKey}
              placeholder={soloist.status?.has_api_key ? "Saved in system credential store" : "Paste your Soloist API key"}
              autocomplete="off"
              spellcheck="false"
              disabled={!!soloistBusy || backendSwitching || !!presentation.name}
            />
            {#if soloistKey.length > 0}
              <button
                type="button"
                class="field-btn"
                aria-controls="soloist-api-key"
                aria-pressed={soloistKeyVisible}
                title={soloistKeyVisible ? "Hide API key" : "Show API key"}
                aria-label={soloistKeyVisible ? "Hide API key" : "Show API key"}
                onclick={() => (soloistKeyVisible = !soloistKeyVisible)}
              >
                <Icon name={soloistKeyVisible ? "eye-off" : "eye"} size={14} />
              </button>
            {/if}
          </span>
          <button type="submit" class="pill accent" disabled={!!soloistBusy || backendSwitching || !soloistKey.trim() || !!presentation.name}>
            {soloistBusy === "key" ? "Saving…" : "Save"}
          </button>
          {#if soloist.status?.has_api_key}
            <button type="button" class="pill" disabled={!!soloistBusy || backendSwitching || !!presentation.name} onclick={() => soloistAction("clear", clearSoloistApiKey)}>Remove</button>
          {/if}
        </div>
      </form>

      <div class="set-row">
        <div>
          <div
            class="v status"
            class:ok={soloistState === "ready"}
            class:pending={soloistPending}
            class:bad={soloistState === "error" || !!soloist.error}
          >
            <span class="status-dot"></span>
            <span class="k status-text">
              {#if soloistState === "ready"}Ready · Paired as {soloist.status?.device_name || "Spotifine"}
              {:else if soloistState === "needs_pairing"}Waiting to pair — select "{soloist.status?.device_name || "Spotifine"}" in Spotify's Devices menu
              {:else if soloistState === "downloading"}Downloading Spotify Soloist…
              {:else if soloistState === "updating"}Updating Spotify Soloist…
              {:else if soloistState === "starting"}Starting Spotify Soloist…
              {:else if soloistState === "setup_required"}API key required
              {:else if soloistState === "error"}Could not start Spotify Soloist
              {:else}Standby{/if}
              {#if soloist.status?.version}<span class="soloist-version"> · {soloist.status.version}</span>{/if}
            </span>
          </div>
          {#if !soloistUpdateNote?.fromExclusive}{@render updateNotice()}{/if}
          {#if soloistError && soloistError !== soloist.error}
            <div class="inline-error" role="alert">{soloistError}</div>
          {/if}
        </div>
        <div class="set-ctl">
          {#if soloist.status?.logged_in}
            <button class="pill" disabled={!!soloistBusy || backendSwitching || soloistPending || !!presentation.name} onclick={requestRepairSoloist}>
              {soloistBusy === "repair" ? "Resetting…" : "Re-pair"}
            </button>
          {/if}
          {#if soloist.status?.has_api_key}
            <button class="pill" disabled={updateDisabled} onclick={() => soloistAction("update", installOrUpdateSoloist)}>
              {#if soloistBusy === "update"}Checking…
              {:else if soloist.status?.installed}Check for updates
              {:else}Download now{/if}
            </button>
          {/if}
        </div>
      </div>
    </div>
  {/if}
{/snippet}

{#snippet connections()}
  <div class="set-group">
    <h2>Likes, follows &amp; devices</h2>
    <p class="set-intro">
      Connect your own free Spotify developer app to like songs, follow artists, and play on other devices.
      <button class="link-more inline-link" onclick={() => openUrl(GUIDE).catch(() => {})}>Setup guide</button>
    </p>
    {#if !personalConnected()}
      <ol class="setup">
        <li>
          <span class="step">1</span>
          <span class="step-copy">Create an app in the <button class="link-more inline-link" onclick={() => openUrl(DASHBOARD).catch(() => {})}>Spotify developer dashboard</button>.</span>
        </li>
        <li>
          <span class="step">2</span>
          <span class="step-copy">
            Add this redirect URI
            <span class="uri-chip">
              <code>{REDIRECT_URI}</code>
              <button class="btn-round uri-copy" class:on={uriCopied} title={uriCopied ? "Copied" : "Copy redirect URI"} aria-label="Copy redirect URI" onclick={copyRedirect}>
                <Icon name={uriCopied ? "check" : "copy"} size={13} />
              </button>
            </span>
            and tick <strong>Web API</strong>.
          </span>
        </li>
        <li>
          <span class="step">3</span>
          <span class="step-copy">Paste its Client ID here, save, then choose <strong>Connect</strong>.</span>
        </li>
      </ol>
    {/if}
    <form class="set-row client-row" onsubmit={(e) => { e.preventDefault(); if (clientIdDirty) personalAction(() => configurePersonal(clientId)); }}>
      <label class="k" for="spotify-client-id">Client ID</label>
      <div class="set-ctl client-ctl">
        <span class="field client-field">
          <input id="spotify-client-id" type={clientIdVisible ? "text" : "password"} bind:value={clientId} placeholder="32 characters from your app" autocomplete="off" spellcheck="false" />
          <button type="button" class="field-btn" aria-controls="spotify-client-id" aria-pressed={clientIdVisible}
            title={clientIdVisible ? "Hide Client ID" : "Show Client ID"} aria-label={clientIdVisible ? "Hide Client ID" : "Show Client ID"}
            onclick={() => (clientIdVisible = !clientIdVisible)}>
            <Icon name={clientIdVisible ? "eye-off" : "eye"} size={14} />
          </button>
        </span>
        <button type="submit" class="pill accent" disabled={personalBusy || !clientIdDirty}>Save</button>
      </div>
    </form>
    <div class="set-row">
      <div>
        <div class="v status" class:ok={personalConnected()} class:bad={!!(personalError || personal.error)}>
          <span class="status-dot"></span>
          <span class="k status-text">
            {#if personalConnected()}{session.displayName ? `Connected as ${session.displayName}` : "Connected"}
            {:else if personal.status?.connected}Connected to a different Spotify account
            {:else if personal.status?.authorization_pending}Waiting for Spotify in your browser…
            {:else if personal.loading && !personal.status}Checking…
            {:else}Not connected{/if}
          </span>
        </div>
        {#if personalError || personal.error}<div class="inline-error" role="alert">{personalError || personal.error}</div>{/if}
      </div>
      <div class="set-ctl">
        {#if personal.status?.connected}
          <button class="pill" disabled={personalBusy} onclick={() => personalAction(disconnectPersonal)}>Disconnect</button>
        {:else}
          <button class="pill accent" disabled={personalBusy || !storedClientId || personal.status?.authorization_pending} onclick={() => personalAction(() => authorizePersonal(false))}>Connect</button>
        {/if}
      </div>
    </div>
    {#if personalConnected()}
      <div class="set-row">
        <div>
          <div class="k">Device access</div>
          <div class="d">
            Play on phones, speakers, or other Spotify apps from the player bar.
            {#if personalDevicesAuthorized()}Turning this off stops device checks without revoking access.{/if}
          </div>
          {#if settingErrors.devices}<div class="inline-error" role="alert">{settingErrors.devices}</div>{/if}
        </div>
        <div class="set-ctl">
          {#if personalDevicesAuthorized()}
            <input
              class="set-check"
              type="checkbox"
              aria-label="Device access"
              checked={requestedSettings.devices ?? appSettings?.devices_enabled ?? true}
              disabled={!settingsState.loaded || !!settingBusy}
              onchange={(e) => updateSetting("devices", e.currentTarget.checked, api.setDevicesEnabled, "Could not update device access.")}
            />
          {:else}
            <button class="pill accent" disabled={personalBusy || personal.status?.authorization_pending} onclick={() => personalAction(allowDevices)}>Allow</button>
          {/if}
        </div>
      </div>
    {/if}
  </div>
{/snippet}

{#snippet appearance()}
  <div class="set-group">
    <h2>Canvas</h2>
    {#each CANVAS as spec (spec.key)}
      {@render toggleRow({ ...spec, checked: requestedSettings[spec.key] ?? appSettings[spec.field] ?? false })}
    {/each}
  </div>

  {#if os === "windows"}
    <div class="set-group">
      <h2>Windows</h2>
      <div class="set-row">
        <div>
          <div class="k">Windows taskbar icon</div>
          <div class="d">Choose a PNG, ICO, JPEG, or WebP image. It is resized for the running app and saved on this device.</div>
          {#if taskbarIconError}<div class="inline-error" role="alert">{taskbarIconError}</div>{/if}
        </div>
        <div class="set-ctl">
          <input class="sr-only" bind:this={taskbarIconInput} type="file" accept=".ico,.png,.jpg,.jpeg,.webp,image/x-icon,image/png,image/jpeg,image/webp" onchange={chooseTaskbarIcon} />
          <button class="pill" disabled={taskbarIconBusy || !settingsState.loaded} onclick={() => taskbarIconInput?.click()}>
            {taskbarIconBusy ? "Applying…" : appSettings.taskbar_icon_custom ? "Change icon" : "Choose icon"}
          </button>
          {#if appSettings.taskbar_icon_custom}
            <button class="pill" disabled={taskbarIconBusy} onclick={resetTaskbarIcon}>Default</button>
          {/if}
        </div>
      </div>
    </div>
  {/if}
{/snippet}

{#snippet librarySettings()}
  <div class="set-group">
    <h2>Playlist order</h2>
    <div class="set-row">
      <div>
        <div class="k">Spotify library order</div>
        <div class="d">Use the playlist and folder order from Spotify in Spotifine Extended. It loads automatically once and stays saved on this device.</div>
        {#if spotifyOrderError}<div class="inline-error" role="alert">{spotifyOrderError}</div>{/if}
        {#if spotifyOrderMessage}<div class="d" role="status">{spotifyOrderMessage}</div>{/if}
      </div>
      <div class="set-ctl">
        <button class="pill" disabled={spotifyOrderBusy || !session.username || !!presentation.name} onclick={reloadSpotifyOrder}>
          {spotifyOrderBusy ? "Loading…" : pins.spotifyOrderImported ? "Reload from Spotify" : "Load from Spotify"}
        </button>
      </div>
    </div>
  </div>

  {#if !presentation.name}
    <div class="set-group">
      <h2>Local files</h2>
      {@render toggleRow({
        key: "localFiles",
        title: "Show Local files",
        description: "Show Local files in the sidebar to import, tag, and play MP3 or FLAC files on this computer.",
        checked: requestedSettings.localFiles ?? appSettings?.local_files_enabled ?? false,
        fallback: "Could not update Local files visibility.",
        apply: (v) => api.setLocalFilesEnabled(v),
      })}
    </div>
  {/if}

  <div class="set-group" data-cache-stats>
    <h2>Storage</h2>
    {#snippet audioMeter()}
      {#if cacheFill !== null}
        <div class="set-meter" style:--p={cacheFill}>
          <span class="set-meter-rail"><span class="set-meter-fill"></span></span>
          <span class="set-meter-note">
            <span class="tnum">{Math.round(cacheFill * 100)}%</span> of the
            {CACHE_LIMITS.find((o) => o.value === cacheLimitMb)?.label ?? ""} limit
          </span>
        </div>
      {/if}
    {/snippet}
    {@render cacheRow("audio", "Audio cache", "", cacheStats.audio, audioMeter)}
    <div class="set-row" data-cache-limit>
      <div>
        <div class="k">Audio cache limit</div>
        <div class="d">Shared by Built-in and Soloist. Older cached audio is removed automatically.</div>
        {#if settingErrors.audioCacheLimit}<div class="inline-error" role="alert">{settingErrors.audioCacheLimit}</div>{/if}
      </div>
      <div class="set-ctl">
        <Select
          label="Audio cache limit"
          options={CACHE_LIMITS}
          value={requestedSettings.audioCacheLimit ?? cacheLimitMb}
          disabled={!settingsState.loaded || !!settingBusy}
          onchange={(mb) => Number.isFinite(mb) && updateSetting("audioCacheLimit", mb, api.setAudioCacheLimit, "Could not save the cache limit.")}
        />
      </div>
    </div>
    {@render cacheRow("covers", "Cover cache", "", cacheStats.covers)}
    <div class="set-row">
      <div>
        <div class="k">Cache activity</div>
        <div class="d">{cacheStats.error ?? "Artwork is cached as you browse."}</div>
      </div>
      <div class="set-ctl">
        <button class="pill" onclick={() => refreshCacheStats().catch(() => {})} disabled={cacheStats.loading}>
          {cacheStats.loading ? "Measuring…" : "Refresh"}
        </button>
      </div>
    </div>
  </div>
{/snippet}

{#snippet diagnostics()}
  <div class="set-group">
    <h2>Audio quality &amp; data</h2>
    <div class="set-row">
      <div>
        <div class="k">Lossless stream check</div>
        {#if audioDiagnostics?.lossless_detail}
          <div class="d">{audioDiagnostics.lossless_detail}</div>
        {/if}
      </div>
      <div class="set-ctl"><strong class="tnum" class:lossless-ok={audioDiagnostics?.lossless_status === "lossless"} class:lossless-warn={audioDiagnostics?.lossless_status === "lossy"}>{losslessVerdictLabel}</strong></div>
    </div>
    <div class="set-row">
      <div>
        <div class="k">{audioDiagnostics?.backend === "builtin" ? "Decoder format" : "Spotify playback quality"}</div>
      </div>
      <div class="set-ctl"><strong class="tnum">{audioDiagnostics?.quality ?? "—"}</strong></div>
    </div>
    {#if audioDiagnostics?.backend !== "remote"}
      <div class="set-row">
        <div>
          <div class="k">Default output format</div>
          <div class="d">{audioDiagnostics?.output_device?.device_name ?? "Default system audio device."}</div>
          <div class="d">
            {#if soloistActive && appSettings.soloist_exclusive_mode}
              Exclusive access requested. This is the system mixer's default format. Soloist's actual output format is unconfirmed.
            {:else}
              The system mixer can resample both lossless and lossy streams.
            {/if}
          </div>
        </div>
        <div class="set-ctl"><strong class="tnum">{outputDeviceLabel}</strong></div>
      </div>
      <div class="set-row">
        <div>
          <div class="k">{soloistActive ? "Soloist process I/O" : "Audio data received"}</div>
          <div class="d">{soloistActive ? "Reads and writes since opening Diagnostics, including cache and control traffic." : "Audio payload received by the built-in engine since app launch, including playback and waveform downloads."}</div>
        </div>
        <div class="set-ctl"><strong class="tnum">{audioDiagnostics?.data_bytes == null ? "—" : formatBytes(audioDiagnostics.data_bytes)}</strong></div>
      </div>
    {/if}
  </div>
  <div class="set-group">
    <h2>Memory</h2>
    <div class="set-row">
      <div>
        <div class="k">Memory use</div>
      </div>
      <div class="set-ctl memory-values">
        <span><strong class="tnum">{currentMemory ? formatBytes(currentMemory.total_working_set_bytes) : "—"}</strong><small>Current total</small></span>
        <span><strong class="tnum">{averageMemoryBytes == null ? "—" : formatBytes(averageMemoryBytes)}</strong><small>Recent average</small></span>
      </div>
    </div>
    <div class="set-row memory-breakdown">
      <div>
        <div class="k">WebView2</div>
        <div class="d">Browser, renderer, GPU, and other WebView2 processes.</div>
      </div>
      <div class="set-ctl"><strong class="tnum">{currentMemory ? formatBytes(currentMemory.webview2_working_set_bytes) : "—"}</strong></div>
    </div>
    <div class="set-row memory-breakdown">
      <div>
        <div class="k">Spotifine Extended and playback helpers</div>
        <div class="d">{currentMemory ? `${currentMemory.process_count} related processes` : "Includes the main process and playback engine."}</div>
      </div>
      <div class="set-ctl"><strong class="tnum">{currentMemory ? formatBytes(currentMemory.main_working_set_bytes + currentMemory.helper_working_set_bytes) : "—"}</strong></div>
    </div>
    {#if soloistActive || (currentMemory?.soloist_working_set_bytes ?? 0) > 0}
      <div class="set-row memory-breakdown">
        <div>
          <div class="k">Spotify Soloist</div>
          <div class="d"><code>soloist.exe</code> playback process.</div>
        </div>
        <div class="set-ctl"><strong class="tnum">{currentMemory ? formatBytes(currentMemory.soloist_working_set_bytes ?? 0) : "—"}</strong></div>
      </div>
    {/if}
  </div>

  {#if playback.error && playback.error !== session.error}
    <div class="set-group">
      <h2>Engine</h2>
      <div class="set-row engine-error-row">
        <div>
          <div class="k">Last engine error</div>
          <div class="inline-error" role="alert">{playback.error}</div>
        </div>
      </div>
    </div>
  {/if}

  {#if !presentation.name}
    <div class="set-ctl">
      <button class="pill" onclick={() => navigate("setup")}>
        <Icon name="credits" size={14} />Setup guide
      </button>
    </div>
  {/if}
{/snippet}

{#snippet about()}
  <div class="set-group"><h2>Updates</h2><UpdateControl /></div>
  <div class="set-group">
    <h2>About</h2>
    <div class="set-row">
      <div>
        <div class="k">Spotifine Extended</div>
        <div class="d">
          Extended edition by
          <button class="link-more inline-link" onclick={() => openUrl(AUTHOR_URL).catch(() => {})}>https://github.com/chrisNymd</button>
          ·
          <button class="link-more inline-link" onclick={() => openUrl(REPO_URL).catch(() => {})}>GitHub</button>
        </div>
      </div>
      <div class="set-ctl">
        <button class="pill" onclick={() => openUrl(REPO_URL).catch(() => {})}>GitHub</button>
      </div>
    </div>
    <div class="set-row">
      <div>
        <div class="k">Original Spotifine</div>
        <div class="d">
          Based on Spotifine by
          <button class="link-more inline-link" onclick={() => openUrl(ORIGINAL_REPO_URL).catch(() => {})}>https://github.com/EduardR02/spotifine</button>
        </div>
      </div>
      <div class="set-ctl">
        <button class="pill" onclick={() => openUrl(ORIGINAL_REPO_URL).catch(() => {})}>Original repo</button>
      </div>
    </div>
  </div>
{/snippet}

{#if clearTarget}
  <ConfirmDialog
    open
    title={clearCopy.title}
    message={clearCopy.message}
    confirmLabel="Clear cache"
    busyLabel="Clearing…"
    busy={clearing}
    error={clearError}
    onConfirm={confirmClear}
    onCancel={() => { clearTarget = null; clearError = ""; }}
  />
{/if}

{#if confirmRepair}
  <ConfirmDialog
    open
    title="Re-pair Spotify Soloist?"
    message={soloistRepairMessage(soloist.status?.device_name)}
    confirmLabel="Re-pair"
    busyLabel="Resetting…"
    busy={soloistBusy === "repair"}
    error={repairError}
    onConfirm={confirmRepairSoloist}
    onCancel={() => { confirmRepair = false; repairError = ""; }}
  />
{/if}

<style>
  .settings-page { max-width: 1100px; margin-inline: auto; }
  .page-title { padding-block: var(--s4) var(--s6); }
  .settings-layout {
    display: grid; grid-template-columns: clamp(178px, 20%, 208px) minmax(0, 1fr);
    gap: var(--s6); align-items: start;
  }
  .categories, .category-picker { position: sticky; top: calc(var(--topbar-h) + var(--s3)); }
  .categories { display: grid; gap: var(--s1); }
  .categories button, .category-picker {
    display: flex; align-items: center; gap: var(--s3); padding: 0 var(--s4); height: 42px;
    color: var(--fg-2); font-weight: var(--w-med); font-size: var(--t-13); border-radius: var(--r3);
    transition: color var(--d1) var(--ease), background-color var(--d1) var(--ease);
  }
  .categories button:hover { color: var(--fg); background: var(--hover); }
  .categories button[aria-current] {
    color: var(--accent); background: var(--accent-wash); font-weight: var(--w-semi);
  }
  .categories .divider { position: relative; margin-top: var(--s5); }
  .categories .divider::before {
    content: ""; position: absolute; inset: calc(-1 * var(--s3)) var(--s3) auto;
    height: 1px; background: var(--line-2);
  }
  .category-picker {
    z-index: 18; background: var(--bg-2); box-shadow: var(--ring); color: var(--accent);
    top: var(--topbar-h); justify-self: stretch;
  }
  .category-picker span { flex: 1; text-align: left; color: var(--fg); }
  .category-picker:hover, .category-picker[aria-expanded="true"] { background: var(--bg-3); }
  .narrow .settings-layout { grid-template-columns: minmax(0, 1fr); gap: var(--s4); }
  .narrow .page-title { padding-bottom: var(--s4); }
  .set { min-width: 0; display: grid; gap: var(--s5); grid-template-columns: minmax(0, 1fr); }
  .set-group {
    padding: var(--s5) var(--s5) var(--s1); border-radius: var(--r4);
    box-shadow: inset 0 0 0 1px var(--line); background: var(--raise-1);
    scroll-margin-top: calc(var(--topbar-h) + var(--s4));
  }
  .set-group > h2 { display: flex; align-items: center; gap: var(--s3); color: var(--label-hi); padding-bottom: var(--s2); }
  .set-group > h2::after { content: ""; flex: 1; height: 1px; background: var(--rule-accent); }
  .set-group :global(.set-row .d) { line-height: 1.5; max-width: 66ch; overflow-wrap: anywhere; }
  .set-group :global(.set-row > :first-child) { min-width: 0; }
  .set-group label.k { cursor: pointer; }
  .set-group .set-ctl:has(> .set-check) { align-self: center; }
  .set-group .set-check {
    width: 36px; height: 21px; border-radius: var(--rf); background: var(--raise-3);
    justify-items: start; padding: 2px;
  }
  .set-group .set-check::before {
    content: ""; height: 15px; width: 15px; border-radius: 50%; clip-path: none;
    background: var(--fg-1); transition: transform var(--d2) var(--ease);
  }
  .set-group .set-check:checked { background: var(--accent); }
  .set-group .set-check:checked::before { transform: translateX(15px); background: var(--accent-ink); }
  .account-row .account-who { display: flex; align-items: center; gap: var(--s4); min-width: 0; }
  .account-row .account-who :global(.art) { flex: none; }
  .account-who .k { overflow-wrap: anywhere; }
  .set-intro { max-width: 60ch; margin: var(--s1) 0 var(--s2); color: var(--fg-2); font-size: var(--t-12); line-height: 1.6; }
  .setup { list-style: none; margin: 0; padding: var(--s2) 0 var(--s1); display: grid; gap: var(--s3); }
  .setup li { display: flex; align-items: center; gap: var(--s3); color: var(--fg-1); font-size: var(--t-12); }
  .step {
    display: grid; place-items: center; width: 20px; height: 20px; flex: none;
    border-radius: var(--rf); box-shadow: inset 0 0 0 1px var(--line-2);
    color: var(--fg-2); font-family: var(--font-number); font-size: var(--t-11); font-weight: var(--w-med);
  }
  .step-copy { min-width: 0; line-height: 1.6; }
  .step-copy strong { color: var(--fg); font-weight: var(--w-semi); }
  .inline-link { font-size: inherit; color: var(--fg); text-decoration: underline; text-decoration-color: var(--line-2); text-underline-offset: 3px; }
  .inline-link:hover { text-decoration-color: currentColor; }
  .uri-chip {
    display: inline-flex; align-items: center; gap: var(--s2); min-width: 0; max-width: 100%;
    height: 28px; margin-left: var(--s2); padding: 0 2px 0 var(--s3); vertical-align: middle;
    border-radius: var(--rf); background: rgb(0 0 0 / 0.22); border: 1px solid rgba(255, 255, 255, 0.08);
  }
  .uri-chip code { min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; font-family: var(--font-mono); font-size: var(--t-11); color: var(--fg-1); user-select: all; }
  .uri-copy { width: 24px; height: 24px; }
  .settings-page:not(.compact) .set-row:not(.client-row):has(.client-ctl) { grid-template-columns: minmax(120px, 1fr) minmax(0, 60%); }
  .client-row { grid-template-columns: minmax(100px, 1fr) minmax(0, 72%); }
  .client-ctl { flex: 1; min-width: 0; justify-content: flex-end; }
  .client-field { flex: 1 1 220px; min-width: 130px; max-width: 320px; height: 34px; }
  .client-field input { font-family: var(--font-mono); font-size: var(--t-12); }
  .status-text { color: inherit; }
  .v.status.pending { color: var(--fg-1); }
  .v.status.pending .status-dot {
    background: var(--gold, #e6b450);
    box-shadow: 0 0 0 3px color-mix(in srgb, var(--gold, #e6b450) 18%, transparent);
  }
  .soloist-version { margin-left: 2px; font-family: var(--font-mono); font-size: var(--t-11); color: var(--fg-3); font-weight: var(--w-reg); }
  .soloist-note { margin-top: 2px; color: var(--foam); }
  #soloist-exclusive-description { font-size: var(--t-11); }
  .exclusive-hint:not(:empty) { margin-top: var(--s1); color: var(--fg-1); }
  .output-warning { color: var(--gold); }
  .exclusive-output { container-type: inline-size; }
  .exclusive-output .set-ctl { min-width: 0; }
  .exclusive-output :global(.sel) { max-width: min(100%, 300px); }
  .exclusive-output :global(.sel-btn) { max-width: 100%; }
  .exclusive-output :global(.sel-value) { overflow: hidden; white-space: nowrap; text-overflow: ellipsis; }
  .exclusive-output :global(.sel-list) { width: min(360px, 100cqi); max-height: 225px; overflow-y: auto; }
  .exclusive-output :global(.sel-list li) { height: auto; min-height: 32px; white-space: normal; overflow-wrap: anywhere; }
  .set-crossfade { gap: var(--s3); }
  .set-crossfade.disabled { opacity: 0.5; pointer-events: none; }
  .set-crossfade-value { min-width: 34px; justify-content: flex-end; }
  .memory-values { gap: var(--s5); }
  .memory-values span { display: grid; justify-items: end; gap: 2px; min-width: 72px; }
  .memory-values small { color: var(--fg-3); font-size: var(--t-10); }
  .memory-breakdown { padding-block: var(--s2); }
  .lossless-ok { color: var(--accent); }
  .lossless-warn { color: var(--gold); }
  .set-crossfade :global(.vol) { width: 120px; }
  .engine-error-row { grid-template-columns: minmax(0, 1fr); }
  .compact .set-group { padding: var(--s4) var(--s4) var(--s1); }
  .compact .set-group :global(.set-row:not(:has(.set-check))) { grid-template-columns: minmax(0, 1fr); gap: var(--s3); }
  .compact .set-group :global(.set-ctl:not(:has(.set-check))) { justify-content: flex-start; flex-wrap: wrap; }
  .compact .set-group :global(.sel-list) { left: 0; right: auto; }
  .compact .memory-values span { justify-items: start; }
  .compact .uri-chip { margin-left: 0; }
  .narrow .set-group { scroll-margin-top: calc(var(--topbar-h) + 56px); }
  @media (prefers-reduced-motion: reduce) {
    .set-group .set-check::before { transition: none; }
  }
</style>
