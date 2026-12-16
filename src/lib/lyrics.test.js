import { afterEach, describe, expect, it } from "bun:test";
import { fetchTrackLyrics, lyricLineIndex, nextLyricDelayMs, parseSyncedLyrics } from "./lyrics.js";

const originalFetch = globalThis.fetch;

afterEach(() => {
  globalThis.fetch = originalFetch;
});

describe("synced lyrics", () => {
  it("parses timestamps, offsets, and multiple timestamps on a line", () => {
    const rows = parseSyncedLyrics("[offset:100]\n[00:01.20][00:02.30]Hello\n[00:03.5]World");
    expect(rows).toEqual([
      { timeMs: 1_300, text: "Hello" },
      { timeMs: 2_400, text: "Hello" },
      { timeMs: 3_600, text: "World" },
    ]);
  });

  it("finds the active line without scanning the full song", () => {
    const rows = parseSyncedLyrics("[00:01.00]First\n[00:02.00]Second");
    expect(lyricLineIndex(rows, 1_999)).toBe(0);
    expect(lyricLineIndex(rows, 2_000)).toBe(1);
    expect(lyricLineIndex(rows, 0)).toBe(-1);
  });

  it("computes exact delay to the next lyric line with playback speed and duration bounds", () => {
    const rows = parseSyncedLyrics("[00:01.00]First\n[00:02.50]Second\n[00:05.00]Third");
    expect(nextLyricDelayMs(rows, -1, 250, 1, 4_000)).toBe(750);
    expect(nextLyricDelayMs(rows, 0, 1_500, 2, 4_000)).toBe(500);
    expect(nextLyricDelayMs(rows, 1, 2_500, 1, 4_000)).toBeNull();
    expect(nextLyricDelayMs(rows, 2, 5_000, 1, 6_000)).toBeNull();
  });

  it("caches fetched lyrics per track URI across panels", async () => {
    let calls = 0;
    globalThis.fetch = async () => {
      calls += 1;
      return new Response(JSON.stringify({ syncedLyrics: "[00:01.00]Line one" }), { status: 200 });
    };
    const track = { uri: "spotify:track:cached-1", name: "Song", artist_names: ["Artist"], duration_ms: 120_000 };
    const first = await fetchTrackLyrics(track);
    const second = await fetchTrackLyrics(track);
    expect(calls).toBe(1);
    expect(first).toEqual({ status: "ready", synced: true, rows: [{ timeMs: 1_000, text: "Line one" }] });
    expect(second).toEqual(first);
  });
});
