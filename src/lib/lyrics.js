export function parseSyncedLyrics(value) {
  if (typeof value !== "string") return [];
  const rows = [];
  let offset = 0;
  for (const raw of value.split(/\r?\n/)) {
    const line = raw.trim();
    const offsetTag = line.match(/^\[offset:([+-]?\d+)\]$/i);
    if (offsetTag) {
      offset = Number(offsetTag[1]);
      continue;
    }
    const stamps = [...line.matchAll(/\[(\d{1,3}):(\d{2})(?:\.(\d{1,3}))?\]/g)];
    if (!stamps.length) continue;
    const text = line.replace(/\[\d{1,3}:\d{2}(?:\.\d{1,3})?\]/g, "").trim();
    if (!text) continue;
    for (const [, minutes, seconds, fraction = ""] of stamps) {
      const millis = Number(fraction.padEnd(3, "0").slice(0, 3));
      rows.push({
        timeMs: Math.max(0, Number(minutes) * 60_000 + Number(seconds) * 1_000 + millis + offset),
        text,
      });
    }
  }
  return rows.sort((a, b) => a.timeMs - b.timeMs);
}

export function lyricLineIndex(rows, positionMs) {
  let low = 0;
  let high = rows.length;
  while (low < high) {
    const mid = (low + high) >>> 1;
    if (rows[mid].timeMs <= positionMs) low = mid + 1;
    else high = mid;
  }
  return low - 1;
}

/** Milliseconds until the next synced lyric row takes effect, or `null` when none remains. */
export function nextLyricDelayMs(rows, index, positionMs, speed = 1, durationMs = 0) {
  const next = rows[index + 1];
  if (!next) return null;
  if (durationMs > 0 && next.timeMs > durationMs) return null;
  const rate = Number.isFinite(speed) && speed > 0 ? speed : 1;
  return Math.max(0, (next.timeMs - positionMs) / rate);
}
