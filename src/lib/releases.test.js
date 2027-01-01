import { expect, test } from "bun:test";
import {
  filterAndGroupReleases,
  formatReleaseDate,
  formatUpdatedAgo,
  releaseBucket,
  releaseSubtitle,
} from "./releases.js";

const NOW = new Date(2026, 11, 30, 12, 0, 0).getTime();

test("releaseBucket classifies day, month, year, upcoming, and undated releases", () => {
  expect(releaseBucket("2027-01-05", NOW)).toBe("upcoming");
  expect(releaseBucket("2026-12-30", NOW)).toBe("week");
  expect(releaseBucket("2026-12-24", NOW)).toBe("week");
  expect(releaseBucket("2026-12-10", NOW)).toBe("month");
  expect(releaseBucket("2026-12", NOW)).toBe("month");
  expect(releaseBucket("2026-08-01", NOW)).toBe("year");
  expect(releaseBucket("2026", NOW)).toBe("year");
  expect(releaseBucket("2025-12-31", NOW)).toBe("earlier");
  expect(releaseBucket("", NOW)).toBe("earlier");
});

test("filterAndGroupReleases tracks counts, filters types and queries, and omits empty groups", () => {
  const items = [
    { id: "a1", name: "Winter LP", kind: "album", release_date: "2026-12-28", artist_names: ["Alpha"] },
    { id: "s1", name: "Cold Night", kind: "single", release_date: "2026-12-10", artist_names: ["Beta"] },
    { id: "e1", name: "Snow EP", kind: "ep", release_date: "2026-05-02", artist_names: ["Alpha"] },
    { id: "a2", name: "Archive", kind: "album", release_date: "2025-11-01", artist_names: ["Gamma"] },
  ];

  const all = filterAndGroupReleases(items, "all", "", NOW);
  expect(all.counts).toEqual({ all: 4, albums: 2, singles: 2 });
  expect(all.groups.map((group) => [group.id, group.items.map((item) => item.id)])).toEqual([
    ["week", ["a1"]],
    ["month", ["s1"]],
    ["year", ["e1"]],
    ["earlier", ["a2"]],
  ]);

  const singles = filterAndGroupReleases(items, "singles", "alpha", NOW);
  expect(singles.counts).toEqual({ all: 2, albums: 1, singles: 1 });
  expect(singles.groups.map((group) => [group.id, group.items.map((item) => item.id)])).toEqual([
    ["year", ["e1"]],
  ]);
});

test("formatting helpers produce concise labels", () => {
  expect(formatReleaseDate("2026", NOW)).toBe("2026");
  expect(formatReleaseDate("", NOW)).toBe("");
  expect(formatUpdatedAgo(NOW - 20_000, NOW)).toBe("Updated just now");
  expect(formatUpdatedAgo(NOW - 12 * 60_000, NOW)).toBe("Updated 12m ago");
  expect(formatUpdatedAgo(NOW - 3 * 60 * 60_000, NOW)).toBe("Updated 3h ago");
  expect(formatUpdatedAgo(NOW - 2 * 24 * 60 * 60_000, NOW)).toBe("Updated 2d ago");
  expect(releaseSubtitle({ kind: "ep", release_date: "2026", artist_names: ["Alpha", "Beta"] }, NOW))
    .toBe("EP · 2026 · Alpha, Beta");
});
