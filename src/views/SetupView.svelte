<script>
  import { untrack } from "svelte";
  import { openUrl } from "@tauri-apps/plugin-opener";
  import {
    api,
    appSettings,
    finishSetup,
    isLoggedOut,
    navigate,
    openAuthUrl,
    playback,
    presentation,
    session,
    settingsState,
  } from "../lib/state.svelte.js";
  import { paletteFor } from "../lib/covertone.svelte.js";
  import { os } from "../lib/window-frame.svelte.js";
  import { writeClipboard } from "../lib/spotify-link.js";
  import {
    clearSoloistApiKey,
    resetSoloistSession,
    saveSoloistApiKey,
    setPlaybackBackend,
    soloist,
    SOLOIST_QUALITIES,
    soloistRepairMessage,
  } from "../lib/soloist.svelte.js";
  import {
    authorizePersonal,
    configurePersonal,
    disconnectPersonal,
    personal,
    personalConnected,
    personalDevicesAuthorized,
  } from "../lib/personal.svelte.js";
  import ConfirmDialog from "../components/ConfirmDialog.svelte";
  import Icon from "../components/Icon.svelte";
  import Select from "../components/Select.svelte";

  const TONE = paletteFor(196, 0.075);
  const REDIRECT_URI = "http://127.0.0.1:5589/personal-api/callback";
  const DASHBOARD_URL = "https://developer.spotify.com/dashboard";
  const SOLOIST_DOCS_URL = "https://developer.spotify.com/documentation/soloist";

  const SOLOIST_PROS = [
    "Lossless audio — up to 24-bit / 44.1 kHz FLAC (with Spotify quality set to Lossless)",
    "Works on every Premium account, including newer accounts blocked on Built-in",
    "Supports Spotify AI DJ and native Spotify Connect syncing with your phone",
    "Downloaded and updated automatically from Spotify's official CDN",
  ];
  const SOLOIST_NOTES = [
    "Needs a free one-time Soloist API key and one-time pairing in the Spotify app",
    "Playback speed and song cuts/loops are Built-in only; quality and volume normalization follow your Spotify app",
  ];

  const BUILTIN_PROS = [
    "Works right away — no API key, no extra download, and no pairing",
    "Playback speed from 0.5× to 4× (remembered separately for songs and podcasts)",
    "Waveform song editor to cut sections or loop exact ranges per playlist",
    "Local crossfade (0–12 s), normalization toggle, and optional Spotify play reporting",
    "Marks tracks that are already stored in the local audio cache",
  ];
  const BUILTIN_CONS = [
    "No Lossless audio — capped at 320 kbps",
    "Can be blocked by Spotify on some newer or recently migrated accounts",
    "No Spotify AI DJ (requires Soloist or a remote Connect device)",
    "Unofficial third-party engine (librespot) instead of Spotify's official binary",
  ];

  const CACHE_LIMITS = [
    { value: 1024, label: "1 GiB" },
    { value: 2048, label: "2 GiB" },
    { value: 4096, label: "4 GiB" },
    { value: 8192, label: "8 GiB" },
    { value: 0, label: "Unlimited" },
  ];

  const BASE_STEPS = {
    account: { id: "account", label: "Account", hint: "Sign in" },
    playback: { id: "playback", label: "Playback", hint: "Soloist or Built-in" },
    soloist: { id: "soloist", label: "Pair Soloist", hint: "Key & Connect" },
    extras: { id: "extras", label: "Extras", hint: "Optional" },
    ready: { id: "ready", label: "Ready", hint: "Preferences" },
  };

  // Remember whether the user opened this screen to revisit setup after finishing earlier.
  const revisited = untrack(() => appSettings.setup_completed === true);
  let currentStep = $state("account");
  let finishing = $state(false);
  let finishError = $state("");

  // Playback engine / Soloist state.
  let backendSwitching = $state(false);
  let requestedBackend = $state(null);
  let backendError = $state("");
  let soloistKey = $state("");
  let soloistKeyVisible = $state(false);
  let soloistBusy = $state("");
  let soloistError = $state("");
  let confirmRepair = $state(false);
  let repairError = $state("");
  let soloistDeviceName = $state("Spotifine");
  let deviceNameBusy = $state(false);
  let deviceNameError = $state("");
  let deviceNameSaved = $state(false);
  let deviceNameTimer = 0;

  // Optional personal Spotify developer app state.
  let clientId = $state("");
  let clientIdVisible = $state(false);
  let personalBusy = $state(false);
  let personalError = $state("");
  let uriCopied = $state(false);
  let uriTimer = 0;

  // Quick preference state for Step 4.
  const INITIAL_SOLOIST_QUALITY = "very_high";
  let prefBusy = $state("");
  let prefError = $state("");
  let requestedQuality = $state(null);
  let initialQualityState = "idle"; // "idle" | "syncing" | "done" | "failed"
  let initialQualityRetryCount = 0;
  let initialQualityRetryTimer = 0;
  let initialQualitySeq = 0;
  let qualityChangedInSetup = false;
  let setupMounted = true;

  $effect(() => () => {
    setupMounted = false;
    clearTimeout(deviceNameTimer);
    clearTimeout(uriTimer);
    clearTimeout(initialQualityRetryTimer);
  });

  $effect(() => {
    if (settingsState.loaded && !deviceNameBusy) {
      soloistDeviceName = appSettings?.soloist_device_name ?? "Spotifine";
    }
  });

  $effect(() => {
    const stored = personal.status?.client_id;
    if (stored !== undefined) untrack(() => { clientId = stored; });
  });

  $effect(() => {
    if (soloistState === "ready" || soloistState === "needs_pairing") {
      soloistError = "";
    }
  });

  const signedIn = $derived(!isLoggedOut());
  const accountLabel = $derived(session.displayName || "your Spotify account");
  const soloistSupported = $derived(soloist.status?.supported !== false);
  const currentBackend = $derived(
    !soloistSupported ? "builtin" : (requestedBackend ?? appSettings?.playback_backend ?? "soloist"),
  );
  const soloistActive = $derived(currentBackend === "soloist");
  const soloistState = $derived(
    soloist.status?.state === "off" && backendSwitching && requestedBackend === "soloist"
      ? (soloist.status?.has_api_key ? (soloist.status?.installed ? "starting" : "downloading") : "setup_required")
      : (soloist.status?.state ?? (soloistActive ? "setup_required" : "off")),
  );
  const soloistReady = $derived(soloistState === "ready");
  const soloistPending = $derived(["downloading", "starting", "updating", "needs_pairing"].includes(soloistState));
  const soloistHasKey = $derived(Boolean(soloist.status?.has_api_key));
  const activeDeviceName = $derived(soloist.status?.device_name || appSettings?.soloist_device_name || "Spotifine");
  const deviceNameDirty = $derived(
    soloistDeviceName.trim().length > 0 &&
    soloistDeviceName.trim() !== (appSettings?.soloist_device_name ?? "Spotifine"),
  );

  const storedClientId = $derived(personal.status?.client_id ?? "");
  const clientIdDirty = $derived(clientId.trim() !== storedClientId);
  const extrasConnected = $derived(personalConnected());
  const devicesReady = $derived(personalDevicesAuthorized() && appSettings.devices_enabled !== false);

  const visibleSteps = $derived(
    soloistActive
      ? [BASE_STEPS.account, BASE_STEPS.playback, BASE_STEPS.soloist, BASE_STEPS.extras, BASE_STEPS.ready]
      : [BASE_STEPS.account, BASE_STEPS.playback, BASE_STEPS.extras, BASE_STEPS.ready],
  );
  const stepIndex = $derived(Math.max(0, visibleSteps.findIndex((s) => s.id === currentStep)));
  const stepDone = $derived({
    account: signedIn,
    playback: true,
    soloist: soloistReady,
    extras: extrasConnected,
    ready: revisited && signedIn && (!soloistActive || soloistReady),
  });

  function canVisitStep(id) {
    if (id === "account") return true;
    if (!signedIn) return false;
    if (id === "playback") return true;
    if (id === "soloist") return soloistActive;
    if (id === "extras" || id === "ready") return !soloistActive || soloistReady;
    return false;
  }

  $effect(() => {
    if (!soloistActive && currentStep === "soloist") {
      currentStep = "playback";
    }
  });

  function applyInitialQuality() {
    if (revisited || qualityChangedInSetup || !signedIn || !soloistActive || !soloistReady || !!presentation.name) return;
    if (initialQualityState === "syncing" || initialQualityState === "done") return;
    clearTimeout(initialQualityRetryTimer);
    initialQualityRetryTimer = 0;
    const seq = ++initialQualitySeq;
    initialQualityState = "syncing";
    api.setSoloistAudioQuality(INITIAL_SOLOIST_QUALITY)
      .then(() => {
        if (seq !== initialQualitySeq) return;
        initialQualityState = "done";
      })
      .catch(() => {
        if (!setupMounted || seq !== initialQualitySeq || qualityChangedInSetup) return;
        initialQualityState = "failed";
        if (initialQualityRetryCount < 1 && soloistReady && soloistActive && !revisited) {
          initialQualityRetryCount += 1;
          initialQualityRetryTimer = setTimeout(() => {
            initialQualityRetryTimer = 0;
            applyInitialQuality();
          }, 2_500);
        }
      });
  }

  $effect(() => {
    if (revisited || !!presentation.name) return;
    void session.accountEpoch;
    if (!soloistActive || !soloistReady) {
      if (!qualityChangedInSetup) {
        clearTimeout(initialQualityRetryTimer);
        initialQualityRetryTimer = 0;
        initialQualitySeq += 1;
        initialQualityState = "idle";
        initialQualityRetryCount = 0;
      }
      return;
    }
    if (!signedIn || !settingsState.loaded || qualityChangedInSetup) return;
    if (initialQualityState === "idle") {
      untrack(() => applyInitialQuality());
    }
  });

  $effect(() => {
    if (currentStep !== "ready" || !soloistActive || !!presentation.name) return;
    void session.accountEpoch;
    if (!revisited && !qualityChangedInSetup) {
      if (initialQualityState === "failed" && soloistReady && signedIn && settingsState.loaded) {
        untrack(() => applyInitialQuality());
      }
      return;
    }
    api.refreshSoloistAudioQuality().catch(() => {});
  });

  const soloistStatusLabel = $derived.by(() => {
    switch (soloistState) {
      case "ready": return `Ready · Paired as ${activeDeviceName}`;
      case "needs_pairing": return `Waiting to pair — select "${activeDeviceName}" in Spotify's Devices menu`;
      case "downloading": return "Downloading Spotify Soloist from Spotify…";
      case "updating": return "Updating Spotify Soloist…";
      case "starting": return "Starting Spotify Soloist…";
      case "setup_required": return "Waiting for your Soloist API key";
      case "error": return "Could not start Spotify Soloist";
      default: return "Standby";
    }
  });

  function goToStep(id) {
    if (id === "soloist" && !soloistActive) {
      if (canVisitStep("playback")) currentStep = "playback";
      finishError = "";
      return;
    }
    if (!(id in BASE_STEPS) || !canVisitStep(id)) return;
    currentStep = id;
    finishError = "";
  }

  async function selectBackend(backend) {
    if (!settingsState.loaded || backendSwitching || !!soloistBusy || !!presentation.name) return;
    if (backend === "soloist" && !soloistSupported) return;
    if (backend === currentBackend) return;
    backendSwitching = true;
    requestedBackend = backend;
    backendError = "";
    soloistError = "";
    try {
      await setPlaybackBackend(backend);
    } catch (error) {
      backendError = String(error || "Could not switch playback engine.");
    } finally {
      requestedBackend = null;
      backendSwitching = false;
    }
  }

  async function soloistAction(kind, action) {
    if (soloistBusy || backendSwitching || !!presentation.name) return;
    soloistBusy = kind;
    soloistError = "";
    try {
      await action();
    } catch (error) {
      soloistError = String(error || "Soloist action failed.");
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

  async function saveDeviceName() {
    const trimmed = soloistDeviceName.trim();
    if (!trimmed || !deviceNameDirty || deviceNameBusy || !!presentation.name) return;
    deviceNameBusy = true;
    deviceNameError = "";
    deviceNameSaved = false;
    clearTimeout(deviceNameTimer);
    try {
      await api.setSoloistDeviceName(trimmed);
      deviceNameSaved = true;
      deviceNameTimer = setTimeout(() => { deviceNameSaved = false; }, 2500);
    } catch (error) {
      deviceNameError = String(error || "Could not save the Spotify Connect name.");
    } finally {
      deviceNameBusy = false;
    }
  }

  async function copyRedirect() {
    uriCopied = await writeClipboard(REDIRECT_URI);
    clearTimeout(uriTimer);
    if (uriCopied) uriTimer = setTimeout(() => { uriCopied = false; }, 1600);
  }

  async function personalAction(action) {
    if (personalBusy || !signedIn) return;
    personalBusy = true;
    personalError = "";
    try {
      await action();
    } catch (error) {
      personalError = String(error || "Could not update developer app connection.");
    } finally {
      personalBusy = false;
    }
  }

  async function allowDevices() {
    await authorizePersonal(true);
    if (appSettings.devices_enabled === false) await api.setDevicesEnabled(true);
  }

  async function updateQuickPref(key, apply, fallback) {
    if (!settingsState.loaded || prefBusy) return;
    prefBusy = key;
    prefError = "";
    try {
      await apply();
    } catch (error) {
      prefError = String(error || fallback);
    } finally {
      if (prefBusy === key) prefBusy = "";
    }
  }

  async function complete(destination = "library") {
    if (finishing) return;
    finishing = true;
    finishError = "";
    try {
      if (!presentation.name && !appSettings.setup_completed) {
        await api.setSetupCompleted(true);
      }
      if (destination === "settings") navigate("settings");
      else finishSetup("library");
    } catch (error) {
      finishError = String(error || "Could not save setup status.");
    } finally {
      finishing = false;
    }
  }
</script>

<section
  class="view page wash soft setup-page"
  style:--tone-wash={TONE.wash}
  style:--tone-wash-deep={TONE.washDeep}
  style:--tone-glow={TONE.glow}
>
  <div class="setup-shell">
    <header class="setup-head">
      <div class="setup-head-main">
        <span class="login-mark"><Icon name="note" size={20} /></span>
        <h1 class="page-title">Set up your music player</h1>
        <p class="sub setup-lead">
          Follow these {visibleSteps.length === 5 ? "five" : "four"} short steps once. Spotify Soloist is selected by default for Lossless audio,
          and you can switch engines or change any option later in Settings.
        </p>
      </div>
      <div class="setup-head-actions">
        {#if revisited}
          <button class="pill" disabled={finishing} onclick={() => navigate("settings")}>
            Back to Settings
          </button>
        {:else}
          <button class="pill sm setup-skip" disabled={finishing} onclick={() => complete("library")}>
            Skip setup
          </button>
        {/if}
      </div>
    </header>

    <nav
      class="stepper glass-card"
      style:--step-count={visibleSteps.length}
      aria-label="Setup steps"
    >
      {#each visibleSteps as s, idx (s.id)}
        {@const active = currentStep === s.id}
        {@const done = stepDone[s.id]}
        {@const unlocked = canVisitStep(s.id)}
        <button
          type="button"
          class="stepper-item"
          class:active
          class:done
          disabled={!unlocked}
          aria-current={active ? "step" : undefined}
          onclick={() => goToStep(s.id)}
        >
          <span class="stepper-badge">
            {#if done && (s.id !== "ready" || !active)}
              <Icon name="check" size={12} />
            {:else}
              {idx + 1}
            {/if}
          </span>
          <span class="stepper-copy">
            <strong>{s.label}</strong>
            <small>{s.hint}</small>
          </span>
        </button>
      {/each}
    </nav>

    {#if currentStep === "account"}
      <section class="setup-card glass-card" aria-labelledby="setup-step-account">
        <div class="card-head">
          <div>
            <span class="step-kicker">Step {stepIndex + 1} of {visibleSteps.length} · Required</span>
            <h2 id="setup-step-account">Sign in to your Spotify account</h2>
            <p class="setup-card-sub">
              Spotifine Extended requires Spotify Premium. Clicking the button opens Spotify's official
              login page in your browser — your password is never entered into this app.
            </p>
          </div>
        </div>

        <div class="info-grid">
          <div class="info-box">
            <h3>What gets saved locally</h3>
            <p>Only your Spotify session and caches stay on this computer. You can log out anytime from Settings.</p>
          </div>
          <div class="info-box">
            <h3>Good to know</h3>
            <p>
              Spotifine Extended is an unofficial client that uses internal Spotify endpoints and may carry
              account suspension risk. Use it with your own Premium account.
            </p>
          </div>
        </div>

        <div class="action-row">
          {#if signedIn}
            <div class="done-note">
              <span class="done-icon"><Icon name="check" size={14} /></span>
              <span>Connected as <strong>{accountLabel}</strong>.</span>
            </div>
            <div class="action-group">
              {#if !presentation.name}
                <button class="pill" onclick={() => api.logout().catch(() => {})}>
                  <Icon name="logout" size={14} />Switch account
                </button>
              {/if}
              <button class="pill accent" onclick={() => goToStep("playback")}>
                Continue to playback
                <Icon name="fwd" size={14} />
              </button>
            </div>
          {:else}
            <button
              class="pill accent"
              disabled={!playback.auth_url || session.authPending}
              onclick={openAuthUrl}
            >
              <Icon name="login" size={15} />
              {session.authPending ? "Opening Spotify…" : "Log in with Spotify"}
            </button>
            <button class="pill" disabled>
              Continue to playback
              <Icon name="fwd" size={14} />
            </button>
          {/if}
        </div>

        {#if !signedIn && !playback.auth_url}
          <p class="hint-line" role="status">Waiting for Spotify sign-in to be ready…</p>
        {/if}
        {#if session.error}
          <p class="inline-error" role="alert">{session.error}</p>
        {/if}
      </section>
    {:else if currentStep === "playback"}
      <section class="setup-card glass-card" aria-labelledby="setup-step-playback">
        <div class="card-head">
          <div>
            <span class="step-kicker">Step {stepIndex + 1} of {visibleSteps.length} · Playback engine</span>
            <h2 id="setup-step-playback">Choose how music plays on this PC</h2>
            <p class="setup-card-sub">
              <strong>Spotify Soloist</strong> is selected by default for Lossless audio and official Connect playback.
              You can also use the Built-in engine or switch between both anytime in Settings.
            </p>
          </div>
        </div>

        {#if !soloistSupported}
          <div class="callout warn" role="status">
            Spotify does not publish an official Soloist build for this operating system or architecture,
            so the Built-in engine is selected automatically.
          </div>
        {/if}

        <div class="engine-grid" role="radiogroup" aria-label="Playback engine">
          <button
            type="button"
            class="engine-card"
            class:selected={soloistActive}
            class:unavailable={!soloistSupported}
            role="radio"
            aria-checked={soloistActive}
            disabled={!settingsState.loaded || backendSwitching || !!soloistBusy || !!presentation.name || !soloistSupported}
            onclick={() => selectBackend("soloist")}
          >
            <div class="engine-top">
              <div class="engine-title-wrap">
                <span class="engine-icon"><Icon name="speaker" size={18} /></span>
                <div>
                  <div class="engine-title">Spotify Soloist</div>
                  <div class="engine-meta">Official Spotify engine · Lossless</div>
                </div>
              </div>
              <div class="engine-badges">
                <span class="badge default">Default</span>
                {#if soloistActive}
                  <span class="radio-dot on" aria-hidden="true"><Icon name="check" size={11} /></span>
                {:else}
                  <span class="radio-dot" aria-hidden="true"></span>
                {/if}
              </div>
            </div>

            <p class="engine-desc">
              Runs Spotify's own playback daemon locally as a Connect device for the highest audio quality and
              best account compatibility.
            </p>

            <div class="pc-block">
              <div class="pc-label pro">Highlights</div>
              <ul class="pc-list pro">
                {#each SOLOIST_PROS as item}
                  <li><Icon name="check" size={13} /><span>{item}</span></li>
                {/each}
              </ul>
            </div>

            <div class="pc-block">
              <div class="pc-label note">Good to know</div>
              <ul class="pc-list note">
                {#each SOLOIST_NOTES as item}
                  <li><span class="bullet" aria-hidden="true"></span><span>{item}</span></li>
                {/each}
              </ul>
            </div>
          </button>

          <button
            type="button"
            class="engine-card"
            class:selected={!soloistActive}
            role="radio"
            aria-checked={!soloistActive}
            disabled={!settingsState.loaded || backendSwitching || !!soloistBusy || !!presentation.name}
            onclick={() => selectBackend("builtin")}
          >
            <div class="engine-top">
              <div class="engine-title-wrap">
                <span class="engine-icon"><Icon name="waveform" size={18} /></span>
                <div>
                  <div class="engine-title">Built-in engine</div>
                  <div class="engine-meta">librespot · Up to 320 kbps</div>
                </div>
              </div>
              <div class="engine-badges">
                {#if !soloistActive}
                  <span class="radio-dot on" aria-hidden="true"><Icon name="check" size={11} /></span>
                {:else}
                  <span class="radio-dot" aria-hidden="true"></span>
                {/if}
              </div>
            </div>

            <p class="engine-desc">
              Plays audio directly inside Spotifine Extended with zero extra setup — great if you want speed controls,
              song cuts, or loops.
            </p>

            <div class="pc-block">
              <div class="pc-label pro">Pros</div>
              <ul class="pc-list pro">
                {#each BUILTIN_PROS as item}
                  <li><Icon name="check" size={13} /><span>{item}</span></li>
                {/each}
              </ul>
            </div>

            <div class="pc-block">
              <div class="pc-label con">Cons</div>
              <ul class="pc-list con">
                {#each BUILTIN_CONS as item}
                  <li><Icon name="x" size={12} /><span>{item}</span></li>
                {/each}
              </ul>
            </div>
          </button>
        </div>

        {#if backendError}
          <p class="inline-error" role="alert">{backendError}</p>
        {/if}

        <div class="step-footer">
          <button class="pill" onclick={() => goToStep("account")}>
            <Icon name="back" size={14} />Back
          </button>
          <div class="action-group">
            <button class="pill accent" onclick={() => goToStep(soloistActive ? "soloist" : "extras")}>
              {soloistActive ? "Continue to Soloist pairing" : "Continue"}
              <Icon name="fwd" size={14} />
            </button>
          </div>
        </div>
      </section>
    {:else if currentStep === "soloist" && soloistActive}
      <section class="setup-card glass-card" class:paired={soloistReady} aria-labelledby="setup-step-soloist">
        <div class="card-head">
          <div>
            <span class="step-kicker">Step {stepIndex + 1} of {visibleSteps.length} · Spotify Soloist</span>
            <h2 id="setup-step-soloist">Set up &amp; pair Spotify Soloist</h2>
            <p class="setup-card-sub">
              Two quick steps: save your free personal API key, then pair once in the official Spotify app.
              Spotifine downloads and starts Soloist automatically in the background.
            </p>
          </div>
        </div>

        <ol class="guide-steps">
          <li class:done={soloistHasKey}>
            <span class="step-num">
              {#if soloistHasKey}<Icon name="check" size={12} />{:else}1{/if}
            </span>
            <div class="guide-body">
              <div class="guide-title">Create and save your free Soloist API key</div>
              <p>
                Open the
                <button type="button" class="link-more inline-link" onclick={() => openUrl(DASHBOARD_URL).catch(() => {})}>
                  Spotify Developer Dashboard
                </button>,
                sign in with your <strong>Spotify Premium</strong> account, open the
                <strong>Spotify Soloist API Key</strong> section, accept the terms if prompted, and generate
                your personal key (<button type="button" class="link-more inline-link" onclick={() => openUrl(SOLOIST_DOCS_URL).catch(() => {})}>Soloist docs</button>).
                It is saved in your system credential store — never share it.
              </p>
              <form class="inline-form" onsubmit={(e) => { e.preventDefault(); submitSoloistKey(); }}>
                <span class="field setup-field">
                  <input
                    id="setup-soloist-key"
                    type={soloistKeyVisible ? "text" : "password"}
                    bind:value={soloistKey}
                    placeholder={soloistHasKey ? "Saved in system credential store" : "Paste your Soloist API key"}
                    autocomplete="off"
                    spellcheck="false"
                    disabled={!!soloistBusy || backendSwitching || !!presentation.name}
                  />
                  {#if soloistKey.length > 0}
                    <button
                      type="button"
                      class="field-btn"
                      aria-controls="setup-soloist-key"
                      aria-pressed={soloistKeyVisible}
                      aria-label={soloistKeyVisible ? "Hide API key" : "Show API key"}
                      onclick={() => (soloistKeyVisible = !soloistKeyVisible)}
                    >
                      <Icon name={soloistKeyVisible ? "eye-off" : "eye"} size={14} />
                    </button>
                  {/if}
                </span>
                <button
                  type="submit"
                  class="pill accent"
                  disabled={!!soloistBusy || backendSwitching || !soloistKey.trim() || !!presentation.name}
                >
                  {soloistBusy === "key" ? "Saving…" : soloistHasKey ? "Update key" : "Save key"}
                </button>
                {#if soloistHasKey}
                  <button
                    type="button"
                    class="pill"
                    disabled={!!soloistBusy || backendSwitching || !!presentation.name}
                    onclick={() => soloistAction("clear", clearSoloistApiKey)}
                  >
                    Remove
                  </button>
                {/if}
              </form>
              {#if soloistError || soloist.error}
                <p class="inline-error" role="alert">{soloistError || soloist.error}</p>
              {/if}
            </div>
          </li>

          <li class:done={soloistReady}>
            <span class="step-num">
              {#if soloistReady}<Icon name="check" size={12} />{:else}2{/if}
            </span>
            <div class="guide-body">
              <div class="guide-title">Pair once with the official Spotify app</div>
              <p class="pair-note">
                <strong>Note:</strong> First-time pairing often only works using the
                <strong>official Spotify desktop app on this same device</strong> — pairing from your phone
                frequently won't detect Soloist on the first link.
              </p>

              <div class="pair-flow" role="list" aria-label="Spotify Connect pairing steps">
                <div class="pair-tile" class:paired={soloistReady} role="listitem">
                  <span class="pair-icon"><Icon name="computer" size={16} /></span>
                  <strong>1. Open official Spotify</strong>
                  <span>On this same device (same account)</span>
                </div>
                <div class="pair-tile" class:paired={soloistReady} role="listitem">
                  <span class="pair-icon"><Icon name="play" size={16} /></span>
                  <strong>2. Play any song</strong>
                  <span>So the player bar &amp; controls appear</span>
                </div>
                <div class="pair-tile" class:paired={soloistReady} role="listitem">
                  <span class="pair-icon"><Icon name="devices" size={16} /></span>
                  <strong>3. Click Devices</strong>
                  <span>The speaker &amp; screen icon in the player bar</span>
                </div>
                <div class="pair-tile" class:highlight={!soloistReady} class:paired={soloistReady} role="listitem">
                  <span class="pair-icon"><Icon name={soloistReady ? "check" : "speaker"} size={16} /></span>
                  <strong>{soloistReady ? `4. Paired: “${activeDeviceName}”` : `4. Pick “${activeDeviceName}”`}</strong>
                  <span>{soloistReady ? "Linked — saved for future starts" : "Done once — saved for future starts"}</span>
                </div>
              </div>

              {#if soloistReady}
                <div class="pair-success" role="status" aria-live="polite">
                  <span class="pair-success-icon" aria-hidden="true"><Icon name="check" size={18} /></span>
                  <div class="pair-success-copy">
                    <strong>Spotify Soloist is paired and ready!</strong>
                    <span>Connected as <strong>{activeDeviceName}</strong> — you're all set to continue.</span>
                  </div>
                </div>
              {:else}
                <div
                  class="pair-live"
                  class:pending={soloistPending}
                  class:bad={soloistState === "error"}
                  role="status"
                  aria-live="polite"
                >
                  <span class="status-dot"></span>
                  <span>
                    {#if soloistState === "needs_pairing"}
                      Listening for pairing — open the official Spotify app on this device and select <strong>{activeDeviceName}</strong> now.
                    {:else if soloistHasKey}
                      {soloistStatusLabel}
                    {:else}
                      Save your API key in step 1 first — Spotifine then downloads and starts Soloist automatically.
                    {/if}
                  </span>
                </div>
              {/if}

              <form class="inline-form" onsubmit={(e) => { e.preventDefault(); saveDeviceName(); }}>
                <label class="field-label" for="setup-soloist-name">Device name</label>
                <span class="field setup-field narrow">
                  <input
                    id="setup-soloist-name"
                    type="text"
                    maxlength="64"
                    bind:value={soloistDeviceName}
                    disabled={!settingsState.loaded || deviceNameBusy || !!presentation.name}
                  />
                </span>
                <button
                  type="submit"
                  class="pill"
                  disabled={!settingsState.loaded || deviceNameBusy || !deviceNameDirty || !!presentation.name}
                >
                  {deviceNameBusy ? "Saving…" : "Save name"}
                </button>
                {#if soloist.status?.logged_in}
                  <button
                    type="button"
                    class="pill"
                    disabled={!!soloistBusy || backendSwitching || soloistPending || !!presentation.name}
                    onclick={requestRepairSoloist}
                  >
                    {soloistBusy === "repair" ? "Resetting…" : "Re-pair"}
                  </button>
                {/if}
              </form>
              <p class="hint-line">
                Optional: rename if you use Spotifine on multiple PCs. Saving briefly restarts Soloist.
                {#if deviceNameSaved}<span class="note-ok"> Saved.</span>{/if}
              </p>
              {#if deviceNameError}
                <p class="inline-error" role="alert">{deviceNameError}</p>
              {/if}
            </div>
          </li>
        </ol>

        <details class="troubleshoot">
          <summary>
            <span>Can't find “{activeDeviceName}” in Spotify?</span>
            <span class="trouble-caret" aria-hidden="true"><Icon name="chevron-down" size={14} /></span>
          </summary>
          <ul class="trouble-list">
            <li><strong>Use the official Spotify desktop app on this device:</strong> First-time pairing often only works locally on the same PC or Mac (phone pairing can miss it even on the same Wi-Fi).</li>
            <li><strong>Check your account &amp; status:</strong> Both apps need the same Spotify Premium account, and the status above must say <em>Listening for pairing</em>.</li>
            <li><strong>Firewall / stuck pairing:</strong> Allow Soloist on your <strong>private</strong> network if prompted. Once logged in, you can reset the link anytime with <strong>Re-pair</strong>.</li>
          </ul>
        </details>

        <p class="hint-line">
          Tip for Lossless: After pairing, open your official Spotify app's audio settings and set streaming quality for Connect devices to
          <strong>Lossless</strong> (or Very High). You can verify the active stream anytime in <strong>Settings → Audio quality &amp; data</strong>.
        </p>

        <div class="step-footer">
          <button class="pill" onclick={() => goToStep("playback")}>
            <Icon name="back" size={14} />Back
          </button>
          <button class="pill accent" disabled={!soloistReady} onclick={() => goToStep("extras")}>
            Continue
            <Icon name="fwd" size={14} />
          </button>
        </div>
      </section>
    {:else if currentStep === "extras"}
      <section class="setup-card glass-card" aria-labelledby="setup-step-extras">
        <div class="card-head">
          <div>
            <span class="step-kicker">Step {stepIndex + 1} of {visibleSteps.length} · Optional</span>
            <h2 id="setup-step-extras">Likes, follows &amp; other devices</h2>
            <p class="setup-card-sub">
              Without this step, you can already browse, search, play music, view playlists, read Liked Songs,
              and use lyrics &amp; Canvas. Connecting your own free Spotify developer app takes about two minutes
              and unlocks writes and remote device control.
            </p>
          </div>
        </div>

        <div class="info-grid">
          <div class="info-box">
            <h3>Already works without this</h3>
            <p>Playback, playlists, albums, artists, search, lyrics, Canvas, and reading your Liked Songs and followed artists.</p>
          </div>
          <div class="info-box">
            <h3>Unlocks with your free developer app</h3>
            <p>Liking songs, following artists &amp; users, and controlling phones, speakers, and other Connect devices from the player bar.</p>
          </div>
        </div>

        <ol class="guide-steps">
          <li>
            <span class="step-num">1</span>
            <div class="guide-body">
              <div class="guide-title">Create a free app in Spotify's Developer Dashboard</div>
              <p>
                Open the
                <button type="button" class="link-more inline-link" onclick={() => openUrl(DASHBOARD_URL).catch(() => {})}>
                  Spotify Developer Dashboard
                </button>,
                log in with the same Premium account, and click <strong>Create app</strong>. Enter any name and description (e.g. <em>Spotifine</em>).
              </p>
            </div>
          </li>
          <li>
            <span class="step-num">2</span>
            <div class="guide-body">
              <div class="guide-title">Add the Redirect URI and enable Web API</div>
              <p>
                Copy this exact Redirect URI, paste it under <strong>Redirect URIs</strong>, click <strong>Add</strong>,
                tick <strong>Web API</strong>, accept the terms, and click <strong>Save</strong>.
              </p>
              <div class="uri-box">
                <code>{REDIRECT_URI}</code>
                <button
                  type="button"
                  class="pill sm"
                  class:on={uriCopied}
                  onclick={copyRedirect}
                >
                  <Icon name={uriCopied ? "check" : "copy"} size={13} />
                  {uriCopied ? "Copied" : "Copy URI"}
                </button>
              </div>
            </div>
          </li>
          <li class:done={extrasConnected}>
            <span class="step-num">
              {#if extrasConnected}<Icon name="check" size={12} />{:else}3{/if}
            </span>
            <div class="guide-body">
              <div class="guide-title">Paste only the Client ID, save, and connect</div>
              <p>
                Open your new app's <strong>Settings</strong> on Spotify and copy its <strong>Client ID</strong> (32 characters).
                <strong>Never paste the Client Secret.</strong>
              </p>
              <form class="inline-form" onsubmit={(e) => { e.preventDefault(); if (clientIdDirty) personalAction(() => configurePersonal(clientId)); }}>
                <span class="field setup-field">
                  <input
                    id="setup-client-id"
                    type={clientIdVisible ? "text" : "password"}
                    bind:value={clientId}
                    placeholder="32-character Client ID"
                    autocomplete="off"
                    spellcheck="false"
                    disabled={!signedIn || personalBusy}
                  />
                  <button
                    type="button"
                    class="field-btn"
                    aria-controls="setup-client-id"
                    aria-pressed={clientIdVisible}
                    aria-label={clientIdVisible ? "Hide Client ID" : "Show Client ID"}
                    onclick={() => (clientIdVisible = !clientIdVisible)}
                  >
                    <Icon name={clientIdVisible ? "eye-off" : "eye"} size={14} />
                  </button>
                </span>
                <button type="submit" class="pill" disabled={!signedIn || personalBusy || !clientIdDirty}>
                  Save ID
                </button>
                {#if personal.status?.connected}
                  <button type="button" class="pill" disabled={personalBusy} onclick={() => personalAction(disconnectPersonal)}>
                    Disconnect
                  </button>
                {:else}
                  <button
                    type="button"
                    class="pill accent"
                    disabled={!signedIn || personalBusy || !storedClientId || personal.status?.authorization_pending}
                    onclick={() => personalAction(() => authorizePersonal(false))}
                  >
                    {personal.status?.authorization_pending ? "Waiting for browser…" : "Connect"}
                  </button>
                {/if}
              </form>
              {#if personalError || personal.error}
                <p class="inline-error" role="alert">{personalError || personal.error}</p>
              {/if}
            </div>
          </li>
        </ol>

        {#if extrasConnected}
          <div class="callout ok spread">
            <div class="callout-copy">
              <strong>Device access (optional)</strong>
              <span>
                {#if devicesReady}
                  Enabled — you can control phones, speakers, and other Connect devices from the player bar.
                {:else}
                  Allow one extra Spotify permission to see and control your phones, speakers, and other devices.
                {/if}
              </span>
            </div>
            {#if !personalDevicesAuthorized()}
              <button
                class="pill accent sm"
                disabled={personalBusy || personal.status?.authorization_pending}
                onclick={() => personalAction(allowDevices)}
              >
                Allow devices
              </button>
            {:else}
              <span class="done-badge"><Icon name="check" size={12} />Ready</span>
            {/if}
          </div>
        {/if}

        <div class="step-footer">
          <button class="pill" onclick={() => goToStep(soloistActive ? "soloist" : "playback")}>
            <Icon name="back" size={14} />Back
          </button>
          <div class="action-group">
            {#if !extrasConnected}
              <button class="pill" onclick={() => goToStep("ready")}>
                Skip
              </button>
            {/if}
            <button class="pill accent" disabled={!extrasConnected} onclick={() => goToStep("ready")}>
              Continue
              <Icon name="fwd" size={14} />
            </button>
          </div>
        </div>
      </section>
    {:else}
      <section class="setup-card glass-card" aria-labelledby="setup-step-ready">
        <div class="card-head">
          <div>
            <span class="step-kicker">Step {stepIndex + 1} of {visibleSteps.length} · Preferences</span>
            <h2 id="setup-step-ready">Quick preferences</h2>
            <p class="setup-card-sub">
              Set a few optional defaults before you start. Everything else is in Settings.
            </p>
          </div>
        </div>

        <div class="pref-list">
          <div class="pref-row">
            <div>
              <div class="k">{os === "windows" ? "Start with Windows" : "Launch at login"}</div>
              <div class="d">Open Spotifine Extended automatically when you sign in.</div>
            </div>
            <input
              class="set-check"
              type="checkbox"
              aria-label={os === "windows" ? "Start with Windows" : "Launch at login"}
              checked={appSettings.launch_at_login}
              disabled={!settingsState.loaded || !!prefBusy}
              onchange={(e) => {
                const enabled = e.currentTarget.checked;
                updateQuickPref("launch", () => api.setLaunchAtLogin(enabled), "Could not update launch at login.");
              }}
            />
          </div>

          <div class="pref-row">
            <div>
              <div class="k">Start minimized</div>
              <div class="d">Start quietly in the background without popping up the window.</div>
            </div>
            <input
              class="set-check"
              type="checkbox"
              aria-label="Start minimized"
              checked={appSettings.start_minimized}
              disabled={!settingsState.loaded || !!prefBusy}
              onchange={(e) => {
                const enabled = e.currentTarget.checked;
                updateQuickPref("minimized", () => api.setStartMinimized(enabled), "Could not update start minimized.");
              }}
            />
          </div>

          {#if os === "windows"}
            <div class="pref-row">
              <div>
                <div class="k">Minimize to tray</div>
                <div class="d">Keep the minimized window in the Windows tray instead of the taskbar. Closing still quits.</div>
              </div>
              <input
                class="set-check"
                type="checkbox"
                aria-label="Minimize to tray"
                checked={appSettings.minimize_to_tray}
                disabled={!settingsState.loaded || !!prefBusy}
                onchange={(e) => {
                  const enabled = e.currentTarget.checked;
                  updateQuickPref("tray", () => api.setMinimizeToTray(enabled), "Could not update Minimize to tray.");
                }}
              />
            </div>
          {/if}

          <div class="pref-row">
            <div>
              <div class="k">Animated Canvas</div>
              <div class="d">Show looping Canvas videos in Now Playing. Also enables Canvas on your Spotify account.</div>
            </div>
            <input
              class="set-check"
              type="checkbox"
              aria-label="Animated Canvas"
              checked={appSettings.animated_canvas}
              disabled={!settingsState.loaded || !!prefBusy}
              onchange={(e) => {
                const enabled = e.currentTarget.checked;
                updateQuickPref("canvas", async () => {
                  if (enabled) await api.enableAccountCanvas().catch(() => {});
                  await api.setAnimatedCanvas(enabled);
                }, "Could not update Animated Canvas.");
              }}
            />
          </div>

          {#if !soloistActive}
            <div class="pref-row">
              <div>
                <div class="k">Volume normalization</div>
                <div class="d">Match loudness across tracks using Spotify's loudness tags.</div>
              </div>
              <input
                class="set-check"
                type="checkbox"
                aria-label="Volume normalization"
                checked={appSettings.normalisation}
                disabled={!settingsState.loaded || !!prefBusy}
                onchange={(e) => {
                  const enabled = e.currentTarget.checked;
                  updateQuickPref("normalisation", () => api.setNormalisation(enabled), "Could not update volume normalization.");
                }}
              />
            </div>
          {/if}

          <div class="pref-row">
            <div>
              <div class="k">Audio cache limit</div>
              <div class="d">Shared by Built-in and Soloist. Older cached audio is cleared automatically.</div>
            </div>
            <Select
              label="Audio cache limit"
              options={CACHE_LIMITS}
              value={appSettings?.audio_cache_limit_mb ?? 0}
              disabled={!settingsState.loaded || !!prefBusy}
              onchange={(mb) => {
                if (Number.isFinite(mb)) {
                  updateQuickPref("cache", () => api.setAudioCacheLimit(mb), "Could not update audio cache limit.");
                }
              }}
            />
          </div>

          {#if soloistActive}
            <div class="pref-row">
              <div>
                <div class="k">Streaming quality</div>
                <div class="d">Default is Very high. Lossless requires a Lossless-enabled account.</div>
              </div>
              <Select
                label="Streaming quality"
                options={SOLOIST_QUALITIES}
                value={requestedQuality ?? appSettings?.soloist_audio_quality ?? INITIAL_SOLOIST_QUALITY}
                disabled={!settingsState.loaded || !!prefBusy || !!presentation.name}
                onchange={(quality) => {
                  if (!settingsState.loaded || prefBusy) return;
                  qualityChangedInSetup = true;
                  initialQualitySeq += 1;
                  clearTimeout(initialQualityRetryTimer);
                  initialQualityRetryTimer = 0;
                  initialQualityState = "done";
                  requestedQuality = quality;
                  updateQuickPref(
                    "soloistAudioQuality",
                    async () => {
                      try {
                        await api.setSoloistAudioQuality(quality);
                      } finally {
                        requestedQuality = null;
                      }
                    },
                    "Could not change streaming quality.",
                  );
                }}
              />
            </div>
          {/if}
        </div>

        {#if prefError}
          <p class="inline-error" role="alert">{prefError}</p>
        {/if}

        {#if finishError}
          <p class="inline-error" role="alert">{finishError}</p>
        {/if}

        <div class="step-footer">
          <button class="pill" onclick={() => goToStep("extras")}>
            <Icon name="back" size={14} />Back
          </button>
          <div class="action-group">
            {#if revisited}
              <button class="pill" disabled={finishing} onclick={() => complete("settings")}>
                Back to Settings
              </button>
            {/if}
            <button class="pill accent" disabled={finishing} onclick={() => complete("library")}>
              {finishing ? "Finishing…" : "Start listening"}
            </button>
          </div>
        </div>
      </section>
    {/if}
  </div>
</section>

{#if confirmRepair}
  <ConfirmDialog
    open
    title="Re-pair Spotify Soloist?"
    message={soloistRepairMessage(activeDeviceName)}
    confirmLabel="Re-pair"
    busyLabel="Resetting…"
    busy={soloistBusy === "repair"}
    error={repairError}
    onConfirm={confirmRepairSoloist}
    onCancel={() => { confirmRepair = false; repairError = ""; }}
  />
{/if}

<style>
  .setup-page { padding-bottom: var(--s8); }
  .setup-shell { width: 100%; min-width: 0; display: grid; gap: var(--s5); align-content: start; }

  .setup-head {
    display: flex;
    align-items: flex-start;
    justify-content: space-between;
    gap: var(--s5);
    padding: var(--s3) 0 var(--s1);
  }
  .setup-head-main { min-width: 0; }
  .setup-head-main .page-title { margin-top: var(--s1); }
  .setup-lead { max-width: 96ch; margin-top: var(--s2); color: var(--fg-2); font-size: var(--t-13); line-height: 1.55; }
  .setup-head-actions { flex: none; padding-top: var(--s2); }
  .setup-skip { font-size: var(--t-12); color: var(--fg-2); }
  .setup-skip:hover { color: var(--fg); }

  /* Stepper */
  .stepper {
    display: grid;
    grid-template-columns: repeat(var(--step-count, 5), minmax(0, 1fr));
    gap: var(--s2);
    padding: var(--s2);
    border-radius: var(--r3);
  }
  .stepper-item {
    display: flex;
    align-items: center;
    gap: var(--s3);
    min-width: 0;
    padding: var(--s2) var(--s3);
    border-radius: var(--r2);
    text-align: left;
    color: var(--fg-2);
    transition: background-color var(--d1) var(--ease), color var(--d1) var(--ease), box-shadow var(--d1) var(--ease);
  }
  .stepper-item:hover:not(:disabled) { background: var(--hover); color: var(--fg); }
  .stepper-item:disabled { opacity: 0.42; cursor: not-allowed; }
  .stepper-item.active {
    background: color-mix(in srgb, var(--accent) 14%, var(--raise-2));
    color: var(--fg);
    box-shadow: inset 0 0 0 1px color-mix(in srgb, var(--accent) 48%, transparent), var(--catch);
  }
  .stepper-item.active.done {
    background: color-mix(in srgb, var(--foam) 14%, var(--raise-2));
    box-shadow: inset 0 0 0 1px color-mix(in srgb, var(--foam) 55%, transparent), var(--catch);
  }
  .stepper-badge {
    width: 24px;
    height: 24px;
    flex: none;
    display: grid;
    place-items: center;
    border-radius: var(--rf);
    font-family: var(--font-number);
    font-size: var(--t-11);
    font-weight: var(--w-semi);
    color: var(--fg-2);
    box-shadow: inset 0 0 0 1px var(--line-2);
  }
  .stepper-item.active .stepper-badge {
    background: var(--accent);
    color: var(--accent-ink);
    box-shadow: none;
  }
  .stepper-item.done .stepper-badge {
    color: var(--foam);
    background: color-mix(in srgb, var(--foam) 16%, transparent);
    box-shadow: inset 0 0 0 1px color-mix(in srgb, var(--foam) 48%, transparent);
  }
  .stepper-item.active.done .stepper-badge {
    background: var(--foam);
    color: var(--accent-ink);
    box-shadow: none;
  }
  .stepper-copy { display: flex; flex-direction: column; min-width: 0; gap: 1px; }
  .stepper-copy strong { font-size: var(--t-12); font-weight: var(--w-semi); overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .stepper-copy small { font-size: var(--t-11); color: var(--fg-3); overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .stepper-item.active .stepper-copy small { color: var(--fg-2); }

  /* Card shell */
  .setup-card {
    display: grid;
    gap: var(--s5);
    padding: var(--s6);
    border-radius: var(--r4);
  }
  .card-head {
    display: grid;
  }
  .step-kicker {
    display: inline-block;
    font-family: var(--font-small);
    font-size: var(--t-caps);
    font-weight: var(--w-semi);
    letter-spacing: var(--track-caps);
    text-transform: uppercase;
    color: var(--foam);
  }
  .card-head h2 {
    margin-top: var(--s1);
    font-family: var(--font-display);
    font-size: var(--t-23);
    font-weight: var(--w-bold);
    letter-spacing: -0.015em;
    color: var(--fg);
  }
  .setup-card-sub {
    margin-top: var(--s2);
    max-width: 96ch;
    font-size: var(--t-13);
    line-height: 1.55;
    color: var(--fg-2);
  }
  .setup-card-sub strong { color: var(--fg); font-weight: var(--w-semi); }

  .info-grid {
    display: grid;
    grid-template-columns: repeat(2, minmax(0, 1fr));
    gap: var(--s3);
  }
  .info-box {
    padding: var(--s4);
    border-radius: var(--r3);
    background: var(--raise-1);
    box-shadow: inset 0 0 0 1px var(--line);
  }
  .info-box h3 { font-size: var(--t-12); font-weight: var(--w-semi); color: var(--fg); }
  .info-box p { margin-top: var(--s1); font-size: var(--t-12); line-height: 1.55; color: var(--fg-2); }

  /* Engine selector cards */
  .engine-grid {
    display: grid;
    grid-template-columns: repeat(2, minmax(0, 1fr));
    gap: var(--s4);
  }
  .engine-card {
    display: flex;
    flex-direction: column;
    gap: var(--s4);
    padding: var(--s5);
    border-radius: var(--r3);
    text-align: left;
    background: var(--raise-1);
    box-shadow: inset 0 0 0 1px var(--line-2);
    transition: background-color var(--d1) var(--ease), box-shadow var(--d1) var(--ease);
  }
  .engine-card:hover:not(:disabled) { background: var(--raise-2); }
  .engine-card.selected {
    background: color-mix(in srgb, var(--accent) 9%, var(--raise-2));
    box-shadow: inset 0 0 0 1.5px color-mix(in srgb, var(--accent) 68%, transparent), var(--catch);
  }
  .engine-card.unavailable { opacity: 0.55; }
  .engine-top { display: flex; align-items: flex-start; justify-content: space-between; gap: var(--s3); }
  .engine-title-wrap { display: flex; align-items: center; gap: var(--s3); min-width: 0; }
  .engine-icon {
    width: 36px;
    height: 36px;
    flex: none;
    display: grid;
    place-items: center;
    border-radius: var(--r2);
    background: var(--raise-2);
    color: var(--fg-1);
    box-shadow: inset 0 0 0 1px var(--line-2);
  }
  .engine-card.selected .engine-icon {
    color: var(--foam);
    background: color-mix(in srgb, var(--foam) 14%, transparent);
    box-shadow: inset 0 0 0 1px color-mix(in srgb, var(--foam) 38%, transparent);
  }
  .engine-title { font-size: var(--t-15); font-weight: var(--w-semi); color: var(--fg); }
  .engine-meta { font-size: var(--t-11); color: var(--fg-2); }
  .engine-badges { display: flex; align-items: center; gap: var(--s2); flex: none; }
  .badge.default {
    padding: 2px 8px;
    border-radius: var(--rf);
    font-size: var(--t-11);
    font-weight: var(--w-semi);
    color: var(--accent-ink);
    background: var(--accent);
  }
  .radio-dot {
    width: 20px;
    height: 20px;
    border-radius: var(--rf);
    display: grid;
    place-items: center;
    box-shadow: inset 0 0 0 1.5px var(--line-2);
    color: var(--accent-ink);
  }
  .radio-dot.on { background: var(--accent); box-shadow: none; }
  .engine-desc { font-size: var(--t-12); line-height: 1.55; color: var(--fg-2); }

  .pc-block { display: grid; gap: var(--s2); }
  .pc-label {
    font-family: var(--font-small);
    font-size: var(--t-caps);
    font-weight: var(--w-semi);
    letter-spacing: var(--track-caps);
    text-transform: uppercase;
  }
  .pc-label.pro { color: var(--foam); }
  .pc-label.con { color: var(--rose-ink); }
  .pc-label.note { color: var(--fg-3); }
  .pc-list { list-style: none; margin: 0; padding: 0; display: grid; gap: 6px; font-size: var(--t-12); line-height: 1.45; }
  .pc-list li { display: flex; align-items: flex-start; gap: var(--s2); color: var(--fg-1); }
  .pc-list li :global(.icon) { flex: none; margin-top: 2px; }
  .pc-list.pro li :global(.icon) { color: var(--foam); }
  .pc-list.con li :global(.icon) { color: var(--rose-ink); }
  .pc-list.note li { color: var(--fg-2); }
  .pc-list.note .bullet { width: 5px; height: 5px; margin: 7px 4px 0 4px; flex: none; border-radius: 50%; background: var(--fg-3); }

  /* Guided steps */
  .guide-steps { list-style: none; margin: 0; padding: 0; display: grid; gap: var(--s4); }
  .guide-steps li {
    display: flex;
    align-items: flex-start;
    gap: var(--s3);
    padding-bottom: var(--s4);
    border-bottom: 1px solid var(--line);
  }
  .guide-steps li:last-child { padding-bottom: 0; border-bottom: none; }
  .step-num {
    width: 24px;
    height: 24px;
    flex: none;
    margin-top: 1px;
    display: grid;
    place-items: center;
    border-radius: var(--rf);
    font-family: var(--font-number);
    font-size: var(--t-11);
    font-weight: var(--w-semi);
    color: var(--fg-2);
    box-shadow: inset 0 0 0 1px var(--line-2);
  }
  .guide-steps li.done .step-num {
    color: var(--foam);
    background: color-mix(in srgb, var(--foam) 14%, transparent);
    box-shadow: inset 0 0 0 1px color-mix(in srgb, var(--foam) 44%, transparent);
  }
  .guide-body { flex: 1; min-width: 0; display: grid; gap: var(--s2); }
  .guide-title { font-size: var(--t-13); font-weight: var(--w-semi); color: var(--fg); }
  .guide-body p { font-size: var(--t-12); line-height: 1.55; color: var(--fg-2); max-width: 96ch; }
  .guide-body strong { color: var(--fg); font-weight: var(--w-semi); }

  /* Soloist pairing flow */
  .pair-flow {
    display: grid;
    grid-template-columns: repeat(4, minmax(0, 1fr));
    gap: var(--s2);
    margin-top: 2px;
  }
  .pair-tile {
    display: grid;
    align-content: start;
    gap: 5px;
    padding: var(--s3);
    border-radius: var(--r2);
    background: var(--raise-1);
    box-shadow: inset 0 0 0 1px var(--line-2);
  }
  .setup-card.paired {
    box-shadow: inset 0 0 0 1px color-mix(in srgb, var(--foam) 42%, transparent), var(--catch);
  }
  .pair-tile.highlight {
    background: color-mix(in srgb, var(--accent) 10%, var(--raise-2));
    box-shadow: inset 0 0 0 1px color-mix(in srgb, var(--accent) 48%, transparent);
  }
  .pair-tile.paired {
    background: color-mix(in srgb, var(--foam) 10%, var(--raise-2));
    box-shadow: inset 0 0 0 1px color-mix(in srgb, var(--foam) 42%, transparent);
  }
  .pair-icon {
    width: 28px;
    height: 28px;
    display: grid;
    place-items: center;
    border-radius: var(--r1);
    color: var(--fg-1);
    background: var(--raise-2);
    box-shadow: inset 0 0 0 1px var(--line);
    margin-bottom: 2px;
  }
  .pair-tile.highlight .pair-icon,
  .pair-tile.paired .pair-icon {
    color: var(--foam);
    background: color-mix(in srgb, var(--foam) 16%, transparent);
    box-shadow: inset 0 0 0 1px color-mix(in srgb, var(--foam) 44%, transparent);
  }
  .pair-tile strong { font-size: var(--t-12); font-weight: var(--w-semi); color: var(--fg); }
  .pair-tile > span:last-child { font-size: var(--t-11); line-height: 1.4; color: var(--fg-2); }

  .pair-success {
    display: flex;
    align-items: center;
    gap: var(--s3);
    padding: var(--s3) var(--s4);
    border-radius: var(--r3);
    background: color-mix(in srgb, var(--foam) 16%, transparent);
    box-shadow:
      inset 0 0 0 1.5px color-mix(in srgb, var(--foam) 58%, transparent),
      0 0 24px color-mix(in srgb, var(--foam) 16%, transparent);
    animation: pair-pop 320ms var(--ease);
  }
  .pair-success-icon {
    width: 36px;
    height: 36px;
    flex: none;
    display: grid;
    place-items: center;
    border-radius: var(--rf);
    background: var(--foam);
    color: var(--accent-ink);
  }
  .pair-success-copy { display: grid; gap: 2px; min-width: 0; }
  .pair-success-copy strong { font-size: var(--t-13); font-weight: var(--w-bold); color: var(--fg); }
  .pair-success-copy span { font-size: var(--t-12); color: var(--fg-1); }
  .pair-success-copy span strong { font-size: inherit; font-weight: var(--w-semi); }
  @keyframes pair-pop {
    from { opacity: 0; transform: translateY(4px) scale(0.985); }
    to { opacity: 1; transform: translateY(0) scale(1); }
  }
  @media (prefers-reduced-motion: reduce) {
    .pair-success { animation: none; }
  }

  .pair-live {
    display: flex;
    align-items: center;
    gap: var(--s2);
    padding: var(--s2) var(--s3);
    border-radius: var(--r2);
    font-size: var(--t-12);
    color: var(--fg-2);
    background: rgb(0 0 0 / 0.18);
    box-shadow: inset 0 0 0 1px var(--line);
  }
  .pair-live .status-dot { width: 7px; height: 7px; flex: none; border-radius: 50%; background: var(--fg-3); }
  .pair-live.pending { color: var(--fg); }
  .pair-live.pending .status-dot { background: var(--gold); }
  .pair-live.bad { color: var(--love); }
  .pair-live.bad .status-dot { background: var(--love); }

  .troubleshoot {
    border-radius: var(--r3);
    background: rgb(0 0 0 / 0.16);
    box-shadow: inset 0 0 0 1px var(--line);
    padding: var(--s3) var(--s4);
  }
  .troubleshoot summary {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: var(--s3);
    cursor: pointer;
    list-style: none;
    font-size: var(--t-12);
    font-weight: var(--w-semi);
    color: var(--fg-1);
  }
  .troubleshoot summary::-webkit-details-marker { display: none; }
  .troubleshoot summary:hover { color: var(--fg); }
  .trouble-caret { color: var(--fg-3); transition: transform var(--d1) var(--ease); }
  .troubleshoot[open] .trouble-caret { transform: rotate(180deg); }
  .trouble-list {
    margin: var(--s3) 0 0;
    padding-left: 18px;
    display: grid;
    gap: 6px;
    font-size: var(--t-12);
    line-height: 1.5;
    color: var(--fg-2);
  }
  .trouble-list strong { color: var(--fg); font-weight: var(--w-semi); }

  .inline-form { display: flex; flex-wrap: wrap; align-items: center; gap: var(--s2); margin-top: 2px; }
  .field-label { font-size: var(--t-12); color: var(--fg-2); }
  .setup-field { flex: 1 1 260px; max-width: 480px; min-width: 0; height: 34px; }
  .setup-field.narrow { flex: 0 1 220px; max-width: 240px; }
  .setup-field input { font-family: var(--font-mono); font-size: var(--t-12); }
  .pair-note {
    padding: var(--s2) var(--s3);
    border-radius: var(--r2);
    background: color-mix(in srgb, var(--gold) 10%, transparent);
    box-shadow: inset 0 0 0 1px color-mix(in srgb, var(--gold) 32%, transparent);
    color: var(--fg-1);
    max-width: 96ch;
  }

  .uri-box {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    justify-content: space-between;
    gap: var(--s3);
    padding: var(--s2) var(--s2) var(--s2) var(--s3);
    border-radius: var(--r2);
    background: rgb(0 0 0 / 0.28);
    border: 1px solid var(--line-2);
  }
  .uri-box code { font-family: var(--font-mono); font-size: var(--t-12); color: var(--fg); user-select: all; overflow-wrap: anywhere; }

  .inline-link { font-size: inherit; color: var(--fg); text-decoration: underline; text-decoration-color: var(--line-2); text-underline-offset: 3px; }
  .inline-link:hover { text-decoration-color: currentColor; }

  .callout {
    display: flex;
    align-items: center;
    gap: var(--s3);
    padding: var(--s3) var(--s4);
    border-radius: var(--r3);
    font-size: var(--t-12);
    line-height: 1.5;
    color: var(--fg-1);
    background: var(--raise-1);
    box-shadow: inset 0 0 0 1px var(--line-2);
  }
  .callout.ok {
    background: color-mix(in srgb, var(--foam) 9%, transparent);
    box-shadow: inset 0 0 0 1px color-mix(in srgb, var(--foam) 32%, transparent);
  }
  .callout.ok :global(.icon) { color: var(--foam); flex: none; }
  .callout.warn {
    background: color-mix(in srgb, var(--gold) 10%, transparent);
    box-shadow: inset 0 0 0 1px color-mix(in srgb, var(--gold) 32%, transparent);
    justify-content: space-between;
    flex-wrap: wrap;
  }
  .callout.spread { justify-content: space-between; flex-wrap: wrap; }
  .callout-copy { display: grid; gap: 2px; min-width: 0; }
  .callout-copy strong { color: var(--fg); font-weight: var(--w-semi); }
  .callout-copy span { color: var(--fg-2); }
  .done-badge { display: inline-flex; align-items: center; gap: 5px; font-size: var(--t-11); font-weight: var(--w-semi); color: var(--foam); }

  /* Quick preferences */
  .pref-list { display: grid; }
  .pref-row {
    display: grid;
    grid-template-columns: minmax(0, 1fr) auto;
    align-items: center;
    gap: var(--s3) var(--s5);
    padding: var(--s3) 0;
    border-bottom: 1px solid var(--line);
  }
  .pref-row:first-child { padding-top: 0; }
  .pref-row:last-child { padding-bottom: 0; border-bottom: none; }
  .pref-row .k { font-size: var(--t-13); font-weight: var(--w-med); color: var(--fg); }
  .pref-row .d { font-size: var(--t-12); color: var(--fg-2); margin-top: 2px; }

  /* Actions & footer */
  .action-row, .step-footer {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    justify-content: space-between;
    gap: var(--s3);
    padding-top: var(--s3);
    border-top: 1px solid var(--line);
  }
  .action-group { display: flex; flex-wrap: wrap; align-items: center; gap: var(--s3); }
  .done-note { display: inline-flex; align-items: center; gap: var(--s2); font-size: var(--t-13); color: var(--fg-1); }
  .done-note strong { color: var(--fg); font-weight: var(--w-semi); }
  .done-icon {
    width: 22px;
    height: 22px;
    display: grid;
    place-items: center;
    border-radius: var(--rf);
    color: var(--foam);
    background: color-mix(in srgb, var(--foam) 14%, transparent);
  }
  .hint-line { font-size: var(--t-12); line-height: 1.5; color: var(--fg-3); }
  .hint-line strong { color: var(--fg-2); font-weight: var(--w-semi); }
  .note-ok { font-size: var(--t-12); color: var(--foam); }

  @media (max-width: 900px) {
    .pair-flow { grid-template-columns: repeat(2, minmax(0, 1fr)); }
    .stepper { grid-template-columns: repeat(3, minmax(0, 1fr)); }
  }
  @media (max-width: 780px) {
    .stepper { grid-template-columns: repeat(2, minmax(0, 1fr)); }
    .engine-grid, .info-grid { grid-template-columns: 1fr; }
    .setup-head { flex-direction: column; gap: var(--s3); }
    .setup-card { padding: var(--s5); }
  }
  @media (max-width: 520px) {
    .pair-flow { grid-template-columns: 1fr; }
  }
</style>
