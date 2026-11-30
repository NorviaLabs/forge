import test from "node:test";
import assert from "node:assert/strict";
import { CENTER_MIN, PANELS, clampWidth, loadWidths, saveWidths } from "./panels.js";

function memory(initial) {
  const data = new Map(initial ? [["forge.desktop.panels", initial]] : []);
  return { getItem: (key) => data.get(key) ?? null, setItem: (key, value) => data.set(key, value) };
}

test("widths stay inside each column's limits", () => {
  assert.equal(clampWidth("rail", 50), PANELS.rail.min);
  assert.equal(clampWidth("rail", 5000), PANELS.rail.max);
  assert.equal(clampWidth("changes", 450.6), 451);
  assert.equal(clampWidth("rail", "nonsense"), PANELS.rail.fallback);
});

test("a side column never squeezes the conversation below its minimum", () => {
  const width = clampWidth("changes", 700, 1200, 300);
  assert.equal(width, 1200 - 300 - CENTER_MIN);
});

test("nothing stored gives the default layout", () => {
  const defaults = { rail: 280, changes: 400, terminal: 288, footer: 28 };
  assert.deepEqual(loadWidths(memory()), defaults);
  assert.deepEqual(loadWidths(memory("{broken")), defaults);
});

test("saved widths come back, clamped", () => {
  const storage = memory();
  saveWidths({ rail: 320, changes: 9999, terminal: 10, footer: 40 }, storage);
  assert.deepEqual(loadWidths(storage), { rail: 320, changes: PANELS.changes.max, terminal: PANELS.terminal.min, footer: 40 });
});

test("the terminal never squeezes the conversation below its reserve", () => {
  // 800px window: the bar and footer take 72, the conversation keeps 200.
  assert.equal(clampWidth("terminal", 700, 800, 72), 800 - 72 - PANELS.terminal.reserve);
});
