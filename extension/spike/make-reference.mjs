// Make the spike's reference file from an original ATV video: every frame
// read the way ATV's native reader reads it (grid.rs `read`: the centre
// half x half pixels of each cell against mid-grey), so the extension can
// count wrong bits in the copy YouTube plays.
//
//   node make-reference.mjs <original.mp4> <out.ref> --grid 1080p-4 --fps 30 [--ffmpeg path]
import { spawn } from "node:child_process";
import { createWriteStream } from "node:fs";

const args = process.argv.slice(2);
const opt = (name, fallback) => {
  const i = args.indexOf(name);
  return i >= 0 ? args[i + 1] : fallback;
};
const [input, output] = args.filter((a, i) => !a.startsWith("--") && !(args[i - 1] || "").startsWith("--"));
if (!input || !output) {
  console.error("usage: node make-reference.mjs <original.mp4> <out.ref> --grid 1080p-4 --fps 30 [--ffmpeg path]");
  process.exit(2);
}
const grid = opt("--grid", "1080p-4");
const fps = Number(opt("--fps", "30"));
const ffmpeg = opt("--ffmpeg", "ffmpeg");
const [res, cellText] = grid.split("-");
const width = res === "4k" ? 3840 : 1920;
const height = res === "4k" ? 2160 : 1080;
const cell = Number(cellText);
const cols = width / cell;
const rows = height / cell;
const capacity = (cols * rows) / 8;
const frameBytes = width * height;
const half = cell / 2;
const inset = cell / 4;
const threshold = 255 * half * half;

const out = createWriteStream(output);
const head = Buffer.alloc(32);
head.write("ATVREF01", 0, "ascii");
head.writeUInt32LE(width, 8);
head.writeUInt32LE(height, 12);
head.writeUInt32LE(cell, 16);
// Frame count is filled in at the end (byte 20).
head.writeUInt32LE(Math.round(fps * 1000), 24);
out.write(head);

const proc = spawn(ffmpeg, ["-v", "error", "-i", input, "-f", "rawvideo", "-pix_fmt", "gray", "-"], {
  stdio: ["ignore", "pipe", "inherit"],
});
let pending = Buffer.alloc(0);
let frames = 0;

function readFrame(gray) {
  const bits = Buffer.alloc(capacity);
  for (let row = 0; row < rows; row++) {
    const top = row * cell + inset;
    for (let col = 0; col < cols; col++) {
      const left = col * cell + inset;
      let sum = 0;
      for (let dy = 0; dy < half; dy++) {
        const start = (top + dy) * width + left;
        for (let dx = 0; dx < half; dx++) sum += gray[start + dx];
      }
      if (2 * sum > threshold) {
        const cellIndex = row * cols + col;
        bits[cellIndex >> 3] |= 0x80 >> (cellIndex & 7);
      }
    }
  }
  return bits;
}

proc.stdout.on("data", (chunk) => {
  pending = pending.length ? Buffer.concat([pending, chunk]) : chunk;
  while (pending.length >= frameBytes) {
    out.write(readFrame(pending.subarray(0, frameBytes)));
    pending = pending.subarray(frameBytes);
    frames++;
  }
});
proc.on("close", async (code) => {
  if (code !== 0) {
    console.error(`ffmpeg failed (${code})`);
    process.exit(1);
  }
  out.end(async () => {
    const { open } = await import("node:fs/promises");
    const file = await open(output, "r+");
    const count = Buffer.alloc(4);
    count.writeUInt32LE(frames);
    await file.write(count, 0, 4, 20);
    await file.close();
    console.log(`${output}: ${frames} frames, ${grid}, ${fps} fps, ${capacity} bytes each`);
  });
});
