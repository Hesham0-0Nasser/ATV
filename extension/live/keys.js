// ATV live: where the extension keeps the file keys of videos it has opened
// (build plan step 5). Never the password, never an identity.
//
// - Always: chrome.storage.session, which lives in memory and is cleared
//   when the browser closes.
// - Only with "Remember on this computer": chrome.storage.local, each key
//   encrypted (AES-GCM) under a wrapping key that is made non-extractable
//   and kept in the extension's IndexedDB, so the stored bytes alone are
//   useless and the wrapping key can never be read out, only used here.
//
// Keys are looked up by the SHA-256 of the video's lead-in.
"use strict";

const ATVKeys = (() => {
  const LOCAL_PREFIX = "k:";

  const b64 = (bytes) => btoa(String.fromCharCode(...bytes));
  const unb64 = (text) => Uint8Array.from(atob(text), (c) => c.charCodeAt(0));

  async function videoId(leadIn) {
    const digest = new Uint8Array(await crypto.subtle.digest("SHA-256", leadIn));
    return [...digest].map((b) => b.toString(16).padStart(2, "0")).join("");
  }

  function database() {
    return new Promise((resolve, reject) => {
      const open = indexedDB.open("atv-keys", 1);
      open.onupgradeneeded = () => open.result.createObjectStore("wrap");
      open.onsuccess = () => resolve(open.result);
      open.onerror = () => reject(open.error);
    });
  }

  async function wrappingKey(create) {
    const db = await database();
    const read = await new Promise((resolve, reject) => {
      const get = db.transaction("wrap").objectStore("wrap").get("key");
      get.onsuccess = () => resolve(get.result);
      get.onerror = () => reject(get.error);
    });
    if (read || !create) return read || null;
    const key = await crypto.subtle.generateKey({ name: "AES-GCM", length: 256 }, false, ["encrypt", "decrypt"]);
    await new Promise((resolve, reject) => {
      const put = db.transaction("wrap", "readwrite").objectStore("wrap").put(key, "key");
      put.onsuccess = resolve;
      put.onerror = () => reject(put.error);
    });
    return key;
  }

  async function get(id) {
    const held = await chrome.storage.session.get(id);
    if (held[id]) return unb64(held[id]);
    const stored = (await chrome.storage.local.get(LOCAL_PREFIX + id))[LOCAL_PREFIX + id];
    if (!stored) return null;
    const wrap = await wrappingKey(false);
    if (!wrap) return null;
    try {
      const plain = await crypto.subtle.decrypt({ name: "AES-GCM", iv: unb64(stored.iv) }, wrap, unb64(stored.data));
      const key = new Uint8Array(plain);
      await chrome.storage.session.set({ [id]: b64(key) });
      return key;
    } catch {
      return null;
    }
  }

  async function put(id, key, remember) {
    await chrome.storage.session.set({ [id]: b64(key) });
    if (!remember) return;
    const wrap = await wrappingKey(true);
    const iv = crypto.getRandomValues(new Uint8Array(12));
    const data = new Uint8Array(await crypto.subtle.encrypt({ name: "AES-GCM", iv }, wrap, key));
    await chrome.storage.local.set({ [LOCAL_PREFIX + id]: { iv: b64(iv), data: b64(data) } });
  }

  async function forget(id) {
    await chrome.storage.session.remove(id);
    await chrome.storage.local.remove(LOCAL_PREFIX + id);
  }

  async function forgetAll() {
    await chrome.storage.session.clear();
    const all = await chrome.storage.local.get(null);
    await chrome.storage.local.remove(Object.keys(all).filter((k) => k.startsWith(LOCAL_PREFIX)));
  }

  async function rememberedCount() {
    const all = await chrome.storage.local.get(null);
    return Object.keys(all).filter((k) => k.startsWith(LOCAL_PREFIX)).length;
  }

  return { videoId, get, put, forget, forgetAll, rememberedCount, b64, unb64 };
})();
