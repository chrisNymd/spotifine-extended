<script>
  import { tick, untrack } from "svelte";
  import {
    playback,
    ui,
    navigate,
    openCredits,
    trackCredits,
    loadTrackCredits,
    appSettings,
    settingsState,
    canvasLookups,
    setCanvasPreferCover,
    currentPositionMs,
    playheadEpoch,
    playheadHeartbeat,
    api,
  } from "../lib/state.svelte.js";
  import Cover from "./Cover.svelte";
  import DjMark from "./DjMark.svelte";
  import ArtistLinks from "./ArtistLinks.svelte";
  import TrackMenu from "./TrackMenu.svelte";
  import { AI_DJ_CONTEXT, isDjSegmentUri } from "../lib/dj.js";
  import Icon from "./Icon.svelte";
  import WindowControls from "./WindowControls.svelte";
  import { drawsWindowControls, frame } from "../lib/window-frame.svelte.js";
  import { coverTone } from "../lib/covertone.svelte.js";
  import { haze, watchHazeBackdrop, transparency } from "../lib/ambient.svelte.js";
  import { panel as panelState } from "../lib/panel.svelte.js";
  import { formatTime } from "../lib/time.js";
  import { scrollbar } from "../lib/scrollbar.js";
  import { createCanvasOwner } from "../lib/canvas.js";
  import { createPanelVideoPlacer, floatVideoLayout, roundPanelPixel as round } from "../lib/panel-video.js";
  import { LYRICS_CREDIT, fetchTrackLyrics, lyricLineIndex, nextLyricDelayMs } from "../lib/lyrics.js";

  let { open } = $props();
  let trackMenu;

  const current = $derived(
    playback.current_index >= 0 ? (playback.queue[playback.current_index] ?? null) : null,
  );
  const next = $derived(playback.queue[playback.upcoming?.[0]] ?? null);
  const menuTracks = $derived(open ? [current, next] : null);
  const playCountFormatter = new Intl.NumberFormat();

  const isEpisode = $derived(Boolean(current?.uri?.startsWith("spotify:episode:")));
  const isTrack = $derived(Boolean(current?.uri?.startsWith("spotify:track:")));
  const isDjSegment = $derived(isDjSegmentUri(current?.uri));
  const trackId = (uri) => (uri?.startsWith("spotify:track:") ? uri.slice("spotify:track:".length) : "");
  const canvasTrackKey = $derived(trackId(current?.uri));
  const LYRIC_RAF_LEAD_MS = 24;
  let lyrics = $state.raw([]);
  let lyricsStatus = $state("idle");
  let lyricsSynced = $state(true);
  let activeLyricEl = null;
  let lyricsListEl = $state(null);
  let lyricsTrackKey = "";
  let lyricsAbort = null;
  let currentLyricIndex = $state(-1);

  $effect(() => {
    const rows = lyrics;
    const active = open && !ui.fullscreen && frame.visible && detailsVisible && lyricsSynced && lyricsStatus === "ready" && rows.length > 0;
    if (!active) {
      currentLyricIndex = lyricsSynced ? -1 : 0;
      return;
    }
    playheadEpoch();
    playheadHeartbeat();
    const playing = playback.playing && !playback.buffering;
    const speed = Number(playback.audible_playback_speed) > 0 ? Number(playback.audible_playback_speed) : 1;
    const duration = playback.duration_ms;

    let timer = null;
    let raf = 0;
    let cancelled = false;

    const clearPending = () => {
      if (timer !== null) {
        clearTimeout(timer);
        timer = null;
      }
      if (raf) {
        cancelAnimationFrame(raf);
        raf = 0;
      }
    };

    const scheduleNext = () => {
      clearPending();
      if (cancelled) return;
      const pos = currentPositionMs();
      const index = lyricLineIndex(rows, pos);
      if (currentLyricIndex !== index) currentLyricIndex = index;
      if (!playing) return;
      const delayMs = nextLyricDelayMs(rows, index, pos, speed, duration);
      if (delayMs === null) return;
      if (delayMs <= LYRIC_RAF_LEAD_MS) {
        raf = requestAnimationFrame(onFrame);
      } else {
        timer = setTimeout(() => {
          timer = null;
          if (!cancelled) raf = requestAnimationFrame(onFrame);
        }, Math.floor(delayMs - LYRIC_RAF_LEAD_MS));
      }
    };

    const onFrame = () => {
      raf = 0;
      if (cancelled) return;
      const pos = currentPositionMs();
      const index = lyricLineIndex(rows, pos);
      if (index !== currentLyricIndex) {
        currentLyricIndex = index;
        scheduleNext();
        return;
      }
      const delayMs = nextLyricDelayMs(rows, index, pos, speed, duration);
      if (delayMs === null) return;
      if (delayMs <= LYRIC_RAF_LEAD_MS + 8) {
        raf = requestAnimationFrame(onFrame);
      } else {
        scheduleNext();
      }
    };

    untrack(scheduleNext);
    return () => {
      cancelled = true;
      clearPending();
    };
  });

  function markActiveLyric(node, active) {
    if (active) activeLyricEl = node;
    return {
      update(next) {
        if (activeLyricEl === node) activeLyricEl = null;
        active = next;
        if (active) activeLyricEl = node;
      },
      destroy() { if (activeLyricEl === node) activeLyricEl = null; },
    };
  }

  function seekLyric(position) {
    if (lyricsSynced) {
      const duration = current?.duration_ms > 0 ? current.duration_ms : position;
      api.seek(Math.min(duration, Math.max(0, Math.round(position)))).catch(() => {});
    }
  }

  function playNext() {
    const index = playback.upcoming?.[0];
    if (index == null || next?.unavailable) return;
    if (playback.context === AI_DJ_CONTEXT) api.next().catch(() => {});
    else api.playQueueIndex(index).catch(() => {});
  }

  $effect(() => () => {
    lyricsAbort?.abort();
    lyricsAbort = null;
  });

  $effect(() => {
    if (!open || ui.fullscreen || !frame.visible || !detailsVisible || !lyricsSynced || lyricsStatus !== "ready") return;
    const index = currentLyricIndex;
    let live = true;
    tick().then(() => {
      if (!live || index !== currentLyricIndex || !activeLyricEl || !lyricsListEl) return;
      const listRect = lyricsListEl.getBoundingClientRect();
      const lineRect = activeLyricEl.getBoundingClientRect();
      const lineTop = lyricsListEl.scrollTop + lineRect.top - listRect.top;
      const centeredTop = lineTop - (lyricsListEl.clientHeight - activeLyricEl.offsetHeight) / 2;
      lyricsListEl.scrollTo({ top: Math.max(0, centeredTop), behavior: "smooth" });
    });
    return () => { live = false; };
  });

  $effect(() => {
    const track = current;
    const key = track?.uri || "";
    const eligible = isTrack && !isDjSegment && Boolean(track?.name) && Boolean(track.artist_names?.length);
    if (!eligible) {
      lyricsAbort?.abort();
      lyricsAbort = null;
      lyricsTrackKey = "";
      lyrics = [];
      lyricsSynced = true;
      lyricsStatus = "idle";
      return;
    }
    if (key !== lyricsTrackKey) {
      lyricsAbort?.abort();
      lyricsAbort = null;
      lyricsTrackKey = key;
      lyrics = [];
      lyricsSynced = true;
      lyricsStatus = "idle";
    }
    if (!open || ui.fullscreen || !frame.visible || !detailsVisible || lyricsStatus !== "idle") return;

    const controller = new AbortController();
    lyricsAbort = controller;
    lyricsStatus = "loading";
    fetchTrackLyrics(track, controller.signal).then((result) => {
      if (controller.signal.aborted || lyricsTrackKey !== key) return;
      lyrics = result.rows;
      lyricsSynced = result.synced;
      lyricsStatus = result.status;
    }).catch(() => {
      if (!controller.signal.aborted && lyricsTrackKey === key) lyricsStatus = "missing";
    }).finally(() => {
      if (lyricsAbort === controller) lyricsAbort = null;
    });
  });
  const aheadKey = $derived(trackId(playback.preload_uri));
  const recordCover = $derived(current && {
    src: current.cover_url,
    id: current.album_id || current.uri,
    name: current.album_name || current.name,
  });

  let canvasUrl = $state("");
  let hazeSource = $state("cover");
  let warmUrl = $state("");
  let shown = $state.raw({ loop: "", cover: null, swap: false });
  let leavingCover = $state.raw(null);
  const artCover = $derived(leavingCover ?? (videoShown ? null : shown.cover));
  const heroCover = $derived(artCover ?? shown.cover ?? recordCover);
  let headOver = $state(false);

  let loops = $state.raw({});
  let decodedLoops = $state.raw({});
  const frontEl = $derived(loops[shown.loop] ?? null);
  let panelEl = $state(null);
  let scrollEl = $state(null);
  let detailsEl = $state(null);
  let headSentinel = $state(null);

  const videoShown = $derived(Boolean(shown.loop) && canvasEnabled);
  const canvasEnabled = $derived(
    settingsState.loaded && appSettings.animated_canvas && !frame.reducedMotion && !ui.canvasPreferCover,
  );
  const canSwap = $derived(
    Boolean(current) && isTrack && !isDjSegment && settingsState.loaded && appSettings.animated_canvas && !frame.reducedMotion
    && (shown.swap || ui.canvasPreferCover),
  );

  $effect(() => {
    ui.immersive = open && !ui.fullscreen && videoShown;
  });
  $effect(() => () => {
    ui.immersive = false;
    haze.video = null;
    haze.anchor = null;
    haze.awaiting = false;
    releaseOffscreenCanvases();
  });

  // Hold the previous picture and haze across a bounded Canvas decision so each change fades once.
  const canvasOwner = createCanvasOwner({
    lookups: canvasLookups,
    decoded: (source) => (loops[source]?.readyState ?? 0) >= 2,
    changed: (picture) => {
      canvasUrl = picture.url;
      hazeSource = picture.haze;
      warmUrl = picture.warm;
      const next = picture.shown;
      if (next.loop !== shown.loop) {
        clearTimeout(leaveTimer);
        leaving = shown.loop;
        leavingUnder = Boolean(next.loop);
        leavingCover = next.loop && !shown.loop ? shown.cover : null;
        leaveTimer = leaving || leavingCover ? setTimeout(() => {
          leaving = "";
          leavingCover = null;
          leaveTimer = 0;
        }, CROSSFADE_MS) : 0;
      }
      shown = next;
      haze.awaiting = open && !ui.fullscreen && picture.haze === "hold";
    },
  });
  $effect(() => {
    const update = {
      key: canvasTrackKey,
      cover: recordCover,
      enabled: canvasEnabled,
      visible: open && !ui.fullscreen && frame.visible,
      ahead: aheadKey,
      ready: playback.ready === true && playback.auth_state === "ready",
      preferCover: ui.canvasPreferCover,
    };
    untrack(() => canvasOwner.update(update));
  });
  $effect(() => () => canvasOwner.dispose());

  // Outgoing loop stays opaque under an incoming loop (.np-video.under) so haze never bleeds mid-fade.
  const CROSSFADE_MS = 600;
  let leaving = $state("");
  let leavingUnder = $state(false);
  let leaveTimer = 0;
  $effect(() => () => clearTimeout(leaveTimer));
  const sources = $derived(
    open && !ui.fullscreen && frame.visible && canvasEnabled
      ? [...new Set([leaving, shown.loop, canvasUrl, warmUrl])].filter(Boolean)
      : [],
  );

  // Unload removed video elements immediately to release hardware decoders.
  function holdLoop(node, source) {
    loops = { ...loops, [source]: node };
    if (node.readyState >= 2) decodedLoops = { ...decodedLoops, [source]: node };
    return {
      destroy() {
        if (loops[source] === node) {
          const { [source]: _, ...rest } = loops;
          loops = rest;
        }
        if (decodedLoops[source] === node) {
          const { [source]: _, ...rest } = decodedLoops;
          decodedLoops = rest;
        }
        node.pause();
        node.removeAttribute("src");
        node.load();
      },
    };
  }

  function handleCanvasReady(event) {
    const source = event.currentTarget.getAttribute("src");
    if (source && decodedLoops[source] !== event.currentTarget) {
      decodedLoops = { ...decodedLoops, [source]: event.currentTarget };
    }
    canvasOwner.arrive(source);
  }

  function handleCanvasError(event) {
    if (event.currentTarget.error?.code === MediaError.MEDIA_ERR_ABORTED) return;
    canvasOwner.fail(event.currentTarget.getAttribute("src"));
  }

  function swapSurface() {
    setCanvasPreferCover(!ui.canvasPreferCover);
  }

  function openAlbum(event) {
    if (event.type === "keydown" && event.key !== "Enter" && event.key !== " ") return;
    event.preventDefault();
    if (isDjSegment) navigate("dj");
    else if (current?.album_id) navigate(isEpisode ? "show" : "album", current.album_id);
  }

  const canvasPlaying = $derived(open && !ui.fullscreen && videoShown && frame.visible
    && (ui.windowFocused || appSettings.canvas_background_playback) && playback.playing);

  $effect(() => {
    const front = frontEl;
    const playing = canvasPlaying;
    for (const video of Object.values(loops)) {
      if (video === front && playing) {
        if (video.paused) video.play().catch(() => {});
      } else if (!video.paused) {
        video.pause();
      }
    }
  });

  $effect(() => {
    const readyEl = frontEl && decodedLoops[shown.loop] === frontEl ? frontEl : null;
    haze.video = open && !ui.fullscreen && hazeSource === "video" && canvasUrl && shown.loop === canvasUrl ? readyEl : null;
  });

  const placeLoop = createPanelVideoPlacer();

  let stageEl = $state(null);
  let detailsCanvas = $state(null);
  let detailsVisible = $state(false);
  let edgeEls = $state([null, null, null, null]);
  let floatLayout = $state.raw(null);
  let panelMetrics = $state.raw(null);
  let panelCssHeight = -1;
  let lastVideoFit = null;
  let hazeBackdrop = null;

  const DISSOLVE_STOPS = [
    [0, 0], [0.15, 0.06], [0.3, 0.22], [0.5, 0.5], [0.7, 0.78], [0.85, 0.94], [1, 1],
  ];
  const edgeMaskCanvases = [null, null, null, null];
  let edgeMaskCache = null;
  let detailsScratch = null;
  let detailsOffsetTop = 0;

  function drawHazeSlice(ctx, dx, dy, dw, dh, winX, winY, winW, winH) {
    const src = hazeBackdrop?.canvas;
    const vw = window.innerWidth || 1;
    const vh = window.innerHeight || 1;
    if (src && src.width > 0 && src.height > 0) {
      const slide = hazeBackdrop.shift;
      const k = slide ? slide.stretch : 1;
      const x0 = slide ? slide.edge - slide.from * k : 0;
      const scaleX = src.width / (vw * k);
      const scaleY = src.height / vh;
      const sx = Math.max(0, Math.min(src.width, (winX - x0) * scaleX));
      const sy = Math.max(0, Math.min(src.height, winY * scaleY));
      const sw = Math.max(1, Math.min(src.width - sx, winW * scaleX));
      const sh = Math.max(1, Math.min(src.height - sy, winH * scaleY));
      ctx.drawImage(src, sx, sy, sw, sh, dx, dy, dw, dh);
      return;
    }
    ctx.fillStyle = "#09090b";
    ctx.fillRect(dx, dy, dw, dh);
  }

  function addRampStops(grad, from, to, invert = false) {
    for (const [t, alpha] of DISSOLVE_STOPS) {
      const pos = from + (to - from) * t;
      grad.addColorStop(Math.min(1, Math.max(0, pos)), `rgb(0 0 0 / ${invert ? 1 - alpha : alpha})`);
    }
  }

  // Paint 4 static (1 - α_x * α_y) ambient haze overlay strips so <video> stays unmasked.
  function paintEdgeStrips() {
    const layout = floatLayout;
    const box = panelMetrics;
    if (!layout || !box) {
      edgeMaskCache = null;
      return;
    }
    const scale = Math.min(frame.dpr, 1.5);
    const { width, height, x0, x1, y0, y1, floatX, floatY, dx, dy } = layout;

    if (edgeMaskCache?.layout !== layout || edgeMaskCache.scale !== scale) {
      const vw = Math.max(0, x1 - x0);
      const midTop = floatY ? y0 + dy : y0;
      const midH = Math.max(0, (floatY ? y1 - dy : y1) - midTop);
      const topStart = Math.max(0, y0 - 1);
      const botStart = floatY ? Math.max(0, y1 - dy) : 0;
      const leftStart = Math.max(0, x0 - 1);
      const rightStart = floatX ? Math.max(0, x1 - dx) : 0;

      const specs = [
        floatY && { x: x0, y: topStart, w: vw, h: Math.max(0, y0 + dy - topStart), horiz: true, start: true, pad: y0 - topStart },
        floatY && { x: x0, y: botStart, w: vw, h: Math.max(0, Math.min(height, y1 + 1) - botStart), horiz: true, start: false },
        floatX && { x: leftStart, y: midTop, w: Math.max(0, x0 + dx - leftStart), h: midH, horiz: false, start: true, pad: x0 - leftStart },
        floatX && { x: rightStart, y: midTop, w: Math.max(0, Math.min(width, x1 + 1) - rightStart), h: midH, horiz: false, start: false },
      ];

      for (let i = 0; i < 4; i++) {
        const spec = specs[i];
        if (!spec || spec.w <= 0 || spec.h <= 0) continue;
        const W = Math.max(1, Math.round(spec.w * scale));
        const H = Math.max(1, Math.round(spec.h * scale));
        spec.W = W;
        spec.H = H;
        const mask = (edgeMaskCanvases[i] ??= document.createElement("canvas"));
        if (mask.width !== W) mask.width = W;
        if (mask.height !== H) mask.height = H;
        const m = mask.getContext("2d");
        if (!m) continue;

        m.setTransform(1, 0, 0, 1, 0, 0);
        m.globalCompositeOperation = "source-over";
        m.clearRect(0, 0, W, H);
        const k = spec.horiz ? H / spec.h : W / spec.w;
        const span = spec.horiz ? dy : dx;
        const [a, b] = spec.start ? [spec.pad * k, (spec.pad + span) * k] : [span * k, 0];
        const g = spec.horiz ? m.createLinearGradient(0, a, 0, b) : m.createLinearGradient(a, 0, b, 0);
        addRampStops(g, 0, 1);
        m.fillStyle = g;
        m.fillRect(0, 0, W, H);

        if (spec.horiz && floatX && dx > 0) {
          const gx = m.createLinearGradient(0, 0, W, 0);
          const fx = Math.min(0.5, dx / spec.w);
          addRampStops(gx, 0, fx);
          addRampStops(gx, 1 - fx, 1, true);
          m.globalCompositeOperation = "destination-in";
          m.fillStyle = gx;
          m.fillRect(0, 0, W, H);
        }
      }
      edgeMaskCache = { layout, scale, specs };
    }

    const cache = edgeMaskCache;
    const { specs } = cache;
    const vw = window.innerWidth || 1;
    const vh = window.innerHeight || 1;
    // A publication can reuse the same source canvas, so key blits by the backdrop, not its canvas.
    const repaint = cache.backdrop !== hazeBackdrop || cache.box !== box || cache.vw !== vw || cache.vh !== vh;
    cache.backdrop = hazeBackdrop;
    cache.box = box;
    cache.vw = vw;
    cache.vh = vh;
    for (let i = 0; i < 4; i++) {
      const canvas = edgeEls[i];
      const spec = specs[i];
      if (!canvas) continue;
      if (!spec || spec.w <= 0 || spec.h <= 0) {
        if (!canvas.hidden) canvas.hidden = true;
        continue;
      }
      const mask = edgeMaskCanvases[i];
      if (!mask) continue;
      const { W, H } = spec;
      if (spec.canvas !== canvas) {
        canvas.hidden = false;
        Object.assign(canvas.style, {
          left: `${round(spec.x)}px`,
          top: `${round(spec.y)}px`,
          width: `${round(spec.w)}px`,
          height: `${round(spec.h)}px`,
        });
        if (canvas.width !== W) canvas.width = W;
        if (canvas.height !== H) canvas.height = H;
      } else if (!repaint) continue;
      const ctx = canvas.getContext("2d");
      if (!ctx) continue;

      ctx.setTransform(1, 0, 0, 1, 0, 0);
      ctx.globalCompositeOperation = "copy";
      drawHazeSlice(ctx, 0, 0, W, H, box.left + spec.x, box.top + spec.y, spec.w, spec.h);
      ctx.globalCompositeOperation = "destination-out";
      ctx.drawImage(mask, 0, 0);
      ctx.globalCompositeOperation = "source-over";
      spec.canvas = canvas;
    }
  }

  function measureDetailsOffset() {
    detailsOffsetTop = detailsEl?.offsetTop ?? 0;
  }

  function alignDetailsCanvas() {
    if (!detailsCanvas || !scrollEl || !detailsEl) return;
    detailsCanvas.style.transform = `translate3d(0, ${scrollEl.scrollTop - detailsOffsetTop}px, 0)`;
  }

  // Render frosted details backdrop onto a 96x160 canvas matching --frost-video and --tint-video.
  function paintDetailsBlur(video = frontEl) {
    const canvas = detailsCanvas;
    if (!canvas || !videoShown || !open || !detailsVisible) return;
    const box = panelMetrics;
    const boxW = box?.width || panelEl?.clientWidth || 0;
    const boxH = box?.height || panelEl?.clientHeight || 0;
    if (boxW <= 0 || boxH <= 0) return;

    const cw = 96;
    const ch = Math.max(64, Math.min(200, Math.round((cw * boxH) / boxW)));
    if (canvas.width !== cw) canvas.width = cw;
    if (canvas.height !== ch) canvas.height = ch;
    const ctx = canvas.getContext("2d");
    if (!ctx) return;

    const kx = cw / boxW;
    const ky = ch / boxH;
    const blurPx = Math.max(2, 32 * kx);
    const pad = Math.ceil(blurPx * 2);
    const sw = cw + pad * 2;
    const sh = ch + pad * 2;
    const scratch = (detailsScratch ??= document.createElement("canvas"));
    if (scratch.width !== sw) scratch.width = sw;
    if (scratch.height !== sh) scratch.height = sh;
    const sctx = scratch.getContext("2d");
    if (!sctx) return;

    sctx.setTransform(1, 0, 0, 1, 0, 0);
    sctx.filter = "none";
    drawHazeSlice(sctx, pad, pad, cw, ch, box?.left ?? 0, box?.top ?? 0, boxW, boxH);
    if (video && video.readyState >= 2) {
      const fit = lastVideoFit ?? { sx: 0, sy: 0, w: boxW, h: boxH };
      try {
        sctx.drawImage(video, pad + fit.sx * kx, pad + fit.sy * ky, fit.w * kx, fit.h * ky);
      } catch {
        // Transitional decoder state: keep ambient haze fill until next frame.
      }
    }
    // Clamp outer edges into blur padding so blur() never darkens borders.
    sctx.drawImage(scratch, pad, pad, cw, 1, pad, 0, cw, pad);
    sctx.drawImage(scratch, pad, pad + ch - 1, cw, 1, pad, pad + ch, cw, pad);
    sctx.drawImage(scratch, pad, 0, 1, sh, 0, 0, pad, sh);
    sctx.drawImage(scratch, pad + cw - 1, 0, 1, sh, pad + cw, 0, pad, sh);

    ctx.setTransform(1, 0, 0, 1, 0, 0);
    ctx.clearRect(0, 0, cw, ch);
    ctx.save();
    ctx.filter = `blur(${blurPx.toFixed(1)}px) saturate(2.1) brightness(${videoGain}) brightness(0.21)`;
    ctx.drawImage(scratch, -pad, -pad);
    ctx.restore();
    ctx.fillStyle = "rgb(10 11 14 / 0.18)";
    ctx.fillRect(0, 0, cw, ch);
  }

  function releaseOffscreenCanvases() {
    edgeMaskCache = null;
    hazeBackdrop = null;
    for (let i = 0; i < edgeMaskCanvases.length; i++) {
      const c = edgeMaskCanvases[i];
      if (c) {
        c.width = 0;
        c.height = 0;
        edgeMaskCanvases[i] = null;
      }
    }
    if (detailsScratch) {
      detailsScratch.width = 0;
      detailsScratch.height = 0;
      detailsScratch = null;
    }
  }

  // Panel geometry follows the viewport and shell grid, not the current media.
  function measureCanvas() {
    const panel = panelEl;
    if (!open || !panel || !stageEl) {
      if (!open) {
        haze.anchor = null;
        floatLayout = null;
        lastVideoFit = null;
        releaseOffscreenCanvases();
      }
      panelMetrics = null;
      return;
    }
    const { left, top, width, height } = panel.getBoundingClientRect();
    const vw = window.innerWidth;
    const vh = window.innerHeight;
    const prev = panelMetrics;
    const boxChanged = !prev || prev.width !== width || prev.height !== height ||
      prev.left !== left || prev.top !== top || prev.vw !== vw || prev.vh !== vh;
    if (boxChanged) {
      panelMetrics = { left, top, width, height, vw, vh };
      measureDetailsOffset();
      const cssHeight = round(height);
      if (panelCssHeight !== cssHeight) {
        panelCssHeight = cssHeight;
        panel.style.setProperty("--np-h", `${cssHeight}px`);
      }
    }
    placeCanvas(boxChanged);
  }

  function placeCanvas(boxChanged = false) {
    const box = panelMetrics;
    if (!open || !stageEl || !box) return;
    const dpr = frame.dpr;
    const shownLoop = shown.loop;
    let fit = null;
    for (const source in loops) {
      const placed = placeLoop(loops[source], box.width, box.height, dpr);
      if (source === shownLoop) fit = placed;
    }
    applyCanvasFit(fit, box, boxChanged);
  }

  function handleCanvasSize({ currentTarget: video }) {
    const box = panelMetrics;
    if (!open || !box) return;
    const fit = placeLoop(video, box.width, box.height, frame.dpr);
    if (video === frontEl && fit !== lastVideoFit) applyCanvasFit(fit, box);
  }

  function applyCanvasFit(fit, box, boxChanged = false) {
    const { left, top, width, height, vw } = box;
    const previousFit = lastVideoFit;
    lastVideoFit = fit;
    const fitChanged = previousFit !== fit && (
      previousFit?.w !== fit?.w || previousFit?.h !== fit?.h || previousFit?.sx !== fit?.sx || previousFit?.sy !== fit?.sy
    );
    if (boxChanged || fitChanged) floatLayout = floatVideoLayout(width, height, fit, floatLayout);
    if (detailsVisible && videoShown && (boxChanged || fitChanged)) {
      if (boxChanged) alignDetailsCanvas();
      paintDetailsBlur();
    }

    // Defer haze anchor updates while the panel edge is being dragged (ambient slides instead).
    if (panelState.resizing) return;
    const anchorLeft = left / vw;
    const last = haze.anchor;
    const moved = !last || Math.abs(last.left - anchorLeft) > 0.0005;
    const lastVideo = last?.video;
    if (!fit) {
      if (moved || lastVideo) haze.anchor = { left: anchorLeft, video: null };
      return;
    }
    const x = round(left + Math.max(0, fit.sx));
    const y = round(top + Math.max(0, fit.sy));
    const w = round(Math.min(fit.w, width));
    const h = round(Math.min(fit.h, height));
    if (moved || !lastVideo ||
      Math.abs(lastVideo.x - x) > 0.25 || Math.abs(lastVideo.y - y) > 0.25 ||
      Math.abs(lastVideo.w - w) > 0.25 || Math.abs(lastVideo.h - h) > 0.25) {
      haze.anchor = { left: anchorLeft, video: { x, y, w, h } };
    }
  }

  $effect(() => {
    const panel = panelEl;
    if (!open || !panel || !stageEl) return;
    const measure = () => untrack(measureCanvas);
    const observer = new ResizeObserver(measure);
    observer.observe(panel);
    window.addEventListener("resize", measure);
    return () => {
      observer.disconnect();
      window.removeEventListener("resize", measure);
    };
  });
  $effect(() => {
    open;
    panelEl;
    stageEl;
    frame.dpr;
    panelState.resizing;
    untrack(measureCanvas);
  });
  $effect(() => {
    loops;
    shown.loop;
    untrack(placeCanvas);
  });

  function observeInScroll(target, onChange, options = undefined) {
    const root = scrollEl;
    if (!root || !target) return undefined;
    const observer = new IntersectionObserver(
      ([entry]) => onChange(entry),
      options ? { root, ...options } : { root },
    );
    observer.observe(target);
    return () => observer.disconnect();
  }
  $effect(() => observeInScroll(headSentinel, (entry) => (headOver = !entry.isIntersecting), { rootMargin: "-56px 0px 0px 0px" }));
  $effect(() => {
    if (!open) {
      detailsVisible = false;
      return;
    }
    const stop = observeInScroll(
      detailsEl,
      (entry) => (detailsVisible = entry.isIntersecting && entry.intersectionRect.height > 0),
      { threshold: [0, 0.001] },
    );
    if (!stop) {
      detailsVisible = false;
      return;
    }
    return () => {
      stop();
      detailsVisible = false;
    };
  });
  $effect(() => {
    const details = detailsEl;
    if (!open || !details) return;
    measureDetailsOffset();
    const observer = new ResizeObserver(() => {
      measureDetailsOffset();
      if (detailsVisible && videoShown) alignDetailsCanvas();
    });
    observer.observe(details);
    return () => observer.disconnect();
  });

  $effect(() => {
    if (!open || !videoShown) {
      if (open && !videoShown) {
        floatLayout = null;
        lastVideoFit = null;
        releaseOffscreenCanvases();
      }
      return;
    }
    return watchHazeBackdrop((next) => untrack(() => {
      hazeBackdrop = next;
      paintEdgeStrips();
      if (detailsVisible) paintDetailsBlur();
    }));
  });

  $effect(() => {
    floatLayout;
    panelMetrics;
    frame.dpr;
    edgeEls[0];
    edgeEls[1];
    edgeEls[2];
    edgeEls[3];
    untrack(paintEdgeStrips);
  });

  $effect(() => {
    const root = scrollEl;
    if (!open || !videoShown || !detailsVisible || !root || !detailsCanvas || !detailsEl) return;
    measureDetailsOffset();
    alignDetailsCanvas();
    root.addEventListener("scroll", alignDetailsCanvas, { passive: true });
    return () => root.removeEventListener("scroll", alignDetailsCanvas);
  });

  // Drive the ~96x160 details blur via requestVideoFrameCallback (~15fps) only while visible and playing.
  const DETAILS_BLUR_INTERVAL_MS = 66;
  $effect(() => {
    const video = frontEl;
    const canvas = detailsCanvas;
    const active = open && videoShown && detailsVisible && frame.visible;
    const playing = canvasPlaying;
    void videoGain;
    void decodedLoops[shown.loop];
    if (!active || !canvas || !video) return;
    let lastPaint = 0;
    untrack(() => {
      alignDetailsCanvas();
      paintDetailsBlur(video);
      lastPaint = performance.now();
    });
    if (!playing || typeof video.requestVideoFrameCallback !== "function") return;
    let cancelled = false;
    let handle = 0;
    const step = (now) => {
      handle = 0;
      if (cancelled || !frame.visible) return;
      if (now - lastPaint >= DETAILS_BLUR_INTERVAL_MS) {
        lastPaint = now;
        paintDetailsBlur(video);
      }
      handle = video.requestVideoFrameCallback(step);
    };
    handle = video.requestVideoFrameCallback(step);
    return () => {
      cancelled = true;
      if (handle) video.cancelVideoFrameCallback(handle);
    };
  });

  function revealDetails() {
    const top = (detailsEl?.offsetTop ?? 0) - 72;
    scrollEl?.scrollTo({ top, behavior: frame.reducedMotion ? "instant" : "smooth" });
  }

  $effect(() => {
    const track = current;
    if (open && frame.visible && isTrack) untrack(() => loadTrackCredits(track));
  });

  const PANEL_GROUPS = 3;
  const PANEL_NAMES = 4;
  const groups = $derived(trackCredits.data?.groups ?? []);
  const shownGroups = $derived(groups.slice(0, PANEL_GROUPS));
  const contributorTotal = $derived(
    groups.reduce((sum, g) => sum + (g.contributors?.length ?? 0), 0),
  );

  const tone = $derived(coverTone(heroCover?.src ?? "", heroCover?.id ?? ""));

  // Quantize readability adjustments so minor haze fluctuations never restyle the panel.
  const shade = $derived(Math.round(Math.min(1, Math.max(0, (haze.lightBottom - 0.03) / 0.27)) * 20) / 20);
  const plateAlpha = $derived(Math.round((0.4 + 0.24 * Math.min(1, haze.lightTop / 0.5)) * 50) / 50);
  const VIDEO_GAIN_MAX = 3.3;
  const encoded = (y) => (y <= 0.0031308 ? 12.92 * y : 1.055 * y ** (1 / 2.4) - 0.055);
  const videoGain = $derived.by(() => {
    const brightest = encoded(Math.min(1, Math.max(haze.lightTop, haze.lightBottom)));
    return Math.round(Math.min(VIDEO_GAIN_MAX, Math.max(1, 0.85 / Math.max(brightest, 0.01))) * 10) / 10;
  });
</script>

<aside
  class="np-panel"
  class:video={videoShown}
  bind:this={panelEl}
  aria-label="Now playing details"
  hidden={!open}
  style:--tone-glow={open && frame.visible ? tone.glow : undefined}
  style:--np-shade={shade}
  style:--plate-a={plateAlpha}
  style:--video-gain={videoGain}
>
  {#if current}
    <div class="np-stage" bind:this={stageEl} aria-hidden="true">
      {#each sources as source (source)}
        <video
          class="np-video"
          class:shown={source === shown.loop}
          class:under={source === leaving && leavingUnder}
          use:holdLoop={source}
          src={source}
          crossorigin="anonymous"
          muted
          loop
          playsinline
          preload="auto"
          onloadedmetadata={handleCanvasSize}
          onresize={handleCanvasSize}
          oncanplay={handleCanvasReady}
          onerror={handleCanvasError}
        ></video>
      {/each}
      {#if floatLayout}
        {#each [0, 1, 2, 3] as i (i)}
          <canvas class="np-edge" bind:this={edgeEls[i]} aria-hidden="true"></canvas>
        {/each}
      {/if}
    </div>

    <div class="np-scroll" bind:this={scrollEl} use:scrollbar={{ top: 56 }}>
      <section class="np-hero" role="group" aria-label="Current track"
        oncontextmenu={(event) => trackMenu.open(event, current, 0)}>
        <div class="np-art" class:away={videoShown || !artCover}>
          {#if artCover}
            <div class="np-art-tile">
              {#if isDjSegment && !artCover.src}
                <DjMark fill active={playback.playing} />
              {:else}
                <Cover src={artCover.src} id={artCover.id} name={artCover.name} fill lg />
              {/if}
            </div>
          {/if}
        </div>
        {#if open}
          {#key current.id}
            <div class="np-hero-copy">
              <span class="np-sentinel np-head-line" bind:this={headSentinel} aria-hidden="true"></span>
              {@render identity()}
            </div>
          {/key}
        {/if}
      </section>

      {#if open}
        <div class="np-details" bind:this={detailsEl}>
          <!-- Keep the observed box, but restart the children's entrance animation. -->
          {#key current.id}
          {#if videoShown && !transparency.reduced}
            <div class="np-details-frost" aria-hidden="true">
              <canvas class="np-details-canvas" bind:this={detailsCanvas}></canvas>
            </div>
          {/if}
          {#if current.album_id || current.album_name}
            <button
              class="np-card glass-card np-album"
              disabled={!current.album_id}
              onclick={() => current.album_id && navigate(isEpisode ? "show" : "album", current.album_id)}
            >
              <Cover src={current.cover_url} id={current.album_id || current.uri} name={current.album_name || ""} size={40} />
              <span class="np-album-copy">
                <span class="np-label">{isEpisode ? "Podcast" : "Album"}</span>
                <span class="np-album-name">{current.album_name || (isEpisode ? "Unknown podcast" : "Unknown album")}</span>
              </span>
              {#if current.album_id}<Icon name="fwd" size={13} />{/if}
            </button>
          {/if}

          {#if isTrack && !isDjSegment}
          <section class="np-card glass-card np-lyrics" aria-label="Lyrics">
            <div class="np-section-head">
              <span class="tag">Lyrics</span>
              {#if lyricsStatus === "ready"}
                <span class="np-lyrics-badge">{lyricsSynced ? "Synced" : "Plain"}</span>
              {/if}
            </div>
            {#if lyricsStatus === "loading" || lyricsStatus === "idle"}
              <div class="np-lyrics-state" aria-label="Finding lyrics">
                <span class="skeleton line sm"></span>
                <span class="skeleton line"></span>
              </div>
            {:else if lyricsStatus === "missing"}
              <p class="np-muted">No lyrics available for this track.</p>
            {:else if lyricsStatus === "ready"}
              <div class="np-lyrics-list" bind:this={lyricsListEl}>
                {#if lyricsSynced}
                  {#each lyrics as line, index (`${line.timeMs}:${index}`)}
                    <button
                      class="np-lyric-line"
                      class:active={index === currentLyricIndex}
                      aria-current={index === currentLyricIndex ? "true" : undefined}
                      use:markActiveLyric={index === currentLyricIndex}
                      onclick={() => seekLyric(line.timeMs)}
                    >
                      <span>{line.text}</span>
                    </button>
                  {/each}
                {:else}
                  {#each lyrics as line, index (`plain:${index}`)}
                    <p class="np-plain-lyric">{line.text}</p>
                  {/each}
                {/if}
              </div>
              <small class="lyrics-credit">{LYRICS_CREDIT}</small>
            {/if}
          </section>
          {/if}

          {#if isTrack}
          <section class="np-card glass-card np-credits">
            <div class="np-section-head">
              <span class="tag credit">Credits</span>
              {#if contributorTotal}<span class="np-count tnum">{contributorTotal}</span>{/if}
            </div>

            {#if trackCredits.loading}
              <div class="np-credit-line" aria-label="Loading credits">
                <span class="skeleton line sm"></span>
                <span class="skeleton line"></span>
              </div>
            {:else if trackCredits.error}
              <p class="np-muted">Credits unavailable.</p>
            {:else if shownGroups.length}
              {#each shownGroups as group, groupIndex (`${group.title}-${groupIndex}`)}
                {@const people = group.contributors ?? []}
                {@const shown = people.slice(0, PANEL_NAMES)}
                <div class="np-credit-line">
                  <span class="np-role">{group.title}</span>
                  <p>
                    {shown.map((c) => c.name).join(", ")}{#if people.length > shown.length}<span class="np-more-inline"
                      >&nbsp;+{people.length - shown.length}</span
                    >{/if}
                  </p>
                </div>
              {/each}
              <button class="np-link credit" onclick={() => openCredits(current)}>
                {#if groups.length > PANEL_GROUPS || contributorTotal > shownGroups.reduce((n, g) => n + Math.min(PANEL_NAMES, g.contributors?.length ?? 0), 0)}
                  All {contributorTotal} credits
                {:else}
                  Full credits
                {/if}<Icon name="fwd" size={12} />
              </button>
            {:else}
              <p class="np-muted">No contributors listed for this track.</p>
            {/if}
          </section>
          {/if}

          {#if next}
            <section class="np-card glass-card np-upnext">
              <div class="np-section-head">
                <h3 class="caps">Up next</h3>
                <button class="np-link" onclick={() => navigate("queue")}>Queue<Icon name="fwd" size={12} /></button>
              </div>
              <button
                class="np-next"
                type="button"
                disabled={Boolean(next.unavailable)}
                title={next.unavailable ? "Track unavailable" : `Play ${next.name}`}
                oncontextmenu={(event) => trackMenu.open(event, next, 1)}
                onclick={playNext}
              >
                <Cover src={next.cover_url} id={next.album_id || next.uri} name={next.name} size={38} />
                <span class="np-next-copy">
                  <strong>{next.name}</strong>
                  <span>{(next.artist_names ?? []).join(", ")}</span>
                </span>
              </button>
            </section>
          {/if}
          {/key}
        </div>
      {/if}
    </div>
  {:else}
    <div class="np-empty">
      <p>Nothing playing</p>
      <span>Start a song to see its artwork, artists, album, and credits.</span>
    </div>
  {/if}

  <header class="np-head" class:glass-strip={headOver} data-tauri-drag-region="deep">
    {#if canSwap}
      <button
        class="np-swap glass-plate"
        type="button"
        title={videoShown ? "Show the cover art" : "Show the Canvas animation"}
        onclick={swapSurface}
      >
        <Icon name="swap" size={11} />{videoShown ? "Cover" : "Canvas"}
      </button>
    {/if}
    {#if drawsWindowControls}<WindowControls />{/if}
  </header>
</aside>

<TrackMenu bind:this={trackMenu} source={menuTracks} />

{#snippet identity()}
  <h2 class="np-title">
    {#if isDjSegment}
      <span class="np-title-link" role="link" tabindex="0" title="Go to DJ" onclick={openAlbum} onkeydown={openAlbum}
        >{current.name}</span
      >
    {:else if current.album_id}
      <span class="np-title-link" role="link" tabindex="0" title={isEpisode ? "Go to podcast" : "Go to album"} onclick={openAlbum} onkeydown={openAlbum}
        >{current.name}</span
      >
    {:else}
      {current.name}
    {/if}
  </h2>
  <ArtistLinks class="np-artists" track={current} />
  <div class="np-meta-row">
    <p class="np-meta">
      {#if current.duration_ms}<span class="tnum">{formatTime(current.duration_ms)}</span>{/if}
      {#if current.duration_ms && current.play_count}<span class="np-dot" aria-hidden="true"></span>{/if}
      {#if current.play_count}<span><span class="tnum">{playCountFormatter.format(current.play_count)}</span> plays</span>{/if}
    </p>
    <button class="np-more glass-plate" type="button" title={isEpisode ? "Podcast and up next" : "Album, credits and up next"} onclick={revealDetails}>
      <Icon name="chevron-down" size={15} />
    </button>
  </div>
{/snippet}
