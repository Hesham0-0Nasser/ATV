//! `atv` as the ATV browser extension's native messaging helper (live
//! decode, build plan step 5). Chrome starts this program with the
//! extension's origin as its first argument; it reads one message (a
//! 4-byte little-endian length, then JSON), passes it as one line to the
//! running ATV app over the app's private named pipe, and writes the app's
//! answer back the same way.
//!
//! With the app closed it answers itself (owner's decision, 16 Dec 2026):
//! it reads the identity named in the app's settings, and when that has no
//! passphrase and opens the video, answers with that one video's file key,
//! so a video locked for the person plays like any YouTube video. An
//! identity with a passphrase needs the app (`identity_locked`). The key,
//! never the identity, goes back to the browser.

use std::io::{self, BufRead, BufReader, Read, Write};

/// Chrome limits a message from the browser to 64 MiB; a live lead-in is
/// far smaller, so refuse anything over 8 MiB.
const MAX_MESSAGE: u32 = 8 * 1024 * 1024;

pub fn run(origin: &str) -> io::Result<()> {
    let mut stdin = io::stdin().lock();
    let mut length = [0u8; 4];
    stdin.read_exact(&mut length)?;
    let length = u32::from_le_bytes(length);
    if length > MAX_MESSAGE {
        return reply(r#"{"ok":false,"error":"bad_request"}"#);
    }
    let mut message = vec![0u8; length as usize];
    stdin.read_exact(&mut message)?;
    let Ok(mut request) = serde_json::from_slice::<serde_json::Value>(&message) else {
        return reply(r#"{"ok":false,"error":"bad_request"}"#);
    };
    // The app is told which extension is asking.
    if let Some(object) = request.as_object_mut() {
        object.insert("origin".to_string(), serde_json::Value::from(origin));
    }
    match ask_app(&request.to_string()) {
        Ok(answer) => reply(answer.trim_end()),
        Err(_) => reply(&answer_here(&request).to_string()),
    }
}

/// The app's files, as the app finds them.
fn app_file(config: bool, name: &str) -> Option<std::path::PathBuf> {
    let dirs = directories::ProjectDirs::from("", "", "ATV")?;
    Some(
        if config {
            dirs.config_dir()
        } else {
            dirs.data_dir()
        }
        .join(name),
    )
}

fn refuse(error: &str) -> serde_json::Value {
    serde_json::json!({ "ok": false, "error": error })
}

/// The ATV app is closed: open the video with the identity in its settings.
fn answer_here(request: &serde_json::Value) -> serde_json::Value {
    use atv_core::live::LiveSession;
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD as BASE64;
    let text = |name: &str| request.get(name).and_then(serde_json::Value::as_str);
    let Some(lead_in) = text("leadIn").and_then(|t| BASE64.decode(t).ok()) else {
        return refuse("bad_request");
    };
    let contact = |signer: &atv_core::Signer| -> &'static str {
        let book = app_file(false, "contacts.json")
            .and_then(|path| atv_core::ContactBook::load(&path).ok());
        match book.map(|book| book.signer_status(signer)) {
            Some(atv_core::SignerStatus::Verified { .. }) => "verified",
            Some(atv_core::SignerStatus::Contact { .. }) => "contact",
            _ => "unknown",
        }
    };
    match text("op") {
        Some("unlock") => {
            let identity_path = app_file(true, "settings.json")
                .and_then(|path| std::fs::read(path).ok())
                .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
                .and_then(|settings| {
                    settings
                        .get("identity_path")?
                        .as_str()
                        .map(std::path::PathBuf::from)
                });
            let Some(identity_path) = identity_path else {
                return refuse("no_identity");
            };
            let identity = match atv_core::read_identity(&identity_path) {
                Ok(identity) => identity,
                Err(atv_core::AtvError::IdentityLocked) => return refuse("identity_locked"),
                Err(_) => return refuse("no_identity"),
            };
            match LiveSession::open(&lead_in, None, Some(&identity)) {
                Ok(session) => {
                    let signer = session.signer();
                    serde_json::json!({
                        "ok": true,
                        "fileKey": BASE64.encode(session.file_key()),
                        "signer": signer.name,
                        "fingerprint": signer.fingerprint,
                        "contact": contact(signer),
                    })
                }
                Err(atv_core::AtvError::NotARecipient) => refuse("not_recipient"),
                Err(_) => refuse("bad_request"),
            }
        }
        Some("contact") => {
            let key = text("fileKey")
                .and_then(|t| BASE64.decode(t).ok())
                .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok());
            match key.map(|key| LiveSession::open_with_file_key(&lead_in, &key)) {
                Some(Ok(session)) => {
                    serde_json::json!({ "ok": true, "contact": contact(session.signer()) })
                }
                _ => refuse("bad_request"),
            }
        }
        _ => refuse("app_closed"),
    }
}

#[cfg(windows)]
fn ask_app(line: &str) -> io::Result<String> {
    let user: String = std::env::var("USERNAME")
        .unwrap_or_default()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    let name = format!(r"\\.\pipe\atv-live-{user}");
    // The pipe may be busy for a moment with another request.
    let mut pipe = None;
    for _ in 0..20 {
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&name)
        {
            Ok(file) => {
                pipe = Some(file);
                break;
            }
            Err(error) if error.raw_os_error() == Some(231) => {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            Err(error) => return Err(error),
        }
    }
    let mut pipe = pipe.ok_or_else(|| io::Error::other("the ATV app is busy"))?;
    pipe.write_all(line.as_bytes())?;
    pipe.write_all(b"\n")?;
    pipe.flush()?;
    let mut answer = String::new();
    BufReader::new(pipe).read_line(&mut answer)?;
    if answer.is_empty() {
        return Err(io::Error::other("no answer"));
    }
    Ok(answer)
}

#[cfg(not(windows))]
fn ask_app(_line: &str) -> io::Result<String> {
    Err(io::Error::other("only on Windows for now"))
}

fn reply(json: &str) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    stdout.write_all(&(json.len() as u32).to_le_bytes())?;
    stdout.write_all(json.as_bytes())?;
    stdout.flush()
}
