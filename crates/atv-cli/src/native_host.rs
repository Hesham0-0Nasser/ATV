//! `atv` as the ATV browser extension's native messaging helper (live
//! decode, build plan step 5). Chrome starts this program with the
//! extension's origin as its first argument; it reads one message (a
//! 4-byte little-endian length, then JSON), passes it as one line to the
//! running ATV app over the app's private named pipe, and writes the app's
//! answer back the same way. It never sees an identity, only what the app
//! chooses to answer. Without the app running it answers
//! `{"ok":false,"error":"app_closed"}`.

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
        Err(_) => reply(r#"{"ok":false,"error":"app_closed"}"#),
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
