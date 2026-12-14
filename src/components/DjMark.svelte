<script>
  let { size = 32, fill = false, active = false, class: cls = "" } = $props();
  const small = $derived(!fill && size <= 56);
</script>

<span
  class="dj-mark {cls}"
  class:sm={small}
  class:active
  style:width={fill ? "100%" : `${size}px`}
  style:height={fill ? "100%" : `${size}px`}
  role="img"
  aria-label="Spotify DJ"
>
  <span class="dj-ring" aria-hidden="true">
    <span class="dj-core"></span>
  </span>
</span>

<style>
  .dj-mark {
    position: relative;
    display: grid;
    place-items: center;
    flex: none;
    overflow: hidden;
    border-radius: var(--r3);
    background:
      radial-gradient(circle at 28% 24%, rgba(76, 178, 255, 0.42), transparent 58%),
      linear-gradient(150deg, #102a46 0%, #0d1f36 42%, #091322 100%);
    box-shadow: var(--ring), 0 18px 40px -16px rgba(46, 148, 255, 0.36);
  }
  .dj-ring {
    position: relative;
    display: grid;
    place-items: center;
    width: 48%;
    height: 48%;
    border-radius: 50%;
    background: radial-gradient(circle, rgba(56, 189, 248, 0.24) 0%, rgba(30, 144, 255, 0.14) 55%, transparent 72%);
    box-shadow:
      inset 0 0 0 2px rgba(125, 211, 252, 0.72),
      0 0 22px -2px rgba(56, 189, 248, 0.55);
  }
  .dj-core {
    width: 48%;
    height: 48%;
    border-radius: 50%;
    background: linear-gradient(135deg, #7dd3fc 0%, #38bdf8 52%, #1d8cf8 100%);
    box-shadow: 0 2px 12px rgba(56, 189, 248, 0.6);
  }
  .dj-mark.active .dj-ring {
    box-shadow:
      inset 0 0 0 2.5px rgba(186, 230, 253, 0.92),
      0 0 28px 2px rgba(56, 189, 248, 0.7);
  }
  .dj-mark.sm {
    border-radius: var(--r1);
    box-shadow: var(--ring);
  }
  .dj-mark.sm .dj-ring {
    width: 56%;
    height: 56%;
  }
</style>
