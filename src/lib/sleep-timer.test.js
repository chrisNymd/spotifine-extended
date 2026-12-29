import { expect, test } from "bun:test";
import { readTimerDisplay, storeTimerDisplay, remainingTime } from "./sleep-timer.js";

test("the player timer is opt-in and remembers all display modes", () => {
  const store = new Map(), storage = { getItem: key => store.get(key), setItem: (key,v) => store.set(key,v) };
  expect(readTimerDisplay(storage)).toBe("hidden");
  for (const mode of ["active","always","hidden"]) {
    storeTimerDisplay(mode,storage);
    expect(readTimerDisplay(storage)).toBe(mode);
  }
  expect(readTimerDisplay({getItem:()=> "broken"})).toBe("hidden");
});

test("timer shows the last second, long intervals and never goes negative", () => {
  expect(remainingTime(60001,60000)).toBe("00:01");
  expect(remainingTime(5400000,0)).toBe("1:30:00");
  expect(remainingTime(0,100)).toBe("00:00");
});
