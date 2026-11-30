import test from "node:test";
import assert from "node:assert/strict";
import { favoriteModels, loadFavorites, toggleFavorite } from "./favorites.js";

function memory(initial) {
  const data = new Map(initial ? [["forge.desktop.favoriteModels", initial]] : []);
  return { getItem: (key) => data.get(key) ?? null, setItem: (key, value) => data.set(key, value) };
}

const opus = { profile_id: "anthropic", id: "claude-opus", name: "Opus" };
const haiku = { profile_id: "anthropic", id: "claude-haiku", name: "Haiku" };
const sameIdElsewhere = { profile_id: "openrouter", id: "claude-opus", name: "Opus (OpenRouter)" };

test("toggling adds, persists and removes a favorite", () => {
  const storage = memory();
  let favorites = toggleFavorite([], opus, storage);
  assert.deepEqual(loadFavorites(storage), [{ profile_id: "anthropic", id: "claude-opus", name: "Opus" }]);
  favorites = toggleFavorite(favorites, opus, storage);
  assert.deepEqual(favorites, []);
  assert.deepEqual(loadFavorites(storage), []);
});

test("the same model id under another provider is a different favorite", () => {
  const favorites = toggleFavorite([], opus, memory());
  assert.deepEqual(favoriteModels(favorites, [sameIdElsewhere, opus]), [opus]);
});

test("favorites are listed by name, and a missing model is hidden but kept", () => {
  const storage = memory();
  let favorites = toggleFavorite([], opus, storage);
  favorites = toggleFavorite(favorites, haiku, storage);
  assert.deepEqual(favoriteModels(favorites, [opus, haiku]), [haiku, opus]);
  assert.deepEqual(favoriteModels(favorites, [opus]), [opus]);
  assert.equal(loadFavorites(storage).length, 2);
});

test("bad storage gives no favorites", () => {
  assert.deepEqual(loadFavorites(memory("{broken")), []);
  assert.deepEqual(loadFavorites(memory('{"not":"a list"}')), []);
  assert.deepEqual(loadFavorites(memory('[{"id":1}]')), []);
});
