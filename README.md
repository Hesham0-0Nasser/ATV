<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/atv-header-dark.png">
  <img alt="ATV — Anything To Video" src="assets/atv-header-light.png" width="100%">
</picture>

<p align="center"><em>Watched by many. Opened by the right ones.</em></p>


**ATV** turns any file or folder into a black-and-white pixel video (black = 0, white = 1), and turns that video back into the exact same files. Lock it with a password or a key file, keep it on a drive, or put it on YouTube or WhatsApp and restore the files from the copy the site gives back.

<p align="center">
  <img alt="Encode: two folders added, YouTube chosen as the destination, a strong password" src="assets/screenshot-encode.png" width="49%">
  <img alt="Encoding: live preview of the frames being written" src="assets/screenshot-encoding.png" width="49%">
</p>
<p align="center">
  <img alt="Decode: a locked video, asking for its password" src="assets/screenshot-decode.png" width="49%">
  <img alt="Files restored, integrity confirmed" src="assets/screenshot-restored.png" width="49%">
</p>

## What it does

- **Any input.** Files, folders, several at once. Names, folders and dates come back as they were.
- **Exact.** Every restore is checked against a SHA-256 of the original data; nothing half-restored is ever left behind.
- **Two modes.**
  - **Lossless:** one pixel per bit (FFV1). The video is about the size of your files, or smaller for documents. For your own drives and cloud storage, sent as a file.
  - **Robust:** blocks of 4 × 4 or 8 × 8 pixels with LDPC error correction (H.264, or AV1 for smaller uploads). Made to survive sites that re-compress video.
- **Where is this video going?** Pick *Keep as a file*, *WhatsApp from a phone* or *YouTube* and ATV chooses the settings that were tested to work there. *Custom* lets you choose everything yourself.
- **Encryption.** XChaCha20-Poly1305 with a key from a password (Argon2id), a key file, or both. An encrypted video looks like random static; without the secret it cannot be turned back into files. Passwords that are easy to guess are refused unless a key file is used too.
- **Lock for people, and sign.** Create an identity, share its public file, and others can lock a video so that only you can open it, with no password to send. Videos can also carry your signature, kept inside the encryption. Both use post-quantum algorithms (ML-KEM-1024 and ML-DSA-87) together with X25519 and Ed25519, so they hold unless both are broken. The post-quantum libraries have not been independently audited yet. An identity file can have a passphrase; without one, anyone with a copy can use it, so keep it private.
- **Time capsules.** Lock a video to a date and time: nobody can open it before then, not even you. By default the password or people are still needed after the date; you can also let anyone with the video open it then. It uses the public drand beacon (the League of Entropy), so opening needs the internet once. Unlike the other locks, the time lock is not post-quantum.
- **Live videos (preview).** Upload a live video to YouTube and watch the video inside it right there in YouTube's player, with the ATV browser extension for Chrome: no download, no restore. Live videos are always locked and signed; a video locked for you just plays, a password video asks for the password and can remember it. Make one with `atv encode --live` (not in the app yet); it needs ffmpeg's full build, which ATV installs.
- **Contacts and groups.** Add people from their invite link or code, mark them Verified once you have compared fingerprints, and lock a video for a whole group in one step. Contacts stay on your computer; a video never says who it is locked for.
- **Compression.** zstd with long-distance matching, so data repeated within 512 MB, such as copies of a file in different folders, is stored once. ATV measures the real size before you start.
- **Restore from YouTube links.** Paste a link on the Decode screen; ATV downloads the best copy and restores it.
- **Live preview, progress and history**, light and dark, the system accent colour.

## Install

### Windows 10 and 11

Download from the Releases page:

- **`ATV_<version>_x64-setup.exe`**: installs for your user only, no admin rights, Start menu entry, uninstaller.
- **`ATV_<version>_x64-portable.zip`**: no install. `AnythingToVideo.exe` is the app; `atv.exe` is the command-line tool.

On first start, a short setup wizard installs the free tools ATV works with, from their official releases, checking each download against the published checksum:

- **ffmpeg** (required): writes and reads the videos.
- **yt-dlp** and a JavaScript runtime such as **Deno** (optional): only for opening videos from YouTube links.

<p align="center"><img alt="The first-run setup wizard" src="assets/screenshot-setup.png" width="60%"></p>

You can run the wizard again from Settings → Tools, which also keeps the tools up to date.

### Browser extension: ATV live (preview, Chrome on Windows)

Download `ATV-live-extension_<version>.zip` from the Releases page and unzip it to a folder you keep. Then:

1. Open `chrome://extensions`, turn on **Developer mode**, choose **Load unpacked** and pick that folder.
2. For videos locked for you, run `powershell -ExecutionPolicy Bypass -File register-host.ps1` once in that folder. It tells Chrome about the helper (`atv.exe`, next to the script), for your Windows user only. Password videos work without this step.

Your identity never enters the browser: the helper sends back only the key of the video you are watching. YouTube must play at 720p or higher.

### macOS

Not yet packaged or tested on a Mac. Build it from source (below), and install the tools with Homebrew:

```
brew install ffmpeg yt-dlp deno
```

## Use it

1. **Encode:** add files or folders, choose where the video is going, set a password or a key file, and press **Create Video**. ATV checks the finished video before it says it is done.
2. **Decode:** drop the video (or paste a YouTube link), give the password or key file, and press **Restore Files**.

**Keep your password or key file safe.** Without it, the files cannot be recovered by anyone, including you.

### Command line

```
atv encode <files or folders> -o video.mkv             # Lossless, asks for a password
atv encode <input> -o video.mp4 --mode robust --cell 8   # Robust
atv decode video.mkv -o restored
atv info video.mkv
atv keygen my.atvkey
atv identity new me.atvid --name "Your Name" --passphrase   # your identity, locked with a passphrase
atv identity export me.atvid me.atvpub                 # the public file to share
atv identity invite me.atvid                           # your invite link, for Contacts in the app
atv encode <input> -o v.mkv --to friend.atvpub --sign me.atvid   # lock for a friend, signed
atv decode v.mkv -o restored --identity me.atvid
atv encode <input> -o v.mkv --open-after 2027-06-01     # a time capsule, with a password too
atv encode <input> -o v.mkv --open-after +30d --anyone-after-date   # anyone can open it after 30 days
```

`atv encode --help` lists every option (`--res 4k`, `--key-file`, `--no-encrypt`, `--smallest`, `--av1`, `--fps`, ...).

## How it works

```
files ─► tar ─► zstd ─► + SHA-256 ─► encrypt in chunks ─► frames ─► [error correction] ─► pixels ─► ffmpeg ─► video
```

Restoring runs the same steps backwards and ends with the SHA-256 check. The first two frames of every video hold a small header (mode, cell size, encryption settings), drawn in large blocks so it can be read even from a damaged or resized copy. File names and sizes are inside the encrypted data, never in the header.

Robust mode spreads every error-correction codeword across a group of 15 frames, so a damaged or even lost frame can be repaired from the others.

The exact video format, the encryption, the error correction and the measurements behind every choice are in the [technical specification](docs/project-spec.md).

## Build from source

Needs [Rust](https://rustup.rs) 1.90 or newer and ffmpeg (for the tests and to run it).

```
cargo run --release -p atv-gui              # the app
cargo run --release -p atv-cli -- --help    # the command-line tool
cargo test --workspace                      # tests (the larger ones need ffmpeg and ffprobe)
```

Release packages need the Tauri CLI (`cargo install tauri-cli --version "^2" --locked`):

```
powershell -ExecutionPolicy Bypass -File scripts\build-windows.ps1   # installer + portable zip in dist\
sh scripts/build-macos.sh                                           # .dmg in dist/ (untested)
```

The code is a Cargo workspace: `crates/atv-core` does all the work and has no GUI dependencies, `crates/atv-cli` is the command-line tool, and `crates/atv-gui` is the desktop app (Tauri 2, plain HTML, CSS and JavaScript in `crates/atv-gui/web`).

## Good to know

- Uploading videos that hold data may go against a site's terms of use. That is your call.
- Robust mode was tested with real uploads to YouTube (every copy it made, 720p to 4K, restored) and WhatsApp on Android. Sites change how they compress video; keep your originals.
- **[Test vectors](test-vectors/):** the 2 MB input, the original videos, and the real copies WhatsApp and YouTube returned, with checksums and measured damage, so anyone can check a new phone or a site's new compression against the same data.
- Robust videos are several times larger than the data they carry, and WhatsApp's setting uses a low frame rate, so large folders make long videos.

## Credits

Made by **[Hesham Nasser (@Hesham0-0Nasser)](https://github.com/Hesham0-0Nasser)**.

ATV builds on [ffmpeg](https://ffmpeg.org), [yt-dlp](https://github.com/yt-dlp/yt-dlp), [Deno](https://deno.com), [Tauri](https://tauri.app), [RustCrypto](https://github.com/RustCrypto) (Argon2, XChaCha20-Poly1305), [zstd](https://facebook.github.io/zstd/) and [zxcvbn](https://github.com/shssoichiro/zxcvbn-rs).

## Licence

Copyright (C) 2026 Hesham Nasser.

ATV is free software: you can redistribute it and/or modify it under the terms of the GNU General Public License, version 3, as published by the Free Software Foundation. It is distributed in the hope that it will be useful, but WITHOUT ANY WARRANTY; see [LICENSE](LICENSE) for details.
