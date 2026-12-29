export const AI_DJ_ID = "37i9dQZF1EYkqdzj48dyYq";
export const AI_DJ_URI = `spotify:playlist:${AI_DJ_ID}`;
export const AI_DJ_CONTEXT = `playlist:${AI_DJ_ID}`;
export const DJ_COMMENTARY_URI = "spotify:dj:commentary";
export const DJ_PROMPT_LIMIT = 500;
export const germanDj = /^de\b/i.test(globalThis.navigator?.language ?? "");

export function djIdeas(suggestions, artist, german = germanDj) {
  const similar = artist && artist.length < 48;
  const defaults = german ? [
    similar ? `Mehr Musik im Stil von ${artist}` : "Überrasche mich mit neuer Musik",
    "Entspannter Pop für den Nachmittag",
    "Meine Lieblingssongs aus den 2010ern",
  ] : [
    similar ? `More songs like those by ${artist}` : "Surprise me with new music",
    "Laid-back pop for a slow afternoon",
    "My favourites from the 2010s",
  ];
  const ideas = new Set();
  for (const value of [...suggestions, ...defaults]) {
    const text = typeof value === "string" ? value.trim() : "";
    if (text && text.length <= DJ_PROMPT_LIMIT) ideas.add(text);
    if (ideas.size === 3) break;
  }
  return [...ideas];
}

export const isDjId = (id) => String(id ?? "").trim() === AI_DJ_ID;

export const isDjName = (value) =>
  /^dj(?:\b|$)/i.test(String(value ?? "").trim().replace(/\s+/g, " "));

export function isDjPlaylist(playlist) {
  if (!playlist) return false;
  if (typeof playlist === "string") return isDjName(playlist) || isDjId(playlist);
  return isDjId(playlist.id) || isDjName(playlist.name);
}

export const isDjSegmentUri = (uri) => {
  const value = String(uri ?? "");
  return value === AI_DJ_URI || value === DJ_COMMENTARY_URI || value.startsWith("spotify:media:");
};

export function createDjPlaylistCard(supplement = null) {
  const coverUrl = String(supplement?.cover_url ?? "").trim();
  const coverUrls = Array.isArray(supplement?.cover_urls)
    ? supplement.cover_urls.filter((u) => typeof u === "string" && u.trim())
    : [];
  return {
    ...(supplement ?? {}),
    id: AI_DJ_ID,
    uri: AI_DJ_URI,
    name: String(supplement?.name ?? "").trim() || "DJ",
    description:
      String(supplement?.description ?? "").trim() ||
      "Your personal AI DJ — music picked for you with commentary.",
    owner: String(supplement?.owner ?? "").trim() || "Spotify",
    owner_id: String(supplement?.owner_id ?? "").trim() || "spotify",
    cover_url: coverUrl,
    cover_urls: coverUrls,
    tracks_total: Number(supplement?.tracks_total) > 0 ? Number(supplement.tracks_total) : 0,
    last_played: supplement?.last_played ?? null,
    last_activity: supplement?.last_activity ?? null,
    is_dj: true,
  };
}
