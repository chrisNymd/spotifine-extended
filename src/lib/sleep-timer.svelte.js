import { readTimerDisplay, storeTimerDisplay } from "./sleep-timer.js";

export const timer = $state({ display: readTimerDisplay(), remaining: "" });

export function setTimerDisplay(value) {
  timer.display = value;
  storeTimerDisplay(value);
}
