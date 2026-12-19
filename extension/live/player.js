// ATV live: the player inside the extension's frame (spec 5.4d, build plan
// step 4). It decides when to read, asks for the password, feeds the
// decoder Worker, and plays the opened segments with Media Source, a few
// seconds behind YouTube, which keeps reading ahead.
"use strict";

const $ = (id) => document.getElementById(id);
const video = $("video");
const worker = new Worker("worker.js");
const NEEDED_HEIGHT = 1080; // every live tier is a 1080p ATV video
const AHEAD_MAX = 8; // pause YouTube when it reads this far ahead (s)
const AHEAD_RESUME = 5;
const START_BUFFER = 1.5; // start or resume playing with this much buffered (s)
const KEEP_BEHIND = 30; // seconds of played video kept in memory

let port = null;
let yt = null; // YouTube's last status
let grid = null;
let state = "idle"; // idle | locked | unlocking | buffering | playing | paused | ended
let info = null;
let base = 0; // YouTube time where segment 0 starts
let mediaSource = null;
let sourceBuffer = null;
const queue = [];
let wantPlaying = false; // the person's own play/pause choice
let pausedYouTube = false;
let resumeAt = null; // YouTube time to go back to after reading the lead-in
const retried = new Set();
let dismissed = false;
// Holds that stop playing whatever else says: a hidden tab (frame callbacks
// stop there), and YouTube streaming below 1080p (the cells are unreadable).
let tabHidden = false;
let lowQuality = false;
// The video being opened: its lead-in, its id (SHA-256 of the lead-in),
// whether it is locked for people, and whether to remember its key.
let leadIn = null;
let videoId = null;
let forPeople = false;
let remember = false;
let usedStoredKey = false;
let contactNote = "";
const inExtension = !!(globalThis.chrome && chrome.runtime && chrome.runtime.id);

/// Ask the background worker, which keeps the keys and talks to the ATV
/// app's helper. Resolves with its answer, or { error } after `ms`.
function background(message, ms) {
  if (!inExtension) return Promise.resolve({ error: "not in the extension" });
  return new Promise((resolve) => {
    const timer = setTimeout(() => resolve({ error: "no answer in time" }), ms);
    try {
      chrome.runtime.sendMessage(message, (answer) => {
        clearTimeout(timer);
        if (chrome.runtime.lastError) resolve({ error: chrome.runtime.lastError.message });
        else resolve(answer || { error: "no answer" });
      });
    } catch (error) {
      clearTimeout(timer);
      resolve({ error: error.message });
    }
  });
}

// In the extension the decoder comes from the extension; on the local
// test page (test.html) from beside this file.
const wasmUrl =
  globalThis.chrome && chrome.runtime && chrome.runtime.getURL
    ? chrome.runtime.getURL("atv.wasm")
    : new URL("atv.wasm", location.href).href;
worker.postMessage({ type: "init", wasm: wasmUrl });

// Progress for whoever is debugging, in the page's console ("[ATV live]").
// Never logs a password or any of the video's content.
const stats = { frames: 0, fragments: 0, lost: [] };
function log(text) {
  console.log(`[ATV live] ${text}`);
  command("log", { text: `[ATV live] ${text}` });
}

function command(action, extra = {}) {
  if (port) port.postMessage({ action, ...extra });
}

function setMode(mode) {
  document.body.classList.toggle("overlay", mode === "overlay");
  document.body.classList.toggle("banner", mode === "banner");
  document.body.classList.toggle("badge", mode === "badge");
  command("show", { mode });
}

function status(text) {
  $("status").textContent = text || "";
  $("status").style.display = text ? "block" : "none";
}

function note(text, ms = 4000) {
  $("note").textContent = text;
  $("note").style.display = "block";
  clearTimeout(note.timer);
  note.timer = setTimeout(() => ($("note").style.display = "none"), ms);
}

function clock(seconds) {
  const s = Math.max(0, Math.floor(seconds));
  return `${Math.floor(s / 60)}:${String(s % 60).padStart(2, "0")}`;
}

// ---------- messages from YouTube's page ----------

window.addEventListener("message", (event) => {
  if (event.data && event.data.atvLive === "port" && event.ports[0]) {
    if (port) port.close();
    port = event.ports[0];
    port.onmessage = (e) => fromPage(e.data);
    log("connected to the page");
  }
});

function fromPage(msg) {
  if (msg.type === "page") {
    reset();
    return;
  }
  if ("time" in msg) yt = msg;
  if (msg.type === "sample") {
    stats.samples = (stats.samples || 0) + 1;
    if (stats.samples <= 4 || stats.samples % 10 === 0) {
      log(`sample ${stats.samples} (${msg.grid}) at ${msg.streamWidth}x${msg.streamHeight}, YouTube ${msg.time.toFixed(1)} s`);
    }
  }
  if (msg.type === "sample" && state === "idle" && !dismissed) {
    worker.postMessage({ type: "sample", grid: msg.grid, conf: msg.conf }, [msg.conf]);
  } else if (msg.type === "frame") {
    stats.frames++;
    worker.postMessage({ type: "frame", grid: msg.grid, conf: msg.conf }, [msg.conf]);
  } else if (msg.type === "yt") {
    onYouTube(msg);
  }
}

function onYouTube(msg) {
  if (state === "idle") return;
  // YouTube must play the 1080p copy for the cells to be readable.
  lowQuality = msg.streamHeight > 0 && msg.streamHeight < NEEDED_HEIGHT && !msg.ad;
  if (lowQuality && !document.body.classList.contains("banner")) {
    setMode("banner");
    video.pause();
    log(`YouTube is streaming ${msg.streamHeight}p: asking for 1080p`);
  } else if (!lowQuality && document.body.classList.contains("banner")) {
    setMode("overlay");
    log("back at 1080p");
  }
  const wasHidden = tabHidden;
  tabHidden = !!msg.hidden;
  if (tabHidden && !wasHidden) {
    // Frame callbacks stop in hidden tabs, so both players stop.
    video.pause();
    command("pause");
    log("tab hidden: paused");
  } else if (!tabHidden && wasHidden) {
    log("tab visible again");
  }
  if (msg.event === "tick" || msg.event === "seeked") steer();
}

// ---------- the decoder ----------

worker.onmessage = (event) => {
  const msg = event.data;
  switch (msg.type) {
    case "detect":
      if (!msg.tag && (stats.samples || 0) <= 4) log(`no live tag found (${msg.grid})`);
      if (msg.tag && state === "idle") detected(msg.grid, msg.tag);
      break;
    case "leadInReady":
      log(`lead-in read (${msg.people ? "locked for people" : "password"})`);
      leadInRead(msg.leadIn, msg.people);
      break;
    case "leadInLost":
      $("lock-error").textContent = "The start of the video could not be read. Reading it again…";
      command("seek", { time: 0 });
      break;
    case "unlockFailed":
      log(`unlock failed (code ${msg.code})`);
      state = "locked";
      if (usedStoredKey) {
        // A kept key that no longer fits: forget it and ask again.
        usedStoredKey = false;
        background({ type: "atv-forget-key", id: videoId }, 5000);
        if (forPeople) askApp();
      }
      $("lock-error").textContent =
        {
          1: "That password doesn't open this video.",
          2: "This video is locked for specific people. Opening those needs the ATV desktop app (coming next).",
          3: "This video was changed after it was made, so it will not be played.",
          4: "The signature on this video is not valid, so it will not be played.",
        }[msg.code] || "This video could not be opened.";
      break;
    case "session":
      keepKey(new Uint8Array(msg.fileKey));
      opened(msg.info, msg.setup);
      break;
    case "fragment":
      stats.fragments++;
      queue.push(msg.bytes);
      pump();
      break;
    case "lost":
      stats.lost.push(msg.segment);
      log(`segment ${msg.segment} lost${msg.reason ? ` (${msg.reason})` : ""}`);
      segmentLost(msg.segment);
      break;
    case "ready":
      log("decoder ready");
      break;
    case "error":
      log(`decoder error: ${msg.message}`);
      status(`ATV: ${msg.message}`);
      break;
    default:
      break;
  }
};

function detected(which, tag) {
  log(`live video found (${which}, tag segment ${tag.segment}, kind ${tag.kind}); YouTube at ${yt && yt.time.toFixed(1)} s`);
  grid = which;
  state = "locked";
  command("read", { grid });
  setMode("overlay");
  $("lock").hidden = false;
  $("password").focus();
  // The lead-in is at the very start: go back and read it, then return.
  if (tag.segment !== 0xffffffff && yt && yt.time > 1) {
    resumeAt = yt.time;
    command("seek", { time: 0 });
    command("play");
  }
}

// ---------- keys (build plan step 5) ----------

async function leadInRead(bytes, people) {
  leadIn = new Uint8Array(bytes);
  forPeople = people;
  videoId = await ATVKeys.videoId(leadIn);
  const kept = await background({ type: "atv-get-key", id: videoId }, 5000);
  if (kept.error) log(`kept keys could not be read: ${kept.error}`);
  if (kept.key) {
    log("using the key kept for this video");
    usedStoredKey = true;
    const key = ATVKeys.unb64(kept.key);
    worker.postMessage({ type: "key", key: key.buffer }, [key.buffer]);
    return;
  }
  if (forPeople) askApp();
  else $("lock-detail").textContent = "Or use the ATV button in the browser's toolbar.";
}

function lockText(error, detail) {
  $("lock-error").textContent = error || "";
  $("lock-detail").textContent = detail || "";
}

/// A video locked for people: the ATV app on this computer opens it with
/// the person's identity (after asking them) and hands back only its key.
function askApp() {
  $("unlock-form").hidden = true;
  $("ask-again").hidden = true;
  lockText("", "Opening with your identity…");
  log(`asking the ATV app (${leadIn.length} bytes)`);
  background({ type: "atv-native", payload: { op: "unlock", leadIn: ATVKeys.b64(leadIn) } }, 200000).then(
    (reply) => onAppAnswer(reply.answer, reply.error),
  );
}

function onAppAnswer(answer, error) {
  {
    if (error || !answer) {
      log(`helper not reached: ${error}`);
      lockText("The ATV app's helper is not set up on this computer.", "Install or update the ATV app, then reload this page.");
      return;
    }
    log(`ATV app answered: ${answer.ok ? "opened" : answer.error}`);
    if (answer.ok) {
      contactNote = contactText(answer.contact);
      const key = ATVKeys.unb64(answer.fileKey);
      lockText("", "Opening…");
      worker.postMessage({ type: "key", key: key.buffer }, [key.buffer]);
      return;
    }
    if (answer.error === "not_recipient") {
      // Not for this person: only a small locked badge, nothing else.
      $("lock").hidden = true;
      command("sample");
      state = "foreign";
      setMode("badge");
      return;
    }
    // A video for people opens only through the app: no password field.
    $("unlock-form").hidden = false;
    passwordParts(false);
    $("ask-again").hidden = false;
    const texts = {
      denied: ["You chose not to open this video."],
      timeout: ["The ATV app got no answer in time."],
      no_identity: ["Set up your identity in the ATV app first (Settings, My identity)."],
      identity_locked: ["Your identity has a passphrase. Open the ATV app and unlock it, then ask again."],
      app_closed: ["Open the ATV app on this computer, then ask again."],
    };
    lockText(...(texts[answer.error] || ["The ATV app could not open this video."]));
  }
}

function passwordParts(show) {
  $("password").hidden = !show;
  $("remember").parentElement.hidden = !show;
  $("unlock-form").querySelector("button[type=submit]").hidden = !show;
}

function contactText(status) {
  return { verified: " · a verified contact ✓", contact: " · in your contacts" }[status] || "";
}

async function keepKey(key) {
  if (!inExtension || !videoId) return;
  const kept = await background({ type: "atv-put-key", id: videoId, key: ATVKeys.b64(key), remember }, 5000);
  if (kept.error) log(`the key could not be kept: ${kept.error}`);
  if (forPeople || contactNote) return;
  // A password video: ask the ATV app (if it is open) whether the signer
  // is a contact. No prompt there: this tab already holds the key.
  const reply = await background(
    { type: "atv-native", payload: { op: "contact", leadIn: ATVKeys.b64(leadIn), fileKey: ATVKeys.b64(key) } },
    10000,
  );
  if (reply.answer && reply.answer.ok) {
    contactNote = contactText(reply.answer.contact);
    showSigner();
  }
}

function tryPassword(password, keep) {
  remember = keep;
  lockText("", "Opening… (this takes about a second)");
  state = "unlocking";
  worker.postMessage({ type: "password", password });
}

$("unlock-form").addEventListener("submit", (event) => {
  event.preventDefault();
  const password = $("password").value;
  if (!password) return;
  $("password").value = "";
  tryPassword(password, $("remember").checked);
});

$("ask-again").addEventListener("click", () => askApp());

// The toolbar popup sends the password here.
if (globalThis.chrome && chrome.runtime && chrome.runtime.onMessage) {
  chrome.runtime.onMessage.addListener((message, sender, respond) => {
    if (message?.type !== "atv-password" || state !== "locked" || forPeople) return false;
    tryPassword(message.password, !!message.remember);
    respond({ text: "Unlocking the video in this tab…" });
    return false;
  });
}

$("dismiss").addEventListener("click", () => {
  dismissed = true;
  reset();
});

// ---------- playing ----------

function opened(sessionInfo, setup) {
  info = sessionInfo;
  log(`opened: ${info.segments} segments, ${info.width}x${info.height} ${info.videoCodec} ${info.audioCodec}, signed by ${info.signer}`);
  // Segment s starts after the two header frames, the lead-in groups and
  // its parity group, and s whole segments.
  base = (2 + 15 * (info.leadInGroups + 1)) / info.fps;
  $("lock").hidden = true;
  showSigner();
  $("signer").title = "The name is the signer's own choice. Check the fingerprint with them.";
  $("signer").style.display = "block";
  const codecs = info.audioCodec ? `${info.videoCodec}, ${info.audioCodec}` : info.videoCodec;
  const type = `video/mp4; codecs="${codecs}"`;
  if (!MediaSource.isTypeSupported(type)) {
    status("This browser cannot play the video inside (AV1). Try a recent Chrome, Edge or Firefox.");
    return;
  }
  mediaSource = new MediaSource();
  video.src = URL.createObjectURL(mediaSource);
  mediaSource.addEventListener(
    "sourceopen",
    () => {
      mediaSource.duration = info.durationMs / 1000;
      sourceBuffer = mediaSource.addSourceBuffer(type);
      sourceBuffer.addEventListener("updateend", pump);
      queue.unshift(setup);
      pump();
    },
    { once: true },
  );
  state = "buffering";
  wantPlaying = true;
  status("Reading the video…");
  document.body.classList.add("playing");
  command("mute", { on: true });
  if (resumeAt !== null) {
    const back = resumeAt;
    resumeAt = null;
    seekTo(Math.max(0, back - base));
  } else {
    command("play");
  }
}

function showSigner() {
  if (!info) return;
  $("signer").textContent = `Signed by ${info.signer} · ${info.fingerprint}${contactNote}`;
}

function pump() {
  if (!sourceBuffer || sourceBuffer.updating || queue.length === 0) return;
  try {
    sourceBuffer.appendBuffer(queue.shift());
  } catch (error) {
    if (error.name === "QuotaExceededError") trim(true);
    else status(`ATV: ${error.message}`);
  }
}

function bufferedAhead() {
  const t = video.currentTime;
  for (let i = 0; i < video.buffered.length; i++) {
    if (video.buffered.start(i) <= t + 0.05 && video.buffered.end(i) > t) return video.buffered.end(i) - t;
  }
  return 0;
}

/// Keep the two players together; called twice a second and on events.
function steer() {
  if (!info || !yt) return;
  if (tabHidden || lowQuality) {
    if (!video.paused) video.pause();
    if (tabHidden && !yt.paused) command("pause");
    showTime();
    return;
  }
  const t = video.currentTime;
  const inner = yt.time - base; // where YouTube is reading, in the video's time
  const ahead = inner - t;
  const atEnd = t >= info.durationMs / 1000 - 0.25;
  if (atEnd) {
    state = "ended";
    command("pause");
  } else if (wantPlaying) {
    const buffered = bufferedAhead();
    if (video.paused && buffered >= START_BUFFER) {
      video.play().catch(() => {});
      status("");
    } else if (!video.paused && buffered < 0.25) {
      video.pause();
      status("Reading the video…");
    }
    state = video.paused ? "buffering" : "playing";
  }
  // YouTube reads ahead, but not too far; while the video is starved it
  // always keeps reading, whatever the distance.
  const starved = wantPlaying && !atEnd && bufferedAhead() < START_BUFFER;
  if (starved && yt.paused) {
    pausedYouTube = false;
    command("play");
  } else if (ahead > AHEAD_MAX && !yt.paused && !starved) {
    pausedYouTube = true;
    command("pause");
  } else if (ahead < AHEAD_RESUME && yt.paused && !atEnd && (wantPlaying || pausedYouTube)) {
    pausedYouTube = false;
    command("play");
  }
  showTime();
  if (Math.floor(t) % 5 === 0) trim(false);
}
setInterval(steer, 500);
setInterval(() => {
  if (state === "idle" || !yt) return;
  log(
    `state ${state}, video ${video.currentTime.toFixed(1)} s (buffered ${bufferedAhead().toFixed(1)} s), YouTube ${yt.time.toFixed(1)} s${yt.paused ? " paused" : ""} at ${yt.streamWidth}x${yt.streamHeight}, frames ${stats.frames}, segments ${stats.fragments}, lost ${JSON.stringify(stats.lost)}`,
  );
}, 3000);

function trim(now) {
  if (!sourceBuffer || sourceBuffer.updating) return;
  const t = video.currentTime;
  if (t > KEEP_BEHIND || now) {
    try {
      sourceBuffer.remove(0, Math.max(0.1, t - (now ? 4 : KEEP_BEHIND)));
    } catch (error) {
      // Busy: next time.
    }
  }
}

function seekTo(t) {
  if (!info) return;
  const s = Math.floor(t / 2);
  video.currentTime = t;
  // Not yet read? Send YouTube to that segment's start.
  if (bufferedAhead() <= 0) {
    worker.postMessage({ type: "seeked" });
    command("seek", { time: Math.max(0, base + 2 * s - 0.1) });
    command("play");
    status("Reading the video…");
  }
}

function segmentLost(s) {
  if (!info) return;
  // Faster than normal and losing segments: this computer cannot keep up.
  if (video.playbackRate > 1) {
    video.playbackRate = 1;
    $("speed").value = "1";
    command("rate", { rate: 1 });
    note("Back to normal speed: the video could not be read faster on this computer.");
  }
  if (!retried.has(s)) {
    retried.add(s);
    worker.postMessage({ type: "retry", segments: [s] });
    worker.postMessage({ type: "seeked" });
    command("seek", { time: Math.max(0, base + 2 * s - 0.1) });
    command("play");
    return;
  }
  note(`Part of the video at ${clock(2 * s)} could not be read, so it was skipped.`);
  if (video.currentTime >= 2 * s && video.currentTime < 2 * s + 2) video.currentTime = 2 * s + 2;
}

function reset() {
  state = "idle";
  leadIn = null;
  videoId = null;
  forPeople = false;
  remember = false;
  usedStoredKey = false;
  contactNote = "";
  $("unlock-form").hidden = false;
  passwordParts(true);
  $("ask-again").hidden = true;
  lockText("", "");
  info = null;
  grid = null;
  queue.length = 0;
  sourceBuffer = null;
  mediaSource = null;
  video.removeAttribute("src");
  video.load();
  wantPlaying = false;
  document.body.classList.remove("playing");
  $("signer").style.display = "none";
  $("lock").hidden = true;
  status("");
  setMode("hidden");
  command("sample");
  command("mute", { on: false });
}

// ---------- controls ----------

function showTime() {
  if (!info) return;
  const total = info.durationMs / 1000;
  $("time").textContent = `${clock(video.currentTime)} / ${clock(total)}`;
  if (!showTime.dragging) $("seek").value = String(Math.round((video.currentTime / total) * 1000));
  $("play").textContent = wantPlaying ? "❚❚" : "▶";
}

$("play").addEventListener("click", () => {
  wantPlaying = !wantPlaying;
  if (wantPlaying) {
    if (state === "ended") seekTo(0);
    steer();
  } else {
    video.pause();
  }
  showTime();
});
$("seek").addEventListener("input", () => (showTime.dragging = true));
$("seek").addEventListener("change", () => {
  showTime.dragging = false;
  seekTo((Number($("seek").value) / 1000) * (info.durationMs / 1000));
});
$("mute").addEventListener("click", () => {
  video.muted = !video.muted;
  $("mute").textContent = video.muted ? "🔇" : "🔊";
});
$("speed").addEventListener("change", () => {
  const rate = Number($("speed").value);
  video.playbackRate = rate;
  command("rate", { rate });
});
$("full").addEventListener("click", () => {
  if (document.fullscreenElement) document.exitFullscreen();
  else $("stage").requestFullscreen().catch(() => {});
});
