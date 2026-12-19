// ATV live decode, build plan step 2: run the WebAssembly core in a Worker.
// Messages: {id, cmd: "load", url} | {id, cmd: "recoverDump", dump} |
// {id, cmd: "bench"}. Replies {id, result} or {id, error}.
"use strict";
let ex = null;

const heap = () => new Uint8Array(ex.memory.buffer);
function put(bytes) {
  const ptr = ex.atv_alloc(bytes.length);
  if (!ptr) throw new Error("out of memory");
  heap().set(bytes, ptr);
  return ptr;
}
const enc = new TextEncoder();

async function load(url) {
  const { instance } = await WebAssembly.instantiateStreaming(fetch(url), {});
  ex = instance.exports;
  return { exports: Object.keys(ex).length };
}

// Dump made by the test page: "ATVSOFT1", u32 height, cell, parity, cells,
// groups, first group; then per group u32 present-mask + 15 x cells bytes.
async function recoverDump(buffer) {
  const view = new DataView(buffer);
  const magic = new TextDecoder().decode(new Uint8Array(buffer, 0, 8));
  if (magic !== "ATVSOFT1") throw new Error("not a soft dump");
  const [height, cell, parity, cells, groups] = [8, 12, 16, 20, 24].map((o) => view.getUint32(o, true));
  const reader = ex.atv_group_new(height, cell, parity);
  if (!reader) throw new Error("bad grid");
  if (ex.atv_group_cells(reader) !== cells) throw new Error("cell count differs");
  const blockLen = ex.atv_group_block_len(reader);
  const softPtr = ex.atv_alloc(cells * 15);
  const blockPtr = ex.atv_alloc(blockLen);
  const all = new Uint8Array(blockLen * groups);
  const repaired = [];
  let ms = 0;
  let offset = 32;
  for (let g = 0; g < groups; g++) {
    const mask = view.getUint32(offset, true);
    heap().set(new Uint8Array(buffer, offset + 4, cells * 15), softPtr);
    offset += 4 + cells * 15;
    const t0 = performance.now();
    const r = ex.atv_group_recover(reader, softPtr, mask, blockPtr);
    ms += performance.now() - t0;
    repaired.push(Number(r));
    if (r >= 0) all.set(heap().subarray(blockPtr, blockPtr + blockLen), g * blockLen);
  }
  ex.atv_group_free(reader);
  const hash = [...new Uint8Array(await crypto.subtle.digest("SHA-256", all))]
    .map((b) => b.toString(16).padStart(2, "0"))
    .join("");
  return { groups, blockLen, repaired, failed: repaired.filter((r) => r < 0).length, hash, msTotal: ms, msPerGroup: ms / groups };
}

function timeIt(fn, minMs = 300) {
  let n = 0;
  const t0 = performance.now();
  let t = t0;
  while (t - t0 < minMs) {
    fn();
    n++;
    t = performance.now();
  }
  return (t - t0) / n;
}

function bench() {
  const out = {};
  // Argon2id, ATV's settings (64 MiB, 3 passes, 4 lanes, run on one thread here).
  const pw = enc.encode("violet harbour lantern seventeen");
  const pwPtr = put(pw);
  const saltPtr = put(new Uint8Array(32).fill(1));
  const keyPtr = ex.atv_alloc(32);
  let t0 = performance.now();
  const ok = ex.atv_argon2id(pwPtr, pw.length, saltPtr, 32, keyPtr);
  out.argon2idMs = +(performance.now() - t0).toFixed(1);
  out.argon2idOk = ok === 0;
  // Signature check: ML-DSA-87 + Ed25519 over a header and a hash.
  const secretPtr = put(new Uint8Array(32).fill(5));
  const headerPtr = put(new Uint8Array(128).fill(1));
  const shaPtr = put(new Uint8Array(32).fill(2));
  const sigLen = ex.atv_signature_len();
  const sigPtr = ex.atv_alloc(sigLen);
  out.signOk = ex.atv_sign_test(secretPtr, headerPtr, shaPtr, sigPtr) === sigLen;
  out.verifyMs = +timeIt(() => ex.atv_verify(sigPtr, sigLen, headerPtr, shaPtr)).toFixed(2);
  out.verifyOk = ex.atv_verify(sigPtr, sigLen, headerPtr, shaPtr) === 1;
  // XChaCha20-Poly1305 and SHA-256 on a 1 MB buffer (a segment is 0.6-1.6 MB).
  const MB = 1 << 20;
  const buf = ex.atv_alloc(MB + 16);
  const aadPtr = put(new Uint8Array(32).fill(3));
  const nonce = put(new Uint8Array(24).fill(4));
  const sealMs = timeIt(() => ex.atv_seal(keyPtr, nonce, aadPtr, 32, buf, MB));
  ex.atv_seal(keyPtr, nonce, aadPtr, 32, buf, MB);
  // Open a copy each time so the tag stays valid.
  const sealed = heap().slice(buf, buf + MB + 16);
  const openMs = timeIt(() => {
    heap().set(sealed, buf);
    ex.atv_open(keyPtr, nonce, aadPtr, 32, buf, MB);
  });
  heap().set(sealed, buf);
  out.openOk = ex.atv_open(keyPtr, nonce, aadPtr, 32, buf, MB) === 0;
  out.sealMBps = +(1000 / sealMs).toFixed(0);
  out.openMBps = +(1000 / openMs).toFixed(0);
  const shaOut = ex.atv_alloc(32);
  out.sha256MBps = +(1000 / timeIt(() => ex.atv_sha256(buf, MB, shaOut))).toFixed(0);
  return out;
}

onmessage = async (event) => {
  const { id, cmd } = event.data;
  try {
    let result;
    if (cmd === "load") result = await load(event.data.url);
    else if (cmd === "recoverDump") result = await recoverDump(event.data.dump);
    else if (cmd === "bench") result = bench();
    else throw new Error(`unknown command ${cmd}`);
    postMessage({ id, result });
  } catch (error) {
    postMessage({ id, error: String(error && error.message ? error.message : error) });
  }
};
