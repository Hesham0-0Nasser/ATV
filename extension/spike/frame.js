// ATV live decode spike: ATV frame layouts, the format 3 frame tag, and
// counting wrong bits. Plain script (no modules), shared by the content
// script and the local test page. See docs/live-decode-measurements.md.
(function (root) {
  "use strict";

  // The four grids an ATV Robust video can use (spec 5.1).
  const LAYOUTS = {
    "1080p-4": { width: 1920, height: 1080, cell: 4 },
    "1080p-8": { width: 1920, height: 1080, cell: 8 },
    "4k-4": { width: 3840, height: 2160, cell: 4 },
    "4k-8": { width: 3840, height: 2160, cell: 8 },
  };

  // Format 3 tag codeword: 16 tag bytes + 32 Reed-Solomon parity bytes,
  // spread evenly over the frame's bytes (robust.rs, LdpcGroupCodec::new).
  const TAG_CODEWORD = 48;
  const TAG_LEN = 16;

  function layout(name) {
    const base = LAYOUTS[name];
    if (!base) throw new Error(`unknown layout ${name}`);
    const cols = base.width / base.cell;
    const rows = base.height / base.cell;
    const capacity = (cols * rows) / 8;
    const tagPositions = [];
    for (let j = 0; j < TAG_CODEWORD; j++) {
      tagPositions.push(Math.floor((j * capacity) / TAG_CODEWORD));
    }
    return { name, ...base, cols, rows, cells: cols * rows, capacity, tagPositions };
  }

  const CRC_TABLE = (() => {
    const table = new Uint32Array(256);
    for (let n = 0; n < 256; n++) {
      let c = n;
      for (let k = 0; k < 8; k++) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1;
      table[n] = c >>> 0;
    }
    return table;
  })();

  function crc32(bytes) {
    let c = 0xffffffff;
    for (const b of bytes) c = CRC_TABLE[(c ^ b) & 0xff] ^ (c >>> 8);
    return (c ^ 0xffffffff) >>> 0;
  }

  // Cell confidences (signed bytes, row by row) to frame bytes: a cell is 1
  // when it leans white, most significant bit first (grid.rs).
  function packBits(conf, capacity) {
    const bits = new Uint8Array(capacity);
    for (let i = 0; i < capacity; i++) {
      let byte = 0;
      const base = i * 8;
      for (let k = 0; k < 8; k++) {
        if (conf[base + k] > 0) byte |= 0x80 >> k;
      }
      bits[i] = byte;
    }
    return bits;
  }

  // Read the tag without Reed-Solomon repair: it passes only when all 128
  // tag bits came through. Returns null when the CRC fails.
  function readTag(bits, lay) {
    const word = lay.tagPositions.slice(0, TAG_LEN).map((p) => bits[p]);
    const crc = (word[12] | (word[13] << 8) | (word[14] << 16) | (word[15] << 24)) >>> 0;
    if (crc32(word.slice(0, 12)) !== crc) return null;
    const index = (word[0] | (word[1] << 8) | (word[2] << 16) | (word[3] << 24)) >>> 0;
    return { index, flags: word[4], reserved: word.slice(5, 12) };
  }

  const POPCOUNT = (() => {
    const t = new Uint8Array(256);
    for (let i = 0; i < 256; i++) t[i] = (i & 1) + t[i >> 1];
    return t;
  })();

  function wrongBits(bits, ref, offset) {
    let wrong = 0;
    for (let i = 0; i < bits.length; i++) wrong += POPCOUNT[bits[i] ^ ref[offset + i]];
    return wrong;
  }

  // Reference file made by make-reference.mjs: "ATVREF01", then u32 LE
  // width, height, cell, frames, fps x 1000, reserved; then each video
  // frame's bytes as ATV's own reader sees them in the original video.
  function parseReference(buffer) {
    const head = new DataView(buffer, 0, 32);
    const magic = new TextDecoder().decode(new Uint8Array(buffer, 0, 8));
    if (magic !== "ATVREF01") throw new Error("not an ATV reference file");
    const width = head.getUint32(8, true);
    const height = head.getUint32(12, true);
    const cell = head.getUint32(16, true);
    const frames = head.getUint32(20, true);
    const fps = head.getUint32(24, true) / 1000;
    const name = `${height === 1080 ? "1080p" : "4k"}-${cell}`;
    const lay = layout(name);
    const data = new Uint8Array(buffer, 32);
    if (data.length !== frames * lay.capacity) throw new Error("reference file is the wrong size");
    return { layout: name, frames, fps, capacity: lay.capacity, data };
  }

  root.ATVFrame = { LAYOUTS, layout, crc32, packBits, readTag, wrongBits, parseReference };
})(globalThis);
