// ATV live decode spike: read one confidence byte per ATV cell from the
// frame a <video> element is showing, on the GPU. WebGPU compute shader
// first, WebGL2 fragment shader as the fallback.
//
// For each cell, the centre half x half pixels (in the upload's pixels) are
// averaged, as ATV's native reader does (grid.rs read_soft). When the stream
// is smaller than the upload (720p for a 1080p video), the same points are
// sampled with bilinear filtering; ATV itself rescales with Lanczos first,
// so numbers at a smaller size are not directly comparable.
//
// Result: Int8Array, one value per cell, row by row, -127 (surely black)
// to 127 (surely white); a cell that leans white is at least 1.
(function (root) {
  "use strict";

  function params(lay) {
    const half = lay.cell / 2;
    return { samples: half, inset: lay.cell / 4 };
  }

  // ---------- WebGPU ----------

  const WGSL = /* wgsl */ `
struct Params {
  cols: u32, rows: u32, samples: u32, words: u32,
  cell: f32, inset: f32, width: f32, height: f32,
};
@group(0) @binding(0) var frame: texture_external;
@group(0) @binding(1) var smp: sampler;
@group(0) @binding(2) var<storage, read_write> out: array<u32>;
@group(0) @binding(3) var<uniform> p: Params;

fn lean(cell: u32) -> u32 {
  let col = f32(cell % p.cols);
  let row = f32(cell / p.cols);
  var sum = 0.0;
  for (var j = 0u; j < p.samples; j++) {
    for (var i = 0u; i < p.samples; i++) {
      let x = (col * p.cell + p.inset + f32(i) + 0.5) / p.width;
      let y = (row * p.cell + p.inset + f32(j) + 0.5) / p.height;
      let c = textureSampleBaseClampToEdge(frame, smp, vec2f(x, y)).rgb;
      sum += dot(c, vec3f(0.2126, 0.7152, 0.0722));
    }
  }
  let avg = sum / f32(p.samples * p.samples);
  var v = clamp((2.0 * avg - 1.0) * 127.0, -127.0, 127.0);
  if (v > 0.0) { v = max(v, 1.0); } else { v = min(v, 0.0); }
  return u32(i32(round(v)) + 128) & 0xffu;
}

@compute @workgroup_size(64)
fn main(@builtin(global_invocation_id) id: vec3u) {
  let w = id.x;
  if (w >= p.words) { return; }
  let base = w * 4u;
  out[w] = lean(base) | (lean(base + 1u) << 8u) | (lean(base + 2u) << 16u) | (lean(base + 3u) << 24u);
}`;

  class GpuReader {
    static async create(lay) {
      if (!navigator.gpu) throw new Error("WebGPU not available");
      const adapter = await navigator.gpu.requestAdapter();
      if (!adapter) throw new Error("no WebGPU adapter");
      const device = await adapter.requestDevice();
      return new GpuReader(device, lay);
    }

    constructor(device, lay) {
      this.kind = "webgpu";
      this.device = device;
      this.lay = lay;
      const words = lay.cells / 4;
      this.words = words;
      this.bytes = words * 4;
      const module = device.createShaderModule({ code: WGSL });
      this.pipeline = device.createComputePipeline({
        layout: "auto",
        compute: { module, entryPoint: "main" },
      });
      this.sampler = device.createSampler({ magFilter: "linear", minFilter: "linear" });
      this.out = device.createBuffer({
        size: this.bytes,
        usage: GPUBufferUsage.STORAGE | GPUBufferUsage.COPY_SRC,
      });
      this.uniform = device.createBuffer({
        size: 32,
        usage: GPUBufferUsage.UNIFORM | GPUBufferUsage.COPY_DST,
      });
      const { samples, inset } = params(lay);
      const u = new ArrayBuffer(32);
      new Uint32Array(u, 0, 4).set([lay.cols, lay.rows, samples, words]);
      new Float32Array(u, 16, 4).set([lay.cell, inset, lay.width, lay.height]);
      device.queue.writeBuffer(this.uniform, 0, u);
      // Several staging buffers, so a read can start while the last is mapped.
      this.free = [];
      for (let i = 0; i < 3; i++) {
        this.free.push(
          device.createBuffer({
            size: this.bytes,
            usage: GPUBufferUsage.MAP_READ | GPUBufferUsage.COPY_DST,
          }),
        );
      }
    }

    // Must be called inside the frame callback: an external texture expires
    // at the end of the task that imported it. Returns null when every
    // staging buffer is busy (the frame is skipped).
    read(video) {
      const staging = this.free.pop();
      if (!staging) return null;
      const device = this.device;
      const texture = device.importExternalTexture({ source: video });
      const group = device.createBindGroup({
        layout: this.pipeline.getBindGroupLayout(0),
        entries: [
          { binding: 0, resource: texture },
          { binding: 1, resource: this.sampler },
          { binding: 2, resource: { buffer: this.out } },
          { binding: 3, resource: { buffer: this.uniform } },
        ],
      });
      const encoder = device.createCommandEncoder();
      const pass = encoder.beginComputePass();
      pass.setPipeline(this.pipeline);
      pass.setBindGroup(0, group);
      pass.dispatchWorkgroups(Math.ceil(this.words / 64));
      pass.end();
      encoder.copyBufferToBuffer(this.out, 0, staging, 0, this.bytes);
      device.queue.submit([encoder.finish()]);
      return staging.mapAsync(GPUMapMode.READ).then(() => {
        const raw = new Uint8Array(staging.getMappedRange());
        const conf = new Int8Array(raw.length);
        for (let i = 0; i < raw.length; i++) conf[i] = raw[i] - 128;
        staging.unmap();
        this.free.push(staging);
        return conf;
      });
    }
  }

  // ---------- WebGL2 ----------

  const VERTEX = `#version 300 es
in vec2 pos;
void main() { gl_Position = vec4(pos, 0.0, 1.0); }`;

  const FRAGMENT = `#version 300 es
precision highp float;
uniform sampler2D frame;
uniform float cell;
uniform float inset;
uniform vec2 size;
uniform int samples;
out vec4 color;
float lean(float col, float row) {
  float sum = 0.0;
  for (int j = 0; j < samples; j++) {
    for (int i = 0; i < samples; i++) {
      vec2 p = vec2(col * cell + inset + float(i) + 0.5, row * cell + inset + float(j) + 0.5) / size;
      sum += dot(texture(frame, p).rgb, vec3(0.2126, 0.7152, 0.0722));
    }
  }
  float avg = sum / float(samples * samples);
  float v = clamp((2.0 * avg - 1.0) * 127.0, -127.0, 127.0);
  v = v > 0.0 ? max(v, 1.0) : min(v, 0.0);
  return (floor(v + 0.5) + 128.0) / 255.0;
}
void main() {
  float row = floor(gl_FragCoord.y);
  float base = floor(gl_FragCoord.x) * 4.0;
  color = vec4(lean(base, row), lean(base + 1.0, row), lean(base + 2.0, row), lean(base + 3.0, row));
}`;

  class GlReader {
    static async create(lay, async) {
      const reader = new GlReader(lay);
      reader.async = !!async;
      if (async) reader.kind = "webgl2-async";
      return reader;
    }

    constructor(lay) {
      this.kind = "webgl2";
      this.lay = lay;
      const width = lay.cols / 4;
      const canvas = new OffscreenCanvas(width, lay.rows);
      const gl = canvas.getContext("webgl2", { antialias: false, premultipliedAlpha: false });
      if (!gl) throw new Error("WebGL2 not available");
      this.gl = gl;
      const shader = (type, source) => {
        const s = gl.createShader(type);
        gl.shaderSource(s, source);
        gl.compileShader(s);
        if (!gl.getShaderParameter(s, gl.COMPILE_STATUS)) throw new Error(gl.getShaderInfoLog(s));
        return s;
      };
      const program = gl.createProgram();
      gl.attachShader(program, shader(gl.VERTEX_SHADER, VERTEX));
      gl.attachShader(program, shader(gl.FRAGMENT_SHADER, FRAGMENT));
      gl.linkProgram(program);
      if (!gl.getProgramParameter(program, gl.LINK_STATUS)) throw new Error(gl.getProgramInfoLog(program));
      gl.useProgram(program);
      const buffer = gl.createBuffer();
      gl.bindBuffer(gl.ARRAY_BUFFER, buffer);
      gl.bufferData(gl.ARRAY_BUFFER, new Float32Array([-1, -1, 3, -1, -1, 3]), gl.STATIC_DRAW);
      const pos = gl.getAttribLocation(program, "pos");
      gl.enableVertexAttribArray(pos);
      gl.vertexAttribPointer(pos, 2, gl.FLOAT, false, 0, 0);
      const { samples, inset } = params(lay);
      gl.uniform1f(gl.getUniformLocation(program, "cell"), lay.cell);
      gl.uniform1f(gl.getUniformLocation(program, "inset"), inset);
      gl.uniform2f(gl.getUniformLocation(program, "size"), lay.width, lay.height);
      gl.uniform1i(gl.getUniformLocation(program, "samples"), samples);
      gl.uniform1i(gl.getUniformLocation(program, "frame"), 0);
      this.texture = gl.createTexture();
      gl.bindTexture(gl.TEXTURE_2D, this.texture);
      gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, gl.LINEAR);
      gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, gl.LINEAR);
      gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE);
      gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE);
      gl.viewport(0, 0, width, lay.rows);
      this.raw = new Uint8Array(lay.cells);
    }

    // Draw, then copy the small result (one byte per cell) into one of a
    // few pixel buffers and wait for the GPU with a fence, so the page never
    // stalls on the read-back. Row 0 of the read-back is gl_FragCoord.y =
    // 0.5, which the shader used as cell row 0 (the top), so no flip.
    // Returns null when every buffer is busy (the frame is skipped).
    read(video) {
      return this.async ? this.readAsync(video) : this.readSync(video);
    }

    // Simplest path: draw and read back at once (blocks until the GPU is done).
    readSync(video) {
      const gl = this.gl;
      gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, gl.RGBA, gl.UNSIGNED_BYTE, video);
      gl.drawArrays(gl.TRIANGLES, 0, 3);
      gl.readPixels(0, 0, this.lay.cols / 4, this.lay.rows, gl.RGBA, gl.UNSIGNED_BYTE, this.raw);
      const conf = new Int8Array(this.raw.length);
      for (let i = 0; i < this.raw.length; i++) conf[i] = this.raw[i] - 128;
      return Promise.resolve(conf);
    }

    readAsync(video) {
      const gl = this.gl;
      if (!this.free) {
        this.free = [];
        for (let i = 0; i < 3; i++) {
          const pbo = gl.createBuffer();
          gl.bindBuffer(gl.PIXEL_PACK_BUFFER, pbo);
          gl.bufferData(gl.PIXEL_PACK_BUFFER, this.lay.cells, gl.STREAM_READ);
          this.free.push(pbo);
        }
        gl.bindBuffer(gl.PIXEL_PACK_BUFFER, null);
      }
      const pbo = this.free.pop();
      if (!pbo) return null;
      gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, gl.RGBA, gl.UNSIGNED_BYTE, video);
      gl.drawArrays(gl.TRIANGLES, 0, 3);
      gl.bindBuffer(gl.PIXEL_PACK_BUFFER, pbo);
      gl.readPixels(0, 0, this.lay.cols / 4, this.lay.rows, gl.RGBA, gl.UNSIGNED_BYTE, 0);
      gl.bindBuffer(gl.PIXEL_PACK_BUFFER, null);
      const fence = gl.fenceSync(gl.SYNC_GPU_COMMANDS_COMPLETE, 0);
      gl.flush();
      return new Promise((resolve) => {
        const poll = () => {
          const status = gl.clientWaitSync(fence, 0, 0);
          if (status === gl.TIMEOUT_EXPIRED) {
            setTimeout(poll, 1);
            return;
          }
          gl.deleteSync(fence);
          gl.bindBuffer(gl.PIXEL_PACK_BUFFER, pbo);
          gl.getBufferSubData(gl.PIXEL_PACK_BUFFER, 0, this.raw);
          gl.bindBuffer(gl.PIXEL_PACK_BUFFER, null);
          this.free.push(pbo);
          const conf = new Int8Array(this.raw.length);
          for (let i = 0; i < this.raw.length; i++) conf[i] = this.raw[i] - 128;
          resolve(conf);
        };
        poll();
      });
    }
  }

  async function createReader(lay, prefer) {
    if (prefer === "auto") {
      try {
        return await GpuReader.create(lay);
      } catch (error) {
        console.log(`[ATV] WebGPU unavailable (${error.message}); using WebGL2`);
      }
    }
    return GlReader.create(lay, prefer === "webgl2-async");
  }

  root.ATVReader = { createReader };
})(globalThis);
