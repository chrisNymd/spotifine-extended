<script>
  import { onDestroy } from "svelte";
  import { canRequestDj } from "../lib/state.svelte.js";
  import { germanDj } from "../lib/dj.js";
  import { closeDjRequest, djRequest, toggleDjRequest } from "../lib/dj-request.svelte.js";
  import Icon from "./Icon.svelte";

  let { surface } = $props();
  const label = germanDj ? "DJ fragen" : "Ask DJ";
  const expanded = $derived(djRequest.surface === surface);

  onDestroy(() => {
    if (expanded) closeDjRequest();
  });
</script>

{#if canRequestDj()}
  <button
    type="button"
    id="dj-button-{surface}"
    class={surface === "bar" ? "ctl" : surface === "page" ? "pill" : "btn-round fs-dj"}
    class:on={expanded}
    aria-expanded={expanded}
    aria-controls={expanded ? `dj-requests-${surface}` : undefined}
    aria-label={label}
    title={label}
    onclick={() => toggleDjRequest(surface)}
  >
    <svg width={surface === "page" ? 16 : 21} viewBox="0 0 24 24" fill="none"
      stroke="currentColor" stroke-width="1.85" stroke-linecap="round" aria-hidden="true">
      <circle cx="12" cy="12" r="9.25" />
      <path d="M8.5 10.5v3M12 7.5v9M15.5 9.5v5" />
    </svg>
    {#if surface === "page"}
      {label}
      <Icon name={expanded ? "chevron-up" : "chevron-down"} size={14} />
    {/if}
  </button>
{/if}

<style>
  svg { aspect-ratio: 1; flex: none; }
  .fs-dj { color: var(--fg-1); background: rgb(255 255 255 / 0.08); }
  .fs-dj:hover:enabled { color: var(--fg); background: rgb(255 255 255 / 0.16); }
  .fs-dj.on, .pill.on {
    color: var(--accent);
    background: color-mix(in srgb, var(--accent) 15%, var(--raise-1));
  }
</style>
