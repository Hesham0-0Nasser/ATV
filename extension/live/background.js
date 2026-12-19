// ATV live: the extension's background worker (build plan step 5). It
// keeps the file keys (keys.js) and talks to the ATV app's helper (native
// messaging) for the player frames, which sit inside YouTube's page.
"use strict";
importScripts("keys.js");

const HOST = "app.atv.live";

chrome.runtime.onMessage.addListener((message, sender, respond) => {
  // Only the extension's own pages may ask.
  if (sender.id !== chrome.runtime.id || !message || typeof message.type !== "string") return false;
  const done = (value) => respond(value);
  switch (message.type) {
    case "atv-get-key":
      ATVKeys.get(message.id)
        .then((key) => done({ key: key ? ATVKeys.b64(key) : null }))
        .catch((error) => done({ error: String(error) }));
      return true;
    case "atv-put-key":
      ATVKeys.put(message.id, ATVKeys.unb64(message.key), !!message.remember)
        .then(() => done({ ok: true }))
        .catch((error) => done({ error: String(error) }));
      return true;
    case "atv-forget-key":
      ATVKeys.forget(message.id).then(() => done({ ok: true }));
      return true;
    case "atv-native":
      chrome.runtime.sendNativeMessage(HOST, message.payload, (answer) => {
        if (chrome.runtime.lastError) done({ error: chrome.runtime.lastError.message });
        else done({ answer });
      });
      return true;
    default:
      return false;
  }
});
