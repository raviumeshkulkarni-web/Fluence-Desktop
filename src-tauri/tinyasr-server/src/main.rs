// Fluence Windows — TinyASR sidecar server.
//
// Serves Telegram TinyASR (en-ru-uk) over the same localhost WebSocket +
// stdin auth-token protocol as moonshine-v2-server:
//
//   readiness probe:
//     client -> server: text "probe:<auth-token>"
//     server -> client: text {"ok":true,"server":"tinyasr"}, then close
//   batch audio (legacy / fallback):
//     client -> server: binary [32-byte auth token][u32LE sample_rate]
//                       [u32LE byte_len][f32 ...]
//     server -> client: text {"text": "..."}
//     client -> server: text "Done", then close
//   native streaming audio:
//     client -> server: text "stream:<auth-token>"
//     server -> client: text {"ok":true,"mode":"stream"}
//     client -> server: binary [raw 16 kHz mono f32 LE PCM chunks] (0..N)
//     client -> server: text "finish"
//     server -> client: text {"text": "..."}, then close

extern crate tinyasr;

use futures_util::{SinkExt, StreamExt};
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_void};
use std::path::Path;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
use tokio::sync::{Mutex, Semaphore};

const TOKEN_LEN: usize = 32;
const MAX_CONCURRENT: usize = 8;
const PROBE_REPLY: &str = r#"{"ok":true,"server":"tinyasr"}"#;
const STREAM_READY_REPLY: &str = r#"{"ok":true,"mode":"stream"}"#;
const DEFAULT_BEAM: u32 = 4;
const DEFAULT_LANG: &str = "en";
const MAX_STREAM_CHUNK_BYTES: usize = 4 * 1024 * 1024;
const MAX_STREAM_SAMPLES: usize = 16_000 * 60 * 10; // 10 minutes cap
const STREAM_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

// Bindings to the vendored tinyasr C API (include/tinyasr.h, API v10).
extern "C" {
    fn tinyasr_load_file(
        asr_path: *const c_char,
        vad_path: *const c_char,
        err: *mut c_char,
        err_len: usize,
    ) -> *mut c_void;
    fn tinyasr_set_threads(m: *mut c_void, threads: u32);
    fn tinyasr_free(m: *mut c_void);
    fn tinyasr_file_new(
        m: *const c_void,
        lang: *const c_char,
        beam: u32,
        err: *mut c_char,
        err_len: usize,
    ) -> *mut c_void;
    fn tinyasr_file_push(f: *mut c_void, pcm: *const f32, n: usize);
    fn tinyasr_file_finish(f: *mut c_void);
    fn tinyasr_file_next(f: *mut c_void) -> *const c_char;
    fn tinyasr_file_free(f: *mut c_void);

    fn tinyasr_session_new(
        m: *const c_void,
        lang: *const c_char,
        clock: Option<extern "C" fn() -> f64>,
        beam: u32,
        low_cpu: i32,
        err: *mut c_char,
        err_len: usize,
    ) -> *mut c_void;
    fn tinyasr_session_push(s: *mut c_void, pcm: *const f32, n: usize) -> *const c_char;
    fn tinyasr_session_finish(s: *mut c_void) -> *const c_char;
    fn tinyasr_session_free(s: *mut c_void);
}

struct Transcriber {
    // Models are safe to share across serialized operations via `lock`.
    handle: usize,
    lock: Mutex<()>,
}

impl Transcriber {
    fn load(model_dir: &str, threads: u32) -> Result<Self, String> {
        let dir = Path::new(model_dir);
        let asr_path = dir.join("en-ru-uk.tzf");
        let vad_path = dir.join("silero_vad.onnx");
        let c_asr = CString::new(asr_path.to_string_lossy().as_ref())
            .map_err(|e| format!("invalid asr path: {e}"))?;
        let c_vad = CString::new(vad_path.to_string_lossy().as_ref())
            .map_err(|e| format!("invalid vad path: {e}"))?;

        let mut err = [0u8; 512];
        let ptr = unsafe {
            tinyasr_load_file(
                c_asr.as_ptr(),
                c_vad.as_ptr(),
                err.as_mut_ptr() as *mut c_char,
                err.len(),
            )
        };
        if ptr.is_null() {
            let msg = unsafe { CStr::from_ptr(err.as_ptr() as *const c_char) }
                .to_string_lossy()
                .into_owned();
            return Err(if msg.is_empty() {
                "tinyasr_load_file failed".to_string()
            } else {
                msg
            });
        }
        if threads > 0 {
            unsafe { tinyasr_set_threads(ptr, threads) };
        }
        Ok(Self {
            handle: ptr as usize,
            lock: Mutex::new(()),
        })
    }

    async fn transcribe(&self, samples: Vec<f32>, lang: String) -> Result<String, String> {
        let _guard = self.lock.lock().await;
        let handle = self.handle;
        tokio::task::spawn_blocking(move || {
            let m = handle as *const c_void;
            let c_lang = CString::new(lang).map_err(|e| format!("invalid lang: {e}"))?;
            let mut err = [0u8; 512];
            let f = unsafe {
                tinyasr_file_new(
                    m,
                    c_lang.as_ptr(),
                    DEFAULT_BEAM,
                    err.as_mut_ptr() as *mut c_char,
                    err.len(),
                )
            };
            if f.is_null() {
                let msg = unsafe { CStr::from_ptr(err.as_ptr() as *const c_char) }
                    .to_string_lossy()
                    .into_owned();
                return Err(if msg.is_empty() {
                    "tinyasr_file_new failed".to_string()
                } else {
                    msg
                });
            }

            let mut pieces = Vec::new();
            unsafe {
                tinyasr_file_push(f, samples.as_ptr(), samples.len());
                drain_pieces(f, &mut pieces);
                tinyasr_file_finish(f);
                drain_pieces(f, &mut pieces);
                tinyasr_file_free(f);
            }
            Ok(join_pieces(&pieces))
        })
        .await
        .map_err(|e| format!("transcription task failed: {e}"))?
    }
}

impl Drop for Transcriber {
    fn drop(&mut self) {
        if self.handle != 0 {
            unsafe { tinyasr_free(self.handle as *mut c_void) };
        }
    }
}

struct SessionPtr(usize);

impl Drop for SessionPtr {
    fn drop(&mut self) {
        if self.0 != 0 {
            unsafe { tinyasr_session_free(self.0 as *mut c_void) };
            self.0 = 0;
        }
    }
}

unsafe fn drain_pieces(f: *mut c_void, out: &mut Vec<String>) {
    loop {
        let ptr = tinyasr_file_next(f);
        if ptr.is_null() {
            break;
        }
        let text = CStr::from_ptr(ptr).to_string_lossy().into_owned();
        if !text.is_empty() {
            out.push(text);
        }
    }
}

fn append_words(out: &mut String, words: &[serde_json::Value]) {
    for word in words {
        let Some(text) = word.get("text").and_then(|v| v.as_str()) else {
            continue;
        };
        if text.is_empty() {
            continue;
        }
        let join = word.get("join").and_then(|v| v.as_bool()).unwrap_or(false);
        if text == "\n" || text == "\n\n" {
            out.push_str(text);
        } else if join
            || text.starts_with(' ')
            || out.is_empty()
            || out.chars().last().is_some_and(char::is_whitespace)
        {
            out.push_str(text);
        } else {
            out.push(' ');
            out.push_str(text);
        }
    }
}

fn join_pieces(pieces: &[String]) -> String {
    let mut out = String::new();
    for piece in pieces {
        let Ok(serde_json::Value::Array(words)) = serde_json::from_str::<serde_json::Value>(piece)
        else {
            continue;
        };
        append_words(&mut out, &words);
    }
    out.trim().to_string()
}

fn apply_session_events(committed: &mut Vec<serde_json::Value>, events_json: &str) {
    let Ok(serde_json::Value::Array(events)) =
        serde_json::from_str::<serde_json::Value>(events_json)
    else {
        return;
    };
    for ev in events {
        let kind = ev.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let Some(words) = ev.get("words").and_then(|v| v.as_array()) else {
            continue;
        };
        match kind {
            "commit" => committed.extend(words.iter().cloned()),
            "replace" => *committed = words.clone(),
            _ => {}
        }
    }
}

fn format_committed(committed: &[serde_json::Value]) -> String {
    let mut out = String::new();
    append_words(&mut out, committed);
    out.trim().to_string()
}

fn validate_token_prefix<'a>(full: &'a [u8], token: &'a str) -> Result<&'a [u8], &'static str> {
    if full.len() < TOKEN_LEN + 8 {
        return Err("payload too short for auth token + [rate][len] header");
    }
    if full[0..TOKEN_LEN] != token.as_bytes()[0..TOKEN_LEN] {
        return Err("unauthorized: missing or invalid auth token");
    }
    Ok(&full[TOKEN_LEN..])
}

fn capacity_refusal() -> String {
    const BODY: &str = "at capacity";
    format!(
        "HTTP/1.1 503 Service Unavailable\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        BODY.len(),
        BODY
    )
}

fn parse_arg(prefix: &str) -> Option<String> {
    std::env::args()
        .find(|a| a.starts_with(prefix))
        .map(|a| a[prefix.len()..].to_string())
}

async fn handle_stream_session(
    ws: &mut tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
    transcriber: Arc<Transcriber>,
    lang: String,
) -> Result<(), String> {
    let session = {
        let _guard = transcriber.lock.lock().await;
        let handle = transcriber.handle;
        let lang_clone = lang.clone();
        tokio::task::spawn_blocking(move || {
            let c_lang = CString::new(lang_clone).map_err(|e| format!("invalid lang: {e}"))?;
            let mut err = [0u8; 512];
            let s = unsafe {
                tinyasr_session_new(
                    handle as *const c_void,
                    c_lang.as_ptr(),
                    None,
                    DEFAULT_BEAM,
                    0,
                    err.as_mut_ptr() as *mut c_char,
                    err.len(),
                )
            };
            if s.is_null() {
                let msg = unsafe { CStr::from_ptr(err.as_ptr() as *const c_char) }
                    .to_string_lossy()
                    .into_owned();
                return Err(if msg.is_empty() {
                    "tinyasr_session_new failed".to_string()
                } else {
                    msg
                });
            }
            Ok(SessionPtr(s as usize))
        })
        .await
        .map_err(|e| format!("session init task failed: {e}"))??
    };

    // Signal readiness to client once native session is live.
    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        STREAM_READY_REPLY.to_string(),
    ))
    .await
    .map_err(|e| format!("stream ready send failed: {e}"))?;

    // Keep session strictly owned on one sequential state across awaits,
    // releasing it via SessionPtr::drop on every exit/abort/timeout path.
    let session = Arc::new(Mutex::new(Some(session)));
    let mut committed: Vec<serde_json::Value> = Vec::new();
    let mut total_samples: usize = 0;

    let finished = loop {
        let msg = tokio::time::timeout(STREAM_IDLE_TIMEOUT, ws.next())
            .await
            .map_err(|_| "stream idle timeout".to_string())?;
        match msg {
            Some(Ok(tokio_tungstenite::tungstenite::Message::Binary(data))) => {
                if data.is_empty() {
                    continue;
                }
                if data.len() > MAX_STREAM_CHUNK_BYTES || data.len() % 4 != 0 {
                    return Err("invalid stream PCM chunk size".to_string());
                }
                let mut samples = Vec::with_capacity(data.len() / 4);
                for chunk in data.chunks_exact(4) {
                    samples.push(f32::from_le_bytes(chunk.try_into().unwrap()));
                }
                total_samples = total_samples.saturating_add(samples.len());
                if total_samples > MAX_STREAM_SAMPLES {
                    return Err("stream exceeded 10-minute audio cap".to_string());
                }
                let _model_guard = transcriber.lock.lock().await;
                let session_clone = session.clone();
                let ev = tokio::task::spawn_blocking(move || {
                    let guard = session_clone.blocking_lock();
                    let Some(sess) = guard.as_ref() else {
                        return None;
                    };
                    let ptr = unsafe {
                        tinyasr_session_push(sess.0 as *mut c_void, samples.as_ptr(), samples.len())
                    };
                    if ptr.is_null() {
                        None
                    } else {
                        Some(unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned())
                    }
                })
                .await
                .map_err(|e| format!("stream push task failed: {e}"))?;
                if let Some(json) = ev {
                    apply_session_events(&mut committed, &json);
                }
            }
            Some(Ok(tokio_tungstenite::tungstenite::Message::Text(text))) => {
                if text == "finish" {
                    break true;
                }
                if text == "cancel" {
                    break false;
                }
                return Err(format!("unexpected stream text message: {text}"));
            }
            Some(Ok(tokio_tungstenite::tungstenite::Message::Close(_))) | None => break false,
            Some(Ok(_)) => continue,
            Some(Err(e)) => return Err(format!("stream websocket read failed: {e}")),
        }
    };

    if finished {
        let _model_guard = transcriber.lock.lock().await;
        let session_clone = session.clone();
        let ev = tokio::task::spawn_blocking(move || {
            let mut guard = session_clone.blocking_lock();
            let sess = guard.take()?;
            let ptr = unsafe { tinyasr_session_finish(sess.0 as *mut c_void) };
            let out = if ptr.is_null() {
                None
            } else {
                Some(unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned())
            };
            drop(sess);
            out
        })
        .await
        .map_err(|e| format!("stream finish task failed: {e}"))?;
        if let Some(json) = ev {
            apply_session_events(&mut committed, &json);
        }
        let text = format_committed(&committed);
        let reply = serde_json::json!({ "text": text }).to_string();
        let _ = ws
            .send(tokio_tungstenite::tungstenite::Message::Text(reply))
            .await;
    }

    let _ = ws.close(None).await;
    Ok(())
}

async fn handle_connection(
    stream: tokio::net::TcpStream,
    transcriber: Arc<Transcriber>,
    token: String,
    lang: String,
) -> Result<(), String> {
    let mut ws = tokio_tungstenite::accept_async(stream)
        .await
        .map_err(|e| format!("websocket accept failed: {e}"))?;

    let full = loop {
        match ws.next().await {
            Some(Ok(tokio_tungstenite::tungstenite::Message::Text(text))) => {
                if let Some(probe) = text.strip_prefix("probe:") {
                    if probe == token {
                        let _ = ws
                            .send(tokio_tungstenite::tungstenite::Message::Text(
                                PROBE_REPLY.to_string(),
                            ))
                            .await;
                        let _ = ws.close(None).await;
                        return Ok(());
                    }
                    return Err("unauthorized: probe token mismatch".to_string());
                }
                if let Some(st) = text.strip_prefix("stream:") {
                    if st == token {
                        return handle_stream_session(&mut ws, transcriber, lang).await;
                    }
                    return Err("unauthorized: stream token mismatch".to_string());
                }
                return Err(format!(
                    "unexpected text message: got {} bytes of text",
                    text.len()
                ));
            }
            Some(Ok(tokio_tungstenite::tungstenite::Message::Binary(data))) => break data,
            Some(Ok(tokio_tungstenite::tungstenite::Message::Close(_))) => return Ok(()),
            Some(Ok(_)) => continue,
            Some(Err(e)) => return Err(format!("websocket read failed: {e}")),
            None => return Ok(()),
        }
    };

    let payload = validate_token_prefix(&full, &token).map_err(str::to_string)?;
    let sample_rate = u32::from_le_bytes(payload[0..4].try_into().unwrap());
    let byte_len = u32::from_le_bytes(payload[4..8].try_into().unwrap()) as usize;
    if sample_rate != 16_000 {
        return Err(format!(
            "unsupported sample rate {sample_rate}, expected 16000"
        ));
    }
    if payload.len() < 8 + byte_len || byte_len % 4 != 0 {
        return Err("payload length mismatch".to_string());
    }
    let mut samples = Vec::with_capacity(byte_len / 4);
    for chunk in payload[8..8 + byte_len].chunks_exact(4) {
        samples.push(f32::from_le_bytes(chunk.try_into().unwrap()));
    }

    match transcriber.transcribe(samples, lang).await {
        Ok(text) => {
            let reply = serde_json::json!({ "text": text }).to_string();
            let _ = ws
                .send(tokio_tungstenite::tungstenite::Message::Text(reply))
                .await;
            let _ = tokio::time::timeout(std::time::Duration::from_secs(30), async {
                while let Some(msg) = ws.next().await {
                    if matches!(
                        msg,
                        Ok(tokio_tungstenite::tungstenite::Message::Text(_))
                            | Ok(tokio_tungstenite::tungstenite::Message::Close(_))
                    ) {
                        break;
                    }
                }
            })
            .await;
            let _ = ws.close(None).await;
            Ok(())
        }
        Err(e) => {
            eprintln!("tinyasr-server: transcription failed: {e}");
            let _ = ws.close(None).await;
            Err(e)
        }
    }
}

#[tokio::main]
async fn main() {
    let port: u16 = parse_arg("--port=")
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| {
            eprintln!("missing or invalid --port=N");
            std::process::exit(2);
        });
    let model_dir = parse_arg("--model-dir=").unwrap_or_else(|| {
        eprintln!("missing --model-dir=PATH");
        std::process::exit(2);
    });
    let lang = parse_arg("--lang=").unwrap_or_else(|| DEFAULT_LANG.to_string());
    let threads = parse_arg("--num-threads=")
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map(|n| n.get().clamp(1, 4) as u32)
                .unwrap_or(4)
        });

    let token = if let Some(arg_token) = parse_arg("--auth-token=") {
        eprintln!("tinyasr-server: token from CLI arg (manual mode)");
        arg_token
    } else {
        let read_token = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            let mut line = String::new();
            let read = tokio::io::BufReader::new(tokio::io::stdin())
                .read_line(&mut line)
                .await;
            read.map(|n| (n, line))
        })
        .await;
        match read_token {
            Ok(Ok((n, line))) if n > 0 => line.trim_end_matches(['\n', '\r']).to_string(),
            Ok(Ok(_)) | Ok(Err(_)) | Err(_) => {
                eprintln!("missing --auth-token arg and empty/timed-out stdin handshake");
                std::process::exit(2);
            }
        }
    };
    if token.len() < TOKEN_LEN {
        eprintln!("invalid auth token (expected at least {TOKEN_LEN} chars)");
        std::process::exit(2);
    }

    eprintln!("tinyasr-server: loading en-ru-uk from {model_dir} (threads={threads}, lang={lang})");
    let transcriber = match Transcriber::load(&model_dir, threads) {
        Ok(t) => Arc::new(t),
        Err(e) => {
            eprintln!("tinyasr-server: model load failed: {e}");
            std::process::exit(1);
        }
    };
    eprintln!("tinyasr-server: model loaded, listening on 127.0.0.1:{port}");

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .unwrap_or_else(|e| {
            eprintln!("tinyasr-server: bind failed: {e}");
            std::process::exit(1);
        });
    let conn_permits = Arc::new(Semaphore::new(MAX_CONCURRENT));
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                let Ok(permit) = conn_permits.clone().try_acquire_owned() else {
                    eprintln!("tinyasr-server: connection refused: at capacity");
                    let mut refuse = stream;
                    let _ = refuse.write_all(capacity_refusal().as_bytes()).await;
                    let _ = refuse.shutdown().await;
                    continue;
                };
                let transcriber = transcriber.clone();
                let token = token.clone();
                let lang = lang.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    if let Err(e) = handle_connection(stream, transcriber, token, lang).await {
                        eprintln!("tinyasr-server: connection error: {e}");
                    }
                });
            }
            Err(e) => eprintln!("tinyasr-server: accept failed: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn join_pieces_handles_punct_and_multiple_chunks() {
        let pieces = vec![
            r#"[{"text":"Hello","start":0.1,"end":0.3},{"text":",","join":true},{"text":"world."}]"#
                .to_string(),
            r#"[{"text":"Second"},{"text":"sentence."}]"#.to_string(),
        ];
        assert_eq!(join_pieces(&pieces), "Hello, world. Second sentence.");
    }

    #[test]
    fn apply_session_events_commits_ignores_partials_and_handles_replace() {
        let mut committed = Vec::new();
        apply_session_events(
            &mut committed,
            r#"[{"type":"partial","open":[{"text":"um"}],"tail":[]},{"type":"commit","words":[{"text":"Hello"},{"text":".","join":true}]}]"#,
        );
        assert_eq!(format_committed(&committed), "Hello.");

        apply_session_events(
            &mut committed,
            r#"[{"type":"eou","at":1.2,"p":0.9},{"type":"commit","words":[{"text":"World."}]}]"#,
        );
        assert_eq!(format_committed(&committed), "Hello. World.");

        apply_session_events(
            &mut committed,
            r#"[{"type":"replace","words":[{"text":"Final"},{"text":"text."}]}]"#,
        );
        assert_eq!(format_committed(&committed), "Final text.");
    }

    #[test]
    fn validate_token_prefix_rejects_short_or_wrong_token() {
        let token = "0123456789abcdef0123456789abcdef";
        assert!(validate_token_prefix(b"short", token).is_err());
        let mut bad = vec![b'x'; TOKEN_LEN + 8];
        assert!(validate_token_prefix(&bad, token).is_err());
        bad[..TOKEN_LEN].copy_from_slice(token.as_bytes());
        assert_eq!(validate_token_prefix(&bad, token).unwrap().len(), 8);
    }
}
