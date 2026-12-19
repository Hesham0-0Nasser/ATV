// ATV live: the part that runs in YouTube's page (spec 5.4e, build plan
// step 4). It is kept small and generic, so it rarely changes:
//
// - it reads the cells of frames YouTube shows (GPU reader in reader.js) and
//   hands them to the ATV frame;
// - it lays the ATV frame (an extension page, player.html) over YouTube's
//   video, and controls YouTube's video when the frame asks.
//
// Everything that needs a key, and the real video, stays inside the frame,
// which YouTube's scripts cannot read. Nothing here makes network requests.
(function () {
  "use strict";
  if (globalThis.__atvLive) return;
  globalThis.__atvLive = true;

  const GRIDS = {
    "1080p-4": { width: 1920, height: 1080, cell: 4 },
    "1080p-8": { width: 1920, height: 1080, cell: 8 },
  };
  const SAMPLE_EVERY_MS = 1500;

  let video = null;
  let frame = null; // the ATV <iframe>
  let port = null;
  let mode = "hidden"; // hidden | overlay | banner
  let reading = null; // grid name while reading every frame
  let sampling = true;
  let lastSample = 0;
  const readers = {};
  let busy = 0;
  let frames = 0;

  function layout(name) {
    const g = GRIDS[name];
    const cols = g.width / g.cell;
    const rows = g.height / g.cell;
    return { name, ...g, cols, rows, cells: cols * rows };
  }

  // Readers by grid. A WebGPU frame must be read inside the frame callback,
  // so a reader that is still being made skips frames instead of waiting.
  function reader(name) {
    if (!(name in readers)) {
      readers[name] = null;
      globalThis.ATVReader.createReader(layout(name), "auto").then((r) => (readers[name] = r));
    }
    return readers[name];
  }

  // The watch page's own player. YouTube's hover previews on thumbnails are
  // players too (also #movie_player); the frame must never jump to one.
  function player() {
    return (
      document.querySelector("ytd-watch-flexy #movie_player, ytd-watch-grid #movie_player") ||
      document.querySelector("#movie_player:not(.ytp-inline-preview-mode)")
    );
  }

  function adShowing() {
    const host = player();
    return !!host && host.classList.contains("ad-showing");
  }

  // ---------- the ATV frame ----------

  // The frame lives inside YouTube's player, so it stays visible in
  // YouTube's full screen. (Tools that inspect the page, such as some
  // automation extensions, can remove it; it is then made again.)
  function ensureFrame() {
    const host = player();
    if (!host) return;
    if (frame && frame.isConnected && frame.parentElement === host) return;
    frames++;
    console.log(`[ATV live] page: player frame ${frames} made`);
    frame = document.createElement("iframe");
    frame.src = chrome.runtime.getURL("player.html");
    frame.allow = "fullscreen; autoplay";
    frame.setAttribute("allowfullscreen", "");
    frame.style.cssText =
      "position:absolute;z-index:60;border:0;display:none;background:transparent;color-scheme:normal";
    host.appendChild(frame);
    const watched = frame;
    new MutationObserver((changes, observer) => {
      for (const change of changes) {
        if ([...change.removedNodes].includes(watched)) {
          console.log(`[ATV live] page: player frame removed from <${change.target.nodeName.toLowerCase()}>`);
          observer.disconnect();
        }
      }
    }).observe(host, { childList: true });
    // A new channel for every load: the frame's page can load again (when
    // YouTube moves the player), and a port can only be handed over once.
    frame.addEventListener("load", () => {
      if (port) port.close();
      const channel = new MessageChannel();
      port = channel.port1;
      port.onmessage = (e) => command(e.data);
      frame.contentWindow.postMessage({ atvLive: "port" }, new URL(frame.src).origin, [channel.port2]);
      send({ type: "page", url: location.href });
      if (video) send({ type: "yt", event: "attached", ...status() });
    });
    place();
  }

  function place() {
    if (!frame || !video || !frame.parentElement) return;
    const hostBox = frame.parentElement.getBoundingClientRect();
    const box = video.getBoundingClientRect();
    const left = box.left - hostBox.left;
    const top = box.top - hostBox.top;
    if (mode === "badge") {
      // A video locked for someone else: only a small badge.
      Object.assign(frame.style, {
        display: "block",
        left: `${left + 12}px`,
        top: `${top + 12}px`,
        width: "290px",
        height: "34px",
      });
    } else if (mode === "banner") {
      Object.assign(frame.style, {
        display: "block",
        left: `${left}px`,
        top: `${top}px`,
        width: `${box.width}px`,
        height: "56px",
      });
    } else {
      Object.assign(frame.style, {
        display: mode === "overlay" ? "block" : "none",
        left: `${left}px`,
        top: `${top}px`,
        width: `${box.width}px`,
        height: `${box.height}px`,
      });
    }
  }

  function send(message, transfer = []) {
    if (port) port.postMessage(message, transfer);
  }

  // ---------- commands from the frame ----------

  function command(msg) {
    if (!msg) return;
    if (!video && msg.action !== "log") return;
    switch (msg.action) {
      case "log":
        // The frame's progress lines, so they show in the page's console.
        console.log(String(msg.text).slice(0, 500));
        break;
      case "show":
        mode = msg.mode;
        place();
        break;
      case "read":
        reading = msg.grid;
        sampling = false;
        break;
      case "sample":
        reading = null;
        sampling = true;
        break;
      case "play":
        video.play().catch(() => {});
        break;
      case "pause":
        video.pause();
        break;
      case "seek":
        video.currentTime = Math.max(0, msg.time);
        break;
      case "mute":
        video.muted = !!msg.on;
        break;
      case "rate":
        video.playbackRate = msg.rate;
        break;
      default:
        break;
    }
  }

  // ---------- frames ----------

  function status(extra = {}) {
    return {
      time: video.currentTime,
      paused: video.paused,
      duration: video.duration,
      rate: video.playbackRate,
      streamWidth: video.videoWidth,
      streamHeight: video.videoHeight,
      ad: adShowing(),
      hidden: document.hidden,
      ...extra,
    };
  }

  async function onFrame(meta) {
    if (adShowing() || busy > 2) return;
    if (reading) {
      const r = reader(reading);
      if (!r) return;
      busy++;
      try {
        const pending = r.read(video);
        if (!pending) return;
        const conf = await pending;
        send(
          { type: "frame", grid: reading, conf: conf.buffer, mediaTime: meta.mediaTime, presented: meta.presentedFrames, ...status() },
          [conf.buffer],
        );
      } finally {
        busy--;
      }
    } else if (sampling && performance.now() - lastSample > SAMPLE_EVERY_MS) {
      lastSample = performance.now();
      for (const grid of Object.keys(GRIDS)) {
        const r = reader(grid);
        if (!r) continue;
        const pending = r.read(video);
        if (!pending) continue;
        const conf = await pending;
        send({ type: "sample", grid, conf: conf.buffer, mediaTime: meta.mediaTime, ...status() }, [conf.buffer]);
      }
    }
  }

  function attach() {
    const host = player();
    const found = host && host.querySelector("video");
    if (!found || found === video) return;
    video = found;
    const v = video;
    const tick = (now, meta) => {
      if (v !== video) return;
      v.requestVideoFrameCallback(tick);
      onFrame(meta).catch(() => {});
    };
    v.requestVideoFrameCallback(tick);
    for (const event of ["play", "pause", "seeked", "seeking", "ratechange", "ended", "resize", "waiting", "playing"]) {
      v.addEventListener(event, () => send({ type: "yt", event, ...status() }));
    }
    ensureFrame();
    send({ type: "yt", event: "attached", ...status() });
  }

  document.addEventListener("visibilitychange", () => video && send({ type: "yt", event: "visibility", ...status() }));
  // YouTube is a single-page app: the page and its <video> change in place.
  document.addEventListener("yt-navigate-finish", () => {
    mode = "hidden";
    reading = null;
    sampling = true;
    place();
    send({ type: "page", url: location.href });
    setTimeout(attach, 500);
  });
  setInterval(() => {
    attach();
    ensureFrame();
    place();
    if (video) send({ type: "yt", event: "tick", ...status() });
  }, 500);
  new ResizeObserver(() => place()).observe(document.documentElement);
  window.addEventListener("scroll", () => place(), { passive: true });
})();
