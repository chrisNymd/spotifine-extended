import { api, canRequestDj } from "./state.svelte.js";

// One draft and one submission across the player bar, DJ page and fullscreen.
export const djRequest = $state({ surface: null, draft: "", pending: false, sent: false, error: "" });
let session = 0;
let closeTimer;

export function closeDjRequest() {
  clearTimeout(closeTimer);
  djRequest.surface = null;
  djRequest.sent = false;
  djRequest.error = "";
}

export function toggleDjRequest(surface) {
  const opening = djRequest.surface !== surface;
  closeDjRequest();
  if (opening && canRequestDj()) djRequest.surface = surface;
}

export function resetDjRequest() {
  session++;
  closeDjRequest();
  djRequest.draft = "";
  djRequest.pending = false;
}

export async function sendDjRequest(prompt) {
  if (!djRequest.surface || djRequest.pending || djRequest.sent) return;
  const owner = session;
  djRequest.pending = true;
  djRequest.error = "";
  try {
    await api.requestDj(prompt);
    if (owner !== session) return;
    if (prompt === djRequest.draft) djRequest.draft = "";
    if (djRequest.surface) {
      djRequest.sent = true;
      closeTimer = setTimeout(closeDjRequest, 1400);
    }
  } catch (reason) {
    if (owner === session && djRequest.surface) djRequest.error = reason?.message || reason || "unconfirmed";
  } finally {
    if (owner === session) djRequest.pending = false;
  }
}
