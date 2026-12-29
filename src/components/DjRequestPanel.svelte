<script>
  import { slide } from "svelte/transition";
  import { cubicOut } from "svelte/easing";
  import { api, playback } from "../lib/state.svelte.js";
  import { frame } from "../lib/window-frame.svelte.js";
  import { DJ_PROMPT_LIMIT, djIdeas, germanDj as de, isDjSegmentUri } from "../lib/dj.js";
  import { closeDjRequest, djRequest, sendDjRequest } from "../lib/dj-request.svelte.js";
  import Icon from "./Icon.svelte";

  let { surface } = $props();
  const pick = de ? "Such mir was aus" : "Let DJ pick";
  const sendLabel = de ? "Wunsch senden" : "Send request";
  const errors = {
    inactive: de ? "Starte den DJ auf dem ausgewählten Gerät und versuche es erneut."
      : "Start DJ on the selected device and try again.",
    unavailable: de ? "Spotify nimmt auf diesem Gerät gerade keine DJ-Wünsche an."
      : "Spotify isn't taking DJ requests on this device right now.",
    offline: de ? "Spotify ist gerade nicht erreichbar. Versuch es später erneut."
      : "Can't reach Spotify. Please try again later.",
    unconfirmed: de ? "Keine Bestätigung von Spotify. Hör kurz rein, bevor du den Wunsch erneut sendest."
      : "No confirmation from Spotify. Check the mix before sending again.",
    invalid_prompt: de ? "Gib einen Wunsch mit bis zu 500 Zeichen ein." : "Enter a request of up to 500 characters.",
  };

  let input = $state(null);
  let revealed = $state(false);
  let stripHeight = $state(0);
  let suggestions = $state.raw([]);
  const expanded = $derived(djRequest.surface === surface);
  const busy = $derived(djRequest.pending || djRequest.sent);
  const current = $derived(playback.queue[playback.current_index]);
  const artist = $derived(isDjSegmentUri(playback.current_uri) ? "" : current?.artist_names?.[0]);
  const ideas = $derived(djIdeas(suggestions, artist));

  $effect(() => {
    if (!expanded || busy) return;
    const uri = playback.current_uri;
    suggestions = [];
    if (!uri?.startsWith("spotify:track:")) return;
    let cancelled = false;
    api.djSuggestions().then((items) => {
      if (!cancelled && Array.isArray(items)) suggestions = items;
    }).catch(() => {}); // The local ideas remain available.
    return () => { cancelled = true; };
  });

  $effect(() => {
    if (expanded) input?.focus({ preventScroll: true });
  });

  // The suggestions and status can change the height after the slide finishes.
  $effect(() => {
    if (surface !== "page" || !expanded || !revealed || !stripHeight) return;
    const panel = input?.closest(".dj-requests");
    if (panel?.contains(document.activeElement)) {
      panel.scrollIntoView({ block: "nearest", behavior: frame.reducedMotion ? "instant" : "smooth" });
    }
  });

  function collapse() {
    document.getElementById(`dj-button-${surface}`)?.focus({ preventScroll: true });
    closeDjRequest();
  }

  function submit() {
    if (djRequest.draft.trim()) sendDjRequest(djRequest.draft);
  }
</script>

{#if expanded}
  <section
    id="dj-requests-{surface}"
    class="dj-requests"
    class:dj-bar={surface === "bar"}
    class:dj-fullscreen={surface === "fullscreen"}
    lang={de ? "de" : "en"}
    aria-labelledby="dj-question-{surface}"
    transition:slide={{ duration: frame.reducedMotion ? 0 : 240, easing: cubicOut }}
    onintroend={() => (revealed = true)}
    onoutrostart={() => (revealed = false)}
  >
    <div class="strip" bind:clientHeight={stripHeight}>
      <div class="intro">
        <svg class="wave" viewBox="0 0 220 160" aria-hidden="true">
          <defs>
            <linearGradient id="dj-spectrum-{surface}" x1="0" x2="1" y1="0" y2="1">
              <stop stop-color="#b2ffe5" />
              <stop offset=".38" stop-color="#5becff" />
              <stop offset="1" stop-color="#6497ff" />
            </linearGradient>
          </defs>
          <g fill="none" stroke="url(#dj-spectrum-{surface})" stroke-width="1.25">
            {#each Array(26) as _, i}
              <ellipse cx="110" cy="80" rx={66 - i * 0.6} ry={20 + i * 0.85}
                transform={`rotate(${i * 5 - 55} 110 80)`} opacity={0.45 + i * 0.02} />
            {/each}
          </g>
        </svg>
        <div>
          <div class="brand">Spotify AI DJ</div>
          <h2 id="dj-question-{surface}">{de ? "Was soll ich für dich spielen?" : "What can I play for you?"}</h2>
        </div>
      </div>
      <div class="composer">
        <form onsubmit={(e) => { e.preventDefault(); submit(); }}>
          <textarea
            bind:this={input}
            bind:value={djRequest.draft}
            aria-label={de ? "Musikwunsch" : "Music request"}
            placeholder={de ? "Dein Musikwunsch, z. B. K-Pop zum Tanzen …" : "Ask for a song, a mood or an artist…"}
            rows="1"
            maxlength={DJ_PROMPT_LIMIT}
            readonly={busy}
            oninput={() => (djRequest.error = "")}
            onkeydown={(e) => {
              if (e.key === "Enter" && !e.shiftKey && !e.isComposing) {
                e.preventDefault();
                if (!e.repeat) submit();
              }
            }}
          ></textarea>
          {#if djRequest.draft.length > DJ_PROMPT_LIMIT - 80}
            <span class="tnum">{djRequest.draft.length} / {DJ_PROMPT_LIMIT}</span>
          {/if}
          <button type="submit" class="send" disabled={busy || !djRequest.draft.trim()} aria-label={sendLabel} title={sendLabel}>
            {#if djRequest.sent}
              <Icon name="check" size={18} />
            {:else}
              <svg width="18" height="18" viewBox="0 0 22 22" aria-hidden="true">
                <path d="M11 18V4M5 10l6-6 6 6" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round" />
              </svg>
            {/if}
          </button>
        </form>

        <div class="ideas" aria-label={de ? "Vorschläge" : "Suggestions"} role="group">
          <button type="button" class="pick" disabled={busy} onclick={() => sendDjRequest(null)}>
            <Icon name="shuffle" size={16} /> {pick}
          </button>
          {#each ideas as idea}
            <button type="button" disabled={busy} title={idea} onclick={() => sendDjRequest(idea)}>
              <span>{idea}</span>
              <svg width="14" height="14" viewBox="0 0 16 16" aria-hidden="true">
                <path d="M4 12 12 4m0 7V4H5" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" />
              </svg>
            </button>
          {/each}
        </div>
        <div role="status" class:error={djRequest.error}>
          {#if djRequest.error}{errors[djRequest.error] || errors.unconfirmed}
          {:else if djRequest.sent}{de ? "Anfrage an Spotify gesendet" : "Request sent to Spotify"}
          {:else if djRequest.pending}{de ? "Wunsch wird gesendet …" : "Sending request…"}{/if}
        </div>
      </div>
      <button class="btn-round collapse" aria-label={de ? "Einklappen" : "Collapse"} onclick={collapse}>
        <Icon name={surface === "bar" ? "chevron-down" : "chevron-up"} size={18} />
      </button>
    </div>
  </section>
{/if}

<style>
  .dj-requests { container: requests / inline-size; min-width: 0; scroll-margin-bottom: var(--melt-h); }
  .strip {
    display: grid;
    grid-template-columns: minmax(238px, 26%) 1fr 32px;
    align-items: center;
    gap: var(--s4);
    padding: var(--s4) var(--s4) var(--s4) var(--s5);
    border-radius: var(--r-panel);
    background:
      radial-gradient(ellipse 42% 200% at 2% 20%, #2c8bc536, transparent 90%),
      linear-gradient(110deg, #102641af, #141e2ca1 60%, #14191f88);
    box-shadow: var(--ring);
  }
  .dj-bar .strip {
    border-radius: var(--r-panel) var(--r-panel) 0 0;
    box-shadow: inset 0 -1px var(--line-2);
  }
  .dj-fullscreen { padding-top: var(--s3); }
  .dj-fullscreen .strip { background-color: #080f1ab0; }
  .intro, form, .ideas button { display: flex; align-items: center; }
  .intro { gap: var(--s2); }
  .wave {
    flex: none; width: clamp(72px, 8cqw, 106px); margin-inline: -10px -4px;
    filter: drop-shadow(0 0 8px #52efef54); pointer-events: none;
  }
  .brand { color: var(--accent); font-size: 10px; font-weight: var(--w-bold); text-transform: uppercase; letter-spacing: 0.13em; }
  h2 {
    margin-top: 5px; text-wrap: balance; color: var(--fg);
    font: var(--w-bold) clamp(18px, 1.8cqw, 23px)/1.14 var(--font-display);
    letter-spacing: -0.02em;
  }
  .composer { min-width: 0; }
  form {
    padding: 6px 7px 6px 14px; gap: var(--s2); background: #070d158f;
    box-shadow: inset 0 0 0 1px var(--line-2); border-radius: var(--r3);
  }
  form:focus-within { box-shadow: inset 0 0 0 1px color-mix(in srgb, var(--accent) 70%, transparent); }
  form textarea {
    flex: 1; min-width: 0; user-select: text; resize: none; border: 0; padding: 0; box-shadow: none;
    color: var(--fg); font: inherit; background: transparent; caret-color: var(--accent);
    field-sizing: content; min-height: 1.45em; max-height: 4.35em;
  }
  textarea::placeholder { color: var(--fg-2); }
  .tnum { white-space: nowrap; color: var(--fg-2); font-size: var(--t-11); }
  .send {
    width: 30px; height: 30px; flex: none; display: grid; place-items: center;
    border-radius: var(--rf); background: var(--accent) var(--bead); color: var(--accent-ink);
  }
  .send:hover:enabled { background-color: var(--accent-hi); }
  .send:disabled { opacity: 1; background: var(--raise-1); color: var(--fg-2); }
  .ideas {
    display: grid; grid-template-columns: 0.84fr repeat(3, minmax(0, 1fr));
    gap: var(--s2); margin-top: var(--s2);
  }
  .ideas button {
    min-height: 46px; gap: 7px; padding: 7px 10px; text-align: left;
    font-size: var(--t-12); line-height: 1.3;
    color: var(--fg-1); border-radius: var(--r2);
    background: var(--raise-1); box-shadow: inset 0 0 0 1px var(--line);
    transition: background-color var(--d1) var(--ease), color var(--d1) var(--ease);
  }
  .ideas button span {
    display: -webkit-box; -webkit-line-clamp: 2; -webkit-box-orient: vertical; overflow: hidden; overflow-wrap: anywhere;
  }
  .ideas button svg { flex: none; margin-left: auto; color: var(--fg-3); }
  .ideas .pick { color: var(--accent-hi); background: var(--accent-wash); font-weight: var(--w-semi); }
  .ideas button:hover:enabled { color: var(--fg); background: var(--raise-3); }
  .collapse { align-self: start; margin-top: 5px; }
  [role="status"]:not(:empty) { margin-top: var(--s2); color: var(--accent); font-size: var(--t-12); }
  [role="status"].error { color: var(--rose); }
  @container requests (max-width: 1000px) {
    .strip { grid-template-columns: 1fr 32px; gap: 10px; padding: var(--s3) var(--s4) var(--s4); }
    .intro { gap: var(--s2); }
    .intro > div { display: flex; align-items: baseline; gap: var(--s3); }
    .wave { width: 48px; margin-inline: -6px; }
    h2 { margin: 0; font-size: 18px; }
    .composer { grid-column: 1 / -1; grid-row: 2; }
    .collapse { grid-area: 1 / 2; margin-top: 0; }
  }
  @container requests (max-width: 730px) {
    .ideas { grid-template-columns: repeat(2, minmax(0, 1fr)); }
    .ideas button { min-height: 34px; }
    .intro .brand { display: none; }
    .strip { gap: var(--s2); padding: var(--s3); }
  }
</style>
