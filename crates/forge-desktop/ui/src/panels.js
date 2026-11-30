// Sizes of the resizable panels: the session rail and the changes column
// (widths), and the terminal drawer and the footer (heights). Kept here,
// apart from the page, so the limits are testable and one place decides what
// a stored value may be.

export const PANELS = {
  rail: { axis: "x", fallback: 280, min: 200, max: 480, reserve: 360 },
  changes: { axis: "x", fallback: 400, min: 280, max: 720, reserve: 360 },
  terminal: { axis: "y", fallback: 288, min: 120, max: 900, reserve: 200 },
  footer: { axis: "y", fallback: 28, min: 24, max: 96, reserve: 300 },
};

// The conversation never shrinks below this while a side column grows.
export const CENTER_MIN = PANELS.rail.reserve;

const KEY = "forge.desktop.panels";

// `available` is the window's extent along the panel's axis and `other` what
// the other panels on that axis already take; `reserve` is what must stay
// for the conversation.
export function clampWidth(name, value, available = Infinity, other = 0) {
  const { fallback, min, max, reserve } = PANELS[name];
  const number = Number(value);
  if (!Number.isFinite(number)) return fallback;
  const room = available - other - reserve;
  return Math.round(Math.max(min, Math.min(max, room, number)));
}

export function loadWidths(storage = globalThis.localStorage) {
  let stored = {};
  try {
    stored = JSON.parse(storage?.getItem(KEY) ?? "{}") ?? {};
  } catch {}
  return Object.fromEntries(
    Object.entries(PANELS).map(([name, { fallback }]) => [
      name,
      stored[name] == null ? fallback : clampWidth(name, stored[name]),
    ]),
  );
}

export function saveWidths(widths, storage = globalThis.localStorage) {
  try {
    storage?.setItem(KEY, JSON.stringify(widths));
  } catch {}
}
