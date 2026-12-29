<script>
  import { tick } from "svelte";
  import { listen } from "@tauri-apps/api/event";
  import { session, sessionInvoke, presentation } from "../lib/state.svelte.js";
  import { timer } from "../lib/sleep-timer.svelte.js";
  import { TIMER_PRESETS, remainingTime } from "../lib/sleep-timer.js";
  import Menu from "./Menu.svelte";
  import Icon from "./Icon.svelte";

  let { menuVisible } = $props();
  let deadline = $state(null), custom = $state(), popup = $state(null), button = $state(null);
  let busy = $state(false), error = $state(""), notice = $state("");
  let revision = -1;
  const visible = $derived(timer.display === "always" || (timer.display === "active" && !!deadline));
  const until = $derived(deadline ? new Date(deadline).toLocaleTimeString([], { hour:"2-digit", minute:"2-digit" }) : "");
  const valid = $derived(Number.isInteger(custom) && custom > 0 && custom <= 1440);

  export function available() { return !presentation.name; }
  export function openAt(at, returnTo) {
    popup = { at, returnTo };
    error = "";
    custom = undefined;
  }
  function apply(result) {
    if (!result || result.revision < revision) return;
    revision = result.revision;
    deadline = result.deadline;
    timer.remaining = deadline ? remainingTime(deadline, Date.now()) : "";
  }
  $effect(() => {
    session.accountEpoch;
    revision = -1;
    deadline = null;
    timer.remaining = "";
    popup = null;
    if (!available() || !session.username) return;
    let active = true;
    const changed = listen("sleep-timer-changed", event => { if (active) apply(event.payload); });
    const failed = listen("sleep-timer-error", () => { if (active) notice = "Sleep timer could not pause playback."; });
    changed.then(() => sessionInvoke("get_sleep_timer")).then(value => {
      if (active) apply(value);
    }).catch(() => {});
    return () => {
      active = false;
      changed.then(stop => stop());
      failed.then(stop => stop());
    };
  });
  $effect(() => {
    if (!deadline || !(menuVisible || visible || popup)) return;
    const update = () => timer.remaining = remainingTime(deadline, Date.now());
    update();
    const id = setInterval(update, 1000);
    return () => clearInterval(id);
  });
  $effect(() => {
    if (!notice) return;
    const id = setTimeout(() => notice = "", 4000);
    return () => clearTimeout(id);
  });

  async function set(minutes, extend = false) {
    if (busy) return;
    busy = true;
    error = "";
    const target = popup?.returnTo ?? button;
    try {
      apply(await sessionInvoke("set_sleep_timer", { minutes, extend }));
      notice = deadline ? "Sleep timer set for " + until : "Sleep timer cancelled";
      if (popup) {
        popup = null;
        await tick();
        target?.focus({ preventScroll:true });
      }
    } catch (e) { error = String(e); }
    finally { busy = false; }
  }
</script>

{#if available() && visible}
  <button class="btn-round" class:on={!!deadline} aria-label="Sleep timer"
    aria-expanded={!!popup} title={deadline ? "Sleep timer · " + timer.remaining + " left" : "Sleep timer"}
    bind:this={button} onclick={() => popup ? popup = null : openAt(null, button)}>
    <Icon name="clock" size={17} />
  </button>
{/if}
{#if notice}<div class="timer-notice glass-overlay" role="status">{notice}</div>{/if}
{#if popup}
  <Menu dialog anchor={popup.at ? null : button} at={popup.at} returnTo={popup.returnTo}
    label="Sleep timer" align="end" side="above" onclose={() => popup = null}>
    <div class="timer-content">
      <div class="heading"><strong>Sleep timer</strong><span>{timer.remaining || "Off"}</span></div>
      <p>{deadline ? "Pauses playback at " + until : "Pause playback after…"}</p>
      <div class="choices">
        {#each TIMER_PRESETS as value}
          <button class="pill sm" disabled={busy} onclick={() => set(value)}>{value} min</button>
        {/each}
      </div>
      <form onsubmit={event => { event.preventDefault(); if (valid) set(custom); }}>
        <input aria-label="Custom minutes" title="1–1440 minutes" type="number" placeholder="Custom minutes" min="1" max="1440" step="1" required bind:value={custom}/>
        <button class="pill sm accent" disabled={busy || !valid}>Set</button>
      </form>
      {#if deadline}
        <div class="timer-actions">
          <button class="pill sm" disabled={busy} onclick={() => set(5,true)}>+5 min</button>
          <button class="pill sm" disabled={busy} onclick={() => set(15,true)}>+15 min</button>
          <button class="pill sm" disabled={busy} onclick={() => set(null)}>Cancel timer</button>
        </div>
      {/if}
      {#if error}<p role="alert">{error}</p>{/if}
    </div>
  </Menu>
{/if}

<style>
  .timer-content { display:grid; gap:var(--s3); padding:var(--s3); width:min(300px, calc(100vw - 28px)); font-size:var(--t-13); }
  .heading, form, .timer-actions { display:flex; align-items:center; justify-content:space-between; gap:var(--s1); }
  .heading span { font-variant-numeric:tabular-nums; color:var(--accent); }
  .choices { display:grid; grid-template-columns:repeat(4,1fr); gap:var(--s2); }
  .choices button,.timer-actions button { padding:0 var(--s2); }
  input { flex:1; min-width:0; font-size:var(--t-12); color:var(--fg); padding:var(--s2); background:var(--hover); border:1px solid var(--line-2); border-radius:var(--r2); }
  input:focus { border-color:var(--accent); }
  p { color:var(--fg-2); font-size:var(--t-12); margin:0; }
  [role="alert"] { color:var(--danger); }
  .timer-notice { position:fixed; right:var(--s5); bottom:90px; padding:var(--s3); font-size:var(--t-12); border-radius:var(--r2); z-index:12; }
</style>
