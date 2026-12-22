//! Zero-hosting encrypted friends & creator soundboard relay built on a pure-Rust MQTT 3.1.1 client.
//! Uses SHA-256 CTR + HMAC-SHA256 authenticated encryption (no external crypto crates needed)
//! and verifies the creator admin identity strictly against GitHub user `sunset-launcher`.

use crate::models::{
    DeviceCodeInfo, FriendEntry, FriendRuntimeStatus, GithubAdminSession, LauncherPaths,
    PendingFriendRequest, WorkerEvent,
};
use crate::mojang::build_http_client;
use crate::sounds::{
    play_audio_bytes_async, play_builtin_sound_async, validate_custom_sound_file, BuiltinSound,
    MAX_CUSTOM_SOUND_BYTES,
};
use crate::storage::normalize_friend_code;
use eframe::egui;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The only GitHub account authorized to operate as creator admin.
pub const ALLOWED_ADMIN_GITHUB_LOGIN: &str = "sunset-launcher";

/// Filename of the public GitHub Gist proving ownership of a friend code.
pub const ADMIN_PROOF_GIST_FILENAME: &str = "sunset-launcher-admin-proof.json";

/// Public MQTT relay brokers tried in order when no custom broker is configured.
pub const DEFAULT_BROKERS: &[&str] = &[
    "broker.emqx.io:1883",
    "broker.hivemq.com:1883",
    "test.mosquitto.org:1883",
];

const CUSTOM_SOUND_CHUNK_BYTES: usize = 32 * 1024;
const MAX_MQTT_REMAINING_LEN: usize = 1_048_576;
const MAX_SEEN_IDS: usize = 512;
const MAX_INFLIGHT_CUSTOM_SOUNDS: usize = 4;
const CUSTOM_ASSEMBLY_TIMEOUT: Duration = Duration::from_secs(60);
const PRESENCE_INTERVAL: Duration = Duration::from_secs(25);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(20);
const ADMIN_PROOF_TTL: Duration = Duration::from_secs(15 * 60);
const ADMIN_PROOF_REFRESH_COOLDOWN: Duration = Duration::from_secs(60);
const SOUND_PLAY_COOLDOWN: Duration = Duration::from_millis(1200);
const MAX_TIMESTAMP_SKEW_SECS: i64 = 300;

fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Pure-Rust Base64 (RFC 4648) & Authenticated Encryption (SHA-256 CTR + HMAC)
// ---------------------------------------------------------------------------

const B64_TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn b64_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(B64_TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(B64_TABLE[((n >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(B64_TABLE[((n >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(B64_TABLE[(n & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn b64_val(b: u8) -> Result<u8, String> {
    match b {
        b'A'..=b'Z' => Ok(b - b'A'),
        b'a'..=b'z' => Ok(b - b'a' + 26),
        b'0'..=b'9' => Ok(b - b'0' + 52),
        b'+' => Ok(62),
        b'/' => Ok(63),
        _ => Err("Invalid base64 character".to_string()),
    }
}

pub fn b64_decode(input: &str) -> Result<Vec<u8>, String> {
    let clean: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if clean.is_empty() {
        return Ok(Vec::new());
    }
    if !clean.len().is_multiple_of(4) {
        return Err("Invalid base64 length".to_string());
    }
    let mut out = Vec::with_capacity((clean.len() / 4) * 3);
    for quad in clean.as_chunks::<4>().0 {
        let a = b64_val(quad[0])?;
        let b = b64_val(quad[1])?;
        let c = if quad[2] == b'=' {
            0
        } else {
            b64_val(quad[2])?
        };
        let d = if quad[3] == b'=' {
            0
        } else {
            b64_val(quad[3])?
        };
        let n = ((a as u32) << 18) | ((b as u32) << 12) | ((c as u32) << 6) | (d as u32);
        out.push(((n >> 16) & 0xFF) as u8);
        if quad[2] != b'=' {
            out.push(((n >> 8) & 0xFF) as u8);
        }
        if quad[3] != b'=' {
            out.push((n & 0xFF) as u8);
        }
    }
    Ok(out)
}

fn sha256_bytes(parts: &[&[u8]]) -> [u8; 32] {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p);
    }
    let digest = h.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut k_pad = [0u8; 64];
    if key.len() > 64 {
        let hashed = sha256_bytes(&[key]);
        k_pad[..32].copy_from_slice(&hashed);
    } else {
        k_pad[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= k_pad[i];
        opad[i] ^= k_pad[i];
    }
    let inner = sha256_bytes(&[&ipad, data]);
    sha256_bytes(&[&opad, &inner])
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn xor_keystream(enc_key: &[u8; 32], nonce: &[u8; 16], data: &mut [u8]) {
    let mut counter: u64 = 0;
    let mut offset = 0usize;
    while offset < data.len() {
        let ctr_bytes = counter.to_be_bytes();
        let block = sha256_bytes(&[enc_key, nonce, &ctr_bytes]);
        let take = (data.len() - offset).min(32);
        for i in 0..take {
            data[offset + i] ^= block[i];
        }
        offset += take;
        counter = counter.wrapping_add(1);
    }
}

fn seal_envelope(key: &[u8; 32], plaintext: &[u8]) -> Vec<u8> {
    let nonce = *uuid::Uuid::new_v4().as_bytes();
    let enc_key = sha256_bytes(&[b"enc:", key]);
    let mac_key = sha256_bytes(&[b"mac:", key]);

    let mut body = Vec::with_capacity(16 + plaintext.len() + 32);
    body.extend_from_slice(&nonce);
    let mut ct = plaintext.to_vec();
    xor_keystream(&enc_key, &nonce, &mut ct);
    body.extend_from_slice(&ct);
    let tag = hmac_sha256(&mac_key, &body);
    body.extend_from_slice(&tag);
    body
}

fn open_envelope(key: &[u8; 32], blob: &[u8]) -> Result<Vec<u8>, String> {
    if blob.len() < 16 + 32 {
        return Err("Encrypted payload too short".to_string());
    }
    let mac_key = sha256_bytes(&[b"mac:", key]);
    let split = blob.len() - 32;
    let expected = hmac_sha256(&mac_key, &blob[..split]);
    if !constant_time_eq(&expected, &blob[split..]) {
        return Err("Invalid message authentication tag".to_string());
    }
    let mut nonce = [0u8; 16];
    nonce.copy_from_slice(&blob[..16]);
    let enc_key = sha256_bytes(&[b"enc:", key]);
    let mut pt = blob[16..split].to_vec();
    xor_keystream(&enc_key, &nonce, &mut pt);
    Ok(pt)
}

// ---------------------------------------------------------------------------
// Topic & Key Derivation
// ---------------------------------------------------------------------------

/// Stable public SHA-256 hash of a normalized friend code (safe to publish in GitHub Gist proof).
pub fn friend_code_hash(code: &str) -> String {
    let norm = normalize_friend_code(code);
    hex::encode(sha256_bytes(&[b"sunset-code:", norm.as_bytes()]))
}

fn inbox_topic_prefix(code: &str) -> String {
    let h = friend_code_hash(code);
    format!("sunset-launcher/v1/inbox/{}", &h[..24])
}

fn inbox_key(code: &str) -> [u8; 32] {
    let norm = normalize_friend_code(code);
    sha256_bytes(&[b"sunset-inbox-v1:", norm.as_bytes()])
}

/// Derives the shared mutual-friend channel secret from both handshake secrets.
pub fn derive_pair_secret(secret_a: &str, secret_b: &str) -> String {
    hex::encode(sha256_bytes(&[
        b"sunset-pair-v1:",
        secret_a.as_bytes(),
        b":",
        secret_b.as_bytes(),
    ]))
}

fn pair_topic(pair_secret: &str) -> String {
    let h = hex::encode(sha256_bytes(&[b"sunset-topic:", pair_secret.as_bytes()]));
    format!("sunset-launcher/v1/pair/{}", &h[..24])
}

fn pair_key(pair_secret: &str) -> [u8; 32] {
    sha256_bytes(&[b"sunset-pair-key-v1:", pair_secret.as_bytes()])
}

// ---------------------------------------------------------------------------
// Wire Protocol Payloads
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum InboxPayload {
    FriendRequest {
        from_code: String,
        from_name: String,
        secret_a: String,
        ts: i64,
    },
    FriendAccept {
        from_code: String,
        from_name: String,
        secret_a: String,
        secret_b: String,
        ts: i64,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum PairPayload {
    Presence {
        from_code: String,
        from_name: String,
        playing_instance: Option<String>,
        playing_version: Option<String>,
        is_admin: bool,
        ts: i64,
    },
    Remove {
        from_code: String,
        ts: i64,
    },
    PlayBuiltinSound {
        msg_id: String,
        from_code: String,
        from_name: String,
        sound_id: String,
        ts: i64,
    },
    CustomSoundChunk {
        msg_id: String,
        from_code: String,
        from_name: String,
        sound_name: String,
        ext: String,
        sha256: String,
        chunk_idx: u32,
        total_chunks: u32,
        data_b64: String,
        ts: i64,
    },
}

// ---------------------------------------------------------------------------
// Minimal Pure-Rust MQTT 3.1.1 Client
// ---------------------------------------------------------------------------

struct MqttPacket {
    packet_type: u8,
    payload: Vec<u8>,
}

struct MqttConn {
    stream: TcpStream,
    next_packet_id: u16,
}

fn encode_var_len(mut len: usize, out: &mut Vec<u8>) {
    loop {
        let mut byte = (len % 128) as u8;
        len /= 128;
        if len > 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if len == 0 {
            break;
        }
    }
}

fn encode_mqtt_str(s: &str, out: &mut Vec<u8>) {
    let bytes = s.as_bytes();
    let len = bytes.len().min(u16::MAX as usize) as u16;
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(&bytes[..len as usize]);
}

fn build_mqtt_packet(header_byte: u8, body: &[u8]) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(5 + body.len());
    pkt.push(header_byte);
    encode_var_len(body.len(), &mut pkt);
    pkt.extend_from_slice(body);
    pkt
}

#[cfg(test)]
fn decode_var_len_from_slice(buf: &[u8]) -> Result<(usize, usize), String> {
    let mut multiplier: usize = 1;
    let mut value: usize = 0;
    for (idx, &byte) in buf.iter().take(4).enumerate() {
        value += ((byte & 0x7F) as usize) * multiplier;
        if value > MAX_MQTT_REMAINING_LEN {
            return Err("MQTT packet exceeds maximum allowed size".to_string());
        }
        if (byte & 0x80) == 0 {
            return Ok((value, idx + 1));
        }
        multiplier *= 128;
    }
    Err("Malformed MQTT remaining length".to_string())
}

fn parse_publish_payload(payload: &[u8]) -> Option<(String, &[u8])> {
    if payload.len() < 2 {
        return None;
    }
    let tlen = u16::from_be_bytes([payload[0], payload[1]]) as usize;
    if payload.len() < 2 + tlen {
        return None;
    }
    let topic = String::from_utf8_lossy(&payload[2..2 + tlen]).to_string();
    Some((topic, &payload[2 + tlen..]))
}

impl MqttConn {
    fn connect(addr: &str, client_id: &str) -> Result<Self, String> {
        let mut addrs = addr
            .to_socket_addrs()
            .map_err(|e| format!("DNS resolve failed for {addr}: {e}"))?;
        let sock_addr = addrs
            .next()
            .ok_or_else(|| format!("No socket address for {addr}"))?;
        let stream = TcpStream::connect_timeout(&sock_addr, Duration::from_secs(5))
            .map_err(|e| format!("Connect failed ({addr}): {e}"))?;
        let _ = stream.set_nodelay(true);
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));

        let mut conn = Self {
            stream,
            next_packet_id: 1,
        };

        let mut body = Vec::with_capacity(64);
        encode_mqtt_str("MQTT", &mut body);
        body.push(4); // Protocol level 4 = MQTT 3.1.1
        body.push(0x02); // Clean session
        body.extend_from_slice(&30u16.to_be_bytes()); // Keepalive 30s
        encode_mqtt_str(client_id, &mut body);
        let pkt = build_mqtt_packet(0x10, &body);
        conn.stream
            .write_all(&pkt)
            .map_err(|e| format!("MQTT CONNECT write failed: {e}"))?;

        let ack = conn
            .read_packet_blocking()
            .map_err(|e| format!("MQTT CONNACK read failed: {e}"))?;
        if ack.packet_type != 2 || ack.payload.len() < 2 {
            return Err("Invalid MQTT CONNACK response".to_string());
        }
        if ack.payload[1] != 0 {
            return Err(format!(
                "MQTT broker rejected connection (rc={})",
                ack.payload[1]
            ));
        }

        let _ = conn
            .stream
            .set_read_timeout(Some(Duration::from_millis(120)));
        Ok(conn)
    }

    fn read_var_len_blocking(&mut self) -> Result<usize, String> {
        let mut multiplier: usize = 1;
        let mut value: usize = 0;
        let mut byte = [0u8; 1];
        for _ in 0..4 {
            self.stream
                .read_exact(&mut byte)
                .map_err(|e| format!("MQTT len read error: {e}"))?;
            value += ((byte[0] & 0x7F) as usize) * multiplier;
            if value > MAX_MQTT_REMAINING_LEN {
                return Err("MQTT packet exceeds maximum allowed size".to_string());
            }
            if (byte[0] & 0x80) == 0 {
                return Ok(value);
            }
            multiplier *= 128;
        }
        Err("Malformed MQTT remaining length".to_string())
    }

    fn read_packet_blocking(&mut self) -> Result<MqttPacket, String> {
        let mut header = [0u8; 1];
        self.stream
            .read_exact(&mut header)
            .map_err(|e| format!("MQTT header read error: {e}"))?;
        let rem_len = self.read_var_len_blocking()?;
        let mut payload = vec![0u8; rem_len];
        if rem_len > 0 {
            self.stream
                .read_exact(&mut payload)
                .map_err(|e| format!("MQTT body read error: {e}"))?;
        }
        Ok(MqttPacket {
            packet_type: header[0] >> 4,
            payload,
        })
    }

    fn poll_packet(&mut self) -> Result<Option<MqttPacket>, String> {
        let mut header = [0u8; 1];
        match self.stream.read(&mut header) {
            Ok(0) => return Err("Broker closed connection".to_string()),
            Ok(_) => {}
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                return Ok(None);
            }
            Err(e) => return Err(format!("MQTT read error: {e}")),
        }

        // Once the first byte arrived, temporarily widen read timeout to finish the frame cleanly.
        let _ = self.stream.set_read_timeout(Some(Duration::from_secs(5)));
        let res = (|| -> Result<MqttPacket, String> {
            let rem_len = self.read_var_len_blocking()?;
            let mut payload = vec![0u8; rem_len];
            if rem_len > 0 {
                self.stream
                    .read_exact(&mut payload)
                    .map_err(|e| format!("MQTT body read error: {e}"))?;
            }
            Ok(MqttPacket {
                packet_type: header[0] >> 4,
                payload,
            })
        })();
        let _ = self
            .stream
            .set_read_timeout(Some(Duration::from_millis(120)));
        res.map(Some)
    }

    fn subscribe(&mut self, topic: &str) -> Result<(), String> {
        let pid = self.next_packet_id;
        self.next_packet_id = self.next_packet_id.wrapping_add(1).max(1);
        let mut body = Vec::with_capacity(topic.len() + 8);
        body.extend_from_slice(&pid.to_be_bytes());
        encode_mqtt_str(topic, &mut body);
        body.push(0); // QoS 0
        let pkt = build_mqtt_packet(0x82, &body);
        self.stream
            .write_all(&pkt)
            .map_err(|e| format!("MQTT SUBSCRIBE failed: {e}"))
    }

    fn publish(&mut self, topic: &str, payload: &[u8], retain: bool) -> Result<(), String> {
        let mut body = Vec::with_capacity(topic.len() + payload.len() + 4);
        encode_mqtt_str(topic, &mut body);
        body.extend_from_slice(payload);
        let header = if retain { 0x31 } else { 0x30 };
        let pkt = build_mqtt_packet(header, &body);
        self.stream
            .write_all(&pkt)
            .map_err(|e| format!("MQTT PUBLISH failed: {e}"))
    }

    fn ping(&mut self) -> Result<(), String> {
        self.stream
            .write_all(&[0xC0, 0x00])
            .map_err(|e| format!("MQTT PINGREQ failed: {e}"))
    }

    fn disconnect(&mut self) {
        let _ = self.stream.write_all(&[0xE0, 0x00]);
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

// ---------------------------------------------------------------------------
// GitHub Admin Auth (strictly restricted to `sunset-launcher`)
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct GithubUserResp {
    login: String,
}

#[derive(Deserialize)]
struct GithubGistEntry {
    id: String,
    #[serde(default)]
    files: HashMap<String, GithubGistFile>,
}

#[derive(Deserialize)]
struct GithubGistFile {
    raw_url: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct AdminProofDoc {
    github: String,
    friend_code_hash: String,
    updated_at: String,
}

#[derive(Deserialize)]
struct GithubDeviceCodeResp {
    device_code: String,
    user_code: String,
    verification_uri: String,
    expires_in: u64,
    #[serde(default)]
    interval: Option<u64>,
}

#[derive(Deserialize)]
struct GithubTokenResp {
    access_token: Option<String>,
    error: Option<String>,
    error_description: Option<String>,
}

/// Validates a GitHub token strictly against login `sunset-launcher` and attempts to
/// publish/update the public admin-proof Gist so friends cryptographically verify admin senders.
pub fn authenticate_github_admin_token(
    raw_token: &str,
    my_friend_code: &str,
) -> Result<GithubAdminSession, String> {
    let token = raw_token.trim();
    if token.is_empty() {
        return Err("GitHub token is empty".to_string());
    }
    let client = build_http_client()?;
    let user_resp = client
        .get("https://api.github.com/user")
        .header("Authorization", format!("Bearer {token}"))
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .send()
        .map_err(|e| format!("GitHub API request failed: {e}"))?;
    if !user_resp.status().is_success() {
        return Err(format!(
            "GitHub authentication failed (HTTP {})",
            user_resp.status()
        ));
    }
    let user: GithubUserResp = user_resp
        .json()
        .map_err(|e| format!("Failed to parse GitHub user response: {e}"))?;
    if !user.login.eq_ignore_ascii_case(ALLOWED_ADMIN_GITHUB_LOGIN) {
        return Err(format!(
            "Access denied: GitHub user '{}' is not '{}'",
            user.login, ALLOWED_ADMIN_GITHUB_LOGIN
        ));
    }

    let proof_doc = AdminProofDoc {
        github: ALLOWED_ADMIN_GITHUB_LOGIN.to_string(),
        friend_code_hash: friend_code_hash(my_friend_code),
        updated_at: chrono::Utc::now().to_rfc3339(),
    };
    let proof_content = serde_json::to_string_pretty(&proof_doc)
        .map_err(|e| format!("Failed to serialize admin proof: {e}"))?;

    let mut gist_id: Option<String> = None;
    let mut proof_published = false;

    if let Ok(list_resp) = client
        .get("https://api.github.com/gists?per_page=30")
        .header("Authorization", format!("Bearer {token}"))
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .send()
    {
        if list_resp.status().is_success() {
            if let Ok(gists) = list_resp.json::<Vec<GithubGistEntry>>() {
                if let Some(existing) = gists
                    .into_iter()
                    .find(|g| g.files.contains_key(ADMIN_PROOF_GIST_FILENAME))
                {
                    gist_id = Some(existing.id);
                }
            }
        }
    }

    let payload = if let Some(ref gid) = gist_id {
        let mut files = serde_json::Map::new();
        files.insert(
            ADMIN_PROOF_GIST_FILENAME.to_string(),
            serde_json::json!({ "content": proof_content }),
        );
        let url = format!("https://api.github.com/gists/{gid}");
        client
            .patch(&url)
            .header("Authorization", format!("Bearer {token}"))
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .json(&serde_json::json!({ "files": files }))
            .send()
    } else {
        let mut files = serde_json::Map::new();
        files.insert(
            ADMIN_PROOF_GIST_FILENAME.to_string(),
            serde_json::json!({ "content": proof_content }),
        );
        client
            .post("https://api.github.com/gists")
            .header("Authorization", format!("Bearer {token}"))
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .json(&serde_json::json!({
                "description": "Sunset Launcher verified creator admin proof",
                "public": true,
                "files": files
            }))
            .send()
    };

    if let Ok(resp) = payload {
        if resp.status().is_success() {
            proof_published = true;
            if let Ok(created) = resp.json::<GithubGistEntry>() {
                gist_id = Some(created.id);
            }
        }
    }

    Ok(GithubAdminSession {
        login: user.login,
        access_token: token.to_string(),
        gist_id,
        proof_published,
    })
}

/// Optional GitHub OAuth Device Flow for creator admin login (`read:user gist`).
pub fn start_github_device_login(
    client_id: String,
    my_friend_code: String,
    cancel_token: Arc<AtomicBool>,
    tx: Sender<WorkerEvent>,
) {
    let cid = client_id.trim().to_string();
    thread::spawn(move || {
        if cid.is_empty() {
            let _ = tx.send(WorkerEvent::GithubDeviceCodeReady(Err(
                "GitHub OAuth App Client ID is required for Device Flow".to_string(),
            )));
            return;
        }
        let client = match build_http_client() {
            Ok(c) => c,
            Err(e) => {
                let _ = tx.send(WorkerEvent::GithubDeviceCodeReady(Err(e)));
                return;
            }
        };
        let code_resp = match client
            .post("https://github.com/login/device/code")
            .header("Accept", "application/json")
            .form(&[("client_id", cid.as_str()), ("scope", "read:user gist")])
            .send()
        {
            Ok(r) if r.status().is_success() => r,
            Ok(r) => {
                let _ = tx.send(WorkerEvent::GithubDeviceCodeReady(Err(format!(
                    "GitHub device code failed (HTTP {})",
                    r.status()
                ))));
                return;
            }
            Err(e) => {
                let _ = tx.send(WorkerEvent::GithubDeviceCodeReady(Err(format!(
                    "GitHub device code request error: {e}"
                ))));
                return;
            }
        };
        let dc: GithubDeviceCodeResp = match code_resp.json() {
            Ok(d) => d,
            Err(e) => {
                let _ = tx.send(WorkerEvent::GithubDeviceCodeReady(Err(format!(
                    "Failed to parse GitHub device code response: {e}"
                ))));
                return;
            }
        };
        let message = format!(
            "Open {} and enter code {}",
            dc.verification_uri, dc.user_code
        );
        let _ = tx.send(WorkerEvent::GithubDeviceCodeReady(Ok(DeviceCodeInfo {
            user_code: dc.user_code,
            verification_uri: dc.verification_uri,
            message,
        })));

        let mut interval = dc.interval.unwrap_or(5).max(5);
        let deadline = Instant::now() + Duration::from_secs(dc.expires_in.min(600));
        while Instant::now() < deadline {
            if cancel_token.load(Ordering::Relaxed) {
                return;
            }
            thread::sleep(Duration::from_secs(interval));
            if cancel_token.load(Ordering::Relaxed) {
                return;
            }
            let tok_resp = match client
                .post("https://github.com/login/oauth/access_token")
                .header("Accept", "application/json")
                .form(&[
                    ("client_id", cid.as_str()),
                    ("device_code", dc.device_code.as_str()),
                    ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                ])
                .send()
            {
                Ok(r) => r,
                Err(_) => continue,
            };
            let Ok(tok) = tok_resp.json::<GithubTokenResp>() else {
                continue;
            };
            if let Some(access_token) = tok.access_token {
                let res = authenticate_github_admin_token(&access_token, &my_friend_code);
                let _ = tx.send(WorkerEvent::GithubAdminLoginFinished(res));
                return;
            }
            match tok.error.as_deref() {
                Some("authorization_pending") => {}
                Some("slow_down") => {
                    interval = (interval + 5).min(30);
                }
                Some(err) => {
                    let msg = tok.error_description.unwrap_or_else(|| err.to_string());
                    let _ = tx.send(WorkerEvent::GithubAdminLoginFinished(Err(msg)));
                    return;
                }
                None => {}
            }
        }
        let _ = tx.send(WorkerEvent::GithubAdminLoginFinished(Err(
            "GitHub login timed out".to_string(),
        )));
    });
}

/// Fetches the verified admin friend-code hash published by GitHub user `sunset-launcher`.
pub fn fetch_verified_admin_code_hash() -> Result<Option<String>, String> {
    let client = build_http_client()?;
    let url =
        format!("https://api.github.com/users/{ALLOWED_ADMIN_GITHUB_LOGIN}/gists?per_page=30");
    let resp = client
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .send()
        .map_err(|e| format!("Failed to fetch admin proof gist list: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!(
            "GitHub gist lookup returned HTTP {}",
            resp.status()
        ));
    }
    let gists: Vec<GithubGistEntry> = resp
        .json()
        .map_err(|e| format!("Failed to parse gist list: {e}"))?;
    let Some(raw_url) = gists
        .into_iter()
        .find_map(|g| g.files.get(ADMIN_PROOF_GIST_FILENAME)?.raw_url.clone())
    else {
        return Ok(None);
    };
    let raw_resp = client
        .get(&raw_url)
        .send()
        .map_err(|e| format!("Failed to download admin proof gist: {e}"))?;
    if !raw_resp.status().is_success() {
        return Err(format!(
            "Admin proof download failed (HTTP {})",
            raw_resp.status()
        ));
    }
    let doc: AdminProofDoc = raw_resp
        .json()
        .map_err(|e| format!("Failed to parse admin proof JSON: {e}"))?;
    if !doc.github.eq_ignore_ascii_case(ALLOWED_ADMIN_GITHUB_LOGIN) {
        return Ok(None);
    }
    let h = doc.friend_code_hash.trim().to_ascii_lowercase();
    if h.len() == 64 && h.chars().all(|c| c.is_ascii_hexdigit()) {
        Ok(Some(h))
    } else {
        Ok(None)
    }
}

// ---------------------------------------------------------------------------
// Background Friends & Soundboard Service
// ---------------------------------------------------------------------------

pub enum FriendsCommand {
    UpdateConfig {
        enabled: bool,
        offline_mode: bool,
        allow_sounds: bool,
        volume_pct: u32,
        broker_addr: String,
        my_code: String,
        display_name: String,
        is_admin: bool,
    },
    SyncFriends {
        friends: Vec<FriendEntry>,
        pending_outgoing: Vec<PendingFriendRequest>,
    },
    UpdateActivity {
        playing_instance: Option<String>,
        playing_version: Option<String>,
    },
    SendFriendRequest {
        target_code: String,
        secret_a: String,
    },
    SendFriendAccept {
        target_code: String,
        secret_a: String,
        secret_b: String,
    },
    ClearInboxSlot {
        sender_hash: String,
    },
    RemoveFriend {
        friend: FriendEntry,
    },
    SendBuiltinSound {
        targets: Vec<FriendEntry>,
        sound: BuiltinSound,
    },
    SendCustomSound {
        targets: Vec<FriendEntry>,
        sound_name: String,
        path: PathBuf,
    },
    Shutdown,
}

struct CustomChunkAssembly {
    sound_name: String,
    ext: String,
    expected_sha256: String,
    total_chunks: u32,
    chunks: HashMap<u32, Vec<u8>>,
    started_at: Instant,
}

struct WorkerState {
    enabled: bool,
    offline_mode: bool,
    allow_sounds: bool,
    volume_pct: u32,
    broker_addr: String,
    my_code: String,
    display_name: String,
    is_admin: bool,
    playing_instance: Option<String>,
    playing_version: Option<String>,
    friends: Vec<FriendEntry>,
    pending_outgoing: Vec<PendingFriendRequest>,
    conn: Option<MqttConn>,
    active_broker: String,
    broker_idx: usize,
    subscribed: HashSet<String>,
    seen_ids: VecDeque<String>,
    assemblies: HashMap<String, CustomChunkAssembly>,
    admin_hash_cache: Option<(Option<String>, Instant)>,
    last_sound_played_at: Option<Instant>,
    last_presence_sent_at: Option<Instant>,
    last_ping_sent_at: Option<Instant>,
    next_reconnect_at: Instant,
    reconnect_backoff_secs: u64,
    last_reported_connected: Option<bool>,
}

impl WorkerState {
    fn new() -> Self {
        Self {
            enabled: false,
            offline_mode: false,
            allow_sounds: true,
            volume_pct: 80,
            broker_addr: String::new(),
            my_code: String::new(),
            display_name: String::new(),
            is_admin: false,
            playing_instance: None,
            playing_version: None,
            friends: Vec::new(),
            pending_outgoing: Vec::new(),
            conn: None,
            active_broker: String::new(),
            broker_idx: 0,
            subscribed: HashSet::new(),
            seen_ids: VecDeque::with_capacity(MAX_SEEN_IDS),
            assemblies: HashMap::new(),
            admin_hash_cache: None,
            last_sound_played_at: None,
            last_presence_sent_at: None,
            last_ping_sent_at: None,
            next_reconnect_at: Instant::now(),
            reconnect_backoff_secs: 2,
            last_reported_connected: None,
        }
    }

    fn should_connect(&self) -> bool {
        self.enabled && !self.offline_mode && !normalize_friend_code(&self.my_code).is_empty()
    }

    fn mark_seen(&mut self, id: String) -> bool {
        if self.seen_ids.contains(&id) {
            return false;
        }
        if self.seen_ids.len() >= MAX_SEEN_IDS {
            self.seen_ids.pop_front();
        }
        self.seen_ids.push_back(id);
        true
    }

    fn verified_admin_hash(&mut self, force_refresh_if_stale: bool) -> Option<String> {
        let now = Instant::now();
        if let Some((ref cached, ts)) = self.admin_hash_cache {
            let age = now.duration_since(ts);
            let max_age = if force_refresh_if_stale && cached.is_none() {
                ADMIN_PROOF_REFRESH_COOLDOWN
            } else {
                ADMIN_PROOF_TTL
            };
            if age < max_age {
                return cached.clone();
            }
        }
        let fetched = fetch_verified_admin_code_hash().unwrap_or(None);
        self.admin_hash_cache = Some((fetched.clone(), now));
        fetched
    }

    fn sender_is_verified_admin(&mut self, sender_code: &str, force_check: bool) -> bool {
        let sender_hash = friend_code_hash(sender_code);
        let mut admin_hash = self.verified_admin_hash(force_check);
        if force_check && admin_hash.as_deref() != Some(sender_hash.as_str()) {
            let can_refresh = self
                .admin_hash_cache
                .as_ref()
                .is_none_or(|(_, ts)| ts.elapsed() >= ADMIN_PROOF_REFRESH_COOLDOWN);
            if can_refresh {
                let fetched = fetch_verified_admin_code_hash().unwrap_or(None);
                self.admin_hash_cache = Some((fetched.clone(), Instant::now()));
                admin_hash = fetched;
            }
        }
        admin_hash.as_deref() == Some(sender_hash.as_str())
    }

    fn disconnect(&mut self, tx: &Sender<WorkerEvent>, ctx: &egui::Context, err: Option<String>) {
        if let Some(mut c) = self.conn.take() {
            c.disconnect();
        }
        self.subscribed.clear();
        self.last_presence_sent_at = None;
        self.last_ping_sent_at = None;
        if self.last_reported_connected != Some(false) || err.is_some() {
            self.last_reported_connected = Some(false);
            let _ = tx.send(WorkerEvent::FriendsConnectionState {
                connected: false,
                broker: self.active_broker.clone(),
                error: err,
            });
            ctx.request_repaint();
        }
    }

    fn broker_candidates(&self) -> Vec<String> {
        let custom = self.broker_addr.trim();
        if !custom.is_empty() {
            let addr = if custom.contains(':') {
                custom.to_string()
            } else {
                format!("{custom}:1883")
            };
            return vec![addr];
        }
        DEFAULT_BROKERS.iter().map(|s| (*s).to_string()).collect()
    }

    fn ensure_connected(&mut self, tx: &Sender<WorkerEvent>, ctx: &egui::Context) {
        if !self.should_connect() || self.conn.is_some() {
            return;
        }
        if Instant::now() < self.next_reconnect_at {
            return;
        }
        let candidates = self.broker_candidates();
        let broker = candidates[self.broker_idx % candidates.len()].clone();
        self.broker_idx = self.broker_idx.wrapping_add(1);

        let short_id = hex::encode(&uuid::Uuid::new_v4().as_bytes()[..6]);
        let client_id = format!("sunset-{short_id}");
        match MqttConn::connect(&broker, &client_id) {
            Ok(c) => {
                self.conn = Some(c);
                self.active_broker = broker.clone();
                self.subscribed.clear();
                self.reconnect_backoff_secs = 2;
                self.last_reported_connected = Some(true);
                let _ = tx.send(WorkerEvent::FriendsConnectionState {
                    connected: true,
                    broker,
                    error: None,
                });
                ctx.request_repaint();
                self.sync_subscriptions(tx, ctx);
                self.publish_presence(tx, ctx);
            }
            Err(e) => {
                self.active_broker = broker;
                self.next_reconnect_at =
                    Instant::now() + Duration::from_secs(self.reconnect_backoff_secs);
                self.reconnect_backoff_secs = (self.reconnect_backoff_secs * 2).min(30);
                self.last_reported_connected = Some(false);
                let _ = tx.send(WorkerEvent::FriendsConnectionState {
                    connected: false,
                    broker: self.active_broker.clone(),
                    error: Some(e),
                });
                ctx.request_repaint();
            }
        }
    }

    fn sync_subscriptions(&mut self, tx: &Sender<WorkerEvent>, ctx: &egui::Context) {
        if self.conn.is_none() {
            return;
        }
        let mut desired: Vec<String> = Vec::with_capacity(self.friends.len() + 1);
        let my_norm = normalize_friend_code(&self.my_code);
        if !my_norm.is_empty() {
            desired.push(format!("{}/+", inbox_topic_prefix(&my_norm)));
        }
        for f in &self.friends {
            if !f.pair_secret.is_empty() {
                desired.push(pair_topic(&f.pair_secret));
            }
        }
        for topic in desired {
            if self.subscribed.contains(&topic) {
                continue;
            }
            let res = self
                .conn
                .as_mut()
                .map(|c| c.subscribe(&topic))
                .unwrap_or(Ok(()));
            if let Err(e) = res {
                self.disconnect(tx, ctx, Some(e));
                return;
            }
            self.subscribed.insert(topic);
        }
    }

    fn publish_pair(
        &mut self,
        pair_secret: &str,
        payload: &PairPayload,
        retain: bool,
    ) -> Result<(), String> {
        let Some(conn) = self.conn.as_mut() else {
            return Err("Not connected to relay broker".to_string());
        };
        let json = serde_json::to_vec(payload).map_err(|e| format!("Serialize error: {e}"))?;
        let key = pair_key(pair_secret);
        let sealed = seal_envelope(&key, &json);
        conn.publish(&pair_topic(pair_secret), &sealed, retain)
    }

    fn publish_inbox(&mut self, target_code: &str, payload: &InboxPayload) -> Result<(), String> {
        let Some(conn) = self.conn.as_mut() else {
            return Err("Not connected to relay broker".to_string());
        };
        let json = serde_json::to_vec(payload).map_err(|e| format!("Serialize error: {e}"))?;
        let sender_hash = &friend_code_hash(&self.my_code)[..16];
        let topic = format!("{}/{}", inbox_topic_prefix(target_code), sender_hash);
        let key = inbox_key(target_code);
        let sealed = seal_envelope(&key, &json);
        conn.publish(&topic, &sealed, true)
    }

    fn publish_presence(&mut self, tx: &Sender<WorkerEvent>, ctx: &egui::Context) {
        if self.conn.is_none() || self.friends.is_empty() {
            self.last_presence_sent_at = Some(Instant::now());
            return;
        }
        let payload = PairPayload::Presence {
            from_code: normalize_friend_code(&self.my_code),
            from_name: self.display_name.clone(),
            playing_instance: self.playing_instance.clone(),
            playing_version: self.playing_version.clone(),
            is_admin: self.is_admin,
            ts: now_unix_secs(),
        };
        let secrets: Vec<String> = self.friends.iter().map(|f| f.pair_secret.clone()).collect();
        for secret in secrets {
            if let Err(e) = self.publish_pair(&secret, &payload, false) {
                self.disconnect(tx, ctx, Some(e));
                return;
            }
        }
        self.last_presence_sent_at = Some(Instant::now());
    }

    fn handle_inbox_message(
        &mut self,
        bytes: &[u8],
        tx: &Sender<WorkerEvent>,
        ctx: &egui::Context,
    ) {
        let key = inbox_key(&self.my_code);
        let Ok(pt) = open_envelope(&key, bytes) else {
            return;
        };
        let Ok(msg) = serde_json::from_slice::<InboxPayload>(&pt) else {
            return;
        };
        let my_norm = normalize_friend_code(&self.my_code);
        match msg {
            InboxPayload::FriendRequest {
                from_code,
                from_name,
                secret_a,
                ts: _,
            } => {
                let norm = normalize_friend_code(&from_code);
                if norm.is_empty() || norm == my_norm {
                    return;
                }
                if self
                    .friends
                    .iter()
                    .any(|f| normalize_friend_code(&f.code) == norm)
                {
                    return;
                }
                let _ = tx.send(WorkerEvent::FriendRequestReceived(PendingFriendRequest {
                    from_code: norm,
                    from_name,
                    secret_a,
                    received_at: chrono::Utc::now().to_rfc3339(),
                    incoming: true,
                }));
                ctx.request_repaint();
            }
            InboxPayload::FriendAccept {
                from_code,
                from_name,
                secret_a,
                secret_b,
                ts: _,
            } => {
                let norm = normalize_friend_code(&from_code);
                if norm.is_empty() || norm == my_norm {
                    return;
                }
                let matches_outgoing = self.pending_outgoing.iter().any(|req| {
                    !req.incoming
                        && normalize_friend_code(&req.from_code) == norm
                        && req.secret_a == secret_a
                });
                if !matches_outgoing {
                    return;
                }
                let pair_secret = derive_pair_secret(&secret_a, &secret_b);
                let _ = tx.send(WorkerEvent::FriendRequestAccepted {
                    code: norm,
                    display_name: from_name,
                    pair_secret,
                });
                ctx.request_repaint();
            }
        }
    }

    fn authorize_and_check_cooldown(
        &mut self,
        friend: &FriendEntry,
        from_name: &str,
        sound_label: &str,
        tx: &Sender<WorkerEvent>,
        ctx: &egui::Context,
    ) -> bool {
        let verified_admin = self.sender_is_verified_admin(&friend.code, true);
        if !friend.allow_sounds_manual && !verified_admin {
            let _ = tx.send(WorkerEvent::FriendSoundReceived {
                from_name: from_name.to_string(),
                sound_label: sound_label.to_string(),
                played: false,
                note: Some("Sender is not verified as @sunset-launcher".to_string()),
            });
            ctx.request_repaint();
            return false;
        }
        if !self.allow_sounds {
            let _ = tx.send(WorkerEvent::FriendSoundReceived {
                from_name: from_name.to_string(),
                sound_label: sound_label.to_string(),
                played: false,
                note: Some("Muted in Settings".to_string()),
            });
            ctx.request_repaint();
            return false;
        }
        if let Some(last) = self.last_sound_played_at {
            if last.elapsed() < SOUND_PLAY_COOLDOWN {
                return false;
            }
        }
        self.last_sound_played_at = Some(Instant::now());
        true
    }

    fn handle_pair_message(
        &mut self,
        friend: FriendEntry,
        bytes: &[u8],
        paths: &LauncherPaths,
        tx: &Sender<WorkerEvent>,
        ctx: &egui::Context,
    ) {
        let key = pair_key(&friend.pair_secret);
        let Ok(pt) = open_envelope(&key, bytes) else {
            return;
        };
        let Ok(msg) = serde_json::from_slice::<PairPayload>(&pt) else {
            return;
        };
        let my_norm = normalize_friend_code(&self.my_code);

        match msg {
            PairPayload::Presence {
                from_code,
                from_name,
                playing_instance,
                playing_version,
                is_admin,
                ts,
            } => {
                let norm = normalize_friend_code(&from_code);
                if norm == my_norm || norm != normalize_friend_code(&friend.code) {
                    return;
                }
                if (now_unix_secs() - ts).abs() > MAX_TIMESTAMP_SKEW_SECS {
                    return;
                }
                let status = match playing_instance {
                    Some(inst) => FriendRuntimeStatus::Playing {
                        instance: inst,
                        version: playing_version.unwrap_or_default(),
                    },
                    None => FriendRuntimeStatus::Online,
                };
                let verified_admin = is_admin && self.sender_is_verified_admin(&norm, false);
                let _ = tx.send(WorkerEvent::FriendPresenceUpdated {
                    code: norm,
                    display_name: from_name,
                    status,
                    is_verified_admin: verified_admin,
                });
                ctx.request_repaint();
            }
            PairPayload::Remove { from_code, ts } => {
                let norm = normalize_friend_code(&from_code);
                if norm == my_norm || norm != normalize_friend_code(&friend.code) {
                    return;
                }
                if (now_unix_secs() - ts).abs() > MAX_TIMESTAMP_SKEW_SECS {
                    return;
                }
                let _ = tx.send(WorkerEvent::FriendRemovedByPeer { code: norm });
                ctx.request_repaint();
            }
            PairPayload::PlayBuiltinSound {
                msg_id,
                from_code,
                from_name,
                sound_id,
                ts,
            } => {
                let norm = normalize_friend_code(&from_code);
                if norm == my_norm || norm != normalize_friend_code(&friend.code) {
                    return;
                }
                if (now_unix_secs() - ts).abs() > MAX_TIMESTAMP_SKEW_SECS {
                    return;
                }
                if !self.mark_seen(msg_id) {
                    return;
                }
                let Some(sound) = BuiltinSound::from_id(&sound_id) else {
                    return;
                };
                if !self.authorize_and_check_cooldown(&friend, &from_name, sound.id(), tx, ctx) {
                    return;
                }
                // Play directly from this background thread so it works when hidden in tray.
                play_builtin_sound_async(paths, sound, self.volume_pct);
                let _ = tx.send(WorkerEvent::FriendSoundReceived {
                    from_name,
                    sound_label: sound.id().to_string(),
                    played: true,
                    note: None,
                });
                ctx.request_repaint();
            }
            PairPayload::CustomSoundChunk {
                msg_id,
                from_code,
                from_name,
                sound_name,
                ext,
                sha256,
                chunk_idx,
                total_chunks,
                data_b64,
                ts,
            } => {
                let norm = normalize_friend_code(&from_code);
                if norm == my_norm || norm != normalize_friend_code(&friend.code) {
                    return;
                }
                if (now_unix_secs() - ts).abs() > MAX_TIMESTAMP_SKEW_SECS {
                    return;
                }
                let ext_low = ext.to_ascii_lowercase();
                if !matches!(ext_low.as_str(), "wav" | "mp3" | "ogg") {
                    return;
                }
                if total_chunks == 0 || total_chunks > 24 || chunk_idx >= total_chunks {
                    return;
                }
                let Ok(chunk_bytes) = b64_decode(&data_b64) else {
                    return;
                };
                if chunk_bytes.len() > CUSTOM_SOUND_CHUNK_BYTES + 16 {
                    return;
                }
                if self.seen_ids.contains(&msg_id) {
                    return;
                }

                // Prune expired assemblies.
                self.assemblies
                    .retain(|_, a| a.started_at.elapsed() < CUSTOM_ASSEMBLY_TIMEOUT);
                if !self.assemblies.contains_key(&msg_id)
                    && self.assemblies.len() >= MAX_INFLIGHT_CUSTOM_SOUNDS
                {
                    return;
                }

                let asm =
                    self.assemblies
                        .entry(msg_id.clone())
                        .or_insert_with(|| CustomChunkAssembly {
                            sound_name: sound_name.clone(),
                            ext: ext_low,
                            expected_sha256: sha256.to_ascii_lowercase(),
                            total_chunks,
                            chunks: HashMap::new(),
                            started_at: Instant::now(),
                        });
                asm.chunks.insert(chunk_idx, chunk_bytes);

                if asm.chunks.len() as u32 != asm.total_chunks {
                    return;
                }
                let Some(finished) = self.assemblies.remove(&msg_id) else {
                    return;
                };
                if !self.mark_seen(msg_id.clone()) {
                    return;
                }
                let mut full = Vec::new();
                for idx in 0..finished.total_chunks {
                    let Some(part) = finished.chunks.get(&idx) else {
                        return;
                    };
                    full.extend_from_slice(part);
                    if full.len() > MAX_CUSTOM_SOUND_BYTES {
                        return;
                    }
                }
                let digest = hex::encode(sha256_bytes(&[&full]));
                if digest != finished.expected_sha256 {
                    return;
                }
                if !self.authorize_and_check_cooldown(
                    &friend,
                    &from_name,
                    &finished.sound_name,
                    tx,
                    ctx,
                ) {
                    return;
                }
                let play_res =
                    play_audio_bytes_async(paths, &msg_id, &finished.ext, full, self.volume_pct);
                let _ = tx.send(WorkerEvent::FriendSoundReceived {
                    from_name,
                    sound_label: finished.sound_name,
                    played: play_res.is_ok(),
                    note: play_res.err(),
                });
                ctx.request_repaint();
            }
        }
    }

    fn handle_incoming_publish(
        &mut self,
        topic: &str,
        bytes: &[u8],
        paths: &LauncherPaths,
        tx: &Sender<WorkerEvent>,
        ctx: &egui::Context,
    ) {
        if bytes.is_empty() {
            return;
        }
        let my_prefix = format!("{}/", inbox_topic_prefix(&self.my_code));
        if topic.starts_with(&my_prefix) {
            self.handle_inbox_message(bytes, tx, ctx);
            return;
        }
        if let Some(friend) = self
            .friends
            .iter()
            .find(|f| pair_topic(&f.pair_secret) == topic)
            .cloned()
        {
            self.handle_pair_message(friend, bytes, paths, tx, ctx);
        }
    }
}

/// Handle to the background friends & soundboard worker thread.
pub struct FriendsService {
    tx: Sender<FriendsCommand>,
}

impl FriendsService {
    pub fn spawn(ctx: egui::Context, paths: LauncherPaths, ev_tx: Sender<WorkerEvent>) -> Self {
        let (cmd_tx, cmd_rx): (Sender<FriendsCommand>, Receiver<FriendsCommand>) = mpsc::channel();
        thread::spawn(move || {
            let mut st = WorkerState::new();
            loop {
                match cmd_rx.recv_timeout(Duration::from_millis(80)) {
                    Ok(cmd) => {
                        if !handle_command(&mut st, cmd, &ev_tx, &ctx) {
                            break;
                        }
                        while let Ok(extra) = cmd_rx.try_recv() {
                            if !handle_command(&mut st, extra, &ev_tx, &ctx) {
                                st.disconnect(&ev_tx, &ctx, None);
                                return;
                            }
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }

                if !st.should_connect() {
                    if st.conn.is_some() {
                        st.disconnect(&ev_tx, &ctx, None);
                    }
                    continue;
                }

                st.ensure_connected(&ev_tx, &ctx);

                // Drain incoming MQTT packets.
                for _ in 0..16 {
                    let pkt_res = match st.conn.as_mut() {
                        Some(c) => c.poll_packet(),
                        None => break,
                    };
                    match pkt_res {
                        Ok(Some(pkt)) => {
                            if pkt.packet_type == 3 {
                                if let Some((topic, body)) = parse_publish_payload(&pkt.payload) {
                                    st.handle_incoming_publish(&topic, body, &paths, &ev_tx, &ctx);
                                }
                            }
                        }
                        Ok(None) => break,
                        Err(e) => {
                            st.disconnect(&ev_tx, &ctx, Some(e));
                            break;
                        }
                    }
                }

                if st.conn.is_some() {
                    if st
                        .last_ping_sent_at
                        .is_none_or(|t| t.elapsed() >= KEEPALIVE_INTERVAL)
                    {
                        let res = st.conn.as_mut().map(|c| c.ping()).unwrap_or(Ok(()));
                        if let Err(e) = res {
                            st.disconnect(&ev_tx, &ctx, Some(e));
                        } else {
                            st.last_ping_sent_at = Some(Instant::now());
                        }
                    }
                    if st
                        .last_presence_sent_at
                        .is_none_or(|t| t.elapsed() >= PRESENCE_INTERVAL)
                    {
                        st.publish_presence(&ev_tx, &ctx);
                    }
                }
            }
            st.disconnect(&ev_tx, &ctx, None);
        });
        Self { tx: cmd_tx }
    }

    pub fn send(&self, cmd: FriendsCommand) {
        let _ = self.tx.send(cmd);
    }

    pub fn shutdown(&self) {
        let _ = self.tx.send(FriendsCommand::Shutdown);
    }
}

fn handle_command(
    st: &mut WorkerState,
    cmd: FriendsCommand,
    tx: &Sender<WorkerEvent>,
    ctx: &egui::Context,
) -> bool {
    match cmd {
        FriendsCommand::Shutdown => return false,
        FriendsCommand::UpdateConfig {
            enabled,
            offline_mode,
            allow_sounds,
            volume_pct,
            broker_addr,
            my_code,
            display_name,
            is_admin,
        } => {
            let broker_changed = st.broker_addr.trim() != broker_addr.trim();
            let code_changed =
                normalize_friend_code(&st.my_code) != normalize_friend_code(&my_code);
            let admin_changed = st.is_admin != is_admin;
            st.enabled = enabled;
            st.offline_mode = offline_mode;
            st.allow_sounds = allow_sounds;
            st.volume_pct = volume_pct.min(100);
            st.broker_addr = broker_addr;
            st.my_code = my_code;
            st.display_name = display_name;
            st.is_admin = is_admin;
            if broker_changed || code_changed || !st.should_connect() {
                st.disconnect(tx, ctx, None);
                st.next_reconnect_at = Instant::now();
            } else if admin_changed {
                st.publish_presence(tx, ctx);
            }
        }
        FriendsCommand::SyncFriends {
            friends,
            pending_outgoing,
        } => {
            st.friends = friends;
            st.pending_outgoing = pending_outgoing;
            st.sync_subscriptions(tx, ctx);
            st.publish_presence(tx, ctx);
        }
        FriendsCommand::UpdateActivity {
            playing_instance,
            playing_version,
        } => {
            st.playing_instance = playing_instance;
            st.playing_version = playing_version;
            st.publish_presence(tx, ctx);
        }
        FriendsCommand::SendFriendRequest {
            target_code,
            secret_a,
        } => {
            let payload = InboxPayload::FriendRequest {
                from_code: normalize_friend_code(&st.my_code),
                from_name: st.display_name.clone(),
                secret_a,
                ts: now_unix_secs(),
            };
            if let Err(e) = st.publish_inbox(&target_code, &payload) {
                st.disconnect(tx, ctx, Some(e));
            }
        }
        FriendsCommand::SendFriendAccept {
            target_code,
            secret_a,
            secret_b,
        } => {
            let payload = InboxPayload::FriendAccept {
                from_code: normalize_friend_code(&st.my_code),
                from_name: st.display_name.clone(),
                secret_a,
                secret_b,
                ts: now_unix_secs(),
            };
            if let Err(e) = st.publish_inbox(&target_code, &payload) {
                st.disconnect(tx, ctx, Some(e));
            }
        }
        FriendsCommand::ClearInboxSlot { sender_hash } => {
            if let Some(conn) = st.conn.as_mut() {
                let topic = format!("{}/{}", inbox_topic_prefix(&st.my_code), sender_hash);
                let _ = conn.publish(&topic, &[], true);
            }
        }
        FriendsCommand::RemoveFriend { friend } => {
            let payload = PairPayload::Remove {
                from_code: normalize_friend_code(&st.my_code),
                ts: now_unix_secs(),
            };
            let _ = st.publish_pair(&friend.pair_secret, &payload, false);
            st.friends.retain(|f| f.code != friend.code);
        }
        FriendsCommand::SendBuiltinSound { targets, sound } => {
            if !st.is_admin {
                let _ = tx.send(WorkerEvent::FriendSoundSendResult(Err(
                    "GitHub admin login (@sunset-launcher) is required".to_string(),
                )));
                ctx.request_repaint();
                return true;
            }
            if targets.is_empty() {
                let _ = tx.send(WorkerEvent::FriendSoundSendResult(Err(
                    "No target friends selected".to_string(),
                )));
                ctx.request_repaint();
                return true;
            }
            let mut sent = 0usize;
            for target in &targets {
                let payload = PairPayload::PlayBuiltinSound {
                    msg_id: uuid::Uuid::new_v4().to_string(),
                    from_code: normalize_friend_code(&st.my_code),
                    from_name: st.display_name.clone(),
                    sound_id: sound.id().to_string(),
                    ts: now_unix_secs(),
                };
                if st
                    .publish_pair(&target.pair_secret, &payload, false)
                    .is_ok()
                {
                    sent += 1;
                }
            }
            let res = if sent > 0 {
                Ok(format!("{} -> {sent}", sound.id()))
            } else {
                Err("Failed to send sound (relay offline)".to_string())
            };
            let _ = tx.send(WorkerEvent::FriendSoundSendResult(res));
            ctx.request_repaint();
        }
        FriendsCommand::SendCustomSound {
            targets,
            sound_name,
            path,
        } => {
            if !st.is_admin {
                let _ = tx.send(WorkerEvent::FriendSoundSendResult(Err(
                    "GitHub admin login (@sunset-launcher) is required".to_string(),
                )));
                ctx.request_repaint();
                return true;
            }
            if targets.is_empty() {
                let _ = tx.send(WorkerEvent::FriendSoundSendResult(Err(
                    "No target friends selected".to_string(),
                )));
                ctx.request_repaint();
                return true;
            }
            let (ext, bytes) = match validate_custom_sound_file(&path) {
                Ok(v) => v,
                Err(e) => {
                    let _ = tx.send(WorkerEvent::FriendSoundSendResult(Err(e)));
                    ctx.request_repaint();
                    return true;
                }
            };
            let sha = hex::encode(sha256_bytes(&[&bytes]));
            let chunks: Vec<&[u8]> = bytes.chunks(CUSTOM_SOUND_CHUNK_BYTES).collect();
            let total_chunks = chunks.len() as u32;
            let mut sent_targets = 0usize;
            for target in &targets {
                let msg_id = uuid::Uuid::new_v4().to_string();
                let mut ok_target = true;
                for (idx, chunk) in chunks.iter().enumerate() {
                    let payload = PairPayload::CustomSoundChunk {
                        msg_id: msg_id.clone(),
                        from_code: normalize_friend_code(&st.my_code),
                        from_name: st.display_name.clone(),
                        sound_name: sound_name.clone(),
                        ext: ext.clone(),
                        sha256: sha.clone(),
                        chunk_idx: idx as u32,
                        total_chunks,
                        data_b64: b64_encode(chunk),
                        ts: now_unix_secs(),
                    };
                    if st
                        .publish_pair(&target.pair_secret, &payload, false)
                        .is_err()
                    {
                        ok_target = false;
                        break;
                    }
                    if idx + 1 < chunks.len() {
                        thread::sleep(Duration::from_millis(35));
                    }
                }
                if ok_target {
                    sent_targets += 1;
                }
            }
            let res = if sent_targets > 0 {
                Ok(format!("{sound_name} -> {sent_targets}"))
            } else {
                Err("Failed to transfer custom sound (relay offline)".to_string())
            };
            let _ = tx.send(WorkerEvent::FriendSoundSendResult(res));
            ctx.request_repaint();
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_roundtrip_all_lengths() {
        for sample in [
            b"".as_slice(),
            b"a".as_slice(),
            b"ab".as_slice(),
            b"abc".as_slice(),
            b"\x00\xff\x7f\x80sunset".as_slice(),
        ] {
            let encoded = b64_encode(sample);
            let decoded = b64_decode(&encoded).unwrap();
            assert_eq!(decoded, sample);
        }
        assert!(b64_decode("abc").is_err());
    }

    #[test]
    fn envelope_roundtrip_and_tamper_detection() {
        let key = pair_key("shared-test-secret");
        let msg = b"{\"type\":\"play_builtin_sound\",\"sound_id\":\"creeper\"}";
        let sealed = seal_envelope(&key, msg);
        assert_ne!(sealed.as_slice(), msg);
        let opened = open_envelope(&key, &sealed).unwrap();
        assert_eq!(opened.as_slice(), msg);

        let mut tampered = sealed.clone();
        let mid = tampered.len() / 2;
        tampered[mid] ^= 0x01;
        assert!(open_envelope(&key, &tampered).is_err());

        let wrong_key = pair_key("other-secret");
        assert!(open_envelope(&wrong_key, &sealed).is_err());
    }

    #[test]
    fn derive_pair_secret_is_deterministic_and_directional() {
        let s1 = derive_pair_secret("alpha", "beta");
        let s2 = derive_pair_secret("alpha", "beta");
        let s3 = derive_pair_secret("beta", "alpha");
        assert_eq!(s1, s2);
        assert_eq!(s1.len(), 64);
        assert_ne!(s1, s3);
    }

    #[test]
    fn mqtt_var_len_and_publish_parse() {
        for len in [0usize, 127, 128, 16_383, 16_384, 65_535] {
            let mut buf = Vec::new();
            encode_var_len(len, &mut buf);
            let (decoded, used) = decode_var_len_from_slice(&buf).unwrap();
            assert_eq!(decoded, len);
            assert_eq!(used, buf.len());
        }

        let mut payload = Vec::new();
        encode_mqtt_str("sunset-launcher/v1/pair/abc", &mut payload);
        payload.extend_from_slice(b"\x01\x02\x03");
        let (topic, body) = parse_publish_payload(&payload).unwrap();
        assert_eq!(topic, "sunset-launcher/v1/pair/abc");
        assert_eq!(body, b"\x01\x02\x03");
    }
}
