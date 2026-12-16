import { ui, setFullscreenOpen } from "./state.svelte.js";
import { setWindowFullscreen } from "./window-frame.svelte.js";

export function setFullscreenMode(open) {
  const next = Boolean(open);
  setFullscreenOpen(next);
  void setWindowFullscreen(next);
}

export function toggleFullscreenMode() {
  setFullscreenMode(!ui.fullscreen);
}
