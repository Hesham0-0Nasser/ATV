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

## YouTube results (16 Dec 2026)

The owner uploaded L30 and L60 as unlisted videos. Chrome 159 on the development laptop, now using the Intel UHD graphics (WebGPU available); the extension read YouTube's own player with WebGPU. YouTube had made H.264 and AV1 copies at 360p to 1080p (VP9 only at 360p so far).

**In the YouTube page (extension):**

| Video | Stream YouTube played | Wrong bits | Tags read | Frames read | Read time (main thread) |
|---|---|---|---|---|---|
| L30 | 1080p30 AV1 (itag 399) | **0** | 100% | 878 of 887; 1 dropped; 2 groups short, worst by 6 (at the start) | 5.1 ms (0.35 ms) |
| L60 | 1080p60 H.264 (itag 299) | **0** | 100% | 886 of 887; none lost | 4.8 ms (0.27 ms) |
| L30 | 480p30 AV1 (itag 397), YouTube's own choice for the small player | 4.3% average, 5.1% worst | 8% | 885 | 4.4 ms |
| L60 | 480p AV1 (after a failed switch to 720p60) | 4.4% average | 3% | 31: the player stalled | |

Switching YouTube's player to 720p failed in this browser ("An error occurred", for both videos, and the player then fell back to 480p), so 720p could not be measured inside the page. Instead YouTube's 720p copies were downloaded with yt-dlp and played on the local test page with the same reader:

| YouTube copy | Native `atv measure` (Lanczos to 1080p): average / worst | Browser reader (direct sampling): average / worst | Tags read | Native restore |
|---|---|---|---|---|
| L30 720p30 AV1 (398) | 0.0028% / 0.0147% | 0.0023% / 0.0108% | 100% | yes (2,722 bytes repaired) |
| L30 720p30 H.264 (136) | 0.034% / 0.140% | 0.018% / 0.046% | 99% | |
| L60 720p60 AV1 (398) | 0.0030% / 0.0116% | 0.0024% / 0.0116% | 99.8% | |
| L60 720p60 H.264 (298) | 0.034% / 0.134% | not run | | yes (33,376 bytes repaired) |
| L30 480p AV1 (397) | 3.90% / 4.63% (855 of 885 frames past repair) | | | **no** |

Lost frames on the local page: the player itself dropped 0-6 frames per run, but the reader's callback was skipped for 7-26 frames per run (L60 720p60 AV1, second run: 860 of 887 read, 23 of 59 groups short, the worst by 4). The first run after opening a page was much worse (up to 752 of 887 missed at 720p60), probably GPU warm-up. In the spike the bit counting and statistics run on the page's main thread after every frame; the real reader moves that work to a worker (step 2).

## Answers to the spike's questions

1. **Are YouTube's frames readable from the page?** Yes. YouTube's video element gives its frames to WebGPU without any cross-origin block, and at 1080p (AV1 and H.264) every bit and every tag came through, at about 5 ms of GPU time and under 1 ms of main-thread time per frame on the Intel UHD graphics.
2. **Is 60 fps usable?** At 1080p60: 0 wrong bits and no lost frames. YouTube's 720p60 copies are as clean as the 720p30 ones (0.003% AV1, 0.03% H.264). So the High tier looks possible, on this laptop.
3. **Does 1080p 4 x 4 survive YouTube's 720p?** Yes: at most 0.14% wrong bits in any frame, far inside what strong LDPC repairs, and the copies restore natively. **480p does not** (about 4% wrong, unrecoverable).

Findings for the design:

- **The quality prompt is essential, and early.** YouTube chose 480p by itself for a normal-size player, and 480p is unreadable. The extension must detect a stream below 720p at once and ask for 1080p; asking for 720p is not enough on its own, as switching to 720p failed here.
- **Frames must be placed by their tag.** The frame read was up to 2 frames after the one the callback's time names.
- **Callbacks get skipped when the page is busy**, even when the player drops nothing. Keep the main thread to the GPU dispatch only, and rely on the per-segment parity group; a 4-frame gap in one group was seen.

Not measured yet: other computers (a dedicated GPU, a weaker laptop), Firefox and Edge, YouTube's VP9 copies (not made yet when tested), long videos, and 720p inside the YouTube page.

## Step 2: the decoder in WebAssembly (16 Dec 2026)

`atv-core` builds for `wasm32-unknown-unknown` without its `native` feature (spec 11.1), and `crates/atv-wasm` wraps `atv_core::live` in plain exports. Release build: 537 KB, no imports (515 KB with SIMD). It runs in a Worker (`extension/spike/wasm-worker.js`, test page `wasm-test.html`).

**Same output as native.** YouTube's most damaged copy, L30 720p H.264 (itag 136), was stepped through frame by frame on the local page and every frame read with the GPU reader (WebGPU, bilinear sampling at 720p: 0.018% wrong bits on average, 0.046% worst; 6 of 885 tags failed their CRC without repair). The cell values of all 59 groups were saved and repaired:

| Build | Groups repaired | SHA-256 of all 59 repaired blocks | Time per group |
|---|---|---|---|
| Native (release, `examples/recover_dump.rs`) | 59 of 59, all equal to the original | `6df18329…de990570` | 127-132 ms |
| WebAssembly in a Worker (Chrome 159) | 59 of 59 | `6df18329…de990570` (identical) | 308 ms |
| WebAssembly with SIMD | 59 of 59 | identical | 302 ms |

So LDPC repairs from the browser's own confidence values, sampled straight from the 720p frame, not only from ATV's native Lanczos rescale. Each group repaired 225-342 bytes. A clean group (as YouTube's 1080p stream gives) costs natively 36 ms against about 130 ms for this damaged one; WebAssembly is about 2.4 times slower than native.

**What the tiers need** (one group is 205,540 bytes at 1080p 4 x 4 strong; each 2-second segment adds one parity group to its data groups, 3 + 1 at 30 fps, 7 + 1 at 60 fps):

| Tier | Groups to repair per second of video | Worker time per second, at 308 ms a group (damaged 720p worst case) | Workers needed |
|---|---|---|---|
| Standard (30 fps) | 2 | 0.62 s | 1 |
| High (60 fps) | 4 | 1.23 s | 2 |

(The parity group only needs repairing when a data group failed, so it is not counted.) Clean 1080p groups should cost about a third of this (estimate, from the native ratio). SIMD does not speed up the LDPC decoder as written (it was not written for SIMD).

**Crypto in WebAssembly** (one Worker, Intel i7-13650HX laptop):

| Step | Plain | SIMD | Needed |
|---|---|---|---|
| Argon2id, 64 MiB, 3 passes, 4 lanes on one thread | 580 ms | 589 ms | once per password video |
| ML-DSA-87 + Ed25519 signature check | 4.5 ms | 3.9 ms | once per video (the Merkle root) |
| XChaCha20-Poly1305 open | 96 MB/s | 103 MB/s | 0.41 MB/s (Standard), 0.82 MB/s (High) |
| XChaCha20-Poly1305 seal | 58 MB/s | 103 MB/s | (encoding only) |
| SHA-256 (Merkle checks) | 70 MB/s | 82 MB/s | same as above |

Everything except the LDPC repair is far faster than needed. The LDPC repair is the part to watch: one Worker keeps up with Standard, High needs two, on this laptop. Weaker computers are not measured.

## Step 3: the live encoder (16 Dec 2026)

The format is in spec 5.4e. Measured on the development laptop with gyan.dev's ffmpeg 8.1 full build (SVT-AV1 4.0.1):

- **SVT-AV1 rate control.** Plain `-b:v 2000k` overshot the 2-second budget by 55% on the first fragment (954 KB). `-maxrate` is refused without `-crf` ("Max Bitrate only supported with CRF mode"). Capped CRF (`-crf 35 -maxrate 2100k`) gave fragments of 550-650 KB on a deliberately hard test picture (testsrc2), at most about 20% over the cap. So the encoder starts at 80% of a segment's room and encodes again with a lower cap if a fragment is still too big.
- **Key frames.** `-g 60` with `keyint=60:scd=0` put a key frame at exactly every 2 seconds; `+frag_keyframe` made one fragment per key frame.
- **Playback.** Chrome 159's Media Source player (`av01.0.05M.08, opus`) played the setup data plus one fragment from the middle at its own time (4.0-6.0 s), and fragments with a gap between them, with no dropped frames.
- **Whole video.** A 10-second 720p test clip (testsrc2 + tone) at the Standard tier: 5 segments, 332 frames, 19.8 MB of ATV video, made in 6.3 s (first encode fitted: largest segment 605 KB of 616 KB room). `atv decode` gave back a 2.87 MB, 10.0-second AV1 + Opus file that ffmpeg decodes without an error, in 2.3 s.
- **Survival.** A people-locked live video re-encoded with libx264 CRF 28 restored for its recipient (tests/live.rs).

Not measured yet: long videos, the Safe and High tiers end to end, the encode speed on phones, and real YouTube copies of a live video.

## Step 4: the overlay player on YouTube (16 Dec 2026)

`extension/live/` (load it unpacked; build the decoder first: `cargo build -p atv-wasm --release --target wasm32-unknown-unknown`, then copy `atv_wasm.wasm` to `extension/live/atv.wasm`).

**How it is built, and why.** A probe on youtube.com showed that a content script can run WebAssembly and Media Source, but a Worker made from a blob URL never started (YouTube's page policy). So the player is an extension page (`player.html`) in an iframe laid over YouTube's video: there a Worker runs the decoder, and YouTube's scripts cannot read the frame, so the password and the real video never touch the page. The content script (`shim.js`) only reads frame cells on the GPU, sends them to the frame over a MessageChannel, and plays, pauses, seeks, mutes or changes the speed of YouTube's video when the frame asks. The frame's own policy must allow `'wasm-unsafe-eval'` (it was blocked without it).

**First real run** (the owner's unlisted 60-second password test video `LIVE60`, Standard tier, Chrome 159, Intel UHD, YouTube at 1080p):

- The video was found from a sampled frame within 2 seconds of playing (grid 1080p 4 x 4), the lead-in was read (the player went back to the start for it), and the test password opened it in about a second; "signed by Me" was shown.
- The real video (720p AV1 with Opus) played with sound over YouTube's player, **3.0-3.2 seconds behind YouTube** once settled, with 1-2 seconds buffered; it stalled once for about 3 seconds at the start, while YouTube read the segments after the lead-in again.
- All 30 segments were read and opened; **none was lost**.
- Pause, play and seeking back worked (owner's check); YouTube paused itself when it had read about 8 seconds ahead and resumed later.
- When the password was entered late (45 s in), the segments read while locked were kept and played at once after unlocking.

**The other events of the plan's table**, checked on a local test page (`extension/live/test.html`) that runs the same `shim.js` and player with the LIVE60 file standing in for YouTube's player, and can fake a smaller stream and a hidden tab:

- Speed 1.5x: both players at 1.5x; the video advanced 17.9 s in 12 s, nothing lost, about 4 s behind.
- Hidden tab: both players paused; both resumed when the tab was visible again.
- YouTube at 480p: the player paused and shrank to a 56-pixel banner asking for 1080p (so YouTube's own menu can be reached); at 1080p again it filled the player and played on.
- A lost segment: YouTube went back to its start, it was read again and playback went on.

These checks found and fixed three bugs: the steering loop restarted playback in a hidden tab and at 480p; a lost segment was reported again for every later group of it; and when segments were lost, YouTube could stay paused (it had read "far enough ahead") while the player waited for exactly those segments. Now YouTube always keeps reading while the player is starved, and a loss at more than 1x speed drops back to 1x with a note. Note for testing: the Claude in Chrome tool cannot screenshot a tab while another extension's frame is visible, so the frame sends its progress lines (`[ATV live] …`) to the page's console.

## Step 5: keys (16 Dec 2026)

With the development ATV app running and the helper registered for Chrome, on the owner's unlisted test videos (owner's checks, with the console log):

- **A video locked for people** (`LIVE30 PEOPLE`, locked for the owner's identity and signed by the test identity "Me"): the extension sent the 12 KB lead-in to the app; the app came forward with "Open this video in your browser?"; after "Open in Browser" the video opened (signed by Me) and played.
- **A password video** (`LIVE60`): unlocked from the toolbar popup with "Remember"; after reloading the tab it played again without asking.
- **A video for someone else**: with the app switched to another identity and the kept keys forgotten, `LIVE30 PEOPLE` showed only the small "locked for someone else" badge.

Found on the way: the player frame did not appear after a manifest change until the extension's own policy allowed `'wasm-unsafe-eval'`; key storage and native messaging now go through a background service worker; the page script now picks YouTube's main player, not a hover preview; the same video asking again closes the app's older prompts. The repeated frame reloads seen during testing came from the Claude in Chrome tool inspecting the tab (each one matched a tool call), not from YouTube.

**No confirmation** (owner's decision, 16 Dec 2026). The app no longer asks "Open this video in your browser?": when the identity opens the video, the key goes back at once, and with the app closed the helper does the same from the identity file. Checked by the owner: with the app closed and kept keys forgotten, `LIVE30 PEOPLE` just played; with the app open, it just played with no prompt.
