// ATV live: the decoder, in a Worker inside the extension's frame (spec
// 5.4d). It places frames in their groups by their tags, repairs each group
// (LDPC, then the group's CRC), puts runs back together (one lost group per
// run is rebuilt from its parity group), opens the lead-in with the password,
// then checks every segment against the signed Merkle root and opens it.
// A segment that fails is reported and never handed to the player.
"use strict";

const LEAD = 0xffffffff;
const KIND_DATA = 0;
const KIND_PARITY = 1;
const KIND_LEAD_IN = 2;
const FRAMES = 15;
const KEEP_GROUPS_BEHIND = 2;

let ex = null;
const heap = () => new Uint8Array(ex.memory.buffer);
const readers = {}; // grid -> { ptr, cells, payloadLen, soft, tagOut, payloadOut }
const groups = new Map(); // group number -> { grid, frames, count, tag }
const runs = new Map(); // segment -> { data: [], parity, done }
let lead = null; // { data: [], parity, groups } while collecting
let leadInBytes = null;
let session = 0;
let info = null;
let pendingPassword = null;
const delivered = new Set();
const lost = new Set();
let newestGroup = -1;

function reply(message, transfer) {
  postMessage(message, transfer || []);
}

function readerFor(grid) {
  if (readers[grid]) return readers[grid];
  const cell = grid.endsWith("-8") ? 8 : 4;
  const ptr = ex.atv_group_new(1080, cell, 64);
  if (!ptr) throw new Error(`bad grid ${grid}`);
  const cells = ex.atv_group_cells(ptr);
  const payloadLen = ex.atv_payload_len(ptr);
  readers[grid] = {
    ptr,
    cells,
    payloadLen,
    soft: ex.atv_alloc(cells * FRAMES),
    tagOut: ex.atv_alloc(8),
    payloadOut: ex.atv_alloc(payloadLen),
  };
  return readers[grid];
}

function readTag(r, conf) {
  heap().set(conf, r.soft);
  const index = Number(ex.atv_read_live_tag(r.ptr, r.soft, r.tagOut));
  if (index < 0) return null;
  const t = heap().slice(r.tagOut, r.tagOut + 8);
  const segment = (t[0] | (t[1] << 8) | (t[2] << 16) | (t[3] << 24)) >>> 0;
  return { index, segment, kind: t[4], group: t[5], last: t[6] === 1 };
}

// ---------- groups ----------

function addFrame(grid, buffer) {
  const r = readerFor(grid);
  const conf = new Uint8Array(buffer);
  if (conf.length !== r.cells) return;
  const tag = readTag(r, conf);
  if (!tag) return;
  const number = Math.floor(tag.index / FRAMES);
  let g = groups.get(number);
  if (!g) {
    g = { grid, frames: new Array(FRAMES).fill(null), count: 0, tag };
    groups.set(number, g);
  }
  const f = tag.index % FRAMES;
  if (!g.frames[f]) g.count++;
  g.frames[f] = conf;
  if (number > newestGroup) newestGroup = number;
  // A group is finished when it is full, or when the video has moved on.
  for (const [n, other] of groups) {
    if (other.count === FRAMES || n < newestGroup - KEEP_GROUPS_BEHIND + 1) finishGroup(n, other);
  }
}

function finishGroup(number, g) {
  groups.delete(number);
  const r = readerFor(g.grid);
  let mask = 0;
  const h = heap();
  for (let f = 0; f < FRAMES; f++) {
    const at = r.soft + f * r.cells;
    if (g.frames[f]) {
      h.set(g.frames[f], at);
      mask |= 1 << f;
    } else {
      h.fill(0, at, at + r.cells);
    }
  }
  const ok = ex.atv_recover_payload(r.ptr, r.soft, mask, r.payloadOut) === 0;
  const payload = ok ? heap().slice(r.payloadOut, r.payloadOut + r.payloadLen) : null;
  place(g.tag, payload);
}

function place(tag, payload) {
  if (tag.segment === LEAD) {
    if (leadInBytes) return;
    lead = lead || { data: [], parity: undefined, groups: null };
    if (tag.kind === KIND_LEAD_IN) lead.data[tag.group] = payload;
    if (tag.kind === KIND_PARITY) {
      lead.parity = payload;
      lead.groups = tag.group;
    }
    tryLeadIn();
    return;
  }
  if (delivered.has(tag.segment) || lost.has(tag.segment)) return;
  let run = runs.get(tag.segment);
  if (!run) {
    run = { data: [], parity: undefined, seen: 0 };
    runs.set(tag.segment, run);
  }
  run.seen++;
  if (tag.kind === KIND_PARITY) run.parity = payload;
  else run.data[tag.group] = payload;
  tryRuns();
}

/// Put a run back together: null when two or more groups are missing.
function rebuild(data, parity, count, payloadLen) {
  const missing = [];
  for (let j = 0; j < count; j++) if (!data[j]) missing.push(j);
  if (missing.length > 1 || (missing.length === 1 && !parity)) return null;
  const out = new Uint8Array(count * payloadLen);
  for (let j = 0; j < count; j++) {
    let part = data[j];
    if (!part) {
      part = parity.slice();
      for (let k = 0; k < count; k++) {
        if (k !== j) for (let i = 0; i < payloadLen; i++) part[i] ^= data[k][i];
      }
    }
    out.set(part, j * payloadLen);
  }
  return out;
}

// ---------- the lead-in ----------

function tryLeadIn() {
  if (!lead || lead.groups === null || leadInBytes) return;
  const r = Object.values(readers)[0];
  const bytes = rebuild(lead.data, lead.parity, lead.groups, r.payloadLen);
  if (!bytes) {
    reply({ type: "leadInLost" });
    lead = null;
    return;
  }
  leadInBytes = bytes;
  const ptr = ex.atv_alloc(bytes.length);
  heap().set(bytes, ptr);
  const people = ex.atv_locked_for_people(ptr, bytes.length) === 1;
  ex.atv_free(ptr, bytes.length);
  // Only the lead-in itself, without the zero bytes that fill its groups:
  // "ATVL", version, 3 zero bytes, header (128), slot block, sealed part.
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.length);
  let end = bytes.length;
  try {
    const slots = view.getUint32(136, true);
    const sealed = view.getUint32(140 + slots, true);
    end = Math.min(bytes.length, 144 + slots + sealed);
  } catch {
    // Too short to say: send it whole and let the reader refuse it.
  }
  const copy = bytes.slice(0, end);
  reply({ type: "leadInReady", leadIn: copy.buffer, people }, [copy.buffer]);
  if (pendingPassword !== null) unlock(pendingPassword);
}

function unlock(password) {
  if (!leadInBytes) {
    pendingPassword = password;
    return;
  }
  pendingPassword = null;
  const bytes = new TextEncoder().encode(password);
  const leadPtr = ex.atv_alloc(leadInBytes.length);
  heap().set(leadInBytes, leadPtr);
  const pw = ex.atv_alloc(Math.max(bytes.length, 1));
  heap().set(bytes, pw);
  const s = ex.atv_session_open_password(leadPtr, leadInBytes.length, pw, bytes.length);
  heap().fill(0, pw, pw + bytes.length);
  ex.atv_free(pw, Math.max(bytes.length, 1));
  ex.atv_free(leadPtr, leadInBytes.length);
  opened(s);
}

/// Open with the video's file key (from the ATV app, or kept earlier).
function unlockWithKey(key) {
  if (!leadInBytes || key.length !== 32) return;
  const leadPtr = ex.atv_alloc(leadInBytes.length);
  heap().set(leadInBytes, leadPtr);
  const keyPtr = ex.atv_alloc(32);
  heap().set(key, keyPtr);
  const s = ex.atv_session_open_key(leadPtr, leadInBytes.length, keyPtr);
  heap().fill(0, keyPtr, keyPtr + 32);
  ex.atv_free(keyPtr, 32);
  ex.atv_free(leadPtr, leadInBytes.length);
  opened(s);
}

function opened(s) {
  if (!s) {
    reply({ type: "unlockFailed", code: ex.atv_last_error() });
    return;
  }
  if (session) ex.atv_session_free(session);
  session = s;
  info = JSON.parse(new TextDecoder().decode(result(ex.atv_session_info(session))));
  const setup = result(ex.atv_session_setup(session));
  const keyPtr = ex.atv_alloc(32);
  ex.atv_session_file_key(session, keyPtr);
  const fileKey = heap().slice(keyPtr, keyPtr + 32);
  heap().fill(0, keyPtr, keyPtr + 32);
  ex.atv_free(keyPtr, 32);
  reply({ type: "session", info, setup: setup.buffer, fileKey: fileKey.buffer }, [setup.buffer, fileKey.buffer]);
  tryRuns();
}

function result(len) {
  const ptr = ex.atv_result_ptr();
  return heap().slice(ptr, ptr + Number(len));
}

// ---------- segments ----------

function tryRuns() {
  if (!session || !info) return;
  const r = Object.values(readers)[0];
  const newestSegment = Math.max(-1, ...[...runs.keys()]);
  for (const [s, run] of runs) {
    if (delivered.has(s) || lost.has(s)) {
      runs.delete(s);
      continue;
    }
    const complete = run.parity !== undefined && run.data.filter((d) => d !== undefined).length >= info.dataGroups;
    const presentData = run.data.filter(Boolean).length;
    const ready = presentData === info.dataGroups || (presentData === info.dataGroups - 1 && run.parity);
    if (ready) {
      const payload = rebuild(run.data, run.parity, info.dataGroups, r.payloadLen);
      runs.delete(s);
      openSegment(s, payload);
    } else if (complete || s < newestSegment - 1) {
      // Every group was seen (or the video is well past it) and too much was lost.
      runs.delete(s);
      lost.add(s);
      reply({ type: "lost", segment: s });
    }
  }
}

function openSegment(s, payload) {
  if (!payload) {
    lost.add(s);
    reply({ type: "lost", segment: s });
    return;
  }
  const ptr = ex.atv_alloc(payload.length);
  heap().set(payload, ptr);
  const len = Number(ex.atv_session_open_segment(session, s, ptr, payload.length));
  ex.atv_free(ptr, payload.length);
  if (len < 0) {
    lost.add(s);
    reply({ type: "lost", segment: s, reason: "check" });
    return;
  }
  const fragment = result(len);
  delivered.add(s);
  reply({ type: "fragment", segment: s, bytes: fragment.buffer }, [fragment.buffer]);
}

// ---------- messages ----------

onmessage = async (event) => {
  const msg = event.data;
  try {
    if (msg.type === "init") {
      const { instance } = await WebAssembly.instantiateStreaming(fetch(msg.wasm), {});
      ex = instance.exports;
      reply({ type: "ready" });
    } else if (msg.type === "sample") {
      const tag = readTag(readerFor(msg.grid), new Uint8Array(msg.conf));
      reply({ type: "detect", grid: msg.grid, tag });
    } else if (msg.type === "frame") {
      addFrame(msg.grid, msg.conf);
    } else if (msg.type === "password") {
      unlock(msg.password);
    } else if (msg.type === "key") {
      unlockWithKey(new Uint8Array(msg.key));
    } else if (msg.type === "retry") {
      // Read these segments again (after a seek back).
      for (const s of msg.segments) {
        lost.delete(s);
        delivered.delete(s);
      }
    } else if (msg.type === "seeked") {
      // Frames before the seek are not coming back in order.
      for (const [n, g] of groups) finishGroup(n, g);
      newestGroup = -1;
    }
  } catch (error) {
    reply({ type: "error", message: String(error && error.message ? error.message : error) });
  }
};
