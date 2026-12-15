# Live decode: measurements

What has been measured for live decode (build plan step 1, the spike), and how. Anything not listed here is still an estimate.

## The spike

`extension/spike/` is an unpacked Manifest V3 extension for `youtube.com/watch` and `youtube.com/embed`. It makes no network requests. For every frame the browser shows (`requestVideoFrameCallback`) it reads one confidence value per ATV cell on the GPU, then logs:

- **Tag:** whether the frame's format 3 tag passes its CRC as read, without the Reed-Solomon repair (so it passes only when all 128 tag bits came through).
- **Wrong bits:** compared with the same frame of the original video, read the way ATV's native reader reads it (`make-reference.mjs` writes that reference file). Frames are matched by their tag, or by playback time when the tag fails.
- **Lost frames:** frames the browser did not present (`presentedFrames` gaps) and frames that never reached the callback, plus how many groups of 15 data frames lost any.
- **Read time:** from the callback to the cell values being back, and how long the page's main thread was blocked.

Results are logged to the console with the prefix `[ATV]` and saved as JSON with Export.

**Reader.** The centre half x half pixels of each cell are averaged (BT.709 luma), as ATV's native reader does (`grid.rs`). When the stream is smaller than the upload, the same points are sampled with bilinear filtering; ATV itself rescales with Lanczos first. WebGPU (compute shader on an external texture) is tried first, then WebGL2 (fragment shader, 4 cells per output pixel, `readPixels` of 129,600 bytes for 1080p 4 x 4). WebGL2 can also read back asynchronously (pixel buffer and fence).

## Test videos (16 Dec 2026)

12,000,000 random bytes, `atv encode … --res 1080p --mode robust --cell 4 --parity 64 --fps N --no-encrypt --no-compress` (format 5, so format 3 Robust frames), 887 frames each:

| Video | Settings | Length | Size |
|---|---|---|---|
| L30.mp4 | 1080p, 4 x 4, strong, 30 fps (the Standard tier's grid) | 30 s | 52.9 MB |
| L60.mp4 | the same at 60 fps (the High tier's grid) | 15 s | 50.8 MB |
| L30-720p.mp4 | L30 scaled to 1280 x 720 (ffmpeg Lanczos, libx264 CRF 18) | 30 s | 260 MB |

Both originals restore natively. `atv measure L30.mp4 L30-720p.mp4`: 0.0000% wrong bits (native reading rescales to 1080p first). The JavaScript tag reader read all 885 data-frame tags of the L30 reference correctly.

## Local results (16 Dec 2026, Chrome 159, Windows 11)

Played from a local test page (`extension/spike/test.html`) that runs the same reader as the extension.

**Important:** this Chrome was rendering with the **Microsoft Basic Render Driver** (Windows' software renderer), not the laptop's RTX 4050 or Intel UHD, so WebGPU had no adapter and WebGL2 ran on the CPU. The read times and lost frames below are a worst case, not what a computer using its graphics chip would see.

| Video | Reader | Wrong bits | Tags read | Read time, average | Frames lost by the browser |
|---|---|---|---|---|---|
| L30 (1080p stream) | WebGL2 | 0 | all data frames | 14.7 ms | 7 of 887; worst group lost 2 of 15 |
| L30-720p (720p stream) | WebGL2 | 0 | all data frames | 9.4 ms | 10; worst group lost 6 |
| L60 (1080p stream) | WebGL2 | 0 | all frames read | 19-52 ms (varied between runs) | 289-656: most frames, as a read takes longer than a 60 fps frame |
| L30 | WebGL2, asynchronous read-back | 0 | | 70 ms (46 ms on the main thread) | 367: slower than reading at once on a software renderer |

What this shows:

- **The cells come through the browser exactly.** Every frame read was bit-for-bit the native reading, at 1080p and from a 720p stream sampled directly.
- **The frame read can be later than the callback says.** Under load the frame read was up to 2 frames after the one `mediaTime` names, so frames must be placed by their tag (live tags will carry segment and group numbers), not by time.
- **Speed needs the graphics chip.** On the software renderer, 60 fps is out of reach and 30 fps loses a few frames. To measure again with Chrome using the GPU (`chrome://gpu` should not say "Basic Render Driver").

## YouTube results

Not measured yet. Needs: the two test videos uploaded as unlisted, the extension loaded, and Chrome using the graphics chip. Questions to answer: are YouTube's frames readable from the page; is 60 fps usable (the High tier); does a 1080p 4 x 4 video survive YouTube's 720p.
