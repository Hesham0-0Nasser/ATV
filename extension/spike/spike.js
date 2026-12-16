// ATV live decode spike (build plan step 1): watch the page's <video>, read
// every frame the browser shows into ATV cell confidences, and log how
// readable it is: frame tags, wrong bits against the original (when a
// reference file is loaded), frames the browser skipped, and read time.
// No network requests; results go to the console ("[ATV]") and to a JSON
// file the person saves with Export.
(function () {
  "use strict";
  if (globalThis.__atvSpike) return;
  const F = globalThis.ATVFrame;
  const R = globalThis.ATVReader;

  const state = {
    running: false,
    layoutName: "1080p-4",
    fps: 30,
    prefer: "auto",
    reader: null,
    readerKey: "",
    video: null,
    reference: null,
    records: [],
    lastPresented: null,
    lastFrame: null,
    busySkipped: 0,
    inFlight: 0,
    startedAt: 0,
    // When set (test page only), every read frame's cell values are kept,
    // by video frame number, for the WebAssembly check (step 2).
    capture: null,
  };

  // ---------- panel ----------

  const panel = document.createElement("div");
  panel.id = "atv-spike";
  panel.style.cssText =
    "position:fixed;top:64px;left:8px;z-index:2147483647;background:rgba(20,20,24,.92);" +
    "color:#fff;font:12px/1.4 system-ui,sans-serif;padding:8px 10px;border-radius:8px;" +
    "max-width:360px;box-shadow:0 4px 16px rgba(0,0,0,.4)";
  panel.innerHTML = `
    <div style="font-weight:600;margin-bottom:4px">ATV live spike</div>
    <label>Grid <select data-k="layout">
      <option value="1080p-4">1080p 4x4</option><option value="1080p-8">1080p 8x8</option>
      <option value="4k-4">4K 4x4</option><option value="4k-8">4K 8x8</option>
    </select></label>
    <label>fps <select data-k="fps"><option>30</option><option>60</option><option>10</option></select></label>
    <label>Reader <select data-k="prefer"><option value="auto">WebGPU</option><option value="webgl2">WebGL2</option><option value="webgl2-async">WebGL2 async</option></select></label>
    <div style="margin:6px 0;display:flex;gap:4px;flex-wrap:wrap">
      <button data-a="start">Start</button><button data-a="stop">Stop</button>
      <button data-a="reset">Reset</button><button data-a="export">Export</button>
      <label style="cursor:pointer;text-decoration:underline">Reference…<input type="file" data-a="ref" hidden></label>
    </div>
    <div data-k="status" style="white-space:pre-wrap;font-variant-numeric:tabular-nums">Stopped</div>`;
  const $ = (sel) => panel.querySelector(sel);
  const mount = () => document.body && !panel.isConnected && document.body.appendChild(panel);
  mount();
  setInterval(mount, 2000);

  $('[data-k="layout"]').addEventListener("change", (e) => (state.layoutName = e.target.value));
  $('[data-k="fps"]').addEventListener("change", (e) => (state.fps = Number(e.target.value)));
  $('[data-k="prefer"]').addEventListener("change", (e) => (state.prefer = e.target.value));
  $('[data-a="start"]').addEventListener("click", () => start());
  $('[data-a="stop"]').addEventListener("click", () => stop());
  $('[data-a="reset"]').addEventListener("click", () => reset());
  $('[data-a="export"]').addEventListener("click", () => exportJson());
  $('[data-a="ref"]').addEventListener("change", async (e) => {
    const file = e.target.files && e.target.files[0];
    if (file) loadReference(await file.arrayBuffer(), file.name);
  });

  function setSelect(key, value) {
    const el = $(`[data-k="${key}"]`);
    if (el) el.value = String(value);
  }

  function loadReference(buffer, name) {
    try {
      const ref = F.parseReference(buffer);
      ref.name = name;
      state.reference = ref;
      state.layoutName = ref.layout;
      state.fps = ref.fps;
      setSelect("layout", ref.layout);
      setSelect("fps", ref.fps);
      log(`reference ${name}: ${ref.frames} frames, ${ref.layout}, ${ref.fps} fps`);
    } catch (error) {
      log(`reference not loaded: ${error.message}`);
    }
  }

  function log(text) {
    console.log(`[ATV] ${text}`);
  }

  // ---------- reading ----------

  function findVideo() {
    // YouTube's main player; the test page's only video.
    return document.querySelector("#movie_player video, video.html5-main-video") || document.querySelector("video");
  }

  function adShowing() {
    return !!document.querySelector("#movie_player.ad-showing, .html5-video-player.ad-showing");
  }

  async function ensureReader() {
    const key = `${state.layoutName}/${state.prefer}`;
    if (state.reader && state.readerKey === key) return;
    state.reader = await R.createReader(F.layout(state.layoutName), state.prefer);
    state.readerKey = key;
    log(`reader: ${state.reader.kind}, grid ${state.layoutName}`);
  }

  async function start() {
    await ensureReader();
    state.running = true;
    state.startedAt = performance.now();
    attach();
    log("started");
  }

  function stop() {
    state.running = false;
    log(`stopped. ${JSON.stringify(summary())}`);
  }

  function reset() {
    state.records = [];
    state.lastPresented = null;
    state.lastFrame = null;
    state.busySkipped = 0;
  }

  function attach() {
    const video = findVideo();
    if (!video || video === state.video) return;
    state.video = video;
    state.lastPresented = null;
    state.lastFrame = null;
    const tick = (now, meta) => {
      if (state.video !== video) return;
      video.requestVideoFrameCallback(tick);
      onFrame(video, meta);
    };
    video.requestVideoFrameCallback(tick);
    log(`attached to a ${video.videoWidth}x${video.videoHeight} video`);
  }

  // YouTube is a single-page app: the <video> can be replaced.
  document.addEventListener("yt-navigate-finish", () => {
    state.video = null;
    if (state.running) setTimeout(attach, 500);
  });
  setInterval(() => state.running && attach(), 2000);

  function onFrame(video, meta) {
    if (!state.running || video.paused) return;
    if (adShowing()) return;
    const frame = Math.round(meta.mediaTime * state.fps);
    const dropped = state.lastPresented === null ? 0 : meta.presentedFrames - state.lastPresented - 1;
    const gap = state.lastFrame === null || frame <= state.lastFrame ? 0 : frame - state.lastFrame - 1;
    state.lastPresented = meta.presentedFrames;
    state.lastFrame = frame;
    const t0 = performance.now();
    const pending = state.reader.read(video);
    const mainMs = performance.now() - t0;
    if (!pending) {
      state.busySkipped++;
      return;
    }
    state.inFlight++;
    pending.then((conf) => {
      state.inFlight--;
      const ms = performance.now() - t0;
      analyse(conf, {
        frame,
        mediaTime: meta.mediaTime,
        dropped: Math.max(0, dropped),
        gap,
        ms,
        mainMs,
        streamWidth: meta.width || video.videoWidth,
        streamHeight: meta.height || video.videoHeight,
      });
    });
  }

  function analyse(conf, rec) {
    const lay = F.layout(state.layoutName);
    const bits = F.packBits(conf, lay.capacity);
    const tag = F.readTag(bits, lay);
    rec.tagOk = !!tag;
    rec.tagIndex = tag ? tag.index : null;
    // How sure the cells are: share of cells within 16 of mid-grey (of 127).
    let weak = 0;
    for (let i = 0; i < conf.length; i++) if (conf[i] < 16 && conf[i] > -16) weak++;
    rec.weak = weak;
    const ref = state.reference;
    if (ref && ref.layout === state.layoutName) {
      // Align by the tag when it reads (data frame index + 2 header frames);
      // otherwise by time, trying two frames either side, and keep the best.
      // The offset from the time-based frame number is recorded, so a lag
      // between the callback's time and the frame actually read shows up.
      let best = null;
      const candidates = tag ? [tag.index + 2 - rec.frame] : [0, -1, 1, -2, 2];
      rec.alignedBy = tag ? "tag" : "time";
      for (const off of candidates) {
        const n = rec.frame + off;
        if (n < 0 || n >= ref.frames) continue;
        const w = F.wrongBits(bits, ref.data, n * ref.capacity);
        if (best === null || w < best.wrong) best = { wrong: w, off };
      }
      if (best) {
        rec.wrong = best.wrong;
        rec.offset = best.off;
      }
    }
    if (state.capture && rec.offset !== undefined) state.capture.set(rec.frame + rec.offset, conf);
    state.records.push(rec);
  }

  // ---------- results ----------

  function summary() {
    const recs = state.records;
    const lay = F.layout(state.layoutName);
    const out = {
      grid: state.layoutName,
      fps: state.fps,
      reader: state.reader ? state.reader.kind : null,
      frames: recs.length,
      streams: [...new Set(recs.map((r) => `${r.streamWidth}x${r.streamHeight}`))],
    };
    if (!recs.length) return out;
    out.tagOk = +((100 * recs.filter((r) => r.tagOk).length) / recs.length).toFixed(2);
    out.droppedByBrowser = recs.reduce((a, r) => a + r.dropped, 0);
    out.framesNotDelivered = recs.reduce((a, r) => a + r.gap, 0);
    out.busySkipped = state.busySkipped;
    const ms = recs.map((r) => r.ms).sort((a, b) => a - b);
    out.readMsAvg = +(ms.reduce((a, b) => a + b, 0) / ms.length).toFixed(2);
    out.readMsP95 = +ms[Math.floor(ms.length * 0.95)].toFixed(2);
    const main = recs.map((r) => r.mainMs).sort((a, b) => a - b);
    out.mainThreadMsAvg = +(main.reduce((a, b) => a + b, 0) / main.length).toFixed(2);
    out.mainThreadMsP95 = +main[Math.floor(main.length * 0.95)].toFixed(2);
    out.weakCellsPct = +((100 * recs.reduce((a, r) => a + r.weak, 0)) / (recs.length * lay.cells)).toFixed(3);
    const measured = recs.filter((r) => r.wrong !== undefined && r.frame >= 2);
    if (measured.length) {
      const bits = lay.capacity * 8;
      const pct = measured.map((r) => (100 * r.wrong) / bits);
      out.wrongPctAvg = +(pct.reduce((a, b) => a + b, 0) / pct.length).toFixed(4);
      out.wrongPctWorst = +Math.max(...pct).toFixed(4);
      out.offsets = {};
      for (const r of measured) out.offsets[r.offset] = (out.offsets[r.offset] || 0) + 1;
      out.alignedByTime = measured.filter((r) => r.alignedBy === "time").length;
      // Groups of 15 data frames (data frames start after 2 header frames).
      const groups = new Map();
      for (const r of measured) {
        const g = Math.floor((r.frame - 2) / 15);
        const set = groups.get(g) || new Set();
        set.add(r.frame + r.offset);
        groups.set(g, set);
      }
      const missing = [...groups.values()].map((s) => 15 - s.size);
      out.groups = groups.size;
      out.groupsMissingFrames = missing.filter((m) => m > 0).length;
      out.worstGroupMissing = Math.max(...missing);
    }
    return out;
  }

  function status() {
    if (!state.running) return;
    $('[data-k="status"]').textContent = Object.entries(summary())
      .map(([k, v]) => `${k}: ${typeof v === "object" ? JSON.stringify(v) : v}`)
      .join("\n");
  }
  setInterval(status, 1000);
  setInterval(() => state.running && state.records.length && log(JSON.stringify(summary())), 5000);

  function exportJson() {
    const body = JSON.stringify(
      {
        page: location.href,
        userAgent: navigator.userAgent,
        reference: state.reference ? state.reference.name : null,
        summary: summary(),
        records: state.records,
      },
      null,
      1,
    );
    const a = document.createElement("a");
    a.href = URL.createObjectURL(new Blob([body], { type: "application/json" }));
    a.download = `atv-spike-${Date.now()}.json`;
    a.click();
    setTimeout(() => URL.revokeObjectURL(a.href), 10000);
  }

  globalThis.__atvSpike = { state, summary, start, stop, reset, loadReference, exportJson };

  // Test hook: the page (or a test driver in the page) can send
  // {atvSpike: id, cmd, ...} with postMessage and gets {atvSpikeReply: id,
  // result}. Commands: start, stop, reset, summary, set {layout, fps,
  // prefer}, ref {name} (loads refs/<name> bundled with the unpacked
  // extension; reference files are not in the repository).
  window.addEventListener("message", async (event) => {
    const msg = event.data;
    if (event.source !== window || !msg || msg.atvSpike === undefined) return;
    let result;
    try {
      if (msg.cmd === "start") await start();
      else if (msg.cmd === "stop") stop();
      else if (msg.cmd === "reset") reset();
      else if (msg.cmd === "set") {
        if (msg.layout) { state.layoutName = msg.layout; setSelect("layout", msg.layout); }
        if (msg.fps) { state.fps = msg.fps; setSelect("fps", msg.fps); }
        if (msg.prefer) { state.prefer = msg.prefer; setSelect("prefer", msg.prefer); }
      } else if (msg.cmd === "probe") {
        // Step 4 check: can a content script run the decoder in a Worker,
        // run WebAssembly, and play its own Media Source video on YouTube?
        const probe = {};
        const wasmBytes = async () => (await fetch(chrome.runtime.getURL("refs/atv.wasm"))).arrayBuffer();
        try {
          const code = "onmessage=async e=>{try{const m=await WebAssembly.instantiate(e.data,{});postMessage('wasm ok, '+Object.keys(m.instance.exports).length+' exports')}catch(x){postMessage('wasm failed: '+x)}}";
          const worker = new Worker(URL.createObjectURL(new Blob([code], { type: "text/javascript" })));
          const bytes = await wasmBytes();
          probe.blobWorker = await new Promise((resolve) => {
            worker.onmessage = (e) => resolve(e.data);
            worker.onerror = (e) => resolve(`worker error: ${e.message || "blocked"}`);
            worker.postMessage(bytes, [bytes]);
            setTimeout(() => resolve("no answer in 5 s"), 5000);
          });
          worker.terminate();
        } catch (error) {
          probe.blobWorker = `failed: ${error}`;
        }
        try {
          const m = await WebAssembly.instantiate(await wasmBytes(), {});
          probe.wasmInContentScript = `ok, ${Object.keys(m.instance.exports).length} exports`;
        } catch (error) {
          probe.wasmInContentScript = `failed: ${error}`;
        }
        try {
          const codecs = 'video/mp4; codecs="av01.0.05M.08, opus"';
          probe.mseType = MediaSource.isTypeSupported(codecs);
          const ms = new MediaSource();
          const v = document.createElement("video");
          v.src = URL.createObjectURL(ms);
          await new Promise((resolve, reject) => {
            ms.addEventListener("sourceopen", resolve, { once: true });
            setTimeout(() => reject(new Error("sourceopen did not fire")), 5000);
          });
          ms.addSourceBuffer(codecs);
          probe.mse = "ok";
        } catch (error) {
          probe.mse = `failed: ${error}`;
        }
        result = { ok: true, probe };
        window.postMessage({ atvSpikeReply: msg.atvSpike, result }, location.origin);
        return;
      } else if (msg.cmd === "ref") {
        const name = String(msg.name).replace(/[^A-Za-z0-9._-]/g, "");
        const response = await fetch(chrome.runtime.getURL(`refs/${name}`));
        loadReference(await response.arrayBuffer(), name);
      }
      result = { ok: true, summary: summary(), reference: state.reference && state.reference.name };
    } catch (error) {
      result = { ok: false, error: String(error && error.message) };
    }
    window.postMessage({ atvSpikeReply: msg.atvSpike, result }, location.origin);
  });
})();
