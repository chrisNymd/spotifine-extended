export const TIMER_PRESETS = [5, 10, 15, 30, 45, 60, 90, 120];
export const TIMER_DISPLAY = [
  { value: "hidden", label: "Right-click only" },
  { value: "active", label: "While running" },
  { value: "always", label: "Always show" },
];
const KEY = "sr.sleep-timer-display";

export function readTimerDisplay(storage) {
  try {
    const value = (storage ?? localStorage).getItem(KEY);
    if (TIMER_DISPLAY.some(o => o.value === value)) return value;
  } catch { /* Session-only when storage is disabled. */ }
  return "hidden";
}

export function storeTimerDisplay(value, storage) {
  if (!TIMER_DISPLAY.some(o => o.value === value)) return;
  try { (storage ?? localStorage).setItem(KEY, value); } catch { /* Session only. */ }
}

export function remainingTime(deadline, now) {
  const seconds = Math.max(0, Math.ceil((deadline - now) / 1000));
  const pad = n => String(n).padStart(2, "0");
  const hours = Math.floor(seconds / 3600);
  return (hours ? hours + ":" : "") + pad(Math.floor(seconds / 60) % 60) + ":" + pad(seconds % 60);
}
