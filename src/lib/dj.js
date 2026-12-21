export const AI_DJ_ID = "37i9dQZF1EYkqdzj48dyYq";
export const AI_DJ_URI = `spotify:playlist:${AI_DJ_ID}`;
export const AI_DJ_CONTEXT = `playlist:${AI_DJ_ID}`;
export const DJ_COMMENTARY_URI = "spotify:dj:commentary";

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
