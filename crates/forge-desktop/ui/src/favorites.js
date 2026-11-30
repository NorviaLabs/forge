// Favorite models: a per-user list kept in the app's local storage, like the
// theme and panel widths. A favorite is a provider profile plus a model id;
// its name is kept so the palette can list it before the models are loaded.

const KEY = "forge.desktop.favoriteModels";

export const favoriteKey = (model) => `${model.profile_id}\u0000${model.id}`;

export function loadFavorites(storage = globalThis.localStorage) {
  try {
    const list = JSON.parse(storage?.getItem(KEY) ?? "[]");
    return Array.isArray(list)
      ? list.filter((entry) => typeof entry?.id === "string" && typeof entry?.profile_id === "string")
      : [];
  } catch {
    return [];
  }
}

function save(list, storage) {
  try {
    storage?.setItem(KEY, JSON.stringify(list));
  } catch {}
}

// Add the model when it is not a favorite, remove it when it is.
export function toggleFavorite(favorites, model, storage = globalThis.localStorage) {
  const key = favoriteKey(model);
  const next = favorites.some((entry) => favoriteKey(entry) === key)
    ? favorites.filter((entry) => favoriteKey(entry) !== key)
    : [...favorites, { profile_id: model.profile_id, id: model.id, name: model.name }];
  save(next, storage);
  return next;
}

// The runnable models that are favorites, by name. A favorite whose provider
// is not connected is not runnable, so it is hidden but stays stored.
export function favoriteModels(favorites, models) {
  const keys = new Set(favorites.map(favoriteKey));
  return models
    .filter((model) => keys.has(favoriteKey(model)))
    .sort((a, b) => a.name.localeCompare(b.name));
}
