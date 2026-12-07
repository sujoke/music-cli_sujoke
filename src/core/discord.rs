use crossbeam_channel::{Receiver, Sender, bounded};
use serde_json::{Value, json};
use std::io::{self, Read, Write};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub const DEFAULT_DISCORD_CLIENT_ID: &str = "1579545853142761603";
pub const DEFAULT_DISCORD_ASSET_KEY: &str = "logo";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscordActivity {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub cover_url: Option<String>,
    pub playing: bool,
    pub start_unix: Option<u64>,
    pub end_unix: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscordStatus {
    Disabled,
    MissingClientId,
    Disconnected,
    Connected,
}

impl DiscordStatus {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Disabled => "Discord · выкл",
            Self::MissingClientId => "Discord · задай discord_client_id в config.json",
            Self::Disconnected => "Discord · не запущен",
            Self::Connected => "Discord · подключён",
        }
    }
}

enum DiscordCmd {
    Configure {
        enabled: bool,
        client_id: Option<String>,
    },
    SetActivity(Option<DiscordActivity>),
    Shutdown,
}

pub struct DiscordRpc {
    tx: Option<Sender<DiscordCmd>>,
    status: Arc<Mutex<DiscordStatus>>,
    worker: Option<JoinHandle<()>>,
}

impl DiscordRpc {
    pub fn disabled() -> Self {
        Self {
            tx: None,
            status: Arc::new(Mutex::new(DiscordStatus::Disabled)),
            worker: None,
        }
    }

    pub fn start(enabled: bool, client_id: Option<String>) -> Self {
        let clean_id = resolve_client_id(client_id);
        let initial = initial_status(enabled, clean_id.as_deref());
        let status = Arc::new(Mutex::new(initial));
        let (tx, rx) = bounded::<DiscordCmd>(32);
        let status_bg = Arc::clone(&status);
        let worker = std::thread::Builder::new()
            .name("discord-rpc".into())
            .spawn(move || run_worker(rx, status_bg, enabled, clean_id))
            .ok();
        Self {
            tx: Some(tx),
            status,
            worker,
        }
    }

    pub fn status(&self) -> DiscordStatus {
        self.status
            .lock()
            .map(|s| s.clone())
            .unwrap_or(DiscordStatus::Disabled)
    }

    pub fn configure(&self, enabled: bool, client_id: Option<String>) {
        if let Some(tx) = &self.tx {
            let _ = tx.try_send(DiscordCmd::Configure { enabled, client_id });
        }
    }

    pub fn update(&self, activity: Option<DiscordActivity>) {
        if let Some(tx) = &self.tx {
            let _ = tx.try_send(DiscordCmd::SetActivity(activity));
        }
    }

    pub fn shutdown(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(DiscordCmd::Shutdown);
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for DiscordRpc {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn resolve_client_id(id: Option<String>) -> Option<String> {
    let trimmed = id.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    trimmed.or_else(|| {
        let def = DEFAULT_DISCORD_CLIENT_ID.trim();
        (!def.is_empty()).then(|| def.to_string())
    })
}

fn initial_status(enabled: bool, client_id: Option<&str>) -> DiscordStatus {
    if !enabled {
        DiscordStatus::Disabled
    } else if client_id.is_none() {
        DiscordStatus::MissingClientId
    } else {
        DiscordStatus::Disconnected
    }
}

pub(crate) fn encode_frame(opcode: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + payload.len());
    out.extend_from_slice(&opcode.to_le_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
    out
}

fn clamp_field(text: &str, min_len: usize, max_len: usize) -> String {
    let mut s: String = text.trim().chars().take(max_len).collect();
    while s.chars().count() < min_len {
        s.push(' ');
    }
    s
}

pub(crate) fn build_activity_payload(
    pid: u32,
    activity: Option<&DiscordActivity>,
    nonce: u64,
) -> Value {
    let activity_val = match activity {
        None => Value::Null,
        Some(act) => {
            let details = clamp_field(&act.title, 2, 128);
            let mut obj = serde_json::Map::new();
            obj.insert("type".into(), json!(2));
            obj.insert("details".into(), json!(details));
            if !act.artist.trim().is_empty() {
                obj.insert("state".into(), json!(clamp_field(&act.artist, 2, 128)));
            }
            if act.playing
                && (act.start_unix.is_some() || act.end_unix.is_some())
            {
                let mut ts = serde_json::Map::new();
                if let Some(s) = act.start_unix {
                    ts.insert("start".into(), json!(s));
                }
                if let Some(e) = act.end_unix {
                    ts.insert("end".into(), json!(e));
                }
                obj.insert("timestamps".into(), Value::Object(ts));
            }
            let mut assets = serde_json::Map::new();
            let large_image = act
                .cover_url
                .as_deref()
                .filter(|url| url.starts_with("https://"))
                .unwrap_or(DEFAULT_DISCORD_ASSET_KEY);
            assets.insert("large_image".into(), json!(large_image));
            let large_text = if !act.album.trim().is_empty() {
                clamp_field(&act.album, 2, 128)
            } else {
                "music-cli".into()
            };
            assets.insert("large_text".into(), json!(large_text));
            obj.insert("assets".into(), Value::Object(assets));
            Value::Object(obj)
        }
    };
    json!({
        "cmd": "SET_ACTIVITY",
        "args": {
            "pid": pid,
            "activity": activity_val
        },
        "nonce": format!("mp-{nonce}")
    })
}

trait IpcStream: Read + Write {}
impl<T: Read + Write> IpcStream for T {}

fn read_frame(stream: &mut dyn IpcStream) -> io::Result<(u32, Value)> {
    let mut header = [0u8; 8];
    stream.read_exact(&mut header)?;
    let opcode = u32::from_le_bytes(header[0..4].try_into().unwrap());
    let len = u32::from_le_bytes(header[4..8].try_into().unwrap()) as usize;
    if len > 256 * 1024 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "frame too big"));
    }
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf)?;
    let val = serde_json::from_slice(&buf)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok((opcode, val))
}

fn write_json(stream: &mut dyn IpcStream, opcode: u32, val: &Value) -> io::Result<()> {
    let payload = serde_json::to_vec(val)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let frame = encode_frame(opcode, &payload);
    stream.write_all(&frame)?;
    stream.flush()
}

fn read_reply(stream: &mut dyn IpcStream) -> io::Result<Value> {
    for _ in 0..4 {
        let (opcode, val) = read_frame(stream)?;
        match opcode {
            3 => write_json(stream, 4, &val)?,
            2 => {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionReset,
                    "discord closed ipc",
                ));
            }
            _ => return Ok(val),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "too many discord control frames",
    ))
}

fn connect_ipc(client_id: &str) -> Option<Box<dyn IpcStream>> {
    #[cfg(windows)]
    let mut stream: Option<Box<dyn IpcStream>> = {
        let mut found = None;
        for i in 0..10 {
            let path = format!(r"\\.\pipe\discord-ipc-{i}");
            if let Ok(file) = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&path)
            {
                found = Some(Box::new(file) as Box<dyn IpcStream>);
                break;
            }
        }
        found
    };
    #[cfg(unix)]
    let mut stream: Option<Box<dyn IpcStream>> = {
        let mut dirs = Vec::new();
        for var in ["XDG_RUNTIME_DIR", "TMPDIR", "TMP", "TEMP"] {
            if let Ok(val) = std::env::var(var)
                && !val.is_empty()
            {
                dirs.push(std::path::PathBuf::from(val));
            }
        }
        dirs.push(std::path::PathBuf::from("/tmp"));
        let mut found = None;
        'outer: for dir in dirs {
            for i in 0..10 {
                let path = dir.join(format!("discord-ipc-{i}"));
                if let Ok(sock) = std::os::unix::net::UnixStream::connect(&path) {
                    let _ = sock.set_read_timeout(Some(Duration::from_secs(2)));
                    let _ = sock.set_write_timeout(Some(Duration::from_secs(2)));
                    found = Some(Box::new(sock) as Box<dyn IpcStream>);
                    break 'outer;
                }
            }
        }
        found
    };
    #[cfg(not(any(windows, unix)))]
    let mut stream: Option<Box<dyn IpcStream>> = None;

    let pipe = stream.as_mut()?;
    let handshake = json!({"v": 1, "client_id": client_id});
    write_json(pipe.as_mut(), 0, &handshake).ok()?;
    let resp = read_reply(pipe.as_mut()).ok()?;
    if resp.get("evt").and_then(Value::as_str) == Some("ERROR") {
        return None;
    }
    stream
}

fn set_status(slot: &Arc<Mutex<DiscordStatus>>, value: DiscordStatus) {
    if let Ok(mut guard) = slot.lock() {
        *guard = value;
    }
}

fn run_worker(
    rx: Receiver<DiscordCmd>,
    status: Arc<Mutex<DiscordStatus>>,
    mut enabled: bool,
    mut client_id: Option<String>,
) {
    let mut conn: Option<Box<dyn IpcStream>> = None;
    let mut current: Option<DiscordActivity> = None;
    let mut dirty = false;
    let mut last_connect_try = Instant::now() - Duration::from_secs(60);
    let mut nonce = 1_u64;

    loop {
        match rx.recv_timeout(Duration::from_millis(500)) {
            Ok(DiscordCmd::Shutdown) | Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                if let Some(ref mut pipe) = conn {
                    let payload = build_activity_payload(std::process::id(), None, nonce);
                    let _ = write_json(pipe.as_mut(), 1, &payload);
                }
                break;
            }
            Ok(DiscordCmd::Configure {
                enabled: new_en,
                client_id: new_id,
            }) => {
                let clean = resolve_client_id(new_id);
                if enabled != new_en || client_id != clean {
                    if let Some(ref mut pipe) = conn {
                        let payload = build_activity_payload(std::process::id(), None, nonce);
                        nonce += 1;
                        let _ = write_json(pipe.as_mut(), 1, &payload);
                    }
                    conn = None;
                    enabled = new_en;
                    client_id = clean;
                    dirty = current.is_some();
                    last_connect_try = Instant::now() - Duration::from_secs(60);
                    set_status(&status, initial_status(enabled, client_id.as_deref()));
                }
            }
            Ok(DiscordCmd::SetActivity(next)) => {
                if next != current {
                    current = next;
                    dirty = true;
                }
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
        }

        // Drain burst updates to keep only latest activity
        let mut shutdown = false;
        while let Ok(cmd) = rx.try_recv() {
            match cmd {
                DiscordCmd::Shutdown => {
                    shutdown = true;
                    break;
                }
                DiscordCmd::Configure {
                    enabled: new_en,
                    client_id: new_id,
                } => {
                    let clean = resolve_client_id(new_id);
                    if enabled != new_en || client_id != clean {
                        conn = None;
                        enabled = new_en;
                        client_id = clean;
                        dirty = current.is_some();
                        set_status(&status, initial_status(enabled, client_id.as_deref()));
                    }
                }
                DiscordCmd::SetActivity(next) => {
                    if next != current {
                        current = next;
                        dirty = true;
                    }
                }
            }
        }
        if shutdown {
            if let Some(ref mut pipe) = conn {
                let payload = build_activity_payload(std::process::id(), None, nonce);
                let _ = write_json(pipe.as_mut(), 1, &payload);
            }
            break;
        }

        if !enabled {
            set_status(&status, DiscordStatus::Disabled);
            conn = None;
            dirty = false;
            continue;
        }
        let Some(id) = client_id.as_deref() else {
            set_status(&status, DiscordStatus::MissingClientId);
            conn = None;
            dirty = false;
            continue;
        };

        if conn.is_none() {
            if last_connect_try.elapsed() >= Duration::from_secs(15) {
                last_connect_try = Instant::now();
                conn = connect_ipc(id);
                if conn.is_some() {
                    set_status(&status, DiscordStatus::Connected);
                    dirty = true;
                } else {
                    set_status(&status, DiscordStatus::Disconnected);
                }
            }
        }

        if dirty && let Some(ref mut pipe) = conn {
            let payload = build_activity_payload(std::process::id(), current.as_ref(), nonce);
            nonce += 1;
            let sent = write_json(pipe.as_mut(), 1, &payload)
                .and_then(|()| read_reply(pipe.as_mut()))
                .is_ok_and(|resp| resp.get("evt").and_then(Value::as_str) != Some("ERROR"));
            if sent {
                dirty = false;
            } else {
                conn = None;
                set_status(&status, DiscordStatus::Disconnected);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_encoding_and_activity_payload_format() {
        let frame = encode_frame(1, br#"{"ok":true}"#);
        assert_eq!(&frame[0..4], &1u32.to_le_bytes());
        assert_eq!(&frame[4..8], &11u32.to_le_bytes());
        assert_eq!(&frame[8..], br#"{"ok":true}"#);

        let activity = DiscordActivity {
            title: "A".into(),
            artist: "Artist".into(),
            album: "Album".into(),
            cover_url: Some("https://example.com/cover.jpg".into()),
            playing: true,
            start_unix: Some(1_000),
            end_unix: Some(1_180),
        };
        let payload = build_activity_payload(42, Some(&activity), 7);
        assert_eq!(payload["cmd"], "SET_ACTIVITY");
        assert_eq!(payload["args"]["pid"], 42);
        assert_eq!(payload["args"]["activity"]["type"], 2);
        assert_eq!(payload["args"]["activity"]["details"], "A ");
        assert_eq!(payload["args"]["activity"]["state"], "Artist");
        assert_eq!(payload["args"]["activity"]["timestamps"]["start"], 1_000);
        assert_eq!(payload["args"]["activity"]["timestamps"]["end"], 1_180);
        assert_eq!(
            payload["args"]["activity"]["assets"]["large_image"],
            "https://example.com/cover.jpg"
        );

        let local_act = DiscordActivity {
            title: "Local Track".into(),
            artist: "Local Artist".into(),
            album: String::new(),
            cover_url: None,
            playing: true,
            start_unix: Some(1_000),
            end_unix: None,
        };
        let local_payload = build_activity_payload(42, Some(&local_act), 8);
        assert_eq!(
            local_payload["args"]["activity"]["assets"]["large_image"],
            DEFAULT_DISCORD_ASSET_KEY
        );
        assert_eq!(
            local_payload["args"]["activity"]["assets"]["large_text"],
            "music-cli"
        );

        let cleared = build_activity_payload(42, None, 9);
        assert!(cleared["args"]["activity"].is_null());
    }

    #[test]
    fn resolve_client_id_falls_back_to_default_unless_overridden() {
        assert_eq!(
            resolve_client_id(None),
            Some(DEFAULT_DISCORD_CLIENT_ID.to_string())
        );
        assert_eq!(
            resolve_client_id(Some("   ".into())),
            Some(DEFAULT_DISCORD_CLIENT_ID.to_string())
        );
        assert_eq!(
            resolve_client_id(Some(" 12345 ".into())),
            Some("12345".to_string())
        );
    }

    #[test]
    #[ignore = "requires a running local Discord desktop client"]
    fn live_discord_ipc_smoke() {
        let mut pipe = connect_ipc(DEFAULT_DISCORD_CLIENT_ID)
            .expect("expected local Discord IPC pipe handshake to succeed");
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let act = DiscordActivity {
            title: "Я диско шар".into(),
            artist: "Кишлак".into(),
            album: "music-cli".into(),
            cover_url: Some("https://lh3.googleusercontent.com/test-cover=w544-h544".into()),
            playing: true,
            start_unix: Some(now.saturating_sub(15)),
            end_unix: Some(now + 165),
        };
        let payload = build_activity_payload(std::process::id(), Some(&act), 1);
        write_json(pipe.as_mut(), 1, &payload).expect("write SET_ACTIVITY");
        let resp = read_reply(pipe.as_mut()).expect("read SET_ACTIVITY reply");
        eprintln!("Discord SET_ACTIVITY reply: {resp}");
        assert_ne!(resp.get("evt").and_then(Value::as_str), Some("ERROR"));

        let clear = build_activity_payload(std::process::id(), None, 2);
        write_json(pipe.as_mut(), 1, &clear).expect("write clear SET_ACTIVITY");
        let clear_resp = read_reply(pipe.as_mut()).expect("read clear reply");
        eprintln!("Discord clear reply: {clear_resp}");
        assert_ne!(clear_resp.get("evt").and_then(Value::as_str), Some("ERROR"));
    }
}
