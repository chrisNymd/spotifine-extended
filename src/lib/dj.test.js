import { afterEach, beforeEach, expect, test } from "bun:test";
import { installStateStub, installTauriMock } from "./test-tauri-mock.js";
import { AI_DJ_CONTEXT, AI_DJ_ID, AI_DJ_URI, DJ_COMMENTARY_URI, djIdeas, isDjSegmentUri } from "./dj.js";

installStateStub();
const {
  api,
  applyPlayback,
  applySession,
  canRequestDj,
  mergePersonalizedPlaylists,
  navigate,
  route,
} = await import("./state.svelte.js");
const { playPlaylistById } = await import("./play.js");
const { djRequest, toggleDjRequest, resetDjRequest, sendDjRequest } = await import("./dj-request.svelte.js");

let mock, requests;
beforeEach(() => {
  mock = installTauriMock();
  requests = mock.requests;
  applyPlayback({ ready: true, auth_state: "ready", username: "dj-user", playing: false });
});
afterEach(() => {
  resetDjRequest();
  applyPlayback({ context: "", current_uri: null, preview: false, output_device_id: "" });
  applySession({ auth_state: "logged_out", username: null });
  mock.restore();
});

test("the DJ panel toggles inline and keeps one draft across surfaces", () => {
  toggleDjRequest("bar");
  expect(djRequest.surface).toBeNull();
  applyPlayback({ context: AI_DJ_CONTEXT, current_uri: "spotify:track:song" });
  toggleDjRequest("bar");
  expect(djRequest.surface).toBe("bar");
  djRequest.draft = "Jazz";
  toggleDjRequest("page");
  expect(djRequest.surface).toBe("page");
  toggleDjRequest("page");
  expect(djRequest.surface).toBeNull();
  toggleDjRequest("fullscreen");
  expect(djRequest.draft).toBe("Jazz");
  resetDjRequest();
  expect(djRequest.draft).toBe("");
  expect(djRequest.surface).toBeNull();
});

test("switching panels cannot send twice or apply an old reply to a new session", async () => {
  applyPlayback({ context: AI_DJ_CONTEXT, current_uri: DJ_COMMENTARY_URI });
  toggleDjRequest("bar");
  djRequest.draft = "Jazz";
  const first = sendDjRequest(djRequest.draft);
  toggleDjRequest("page");
  await sendDjRequest(null);
  expect(requests).toHaveLength(1);
  resetDjRequest();
  toggleDjRequest("bar");
  djRequest.draft = "Pop";
  const second = sendDjRequest(djRequest.draft);
  requests[0].resolve(null);
  await first;
  expect(djRequest.pending).toBe(true);
  expect(djRequest.sent).toBe(false);
  expect(djRequest.draft).toBe("Pop");
  requests[1].reject("unavailable");
  await second;
  expect(djRequest.pending).toBe(false);
  expect(djRequest.error).toBe("unavailable");
  expect(djRequest.draft).toBe("Pop");
});

test("one tap sends the suggestion once, preserving unrelated typed text", async () => {
  applyPlayback({ context: AI_DJ_CONTEXT, current_uri: "spotify:track:song" });
  toggleDjRequest("bar");
  djRequest.draft = "For later";
  const pending = sendDjRequest("More jazz");
  await sendDjRequest("More jazz");
  expect(requests).toHaveLength(1);
  expect(requests[0].args.prompt).toBe("More jazz");
  requests[0].resolve(null);
  await pending;
  expect(djRequest.sent).toBe(true);
  expect(djRequest.draft).toBe("For later");
});

test("DJ ideas keep Spotify suggestions first and fill missing cards with local examples", () => {
  const ideas = djIdeas(["  Jazz  ", "", "Jazz", "a".repeat(501)], "Band", true);
  expect(ideas).toHaveLength(3);
  expect(ideas[0]).toBe("Jazz");
  expect(ideas[1]).toContain("Band");
  expect(djIdeas([], "", false)).toHaveLength(3);
  expect(djIdeas(["A", "B", "C", "D"])).toEqual(["A", "B", "C"]);
});

test("DJ requests are scoped to a signed-in DJ session, including commentary", async () => {
  applyPlayback({ context: "playlist:else", current_uri: "spotify:track:song" });
  expect(canRequestDj()).toBe(false);
  expect(await api.djSuggestions()).toEqual([]);
  await expect(api.requestDj("Jazz")).rejects.toThrow("inactive");
  applyPlayback({ context: AI_DJ_CONTEXT, current_uri: DJ_COMMENTARY_URI });
  expect(canRequestDj()).toBe(true);
  applyPlayback({ preview: true });
  expect(canRequestDj()).toBe(false);
  applyPlayback({ preview: false });
  applySession({ auth_state: "logged_out" });
  expect(canRequestDj()).toBe(false);
  expect(requests).toHaveLength(0);
});

test("free text and DJ pick issue a signal for the selected output without restarting DJ", async () => {
  applyPlayback({ context: AI_DJ_CONTEXT, current_uri: "spotify:track:song", output_device_id: "phone" });
  const pending = api.djSuggestions();
  expect(requests[0].command).toBe("dj_suggestions");
  requests[0].resolve(["Jazz"]);
  expect(await pending).toEqual(["Jazz"]);
  for (const invalid of ["  ", undefined, "a".repeat(501)]) {
    await expect(api.requestDj(invalid)).rejects.toThrow("invalid_prompt");
  }
  const text = api.requestDj("  Musik für unterwegs  ");
  expect(requests[1].command).toBe("request_dj");
  expect(requests[1].args).toEqual({ prompt: "Musik für unterwegs", outputDeviceId: "phone" });
  requests[1].resolve(null);
  await text;
  applyPlayback({ output_device_id: "" });
  const pick = api.requestDj(null);
  expect(requests[2].args).toEqual({ prompt: null, outputDeviceId: "" });
  requests[2].reject("unavailable");
  await expect(pick).rejects.toBe("unavailable");
  expect(requests).toHaveLength(3);
});

test("navigating to the AI DJ playlist ID opens the dedicated dj route", () => {
  navigate("playlist", AI_DJ_ID);
  expect(route.name).toBe("dj");
  expect(route.id).toBe(AI_DJ_ID);
});

test("playing the AI DJ card invokes play_dj without calling browse_playlist", async () => {
  const promise = playPlaylistById(AI_DJ_ID);
  expect(requests).toHaveLength(1);
  expect(requests[0].command).toBe("play_dj");
  requests[0].resolve(null);
  await promise;
});

test("mergePersonalizedPlaylists places DJ first in Made for you", () => {
  const merged = mergePersonalizedPlaylists([
    { id: "dm1", name: "Daily Mix 1", owner: "Spotify", owner_id: "spotify" },
  ]);
  expect(merged[0].id).toBe(AI_DJ_ID);
  expect(merged[0].name).toBe("DJ");
  expect(merged[1].id).toBe("dm1");
});

test("isDjSegmentUri matches placeholder, commentary, and Soloist spotify:media URIs", () => {
  expect(isDjSegmentUri(AI_DJ_URI)).toBe(true);
  expect(isDjSegmentUri(DJ_COMMENTARY_URI)).toBe(true);
  expect(isDjSegmentUri("spotify:media:0000000000000000000000")).toBe(true);
  expect(isDjSegmentUri("spotify:media:6oNLSQX8bcAdbCElZYju3v")).toBe(true);
  expect(isDjSegmentUri("spotify:track:0cNkVdFOtpX0BEuxsX5R4j")).toBe(false);
  expect(isDjSegmentUri("")).toBe(false);
});
