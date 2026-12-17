//! The browser extension's way to the person's identity (live decode, build
//! plan step 5; owner's choice, 16 Dec 2026: through the running ATV app).
//!
//! The extension never sees the identity. It sends a live video's lead-in to
//! a small helper (`atv`, started by Chrome through native messaging), which
//! passes it over a private named pipe to this app. When the person's
//! identity opens the video, the app answers at once with that one video's
//! file key, with no question (owner's decision, 16 Dec 2026: "like a normal
//! YouTube video"). Only an identity locked with a passphrase that is not
//! unlocked yet brings the app forward to ask for the passphrase. One line
//! of JSON each way. (With the app closed, the helper opens unlocked
//! identities itself.)
//!
//! Requests: `{"op":"unlock","leadIn":"<base64>","origin":"…"}` and
//! `{"op":"contact","leadIn":"…","fileKey":"…"}` (whether a video's signer
//! is a contact; no prompt, since the caller already holds the key).
//! Answers: `{"ok":true,…}` or `{"ok":false,"error":"denied" | "not_recipient"
//! | "no_identity" | "not_people" | "timeout" | "bad_request"}`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use atv_core::live::LiveSession;
use atv_core::{AtvError, SignerStatus};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde::Serialize;
use serde_json::{Value, json};
use tauri::{AppHandle, Emitter, Manager};

use crate::commands::{Shared, lock, own_identity_path, plain_error};
use crate::messages::{self, ErrorView};

/// The pipe's name: one per Windows user.
pub fn pipe_name() -> String {
    let user: String = std::env::var("USERNAME")
        .unwrap_or_default()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    format!(r"\\.\pipe\atv-live-{user}")
}

/// How long the person has to answer.
const ANSWER_TIME: std::time::Duration = std::time::Duration::from_secs(180);
/// The longest request line accepted (a lead-in is a few tens of KB).
const MAX_REQUEST: u64 = 4 * 1024 * 1024;

struct Pending {
    lead_in: Vec<u8>,
    origin: String,
    file_key: Option<[u8; 32]>,
    signer: Option<(String, String, &'static str)>,
    reply: tokio::sync::oneshot::Sender<Value>,
}

fn pending() -> &'static Mutex<HashMap<u64, Pending>> {
    static PENDING: OnceLock<Mutex<HashMap<u64, Pending>>> = OnceLock::new();
    PENDING.get_or_init(|| Mutex::new(HashMap::new()))
}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn refuse(error: &str) -> Value {
    json!({ "ok": false, "error": error })
}

/// Start serving the pipe. Does nothing when another ATV already serves it.
#[cfg(windows)]
pub fn start(app: AppHandle) {
    tauri::async_runtime::spawn(serve(app));
}

#[cfg(not(windows))]
pub fn start(_app: AppHandle) {}

#[cfg(windows)]
async fn serve(app: AppHandle) {
    use tokio::net::windows::named_pipe::ServerOptions;
    let name = pipe_name();
    let mut first = true;
    loop {
        let server = match ServerOptions::new()
            .first_pipe_instance(first)
            .reject_remote_clients(true)
            .create(&name)
        {
            Ok(server) => server,
            // Another ATV window already answers: leave it to that one.
            Err(_) if first => return,
            Err(_) => {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                continue;
            }
        };
        first = false;
        if server.connect().await.is_err() {
            continue;
        }
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            let _ = talk(app, server).await;
        });
    }
}

#[cfg(windows)]
async fn talk(
    app: AppHandle,
    pipe: tokio::net::windows::named_pipe::NamedPipeServer,
) -> std::io::Result<()> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    let (read, mut write) = tokio::io::split(pipe);
    let mut line = String::new();
    BufReader::new(read.take(MAX_REQUEST))
        .read_line(&mut line)
        .await?;
    let reply = match serde_json::from_str::<Value>(&line) {
        Ok(request) => answer(&app, &request).await,
        Err(_) => refuse("bad_request"),
    };
    write.write_all(format!("{reply}\n").as_bytes()).await?;
    write.flush().await
}

fn field<'a>(request: &'a Value, name: &str) -> Option<&'a str> {
    request.get(name).and_then(Value::as_str)
}

async fn answer(app: &AppHandle, request: &Value) -> Value {
    let Some(lead_in) = field(request, "leadIn").and_then(|text| BASE64.decode(text).ok()) else {
        return match field(request, "op") {
            Some("ping") => json!({ "ok": true }),
            _ => refuse("bad_request"),
        };
    };
    match field(request, "op") {
        Some("unlock") => unlock(app, lead_in, field(request, "origin").unwrap_or_default()).await,
        Some("contact") => {
            let Some(key) = field(request, "fileKey")
                .and_then(|text| BASE64.decode(text).ok())
                .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok())
            else {
                return refuse("bad_request");
            };
            match LiveSession::open_with_file_key(&lead_in, &key) {
                Ok(session) => {
                    let state = app.state::<Shared>();
                    let (status, name) = contact_status(&state, session.signer());
                    json!({ "ok": true, "contact": status, "contactName": name })
                }
                Err(_) => refuse("bad_request"),
            }
        }
        _ => refuse("bad_request"),
    }
}

async fn unlock(app: &AppHandle, lead_in: Vec<u8>, origin: &str) -> Value {
    match LiveSession::locked_for_people(&lead_in) {
        Ok(true) => {}
        Ok(false) => return refuse("not_people"),
        Err(_) => return refuse("bad_request"),
    }
    let Ok(path) = own_identity_path(&app.state::<Shared>()) else {
        return refuse("no_identity");
    };
    // The identity is at hand (no passphrase, or unlocked earlier): answer now.
    let handle = app.clone();
    let lead = lead_in.clone();
    let opened = tauri::async_runtime::spawn_blocking(move || {
        let state = handle.state::<Shared>();
        match state.identity_at(&path) {
            Ok(identity) => Some(open_reply(&state, &lead, &identity)),
            Err(AtvError::IdentityLocked) => None,
            Err(_) => Some(refuse("no_identity")),
        }
    })
    .await
    .unwrap_or_else(|_| Some(refuse("bad_request")));
    if let Some(reply) = opened {
        return reply;
    }
    // Locked with a passphrase: the app asks for it, then answers.
    let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
    let (reply, wait) = tokio::sync::oneshot::channel();
    // The same video asking again (its page reloaded): the older requests
    // will never be read, so they are closed and only the new one is asked.
    let superseded: Vec<u64> = {
        let mut all = lock(pending());
        let old: Vec<u64> = all
            .iter()
            .filter(|(_, p)| p.lead_in == lead_in)
            .map(|(id, _)| *id)
            .collect();
        for old_id in &old {
            if let Some(request) = all.remove(old_id) {
                let _ = request.reply.send(refuse("superseded"));
            }
        }
        old
    };
    for old_id in superseded {
        let _ = app.emit("live-request-closed", json!({ "id": old_id }));
    }
    lock(pending()).insert(
        id,
        Pending {
            lead_in,
            origin: origin.to_string(),
            file_key: None,
            signer: None,
            reply,
        },
    );
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
    let _ = app.emit("live-request", json!({ "id": id }));
    match tokio::time::timeout(ANSWER_TIME, wait).await {
        Ok(Ok(value)) => value,
        _ => {
            lock(pending()).remove(&id);
            let _ = app.emit("live-request-closed", json!({ "id": id }));
            refuse("timeout")
        }
    }
}

/// The answer for a video opened with this identity: its file key, or why not.
fn open_reply(state: &Shared, lead_in: &[u8], identity: &atv_core::Identity) -> Value {
    match LiveSession::open(lead_in, None, Some(identity)) {
        Ok(session) => {
            let signer = session.signer();
            let (contact, _) = contact_status(state, signer);
            json!({
                "ok": true,
                "fileKey": BASE64.encode(session.file_key()),
                "signer": signer.name,
                "fingerprint": signer.fingerprint,
                "contact": contact,
            })
        }
        Err(AtvError::NotARecipient) => refuse("not_recipient"),
        Err(_) => refuse("bad_request"),
    }
}

fn contact_status(state: &Shared, signer: &atv_core::Signer) -> (&'static str, Option<String>) {
    let book = lock(&state.contacts);
    match book.signer_status(signer) {
        SignerStatus::Verified { id } => {
            ("verified", book.contact(&id).map(|c| c.name().to_string()))
        }
        SignerStatus::Contact { id } => {
            ("contact", book.contact(&id).map(|c| c.name().to_string()))
        }
        SignerStatus::Unknown { .. } => ("unknown", None),
    }
}

/// What the page shows in "Open this video in your browser?".
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveRequestView {
    /// The video is not locked for this identity; the browser was told.
    not_for_you: bool,
    signer: String,
    fingerprint: String,
    /// "verified", "contact" or "unknown".
    contact: &'static str,
    contact_name: Option<String>,
    origin: String,
}

/// Open the requested video with the person's identity (the page asks for
/// the passphrase first when this fails with `identity_locked`).
#[tauri::command]
pub async fn live_request_view(app: AppHandle, id: u64) -> Result<LiveRequestView, ErrorView> {
    let lead_in = lock(pending())
        .get(&id)
        .map(|p| p.lead_in.clone())
        .ok_or_else(|| plain_error("This request has already ended."))?;
    let handle = app.clone();
    let opened = tauri::async_runtime::spawn_blocking(move || {
        let state = handle.state::<Shared>();
        let path = own_identity_path(&state)?;
        let identity = state
            .identity_at(&path)
            .map_err(|error| messages::explain(&error))?;
        Ok::<_, ErrorView>(LiveSession::open(&lead_in, None, Some(&identity)))
    })
    .await
    .map_err(|_| plain_error("The video could not be opened."))??;
    let state = app.state::<Shared>();
    let mut all = lock(pending());
    let Some(request) = all.get_mut(&id) else {
        return Err(plain_error("This request has already ended."));
    };
    match opened {
        Ok(session) => {
            let signer = session.signer();
            let (contact, contact_name) = contact_status(&state, signer);
            request.file_key = Some(session.file_key());
            request.signer = Some((signer.name.clone(), signer.fingerprint.clone(), contact));
            Ok(LiveRequestView {
                not_for_you: false,
                signer: signer.name.clone(),
                fingerprint: signer.fingerprint.clone(),
                contact,
                contact_name,
                origin: request.origin.clone(),
            })
        }
        Err(AtvError::NotARecipient) => {
            if let Some(request) = all.remove(&id) {
                let _ = request.reply.send(refuse("not_recipient"));
            }
            Ok(LiveRequestView {
                not_for_you: true,
                signer: String::new(),
                fingerprint: String::new(),
                contact: "unknown",
                contact_name: None,
                origin: String::new(),
            })
        }
        Err(error) => {
            if let Some(request) = all.remove(&id) {
                let _ = request.reply.send(refuse("bad_request"));
            }
            Err(messages::explain(&error))
        }
    }
}

/// The person's answer. Only "allow" after a successful view hands over the
/// key; anything else refuses.
#[tauri::command]
pub fn answer_live_request(id: u64, allow: bool) {
    let Some(request) = lock(pending()).remove(&id) else {
        return;
    };
    let reply = match (allow, request.file_key, request.signer) {
        (true, Some(key), Some((signer, fingerprint, contact))) => json!({
            "ok": true,
            "fileKey": BASE64.encode(key),
            "signer": signer,
            "fingerprint": fingerprint,
            "contact": contact,
        }),
        _ => refuse("denied"),
    };
    let _ = request.reply.send(reply);
}
