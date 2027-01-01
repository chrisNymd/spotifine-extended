const normalize = (text) => String(text ?? "").normalize("NFKC").trim().replace(/\s+/gu, " ").toLowerCase();

export function localReference(uri) {
  const match = /^spotify:local:([^:]*):([^:]*):([^:]+):(\d+)$/.exec(uri);
  if (!match || !Number.isSafeInteger(+match[4]) || +match[4] <= 0) return null;
  try {
    const [artist, album, title] = match.slice(1, 4).map(s => decodeURIComponent(s.replaceAll("+", " ")).trim());
    if (!title) return null;
    return { artist, album, title, seconds: +match[4] };
  } catch { return null; }
}

// The phone's storage is private. Compare only synced local URIs, never catalogue
// songs or a title alone. Retain the imported identity when the user edits tags.
function localMatcher(files) {
  const index = new Map();
  for (const file of files) {
    for (const tags of [file.tags, file.original]) {
      if (!tags) continue;
      const key = normalize(tags.title);
      if (!index.has(key)) index.set(key, []);
      index.get(key).push({ file, tags });
    }
  }
  return ref => {
    const matches = new Set();
    for (const {file, tags} of index.get(normalize(ref.title)) ?? []) {
      if (Math.abs(file.track.duration_ms / 1000 - ref.seconds) > 1) continue;
      if (normalize(tags.artist) !== normalize(ref.artist)) continue;
      if (normalize(tags.album) !== normalize(ref.album)) continue;
      if (!ref.artist && !ref.album) continue;
      matches.add(file);
    }
    return matches;
  };
}

// Keep the cached Spotify rows untouched. A repeated local URI has its own
// date and position each time, even when two occurrences are adjacent.
export function withLocalTracks(page, entries) {
  const find = localMatcher(entries);
  const tracks = [];
  let cursor = 0;
  for (const [before, uri, added_at] of page.local_slots) {
    const ref = localReference(uri);
    if (!ref || before < cursor || before > page.tracks.length) continue;
    const matches = find(ref);
    if (matches.size !== 1) continue;
    while (cursor < before) tracks.push(page.tracks[cursor++]);
    tracks.push({ ...matches.values().next().value.track, added_at });
  }
  if (!tracks.length) return page;
  while (cursor < page.tracks.length) tracks.push(page.tracks[cursor++]);
  return { ...page, tracks, tracks_total: tracks.length };
}

export function matchLocalFiles({ entries = [], references = [] }) {
  const missing = new Map();
  const files = entries.map(entry => ({ ...entry, lists: new Map() }));
  const find = localMatcher(files);
  for (const [uri, id, name] of references) {
    const ref = localReference(uri);
    if (!ref) continue;
    const matches = find(ref);
    if (matches.size === 1) {
      matches.values().next().value.lists.set(id, name);
    } else {
      if (!missing.has(uri)) missing.set(uri, { uri, tags: ref, ambiguous: matches.size > 1, lists: new Map() });
      missing.get(uri).lists.set(id, name);
    }
  }
  const sorted = rows => rows.sort((a,b) => a.tags.title.localeCompare(b.tags.title))
    .map(row => ({ ...row, lists: Array.from(row.lists.values()).sort() }));
  return { files: sorted(files), missing: sorted([...missing.values()]) };
}
