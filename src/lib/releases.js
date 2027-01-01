const DAY_MS = 24 * 60 * 60 * 1000;

export const RELEASE_FILTERS = [
  { id: "all", label: "All" },
  { id: "albums", label: "Albums" },
  { id: "singles", label: "Singles & EPs" },
];

const BUCKET_META = [
  { id: "upcoming", label: "Upcoming" },
  { id: "week", label: "This week" },
  { id: "month", label: "This month" },
  { id: "year", label: "Earlier this year" },
  { id: "earlier", label: "Earlier" },
];

const DATE_THIS_YEAR = new Intl.DateTimeFormat(undefined, { month: "short", day: "numeric" });
const DATE_WITH_YEAR = new Intl.DateTimeFormat(undefined, { month: "short", day: "numeric", year: "numeric" });
const MONTH_FORMAT = new Intl.DateTimeFormat(undefined, { month: "short", year: "numeric" });

function localDayStart(date) {
  return Date.UTC(date.getFullYear(), date.getMonth(), date.getDate());
}

function parseIsoParts(iso) {
  const text = String(iso ?? "").trim();
  let match = /^(\d{4})-(\d{2})-(\d{2})$/.exec(text);
  if (match) {
    return {
      precision: "day",
      year: Number(match[1]),
      month: Number(match[2]),
      day: Number(match[3]),
      utcDay: Date.UTC(Number(match[1]), Number(match[2]) - 1, Number(match[3])),
    };
  }
  match = /^(\d{4})-(\d{2})$/.exec(text);
  if (match) return { precision: "month", year: Number(match[1]), month: Number(match[2]) };
  match = /^(\d{4})$/.exec(text);
  if (match) return { precision: "year", year: Number(match[1]) };
  return null;
}

export function releaseKindLabel(kind) {
  if (kind === "album") return "Album";
  if (kind === "ep") return "EP";
  return "Single";
}

export function formatReleaseDate(iso, nowMs = Date.now()) {
  const parts = parseIsoParts(iso);
  if (!parts) return "";
  const nowYear = new Date(nowMs).getFullYear();
  if (parts.precision === "day") {
    const date = new Date(parts.year, parts.month - 1, parts.day);
    return (parts.year === nowYear ? DATE_THIS_YEAR : DATE_WITH_YEAR).format(date);
  }
  if (parts.precision === "month") {
    return MONTH_FORMAT.format(new Date(parts.year, parts.month - 1, 1));
  }
  return String(parts.year);
}

export function formatUpdatedAgo(fetchedAtMs, nowMs = Date.now()) {
  if (!Number.isFinite(fetchedAtMs) || fetchedAtMs <= 0) return "";
  const delta = Math.max(0, nowMs - fetchedAtMs);
  const minutes = Math.floor(delta / 60_000);
  if (minutes < 1) return "Updated just now";
  if (minutes < 60) return `Updated ${minutes}m ago`;
  const hours = Math.floor(minutes / 60);
  if (hours < 24) return `Updated ${hours}h ago`;
  return `Updated ${Math.floor(hours / 24)}d ago`;
}

export function releaseBucket(iso, nowMs = Date.now()) {
  const parts = parseIsoParts(iso);
  if (!parts) return "earlier";
  const now = new Date(nowMs);
  const todayUtc = localDayStart(now);
  const nowYear = now.getFullYear();
  const nowMonth = now.getMonth() + 1;

  if (parts.precision === "day") {
    const daysAgo = Math.round((todayUtc - parts.utcDay) / DAY_MS);
    if (daysAgo < 0) return "upcoming";
    if (daysAgo <= 6) return "week";
    if (daysAgo <= 30) return "month";
    return parts.year === nowYear ? "year" : "earlier";
  }
  if (parts.precision === "month") {
    if (parts.year > nowYear || (parts.year === nowYear && parts.month > nowMonth)) return "upcoming";
    if (parts.year === nowYear && parts.month === nowMonth) return "month";
    return parts.year === nowYear ? "year" : "earlier";
  }
  if (parts.year > nowYear) return "upcoming";
  return parts.year === nowYear ? "year" : "earlier";
}

export function releaseMatchesFilter(item, filter = "all") {
  if (filter === "albums") return item?.kind === "album";
  if (filter === "singles") return item?.kind === "single" || item?.kind === "ep";
  return true;
}

export function filterAndGroupReleases(items = [], filter = "all", query = "", nowMs = Date.now()) {
  const needle = String(query ?? "").trim().toLowerCase();
  const counts = { all: 0, albums: 0, singles: 0 };
  const buckets = new Map(BUCKET_META.map((meta) => [meta.id, []]));

  for (const item of items) {
    if (!item?.id) continue;
    if (needle) {
      const hay = [item.name, ...(item.artist_names ?? [])].join(" ").toLowerCase();
      if (!hay.includes(needle)) continue;
    }
    counts.all += 1;
    if (item.kind === "album") counts.albums += 1;
    else counts.singles += 1;
    if (!releaseMatchesFilter(item, filter)) continue;
    buckets.get(releaseBucket(item.release_date, nowMs)).push(item);
  }

  const groups = BUCKET_META
    .map((meta) => ({ ...meta, items: buckets.get(meta.id) }))
    .filter((group) => group.items.length > 0);

  return { counts, groups };
}

export function releaseSubtitle(item, nowMs = Date.now()) {
  const artists = (item?.artist_names ?? []).filter(Boolean).join(", ");
  return [releaseKindLabel(item?.kind), formatReleaseDate(item?.release_date, nowMs), artists]
    .filter(Boolean)
    .join(" · ");
}
