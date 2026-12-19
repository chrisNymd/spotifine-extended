import { expect, test } from "bun:test";
import { CONTROLS_KEY, playerBarMenu, readControlProfiles, writeControlProfiles } from "./player-bar-controls.js";

const hit = (...ancestors) => ({
  closest: (selectors) => selectors.split(", ").find((selector) => ancestors.includes(selector)),
});

test("the current cover, title and artist take precedence over buttons in the player bar", () => {
  const track = { uri: "spotify:track:song" };
  expect(playerBarMenu(hit(".p-art-btn", "button"), track)).toBe("track");
  expect(playerBarMenu(hit(".p-title", "button", ".p-meta"), track)).toBe("track");
  expect(playerBarMenu(hit(".artist-link", ".p-meta"), track)).toBe("track");
  expect(playerBarMenu(hit(".p-meta"), null)).toBe("controls");
});

test("only free space offers player customization, including next to a short title", () => {
  const track = { uri: "spotify:track:song" };
  for (const area of [".p-body", ".p-now", ".transport", ".p-right"]) {
    expect(playerBarMenu(hit(area), track)).toBe("controls");
  }
  for (const control of ["button", '[role="slider"]', ".p-heart", ".p-time", ".menu", ".p-saved-panel"]) {
    expect(playerBarMenu(hit(control), track)).toBeNull();
  }
});

function memoryStorage(initial = {}) {
  const map = new Map(Object.entries(initial));
  return {
    getItem: (key) => (map.has(key) ? map.get(key) : null),
    setItem: (key, value) => { map.set(key, String(value)); },
  };
}

test("empty or invalid storage defaults both panel-closed and panel-open profiles to all visible", () => {
  const allOn = { speed: true, mute: true, artwork: true, metadata: true, library: true };
  expect(readControlProfiles(memoryStorage())).toEqual({ closed: allOn, open: allOn });
  expect(readControlProfiles(memoryStorage({ [CONTROLS_KEY]: "{bad" }))).toEqual({ closed: allOn, open: allOn });
});

test("panel-open and panel-closed profiles persist and toggle independently", () => {
  const storage = memoryStorage();
  const profiles = readControlProfiles(storage);
  profiles.open.artwork = false;
  profiles.open.metadata = false;
  profiles.closed.mute = false;
  writeControlProfiles(profiles, storage);

  const reloaded = readControlProfiles(storage);
  expect(reloaded.open).toEqual({ speed: true, mute: true, artwork: false, metadata: false, library: true });
  expect(reloaded.closed).toEqual({ speed: true, mute: false, artwork: true, metadata: true, library: true });
});

test("a previously saved flat preference seeds both states until edited independently", () => {
  const storage = memoryStorage({
    [CONTROLS_KEY]: JSON.stringify({ speed: false, mute: true, artwork: true, metadata: false, library: true }),
  });
  const loaded = readControlProfiles(storage);
  expect(loaded.closed).toEqual({ speed: false, mute: true, artwork: true, metadata: false, library: true });
  expect(loaded.open).toEqual({ speed: false, mute: true, artwork: true, metadata: false, library: true });

  loaded.open.artwork = false;
  writeControlProfiles(loaded, storage);
  const next = readControlProfiles(storage);
  expect(next.closed.artwork).toBe(true);
  expect(next.open.artwork).toBe(false);
});
