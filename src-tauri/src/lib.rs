mod translator;
#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use chrono::Local;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tauri::{Emitter, Manager};

// ─── Edge TTS ────────────────────────────────────────────────────────────────
use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::{connect_async_tls_with_config, tungstenite::Message};
use uuid::Uuid;

const EDGE_TTS_ENDPOINT: &str =
    "wss://speech.platform.bing.com/consumer/speech/synthesize/readaloud/edge/v1?TrustedClientToken=6A5AA1D4EAFF4E9FB37E23D68491D6F4";
const EDGE_TRUSTED_TOKEN: &str = "6A5AA1D4EAFF4E9FB37E23D68491D6F4";

static LAST_SKEW_UPDATE: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
static CACHED_SKEW: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
static DMITRY_FALLBACK_UNTIL_MS: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);

type EdgeWsStream = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

struct PersistentEdgeWs {
    ws: EdgeWsStream,
    last_used: Instant,
    turns_count: usize,
}

struct EdgeWsSlot {
    session: Option<PersistentEdgeWs>,
    last_finished_ms: i64,
}

struct PersistentGeminiLiveWs {
    ws: EdgeWsStream,
    api_key: String,
    model: String,
    voice: String,
    thinking: String,
    expressive: bool,
    last_used: Instant,
    turns_count: usize,
}

lazy_static::lazy_static! {
    static ref SKEW_MUTEX: tokio::sync::Mutex<()> = tokio::sync::Mutex::new(());
    static ref EDGE_TTS_SEMAPHORE: tokio::sync::Semaphore = tokio::sync::Semaphore::new(1);
    static ref GEMINI_TTS_SEMAPHORE: tokio::sync::Semaphore = tokio::sync::Semaphore::new(1);
    static ref EDGE_WS_SLOT_0: tokio::sync::Mutex<EdgeWsSlot> = tokio::sync::Mutex::new(EdgeWsSlot {
        session: None,
        last_finished_ms: 0,
    });
    static ref GEMINI_LIVE_WS_SLOT: tokio::sync::Mutex<Option<PersistentGeminiLiveWs>> = tokio::sync::Mutex::new(None);
    static ref EDGE_CHROMIUM_VERSION: std::sync::Mutex<String> = std::sync::Mutex::new("143.0.3650.75".to_string());
    static ref EDGE_GEC_VERSION: std::sync::Mutex<String> = std::sync::Mutex::new("2-143.0.3650.75".to_string());
    static ref LATEST_UPDATE_POPUP_DATA: std::sync::Mutex<Option<serde_json::Value>> = std::sync::Mutex::new(None);
    static ref CACHED_GITHUB_STARS: std::sync::Mutex<Option<(Instant, u64)>> = std::sync::Mutex::new(None);
}

use std::collections::HashSet;

#[derive(Clone)]
struct TypedKey {
    vk: u32,
    eng_char: char,
    rus_char: char,
    is_english_layout: bool,
}

#[derive(Clone)]
struct PendingShortWord {
    word_current: String,
    word_alternate: String,
    is_english_layout: bool,
}

static MOUSE_CLICKED_SINCE_KEY: AtomicBool = AtomicBool::new(false);
static LAST_TYPED_HWND: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);
static LAST_TYPED_HKL: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static IN_URL_CHAIN: AtomicBool = AtomicBool::new(false);
static LAST_TOKEN_WAS_EN_CONTEXT: AtomicBool = AtomicBool::new(false);
static LAST_KEY_WAS_CODE_OP: AtomicBool = AtomicBool::new(false);

lazy_static::lazy_static! {
    static ref TYPED_BUFFER: std::sync::Mutex<Vec<TypedKey>> = std::sync::Mutex::new(Vec::new());
    static ref PENDING_SHORT_WORDS: std::sync::Mutex<Vec<PendingShortWord>> = std::sync::Mutex::new(Vec::new());
    static ref LAST_AUTOCORRECT: std::sync::Mutex<Option<(String, String, bool, usize)>> = std::sync::Mutex::new(None);
    static ref LAST_KEY_TIME: std::sync::Mutex<Instant> = std::sync::Mutex::new(Instant::now());
    static ref EXCLUDED_WORDS: std::sync::Mutex<HashSet<String>> = std::sync::Mutex::new(HashSet::new());
    static ref EXCLUDED_PROCESSES: std::sync::Mutex<HashSet<String>> = std::sync::Mutex::new(HashSet::new());
}

async fn get_clock_skew(force: bool) -> i64 {
    let now = match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => d.as_secs() as i64,
        Err(_) => 0,
    };
    if !force {
        let last_update = LAST_SKEW_UPDATE.load(Ordering::Relaxed);
        if last_update != 0 && (now - last_update) < 600 {
            return CACHED_SKEW.load(Ordering::Relaxed);
        }
    }

    let _guard = SKEW_MUTEX.lock().await;

    if !force {
        let last_update = LAST_SKEW_UPDATE.load(Ordering::Relaxed);
        if last_update != 0 && (now - last_update) < 600 {
            return CACHED_SKEW.load(Ordering::Relaxed);
        }
    }

    let client = reqwest::Client::builder()
        .timeout(Duration::from_millis(2000))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());

    let url = "https://speech.platform.bing.com/consumer/speech/synthesize/readaloud/voices/list?trustedclienttoken=6A5AA1D4EAFF4E9FB37E23D68491D6F4";
    let mut success = false;

    if let Ok(resp) = client
        .get(url)
        .header("User-Agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/143.0.0.0 Safari/537.36 Edg/143.0.0.0")
        .send()
        .await
    {
        if let Some(date_header) = resp.headers().get("date") {
            if let Ok(date_str) = date_header.to_str() {
                if let Ok(server_time) = chrono::DateTime::parse_from_rfc2822(date_str) {
                    let server_timestamp = server_time.timestamp();
                    let local_timestamp = chrono::Utc::now().timestamp();
                    let skew = server_timestamp - local_timestamp;
                    println!("SincPro TTS: Clock skew adjusted by {} seconds", skew);
                    CACHED_SKEW.store(skew, Ordering::Relaxed);
                    success = true;
                }
            }
        }
    }

    let next_retry_delay = if success { 600 } else { 60 };
    LAST_SKEW_UPDATE.store(now - 600 + next_retry_delay, Ordering::Relaxed);

    CACHED_SKEW.load(Ordering::Relaxed)
}

async fn refresh_edge_drm_constants() {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_millis(2500))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());
    let url = "https://raw.githubusercontent.com/rany2/edge-tts/master/src/edge_tts/constants.py";
    if let Ok(resp) = client.get(url).send().await {
        if let Ok(body) = resp.text().await {
            let mut found_ver: Option<String> = None;
            let mut prefix = "2";
            for line in body.lines() {
                let trimmed = line.trim();
                if trimmed.starts_with("CHROMIUM_FULL_VERSION") {
                    if let Some(start) = trimmed.find('"') {
                        if let Some(end) = trimmed[start + 1..].find('"') {
                            let ver = &trimmed[start + 1..start + 1 + end];
                            if !ver.is_empty() {
                                found_ver = Some(ver.to_string());
                            }
                        }
                    }
                } else if trimmed.starts_with("SEC_MS_GEC_VERSION") {
                    if trimmed.contains("\"1-") || trimmed.contains("'1-") {
                        prefix = "1";
                    } else if trimmed.contains("\"2-") || trimmed.contains("'2-") {
                        prefix = "2";
                    }
                }
            }
            if let Some(ver) = found_ver {
                let gec_ver = format!("{}-{}", prefix, ver);
                println!("SincPro TTS Auto-Heal: Updated Edge DRM version to {}", gec_ver);
                *EDGE_CHROMIUM_VERSION.lock().unwrap() = ver;
                *EDGE_GEC_VERSION.lock().unwrap() = gec_ver;
            }
        }
    }
}

// ─── Алгоритм Sec-MS-GEC v2 (CS64 + модифицированный SHA-256) ────────────────
const GEC_SHA256_INITIAL: [u32; 8] = [
    0x6A09E667, 0xBB67AE85, 0x3C6EF372, 0xA54FF53A,
    0x510E527F, 0x9B05688C, 0x1F83D9AB, 0x5BE0CD19,
];
const GEC_SHA256_STATE: [u32; 8] = [
    0xFD9FBEA2, 0x91243CE7, 0xBE499094, 0xCD2E1E0A,
    0x6C006F49, 0x04BD35AB, 0xFEB0A7E4, 0x03EFFBD2,
];
const GEC_SHA256_SCHEDULE: [u32; 14] = [
    0xEB24BF9E, 0x1558691F, 0xA0C09EE2, 0x0CFA32BA,
    0xA622EE8C, 0xD1DD9491, 0xC0DD25A0, 0xF9E70AB6,
    0xF0C31573, 0x7058CE4E, 0x7188E606, 0x00E5AB33,
    0xD258B060, 0x72766564,
];
const GEC_SHA256_ROUND_CONSTANTS: [u32; 64] = [
    0x428A2F98, 0x71374491, 0xB5C0FBCF, 0xE9B5DBA5, 0x3956C25B, 0x59F111F1, 0x923F82A4, 0xAB1C5ED5,
    0xD807AA98, 0x12835B01, 0x243185BE, 0x550C7DC3, 0x72BE5D74, 0x80DEB1FE, 0x9BDC06A7, 0xC19BF174,
    0xE49B69C1, 0xEFBE4786, 0x0FC19DC6, 0x240CA1CC, 0x2DE92C6F, 0x4A7484AA, 0x5CB0A9DC, 0x76F988DA,
    0x983E5152, 0xA831C66D, 0xB00327C8, 0xBF597FC7, 0xC6E00BF3, 0xD5A79147, 0x06CA6351, 0x14292967,
    0x27B70A85, 0x2E1B2138, 0x4D2C6DFC, 0x53380D13, 0x650A7354, 0x766A0ABB, 0x81C2C92E, 0x92722C85,
    0xA2BFE8A1, 0xA81A664B, 0xC24B8B70, 0xC76C51A3, 0xD192E819, 0xD6990624, 0xF40E3585, 0x106AA070,
    0x19A4C116, 0x1E376C08, 0x2748774C, 0x34B0BCB5, 0x391C0CB3, 0x4ED8AA4A, 0x5B9CCA4F, 0x682E6FF3,
    0x748F82EE, 0x78A5636F, 0x84C87814, 0x8CC70208, 0x90BEFFFA, 0xA4506CEB, 0xBEF9A3F7, 0xC67178F2,
];
const GEC_SHA256_ADJUSTMENT: u32 = 0xC9DC06A7;
const GEC_SHA256_SIGMA0_ADJ: u32 = 0x059C0B80;
const GEC_SHA256_SIGMA1_ADJ: u32 = 0x000B92C0;

const GEC_CS64_COEFFS: [(u32, u32); 14] = [
    (0xE82E91B1, 0xB32700D0),
    (0x44DE24C6, 0x88DFF51D),
    (0x3BEB65BC, 0x29514038),
    (0xC89C5933, 0xB328CBDF),
    (0x8D1EC211, 0xD405B4D5),
    (0x314EF5D5, 0x26E55F3C),
    (0xE92491B1, 0x607801C6),
    (0xF0A5B9D5, 0x82B2C1FB),
    (0x06064CF3, 0xFA51A3DA),
    (0xDA79FA60, 0x207CC464),
    (0xBED20560, 0x3C3C74F3),
    (0x89F9C9F8, 0xD2D14B61),
    (0x35FA38C6, 0xBB04A2C1),
    (0xCB49E3C6, 0xC5626167),
];
const GEC_CS64_FACTOR: u32 = 0x82893933;
const GEC_CS64_ADJ0: u32 = 0xF2F90B1A;
const GEC_CS64_ADJ1: u32 = 0x0B1A0000;

#[inline]
fn gec_sigma0(v: u32) -> u32 {
    v.rotate_right(7) ^ v.rotate_right(18) ^ (v >> 3)
}

#[inline]
fn gec_sigma1(v: u32) -> u32 {
    v.rotate_right(17) ^ v.rotate_right(19) ^ (v >> 10)
}

fn gec_expand_schedule(words: &mut Vec<u32>, first_word: usize) {
    for i in first_word..64 {
        let s1 = gec_sigma1(words[i - 2]);
        let s0 = gec_sigma0(words[i - 15]);
        let w = s1
            .wrapping_add(words[i - 7])
            .wrapping_add(s0)
            .wrapping_add(words[i - 16]);
        words.push(w);
    }
}

fn gec_sha256_rounds(state: [u32; 8], words: &[u32], first_round: usize) -> [u32; 8] {
    let mut a = state[0];
    let mut b = state[1];
    let mut c = state[2];
    let mut d = state[3];
    let mut e = state[4];
    let mut f = state[5];
    let mut g = state[6];
    let mut h = state[7];

    for index in first_round..64 {
        let k = if first_round == 14 && index == 14 {
            GEC_SHA256_ADJUSTMENT
        } else {
            GEC_SHA256_ROUND_CONSTANTS[index]
        };
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = g ^ (e & (f ^ g));
        let t1 = h
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(k)
            .wrapping_add(words[index]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) | (c & (a | b));
        let t2 = s0.wrapping_add(maj);

        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(t1);
        d = c;
        c = b;
        b = a;
        a = t1.wrapping_add(t2);
    }

    [a, b, c, d, e, f, g, h]
}

fn gec_sha256_init(salt7: &[u8]) -> [u32; 8] {
    let mut words = Vec::with_capacity(64);
    for _ in 0..14 {
        words.push(0);
    }
    let w14 = ((salt7[0] as u32) << 16) | ((salt7[1] as u32) << 8) | (salt7[2] as u32);
    let w15 = u32::from_be_bytes([salt7[3], salt7[4], salt7[5], salt7[6]]);
    words.push(w14);
    words.push(w15);

    for index in 16..30 {
        let mut value = GEC_SHA256_SCHEDULE[index - 16];
        if index - 2 >= 14 {
            let s1 = if index == 16 {
                gec_sigma1(words[index - 2]) ^ GEC_SHA256_SIGMA1_ADJ
            } else {
                gec_sigma1(words[index - 2])
            };
            value = value.wrapping_add(s1);
        }
        if index - 7 >= 14 {
            value = value.wrapping_add(words[index - 7]);
        }
        if index - 15 >= 14 {
            let s0 = if index == 29 {
                gec_sigma0(words[index - 15]) ^ GEC_SHA256_SIGMA0_ADJ
            } else {
                gec_sigma0(words[index - 15])
            };
            value = value.wrapping_add(s0);
        }
        words.push(value);
    }

    let w30 = gec_sigma1(words[28])
        .wrapping_add(words[23])
        .wrapping_add(gec_sigma0(words[15]))
        .wrapping_add(words[14])
        .wrapping_add(GEC_SHA256_ADJUSTMENT)
        .wrapping_sub(GEC_SHA256_ROUND_CONSTANTS[14]);
    words.push(w30);

    gec_expand_schedule(&mut words, 31);
    let working = gec_sha256_rounds(GEC_SHA256_STATE, &words, 14);
    let mut out = [0u32; 8];
    for i in 0..8 {
        out[i] = GEC_SHA256_INITIAL[i].wrapping_add(working[i]);
    }
    out
}

fn gec_sha256_digest(data: &[u8]) -> [u8; 32] {
    let length = 57 + data.len();
    let pad_zeros = (55isize - (length as isize)).rem_euclid(64) as usize;
    let mut padded = Vec::with_capacity(data.len() - 7 + 1 + pad_zeros + 8);
    padded.extend_from_slice(&data[7..]);
    padded.push(0x80);
    padded.resize(padded.len() + pad_zeros, 0);
    padded.extend_from_slice(&((length as u64) * 8).to_be_bytes());

    let mut state = gec_sha256_init(&data[..7]);
    for chunk in padded.chunks_exact(64) {
        let mut words = Vec::with_capacity(64);
        for w in chunk.chunks_exact(4) {
            words.push(u32::from_be_bytes([w[0], w[1], w[2], w[3]]));
        }
        gec_expand_schedule(&mut words, 16);
        let working = gec_sha256_rounds(state, &words, 0);
        for i in 0..8 {
            state[i] = state[i].wrapping_add(working[i]);
        }
    }

    let mut out = [0u8; 32];
    for (i, &w) in state.iter().enumerate() {
        out[i * 4..(i + 1) * 4].copy_from_slice(&w.to_be_bytes());
    }
    out
}

fn gec_words_le4_even(data: &[u8]) -> Vec<u32> {
    let rem = (4 - (data.len() % 4)) % 4;
    let mut padded = Vec::with_capacity(data.len() + rem);
    padded.extend_from_slice(data);
    padded.resize(data.len() + rem, 0);
    if padded.is_empty() {
        return Vec::new();
    }
    let mut words: Vec<u32> = padded
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    if words.len() % 2 == 1 {
        words.push(0);
    }
    words
}

fn gec_cs64_digest(data: &[u8], digest: &[u8; 32]) -> (u32, u32) {
    let key_a = u32::from_le_bytes([digest[0], digest[1], digest[2], digest[3]]) | 1;
    let key_b = u32::from_le_bytes([digest[4], digest[5], digest[6], digest[7]]) | 1;
    let factors = [
        key_a.wrapping_mul(GEC_CS64_FACTOR),
        key_b.wrapping_mul(GEC_CS64_FACTOR),
    ];

    let mut terms: Vec<u32> = GEC_CS64_COEFFS
        .iter()
        .enumerate()
        .map(|(idx, &(coeff, _))| coeff.wrapping_mul(factors[idx % 2]))
        .collect();
    let mut offsets: Vec<u32> = GEC_CS64_COEFFS.iter().map(|&(_, off)| off).collect();

    let mut prefixed = Vec::with_capacity(1 + data.len());
    prefixed.push(0);
    prefixed.extend_from_slice(data);

    for (index, word) in gec_words_le4_even(&prefixed).into_iter().enumerate() {
        let mut term = word.wrapping_mul(if index % 2 == 0 { key_a } else { key_b });
        let mut offset = word
            .rotate_left(16)
            .wrapping_mul(if index % 2 == 0 { 0xEF0569FB } else { 0xC31713DB });
        if index == 0 {
            term = term.wrapping_add(GEC_CS64_ADJ0.wrapping_mul(factors[0]));
            offset = offset.wrapping_add(GEC_CS64_ADJ1);
        }
        terms.push(term);
        offsets.push(offset);
    }

    let mut swap_acc = 0u32;
    let mut swap_last = 0u32;
    let mut state = 0u32;
    let mut acc = 0u32;

    for index in (0..terms.len()).step_by(2) {
        let x = terms[index];
        let y = terms[index + 1];

        let t = offsets[index].wrapping_add(x).rotate_left(16);
        let q = t.wrapping_mul(0x76F50F34);
        swap_acc = swap_acc.wrapping_add(q.rotate_left(16).wrapping_mul(0xC3EFEA97).wrapping_add(q));

        let t = offsets[index + 1].wrapping_add(y).rotate_left(16);
        let q = t.wrapping_mul(0x1881CE3C);
        swap_last = q.rotate_left(16).wrapping_mul(0x35BD1EC9).wrapping_add(q);
        swap_acc = swap_acc.wrapping_add(swap_last);

        state = state.wrapping_mul(key_a).wrapping_add(x);
        state = state.rotate_left(16).wrapping_mul(0xCF98B111);
        state = state.rotate_left(16).wrapping_mul(0x87085B9F);
        state = state.rotate_left(16).wrapping_mul(0x12CEB96D);
        state = state.rotate_left(16).wrapping_mul(0x257E1D83);
        acc = acc.wrapping_add(state);

        let mut t2 = state.wrapping_mul(key_b).wrapping_add(y);
        t2 = t2.rotate_left(16).wrapping_mul(0xA27416F5);
        t2 = t2.rotate_left(16).wrapping_mul(0xD38396FF);
        state = t2
            .rotate_left(16)
            .wrapping_mul(0x7C932B89)
            .rotate_left(16)
            .wrapping_mul(0xBFA49F69);
        acc = acc.wrapping_add(state);
    }

    (swap_last ^ state, swap_acc ^ acc)
}

fn generate_sec_ms_gec(skew: i64) -> String {
    let win_epoch = 11644473600u64;
    let now_sec = (chrono::Utc::now().timestamp() + skew) as u64;
    let mut ticks = now_sec + win_epoch;
    ticks -= ticks % 300;
    ticks *= 10_000_000;

    let str_to_hash = format!("{}{}", ticks, EDGE_TRUSTED_TOKEN);
    let gec_ver = EDGE_GEC_VERSION.lock().unwrap().clone();
    if gec_ver.starts_with("1-") {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(str_to_hash.as_bytes());
        return format!("{:X}", hasher.finalize());
    }

    let data = str_to_hash.as_bytes();
    let digest = gec_sha256_digest(data);
    let (cs0, cs1) = gec_cs64_digest(data, &digest);
    let mut cs_bytes = [0u8; 8];
    cs_bytes[0..4].copy_from_slice(&cs0.to_le_bytes());
    cs_bytes[4..8].copy_from_slice(&cs1.to_le_bytes());

    let cs_hex: String = cs_bytes.iter().map(|b| format!("{:02X}", b)).collect();
    let sha_hex: String = digest.iter().map(|b| format!("{:02X}", b)).collect();
    format!("{}-{}", cs_hex, sha_hex)
}

fn log_tts_error(text: &str, err: &str) {
    use std::io::Write;
    let log_path = std::env::temp_dir().join("sincpro_tts_errors.log");
    if let Ok(meta) = std::fs::metadata(&log_path) {
        if meta.len() > 2 * 1024 * 1024 {
            let _ = std::fs::write(&log_path, "");
        }
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
    {
        let timestamp = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
        let preview: String = text.chars().take(120).collect();
        let _ = writeln!(file, "[{}] TEXT: \"{}\" | ERROR: {}", timestamp, preview, err);
    }
}

#[tauri::command]
fn write_js_log(log: String) {
    // Записываем на диск только реальные ошибки JS, чтобы не раздувать лог и не грузить диск в фоне
    if log.contains("Error") || log.contains("Rejection") || log.contains("ERROR") {
        log_tts_error("JS_RUNTIME", &log);
    }
}

async fn speak_local_tts(app_handle: &tauri::AppHandle, text: String, _voice: String, _rate: f32) -> Result<String, String> {
    let app_data_dir = app_handle
        .path()
        .app_data_dir()
        .map_err(|e| e.to_string())?;
    let ext_dir = app_data_dir.join("extensions").join("tts");

    let piper_exe = ext_dir.join("piper.exe");
    let config = load_config_internal(app_handle).unwrap_or_else(|_| AppConfig::default());

    let voice_file = if config.tts_local_voice.is_empty() {
        "ru_RU-dmitri-medium.onnx".to_string()
    } else {
        config.tts_local_voice.clone()
    };
    let model_path = ext_dir.join(&voice_file);
    let temp_wav_path = ext_dir.join("temp_output.wav");

    if !piper_exe.exists() || !model_path.exists() {
        return Err("Локальный модуль TTS или его компоненты не найдены. Пожалуйста, выполните установку повторно.".to_string());
    }

    let espeak_data_dir = ext_dir.join("espeak-ng-data");

    use tokio::io::AsyncWriteExt;
    let mut cmd = tokio::process::Command::new(&piper_exe);
    #[cfg(target_os = "windows")]
    cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    cmd.current_dir(&ext_dir);

    let path_key = if std::env::var_os("Path").is_some() { "Path" } else { "PATH" };
    if let Some(path_var) = std::env::var_os(path_key) {
        let mut paths = std::env::split_paths(&path_var).collect::<Vec<_>>();
        paths.insert(0, ext_dir.clone());
        if let Ok(new_path) = std::env::join_paths(paths) {
            cmd.env(path_key, new_path);
        }
    }

    cmd.arg("-m")
        .arg(&model_path)
        .arg("-f")
        .arg(&temp_wav_path);

    if espeak_data_dir.exists() {
        cmd.arg("--espeak_data").arg(&espeak_data_dir);
    }

    let mut child = cmd
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("Не удалось запустить piper-cli: {}", e))?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(text.as_bytes()).await.map_err(|e| e.to_string())?;
        stdin.flush().await.map_err(|e| e.to_string())?;
    }

    let output = child.wait_with_output().await.map_err(|e| e.to_string())?;

    if !output.status.success() {
        let err_msg = String::from_utf8_lossy(&output.stderr).to_string();
        let _ = std::fs::remove_file(&temp_wav_path);
        return Err(format!("Ошибка генерации речи: {}", err_msg));
    }

    let audio_bytes = std::fs::read(&temp_wav_path).map_err(|e| e.to_string())?;
    let _ = std::fs::remove_file(&temp_wav_path);

    if audio_bytes.is_empty() {
        return Err("Локальный TTS сгенерировал пустой файл".to_string());
    }

    Ok(STANDARD.encode(&audio_bytes))
}

async fn speak_yandex_tts(api_key: &str, text: &str, voice: &str, rate: f32) -> Result<String, String> {
    if api_key.trim().is_empty() {
        return Err("Yandex API Key не указан в настройках".to_string());
    }
    let speed = rate.clamp(0.3, 3.0).to_string();
    let ya_voice = if voice.contains("Dmitry") || voice.contains("dmitri") || voice == "filipp" || voice == "ermil" {
        "filipp"
    } else if voice == "alena" || voice == "jane" || voice == "marina" {
        voice
    } else {
        "alena"
    };
    let has_cyrillic = text.chars().any(|c| ('\u{0400}'..='\u{04FF}').contains(&c));
    let lang = if has_cyrillic { "ru-RU" } else { "en-US" };

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| e.to_string())?;

    let form_body = format!(
        "text={}&lang={}&voice={}&speed={}&format=mp3",
        urlencoding::encode(text),
        urlencoding::encode(lang),
        urlencoding::encode(ya_voice),
        urlencoding::encode(&speed)
    );

    let resp = client
        .post("https://tts.api.cloud.yandex.net/speech/v1/tts:synthesize")
        .header("Authorization", format!("Api-Key {}", api_key.trim()))
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(form_body)
        .send()
        .await
        .map_err(|e| format!("Yandex TTS network error: {}", e))?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(format!("Yandex TTS HTTP {}: {}", status, body));
    }

    let bytes = resp.bytes().await.map_err(|e| e.to_string())?;
    if bytes.is_empty() {
        return Err("Yandex TTS вернул пустой ответ".to_string());
    }
    Ok(STANDARD.encode(&bytes))
}

fn pcm_24k_mono_to_wav(pcm: &[u8]) -> Vec<u8> {
    let sample_rate: u32 = 24000;
    let num_channels: u16 = 1;
    let bits_per_sample: u16 = 16;
    let byte_rate: u32 = sample_rate * (num_channels as u32) * (bits_per_sample as u32 / 8);
    let block_align: u16 = num_channels * (bits_per_sample / 8);
    // 60 мс тишины в начале (2880 байт) и 420 мс тишины в конце (20160 байт при 24 кГц 16-бит моно),
    // чтобы при ускоренном воспроизведении (1.5x–2.0x) и работе WebAudio-компрессора никогда не «проглатывалось» последнее слово.
    let lead_silence_bytes: usize = 2880;
    let tail_silence_bytes: usize = 20160;
    let even_pcm_len = pcm.len() & !1;
    let total_pcm_len = lead_silence_bytes + even_pcm_len + tail_silence_bytes;
    let data_len: u32 = total_pcm_len as u32;
    let riff_len: u32 = 36u32.saturating_add(data_len);

    let mut wav = Vec::with_capacity(44 + total_pcm_len);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&riff_len.to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM = 1
    wav.extend_from_slice(&num_channels.to_le_bytes());
    wav.extend_from_slice(&sample_rate.to_le_bytes());
    wav.extend_from_slice(&byte_rate.to_le_bytes());
    wav.extend_from_slice(&block_align.to_le_bytes());
    wav.extend_from_slice(&bits_per_sample.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    wav.resize(44 + lead_silence_bytes, 0u8);
    wav.extend_from_slice(&pcm[..even_pcm_len]);
    wav.resize(44 + total_pcm_len, 0u8);
    wav
}

fn is_emoji_or_decorative_symbol(c: char) -> bool {
    let u = c as u32;
    matches!(
        u,
        0x200D
            | 0x20E3
            | 0xFE0E
            | 0xFE0F
            | 0x2190..=0x21FF
            | 0x2300..=0x23FF
            | 0x2500..=0x27BF
            | 0x2900..=0x2BFF
            | 0x3030
            | 0x303D
            | 0x3297
            | 0x3299
            | 0x1F000..=0x1FAFF
    )
}

fn expand_russian_ordinal(num: u32, suffix: &str) -> Option<&'static str> {
    match (num, suffix) {
        (1, "й" | "ый" | "ий") => Some("первый"),
        (2, "й" | "ой" | "ый") => Some("второй"),
        (3, "й" | "ий") => Some("третий"),
        (4, "й" | "ый") => Some("четвёртый"),
        (5, "й" | "ый") => Some("пятый"),
        (6, "й" | "ой" | "ый") => Some("шестой"),
        (7, "й" | "ой" | "ый") => Some("седьмой"),
        (8, "й" | "ой" | "ый") => Some("восьмой"),
        (9, "й" | "ый") => Some("девятый"),
        (10, "й" | "ый") => Some("десятый"),

        (1, "я" | "ая") => Some("первая"),
        (2, "я" | "ая") => Some("вторая"),
        (3, "я" | "ья") => Some("третья"),
        (4, "я" | "ая") => Some("четвёртая"),
        (5, "я" | "ая") => Some("пятая"),
        (6, "я" | "ая") => Some("шестая"),
        (7, "я" | "ая") => Some("седьмая"),
        (8, "я" | "ая") => Some("восьмая"),
        (9, "я" | "ая") => Some("девятая"),
        (10, "я" | "ая") => Some("десятая"),

        (1, "е" | "ое") => Some("первое"),
        (2, "е" | "ое") => Some("второе"),
        (3, "е" | "ье") => Some("третье"),
        (4, "е" | "ое") => Some("четвёртое"),
        (5, "е" | "ое") => Some("пятое"),
        (6, "е" | "ое") => Some("шестое"),
        (7, "е" | "ое") => Some("седьмое"),
        (8, "е" | "ое") => Some("восьмое"),
        (9, "е" | "ое") => Some("девятое"),
        (10, "е" | "ое") => Some("десятое"),

        (1, "го" | "ого") => Some("первого"),
        (2, "го" | "ого") => Some("второго"),
        (3, "го" | "его") => Some("третьего"),
        (4, "го" | "ого") => Some("четвёртого"),
        (5, "го" | "ого") => Some("пятого"),
        (6, "го" | "ого") => Some("шестого"),
        (7, "го" | "ого") => Some("седьмого"),
        (8, "го" | "ого") => Some("восьмого"),
        (9, "го" | "ого") => Some("девятого"),
        (10, "го" | "ого") => Some("десятого"),

        (1, "му" | "ому") => Some("первому"),
        (2, "му" | "ому") => Some("второму"),
        (3, "му" | "ему") => Some("третьему"),
        (4, "му" | "ому") => Some("четвёртому"),
        (5, "му" | "ому") => Some("пятому"),
        (6, "му" | "ому") => Some("шестому"),
        (7, "му" | "ому") => Some("седьмому"),
        (8, "му" | "ому") => Some("восьмому"),
        (9, "му" | "ому") => Some("девятому"),
        (10, "му" | "ому") => Some("десятому"),

        (1, "м" | "ом" | "ым") => Some("первом"),
        (2, "м" | "ом" | "ым") => Some("втором"),
        (3, "м" | "ем" | "им") => Some("третьем"),
        (4, "м" | "ом" | "ым") => Some("четвёртом"),
        (5, "м" | "ом" | "ым") => Some("пятом"),
        (6, "м" | "ом" | "ым") => Some("шестом"),
        (7, "м" | "ом" | "ым") => Some("седьмом"),
        (8, "м" | "ом" | "ым") => Some("восьмом"),
        (9, "м" | "ом" | "ым") => Some("девятом"),
        (10, "м" | "ом" | "ым") => Some("десятом"),

        (1, "ой") => Some("первой"),
        (3, "ей") => Some("третьей"),
        (4, "ой") => Some("четвёртой"),
        (5, "ой") => Some("пятой"),
        (9, "ой") => Some("девятой"),
        (10, "ой") => Some("десятой"),
        _ => None,
    }
}

fn expand_russian_numerals_and_ranges(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len() + 16);
    let mut i = 0;

    while i < chars.len() {
        let prev_is_alnum = i > 0 && chars[i - 1].is_alphanumeric();
        if !prev_is_alnum && chars[i].is_ascii_digit() {
            let num_start = i;
            let mut num_end = i;
            while num_end < chars.len() && chars[num_end].is_ascii_digit() {
                num_end += 1;
            }
            if num_end < chars.len() && matches!(chars[num_end], '-' | '–' | '—') {
                let dash_idx = num_end;
                let after_dash = dash_idx + 1;
                // Случай 1: Числовой диапазон (например "6–7", "12–15", "6-7") -> "6, 7", "12, 15"
                if after_dash < chars.len() && chars[after_dash].is_ascii_digit() {
                    let mut second_end = after_dash;
                    while second_end < chars.len() && chars[second_end].is_ascii_digit() {
                        second_end += 1;
                    }
                    let next_is_alpha = second_end < chars.len() && chars[second_end].is_ascii_alphabetic();
                    if !next_is_alpha {
                        for &c in &chars[num_start..dash_idx] {
                            out.push(c);
                        }
                        out.push_str(", ");
                        i = after_dash;
                        continue;
                    }
                }
                // Случай 2: Буквенное наращение числительного ("1-й", "5-м", "2-го")
                if after_dash < chars.len() && chars[after_dash].is_alphabetic() && !chars[after_dash].is_ascii() {
                    let mut suf_end = after_dash;
                    while suf_end < chars.len() && chars[suf_end].is_alphabetic() {
                        suf_end += 1;
                    }
                    let suf_len = suf_end - after_dash;
                    if suf_len <= 3 {
                        let num_str: String = chars[num_start..dash_idx].iter().collect();
                        let suf_str: String = chars[after_dash..suf_end].iter().collect::<String>().to_lowercase();
                        if let Ok(num_val) = num_str.parse::<u32>() {
                            if let Some(word) = expand_russian_ordinal(num_val, &suf_str) {
                                out.push_str(word);
                                i = suf_end;
                                continue;
                            }
                        }
                    }
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }

    out
}

fn normalize_text_for_gemini_live(raw_text: &str) -> String {
    let stripped = strip_tts_emotion_prefix(raw_text);
    let mut no_emoji = String::with_capacity(stripped.len());
    for c in stripped.chars() {
        let code = c as u32;
        if (code <= 0x08) || code == 0x0B || code == 0x0C || (0x0E..=0x1F).contains(&code) {
            continue;
        }
        if is_emoji_or_decorative_symbol(c) {
            no_emoji.push(' ');
        } else {
            no_emoji.push(c);
        }
    }

    // Заменяем все двоеточия (кроме времени вида 12:30 между цифрами) на запятую с паузой,
    // включая слитные конструкции без пробела ("ключ:значение", "заголовок:")
    let no_emoji_chars: Vec<char> = no_emoji.chars().collect();
    let mut colon_cleaned = String::with_capacity(no_emoji.len() + 8);
    for idx in 0..no_emoji_chars.len() {
        let ch = no_emoji_chars[idx];
        if ch == ':' {
            let prev_digit = idx > 0 && no_emoji_chars[idx - 1].is_ascii_digit();
            let next_digit = idx + 1 < no_emoji_chars.len() && no_emoji_chars[idx + 1].is_ascii_digit();
            if prev_digit && next_digit {
                colon_cleaned.push(':');
            } else {
                colon_cleaned.push_str(", ");
            }
        } else {
            colon_cleaned.push(ch);
        }
    }

    // Заменяем скобки на запятые (чтобы модель не считала текст в скобках вроде "(15 слов)" сценической ремаркой и не пропускала его),
    // а также заменяем спецсимволы (%, ~, +, ×, <, >, кавычки, тире, двоеточия) на читаемые слова и естественные паузы
    let mut s = expand_russian_numerals_and_ranges(&colon_cleaned)
        .replace('(', ", ")
        .replace(')', ", ")
        .replace('[', ", ")
        .replace(']', ", ")
        .replace('<', " ")
        .replace('>', " ")
        .replace('%', " процентов ")
        .replace('~', " примерно ")
        .replace('+', " плюс ")
        .replace('×', " на ")
        .replace(" / ", ", ")
        .replace(['«', '»', '“', '”', '"'], "")
        .replace(": ", ", ")
        .replace("; ", ", ")
        .replace(" — ", ", ")
        .replace(" – ", ", ")
        .replace('—', ", ")
        .replace('–', ", ");

    // Убираем повторяющиеся запятые и пробелы
    while s.contains(" ,") {
        s = s.replace(" ,", ",");
    }
    while s.contains(",,") {
        s = s.replace(",,", ",");
    }
    while s.contains(", ,") {
        s = s.replace(", ,", ",");
    }
    let collapsed: String = s.split_whitespace().collect::<Vec<&str>>().join(" ");
    let mut final_str = collapsed
        .trim_matches(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | ':' | '-' | '–' | '—' | '='))
        .trim()
        .to_string();

    if !final_str.is_empty() && !final_str.ends_with(['.', '!', '?']) {
        final_str.push('.');
    }
    final_str
}

fn resolve_gemini_live_voice(voice: &str) -> String {
    let raw = voice.strip_prefix("gemini:").unwrap_or(voice).trim();
    match raw {
        "Aoede" | "Kore" | "Puck" | "Charon" | "Fenrir" | "Zephyr" | "Leda" | "Orus" => raw.to_string(),
        v if v.contains("Dmitry") || v.contains("dmitri") || v == "filipp" || v == "ermil" => "Charon".to_string(),
        _ => "Aoede".to_string(),
    }
}

fn strip_tts_emotion_prefix(raw_text: &str) -> String {
    let mut trimmed = raw_text.trim().to_string();
    for tag in ["[question]", "[excited]", "[calm]", "[header]", "[list]"] {
        if trimmed.starts_with(tag) {
            trimmed = trimmed[tag.len()..].trim().to_string();
            break;
        }
    }
    trimmed
}

fn normalize_gemini_live_tts_model(model: &str) -> String {
    let trimmed = model.trim().trim_start_matches("models/");
    if trimmed.is_empty() {
        return "gemini-2.5-flash-native-audio-latest".to_string();
    }
    if trimmed.to_lowercase().contains("extended-thinking") {
        return "gemini-3.8-live".to_string();
    }
    trimmed.to_string()
}

fn build_gemini_live_tts_gen_config(full_model: &str, voice: &str) -> serde_json::Value {
    let model_lower = full_model.to_lowercase();
    let mut gen_config = serde_json::json!({
        "responseModalities": ["AUDIO"],
        "speechConfig": {
            "voiceConfig": {
                "prebuiltVoiceConfig": {
                    "voiceName": voice
                }
            }
        }
    });

    if model_lower.contains("gemini-2.5") || model_lower.contains("native-audio") {
        // Для Gemini 2.5 Native Audio thinkingBudget: 0 полностью отключает внутренние рассуждения
        gen_config["thinkingConfig"] = serde_json::json!({
            "thinkingBudget": 0,
            "includeThoughts": false
        });
    } else if model_lower.contains("gemini-3.8-live") {
        // Стандартная gemini-3.8-live нативно без размышлений (в отличие от extended-thinking)
        // и по спецификации Live API не принимает поле thinkingConfig в setup.
    } else {
        // Для Gemini 3 / 3.1 Flash Live используется thinkingLevel: MINIMAL (минимальный уровень без рассуждений)
        gen_config["thinkingConfig"] = serde_json::json!({
            "thinkingLevel": "MINIMAL",
            "includeThoughts": false
        });
    }

    gen_config
}

async fn connect_gemini_live_ws(
    api_key: &str,
    model: &str,
    voice: &str,
    _thinking: &str,
    expressive: bool,
) -> Result<EdgeWsStream, String> {
    let ws_url = format!(
        "wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent?key={}",
        api_key.trim()
    );

    let mut ws = {
        let mut last_conn_err = String::new();
        let mut connected_ws = None;
        for conn_try in 1..=2 {
            match tokio::time::timeout(
                Duration::from_secs(7),
                connect_async_tls_with_config(&ws_url, None, true, None),
            )
            .await
            {
                Ok(Ok((stream, _))) => {
                    connected_ws = Some(stream);
                    break;
                }
                Ok(Err(e)) => {
                    last_conn_err = format!("Ошибка подключения Gemini Live WebSocket: {}", e);
                }
                Err(_) => {
                    last_conn_err = "Таймаут подключения к Gemini Live WebSocket (7s)".to_string();
                }
            }
            if conn_try == 1 {
                tokio::time::sleep(Duration::from_millis(450)).await;
            }
        }
        match connected_ws {
            Some(s) => s,
            None => return Err(last_conn_err),
        }
    };

    let normalized_model = normalize_gemini_live_tts_model(model);
    let full_model = format!("models/{}", normalized_model);
    let gen_config = build_gemini_live_tts_gen_config(&full_model, voice);

    let sys_instruction = if expressive {
        "Ты — профессиональный диктор озвучки (Text-to-Speech). Твоя единственная задача — ДОСЛОВНО, строго ОДИН раз от первого до последнего слова, без сокращений, пропусков, повторов и отсебятины озвучивать голосом весь текст внутри кавычек «...», обязательно дочитывая каждое предложение до самого последнего слова. Даже если фраза звучит как заголовок или незаконченное вступление, прочитай её ровно один раз от начала до конца, НИКОГДА не повторяй слова или фразы дважды, не отвечай на вопросы в тексте и не комментируй его. Читай естественно, с живой дикторской интонацией, четко произнося как русские слова и числа, так и английские термины, и полностью проговаривая окончания каждого слова без проглатывания слогов."
    } else {
        "Ты — профессиональный диктор озвучки (Text-to-Speech). Твоя единственная задача — ДОСЛОВНО, строго ОДИН раз от первого до последнего слова, без сокращений, пропусков, повторов и отсебятины озвучивать голосом весь текст внутри кавычек «...», обязательно дочитывая каждое предложение до самого последнего слова. Даже если фраза звучит как заголовок или незаконченное вступление, прочитай её ровно один раз от начала до конца, НИКОГДА не повторяй слова или фразы дважды, не отвечай на вопросы в тексте и не комментируй его. Читай ровным, спокойным, нейтральным тоном без лишней эмоциональности, полностью проговаривая окончания каждого слова без проглатывания слогов."
    };

    let setup_msg = serde_json::json!({
        "setup": {
            "model": full_model,
            "generationConfig": gen_config,
            "systemInstruction": {
                "parts": [
                    { "text": sys_instruction }
                ]
            }
        }
    });

    tokio::time::timeout(
        Duration::from_millis(4500),
        ws.send(Message::Text(setup_msg.to_string().into())),
    )
    .await
    .map_err(|_| "Таймаут отправки setup в Gemini Live WebSocket".to_string())?
    .map_err(|e| format!("Ошибка отправки setup в Gemini Live WebSocket: {}", e))?;

    // Ожидаем подтверждение setupComplete от сервера
    let deadline = Instant::now() + Duration::from_millis(4800);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("Таймаут ожидания setupComplete от Gemini Live API".to_string());
        }
        match tokio::time::timeout(remaining, ws.next()).await {
            Ok(Some(Ok(Message::Text(t)))) => {
                if t.contains("setupComplete") {
                    break;
                }
                if t.contains("\"error\"") {
                    return Err(format!("Ошибка Gemini Live setup: {}", t));
                }
            }
            Ok(Some(Ok(Message::Binary(b)))) => {
                let s = String::from_utf8_lossy(&b);
                if s.contains("setupComplete") {
                    break;
                }
                if s.contains("\"error\"") {
                    return Err(format!("Ошибка Gemini Live setup: {}", s));
                }
            }
            Ok(Some(Ok(Message::Ping(payload)))) => {
                let _ = ws.send(Message::Pong(payload)).await;
            }
            Ok(Some(Ok(Message::Close(frame)))) => {
                let reason = frame
                    .map(|f| format!("code={}, reason={}", f.code, f.reason))
                    .unwrap_or_else(|| "без причины".to_string());
                return Err(format!("Gemini Live WebSocket закрыт при инициализации ({})", reason));
            }
            Ok(None) => {
                return Err("Gemini Live WebSocket закрыт сервером до setupComplete".to_string());
            }
            Ok(Some(Err(e))) => {
                return Err(format!("Ошибка чтения Gemini Live WebSocket: {}", e));
            }
            Ok(_) => {}
            Err(_) => {
                return Err("Таймаут ожидания setupComplete от Gemini Live API".to_string());
            }
        }
    }

    Ok(ws)
}

fn extract_alnum_words(s: &str) -> Vec<String> {
    s.split(|c: char| !c.is_alphanumeric())
        .map(|w| w.trim().to_lowercase())
        .filter(|w| !w.is_empty())
        .collect()
}

fn validate_gemini_live_turn_completeness(
    clean_text: &str,
    pcm_bytes: &[u8],
) -> Result<(), String> {
    if pcm_bytes.is_empty() {
        return Err("Gemini Live API вернул пустой ответ (0 байт)".to_string());
    }

    // 24 кГц, 16-бит моно = 48000 байт/сек
    let audio_secs = (pcm_bytes.len() as f32) / 48000.0;
    let word_count = extract_alnum_words(clean_text).len();
    let alnum_chars = clean_text.chars().filter(|c| c.is_alphanumeric()).count();

    // Защита от обрыва длинной фразы на середине (при реальном темпе речи ~0.50 сек/слово и ~0.085 сек/символ):
    // комбинированный порог по буквам/цифрам и словам исключает ложные срабатывания на коротких предлогах или однобуквенных токенах,
    // но надёжно отсекает фразы, оборванные на первой трети или половине.
    if word_count >= 10 && alnum_chars >= 50 {
        let min_secs = ((alnum_chars as f32) * 0.044).min((word_count as f32) * 0.27);
        if audio_secs < min_secs {
            return Err(format!(
                "Gemini Live API оборвал озвучку слишком рано ({:.1} сек < {:.1} сек для {} слов)",
                audio_secs, min_secs, word_count
            ));
        }
    }

    Ok(())
}

async fn run_gemini_live_ws_turn(
    app_handle: &tauri::AppHandle,
    mut ws: EdgeWsStream,
    turns_count: usize,
    clean_text: &str,
    stream_id: Option<&str>,
    sentence_index: Option<usize>,
    attempt_num: usize,
) -> Result<(EdgeWsStream, usize, Vec<u8>), String> {
    let prompt_text = if attempt_num <= 1 {
        format!(
            "Озвучь дословно на русском языке строго один раз без пропусков и без повторов фразу в кавычках.\n«{}»",
            clean_text
        )
    } else {
        format!(
            "Прочитай вслух строго один раз без изменений, пропусков и повторов фразу в кавычках.\n«{}»",
            clean_text
        )
    };
    let prompt_msg = serde_json::json!({
        "clientContent": {
            "turns": [
                {
                    "role": "user",
                    "parts": [
                        {
                            "text": prompt_text
                        }
                    ]
                }
            ],
            "turnComplete": true
        }
    });

    tokio::time::timeout(
        Duration::from_millis(4500),
        ws.send(Message::Text(prompt_msg.to_string().into())),
    )
    .await
    .map_err(|_| "Таймаут отправки текста в Gemini Live WebSocket".to_string())?
    .map_err(|e| format!("Ошибка отправки текста в Gemini Live WebSocket: {}", e))?;

    let mut pcm_bytes: Vec<u8> = Vec::with_capacity(128 * 1024);
    let mut pending_stream_pcm: Vec<u8> = Vec::with_capacity(24 * 1024);
    let mut got_first_chunk = false;
    let mut saw_gen_complete = false;
    let mut emitted_first_live_chunk = false;

    loop {
        // На длинных предложениях модель Gemini Live может делать внутреннюю паузу генерации 1.5–2.8 сек между порциями PCM,
        // поэтому межчанковый таймаут держим 5500 мс и НИКОГДА не выходим по таймауту без флага generationComplete/turnComplete.
        let wait_dur = if !got_first_chunk {
            Duration::from_millis(6500)
        } else if saw_gen_complete {
            Duration::from_millis(50)
        } else {
            Duration::from_millis(5500)
        };

        match tokio::time::timeout(wait_dur, ws.next()).await {
            Ok(Some(Ok(msg))) => {
                let raw_json_opt: Option<String> = match msg {
                    Message::Text(t) => Some(t.to_string()),
                    Message::Binary(b) => Some(String::from_utf8_lossy(&b).into_owned()),
                    Message::Ping(payload) => {
                        let _ = ws.send(Message::Pong(payload)).await;
                        None
                    }
                    Message::Close(frame) => {
                        if saw_gen_complete && !pcm_bytes.is_empty() {
                            break;
                        }
                        let reason = frame
                            .map(|f| format!("code={}, reason={}", f.code, f.reason))
                            .unwrap_or_else(|| "closed".to_string());
                        return Err(format!("Gemini Live WebSocket закрыт до завершения ({})", reason));
                    }
                    _ => None,
                };

                if let Some(raw_json) = raw_json_opt {
                    if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&raw_json) {
                        if let Some(err_obj) = parsed.get("error") {
                            return Err(format!("Ошибка Gemini Live API: {}", err_obj));
                        }
                        if let Some(sc) = parsed.get("serverContent") {
                            if let Some(parts) = sc
                                .get("modelTurn")
                                .and_then(|mt| mt.get("parts"))
                                .and_then(|p| p.as_array())
                            {
                                for part in parts {
                                    if let Some(b64) = part
                                        .get("inlineData")
                                        .and_then(|id| id.get("data"))
                                        .and_then(|d| d.as_str())
                                    {
                                        if let Ok(decoded) = STANDARD.decode(b64) {
                                            if !decoded.is_empty() {
                                                got_first_chunk = true;
                                                pcm_bytes.extend_from_slice(&decoded);
                                                if stream_id.is_some() && sentence_index.is_some() {
                                                    pending_stream_pcm.extend_from_slice(&decoded);
                                                    // Отправляем live-чанки каждые ~0.22 сек (10560 байт 24kHz 16-bit PCM)
                                                    if pending_stream_pcm.len() >= 10560 {
                                                        let send_len = pending_stream_pcm.len() & !1;
                                                        if send_len > 0 {
                                                            let is_first = !emitted_first_live_chunk;
                                                            emitted_first_live_chunk = true;
                                                            let _ = app_handle.emit(
                                                                "gemini-live-audio-chunk",
                                                                serde_json::json!({
                                                                    "streamId": stream_id.unwrap_or_default(),
                                                                    "sentenceIndex": sentence_index.unwrap_or(0),
                                                                    "pcmBase64": STANDARD.encode(&pending_stream_pcm[..send_len]),
                                                                    "isFirstChunk": is_first,
                                                                    "isDone": false
                                                                }),
                                                            );
                                                            pending_stream_pcm.drain(..send_len);
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            let is_gen_complete = sc.get("generationComplete").and_then(|gc| gc.as_bool()) == Some(true);
                            let is_turn_complete = sc.get("turnComplete").and_then(|tc| tc.as_bool()) == Some(true);
                            if is_gen_complete {
                                saw_gen_complete = true;
                            }
                            if is_turn_complete && !pcm_bytes.is_empty() {
                                break;
                            }
                            if is_turn_complete && pcm_bytes.is_empty() {
                                return Err("Gemini Live API вернул пустой ответ (0 байт)".to_string());
                            }
                        }
                    }
                }
            }
            Ok(None) => {
                if saw_gen_complete && !pcm_bytes.is_empty() {
                    break;
                }
                return Err("Gemini Live WebSocket закрыт сервером во время генерации".to_string());
            }
            Ok(Some(Err(e))) => {
                if saw_gen_complete && !pcm_bytes.is_empty() {
                    break;
                }
                return Err(format!("Ошибка потока Gemini Live WebSocket: {}", e));
            }
            Err(_) => {
                if saw_gen_complete && !pcm_bytes.is_empty() {
                    break;
                }
                return Err(format!(
                    "Таймаут ожидания аудио от Gemini Live API ({} мс, получено {} байт до обрыва)",
                    wait_dur.as_millis(),
                    pcm_bytes.len()
                ));
            }
        }
    }

    // Проверяем, что модель не оборвала длинную фразу в самом начале
    validate_gemini_live_turn_completeness(clean_text, &pcm_bytes)?;

    if !pcm_bytes.is_empty() {
        if let (Some(sid), Some(sidx)) = (stream_id, sentence_index) {
            let send_len = pending_stream_pcm.len() & !1;
            let final_b64 = if send_len > 0 {
                STANDARD.encode(&pending_stream_pcm[..send_len])
            } else {
                String::new()
            };
            let is_first = !emitted_first_live_chunk;
            let _ = app_handle.emit(
                "gemini-live-audio-chunk",
                serde_json::json!({
                    "streamId": sid,
                    "sentenceIndex": sidx,
                    "pcmBase64": final_b64,
                    "isFirstChunk": is_first,
                    "isDone": true
                }),
            );
            pending_stream_pcm.clear();
        }
    }

    Ok((ws, turns_count + 1, pcm_bytes))
}

async fn speak_gemini_live_tts(
    app_handle: &tauri::AppHandle,
    config: &AppConfig,
    text: &str,
    voice: &str,
    expressive: bool,
    stream_id: Option<&str>,
    sentence_index: Option<usize>,
) -> Result<String, String> {
    let clean_text = normalize_text_for_gemini_live(text);
    if clean_text.is_empty() {
        return Err("Пустой текст для озвучки".to_string());
    }

    let keys: Vec<String> = config
        .api_key
        .split(|c: char| c == ',' || c == ';' || c.is_whitespace())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();

    if keys.is_empty() {
        return Err("Gemini API Key не указан в настройках".to_string());
    }

    let model = normalize_gemini_live_tts_model(&config.tts_gemini_model);
    let thinking = "off".to_string();
    let gemini_voice = resolve_gemini_live_voice(voice);

    let _permit = GEMINI_TTS_SEMAPHORE.acquire().await.map_err(|e| e.to_string())?;

    let mut last_err = String::new();
    for (_key_idx, active_key) in keys.iter().enumerate() {
        let mut prev_was_reused = false;
        for attempt_num in 1..=2 {
            if attempt_num > 1 {
                let backoff_ms = if prev_was_reused { 120 } else { 450 };
                tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
            }
            let existing_session = if attempt_num == 1 {
                let mut slot_guard = GEMINI_LIVE_WS_SLOT.lock().await;
                if let Some(sess) = slot_guard.take() {
                    if sess.api_key == *active_key
                        && sess.model == model
                        && sess.voice == gemini_voice
                        && sess.thinking == thinking
                        && sess.expressive == expressive
                        && sess.last_used.elapsed() < Duration::from_secs(45)
                    {
                        Some(sess)
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            };

            let (ws_stream, turns_count, was_reused) = match existing_session {
                Some(sess) => (sess.ws, sess.turns_count, true),
                None => match connect_gemini_live_ws(active_key, &model, &gemini_voice, &thinking, expressive).await {
                    Ok(ws) => (ws, 0, false),
                    Err(e) => {
                        last_err = e;
                        continue;
                    }
                },
            };

            if attempt_num == 1 {
                prev_was_reused = was_reused;
                // Заранее в фоне открываем резервный WebSocket-сокет для следующей фразы с безопасной задержкой
                // (320 мс при переиспользовании / 750 мс после холодного подключения) и без цикла повторов,
                // чтобы исключить параллельный шторм TLS-рукопожатий (unexpected EOF during handshake).
                let bg_key = active_key.clone();
                let bg_model = model.clone();
                let bg_voice = gemini_voice.clone();
                let bg_thinking = thinking.clone();
                let delay_ms = if was_reused { 320 } else { 750 };
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    {
                        let guard = GEMINI_LIVE_WS_SLOT.lock().await;
                        if guard.is_some() {
                            return;
                        }
                    }
                    if let Ok(standby_ws) = connect_gemini_live_ws(&bg_key, &bg_model, &bg_voice, &bg_thinking, expressive).await {
                        let mut guard = GEMINI_LIVE_WS_SLOT.lock().await;
                        if guard.is_none() {
                            *guard = Some(PersistentGeminiLiveWs {
                                ws: standby_ws,
                                api_key: bg_key,
                                model: bg_model,
                                voice: bg_voice,
                                thinking: bg_thinking,
                                expressive,
                                last_used: Instant::now(),
                                turns_count: 0,
                            });
                        }
                    }
                });
            }

            match run_gemini_live_ws_turn(
                app_handle,
                ws_stream,
                turns_count,
                &clean_text,
                stream_id,
                sentence_index,
                attempt_num,
            )
            .await
            {
                Ok((mut ws_back, _new_turns, pcm)) if !pcm.is_empty() => {
                    tokio::spawn(async move {
                        let _ = ws_back.close(None).await;
                    });
                    let wav_bytes = pcm_24k_mono_to_wav(&pcm);
                    return Ok(STANDARD.encode(&wav_bytes));
                }
                Ok(_) => {
                    last_err = "Gemini Live API вернул пустой аудио-поток".to_string();
                }
                Err(e) => {
                    last_err = e;
                }
            }
        }
    }

    log_tts_error(&clean_text, &last_err);
    Err(last_err)
}

fn maybe_prewarm_gemini_live_ws(config: &AppConfig) {
    if config.tts_engine != "gemini" && !config.tts_voice.starts_with("gemini:") {
        return;
    }
    let first_key = config
        .api_key
        .split(|c: char| c == ',' || c == ';' || c.is_whitespace())
        .map(|s| s.trim().to_string())
        .find(|s| !s.is_empty());
    let Some(active_key) = first_key else {
        return;
    };
    let model = normalize_gemini_live_tts_model(&config.tts_gemini_model);
    let thinking = "off".to_string();
    let voice = resolve_gemini_live_voice(&config.tts_voice);
    let expressive = config.tts_expressive_intonation;

    tauri::async_runtime::spawn(async move {
        {
            let guard = GEMINI_LIVE_WS_SLOT.lock().await;
            if let Some(sess) = guard.as_ref() {
                if sess.api_key == active_key
                    && sess.model == model
                    && sess.voice == voice
                    && sess.thinking == thinking
                    && sess.expressive == expressive
                    && sess.last_used.elapsed() < Duration::from_secs(40)
                {
                    return;
                }
            }
        }
        if let Ok(ws) = connect_gemini_live_ws(&active_key, &model, &voice, &thinking, expressive).await {
            let mut guard = GEMINI_LIVE_WS_SLOT.lock().await;
            *guard = Some(PersistentGeminiLiveWs {
                ws,
                api_key: active_key,
                model,
                voice,
                thinking,
                expressive,
                last_used: Instant::now(),
                turns_count: 0,
            });
        }
    });
}

fn build_expressive_ssml_params(raw_text: &str, base_rate: f32, expressive: bool) -> (String, String, String) {
    let mut trimmed = raw_text.trim().to_string();
    let mut tag_mode: Option<&str> = None;

    for (tag, mode) in [
        ("[question]", "question"),
        ("[excited]", "excited"),
        ("[calm]", "calm"),
        ("[header]", "header"),
        ("[pause]", "calm"),
    ] {
        if trimmed.contains(tag) {
            if tag_mode.is_none() {
                tag_mode = Some(mode);
            }
            trimmed = trimmed.replace(tag, "");
        }
    }
    let trimmed = trimmed.trim();

    if tag_mode.is_none() && expressive {
        if trimmed.ends_with('?') {
            tag_mode = Some("question");
        } else if trimmed.ends_with('!') {
            tag_mode = Some("excited");
        }
    }

    let base_pct = ((base_rate - 1.0) * 100.0).round() as i32;

    let (rate_delta, pitch_str) = if !expressive {
        (0, "+0Hz")
    } else {
        match tag_mode {
            Some("question") => (2, "+4Hz"),
            Some("excited") => (2, "+3Hz"),
            Some("header") => (-2, "-2Hz"),
            Some("calm") => (-2, "-2Hz"),
            // Для обычных повествовательных предложений всегда используем +0Hz,
            // чтобы сервер Microsoft Edge TTS не включал медленный DSP-модуль сдвига тона (+3..4 сек задержки).
            _ => (0, "+0Hz"),
        }
    };

    let final_rate_pct = (base_pct + rate_delta).clamp(-50, 100);
    let rate_str = if final_rate_pct >= 0 {
        format!("+{}%", final_rate_pct)
    } else {
        format!("{}%", final_rate_pct)
    };

    let sanitized: String = trimmed
        .chars()
        .filter_map(|c| {
            let code = c as u32;
            if (code <= 0x08) || code == 0x0B || code == 0x0C || (0x0E..=0x1F).contains(&code) {
                None
            } else if is_emoji_or_decorative_symbol(c) {
                Some(' ')
            } else {
                Some(c)
            }
        })
        .collect();

    // Очищаем одиночный знак вопроса перед закрывающей скобкой или запятой внутри предложения
    let mut cleaned_punct = expand_russian_numerals_and_ranges(&sanitized)
        .replace(" ?),", "),")
        .replace("?),", "),")
        .replace(" ?)", ")")
        .replace("?)", ")")
        .replace(" ?]", "]")
        .replace("?]", "]")
        .replace(" ?,", ",");

    // Заменяем символ % на слово "процентов", а внутренние двоеточия, точки с запятой и длинные тире на запятую,
    // и технические символы (<, >, _) внутри SSML — на пробелы, чтобы сервер Microsoft Edge TTS
    // синтезировал программный код, теги (<img onerror=alert...>, <PERSON_1>) и проценты (80%) за один быстрый проход
    // без зависаний G2P-транскриптора и без пропуска токенов. (Оригинальный текст в окне плеера не меняется!)
    cleaned_punct = cleaned_punct
        .replace('%', " процентов ")
        .replace('~', " примерно ")
        .replace('+', " плюс ")
        .replace('×', " на ")
        .replace(" / ", ", ")
        .replace('/', " ")
        .replace('#', " номер ")
        .replace('<', " ")
        .replace('>', " ")
        .replace('_', " ")
        .replace('=', " = ")
        .replace(": ", ", ")
        .replace("; ", ", ")
        .replace(" — ", ", ")
        .replace(" – ", ", ")
        .replace("—", ", ")
        .replace("–", ", ")
        .replace('«', "")
        .replace('»', "")
        .replace('“', "")
        .replace('”', "");

    // Убираем буквенные наращения после числительных ("5-м" -> "5", "6-м" -> "6", "1-го" -> "1"),
    // дефисы в технических токенах ("SQL-инъекций" -> "SQL инъекций", "gemini-3.5-flash" -> "gemini 3.5 flash")
    // и точки внутри расширений файлов ("router.py" -> "router py"), которые вызывают зависание G2P
    let mut norm_num = String::with_capacity(cleaned_punct.len());
    let chars: Vec<char> = cleaned_punct.chars().collect();
    let mut idx = 0;
    while idx < chars.len() {
        if idx > 0
            && chars[idx - 1].is_ascii_digit()
            && (chars[idx] == '-' || chars[idx] == '–' || chars[idx] == '—')
            && idx + 1 < chars.len()
            && chars[idx + 1].is_alphabetic()
        {
            let mut end_alpha = idx + 1;
            while end_alpha < chars.len() && chars[end_alpha].is_alphabetic() {
                end_alpha += 1;
            }
            if end_alpha - (idx + 1) <= 3 && !chars[idx + 1].is_ascii() {
                idx = end_alpha;
                continue;
            }
        }
        if idx > 0
            && (chars[idx] == '-' || chars[idx] == '–' || chars[idx] == '—')
            && idx + 1 < chars.len()
            && (chars[idx - 1].is_ascii_alphanumeric() || chars[idx + 1].is_ascii_alphanumeric())
            && (chars[idx - 1].is_alphabetic() || chars[idx + 1].is_alphabetic())
        {
            norm_num.push(' ');
            idx += 1;
            continue;
        }
        if idx > 0
            && chars[idx] == '.'
            && idx + 1 < chars.len()
            && chars[idx - 1].is_ascii_alphabetic()
            && chars[idx + 1].is_ascii_alphabetic()
        {
            norm_num.push(' ');
            idx += 1;
            continue;
        }
        norm_num.push(chars[idx]);
        idx += 1;
    }
    cleaned_punct = norm_num;

    // Если выразительная интонация отключена в настройках — убираем вопросительные и восклицательные
    // акценты, чтобы диктор читал текст максимально ровно и нейтрально.
    if !expressive {
        cleaned_punct = cleaned_punct.replace('!', ".").replace('?', ".");
    }

    // Убираем возможные внутренние точки внутри одного чанка (кроме финального знака препинания),
    // чтобы исключить двойной холодный старт нейросети внутри одного SSML-запроса.
    let trimmed_punct = cleaned_punct.trim().to_string();
    let normalized_single_pass = if trimmed_punct.len() > 2 {
        let last_ch = trimmed_punct.chars().last().unwrap_or('.');
        let body = if matches!(last_ch, '.' | '!' | '?') {
            &trimmed_punct[..trimmed_punct.len() - last_ch.len_utf8()]
        } else {
            &trimmed_punct[..]
        };
        let clean_body = body.replace(". ", ", ").replace("! ", ", ").replace("? ", ", ");
        if matches!(last_ch, '.' | '!' | '?') {
            format!("{}{}", clean_body, last_ch)
        } else {
            format!("{}.", clean_body)
        }
    } else {
        trimmed_punct
    };

    let escaped = normalized_single_pass
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");

    (escaped, rate_str, pitch_str.to_string())
}

fn resolve_effective_edge_voice(requested_voice: &str, use_alt_voice: bool) -> (String, String) {
    let voice_lang: String = requested_voice.split('-').take(2).collect::<Vec<&str>>().join("-");
    let xml_lang = if voice_lang.len() >= 5 {
        voice_lang
    } else {
        "ru-RU".to_string()
    };

    // Всегда используем чистый русский голос (ru-RU) без подмены на иностранные голоса (de-DE / fr-FR).
    // Если кластер ru-RU-DmitryNeural сбрасывает соединения по 3-секундному таймауту прокси Microsoft,
    // мгновенно переключаемся на стабильный кластер ru-RU-SvetlanaNeural на 15 минут без потери 10 секунд на холостые повторы.
    let now_ms = chrono::Utc::now().timestamp_millis();
    let dmitry_in_cooldown = now_ms < DMITRY_FALLBACK_UNTIL_MS.load(Ordering::Relaxed);
    if requested_voice == "ru-RU-DmitryNeural" && (use_alt_voice || dmitry_in_cooldown) {
        return ("ru-RU-SvetlanaNeural".to_string(), "ru-RU".to_string());
    }

    (requested_voice.to_string(), xml_lang)
}

#[tauri::command]
async fn speak_edge_tts(
    app_handle: tauri::AppHandle,
    text: String,
    voice: String,
    rate: f32,
    stream_id: Option<String>,
    sentence_index: Option<usize>,
) -> Result<String, String> {
    let config = load_config_internal(&app_handle).unwrap_or_else(|_| AppConfig::default());
    let expressive = config.tts_expressive_intonation;

    if config.tts_engine == "local" {
        return speak_local_tts(&app_handle, text, voice, rate).await;
    }
    if config.tts_engine == "gemini" || voice.starts_with("gemini:") {
        return speak_gemini_live_tts(
            &app_handle,
            &config,
            &text,
            &voice,
            expressive,
            stream_id.as_deref(),
            sentence_index,
        )
        .await;
    }
    if config.tts_engine == "yandex" && !config.yandex_api_key.trim().is_empty() {
        if let Ok(res) = speak_yandex_tts(&config.yandex_api_key, &text, &voice, rate).await {
            return Ok(res);
        }
    }

    // Строго последовательная обработка (Semaphore = 1) через единое постоянное WebSocket-соединение
    // (PersistentEdgeWs, без пересоздания сокета на каждое предложение!) с расширенным порогом ожидания
    // первого чанка (12.5 с), чтобы сервер Microsoft не обрывался на длинных холодных фразах.
    let _permit = EDGE_TTS_SEMAPHORE.acquire().await.map_err(|e| e.to_string())?;
    let mut slot_guard = EDGE_WS_SLOT_0.lock().await;

    let now_ms = chrono::Utc::now().timestamp_millis();
    let prev_ms = slot_guard.last_finished_ms;
    if prev_ms > 0 && now_ms > prev_ms && (now_ms - prev_ms) < 160 {
        tokio::time::sleep(Duration::from_millis((160 - (now_ms - prev_ms)) as u64)).await;
    }

    let mut last_err = String::new();
    for attempt in 1..=3 {
        let force_reconnect = attempt > 1;
        // ВАЖНО: На попытках 1 и 2 сохраняем идентичный SSML (expressive), чтобы при сбросе 1-й попытки
        // повторный запрос мгновенно забрал уже сгенерированное аудио из серверного кэша Microsoft!
        let use_expressive = if attempt <= 2 { expressive } else { false };
        let use_alt_voice = attempt >= 2;
        let first_chunk_timeout_ms = match attempt {
            1 => 12500,
            2 => 13000,
            _ => 13500,
        };
        match speak_edge_tts_internal(
            &mut slot_guard.session,
            text.clone(),
            voice.clone(),
            rate,
            force_reconnect,
            use_expressive,
            use_alt_voice,
            first_chunk_timeout_ms,
        )
        .await
        {
            Ok(b64) => {
                if attempt > 1 {
                    println!(
                        "SincPro TTS Auto-Heal: Озвучка успешно выполнена с попытки {}!",
                        attempt
                    );
                }
                slot_guard.last_finished_ms = chrono::Utc::now().timestamp_millis();
                return Ok(b64);
            }
            Err(err) => {
                last_err = err.clone();
                if voice == "ru-RU-DmitryNeural" {
                    let until_ms = chrono::Utc::now().timestamp_millis() + 900_000;
                    DMITRY_FALLBACK_UNTIL_MS.store(until_ms, Ordering::Relaxed);
                }
                println!(
                    "SincPro TTS Auto-Heal: Попытка {}/3 не удалась ({}), переподключение...",
                    attempt, err
                );
                let is_auth_err = err.contains("403") || err.contains("401") || err.contains("400");
                if is_auth_err || attempt == 2 {
                    let _ = get_clock_skew(true).await;
                    if is_auth_err {
                        refresh_edge_drm_constants().await;
                    }
                }
                if attempt < 3 {
                    tokio::time::sleep(Duration::from_millis(80)).await;
                }
            }
        }
    }

    log_tts_error(&text, &last_err);
    if !config.yandex_api_key.trim().is_empty() {
        if let Ok(ya_b64) = speak_yandex_tts(&config.yandex_api_key, &text, &voice, rate).await {
            println!("SincPro TTS Auto-Heal: Использован резервный канал Yandex SpeechKit");
            slot_guard.last_finished_ms = chrono::Utc::now().timestamp_millis();
            return Ok(ya_b64);
        }
    }
    if let Ok(local_b64) = speak_local_tts(&app_handle, text.clone(), voice.clone(), rate).await {
        println!("SincPro TTS Auto-Heal: Использован локальный резервный движок Piper");
        slot_guard.last_finished_ms = chrono::Utc::now().timestamp_millis();
        return Ok(local_b64);
    }

    slot_guard.last_finished_ms = chrono::Utc::now().timestamp_millis();
    Err(last_err)
}

async fn connect_edge_ws_session(force_skew: bool) -> Result<EdgeWsStream, String> {
    let skew = get_clock_skew(force_skew).await;
    let gec = generate_sec_ms_gec(skew);
    let gec_version = EDGE_GEC_VERSION.lock().unwrap().clone();
    let chromium_full = EDGE_CHROMIUM_VERSION.lock().unwrap().clone();
    let chromium_major = chromium_full.split('.').next().unwrap_or("143").to_string();

    let conn_id = Uuid::new_v4().to_string().replace("-", "").to_uppercase();
    let url = format!(
        "{}&ConnectionId={}&Sec-MS-GEC={}&Sec-MS-GEC-Version={}",
        EDGE_TTS_ENDPOINT, conn_id, gec, gec_version
    );

    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut request = url.into_client_request().map_err(|e| format!("WebSocket request config failed: {}", e))?;

    let ua = format!(
        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{major}.0.0.0 Safari/537.36 Edg/{major}.0.0.0",
        major = chromium_major
    );
    let headers = request.headers_mut();
    headers.insert("Origin", "chrome-extension://jdiccldimpdaibmpdkjnbmckianbfold".parse().unwrap());
    headers.insert("User-Agent", ua.parse().unwrap());
    headers.insert("Accept-Encoding", "gzip, deflate, br, zstd".parse().unwrap());
    headers.insert("Accept-Language", "ru-RU,ru;q=0.9,en-US;q=0.8,en;q=0.7".parse().unwrap());
    headers.insert("Pragma", "no-cache".parse().unwrap());
    headers.insert("Cache-Control", "no-cache".parse().unwrap());

    let muid = Uuid::new_v4().to_string().replace("-", "").to_uppercase();
    headers.insert("Cookie", format!("muid={};", muid).parse().unwrap());

    let adjusted_now = chrono::Utc::now() + chrono::Duration::seconds(skew);
    let ts_str = adjusted_now.format("%Y-%m-%dT%H:%M:%S.000Z").to_string();

    let (mut ws, _) = tokio::time::timeout(
        Duration::from_secs(5),
        connect_async_tls_with_config(request, None, false, None),
    )
    .await
    .map_err(|_| "Timeout connecting to Edge TTS WebSocket (5s)".to_string())?
    .map_err(|e| format!("WebSocket connect failed: {}", e))?;

    // Отправляем Path:speech.config ТОЛЬКО ОДИН РАЗ при открытии нового WebSocket-соединения!
    let config_msg = format!(
        "X-Timestamp:{ts}\r\nContent-Type:application/json; charset=utf-8\r\nPath:speech.config\r\n\r\n\
         {{\"context\":{{\"synthesis\":{{\"audio\":{{\"metadataoptions\":{{\"sentenceBoundaryEnabled\":\"true\",\
         \"wordBoundaryEnabled\":\"false\"}},\"outputFormat\":\"audio-24khz-48kbitrate-mono-mp3\"}}}}}}}}\r\n",
        ts = ts_str
    );
    ws.send(Message::Text(config_msg.into()))
        .await
        .map_err(|e| format!("Send config failed: {}", e))?;

    Ok(ws)
}

async fn run_edge_ws_turn(
    mut ws: EdgeWsStream,
    turns_count: usize,
    ssml_msg: &str,
    first_chunk_timeout_ms: u64,
) -> Result<(EdgeWsStream, usize, Vec<u8>), String> {
    if let Err(e) = ws.send(Message::Text(ssml_msg.to_string().into())).await {
        return Err(format!("Send SSML failed: {}", e));
    }

    let mut audio_bytes: Vec<u8> = Vec::new();
    let separator = b"Path:audio\r\n";

    loop {
        let wait_dur = if audio_bytes.is_empty() {
            Duration::from_millis(first_chunk_timeout_ms)
        } else {
            Duration::from_millis(5000)
        };

        match tokio::time::timeout(wait_dur, ws.next()).await {
            Ok(Some(Ok(Message::Binary(data)))) => {
                if let Some(pos) = data.windows(separator.len()).position(|w| w == separator) {
                    let audio_start = pos + separator.len();
                    if audio_start < data.len() {
                        audio_bytes.extend_from_slice(&data[audio_start..]);
                    }
                }
            }
            Ok(Some(Ok(Message::Text(t)))) => {
                if t.contains("Path:turn.end") {
                    break;
                }
            }
            Ok(Some(Ok(Message::Ping(payload)))) => {
                let _ = ws.send(Message::Pong(payload)).await;
            }
            Ok(Some(Ok(Message::Close(_)))) | Ok(None) => {
                // ВАЖНО: Никогда не возвращаем обрезанный (partial) аудиопоток до получения Path:turn.end!
                return Err("WebSocket closed by server before Path:turn.end".to_string());
            }
            Ok(Some(Err(e))) => {
                return Err(format!("WebSocket error: {}", e));
            }
            Ok(_) => {}
            Err(_) => {
                return Err(format!(
                    "Timeout waiting for Edge TTS audio stream ({}ms)",
                    wait_dur.as_millis()
                ));
            }
        }
    }

    Ok((ws, turns_count + 1, audio_bytes))
}

async fn speak_edge_tts_internal(
    slot_session: &mut Option<PersistentEdgeWs>,
    text: String,
    voice: String,
    rate: f32,
    force_reconnect: bool,
    expressive: bool,
    use_alt_voice: bool,
    first_chunk_timeout_ms: u64,
) -> Result<String, String> {
    let (ssml_text, rate_str, pitch_str) = build_expressive_ssml_params(&text, rate, expressive);
    if ssml_text.trim().is_empty() {
        return Err("Пустой текст для озвучки".into());
    }

    let skew = get_clock_skew(false).await;
    let adjusted_now = chrono::Utc::now() + chrono::Duration::seconds(skew);
    let ts_str = adjusted_now.format("%Y-%m-%dT%H:%M:%S.000Z").to_string();

    let (effective_voice, xml_lang) = resolve_effective_edge_voice(&voice, use_alt_voice);
    let max_turns_per_socket: usize = 40;

    let request_id = Uuid::new_v4().to_string().replace("-", "").to_uppercase();
    let prosody_open = format!(
        "<prosody pitch='{pitch}' rate='{rate}' volume='+0%'>",
        pitch = pitch_str,
        rate = rate_str
    );
    let ssml_msg = format!(
        "X-RequestId:{req}\r\nContent-Type:application/ssml+xml\r\n\
         X-Timestamp:{ts}\r\nPath:ssml\r\n\r\n\
         <speak version='1.0' xmlns='http://www.w3.org/2001/10/synthesis' xml:lang='{lang}'>\
         <voice name='{voice}'>{prosody_open}{text}</prosody></voice></speak>",
        req = request_id,
        ts = ts_str,
        lang = xml_lang,
        voice = effective_voice,
        prosody_open = prosody_open,
        text = ssml_text,
    );

    // Используем уже открытую постоянную WebSocket-сессию (не создаём новое соединение на каждое предложение!),
    // если она активна (< 30 сек простоя и < 40 запросов подряд)
    let existing_session = if force_reconnect {
        *slot_session = None;
        None
    } else if let Some(sess) = slot_session.take() {
        if sess.turns_count < max_turns_per_socket && sess.last_used.elapsed() < Duration::from_secs(30) {
            Some(sess)
        } else {
            None
        }
    } else {
        None
    };

    let (ws_stream, turns_count, was_reused) = match existing_session {
        Some(sess) => (sess.ws, sess.turns_count, true),
        None => {
            let fresh_ws = connect_edge_ws_session(force_reconnect).await?;
            (fresh_ws, 0, false)
        }
    };

    let mut audio_bytes = match run_edge_ws_turn(ws_stream, turns_count, &ssml_msg, first_chunk_timeout_ms).await {
        Ok((ws_back, new_turns, bytes)) if !bytes.is_empty() => {
            if new_turns < max_turns_per_socket {
                *slot_session = Some(PersistentEdgeWs {
                    ws: ws_back,
                    last_used: Instant::now(),
                    turns_count: new_turns,
                });
            }
            bytes
        }
        Ok(_) | Err(_) if was_reused => {
            // Если постоянный сокет был закрыт сервером во время паузы — мгновенно (через 60 мс)
            // переподключаемся и выполняем запрос на новой постоянной сессии без потери попытки
            tokio::time::sleep(Duration::from_millis(60)).await;
            let fresh_ws = connect_edge_ws_session(false).await?;
            let fresh_req_id = Uuid::new_v4().to_string().replace("-", "").to_uppercase();
            let fresh_ssml = ssml_msg.replacen(&request_id, &fresh_req_id, 1);
            let (ws_back, new_turns, bytes) =
                run_edge_ws_turn(fresh_ws, 0, &fresh_ssml, first_chunk_timeout_ms).await?;
            if bytes.is_empty() {
                return Err("Edge TTS вернул пустой аудио-ответ".into());
            }
            if new_turns < max_turns_per_socket {
                *slot_session = Some(PersistentEdgeWs {
                    ws: ws_back,
                    last_used: Instant::now(),
                    turns_count: new_turns,
                });
            }
            bytes
        }
        Ok(_) => return Err("Edge TTS вернул пустой аудио-ответ".into()),
        Err(err_msg) => return Err(err_msg),
    };

    // Дополняем MP3-поток (audio-24khz-48kbitrate-mono-mp3) 12 самодостаточными фреймами тишины (288 мс = 12 * 144 байт),
    // чтобы при ускорении 1.5x–2.0x тайм-стретчер WSOLA в браузере и WebAudio-компрессор никогда не «съедали» окончание последнего слова.
    let mut silent_mp3_frame = [0u8; 144];
    silent_mp3_frame[0] = 0xFF;
    silent_mp3_frame[1] = 0xF3;
    silent_mp3_frame[2] = 0x64;
    silent_mp3_frame[3] = 0xC4;
    for _ in 0..12 {
        audio_bytes.extend_from_slice(&silent_mp3_frame);
    }

    Ok(STANDARD.encode(&audio_bytes))
}

static APP_HANDLE: Mutex<Option<tauri::AppHandle>> = Mutex::new(None);
static MINIMIZED_STARTUP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static OCR_WINDOW_VISIBLE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static CANCEL_REQUEST: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static MODEL_LOCKS: std::sync::LazyLock<Mutex<HashMap<String, Instant>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));
static MODEL_TIMECODE_PENALTY: std::sync::LazyLock<Mutex<HashMap<String, Instant>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));
static MODEL_REQUEST_LOGS: std::sync::LazyLock<Mutex<HashMap<String, Vec<i64>>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));
static LAST_WORKING_MODEL: Mutex<Option<String>> = Mutex::new(None);

const NO_TIMESTAMPS_AUDIO_RULE: &str = "КАТЕГОРИЧЕСКИ ЗАПРЕЩЕНО вставлять любые таймкоды, временные метки и разметку субтитров (вида 00:00:03,800 --> 00:00:05,280, [00:05], (01:23), 00:03.500, WEBVTT, номера реплик SRT или метки спикеров вроде Speaker 1). Выводи только сплошной живой текст речи.";

pub(crate) fn record_model_timecode_pollution(model: &str) {
    let m = model.trim();
    if m.is_empty() {
        return;
    }
    if let Ok(mut map) = MODEL_TIMECODE_PENALTY.lock() {
        // Мягкое понижение приоритета модели на 15 минут (не блокируем полностью, чтобы оставался фолбек)
        map.insert(m.to_string(), Instant::now() + Duration::from_secs(900));
    }
    if let Ok(mut last_model_lock) = LAST_WORKING_MODEL.lock() {
        if last_model_lock.as_deref() == Some(m) {
            *last_model_lock = None;
        }
    }
}

pub(crate) fn extract_gemini_model_from_label(label: &str) -> Option<String> {
    static RE_MODEL: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)\b(gemini-[a-z0-9.\-]+)\b").unwrap()
    });
    RE_MODEL
        .captures(label)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_lowercase())
}

pub(crate) fn has_stt_timestamp_pollution(text: &str) -> bool {
    static RE_SRT_ARROW: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"\d{1,2}:\d{2}(?::\d{2})?(?:[.,]\d{1,3})?\s*-->\s*\d{1,2}:\d{2}(?::\d{2})?(?:[.,]\d{1,3})?",
        )
        .unwrap()
    });
    static RE_MILLIS_TC: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"\b\d{1,2}:\d{2}(?::\d{2})?[.,]\d{2,3}\b").unwrap()
    });
    static RE_BRACKET_TC: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"[\[\(]\s*\d{1,2}:\d{2}(?::\d{2})?(?:[.,]\d{1,3})?(?:\s*(?:[-–—]+|-->)\s*\d{1,2}:\d{2}(?::\d{2})?(?:[.,]\d{1,3})?)?\s*[\]\)]",
        )
        .unwrap()
    });
    static RE_LINE_START_BRACKET_TC: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| {
            regex::Regex::new(
                r"(?m)^\s*[\[\(]\s*\d{1,2}:\d{2}(?::\d{2})?(?:[.,]\d{1,3})?(?:\s*(?:[-–—]+|-->)\s*\d{1,2}:\d{2}(?::\d{2})?(?:[.,]\d{1,3})?)?\s*[\]\)]",
            )
            .unwrap()
        });
    static RE_LINE_START_BARE_TC: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| {
            regex::Regex::new(r"(?m)^\s*\d{1,2}:\d{2}(?::\d{2})?\s+\S").unwrap()
        });

    let trimmed = text.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.starts_with("WEBVTT") {
        return true;
    }
    if RE_SRT_ARROW.is_match(trimmed) || RE_MILLIS_TC.is_match(trimmed) {
        return true;
    }
    if RE_LINE_START_BRACKET_TC.is_match(trimmed) {
        return true;
    }
    if RE_BRACKET_TC.find_iter(trimmed).count() >= 2 {
        return true;
    }
    if RE_LINE_START_BARE_TC.find_iter(trimmed).count() >= 2 {
        return true;
    }
    false
}

pub(crate) fn sanitize_stt_timestamps(text: &str) -> String {
    static RE_WEBVTT_HEADER: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)^\u{feff}?WEBVTT[^\n]*(?:\r?\n(?:(?:Kind|Language|Style|NOTE)[^\n]*))*\r?\n*")
            .unwrap()
    });
    static RE_SRT_ARROW: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"\d{1,2}:\d{2}(?::\d{2})?(?:[.,]\d{1,3})?\s*-->\s*\d{1,2}:\d{2}(?::\d{2})?(?:[.,]\d{1,3})?",
        )
        .unwrap()
    });
    static RE_TRAILING_SRT_INDEX: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| {
            regex::Regex::new(r"(?:^|\r?\n)[ \t]*\d+[ \t]*\r?\n[ \t]*$").unwrap()
        });
    static RE_BRACKET_TC: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"[ \t]*[\[\(]\s*\d{1,2}:\d{2}(?::\d{2})?(?:[.,]\d{1,3})?(?:\s*(?:[-–—]+|-->)\s*\d{1,2}:\d{2}(?::\d{2})?(?:[.,]\d{1,3})?)?\s*[\]\)][ \t]*",
        )
        .unwrap()
    });
    static RE_MILLIS_TC: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"[ \t]*\b\d{1,2}:\d{2}(?::\d{2})?[.,]\d{2,3}\b[ \t]*").unwrap()
    });
    static RE_LINE_START_BARE_TC: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| {
            regex::Regex::new(r"(?m)^[ \t]*\d{1,2}:\d{2}(?::\d{2})?[ \t]+").unwrap()
        });
    static RE_SPACE_BEFORE_PUNCT: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"[ \t]+([,.;:!?])").unwrap());
    static RE_MULTI_SPACE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"[ \t]{2,}").unwrap());
    static RE_MULTI_NL: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"(?:\r?\n){3,}").unwrap());

    if !has_stt_timestamp_pollution(text) && !RE_BRACKET_TC.is_match(text) {
        return text.trim().to_string();
    }

    let mut work = RE_WEBVTT_HEADER.replace(text, "").into_owned();

    // 1. Умное удаление SRT/VTT-интервалов (00:00:03,800 --> 00:00:05,280) с восстановлением
    //    пробелов, запятых и разорванных пополам слов ("на 00:00:18,520 --> ...\nложение" -> "наложение")
    if RE_SRT_ARROW.is_match(&work) {
        // Проверяем, использует ли модель формат "\n <слово>" для границ слов после встроенного таймкода
        let has_spaced_after_cue_newline = RE_SRT_ARROW.find_iter(&work).any(|m| {
            let after = &work[m.end()..];
            let after = after.trim_start_matches(|c| c == ' ' || c == '\t');
            let rest = if let Some(r) = after.strip_prefix("\r\n") {
                r
            } else if let Some(r) = after.strip_prefix('\n') {
                r
            } else {
                return false;
            };
            let trimmed_spaces = rest.trim_start_matches(|c| c == ' ' || c == '\t');
            rest.len() > trimmed_spaces.len()
                && trimmed_spaces
                    .chars()
                    .next()
                    .map_or(false, |c| c.is_alphabetic())
        });

        let mut out = String::with_capacity(work.len());
        let mut cursor = 0usize;

        for m in RE_SRT_ARROW.find_iter(&work) {
            if m.start() < cursor {
                continue;
            }
            let before_raw = &work[cursor..m.start()];
            let before_no_idx = RE_TRAILING_SRT_INDEX.replace(before_raw, "");
            let before_trimmed = before_no_idx.trim_end_matches(|c| c == ' ' || c == '\t');
            let had_same_line_text_before = before_trimmed
                .rsplit('\n')
                .next()
                .map(|line| !line.trim().is_empty())
                .unwrap_or(false);

            out.push_str(before_trimmed);
            // Убираем висящие пробелы и переводы строк перед удаляемым SRT-блоком,
            // чтобы разделитель ниже выбирался чисто по смыслу (пробел / перенос после точки / склейка слова)
            while out.ends_with(|c: char| c == ' ' || c == '\t' || c == '\r' || c == '\n') {
                out.pop();
            }

            let prev_char = out.chars().rev().find(|c| !c.is_whitespace());

            let mut next_pos = m.end();
            let rest = &work[next_pos..];
            let ws_same_line = rest.len() - rest.trim_start_matches(|c| c == ' ' || c == '\t').len();
            next_pos += ws_same_line;

            let mut had_newline_after_cue = false;
            if work[next_pos..].starts_with("\r\n") {
                had_newline_after_cue = true;
                next_pos += 2;
            } else if work[next_pos..].starts_with('\n') {
                had_newline_after_cue = true;
                next_pos += 1;
            }

            let mut had_leading_space_on_next_line = false;
            if had_newline_after_cue {
                let after_nl = &work[next_pos..];
                let lead_ws =
                    after_nl.len() - after_nl.trim_start_matches(|c| c == ' ' || c == '\t').len();
                if lead_ws > 0 {
                    had_leading_space_on_next_line = true;
                    next_pos += lead_ws;
                }
            }

            let next_char = work[next_pos..].chars().next();
            let sep = if out.trim().is_empty() || next_char.is_none() {
                ""
            } else if matches!(
                next_char,
                Some(',' | '.' | ';' | ':' | '!' | '?' | ')' | ']' | '»')
            ) {
                ""
            } else if matches!(prev_char, Some('.' | '!' | '?' | '…')) {
                if had_newline_after_cue {
                    if out.ends_with('\n') { "" } else { "\n" }
                } else {
                    " "
                }
            } else if had_same_line_text_before
                && has_spaced_after_cue_newline
                && had_newline_after_cue
                && !had_leading_space_on_next_line
                && prev_char.map_or(false, |c| c.is_alphabetic())
                && next_char.map_or(false, |c| c.is_lowercase())
            {
                // Склейка слова, разорванного моделью встроенным SRT-таймкодом (например "на" + "ложение")
                ""
            } else if out.ends_with('\n') {
                ""
            } else {
                " "
            };

            out.push_str(sep);
            cursor = next_pos;
        }
        out.push_str(&work[cursor..]);
        work = out;
    }

    // 2. Удаляем скобочные таймкоды ([00:03], [00:03 - 00:05], (00:01:23))
    if RE_BRACKET_TC.is_match(&work) {
        work = RE_BRACKET_TC.replace_all(&work, " ").into_owned();
    }

    // 3. Удаляем одиночные миллисекундные таймкоды (00:00:03,800)
    if RE_MILLIS_TC.is_match(&work) {
        work = RE_MILLIS_TC.replace_all(&work, " ").into_owned();
    }

    // 4. Удаляем голые таймкоды в начале строк ("00:00 Привет\n00:05 Пока"), только если их >= 2
    if RE_LINE_START_BARE_TC.find_iter(&work).count() >= 2 {
        work = RE_LINE_START_BARE_TC.replace_all(&work, "").into_owned();
    }

    // 5. Нормализуем пробелы и пунктуацию после вырезания таймкодов
    work = RE_SPACE_BEFORE_PUNCT.replace_all(&work, "$1").into_owned();
    work = RE_MULTI_SPACE.replace_all(&work, " ").into_owned();
    let cleaned_lines: Vec<&str> = work.lines().map(|l| l.trim()).collect();
    work = cleaned_lines.join("\n");
    work = RE_MULTI_NL.replace_all(&work, "\n\n").into_owned();
    work.trim().to_string()
}

pub(crate) fn prioritize_audio_models_for_retry(
    primary_model: &str,
    model_override: Option<&str>,
    previous_model: Option<&str>,
) -> Vec<String> {
    let base = build_audio_capable_models(primary_model);
    let mut ordered = Vec::new();

    match model_override.map(|s| s.trim()) {
        Some("different") => {
            let prev_lower = previous_model.map(|s| s.trim().to_lowercase());
            let mut deferred_prev = None;
            for m in base {
                if prev_lower
                    .as_deref()
                    .map(|p| m.eq_ignore_ascii_case(p))
                    .unwrap_or(false)
                {
                    deferred_prev = Some(m);
                } else {
                    ordered.push(m);
                }
            }
            if let Some(prev) = deferred_prev {
                ordered.push(prev);
            }
        }
        Some(explicit)
            if !explicit.is_empty()
                && explicit != "auto"
                && explicit != "whisper_local"
                && !explicit.starts_with("local_")
                && is_valid_multimodal_gemini_model(explicit) =>
        {
            ordered.push(explicit.to_string());
            for m in base {
                if !m.eq_ignore_ascii_case(explicit) {
                    ordered.push(m);
                }
            }
        }
        _ => {
            ordered = base;
        }
    }

    ordered
}

pub(crate) fn compute_gemini_audio_timeout(duration_secs: u32) -> std::time::Duration {
    let secs = (35u64 + (duration_secs as u64) / 5).clamp(35, 150);
    std::time::Duration::from_secs(secs)
}

pub(crate) fn build_gemini_http_client(timeout: std::time::Duration) -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(8))
        .timeout(timeout)
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

pub(crate) fn build_fast_dictation_gen_config(
    model: &str,
    preset: &str,
    temperature: f64,
    json_mode: bool,
) -> serde_json::Value {
    let mut cfg = serde_json::json!({
        "temperature": temperature
    });
    if json_mode {
        cfg["responseMimeType"] = serde_json::json!("application/json");
    }
    let m = model.trim().to_lowercase();
    let m = m.strip_prefix("models/").unwrap_or(&m);
    if preset != "custom" {
        if m.starts_with("gemini-2.5-flash") {
            cfg["thinkingConfig"] = serde_json::json!({ "thinkingBudget": 0 });
        } else if m.starts_with("gemini-3") && m.contains("flash") {
            cfg["thinkingConfig"] = serde_json::json!({ "thinkingLevel": "MINIMAL" });
        }
    } else if m.starts_with("gemini-2.5-flash") {
        cfg["thinkingConfig"] = serde_json::json!({ "thinkingBudget": 256 });
    } else if m.starts_with("gemini-3") && m.contains("flash") {
        cfg["thinkingConfig"] = serde_json::json!({ "thinkingLevel": "LOW" });
    }
    cfg
}

async fn send_gemini_http_cancellable(
    client: &reqwest::Client,
    url: &str,
    payload: &serde_json::Value,
) -> Result<reqwest::Response, String> {
    if CANCEL_REQUEST.load(Ordering::SeqCst) {
        return Err("Запрос отменен пользователем".to_string());
    }
    let req_fut = client.post(url).json(payload).send();
    tokio::pin!(req_fut);
    let mut cancel_tick = tokio::time::interval(Duration::from_millis(120));
    cancel_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    cancel_tick.tick().await;

    loop {
        tokio::select! {
            res = &mut req_fut => {
                return res.map_err(|e| format!("Сетевая ошибка: {}", e));
            }
            _ = cancel_tick.tick() => {
                if CANCEL_REQUEST.load(Ordering::SeqCst) {
                    return Err("Запрос отменен пользователем".to_string());
                }
            }
        }
    }
}

async fn send_gemini_generate_content(
    client: &reqwest::Client,
    url: &str,
    contents: &serde_json::Value,
    model: &str,
    preset: &str,
    temperature: f64,
    json_mode: bool,
) -> Result<Result<String, (u16, String)>, String> {
    let gen_cfg = build_fast_dictation_gen_config(model, preset, temperature, json_mode);
    let has_thinking = gen_cfg.get("thinkingConfig").is_some();
    let payload = serde_json::json!({
        "contents": contents,
        "generationConfig": gen_cfg
    });

    let res = send_gemini_http_cancellable(client, url, &payload).await?;
    let status = res.status().as_u16();
    let body = res.text().await.unwrap_or_default();
    if (200..300).contains(&status) {
        return Ok(Ok(body));
    }

    if status == 400 && has_thinking && body.to_lowercase().contains("thinking") {
        let mut fallback_cfg = serde_json::json!({ "temperature": temperature });
        if json_mode {
            fallback_cfg["responseMimeType"] = serde_json::json!("application/json");
        }
        let fallback_payload = serde_json::json!({
            "contents": contents,
            "generationConfig": fallback_cfg
        });
        let res2 = send_gemini_http_cancellable(client, url, &fallback_payload).await?;
        let status2 = res2.status().as_u16();
        let body2 = res2.text().await.unwrap_or_default();
        if (200..300).contains(&status2) {
            return Ok(Ok(body2));
        }
        return Ok(Err((status2, body2)));
    }

    Ok(Err((status, body)))
}

pub(crate) fn is_valid_multimodal_gemini_model(model: &str) -> bool {
    let m = model.trim().to_lowercase();
    if m.is_empty() || m.starts_with("local_") {
        return false;
    }
    if m.contains("gemma")
        || m.contains("tts")
        || m.contains("transcribe")
        || m.contains("omni")
        || m.contains("argon")
        || m.contains("banana")
        || m.contains("lyria")
        || m.contains("deep-research")
        || m.contains("customtools")
        || m.contains("native-audio")
        || m.contains("live")
        || m.contains("image")
        || m.contains("imagen")
        || m.contains("veo")
        || m.contains("embedding")
        || m.contains("aqa")
        || m.contains("bisheng")
        || m.contains("learnlm")
        || m.contains("robotics")
        || m.contains("computer-use")
        || m.contains("thinking")
        || m.contains("-exp")
        || m.contains("latest")
        || m.contains("antigravity")
        || m.contains("3.1")
        || m.contains("2.0-")
        || m.contains("1.5-")
    {
        return false;
    }
    if m.contains("preview") && m != "gemini-3-flash-preview" {
        return false;
    }
    m.starts_with("gemini-")
}

pub(crate) fn is_model_locked(model: &str) -> bool {
    if let Ok(mut locks) = MODEL_LOCKS.lock() {
        if let Some(&unlock_time) = locks.get(model) {
            if Instant::now() < unlock_time {
                return true;
            } else {
                locks.remove(model);
            }
        }
    }
    false
}

pub(crate) fn record_model_success(model: &str) {
    if is_valid_multimodal_gemini_model(model) {
        if let Ok(mut last_model_lock) = LAST_WORKING_MODEL.lock() {
            *last_model_lock = Some(model.to_string());
        }
    }
    if let Ok(guard) = APP_HANDLE.lock() {
        if let Some(ref app) = *guard {
            let _ = app.emit(
                "api-status-changed",
                serde_json::json!({
                    "status": "ok",
                    "model": model,
                    "message": format!("ИИ онлайн ({})", model)
                }),
            );
        }
    }
}

pub(crate) fn record_model_failure(model: &str, status: u16, err_text: &str) -> Duration {
    let lower = err_text.to_lowercase();
    let is_daily_or_zero = lower.contains("perday")
        || lower.contains("per_day")
        || lower.contains("per day")
        || lower.contains("daily")
        || lower.contains("limit: 0")
        || lower.contains("limit:0")
        || lower.contains("quota_limit_value\":\"0\"");

    let delay = if status == 404 || status == 400 {
        // Неподдерживаемая или удаленная модель — блокируем на 2 часа
        Duration::from_secs(7200)
    } else if is_daily_or_zero {
        // Дневная квота (RPD) исчерпана или лимит 0 на Free Tier — блокируем на 30 минут,
        // чтобы не переключаться обратно на эту же модель каждые 25 секунд
        Duration::from_secs(1800)
    } else if status == 429 || lower.contains("resource_exhausted") || lower.contains("quota") {
        // Минутный лимит (RPM) — используем retryDelay от сервера (минимум 45с, максимум 120с)
        parse_retry_delay(err_text)
            .unwrap_or(Duration::from_secs(60))
            .clamp(Duration::from_secs(45), Duration::from_secs(120))
    } else {
        Duration::from_secs(30)
    };

    if let Ok(mut locks) = MODEL_LOCKS.lock() {
        locks.insert(model.to_string(), Instant::now() + delay);
    }
    if let Ok(mut last_model_lock) = LAST_WORKING_MODEL.lock() {
        if last_model_lock.as_deref() == Some(model) {
            *last_model_lock = None;
        }
    }
    delay
}

pub(crate) fn build_audio_capable_models(primary_model: &str) -> Vec<String> {
    let mut candidates = Vec::new();
    let trimmed_primary = primary_model.trim();
    if is_valid_multimodal_gemini_model(trimmed_primary) {
        candidates.push(trimmed_primary.to_string());
    }
    if let Ok(last_model_lock) = LAST_WORKING_MODEL.lock() {
        if let Some(ref last_model) = *last_model_lock {
            let trimmed_last = last_model.trim();
            if is_valid_multimodal_gemini_model(trimmed_last)
                && !candidates.iter().any(|c| c.eq_ignore_ascii_case(trimmed_last))
            {
                candidates.push(trimmed_last.to_string());
            }
        }
    }
    // Проверенные мультимодальные модели Gemini с поддержкой audio/webm + JSON и отдельными пулами квот Free Tier
    for m in [
        "gemini-3.5-flash",
        "gemini-3.5-flash-lite",
        "gemini-3.6-flash",
        "gemini-2.5-flash",
        "gemini-2.5-flash-lite",
        "gemini-3-flash-preview",
        "gemini-3.7-flash",
        "gemini-3.8-flash",
    ] {
        candidates.push(m.to_string());
    }

    let mut seen = std::collections::HashSet::new();
    let deduped: Vec<String> = candidates
        .into_iter()
        .filter(|m| seen.insert(m.clone()))
        .collect();

    let demote_timecode_offenders = |list: Vec<String>| -> Vec<String> {
        if let Ok(mut penalty) = MODEL_TIMECODE_PENALTY.lock() {
            let now = Instant::now();
            penalty.retain(|_, until| *until > now);
            if !penalty.is_empty() {
                let (clean, penalized): (Vec<String>, Vec<String>) = list
                    .into_iter()
                    .partition(|m| !penalty.contains_key(m));
                return clean.into_iter().chain(penalized).collect();
            }
        }
        list
    };

    if let Ok(mut locks) = MODEL_LOCKS.lock() {
        let now = Instant::now();
        locks.retain(|_, unlock_time| *unlock_time > now);

        // Сначала берем только модели, у которых НЕ превышена квота
        let unlocked: Vec<String> = deduped
            .iter()
            .filter(|m| !locks.contains_key(*m))
            .cloned()
            .collect();

        if !unlocked.is_empty() {
            return demote_timecode_offenders(unlocked);
        }

        // Если абсолютно все модели заблокированы, НЕ сбрасываем все блокировки (чтобы не биться в суточные лимиты),
        // а выбираем одну модель с самым ранним временем разблокировки
        if let Some(soonest_model) = deduped
            .iter()
            .min_by_key(|m| locks.get(*m).copied().unwrap_or(now))
            .cloned()
        {
            locks.remove(&soonest_model);
            return vec![soonest_model];
        }
    }

    demote_timecode_offenders(deduped)
}

fn check_and_record_rate_limit(model: &str) -> Result<(usize, usize), String> {
    let now = chrono::Utc::now().timestamp();
    let mut logs = MODEL_REQUEST_LOGS.lock().unwrap();
    let timestamps = logs.entry(model.to_string()).or_insert_with(Vec::new);

    // Очищаем метки старше 24 часов (86400 секунд)
    timestamps.retain(|&t| now - t < 86400);

    // Считаем RPM (последние 60 секунд)
    let rpm_count = timestamps.iter().filter(|&&t| now - t < 60).count();
    // Считаем RPD (за последние 24 часа)
    let rpd_count = timestamps.len();

    // Реалистичные пороги без искусственной блокировки после 19 запросов в сутки
    let (max_rpm, max_rpd) = match model {
        "gemini-2.5-pro" | "gemini-pro-latest" => (5, 100),
        "gemini-2.5-flash" | "gemini-flash-latest" => (15, 1500),
        "gemini-2.5-flash-lite" => (30, 1500),
        "gemini-2.0-flash" => (15, 1500),
        "gemini-2.0-flash-lite" => (30, 1500),
        "gemini-1.5-flash" => (15, 1500),
        "gemini-1.5-pro" => (5, 100),
        _ => {
            if model.contains("lite") {
                (30, 1500)
            } else if model.contains("pro") {
                (5, 100)
            } else {
                (15, 1500)
            }
        }
    };

    if rpm_count >= max_rpm {
        return Err(format!("лимит RPM ({}/{})", rpm_count, max_rpm));
    }
    if rpd_count >= max_rpd {
        return Err(format!("лимит RPD ({}/{})", rpd_count, max_rpd));
    }

    // Записываем текущий запрос
    timestamps.push(now);

    Ok((rpm_count + 1, rpd_count + 1))
}
static CTRL_PRESSED: AtomicBool = AtomicBool::new(false);
static WIN_PRESSED: AtomicBool = AtomicBool::new(false);
static ALT_PRESSED: AtomicBool = AtomicBool::new(false);
static SHIFT_PRESSED: AtomicBool = AtomicBool::new(false);
static SHORTCUT_ACTIVE: AtomicBool = AtomicBool::new(false);
static RECORD_HOTKEY_ACTIVE: AtomicBool = AtomicBool::new(false);
static FORCE_SEND_ACTIVE: AtomicBool = AtomicBool::new(false);
static ANCHOR_HOTKEY_ACTIVE: AtomicBool = AtomicBool::new(false);
static RECORDING_OR_PAUSED: AtomicBool = AtomicBool::new(false);
static CAPSULE_ENABLED: AtomicU8 = AtomicU8::new(2);
static WIDGET_ENABLED: AtomicU8 = AtomicU8::new(2);
static OCR_ENABLED: AtomicU8 = AtomicU8::new(0); // Выключен по умолчанию при старте
static LAYOUT_CONVERTER_ENABLED: AtomicU8 = AtomicU8::new(2); // 0 = Выкл, 1 = Только хоткеи, 2 = Автозамена
static LAYOUT_HOTKEY_MODIFIER: AtomicU8 = AtomicU8::new(1); // 1 = Ctrl, 2 = Alt, 3 = Shift, 4 = Win
static LAYOUT_HOTKEY_KEY: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0x13); // 0x13 = VK_PAUSE
static LAYOUT_PROCESSING: AtomicBool = AtomicBool::new(false);

// Битовая маска хоткея в u32:
// bit 16 (0x1_0000) = Ctrl
// bit 17 (0x2_0000) = Alt
// bit 18 (0x4_0000) = Shift
// bit 19 (0x8_0000) = Win
// bits 0..15 (0xFFFF) = vkCode (0, если комбинация состоит только из модификаторов)
const MOD_BIT_CTRL: u32 = 0x1_0000;
const MOD_BIT_ALT: u32 = 0x2_0000;
const MOD_BIT_SHIFT: u32 = 0x4_0000;
const MOD_BIT_WIN: u32 = 0x8_0000;
const MOD_MASK: u32 = 0xF_0000;

static HOTKEY_RECORD_SPEC: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(MOD_BIT_CTRL | MOD_BIT_WIN); // Ctrl+Win
static HOTKEY_FORCE_SEND_SPEC: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(MOD_BIT_WIN | MOD_BIT_ALT); // Win+Alt
static HOTKEY_TTS_READ_SPEC: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(MOD_BIT_CTRL | MOD_BIT_SHIFT); // Ctrl+Shift
static HOTKEY_TTS_TRANSLATE_SPEC: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(MOD_BIT_CTRL | MOD_BIT_ALT); // Ctrl+Alt
static HOTKEY_TTS_APPEND_SPEC: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(MOD_BIT_CTRL | 0x09); // Ctrl+Tab
static HOTKEY_OCR_SPEC: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(MOD_BIT_ALT | 0x51); // Alt+Q
static HOTKEY_LAYOUT_CONVERT_SPEC: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(MOD_BIT_CTRL | 0x13); // Ctrl+Pause
static HOTKEY_LAYOUT_UNDO_SPEC: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(MOD_BIT_SHIFT | 0x08); // Shift+Backspace
static HOTKEY_LAYOUT_EXCLUDE_SPEC: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(MOD_BIT_CTRL | MOD_BIT_ALT | MOD_BIT_SHIFT | 0x58); // Ctrl+Alt+Shift+X
static HOTKEY_ANCHOR_SPEC: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(MOD_BIT_ALT | 0x41); // Alt+A

lazy_static::lazy_static! {
    static ref CACHED_FG_PROCESS: Mutex<(isize, Option<String>)> = Mutex::new((0, None));
}

fn current_modifier_bits() -> u32 {
    let mut bits = 0u32;
    if CTRL_PRESSED.load(Ordering::Relaxed) { bits |= MOD_BIT_CTRL; }
    if ALT_PRESSED.load(Ordering::Relaxed) { bits |= MOD_BIT_ALT; }
    if SHIFT_PRESSED.load(Ordering::Relaxed) { bits |= MOD_BIT_SHIFT; }
    if WIN_PRESSED.load(Ordering::Relaxed) { bits |= MOD_BIT_WIN; }
    bits
}

fn parse_key_name_to_vk(key: &str) -> u32 {
    let k = key.trim().to_lowercase();
    match k.as_str() {
        "" => 0,
        "pause" | "break" => 0x13,
        "tab" => 0x09,
        "backspace" | "back" => 0x08,
        "space" | "пробел" => 0x20,
        "enter" | "return" => 0x0D,
        "capslock" | "caps" => 0x14,
        "insert" | "ins" => 0x2D,
        "delete" | "del" => 0x2E,
        "home" => 0x24,
        "end" => 0x23,
        "pageup" | "pgup" => 0x21,
        "pagedown" | "pgdn" => 0x22,
        "scrolllock" | "scroll" => 0x91,
        "escape" | "esc" => 0x1B,
        "`" | "~" | "ё" | "backquote" => 0xC0,
        "[" | "{" | "х" | "bracketleft" => 0xDB,
        "]" | "}" | "ъ" | "bracketright" => 0xDD,
        ";" | ":" | "ж" | "semicolon" => 0xBA,
        "'" | "\"" | "э" | "quote" => 0xDE,
        "," | "<" | "б" | "comma" => 0xBC,
        "." | ">" | "ю" | "period" => 0xBE,
        "/" | "?" | "slash" => 0xBF,
        "\\" | "|" | "backslash" => 0xDC,
        "-" | "_" | "minus" => 0xBD,
        "=" | "+" | "equal" => 0xBB,
        "f1" => 0x70,
        "f2" => 0x71,
        "f3" => 0x72,
        "f4" => 0x73,
        "f5" => 0x74,
        "f6" => 0x75,
        "f7" => 0x76,
        "f8" => 0x77,
        "f9" => 0x78,
        "f10" => 0x79,
        "f11" => 0x7A,
        "f12" => 0x7B,
        _ => {
            if k.chars().count() == 1 {
                let c = k.chars().next().unwrap();
                if c.is_ascii_alphabetic() {
                    return c.to_ascii_uppercase() as u32;
                }
                if c.is_ascii_digit() {
                    return c as u32;
                }
            }
            0
        }
    }
}

fn parse_hotkey_spec(combo: &str) -> u32 {
    let mut bits = 0u32;
    let mut vk = 0u32;
    for part in combo.split('+') {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        match p.to_lowercase().as_str() {
            "ctrl" | "control" => bits |= MOD_BIT_CTRL,
            "alt" | "menu" => bits |= MOD_BIT_ALT,
            "shift" => bits |= MOD_BIT_SHIFT,
            "win" | "meta" | "super" | "cmd" => bits |= MOD_BIT_WIN,
            _ => {
                let parsed_vk = parse_key_name_to_vk(p);
                if parsed_vk != 0 {
                    vk = parsed_vk;
                }
            }
        }
    }
    bits | (vk & 0xFFFF)
}

fn matches_key_hotkey(spec: u32, mods: u32, vk: u32, is_key_down: bool) -> bool {
    if !is_key_down || spec == 0 {
        return false;
    }
    let req_mods = spec & MOD_MASK;
    let req_vk = spec & 0xFFFF;
    if req_vk == 0 {
        return false;
    }
    if mods != req_mods {
        return false;
    }
    // Специфика Windows: Ctrl + Pause транслируется в VK_CANCEL (0x03)
    if req_vk == 0x13 && (req_mods & MOD_BIT_CTRL) != 0 {
        vk == 0x13 || vk == 0x03
    } else {
        vk == req_vk
    }
}

fn matches_any_hotkey(spec: u32, mods: u32, vk: u32, is_key_down: bool, state_changed: bool) -> bool {
    if spec == 0 {
        return false;
    }
    let req_mods = spec & MOD_MASK;
    let req_vk = spec & 0xFFFF;
    if req_vk == 0 {
        state_changed && mods == req_mods
    } else {
        matches_key_hotkey(spec, mods, vk, is_key_down)
    }
}

#[repr(C)]
struct POINT {
    x: i32,
    y: i32,
}

#[repr(C)]
struct MSG {
    hwnd: isize,
    message: u32,
    wParam: usize,
    lParam: isize,
    time: u32,
    pt: POINT,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct KBDLLHOOKSTRUCT {
    vkCode: u32,
    scanCode: u32,
    flags: u32,
    time: u32,
    dwExtraInfo: usize,
}

const WH_KEYBOARD_LL: i32 = 13;
const WM_KEYDOWN: usize = 0x0100;
const WM_KEYUP: usize = 0x0101;
const WM_SYSKEYDOWN: usize = 0x0104;
const WM_SYSKEYUP: usize = 0x0105;

const VK_LCONTROL: u32 = 0xA2;
const VK_RCONTROL: u32 = 0xA3;
const VK_LWIN: u32 = 0x5B;
const VK_RWIN: u32 = 0x5C;
const VK_LMENU: u32 = 0xA4;
const VK_RMENU: u32 = 0xA5;
const VK_LSHIFT: u32 = 0xA0;
const VK_RSHIFT: u32 = 0xA1;
const VK_ESCAPE: u32 = 0x1B;
const VK_TAB: u32 = 0x09;

#[link(name = "user32")]
extern "system" {
    fn SetWindowsHookExW(
        idHook: i32,
        lpfn: Option<unsafe extern "system" fn(code: i32, w_param: usize, l_param: isize) -> isize>,
        hmod: isize,
        dwThreadId: u32,
    ) -> isize;
    fn UnhookWindowsHookEx(hhk: isize) -> i32;
    fn CallNextHookEx(hhk: isize, nCode: i32, wParam: usize, lParam: isize) -> isize;
    fn GetMessageW(lpMsg: *mut MSG, hWnd: isize, wMsgFilterMin: u32, wMsgFilterMax: u32) -> i32;
}

#[link(name = "kernel32")]
extern "system" {
    fn GetModuleHandleW(lpModuleName: *const u16) -> isize;
}

fn convert_layout(text: &str) -> String {
    let eng = "qwertyuiop[]asdfghjkl;'zxcvbnm,./QWERTYUIOP{}ASDFGHJKL:\"ZXCVBNM<>?~@#$^&`";
    let rus = "йцукенгшщзхъфывапролджэячсмитьбю.ЙЦУКЕНГШЩЗХЪФЫВАПРОЛДЖЭЯЧСМИТЬБЮ,Ё\"№;:?ё";

    let mut rus_count = 0;
    let mut eng_count = 0;
    for c in text.chars() {
        if (c >= 'а' && c <= 'я') || (c >= 'А' && c <= 'Я') || c == 'ё' || c == 'Ё' {
            rus_count += 1;
        } else if (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') {
            eng_count += 1;
        }
    }

    let to_english = rus_count > eng_count;
    let eng_chars: Vec<char> = eng.chars().collect();
    let rus_chars: Vec<char> = rus.chars().collect();

    text.chars().map(|c| {
        if to_english {
            if let Some(idx) = rus_chars.iter().position(|&rc| rc == c) {
                if idx < eng_chars.len() {
                    eng_chars[idx]
                } else {
                    c
                }
            } else {
                c
            }
        } else {
            if let Some(idx) = eng_chars.iter().position(|&ec| ec == c) {
                if idx < rus_chars.len() {
                    rus_chars[idx]
                } else {
                    c
                }
            } else {
                c
            }
        }
    }).collect()
}

fn map_vk_to_chars_with_state(vk: u32, shift: bool, caps_lock: bool) -> Option<(char, char)> {
    let letter_upper = shift ^ caps_lock;
    let apply_letter_case = |en: char, ru: char| -> (char, char) {
        if letter_upper {
            (
                en.to_ascii_uppercase(),
                ru.to_uppercase().next().unwrap_or(ru),
            )
        } else {
            (en, ru)
        }
    };
    let apply_punct_letter = |en_plain: char, en_shift: char, ru_plain: char| -> (char, char) {
        let en = if shift { en_shift } else { en_plain };
        let ru = if letter_upper {
            ru_plain.to_uppercase().next().unwrap_or(ru_plain)
        } else {
            ru_plain
        };
        (en, ru)
    };

    match vk {
        0x51 => Some(apply_letter_case('q', 'й')),
        0x57 => Some(apply_letter_case('w', 'ц')),
        0x45 => Some(apply_letter_case('e', 'у')),
        0x52 => Some(apply_letter_case('r', 'к')),
        0x54 => Some(apply_letter_case('t', 'е')),
        0x59 => Some(apply_letter_case('y', 'н')),
        0x55 => Some(apply_letter_case('u', 'г')),
        0x49 => Some(apply_letter_case('i', 'ш')),
        0x4F => Some(apply_letter_case('o', 'щ')),
        0x50 => Some(apply_letter_case('p', 'з')),
        0xDB => Some(apply_punct_letter('[', '{', 'х')),
        0xDD => Some(apply_punct_letter(']', '}', 'ъ')),
        0x41 => Some(apply_letter_case('a', 'ф')),
        0x53 => Some(apply_letter_case('s', 'ы')),
        0x44 => Some(apply_letter_case('d', 'в')),
        0x46 => Some(apply_letter_case('f', 'а')),
        0x47 => Some(apply_letter_case('g', 'п')),
        0x48 => Some(apply_letter_case('h', 'р')),
        0x4A => Some(apply_letter_case('j', 'о')),
        0x4B => Some(apply_letter_case('k', 'л')),
        0x4C => Some(apply_letter_case('l', 'д')),
        0xBA => Some(apply_punct_letter(';', ':', 'ж')),
        0xDE => Some(apply_punct_letter('\'', '"', 'э')),
        0x5A => Some(apply_letter_case('z', 'я')),
        0x58 => Some(apply_letter_case('x', 'ч')),
        0x43 => Some(apply_letter_case('c', 'с')),
        0x56 => Some(apply_letter_case('v', 'м')),
        0x42 => Some(apply_letter_case('b', 'и')),
        0x4E => Some(apply_letter_case('n', 'т')),
        0x4D => Some(apply_letter_case('m', 'ь')),
        0xBC => Some(apply_punct_letter(',', '<', 'б')),
        0xBE => Some(apply_punct_letter('.', '>', 'ю')),
        // 0xBF ('/' и '?' в EN, '.' и ',' в RU) намеренно НЕ включен: это триггер пунктуации
        0xC0 => Some(apply_punct_letter('`', '~', 'ё')),
        0x30..=0x39 if !shift => {
            let d = char::from_u32(vk).unwrap_or('0');
            Some((d, d))
        }
        _ => None,
    }
}

#[allow(dead_code)]
fn map_vk_to_chars(vk: u32) -> Option<(char, char)> {
    map_vk_to_chars_with_state(vk, false, false)
}

fn has_normal_word_casing_min(word: &str, min_len: usize) -> bool {
    let chars: Vec<char> = word.chars().collect();
    if chars.len() < min_len {
        return false;
    }
    // Запрещаем заглавные буквы после первой позиции (исключает аббревиатуры RGB/КПИ, camelCase и склейки вроде ",Он" -> "бОн")
    if chars.iter().skip(1).any(|c| c.is_uppercase()) {
        return false;
    }
    true
}

fn has_normal_word_casing(word: &str) -> bool {
    has_normal_word_casing_min(word, 3)
}

fn is_recognized_english_word(word_lower: &str) -> bool {
    if word_lower.len() < 3 || !word_lower.chars().all(|c| c.is_ascii_lowercase()) {
        return false;
    }

    const EN_DICTIONARY: &[&str] = &[
        // Служебные и высокочастотные английские слова
        "the", "and", "for", "are", "but", "not", "you", "all", "any", "can", "had", "her", "was", "one",
        "our", "out", "day", "get", "has", "him", "his", "how", "man", "new", "now", "old", "see", "two",
        "way", "who", "boy", "did", "its", "let", "put", "say", "she", "too", "use", "yes", "yet", "may",
        "that", "with", "have", "this", "will", "your", "from", "they", "know", "want", "been", "good",
        "much", "some", "time", "very", "when", "come", "here", "just", "like", "long", "make", "many",
        "more", "only", "over", "such", "take", "than", "them", "well", "were", "what", "where", "which",
        "while", "about", "after", "again", "below", "could", "every", "first", "found", "great", "house",
        "large", "learn", "never", "other", "place", "plant", "point", "right", "small", "sound", "spell",
        "still", "study", "their", "there", "these", "thing", "think", "three", "water", "world", "would",
        "write", "years", "always", "around", "before", "better", "change", "follow", "little", "mother",
        "number", "people", "person", "should", "system", "though", "answer", "school", "father", "friend",
        "please", "thanks", "thank", "hello", "welcome", "nothing", "something", "everything", "anything",
        "someone", "everyone", "anyone", "because", "through", "between", "without", "against", "another",
        "morning", "evening", "tonight", "today", "tomorrow", "yesterday", "question", "problem", "program",
        "company", "service", "project", "product", "version", "release", "message", "channel", "account",
        "profile", "setting", "settings", "feature", "support", "example", "process", "control", "history",
        "network", "browser", "desktop", "monitor", "display", "speaker", "headset", "windows", "android",
        "google", "chrome", "firefox", "discord", "telegram", "youtube", "spotify", "netflix", "twitter",
        "openai", "claude", "gemini", "chatgpt", "copilot", "cursor", "vscode", "github", "gitlab", "docker",
        "python", "rust", "golang", "nodejs", "react", "nextjs", "svelte", "angular", "tailwind", "tauri",
        "button", "window", "folder", "dialog", "header", "footer", "sidebar", "widget", "toggle", "switch",
        "screen", "record", "layout", "hotkey", "config", "server", "client", "status", "online", "offline",
        "update", "delete", "remove", "create", "insert", "select", "search", "filter", "export", "import",
        "upload", "download", "install", "uninstall", "restart", "cancel", "submit", "confirm", "enable",
        "disable", "connect", "default", "custom", "global", "local", "public", "private", "static", "async",
        "await", "return", "function", "struct", "string", "number", "boolean", "object", "array", "vector",
        "option", "result", "error", "warning", "success", "failed", "loading", "active", "hidden", "visible",
        "target", "source", "output", "input", "buffer", "stream", "memory", "thread", "handle", "module",
        "plugin", "script", "styles", "format", "prompt", "models", "model", "voice", "voices", "speech",
        "audio", "video", "image", "photo", "music", "files", "file", "line", "lines", "text", "word", "words",
        "table", "value", "values", "true", "false", "null", "none", "const", "let", "var", "class", "trait",
        "impl", "match", "break", "continue", "while", "loop", "super", "self", "where", "type", "enum",
        "admin", "login", "logout", "signup", "token", "secret", "branch", "commit", "merge", "rebase",
        "push", "pull", "fetch", "clone", "status", "stash", "reset", "revert", "build", "check", "test",
        "tests", "debug", "trace", "cargo", "npm", "pnpm", "yarn", "vite", "webpack", "babel", "eslint",
        "backend", "frontend", "fullstack", "webhook", "backup", "feedback", "callback", "localhost",
        "endpoint", "selectel",
        "supabase", "vercel", "netlify", "railway", "render", "firebase", "cloudflare", "prisma",
        "drizzle", "shadcn", "lucide", "astro", "nuxt", "remix", "turso", "upstash", "stripe",
        "paypal", "figma", "tilda", "linear", "lovable", "replit", "deepseek", "perplexity",
        "midjourney", "elevenlabs", "anthropic", "huggingface", "signin", "dashboard", "habr",
        "dzen", "avito", "ozon", "yandex", "wildberries", "kinopoisk", "gosuslugi", "tinkoff",
        "tbank", "sber", "kwork", "timeweb", "beget",
        // Расширенный словарь частых английских слов
        "able", "above", "accept", "access", "across", "action", "actual", "actually", "add", "added",
        "addition", "address", "advance", "advice", "affect", "afraid", "age", "agency", "agent", "ago",
        "agree", "ahead", "air", "allow", "almost", "alone", "along", "already", "also", "although",
        "among", "amount", "analysis", "animal", "annual", "apart", "appear", "apply", "approach", "area",
        "argue", "argument", "arm", "army", "arrive", "art", "article", "artist", "ask", "assume",
        "attack", "attempt", "attention", "attitude", "audience", "author", "auto", "available", "average",
        "avoid", "awake", "award", "aware", "away", "baby", "back", "background", "bad", "bag", "balance",
        "ball", "band", "bank", "bar", "base", "based", "basic", "basis", "batch", "bear", "Str", "beat",
        "beautiful", "became", "become", "bed", "began", "begin", "behavior", "behind", "believe", "benefit",
        "best", "beyond", "big", "bill", "billion", "binary", "bind", "bird", "bit", "black", "block",
        "blood", "blue", "board", "boat", "body", "book", "boolean", "border", "born", "both", "Stick",
        "bottom", "box", "brain", "bread", "bridge", "brief", "bright", "bring", "broad", "broken",
        "brother", "brought", "brown", "brush", "budget", "built", "burn", "bus", "business", "busy",
        "buy", "cache", "call", "calm", "came", "camera", "camp", "campaign", "cancer", "candidate",
        "canvas", "capable", "capacity", "capital", "captain", "capture", "car", "card", "care", "career",
        "careful", "carry", "case", "cases", "cash", "cast", "cat", "catch", "category", "cause", "cell",
        "center", "central", "century", "certain", "certainly", "chain", "chair", "challenge", "chance",
        "character", "charge", "chart", "chat", "cheap", "choice", "choose", "church", "circle", "citizen",
        "city", "civil", "claim", "clean", "clear", "clearly", "click", "clock", "close", "closed",
        "closely", "cloud", "club", "coach", "coast", "coat", "code", "codes", "coffee", "cold", "collect",
        "collection", "college", "color", "column", "combine", "comfort", "command", "comment", "commercial",
        "common", "community", "compare", "complete", "completely", "complex", "component", "computer",
        "concept", "concern", "condition", "conference", "conflict", "connection", "consider", "consist",
        "constant", "consumer", "contact", "contain", "container", "content", "context", "contract",
        "contrast", "contribute", "conversation", "convert", "cook", "cool", "copy", "core", "corner",
        "correct", "cost", "count", "counter", "country", "county", "couple", "courage", "course", "court",
        "cover", "coverage", "crash", "crazy", "cream", "creative", "credit", "Ste", "crew", "crime",
        "crisis", "cross", "crowd", "crucial", "cry", "culture", "cup", "current", "currently", "curve",
        "customer", "cut", "cycle", "daily", "damage", "dance", "danger", "dangerous", "dark", "data",
        "database", "date", "dates", "daughter", "dead", "deal", "dear", "death", "debate", "debt",
        "decade", "decide", "decision", "declare", "deep", "defense", "define", "defined", "degree",
        "delay", "deliver", "delivery", "demand", "department", "depend", "depth", "describe", "desert",
        "design", "desire", "desk", "despite", "destroy", "detail", "details", "detect", "determine",
        "develop", "developer", "development", "device", "devices", "different", "difficult", "digital",
        "dinner", "direct", "direction", "directly", "director", "dirty", "discover", "discuss", "discussion",
        "disease", "disk", "distance", "distribute", "district", "divide", "doctor", "document", "dog",
        "dollar", "domain", "domestic", "done", "door", "double", "doubt", "down", "draft", "drag",
        "drama", "draw", "dream", "dress", "drink", "drive", "driver", "drop", "drug", "dry", "due",
        "during", "dust", "duty", "each", "early", "earn", "earth", "easily", "east", "easy", "eat",
        "economic", "economy", "edge", "edit", "edition", "editor", "education", "effect", "effective",
        "effort", "eight", "either", "election", "electric", "element", "else", "email", "empty", "encourage",
        "end", "ended", "enemy", "energy", "engine", "engineer", "English", "english", "enjoy", "enough",
        "ensure", "enter", "entire", "entry", "environment", "equal", "equipment", "escape", "especially",
        "essential", "establish", "estate", "estimate", "even", "event", "events", "eventually", "ever",
        "evidence", "exact", "exactly", "exam", "examine", "excellent", "except", "exchange", "excited",
        "exciting", "execute", "exercise", "exist", "existing", "exit", "expand", "expect", "expected",
        "expense", "expensive", "experience", "experiment", "expert", "explain", "explore", "express",
        "expression", "extend", "extended", "extra", "extreme", "eye", "eyes", "face", "facility", "fact",
        "factor", "factory", "fail", "fair", "faith", "fall", "familiar", "family", "famous", "fan",
        "far", "farm", "fashion", "fast", "fat", "fault", "favor", "favorite", "fear", "featured",
        "features", "federal", "fee", "feed", "feel", "feeling", "fell", "fellow", "felt", "female",
        "few", "field", "fields", "fifteen", "fifth", "fifty", "fight", "figure", "fill", "film", "final",
        "finally", "finance", "financial", "find", "fine", "finger", "finish", "finished", "fire", "firm",
        "fish", "fit", "five", "fix", "fixed", "flag", "flash", "flat", "flight", "float", "floor",
        "flow", "flower", "flush", "fly", "focus", "folk", "food", "foot", "football", "force", "foreign",
        "forest", "forever", "forget", "form", "formal", "former", "forms", "forth", "fortune", "forty",
        "forward", "foundation", "four", "fourth", "frame", "framework", "free", "freedom", "freely",
        "frequency", "frequent", "fresh", "front", "fruit", "fuel", "full", "fully", "fun", "funding",
        "funny", "future", "gain", "game", "games", "gap", "garage", "garden", "gas", "gate", "gather",
        "gave", "gear", "gender", "general", "generally", "generate", "generation", "gentle", "gift",
        "girl", "give", "given", "glad", "glass", "goal", "gold", "golden", "golf", "gone", "goods",
        "government", "grab", "grade", "gradually", "grain", "grand", "grant", "grass", "gray", "green",
        "grew", "grid", "ground", "group", "groups", "grow", "growth", "guarantee", "guard", "guess",
        "guest", "guide", "guilty", "gun", "guy", "habit", "hair", "half", "hall", "hand", "hands",
        "hang", "happen", "happened", "happy", "hard", "hardly", "hat", "hate", "head", "health", "healthy",
        "hear", "heard", "heart", "heat", "heavy", "height", "held", "help", "helpful", "hence", "hero",
        "hide", "high", "higher", "highly", "hill", "hire", "hit", "hold", "hole", "holiday", "holy",
        "home", "honest", "honor", "hook", "hope", "horse", "hospital", "host", "hot", "hotel", "hour",
        "hours", "however", "huge", "human", "humor", "hundred", "hung", "hungry", "hunt", "hurry",
        "hurt", "husband", "ice", "icon", "icons", "idea", "ideal", "ideas", "identify", "identity",
        "ignore", "ill", "illegal", "imagine", "immediate", "immediately", "impact", "implement", "importance",
        "important", "impossible", "impress", "improve", "include", "included", "including", "income",
        "increase", "indeed", "independent", "index", "indicate", "individual", "industry", "influence",
        "info", "information", "initial", "initially", "injury", "inner", "innocent", "inquiry", "inside",
        "insight", "insist", "inspire", "instance", "instead", "institution", "instruction", "instrument",
        "insurance", "intellectual", "intelligence", "intend", "intense", "interest", "interested",
        "interesting", "internal", "international", "internet", "interview", "into", "introduce", "invest",
        "investigate", "investment", "invite", "involve", "involved", "iron", "island", "issue", "issues",
        "item", "items", "itself", "jacket", "job", "jobs", "join", "joint", "joke", "journal", "journey",
        "joy", "judge", "judgment", "juice", "jump", "junior", "jury", "keep", "kept", "key", "keyboard",
        "keys", "kick", "kid", "kill", "kind", "king", "kiss", "kitchen", "knee", "knew", "knife",
        "knock", "known", "label", "labor", "lack", "lady", "lake", "land", "landscape", "language",
        "laptop", "largely", "last", "late", "later", "latest", "latter", "laugh", "launch", "law",
        "lawyer", "lay", "layer", "lead", "leader", "leadership", "leading", "leaf", "league", "lean",
        "least", "leather", "leave", "left", "leg", "legal", "legend", "lemon", "length", "less", "lesson",
        "letter", "letters", "level", "levels", "library", "license", "lie", "life", "lift", "light",
        "likely", "limit", "limited", "link", "links", "lip", "liquid", "list", "listen", "lists",
        "literally", "literature", "live", "lives", "living", "load", "loan", "location", "lock", "log",
        "logic", "logical", "lonely", "look", "looking", "loose", "lord", "lose", "loss", "lost", "lot",
        "lots", "loud", "love", "lovely", "lover", "low", "lower", "luck", "lucky", "lunch", "machine",
        "mad", "made", "magazine", "magic", "mail", "main", "mainly", "maintain", "major", "majority",
        "maker", "male", "mall", "manage", "management", "manager", "manner", "manual", "map", "margin",
        "mark", "market", "marketing", "marriage", "married", "marry", "mask", "mass", "massive", "master",
        "material", "math", "matter", "maximum", "maybe", "mayor", "meal", "mean", "meaning", "meanwhile",
        "measure", "meat", "media", "medical", "medium", "meet", "meeting", "member", "members", "mental",
        "mention", "menu", "mere", "merely", "mess", "metal", "meter", "method", "methods", "middle",
        "might", "military", "milk", "million", "mind", "mine", "minimum", "minister", "minor", "minority",
        "minute", "minutes", "miracle", "mirror", "miss", "missile", "mission", "mistake", "mix", "mixture",
        "mobile", "mode", "modes", "modern", "modify", "moment", "money", "month", "months", "mood",
        "moon", "moral", "moreover", "mostly", "motion", "motor", "mount", "mountain", "mouse", "mouth",
        "move", "movement", "movie", "multiple", "murder", "muscle", "museum", "musical", "must", "mutual",
        "myself", "mystery", "naked", "name", "named", "names", "narrow", "nation", "national", "native",
        "natural", "naturally", "nature", "near", "nearby", "nearly", "necessarily", "necessary", "neck",
        "need", "needed", "needs", "negative", "neighbor", "neither", "nerve", "nervous", "net", "neutral",
        "nevertheless", "newly", "news", "newspaper", "next", "nice", "night", "nine", "nobody", "nod",
        "node", "nodes", "noise", "normal", "normally", "north", "nose", "note", "noted", "notes",
        "notice", "notion", "novel", "nowhere", "nuclear", "nurse", "objective", "obligation", "observation",
        "observe", "observer", "obtain", "obvious", "obviously", "occasion", "occasionally", "occupy",
        "occur", "ocean", "odd", "odds", "off", "offense", "offer", "office", "officer", "official",
        "often", "oil", "okay", "once", "ongoing", "onto", "open", "opened", "opening", "operate",
        "operating", "operation", "operator", "opinion", "opponent", "opportunity", "oppose", "opposite",
        "options", "orange", "order", "ordinary", "organic", "organization", "organize", "origin", "original",
        "originally", "others", "otherwise", "ought", "ourselves", "outcome", "outside", "overall", "overcome",
        "overlook", "owe", "own", "owner", "pace", "pack", "package", "page", "pages", "pain", "paint",
        "painting", "pair", "pale", "palm", "pan", "panel", "pant", "paper", "parent", "parents", "park",
        "parking", "part", "participate", "particle", "particular", "particularly", "partly", "partner",
        "partnership", "parts", "party", "pass", "passage", "passenger", "passion", "past", "patch",
        "path", "paths", "patient", "pattern", "pause", "pay", "payment", "peace", "peak", "peer", "pen",
        "penalty", "pending", "pepper", "per", "perceive", "percentage", "perception", "perfect", "perfectly",
        "perform", "performance", "perhaps", "period", "permanent", "permission", "permit", "personal",
        "personality", "personally", "personnel", "perspective", "persuade", "pet", "phase", "phenomenon",
        "philosophy", "phone", "phrase", "physical", "physically", "physician", "piano", "pick", "picture",
        "pie", "piece", "pig", "pile", "pilot", "pin", "pink", "pipe", "pitch", "plain", "plan", "plane",
        "planet", "planning", "plans", "plastic", "plate", "platform", "play", "player", "players", "playing",
        "pleasant", "pleasure", "plenty", "plot", "plus", "pocket", "poem", "poet", "poetry", "points",
        "pole", "police", "policy", "political", "politically", "politician", "politics", "poll", "pollution",
        "pool", "poor", "pop", "popular", "population", "porch", "port", "portion", "portrait", "portray",
        "pose", "position", "positive", "possess", "possibility", "possible", "possibly", "post", "pot",
        "potato", "potential", "potentially", "pound", "pour", "poverty", "powder", "power", "powerful",
        "practical", "practice", "pray", "prayer", "precisely", "predict", "prefer", "preference", "prepare",
        "prepared", "presence", "present", "presentation", "preserve", "president", "press", "pressure",
        "pretend", "pretty", "prevent", "previous", "previously", "price", "pride", "priest", "primarily",
        "primary", "prime", "principal", "principle", "print", "prior", "priority", "prison", "prisoner",
        "privacy", "probably", "procedure", "proceed", "processes", "produce", "producer", "production",
        "products", "profession", "professional", "professor", "profit", "programs", "progress", "projects",
        "promise", "promote", "proof", "proper", "properly", "property", "proportion", "proposal", "propose",
        "proposed", "prosecutor", "prospect", "protect", "protection", "protein", "protest", "proud",
        "prove", "provide", "provided", "provider", "province", "provision", "psychological", "publish",
        "publisher", "purchase", "pure", "purpose", "pursue", "qualify", "quality", "quarter", "queen",
        "questions", "quick", "quickly", "quiet", "quietly", "quit", "quite", "quote", "race", "racial",
        "radical", "radio", "rail", "rain", "raise", "range", "rank", "rapid", "rapidly", "rare", "rarely",
        "rate", "rates", "rather", "rating", "ratio", "raw", "reach", "reaction", "read", "reader",
        "reading", "ready", "real", "reality", "realize", "really", "reason", "reasonable", "recall",
        "receive", "recent", "recently", "recipe", "recognition", "recognize", "recommend", "recommendation",
        "recording", "recover", "recovery", "red", "reduce", "reduction", "refer", "reference", "reflect",
        "reflection", "reform", "refuse", "regard", "regarding", "regardless", "regime", "region", "regional",
        "register", "regular", "regularly", "regulate", "regulation", "reinforce", "reject", "relate",
        "related", "relation", "relationship", "relative", "relatively", "relax", "relevant", "relief",
        "religion", "religious", "rely", "remain", "remaining", "remarkable", "remember", "remind", "remote",
        "render", "repeat", "repeatedly", "replace", "reply", "report", "reporter", "represent", "representation",
        "representative", "republican", "reputation", "request", "require", "required", "requirement",
        "research", "researcher", "resemble", "reservation", "resident", "resist", "resistance", "resolution",
        "resolve", "resort", "resource", "resources", "respect", "respond", "respondent", "response",
        "responsibility", "responsible", "rest", "restaurant", "restore", "restriction", "results", "retain",
        "retire", "retirement", "reveal", "revenue", "review", "revolution", "rhythm", "rice", "rich",
        "rid", "ride", "rifle", "ring", "rise", "risk", "river", "road", "rock", "role", "roles", "roll",
        "romantic", "roof", "room", "root", "rope", "rose", "rough", "roughly", "round", "route", "routine",
        "row", "royal", "rub", "rule", "rules", "run", "running", "rural", "rush", "sacred", "sad",
        "safe", "safety", "sake", "salad", "salary", "sale", "sales", "salt", "same", "sample", "sanction",
        "sand", "satellite", "satisfaction", "satisfy", "sauce", "save", "saved", "saving", "saw", "scale",
        "scandal", "scared", "scenario", "scene", "schedule", "scheme", "scholar", "scholarship", "science",
        "scientific", "scientist", "scope", "score", "scream", "sea", "search", "season", "seat", "second",
        "secondary", "section", "sector", "secure", "security", "seed", "seek", "seem", "segment", "seize",
        "selection", "sell", "senate", "senator", "send", "senior", "sense", "sensitive", "sentence",
        "separate", "sequence", "series", "serious", "seriously", "serve", "services", "session", "set",
        "settle", "settlement", "seven", "several", "severe", "sex", "sexual", "shade", "shadow", "shake",
        "shall", "shape", "share", "shared", "sharp", "sheet", "shelf", "shell", "shelter", "shift",
        "shine", "ship", "shirt", "shit", "shock", "shoe", "shoot", "shooting", "shop", "shopping",
        "shore", "short", "shortly", "shot", "shoulder", "shout", "show", "shower", "shown", "shrug",
        "shut", "sick", "side", "sigh", "sight", "sign", "signal", "significance", "significant", "significantly",
        "silence", "silent", "silver", "similar", "similarly", "simple", "simply", "sin", "since", "sing",
        "singer", "single", "sink", "sir", "sister", "sit", "site", "sites", "situation", "six", "size",
        "ski", "skill", "skills", "skin", "sky", "slave", "sleep", "slice", "slide", "slight", "slightly",
        "slip", "slow", "slowly", "smart", "smell", "smile", "smoke", "smooth", "snap", "snow", "so-called",
        "soccer", "social", "society", "soft", "software", "soil", "solar", "soldier", "solid", "solution",
        "solve", "somebody", "somehow", "sometimes", "somewhat", "somewhere", "son", "song", "soon",
        "sophisticated", "sorry", "sort", "soul", "soup", "south", "southern", "soviet", "space", "spanish",
        "speak", "special", "specialist", "species", "specific", "specifically", "speed", "spend", "spending",
        "spin", "spirit", "spiritual", "split", "spokesman", "sport", "spot", "spread", "spring", "square",
        "squeeze", "Lists", "stable", "staff", "stage", "stair", "stake", "stand", "standard", "standing",
        "star", "stare", "start", "started", "state", "statement", "states", "station", "statistics",
        "stay", "steady", "steal", "steel", "step", "steps", "stick", "stock", "stomach", "stone", "stood",
        "stop", "stopped", "storage", "store", "storm", "story", "straight", "strange", "stranger",
        "strategic", "strategy", "street", "strength", "strengthen", "stress", "stretch", "strict",
        "strike", "strip", "stroke", "strong", "strongly", "structure", "struggle", "student", "students",
        "studio", "stuff", "stupid", "style", "subject", "submit", "subsequent", "substance", "substantial",
        "succeed", "successful", "successfully", "sudden", "suddenly", "sue", "suffer", "sufficient",
        "sugar", "suggest", "suggestion", "suicide", "suit", "summer", "summit", "sun", "super", "supply",
        "suppose", "supposed", "supreme", "sure", "surely", "surface", "surgery", "surprise", "surprised",
        "surprising", "surround", "survey", "survival", "survive", "survivor", "suspect", "sustain",
        "swear", "sweep", "sweet", "swim", "swing", "symbol", "symptom", "systems", "tables", "tactic",
        "tail", "tale", "talent", "talk", "talking", "tall", "tank", "tap", "tape", "task", "tasks",
        "taste", "tax", "taxpayer", "tea", "teach", "teacher", "teaching", "team", "teams", "tear",
        "technical", "technique", "technology", "teen", "teenager", "telephone", "telescope", "television",
        "tell", "temperature", "temporary", "ten", "tend", "tendency", "tennis", "tension", "tent",
        "term", "terms", "terrible", "territory", "terror", "terrorism", "terrorist", "testify", "testimony",
        "testing", "text", "theater", "theme", "themselves", "then", "theory", "therapy", "therefore",
        "thick", "thin", "things", "thinking", "third", "thirty", "those", "thought", "thousand", "threat",
        "threaten", "throat", "throughout", "throw", "thus", "ticket", "tie", "tight", "till", "time",
        "times", "tiny", "tip", "tire", "tired", "tissue", "title", "tobacco", "toe", "together", "tomato",
        "tone", "tongue", "tool", "tools", "tooth", "top", "topic", "toss", "total", "totally", "touch",
        "tough", "tour", "tourist", "tournament", "toward", "towards", "tower", "town", "toy", "track",
        "trade", "tradition", "traditional", "traffic", "tragedy", "trail", "train", "training", "transfer",
        "transform", "transformation", "transition", "translate", "translation", "transport", "transportation",
        "trap", "trash", "travel", "treat", "treatment", "treaty", "tree", "tremendous", "trend", "trial",
        "tribe", "trick", "trip", "troop", "trouble", "truck", "truly", "trust", "truth", "try", "trying",
        "tube", "tunnel", "turn", "turned", "twelve", "twenty", "twice", "twin", "types", "typical",
        "typically", "ugly", "ultimate", "ultimately", "unable", "uncle", "under", "undergo", "understand",
        "understanding", "unfortunately", "uniform", "union", "unique", "unit", "united", "universal",
        "universe", "university", "unknown", "unless", "unlike", "unlikely", "until", "unusual", "upon",
        "upper", "urban", "urge", "used", "useful", "user", "users", "usual", "usually", "utility",
        "vacation", "valid", "valley", "valuable", "variable", "variation", "variety", "various", "vary",
        "vast", "vegetable", "vehicle", "venture", "version", "versus", "vessel", "veteran", "via",
        "victim", "victory", "view", "viewer", "views", "village", "violate", "violation", "violence",
        "violent", "virtual", "virtually", "virtue", "virus", "vision", "visit", "visitor", "visual",
        "vital", "volume", "volunteer", "vote", "voter", "vulnerable", "wage", "wait", "waiting", "wake",
        "walk", "walking", "wall", "wander", "warm", "warn", "wash", "waste", "watch", "watching", "wave",
        "weak", "wealth", "wealthy", "weapon", "wear", "weather", "web", "website", "wedding", "week",
        "weekend", "weekly", "weeks", "weigh", "weight", "welfare", "west", "western", "wet", "whatever",
        "wheel", "whenever", "whereas", "whether", "whisper", "white", "whole", "whom", "whose", "wide",
        "widely", "wife", "wild", "willing", "win", "wind", "wine", "wing", "winner", "winter", "wipe",
        "wire", "wisdom", "wise", "wish", "withdraw", "within", "witness", "woman", "women", "wonder",
        "wonderful", "wood", "wooden", "work", "worker", "working", "works", "workshop", "worn", "worry",
        "worse", "worth", "wound", "wrap", "writer", "writing", "wrong", "yard", "yeah", "year", "yell",
        "yellow", "yield", "young", "yours", "yourself", "youth", "zone",
    ];

    if EN_DICTIONARY.contains(&word_lower) {
        return true;
    }

    // Проверяем стандартные английские словоформы только без генерации несуществующих слов (никаких stem_e для -s!)
    for suffix in &["ing", "ed", "es", "er", "ly", "s"] {
        if let Some(stem) = word_lower.strip_suffix(suffix) {
            if stem.len() >= 4
                && EN_DICTIONARY.contains(&stem)
                && !matches!(
                    stem,
                    "the" | "and" | "for" | "are" | "but" | "not" | "you" | "all" | "any" | "can"
                        | "had" | "her" | "was" | "our" | "out" | "him" | "his" | "how" | "who"
                        | "did" | "its" | "she" | "too" | "yes" | "yet" | "that" | "with" | "this"
                        | "your" | "from" | "they" | "been" | "very" | "when" | "here" | "just"
                        | "many" | "more" | "only" | "over" | "such" | "than" | "them" | "were"
                        | "what" | "where" | "which" | "while" | "about" | "after" | "again"
                        | "below" | "could" | "every" | "never" | "their" | "there" | "these"
                        | "three" | "would" | "always" | "around" | "before" | "better" | "should"
                        | "though" | "please"
                )
            {
                return true;
            }
            // Учет немой 'e' ТОЛЬКО для -ing и -ed (make -> making, update -> updated), и только для регулярных глагольных основ
            if matches!(*suffix, "ing" | "ed") {
                let stem_e = format!("{}e", stem);
                if stem_e.len() >= 4
                    && EN_DICTIONARY.contains(&stem_e.as_str())
                    && !matches!(
                        stem_e.as_str(),
                        "there" | "where" | "here" | "these" | "those" | "three" | "before"
                            | "people" | "write" | "take" | "make" | "come" | "came" | "gave"
                            | "give" | "have" | "were" | "more" | "some" | "same" | "none"
                            | "once" | "else" | "true" | "false"
                    )
                {
                    return true;
                }
            }
        }
    }

    false
}

fn is_valid_english_word(word_lower: &str) -> bool {
    if is_recognized_english_word(word_lower) {
        return true;
    }

    const TECH_AND_SHORT_EN: &[&str] = &[
        "http", "https", "html", "scss", "less", "sass", "grpc", "glfw", "llvm", "std", "src", "pkg",
        "npm", "npx", "pnpm", "git", "ssh", "ssl", "tls", "tcp", "udp", "utf", "rgb", "rgba", "hsl",
        "svg", "png", "jpg", "jpeg", "webp", "gif", "mp3", "mp4", "mkv", "wav", "ogg", "flac", "pdf",
        "txt", "doc", "docx", "xls", "xlsx", "csv", "xml", "yml", "yaml", "toml", "json", "sql", "jwt",
        "sdk", "cli", "api", "gui", "ui", "ux", "ai", "ml", "dl", "llm", "stt", "tts", "ocr", "cpu",
        "gpu", "npu", "ram", "rom", "ssd", "hdd", "usb", "hdmi", "bios", "uefi", "ctrl", "alt", "win",
        "cmd", "ps1", "bat", "exe", "msi", "dll", "sys", "bin", "usr", "var", "tmp", "cfg", "ini",
        "env", "log", "err", "msg", "ptr", "str", "vec", "fmt", "idx", "len", "max", "min", "sum",
        "avg", "cnt", "req", "res", "ctx", "app", "dev", "prod", "test", "spec", "mock", "init",
        "sync", "lynx", "myth", "hymn", "rhythm", "crypt", "nymph", "gym", "dry", "fly", "sky", "try",
        "cry", "shy", "why", "spy", "fry", "ply", "pry", "wry", "nth", "mrs", "ms", "mr", "dr", "st",
        "url", "uri", "urn", "dns", "vpn", "nat", "lan", "wan", "mac", "ip", "id", "ok", "no", "on",
        "in", "it", "if", "is", "as", "at", "by", "to", "of", "or", "so", "up", "go", "do", "be",
        "we", "he", "me", "my", "us", "am", "an", "vs", "qa", "hr", "pr", "js", "ts", "py", "rs",
        "db", "os", "pc", "tv", "vr", "ar", "fps", "dpi", "ppi", "hz", "khz", "mhz", "ghz", "buf",
        "prev", "css", "obj", "ffmpeg", "cpp", "mpeg", "ffi", "gdi", "cmp", "rev", "lru", "sqrt",
        "div", "nav", "wss", "pcm", "dsp", "ssml", "gzip", "zstd", "rpm", "hwnd", "btn", "btns",
        "href", "xmlns", "gpt", "trpc", "zod", "bun", "deno", "utf8", "base64",
    ];

    if TECH_AND_SHORT_EN.contains(&word_lower) {
        return true;
    }

    // Только длинные однозначно английские суффиксы (без "ck"="сл", "th"="ер", "ch"="ср", "sh"="ыр", "ph"="зр", "ea"="уф"!)
    if word_lower.chars().all(|c| c.is_ascii_lowercase()) {
        for en_pattern in &[
            "tion", "sion", "ment", "ness", "able", "ible", "ture", "ance", "ence", "ious", "eous",
            "ight", "ough", "ould",
        ] {
            if word_lower.contains(en_pattern) {
                return true;
            }
        }
    }

    false
}

fn is_domain_or_filename_like(en_lower: &str) -> bool {
    let core = en_lower.trim_end_matches(|c| matches!(c, ',' | '.' | ';' | ':'));
    if core.is_empty() {
        return false;
    }

    // IPv4 адреса (192.168.0.1, 127.0.0.1)
    let segments: Vec<&str> = core.split('.').collect();
    if segments.len() == 4
        && segments
            .iter()
            .all(|seg| !seg.is_empty() && seg.len() <= 3 && seg.chars().all(|c| c.is_ascii_digit()))
    {
        return true;
    }

    if let Some((left, ext)) = core.rsplit_once('.') {
        if !left.is_empty()
            && ext.len() >= 2
            && !left.starts_with('.')
            && !left.ends_with('.')
            && !left.contains("..")
            && left.chars().any(|c| c.is_ascii_alphanumeric())
            && left.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
            && ext.chars().all(|c| c.is_ascii_alphanumeric())
        {
            if left.contains('.') {
                return true;
            }

            const KNOWN_UNAMBIGUOUS_EXTS: &[&str] = &[
                // gTLDs & new TLDs
                "com", "org", "net", "edu", "gov", "mil", "int", "info", "biz", "name", "pro",
                "dev", "app", "page", "web", "site", "website", "online", "tech", "store", "shop",
                "club", "xyz", "top", "vip", "icu", "fun", "space", "link", "click", "live",
                "life", "world", "work", "cloud", "digital", "agency", "studio", "design", "media",
                "news", "blog", "press", "wiki", "docs", "help", "support", "email", "chat", "bot",
                "new", "run", "codes", "tools", "systems", "solutions", "services", "network",
                "company", "group", "team", "center", "zone", "today", "plus", "one", "win", "art",
                "games", "game", "video", "audio", "music", "photo", "social", "community",
                "market", "finance", "money", "cash", "pay", "bank", "trade", "capital", "ventures",
                "fund", "host", "hosting", "domains", "academy", "school", "courses", "care",
                "health", "fit", "cafe", "bar", "pub", "travel", "city", "house", "land", "estate",
                "build", "auto", "cars", "software", "science", "data", "security", "local",
                "localhost", "internal", "test", "onion",
                // Однозначные ccTLD ('ю' + ext не встречается в реальных русских словах)
                "ru", "su", "by", "ua", "uz", "kg", "az", "md", "lv", "lt", "ee",
                "io", "ai", "co", "me", "cc", "gg", "sh", "ws", "vc", "ly", "be", "to", "so",
                "is", "fr", "uk", "us", "eu", "au", "cn", "jp", "kr", "in", "tr", "ae",
                "il", "pl", "nl", "ch", "at", "se", "no", "fi", "dk", "es", "pt", "br",
                "mx", "ar", "cl", "pe", "vn", "th", "sg", "id", "ph", "my", "hk", "tw", "nz",
                // Однозначные расширения файлов
                "exe", "msi", "dll", "sys", "bat", "cmd", "ps1", "bin",
                "html", "htm", "css", "scss", "less", "jsx", "tsx", "mjs", "cjs", "vue", "svelte",
                "json", "toml", "yaml", "yml", "xml", "csv", "ini", "cfg", "conf", "env", "lock",
                "log", "txt", "rtf", "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "java",
                "swift", "cpp", "hpp", "php", "sql", "lua", "png", "jpg", "jpeg", "gif", "webp",
                "svg", "ico", "mp3", "wav", "ogg", "flac", "mp4", "mkv", "webm", "zip", "rar",
                "tar", "gz", "zstd", "onnx", "gguf", "js", "ts", "rs", "py", "go",
            ];
            if KNOWN_UNAMBIGUOUS_EXTS.contains(&ext) {
                return true;
            }

            // Короткие TLD/расширения, которые пересекаются с русскими словами на '-ю..'
            // ("кастрюля"=rfcnh.kz, "клюем"=rk.tv, "клюву"=rk.de, "плюсы"=gk.cs)
            const KNOWN_AMBIGUOUS_SHORT_EXTS: &[&str] = &[
                "kz", "tv", "de", "it", "cs", "kt", "rb", "ca", "cz", "ge", "am", "im", "fm",
            ];
            if KNOWN_AMBIGUOUS_SHORT_EXTS.contains(&ext) {
                let left_has_domain_marker = left
                    .chars()
                    .any(|c| matches!(c, 'a' | 'e' | 'i' | 'o' | 'u' | 'y' | '-' | '_') || c.is_ascii_digit());
                if left_has_domain_marker || is_valid_english_word(left) {
                    return true;
                }
            }
        }
    }
    false
}

fn strip_matching_en_wrapper(en_lower: &str) -> &str {
    let core = en_lower.trim_end_matches(|c| matches!(c, ',' | '.' | ';' | ':'));
    for (open, close) in [
        ("[", "]"),
        ("{", "}"),
        ("<", ">"),
        ("'", "'"),
        ("\"", "\""),
        ("`", "`"),
    ] {
        if let Some(rest) = core.strip_prefix(open) {
            if let Some(inner) = rest.strip_suffix(close) {
                return inner;
            }
        }
    }
    core
}

fn is_english_contraction(en_lower: &str) -> bool {
    let core = en_lower.trim_end_matches(|c| matches!(c, ',' | '.' | ';' | ':' | '?' | '!'));
    if matches!(core, "o'clock" | "y'all" | "ma'am") {
        return true;
    }
    if let Some((stem, suffix)) = core.split_once('\'') {
        if !stem.is_empty()
            && !suffix.is_empty()
            && stem.chars().all(|c| c.is_ascii_alphabetic())
            && suffix.chars().all(|c| c.is_ascii_alphabetic())
        {
            if core.ends_with("n't") {
                return stem.len() >= 3
                    && stem[..stem.len() - 1]
                        .chars()
                        .any(|c| matches!(c, 'a' | 'e' | 'i' | 'o' | 'u' | 'y'));
            }
            if matches!(suffix, "s" | "re" | "ve" | "ll" | "d" | "m") {
                return stem == "i" || is_valid_english_word(stem);
            }
        }
    }
    false
}

fn has_internal_ru_layout_punctuation(en_lower: &str) -> bool {
    if en_lower.chars().any(|c| c.is_ascii_digit())
        || is_domain_or_filename_like(en_lower)
        || is_english_contraction(en_lower)
    {
        return false;
    }
    let core = en_lower.trim_end_matches(|c| matches!(c, ',' | '.' | ';' | ':'));
    let inner = strip_matching_en_wrapper(core);
    if inner != core && !inner.is_empty() && is_valid_english_word(inner) {
        return false;
    }
    core.chars().count() >= 2
        && core.chars().any(|c| c.is_ascii_alphabetic())
        && core.chars().any(|c| {
            matches!(
                c,
                ';' | ':' | ',' | '<' | '.' | '>' | '[' | '{' | ']' | '}' | '\'' | '"' | '`' | '~'
            )
        })
}

fn has_valid_russian_phonotactics(ru_lower: &str) -> bool {
    let chars: Vec<char> = ru_lower.chars().collect();
    if chars.len() < 3 {
        return false;
    }

    // Все символы должны быть русскими буквами
    if !chars.iter().all(|&c| ('а'..='я').contains(&c) || c == 'ё') {
        return false;
    }

    // Русские слова не начинаются с ы, ь, ъ
    if matches!(chars[0], 'ы' | 'ь' | 'ъ') {
        return false;
    }
    // Слова на 'й' — только йод/йог/йогурт/йорк/йошкар
    if chars[0] == 'й' && !ru_lower.starts_with("йо") {
        return false;
    }

    // В русском слове из 3+ букв обязательно должна быть хотя бы одна гласная
    let is_ru_vowel = |c: char| matches!(c, 'а' | 'о' | 'у' | 'ы' | 'э' | 'я' | 'е' | 'ё' | 'и' | 'ю');
    if !chars.iter().any(|&c| is_ru_vowel(c)) {
        return false;
    }

    // Не более 4 согласных подряд (встреть/взгляд легальны, 5+ — нет)
    let mut cons_run = 0;
    for &c in &chars {
        if !is_ru_vowel(c) && c != 'ь' && c != 'ъ' {
            cons_run += 1;
            if cons_run >= 5 {
                return false;
            }
        } else {
            cons_run = 0;
        }
    }

    // Не более 2 одинаковых букв подряд
    if chars.windows(3).any(|w| w[0] == w[1] && w[1] == w[2]) {
        return false;
    }

    // Невозможные в русском языке биграммы и триграммы (отсекают ложные срабатывания от английских слов)
    const IMPOSSIBLE_RU_PAIRS: &[&str] = &[
        "ьь", "ъъ", "ьъ", "ъь", "ыь", "ьы", "ъы", "ыъ", "йь", "йъ", "йы",
        "жы", "шы", "чы", "щы", "щэ", "шэ", "жэ", "чэ", "цэ",
        "уы", "аы", "оы", "еы", "иы", "яы", "юы", "эы", "ыы", "уу", "аа",
        "эа", "эо", "эу", "эе", "эи", "эя", "эю", "эё",
        "уь", "аь", "оь", "еь", "иь", "яь", "юь", "эь", "гь", "кь", "хь", "ць",
        "йа", "йу", "йэ", "йя", "йю", "йё", "йи",
        "чщ", "щч", "жш", "шж", "цщ", "щц", "цч", "чц", "шщ", "щщ", "чз", "шз", "жз", "жц", "шц",
        "щг", "щц", "щз", "щд", "щл", "щв", "щп", "щф", "щм", "щк", "щт", "щс", "щр", "щш", "щж", "щх", "щй", "щя", "щю",
        "цр", "цш", "цг", "цн", "цд", "цт", "цф", "цщ", "цй", "цч", "цб", "цж", "цз", "цл", "цм", "цп", "цх",
        "фд", "фз", "фп", "фщ", "фц", "фч", "фй", "фш", "фж", "фх", "фв", "фм", "фь", "фг", "фс",
        "ьу", "ьщ", "ьд", "ьп", "ьв", "ьи", "феу", "шиг", "геу", "еуч", "зуф", "куй",
        "штп", "шпре", "ешщт", "ышщт", "ьуте", "туыы", "фиду", "шиду", "егку", "фтсу", "утсу",
    ];
    for pair in IMPOSSIBLE_RU_PAIRS {
        if ru_lower.contains(pair) {
            return false;
        }
    }
    if ru_lower.contains("ьф") && !ru_lower.contains("льф") {
        return false;
    }
    if ru_lower.contains("ьш") && !ru_lower.contains("льш") && !ru_lower.contains("ньш") {
        return false;
    }
    if ru_lower.contains("ьз") && !ru_lower.contains("льз") {
        return false;
    }
    if ru_lower.contains("ьк") && !ru_lower.contains("льк") && !ru_lower.contains("ньк") {
        return false;
    }
    if ru_lower.ends_with("фн") {
        return false;
    }

    true
}

fn is_impossible_english_word(en_lower: &str) -> bool {
    let chars: Vec<char> = en_lower.chars().collect();
    if chars.len() < 3 {
        return false;
    }
    if is_valid_english_word(en_lower) {
        return false;
    }
    if en_lower.chars().any(|c| c.is_ascii_digit())
        || is_domain_or_filename_like(en_lower)
        || is_english_contraction(en_lower)
    {
        return false;
    }
    // Наличие спецсимволов внутри слова, которые в RU раскладке являются буквами х, ъ, ж, э, б, ю, ё
    if chars.iter().any(|&c| matches!(c, '[' | ']' | '{' | '}' | ';' | ':' | '\'' | '"' | ',' | '<' | '.' | '>' | '`' | '~')) {
        return true;
    }
    let is_en_vowel = |c: char| matches!(c, 'a' | 'e' | 'i' | 'o' | 'u' | 'y');
    if !chars.iter().any(|&c| is_en_vowel(c)) {
        return true;
    }
    // В английском 'q' всегда идет перед 'u'
    for i in 0..chars.len() {
        if chars[i] == 'q' && chars.get(i + 1) != Some(&'u') {
            return true;
        }
    }
    // Обычные английские слова не заканчиваются на j, v, q
    if matches!(chars.last(), Some(&'j') | Some(&'v') | Some(&'q')) {
        return true;
    }
    // В английском 'j' не идет перед согласной и после большинства согласных
    for w in chars.windows(2) {
        let (a, b) = (w[0], w[1]);
        if a == 'j' && !matches!(b, 'a' | 'e' | 'i' | 'o' | 'u') {
            return true;
        }
        if b == 'j' && !matches!(a, 'a' | 'e' | 'i' | 'o' | 'u' | 'd' | 'b' | 'n' | 'r') {
            return true;
        }
    }
    // В начале английского слова 'y' всегда согласная и требует гласной a/e/i/o/u после себя
    let (c0, c1) = (chars[0], chars[1]);
    if c0 == 'y' && !matches!(c1, 'a' | 'e' | 'i' | 'o' | 'u') {
        return true;
    }
    if !is_en_vowel(c0) && !is_en_vowel(c1) {
        if matches!(c0, 'h' | 'l' | 'n' | 'v' | 'x' | 'z' | 'm' | 'j' | 'q') {
            return true;
        }
        if c0 == 'r' && c1 != 'h' {
            return true;
        }
        if matches!(c0, 'b' | 'f') && !matches!(c1, 'l' | 'r') {
            return true;
        }
        if c0 == 'd' && !matches!(c1, 'r' | 'w') {
            return true;
        }
        if c0 == 'c' && !matches!(c1, 'h' | 'l' | 'r' | 'z') {
            return true;
        }
        if c0 == 'g' && !matches!(c1, 'h' | 'l' | 'n' | 'r') {
            return true;
        }
        if c0 == 'k' && !matches!(c1, 'n' | 'r' | 'l' | 'w') {
            return true;
        }
        if c0 == 'p' && !matches!(c1, 'h' | 'l' | 'n' | 'r' | 's' | 't') {
            return true;
        }
        if c0 == 't' && !matches!(c1, 'h' | 'r' | 'w' | 's') {
            return true;
        }
    }
    if en_lower.starts_with("uh") {
        return true;
    }
    // Типичные русские окончания в EN-раскладке, невозможные в обычных английских словах
    for end2 in &[
        "nm", "cz", "tn", "bn", "fn", "zn", "fz", "zz", "jt", "jd", "td", "tq",
        "sq", "bq", "jq", "bz", "jr", "tr", "br", "yf", "df", "pf", "nf",
        "hf", "kf", "gf", "cf", "wf", "xf", "yj", "rj", "nj", "dj",
        "lj", "hj", "vj", "cj", "wj", "uf", "bk", "fk", "tk", "zk", "vf",
        "vb", "bb", "bt", "rb", "nb", "yb", "hb", "kb", "lb", "db", "pb",
        "gb", "cb", "xb", "fq", "zq", "eq",
    ] {
        if en_lower.ends_with(end2) {
            return true;
        }
    }
    for end3 in &["tys", "bys", "yst", "ytt", "btt"] {
        if en_lower.ends_with(end3) {
            return true;
        }
    }
    let mut cons_run = 0;
    for &c in &chars {
        if !is_en_vowel(c) {
            cons_run += 1;
            if cons_run >= 5 {
                return true;
            }
        } else {
            cons_run = 0;
        }
    }
    false
}

fn is_recognized_russian_word(ru_lower: &str, en_source_lower: &str) -> bool {
    if !has_valid_russian_phonotactics(ru_lower) {
        return false;
    }

    const RU_DICTIONARY: &[&str] = &[
        // Местоимения, союзы, предлоги, частицы, наречия и числительные (3+ букв)
        "это", "как", "так", "все", "всё", "она", "они", "оно", "мне", "мои", "мой", "моя", "моё",
        "его", "ему", "них", "ним", "ими", "нам", "вам", "нас", "вас", "кто", "что", "где",
        "тут", "там", "вот", "уже", "еще", "ещё", "нет", "для", "без", "под", "над", "при", "про",
        "или", "если", "чтобы", "чтоб", "хотя", "зато", "либо", "тоже", "также", "даже", "лишь",
        "только", "просто", "очень", "сейчас", "сегодня", "завтра", "вчера", "потом", "тогда",
        "когда", "всегда", "никогда", "иногда", "совсем", "вообще", "конечно", "наверное", "может",
        "можно", "нужно", "надо", "нельзя", "хорошо", "плохо", "лучше", "хуже", "больше", "меньше",
        "раньше", "позже", "быстро", "долго", "сразу", "вместе", "рядом", "около", "вокруг", "внутри",
        "внутрь", "внизу", "вверху", "слева", "справа", "спереди", "сзади", "сверху", "снизу",
        "после", "перед", "между", "через", "снова", "опять", "почему", "потому", "зачем", "откуда",
        "куда", "сюда", "туда", "оттуда", "отсюда", "столько", "сколько", "несколько", "каждый",
        "любой", "другой", "другая", "другое", "другие", "других", "другим", "друзья", "друзей",
        "такой", "какой", "какие", "какая", "какое", "такие", "такая", "такое",
        "этот", "эта", "эти", "эту", "этого", "этом", "этой", "этих", "этим", "весь", "вся", "всю", "всех", "всем",
        "самый", "самая", "самое", "самые", "свой", "своя", "своё", "свои", "своих", "твой", "твоя",
        "наш", "наша", "наше", "наши", "ваш", "ваша", "ваше", "ваши", "себя", "себе", "собой",
        "меня", "тебя", "тебе", "мной", "тобой", "него", "неё", "них", "ничего", "никого", "никто",
        "один", "одна", "одно", "одни", "одну", "одного", "одной", "одним", "однажды",
        "два", "две", "двух", "три", "трех", "трёх", "четыре", "пять", "шесть", "семь", "восемь", "девять", "десять",
        "много", "мало", "чуть", "почти", "пусть", "будто", "иначе", "именно", "особенно", "обязательно",
        "кем", "чем", "тем", "тех", "той", "том", "сам", "сама", "само", "сами", "оба", "обе", "обо",
        // Приветствия и частые разговорные слова
        "привет", "здравствуйте", "спасибо", "пожалуйста", "извините", "простите", "пока", "ладно",
        "понятно", "отлично", "супер", "класс", "нормально", "точно", "верно", "правда", "кстати",
        "например", "короче", "смотри", "слушай", "давай", "давайте", "скажи", "скажите", "помоги",
        "интересно", "приятно", "вероятно", "бесплатно", "обратно", "смешно", "страшно", "скучно",
        "грустно", "честно", "известно", "легко", "далеко", "глубоко", "высоко", "широко", "близко",
        "низко", "редко", "громко", "тихо", "сухо", "тепло", "светло", "темно", "сложно", "срочно",
        // Частые глаголы и их формы
        "быть", "есть", "был", "была", "было", "были", "будет", "будут", "буду", "будем", "будешь", "будь",
        "делать", "сделать", "делаю", "делает", "делаем", "сделал", "сделала", "сделали", "сделаем",
        "сказать", "говорить", "говорю", "говорит", "сказал", "сказала", "сказали", "скажет",
        "знать", "знаю", "знает", "знаем", "знают", "знал", "знала", "узнать", "понимать", "понять",
        "понимаю", "понял", "поняла", "думать", "думаю", "думает", "думал", "подумать", "решить", "решил", "решили",
        "работать", "работает", "работаю", "работал", "смотреть", "смотрю", "смотрит", "посмотреть",
        "видеть", "вижу", "видит", "увидеть", "увидел", "хотеть", "хочу", "хочет", "хотим", "хотят", "хотел",
        "мочь", "могу", "может", "можем", "могут", "смог", "смогла", "идти", "иду", "идет", "идём", "идут", "шла",
        "пойти", "пошел", "пошёл", "пошла", "ехать", "приехать", "стоять", "стоит", "стою", "сидеть", "сидит", "сижу",
        "лежать", "лежит", "жить", "живет", "живёт", "живу", "ждать", "жду", "ждет", "ждёт", "писать", "пишу",
        "пишет", "написать", "написал", "читать", "читаю", "читает", "прочитать", "дать", "давать", "даю",
        "брать", "взять", "взял", "взяла", "беру", "получить", "получил", "найти", "нашел", "нашёл", "нашла",
        "поставить", "поставил", "поставила", "открыть", "открыл", "открывает", "закрыть", "закрыл",
        "удалить", "удалил", "добавить", "добавил", "изменить", "проверить", "запустить", "скачать",
        "запусти", "покажи", "напиши", "удали", "обнови", "установи", "исправь", "сделай", "проверь",
        "объясни", "переведи", "найди", "выбери", "повтори", "сохрани", "загрузи", "открой", "закрой",
        "добавь", "скачай", "создай", "прочитай", "попробуй", "используй", "начни", "останови",
        "перезапусти", "подключи", "отключи", "включи", "выключи", "посмотри", "подожди", "расскажи",
        "подскажи", "выложи", "собери", "отправь", "поставь", "оставь", "вставь", "замени",
        "купить", "купил", "люблю", "учу", "слышать", "услышал", "слушать", "держать", "вернуться",
        "кажется", "нравится", "случилось", "осталось", "сравнить",
        // Частые существительные и прилагательные (включая короткие и коллизионные формы: рук, руку, руки, уму, внук и др.)
        "человек", "люди", "людей", "время", "времени", "жизнь", "жизни", "день", "дня", "дней",
        "ночь", "утро", "утра", "утру", "утром", "вечер", "год", "года", "лет", "месяц", "неделя", "недели",
        "час", "часа", "минута", "минут", "сек", "мин", "работа", "работы", "работу", "дело", "дела",
        "место", "места", "слово", "слова", "слов", "вопрос", "ответ", "сторона", "страна", "город",
        "дом", "дома", "рука", "руки", "рук", "руку", "руке", "нога", "ноги", "ног", "ногу", "голова",
        "глаза", "глаз", "друг", "друга", "другу", "семья", "деньги", "денег", "проблема", "ошибка",
        "ошибки", "система", "системы", "программа", "приложение", "компьютер", "телефон", "смартфон",
        "интернет", "сайт", "сервер", "модель", "модели", "текст", "текста", "голос", "голоса", "запись",
        "записи", "перевод", "экран", "экрана", "кнопка", "кнопки", "папка", "папки", "файл", "файлы",
        "окно", "окна", "меню", "список", "списке", "настройки", "раскладка", "озвучка", "капсула", "виджет",
        "новый", "новая", "новое", "новые", "старый", "старая", "большой", "большая", "маленький",
        "хороший", "хорошая", "плохой", "первый", "первая", "второй", "последний", "главный", "нужный",
        "важный", "полный", "простой", "сложный", "русский", "английский", "сильный", "сильная",
        "любовь", "помощь", "правда", "смысл", "результат", "вариант", "пример", "порядок", "случай",
        "мысль", "мысли", "дверь", "ветер", "дерево", "берег", "сердце", "смерть", "уверен", "размер",
        "номер", "мастер", "среди", "среда", "средний", "средство", "срок", "чудо", "тело", "небо",
        "лето", "вино", "кино", "пиво", "мясо", "лицо", "яйцо", "кольцо", "письмо", "число", "масло",
        "стекло", "кресло", "книга", "книги", "книгу", "улица", "улице", "музыка", "группа", "группы",
        "служба", "дружба", "машина", "комната", "картина", "причина", "половина", "середина", "вершина",
        "глубина", "ширина", "ширины", "ширине", "ширину", "длина", "высота", "красота", "чистота",
        "темнота", "простота", "газета", "планета", "монета", "ракета", "защита", "зарплата", "почта",
        "мечта", "валюта", "тема", "схема", "реклама", "форма", "норма", "платформа", "фирма", "тюрьма",
        "зима", "сумма", "стена", "цена", "сцена", "замена", "отмена", "перемена", "охрана", "война",
        "тайна", "волна", "луна", "жена", "тишина", "шина", "шины", "шине", "шину", "весна", "дорога",
        "тревога", "услуга", "услуги", "подруга", "бумага", "кожа", "лужа", "продажа", "крыша", "душа",
        "каша", "пища", "роща", "удача", "задача", "передача", "встреча", "тысяча", "страница", "граница",
        "больница", "столица", "птица", "таблица", "разница", "пятница", "лестница", "гостиница",
        "уму", "внук", "знак", "знака", "знаки", "фраза", "фразы", "фразу", "фраз", "пункт", "пункты",
        "пуск", "флаг", "флаги", "шапка", "шапки", "шапку", "шапке", "шкала", "шкалы", "шкале", "шкалу",
        "анализ", "центр", "сдвиг", "сдвиги", "сдвиге", "путь", "пути", "суть", "круг", "звук", "брат",
        "край", "рай", "май", "бой", "чай", "нож", "муж", "душ", "зал", "сад", "лес", "кот", "сон",
        "мир", "код", "ход", "шаг", "лог", "бит", "тип", "мал", "шум", "дан", "вид", "хук", "кэш",
        "имя", "бар", "тон", "пар", "тег", "пул", "баг", "мог", "игр", "йод", "йог", "указан", "сутки",
        "пуст", "пустые", "нули", "курсив", "щит", "щите", "индекс", "индексу", "акцент", "акценты",
        "ниже", "выше", "ближе", "шире", "чаще", "реже", "проще", "тише", "громче", "далее", "ранее",
        "скорее", "точнее", "быстрее", "раз", "раза", "сто", "ста", "чат", "чате", "чата", "чек",
        "чеки", "вес", "век", "счет", "счёт", "нос", "рот", "ухо", "уши", "пол", "пола", "сок",
        "суп", "сыр", "газ", "ток", "дым", "снег", "ключ", "план", "факт", "курс", "банк", "долг",
        "плюс", "риск", "шанс", "ряд", "род", "бег", "бок", "быт", "зов", "зуб", "подтверждаю",
        "глюк", "глюки", "глючит", "трюк", "трюки", "крюк", "крюки", "брюки",
    ];

    if RU_DICTIONARY.contains(&ru_lower) {
        return true;
    }

    // Явный маркер русской раскладки: знаки препинания (';', ':', ',', '[', ']', ''', '`', '.')
    // внутри или в начале слова, не являющегося доменом, файлом или английским сокращением
    if has_internal_ru_layout_punctuation(en_source_lower) {
        return true;
    }

    // Длинные слова (4+ букв), невозможные в английской фонетике и допустимые в русской фонотактике,
    // распознаём без узкого белого списка морфем (закрывает -аю/-яю/-лю/-рю/-лся, жа/жи/же/жу/жо, -од/-нт/-кт/-ец)
    if ru_lower.chars().count() >= 4 && is_impossible_english_word(en_source_lower) {
        return true;
    }

    false
}

fn is_valid_pending_short_word(word_current: &str, word_alternate: &str, first_layout_is_en: bool) -> bool {
    let char_len = word_current.chars().count();
    if !(1..=2).contains(&char_len) || word_alternate.chars().count() != char_len {
        return false;
    }
    if !has_normal_word_casing_min(word_current, 1) || !has_normal_word_casing_min(word_alternate, 1) {
        return false;
    }
    let alt_lower = word_alternate.to_lowercase();
    if first_layout_is_en {
        const VALID_RU_SHORT: &[&str] = &[
            "а", "в", "и", "к", "о", "с", "у", "я",
            "не", "на", "но", "по", "за", "из", "от", "до", "же", "бы", "ли", "то", "мы", "вы",
            "он", "ты", "да", "ну", "во", "со", "ко", "об", "ни", "ее", "её", "им", "их", "ей",
            "ем", "уж", "ту", "та", "те", "че", "чё", "ах", "ох", "эх", "ух", "ой", "ай", "эй",
            "юг", "еж", "ёж", "хм",
        ];
        VALID_RU_SHORT.contains(&alt_lower.as_str())
    } else {
        const VALID_EN_SHORT: &[&str] = &[
            "a", "i",
            "in", "on", "it", "is", "if", "to", "of", "or", "by", "my", "we", "he", "me", "be",
            "do", "go", "so", "up", "at", "as", "an", "no", "us", "am", "ok", "hi",
        ];
        VALID_EN_SHORT.contains(&alt_lower.as_str())
    }
}

fn should_autocorrect_single_letter_word(
    word_current: &str,
    word_alternate: &str,
    first_layout_is_en: bool,
    delim: DelimiterKind,
    after_en_context: bool,
    after_code_op: bool,
) -> bool {
    if !first_layout_is_en || after_code_op {
        return false;
    }
    if word_current.chars().count() != 1 || word_alternate.chars().count() != 1 {
        return false;
    }
    // Заглавные одиночные буквы (Option B, Vitamin C, Press F) после английского слова не переводим;
    // строчные f/d/b/r/j/c/e/z в английской прозе никогда не являются самостоятельными словами.
    let is_upper = word_current.chars().next().map_or(false, |c| c.is_uppercase());
    if is_upper && after_en_context {
        return false;
    }
    let alt_lower = word_alternate.to_lowercase();
    match delim {
        // Все 8 однобуквенных русских слов (не существующих в английском как отдельные слова):
        // а (f), в (d), и (b), к (r), о (j), с (c), у (e), я (z)
        DelimiterKind::Space => matches!(
            alt_lower.as_str(),
            "а" | "в" | "и" | "к" | "о" | "с" | "у" | "я"
        ),
        // Перед запятой ("Я, ...", "А, ..."), восклицательным знаком или Enter — только местоимение/союз "я", "а"
        DelimiterKind::Enter { .. }
        | DelimiterKind::Punct { curr: '?', alt: ',' }
        | DelimiterKind::Punct { curr: '!', alt: '!' } => {
            matches!(alt_lower.as_str(), "а" | "я")
        }
        // Никогда не срабатываем на дефисе '-' (e-mail, z-index, f-string, d-link) и слэше '/' (c/o, r/rust)
        _ => false,
    }
}

fn should_autocorrect_short_word(word_current: &str, word_alternate: &str, first_layout_is_en: bool) -> bool {
    if word_current.chars().count() != 2 || word_alternate.chars().count() != 2 {
        return false;
    }
    if !has_normal_word_casing_min(word_current, 2) || !has_normal_word_casing_min(word_alternate, 2) {
        return false;
    }
    let alt_lower = word_alternate.to_lowercase();
    if first_layout_is_en {
        // Однозначные 2-буквенные русские слова (исключая "мы"="vs" и "ем"="tv")
        const UNAMBIGUOUS_RU_2LETTER: &[&str] = &[
            "не", "на", "но", "по", "за", "из", "от", "до", "же", "бы", "ли", "то", "вы",
            "он", "ты", "да", "ну", "во", "со", "ко", "об", "ни", "ее", "её", "им", "их",
            "ей", "уж", "ту", "та", "те", "че", "чё", "ах", "ох", "эх", "ух", "ой", "ай",
            "эй", "юг", "еж", "ёж", "хм",
        ];
        UNAMBIGUOUS_RU_2LETTER.contains(&alt_lower.as_str())
    } else {
        // Однозначные 2-буквенные английские слова, дающие невозможные в русском биграммы (исключая "of"="ща")
        const UNAMBIGUOUS_EN_2LETTER: &[&str] = &[
            "is", "my", "me", "so", "do", "go", "no", "am", "ok", "or", "on", "up", "by", "we",
        ];
        UNAMBIGUOUS_EN_2LETTER.contains(&alt_lower.as_str())
    }
}

fn should_autocorrect_layout(word_current: &str, word_alternate: &str, first_layout_is_en: bool) -> bool {
    if word_current.chars().count() < 3 || word_alternate.chars().count() < 3 {
        return false;
    }
    if word_current == word_alternate {
        return false;
    }

    let curr_lower_early = word_current.to_lowercase();
    let alt_lower_early = word_alternate.to_lowercase();
    if first_layout_is_en
        && matches!(
            curr_lower_early.as_str(),
            "http:" | "https:" | "ws:" | "wss:" | "ftp:"
        )
    {
        return false;
    }
    if !first_layout_is_en
        && matches!(
            alt_lower_early.as_str(),
            "http:" | "https:" | "ws:" | "wss:" | "ftp:"
        )
    {
        return true;
    }

    // Проверяем нормальный регистр (только строчные или первая заглавная + остальные строчные)
    if !has_normal_word_casing(word_current) || !has_normal_word_casing(word_alternate) {
        return false;
    }

    let curr_lower = curr_lower_early;
    let alt_lower = alt_lower_early;

    if first_layout_is_en {
        // Пользователь печатает в АНГЛИЙСКОЙ раскладке -> проверяем перевод EN -> RU
        if curr_lower.chars().any(|c| c.is_ascii_digit())
            || is_domain_or_filename_like(&curr_lower)
            || is_english_contraction(&curr_lower)
        {
            return false;
        }
        let core = curr_lower.trim_end_matches(|c| matches!(c, ',' | '.' | ';' | ':'));
        let inner = strip_matching_en_wrapper(core);
        if inner != core && !inner.is_empty() && is_valid_english_word(inner) {
            return false;
        }

        let en_stem = curr_lower.trim_end_matches(|c| matches!(c, ',' | '.' | ';' | ':' | '\''));
        if en_stem.len() != curr_lower.len() && (en_stem.len() < 2 || is_valid_english_word(en_stem) || !is_impossible_english_word(en_stem)) {
            // Если на конце стоит знак препинания (точка/запятая), но до него валидное или фонетически английское слово ("date.", "name.", "hello,"),
            // разрешаем перевод ТОЛЬКО если слово целиком (включая 'ю'/'б'/'ж'/'э' на конце) распознаётся как русское ("знаю", "думаю", "люблю", "говорю")
            if !is_recognized_russian_word(&alt_lower, &curr_lower) || is_valid_english_word(en_stem) {
                return false;
            }
            // Дополнительная защита: если основа до точки/запятой фонетически допустима в английском, требуем точного глагольного окончания на -ю
            if !is_impossible_english_word(en_stem) {
                let ru_stem_len = en_stem.chars().count();
                let alt_chars: Vec<char> = alt_lower.chars().collect();
                let alt_stem: String = alt_chars.iter().take(ru_stem_len).collect();
                if !has_valid_russian_phonotactics(&alt_lower) || matches!(alt_stem.as_str(), "вфеу" | "тфьу" | "ышеу" | "зфпу" | "ьщву" | "тщву" | "сщву") {
                    return false;
                }
                if !alt_lower.ends_with("аю")
                    && !alt_lower.ends_with("яю")
                    && !alt_lower.ends_with("лю")
                    && !alt_lower.ends_with("рю")
                    && !alt_lower.ends_with("чу")
                    && !alt_lower.ends_with("щу")
                    && !alt_lower.ends_with("шу")
                    && !alt_lower.ends_with("жу")
                    && !alt_lower.ends_with("ую")
                    && !alt_lower.ends_with("ню")
                {
                    return false;
                }
            }
        }

        // Если текущее слово — валидное английское слово или тех-термин, не трогаем
        if is_valid_english_word(&curr_lower) {
            return false;
        }

        // Переводим ТОЛЬКО если альтернатива — распознанное реальное русское слово
        is_recognized_russian_word(&alt_lower, &curr_lower)
    } else {
        // Пользователь печатает в РУССКОЙ раскладке -> проверяем перевод RU -> EN
        // Если текущее русское слово уже распознано как русское — никогда его не трогаем
        if is_recognized_russian_word(&curr_lower, &alt_lower) {
            return false;
        }

        // Домены/URL/IP/имена файлов, набранные по ошибке в русской раскладке ("ыгзфифыуюсщь" -> "supabase.com")
        if is_domain_or_filename_like(&alt_lower) {
            return true;
        }

        // Английские сокращения ("вщтэе" -> "don't"), набранные в русской раскладке
        if is_english_contraction(&alt_lower) && !has_valid_russian_phonotactics(&curr_lower) {
            return true;
        }

        if alt_lower.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
            && alt_lower.chars().any(|c| c.is_ascii_lowercase())
        {
            if alt_lower.chars().any(|c| c.is_ascii_digit()) {
                return is_valid_english_word(&alt_lower);
            }
            // Переводим с русского на английский, если альтернатива — словарное английское слово,
            // ЛИБО длинная (4+) строка фонетически невозможна в русском и допустима в английском ("ыудусеуд" -> "selectel")
            return is_valid_english_word(&alt_lower)
                || (alt_lower.len() >= 4
                    && !has_valid_russian_phonotactics(&curr_lower)
                    && !is_impossible_english_word(&alt_lower));
        }

        false
    }
}

fn get_active_process_name() -> Option<String> {
    use winapi::um::winuser::{GetForegroundWindow, GetWindowThreadProcessId};
    use winapi::um::processthreadsapi::OpenProcess;
    use winapi::um::winnt::{PROCESS_QUERY_INFORMATION, PROCESS_VM_READ};
    use winapi::um::psapi::GetModuleBaseNameW;
    use winapi::um::handleapi::CloseHandle;

    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_null() {
            return None;
        }
        let hwnd_key = hwnd as isize;
        if let Ok(cache) = CACHED_FG_PROCESS.lock() {
            if cache.0 == hwnd_key {
                return cache.1.clone();
            }
        }

        let mut process_id = 0;
        GetWindowThreadProcessId(hwnd, &mut process_id);
        if process_id == 0 {
            return None;
        }

        let process_handle = OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, 0, process_id);
        if process_handle.is_null() {
            return None;
        }

        let mut buffer = [0u16; 260];
        let len = GetModuleBaseNameW(process_handle, std::ptr::null_mut(), buffer.as_mut_ptr(), buffer.len() as u32);
        CloseHandle(process_handle);

        let result = if len > 0 {
            let name = String::from_utf16_lossy(&buffer[..len as usize]);
            Some(name.to_lowercase())
        } else {
            None
        };

        if let Ok(mut cache) = CACHED_FG_PROCESS.lock() {
            *cache = (hwnd_key, result.clone());
        }
        result
    }
}

fn simulate_unicode_input(text: &str) {
    use winapi::um::winuser::{SendInput, INPUT, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_UNICODE, KEYEVENTF_KEYUP};
    use std::mem::size_of;

    let mut inputs = Vec::new();
    for c in text.encode_utf16() {
        let mut input_press = INPUT {
            type_: INPUT_KEYBOARD,
            u: unsafe { std::mem::zeroed() },
        };
        unsafe {
            *input_press.u.ki_mut() = KEYBDINPUT {
                wVk: 0,
                wScan: c,
                dwFlags: KEYEVENTF_UNICODE,
                time: 0,
                dwExtraInfo: 0x12345678,
            };
        }
        inputs.push(input_press);

        let mut input_release = INPUT {
            type_: INPUT_KEYBOARD,
            u: unsafe { std::mem::zeroed() },
        };
        unsafe {
            *input_release.u.ki_mut() = KEYBDINPUT {
                wVk: 0,
                wScan: c,
                dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                time: 0,
                dwExtraInfo: 0x12345678,
            };
        }
        inputs.push(input_release);
    }

    unsafe {
        SendInput(inputs.len() as u32, inputs.as_mut_ptr(), size_of::<INPUT>() as i32);
    }
}

fn simulate_backspaces(count: usize) {
    use winapi::um::winuser::{SendInput, INPUT, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, VK_BACK};
    use std::mem::size_of;

    let mut inputs = Vec::new();
    for _ in 0..count {
        let mut input_press = INPUT {
            type_: INPUT_KEYBOARD,
            u: unsafe { std::mem::zeroed() },
        };
        unsafe {
            *input_press.u.ki_mut() = KEYBDINPUT {
                wVk: VK_BACK as u16,
                wScan: 0,
                dwFlags: 0,
                time: 0,
                dwExtraInfo: 0x12345678,
            };
        }
        inputs.push(input_press);

        let mut input_release = INPUT {
            type_: INPUT_KEYBOARD,
            u: unsafe { std::mem::zeroed() },
        };
        unsafe {
            *input_release.u.ki_mut() = KEYBDINPUT {
                wVk: VK_BACK as u16,
                wScan: 0,
                dwFlags: KEYEVENTF_KEYUP,
                time: 0,
                dwExtraInfo: 0x12345678,
            };
        }
        inputs.push(input_release);
    }

    unsafe {
        SendInput(inputs.len() as u32, inputs.as_mut_ptr(), size_of::<INPUT>() as i32);
    }
}

fn simulate_enter(with_shift: bool) {
    use winapi::um::winuser::{
        GetAsyncKeyState, SendInput, INPUT, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP,
        VK_LSHIFT, VK_RETURN,
    };
    use std::mem::size_of;

    unsafe {
        let shift_still_held = (GetAsyncKeyState(0x10) as u16 & 0x8000) != 0;
        let inject_shift = with_shift && !shift_still_held;
        let make_key = |vk: u16, flags: u32| -> INPUT {
            let mut inp = INPUT {
                type_: INPUT_KEYBOARD,
                u: std::mem::zeroed(),
            };
            *inp.u.ki_mut() = KEYBDINPUT {
                wVk: vk,
                wScan: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0x12345678,
            };
            inp
        };

        let mut inputs = Vec::with_capacity(4);
        if inject_shift {
            inputs.push(make_key(VK_LSHIFT as u16, 0));
        }
        inputs.push(make_key(VK_RETURN as u16, 0));
        inputs.push(make_key(VK_RETURN as u16, KEYEVENTF_KEYUP));
        if inject_shift {
            inputs.push(make_key(VK_LSHIFT as u16, KEYEVENTF_KEYUP));
        }
        SendInput(inputs.len() as u32, inputs.as_mut_ptr(), size_of::<INPUT>() as i32);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DelimiterKind {
    Space,
    Enter { shift: bool },
    Punct { curr: char, alt: char },
}

fn classify_layout_delimiter(vk: u32, shift: bool, first_layout_is_en: bool) -> Option<DelimiterKind> {
    match (vk, shift) {
        (0x20, _) => Some(DelimiterKind::Space),
        (0x0D, _) => Some(DelimiterKind::Enter { shift }),
        (0xBD, false) => Some(DelimiterKind::Punct { curr: '-', alt: '-' }),
        (0xBF, false) => Some(DelimiterKind::Punct {
            curr: if first_layout_is_en { '/' } else { '.' },
            alt: if first_layout_is_en { '.' } else { '/' },
        }),
        (0xBF, true) => Some(DelimiterKind::Punct {
            curr: if first_layout_is_en { '?' } else { ',' },
            alt: if first_layout_is_en { ',' } else { '?' },
        }),
        (0x31, true) => Some(DelimiterKind::Punct { curr: '!', alt: '!' }),
        (0x36, true) => Some(DelimiterKind::Punct {
            curr: if first_layout_is_en { '^' } else { ':' },
            alt: if first_layout_is_en { ':' } else { '^' },
        }),
        (0x37, true) => Some(DelimiterKind::Punct {
            curr: if first_layout_is_en { '&' } else { '?' },
            alt: if first_layout_is_en { '?' } else { '&' },
        }),
        (0x34, true) => Some(DelimiterKind::Punct {
            curr: if first_layout_is_en { '$' } else { ';' },
            alt: if first_layout_is_en { ';' } else { '$' },
        }),
        _ => None,
    }
}

fn is_word_excluded(word_current: &str, word_set: &HashSet<String>) -> bool {
    let lower_curr = word_current.to_lowercase();
    let clean_curr = lower_curr.trim_end_matches(|c| matches!(c, '.' | ',' | ';' | ':' | '/'));
    word_set.contains(&lower_curr) || word_set.contains(clean_curr)
}

fn clear_pending_layout_context() {
    PENDING_SHORT_WORDS.lock().unwrap().clear();
    IN_URL_CHAIN.store(false, Ordering::Relaxed);
    LAST_TOKEN_WAS_EN_CONTEXT.store(false, Ordering::Relaxed);
    LAST_KEY_WAS_CODE_OP.store(false, Ordering::Relaxed);
}

fn process_keyboard_input(vk: u32, is_key_down: bool) -> bool {
    let mode = LAYOUT_CONVERTER_ENABLED.load(Ordering::Relaxed);
    if mode == 0 || !is_key_down {
        return false;
    }

    let ctrl = CTRL_PRESSED.load(Ordering::Relaxed);
    let alt = ALT_PRESSED.load(Ordering::Relaxed);
    let shift = SHIFT_PRESSED.load(Ordering::Relaxed);
    let win = WIN_PRESSED.load(Ordering::Relaxed);
    let mods = current_modifier_bits();

    let undo_spec = HOTKEY_LAYOUT_UNDO_SPEC.load(Ordering::Relaxed);
    let exclude_spec = HOTKEY_LAYOUT_EXCLUDE_SPEC.load(Ordering::Relaxed);

    // Сбрасываем возможность отмены автозамены, если нажата любая другая клавиша
    let is_modifier = vk == 0xA0 || vk == 0xA1 || vk == 0xA2 || vk == 0xA3 || vk == 0xA4 || vk == 0xA5 || vk == 0x5B || vk == 0x5C;
    let is_undo_hotkey = matches_key_hotkey(undo_spec, mods, vk, is_key_down);
    if !is_modifier && !is_undo_hotkey {
        let mut last_correct = LAST_AUTOCORRECT.lock().unwrap();
        if last_correct.is_some() {
            *last_correct = None;
        }
    }

    // 1. Хоткей занесения активного приложения в список исключений (по умолчанию Ctrl + Alt + Shift + X)
    if matches_key_hotkey(exclude_spec, mods, vk, is_key_down) {
        if let Some(proc_name) = get_active_process_name() {
            let updated_list: Vec<String> = {
                let mut set = EXCLUDED_PROCESSES.lock().unwrap();
                if set.contains(&proc_name) {
                    set.remove(&proc_name);
                    unsafe {
                        let _ = winapi::um::utilapiset::Beep(400, 100);
                        let _ = winapi::um::utilapiset::Beep(350, 100);
                    }
                    log_to_file(&format!("Layout blacklist: Removed {}", proc_name));
                } else {
                    set.insert(proc_name.clone());
                    unsafe {
                        let _ = winapi::um::utilapiset::Beep(450, 100);
                        let _ = winapi::um::utilapiset::Beep(500, 100);
                    }
                    log_to_file(&format!("Layout blacklist: Added {}", proc_name));
                }
                set.iter().cloned().collect()
            };
            // Сохраняем обновленный список исключений в config.json и уведомляем UI
            if let Some(app) = APP_HANDLE.lock().unwrap().as_ref() {
                let app_clone = app.clone();
                std::thread::spawn(move || {
                    if let Ok(mut cfg) = load_config_internal(&app_clone) {
                        cfg.layout_excluded_processes = updated_list.clone();
                        if let Ok(config_dir) = app_clone.path().app_config_dir() {
                            let config_path = config_dir.join("config.json");
                            if let Ok(json_str) = serde_json::to_string_pretty(&cfg) {
                                let _ = std::fs::write(config_path, json_str);
                            }
                        }
                    }
                    let _ = app_clone.emit("excluded-processes-updated", updated_list);
                });
            }
        }
        return true;
    }

    // 2. Отмена последней автозамены (по умолчанию Shift + Backspace)
    if is_undo_hotkey {
        let mut last_correct = LAST_AUTOCORRECT.lock().unwrap();
        if let Some((original, _corrected, to_english, backspace_count)) = last_correct.take() {
            clear_pending_layout_context();
            std::thread::spawn(move || {
                LAYOUT_PROCESSING.store(true, Ordering::SeqCst);
                switch_active_window_layout(!to_english);
                std::thread::sleep(Duration::from_millis(10));
                simulate_backspaces(backspace_count);
                std::thread::sleep(Duration::from_millis(15));
                simulate_unicode_input(&original);
                LAST_TYPED_HKL.store(0, Ordering::SeqCst);
                unsafe { let _ = winapi::um::utilapiset::Beep(350, 60); }
                log_to_file(&format!("Autocorrect Undo: Restored '{}'", original));
                LAYOUT_PROCESSING.store(false, Ordering::SeqCst);
            });
            return true;
        }
    }

    if mode != 2 {
        return false;
    }

    // При комбинациях смены раскладки (Alt+Shift, Ctrl+Shift, Win+Space) немедленно очищаем буфер
    if is_modifier && (ctrl as u8 + alt as u8 + shift as u8 + win as u8) >= 2 {
        TYPED_BUFFER.lock().unwrap().clear();
        clear_pending_layout_context();
        return false;
    }

    if let Some(proc_name) = get_active_process_name() {
        let set = EXCLUDED_PROCESSES.lock().unwrap();
        if set.contains(&proc_name) {
            return false;
        }
    }

    // Проверяем клик мыши, смену активного окна/фокуса, смену раскладки и паузу > 3 сек
    let (current_hwnd, current_hkl, is_eng_layout) = unsafe {
        use winapi::um::winuser::{GetForegroundWindow, GetWindowThreadProcessId, GetGUIThreadInfo, GUITHREADINFO, GetKeyboardLayout, GetAsyncKeyState};
        let fg_hwnd = GetForegroundWindow();
        let fg_thread = GetWindowThreadProcessId(fg_hwnd, std::ptr::null_mut());
        let mut gui_info: GUITHREADINFO = std::mem::zeroed();
        gui_info.cbSize = std::mem::size_of::<GUITHREADINFO>() as u32;
        let target_hwnd = if !fg_hwnd.is_null() && GetGUIThreadInfo(fg_thread, &mut gui_info) != 0 && !gui_info.hwndFocus.is_null() {
            gui_info.hwndFocus
        } else {
            fg_hwnd
        };
        let target_thread = if !target_hwnd.is_null() {
            GetWindowThreadProcessId(target_hwnd, std::ptr::null_mut())
        } else {
            0
        };
        let hkl = GetKeyboardLayout(if target_thread != 0 { target_thread } else { fg_thread });
        let primary_lang = ((hkl as usize) & 0xFFFF) & 0x03FF;
        let mouse_clicked = MOUSE_CLICKED_SINCE_KEY.swap(false, Ordering::Relaxed)
            || ((GetAsyncKeyState(0x01) as u16) & 0x8000) != 0
            || ((GetAsyncKeyState(0x02) as u16) & 0x8000) != 0
            || ((GetAsyncKeyState(0x04) as u16) & 0x8000) != 0;
        if mouse_clicked {
            TYPED_BUFFER.lock().unwrap().clear();
            clear_pending_layout_context();
        }
        (fg_hwnd as isize, hkl as usize, primary_lang == 0x09)
    };

    let prev_hwnd = LAST_TYPED_HWND.swap(current_hwnd, Ordering::Relaxed);
    let prev_hkl = LAST_TYPED_HKL.swap(current_hkl, Ordering::Relaxed);
    if (prev_hwnd != 0 && prev_hwnd != current_hwnd) || (prev_hkl != 0 && prev_hkl != current_hkl) {
        TYPED_BUFFER.lock().unwrap().clear();
        clear_pending_layout_context();
    }

    // Сбрасываем буфер ввода, если была пауза в печати больше 3 секунд
    {
        let mut last_time = LAST_KEY_TIME.lock().unwrap();
        if last_time.elapsed() > Duration::from_secs(3) {
            TYPED_BUFFER.lock().unwrap().clear();
            clear_pending_layout_context();
        }
        *last_time = Instant::now();
    }

    let caps_lock = unsafe { winapi::um::winuser::GetKeyState(winapi::um::winuser::VK_CAPITAL) & 1 } != 0;
    let is_potential_delimiter = matches!(
        (vk, shift),
        (0x20, _) | (0x0D, _) | (0xBD, false) | (0xBF, _) | (0x31 | 0x34 | 0x36 | 0x37, true)
    );

    if let Some((eng_char, rus_char)) = map_vk_to_chars_with_state(vk, shift, caps_lock) {
        if ctrl || alt || win {
            TYPED_BUFFER.lock().unwrap().clear();
            clear_pending_layout_context();
            return false;
        }

        let mut buf = TYPED_BUFFER.lock().unwrap();
        buf.push(TypedKey {
            vk,
            eng_char,
            rus_char,
            is_english_layout: is_eng_layout,
        });
        if buf.len() > 30 {
            buf.remove(0);
        }
    } else if vk == 0x08 {
        let mut buf = TYPED_BUFFER.lock().unwrap();
        if ctrl || alt || shift || win {
            // Ctrl+Backspace (или модифицированный Backspace) удаляет слово целиком — очищаем весь буфер!
            buf.clear();
            clear_pending_layout_context();
        } else if !buf.is_empty() {
            buf.pop();
        } else {
            // Пользователь стер пробел перед текущим словом — сбрасываем ожидающие короткие слова
            clear_pending_layout_context();
        }
    } else if is_potential_delimiter {
        if ctrl || alt || win {
            TYPED_BUFFER.lock().unwrap().clear();
            clear_pending_layout_context();
            return false;
        }

        let mut buf_guard = TYPED_BUFFER.lock().unwrap();
        if buf_guard.is_empty() {
            PENDING_SHORT_WORDS.lock().unwrap().clear();
            if vk == 0x20 || vk == 0x0D {
                IN_URL_CHAIN.store(false, Ordering::Relaxed);
                if vk == 0x0D {
                    LAST_TOKEN_WAS_EN_CONTEXT.store(false, Ordering::Relaxed);
                    LAST_KEY_WAS_CODE_OP.store(false, Ordering::Relaxed);
                }
            } else if !(vk == 0xBF && !shift && is_eng_layout) {
                IN_URL_CHAIN.store(false, Ordering::Relaxed);
            }
            return false;
        }

        let typed_keys = buf_guard.clone();
        buf_guard.clear();
        drop(buf_guard);

        let first_layout = typed_keys[0].is_english_layout;
        let all_same_layout = typed_keys.iter().all(|k| k.is_english_layout == first_layout && k.is_english_layout == is_eng_layout);
        if !all_same_layout {
            clear_pending_layout_context();
            return false;
        }

        let Some(delim) = classify_layout_delimiter(vk, shift, first_layout) else {
            clear_pending_layout_context();
            return false;
        };

        let word_current: String = typed_keys.iter().map(|k| if first_layout { k.eng_char } else { k.rus_char }).collect();
        let word_alternate: String = typed_keys.iter().map(|k| if first_layout { k.rus_char } else { k.eng_char }).collect();
        let char_count = word_current.chars().count();

        // Проверяем только реально набранное слово (word_current), а не целевой перевод (word_alternate):
        // иначе добавление "а"/"и"/"я" в исключения запрещало бы перевод английских "f"/"b"/"z" в русские!
        let is_excluded = {
            let word_set = EXCLUDED_WORDS.lock().unwrap();
            is_word_excluded(&word_current, &word_set)
        };
        if is_excluded {
            PENDING_SHORT_WORDS.lock().unwrap().clear();
            IN_URL_CHAIN.store(false, Ordering::Relaxed);
            LAST_KEY_WAS_CODE_OP.store(false, Ordering::Relaxed);
            LAST_TOKEN_WAS_EN_CONTEXT.store(first_layout && vk != 0x0D, Ordering::Relaxed);
            return false;
        }

        let in_url_before = IN_URL_CHAIN.load(Ordering::Relaxed);
        let after_en_before = LAST_TOKEN_WAS_EN_CONTEXT.load(Ordering::Relaxed);
        let after_code_op_before = LAST_KEY_WAS_CODE_OP.load(Ordering::Relaxed);

        let should_convert = if in_url_before && first_layout {
            false
        } else if char_count >= 3 {
            should_autocorrect_layout(&word_current, &word_alternate, first_layout)
        } else if char_count == 2 {
            should_autocorrect_short_word(&word_current, &word_alternate, first_layout)
        } else if char_count == 1 {
            should_autocorrect_single_letter_word(
                &word_current,
                &word_alternate,
                first_layout,
                delim,
                after_en_before,
                after_code_op_before,
            )
        } else {
            false
        };

        if should_convert {
            // Забираем накопленные короткие слова 1-2 буквы ("а", "у", "я", "и", "в", "с", "к", "о", "мы" и т.д.),
            // чтобы фразы вроде "f tckb e vtyz" целиком превращались в "а если у меня"!
            let pending_list: Vec<PendingShortWord> = {
                let mut pend = PENDING_SHORT_WORDS.lock().unwrap();
                let list = pend.clone();
                pend.clear();
                list
            };

            let ended_with_en_slash = !first_layout && vk == 0xBF && !shift;
            IN_URL_CHAIN.store(ended_with_en_slash, Ordering::Relaxed);
            LAST_TOKEN_WAS_EN_CONTEXT.store(!first_layout && vk != 0x0D, Ordering::Relaxed);
            LAST_KEY_WAS_CODE_OP.store(false, Ordering::Relaxed);

            let mut full_current = String::new();
            let mut full_alternate = String::new();
            if !pending_list.is_empty() && pending_list.iter().all(|p| p.is_english_layout == first_layout) {
                for p in &pending_list {
                    full_current.push_str(&p.word_current);
                    full_current.push(' ');
                    full_alternate.push_str(&p.word_alternate);
                    full_alternate.push(' ');
                }
            }
            full_current.push_str(&word_current);
            full_alternate.push_str(&word_alternate);

            let replace_len = full_current.chars().count();
            let (text_to_send, orig_to_restore, alt_for_log, undo_len, enter_shift_opt) = match delim {
                DelimiterKind::Space => (
                    format!("{} ", full_alternate),
                    format!("{} ", full_current),
                    format!("{} ", full_alternate),
                    full_alternate.chars().count() + 1,
                    None,
                ),
                DelimiterKind::Punct { curr, alt } => (
                    format!("{}{}", full_alternate, alt),
                    format!("{}{}", full_current, curr),
                    format!("{}{}", full_alternate, alt),
                    full_alternate.chars().count() + 1,
                    None,
                ),
                DelimiterKind::Enter { shift: enter_shift } => (
                    full_alternate.clone(),
                    full_current.clone(),
                    full_alternate.clone(),
                    full_alternate.chars().count() + 1,
                    Some(enter_shift),
                ),
            };

            LAYOUT_PROCESSING.store(true, Ordering::SeqCst);
            std::thread::spawn(move || {
                switch_active_window_layout(!first_layout);
                std::thread::sleep(Duration::from_millis(8));
                simulate_backspaces(replace_len);
                std::thread::sleep(Duration::from_millis(10));
                simulate_unicode_input(&text_to_send);

                if let Some(with_shift) = enter_shift_opt {
                    simulate_enter(with_shift);
                }

                LAST_TYPED_HKL.store(0, Ordering::SeqCst);

                {
                    let mut last_correct = LAST_AUTOCORRECT.lock().unwrap();
                    *last_correct = Some((orig_to_restore, alt_for_log.clone(), !first_layout, undo_len));
                }

                // Сбрасываем блокировку хука ДО звукового сигнала (Beep длится ~40мс), чтобы не глотать следующие буквы
                LAYOUT_PROCESSING.store(false, Ordering::SeqCst);

                unsafe { let _ = winapi::um::utilapiset::Beep(400, 40); }
                log_to_file(&format!(
                    "Autocorrected (hkl={:#X}, en={}): '{}' -> '{}'",
                    current_hkl, first_layout, full_current, alt_for_log
                ));
            });
            return true;
        } else {
            let keep_url = first_layout && vk != 0x20 && vk != 0x0D && (in_url_before || (vk == 0xBF && !shift));
            IN_URL_CHAIN.store(keep_url, Ordering::Relaxed);
            LAST_KEY_WAS_CODE_OP.store(false, Ordering::Relaxed);

            if vk == 0x20 && (1..=2).contains(&char_count) && is_valid_pending_short_word(&word_current, &word_alternate, first_layout) {
                let mut pend = PENDING_SHORT_WORDS.lock().unwrap();
                if !pend.is_empty() && pend[0].is_english_layout != first_layout {
                    pend.clear();
                }
                pend.push(PendingShortWord {
                    word_current,
                    word_alternate,
                    is_english_layout: first_layout,
                });
                if pend.len() > 4 {
                    pend.remove(0);
                }
            } else {
                PENDING_SHORT_WORDS.lock().unwrap().clear();
                let ended_sentence = vk == 0x0D
                    || (vk == 0x31 && shift)
                    || (vk == 0xBF && shift)
                    || word_current.ends_with('.')
                    || word_current.ends_with('!')
                    || word_current.ends_with('?');
                if ended_sentence || !first_layout {
                    LAST_TOKEN_WAS_EN_CONTEXT.store(false, Ordering::Relaxed);
                } else if word_current.chars().any(|c| c.is_ascii_alphabetic()) {
                    LAST_TOKEN_WAS_EN_CONTEXT.store(true, Ordering::Relaxed);
                }
            }
        }
    } else if !is_modifier {
        TYPED_BUFFER.lock().unwrap().clear();
        PENDING_SHORT_WORDS.lock().unwrap().clear();
        let is_nav_key = matches!(vk, 0x09 | 0x1B | 0x21..=0x28 | 0x2D | 0x2E);
        let is_open_punct = (vk == 0x39 && shift) || (vk == 0x32 && shift);
        let is_code_op = is_eng_layout && (vk == 0xBB || (vk == 0x38 && shift) || (vk == 0xDC && shift));

        if is_nav_key || !(is_eng_layout && IN_URL_CHAIN.load(Ordering::Relaxed)) {
            IN_URL_CHAIN.store(false, Ordering::Relaxed);
        }

        if is_nav_key || is_open_punct {
            LAST_TOKEN_WAS_EN_CONTEXT.store(false, Ordering::Relaxed);
            LAST_KEY_WAS_CODE_OP.store(false, Ordering::Relaxed);
        } else if is_code_op {
            LAST_TOKEN_WAS_EN_CONTEXT.store(true, Ordering::Relaxed);
            LAST_KEY_WAS_CODE_OP.store(true, Ordering::Relaxed);
        } else {
            LAST_KEY_WAS_CODE_OP.store(false, Ordering::Relaxed);
            LAST_TOKEN_WAS_EN_CONTEXT.store(is_eng_layout, Ordering::Relaxed);
        }
    }

    false
}

fn switch_active_window_layout(to_english: bool) {
    use winapi::um::winuser::{
        GetForegroundWindow, GetGUIThreadInfo, GetKeyboardLayoutList, GetWindowThreadProcessId,
        PostMessageW, GUITHREADINFO, WM_INPUTLANGCHANGEREQUEST,
    };
    use winapi::shared::minwindef::LPARAM;
    unsafe {
        let fg_hwnd = GetForegroundWindow();
        if !fg_hwnd.is_null() {
            let target_primary: usize = if to_english { 0x09 } else { 0x19 };
            let preferred_full: usize = if to_english { 0x0409 } else { 0x0419 };
            let fallback_hkl: LPARAM = if to_english { 0x04090409 } else { 0x04190419 };

            let mut layout_id = fallback_hkl;
            let count = GetKeyboardLayoutList(0, std::ptr::null_mut());
            if count > 0 {
                let mut list = vec![std::ptr::null_mut(); count as usize];
                let filled = GetKeyboardLayoutList(count, list.as_mut_ptr());
                if filled > 0 {
                    let valid = &list[..filled as usize];
                    if let Some(&exact) = valid.iter().find(|&&h| ((h as usize) & 0xFFFF) == preferred_full) {
                        layout_id = exact as LPARAM;
                    } else if let Some(&primary) = valid
                        .iter()
                        .find(|&&h| (((h as usize) & 0xFFFF) & 0x03FF) == target_primary)
                    {
                        layout_id = primary as LPARAM;
                    }
                }
            }

            let fg_thread = GetWindowThreadProcessId(fg_hwnd, std::ptr::null_mut());
            let mut gui_info: GUITHREADINFO = std::mem::zeroed();
            gui_info.cbSize = std::mem::size_of::<GUITHREADINFO>() as u32;
            if GetGUIThreadInfo(fg_thread, &mut gui_info) != 0 && !gui_info.hwndFocus.is_null() && gui_info.hwndFocus != fg_hwnd {
                PostMessageW(gui_info.hwndFocus, WM_INPUTLANGCHANGEREQUEST, 0, layout_id);
            }
            PostMessageW(fg_hwnd, WM_INPUTLANGCHANGEREQUEST, 0, layout_id);
            LAST_TYPED_HKL.store(0, Ordering::SeqCst);
            log_to_file(&format!("switch_active_window_layout: Sent WM_INPUTLANGCHANGEREQUEST with layout_id: {:#X}", layout_id));
        }
    }
}

fn convert_selected_text_layout() {
    LAYOUT_PROCESSING.store(true, Ordering::SeqCst);
    CTRL_PRESSED.store(false, Ordering::SeqCst);
    SHIFT_PRESSED.store(false, Ordering::SeqCst);
    ALT_PRESSED.store(false, Ordering::SeqCst);
    WIN_PRESSED.store(false, Ordering::SeqCst);

    std::thread::spawn(|| {
        log_to_file("convert_selected_text_layout: Started");
        let backup = match backup_clipboard() {
            Ok(b) => b,
            Err(e) => {
                log_to_file(&format!("convert_selected_text_layout: Backup failed: {}", e));
                LAYOUT_PROCESSING.store(false, Ordering::SeqCst);
                return;
            }
        };

        if let Err(e) = set_clipboard_text("") {
            log_to_file(&format!("convert_selected_text_layout: Clear failed: {}", e));
            LAYOUT_PROCESSING.store(false, Ordering::SeqCst);
            return;
        }

        simulate_ctrl_c();
        std::thread::sleep(std::time::Duration::from_millis(150));

        let selected = match get_clipboard_text_raw() {
            Ok(s) => s,
            Err(e) => {
                log_to_file(&format!("convert_selected_text_layout: Read failed: {}", e));
                let _ = restore_clipboard(backup);
                LAYOUT_PROCESSING.store(false, Ordering::SeqCst);
                return;
            }
        };

        if !selected.is_empty() {
            let mut rus_count = 0;
            let mut eng_count = 0;
            for c in selected.chars() {
                if (c >= 'а' && c <= 'я') || (c >= 'А' && c <= 'Я') || c == 'ё' || c == 'Ё' {
                    rus_count += 1;
                } else if (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') {
                    eng_count += 1;
                }
            }
            let to_english = rus_count > eng_count;

            let converted = convert_layout(&selected);
            log_to_file(&format!("convert_selected_text_layout: Selected string length: {}, converting", selected.len()));
            if let Err(e) = set_clipboard_text(&converted) {
                log_to_file(&format!("convert_selected_text_layout: Set text failed: {}", e));
                let _ = restore_clipboard(backup);
                LAYOUT_PROCESSING.store(false, Ordering::SeqCst);
                return;
            }
            simulate_ctrl_v();
            std::thread::sleep(std::time::Duration::from_millis(150));

            switch_active_window_layout(to_english);
        } else {
            log_to_file("convert_selected_text_layout: Selected text is empty");
        }

        if let Err(e) = restore_clipboard(backup) {
            log_to_file(&format!("convert_selected_text_layout: Restore failed: {}", e));
        } else {
            log_to_file("convert_selected_text_layout: Finished successfully");
        }

        LAYOUT_PROCESSING.store(false, Ordering::SeqCst);
    });
}

unsafe extern "system" fn low_level_keyboard_proc(
    code: i32,
    w_param: usize,
    l_param: isize,
) -> isize {
    if code >= 0 {
        let info = *(l_param as *const KBDLLHOOKSTRUCT);
        
        // Ignore simulated events generated by our own simulate_ctrl_c / simulate_unicode_input
        if info.dwExtraInfo == 0x12345678 {
            return CallNextHookEx(0, code, w_param, l_param);
        }

        if LAYOUT_PROCESSING.load(Ordering::Relaxed) {
            return CallNextHookEx(0, code, w_param, l_param);
        }

        let vk = info.vkCode;
        let is_key_down = w_param == WM_KEYDOWN || w_param == WM_SYSKEYDOWN;

        let mut state_changed = false;

        if vk == VK_LCONTROL || vk == VK_RCONTROL || vk == 0x11 {
            let prev = CTRL_PRESSED.swap(is_key_down, Ordering::SeqCst);
            if prev != is_key_down {
                state_changed = true;
            }
        } else if vk == VK_LWIN || vk == VK_RWIN {
            let prev = WIN_PRESSED.swap(is_key_down, Ordering::SeqCst);
            if prev != is_key_down {
                state_changed = true;
            }
        } else if vk == VK_LMENU || vk == VK_RMENU || vk == 0x12 {
            let prev = ALT_PRESSED.swap(is_key_down, Ordering::SeqCst);
            if prev != is_key_down {
                state_changed = true;
                // Отправляем событие нажатия/отпускания Alt ТОЛЬКО когда оверлей OCR реально открыт на экране
                if OCR_WINDOW_VISIBLE.load(Ordering::Relaxed) {
                    if let Some(app) = APP_HANDLE.lock().unwrap().as_ref() {
                        if is_key_down {
                            let _ = app.emit("alt-pressed", ());
                        } else {
                            let _ = app.emit("alt-released", ());
                        }
                    }
                }
            }
        } else if vk == VK_LSHIFT || vk == VK_RSHIFT || vk == 0x10 {
            let prev = SHIFT_PRESSED.swap(is_key_down, Ordering::SeqCst);
            if prev != is_key_down {
                state_changed = true;
            }
        }

        // Защита от «залипания» модификаторов после переключения в окна с правами администратора (Диспетчер задач, UAC)
        use winapi::um::winuser::GetAsyncKeyState;
        if vk != VK_LCONTROL && vk != VK_RCONTROL && vk != 0x11 && CTRL_PRESSED.load(Ordering::Relaxed) {
            let phys_down = (GetAsyncKeyState(VK_LCONTROL as i32) as u16 & 0x8000) != 0
                || (GetAsyncKeyState(VK_RCONTROL as i32) as u16 & 0x8000) != 0
                || (GetAsyncKeyState(0x11) as u16 & 0x8000) != 0;
            if !phys_down {
                CTRL_PRESSED.store(false, Ordering::SeqCst);
            }
        }
        if vk != VK_LMENU && vk != VK_RMENU && vk != 0x12 && ALT_PRESSED.load(Ordering::Relaxed) {
            let phys_down = (GetAsyncKeyState(VK_LMENU as i32) as u16 & 0x8000) != 0
                || (GetAsyncKeyState(VK_RMENU as i32) as u16 & 0x8000) != 0
                || (GetAsyncKeyState(0x12) as u16 & 0x8000) != 0;
            if !phys_down {
                ALT_PRESSED.store(false, Ordering::SeqCst);
            }
        }
        if vk != VK_LSHIFT && vk != VK_RSHIFT && vk != 0x10 && SHIFT_PRESSED.load(Ordering::Relaxed) {
            let phys_down = (GetAsyncKeyState(VK_LSHIFT as i32) as u16 & 0x8000) != 0
                || (GetAsyncKeyState(VK_RSHIFT as i32) as u16 & 0x8000) != 0
                || (GetAsyncKeyState(0x10) as u16 & 0x8000) != 0;
            if !phys_down {
                SHIFT_PRESSED.store(false, Ordering::SeqCst);
            }
        }
        if vk != VK_LWIN && vk != VK_RWIN && WIN_PRESSED.load(Ordering::Relaxed) {
            let phys_down = (GetAsyncKeyState(VK_LWIN as i32) as u16 & 0x8000) != 0
                || (GetAsyncKeyState(VK_RWIN as i32) as u16 & 0x8000) != 0;
            if !phys_down {
                WIN_PRESSED.store(false, Ordering::SeqCst);
            }
        }

        let mods = current_modifier_bits();

        // Вызываем автоанализатор и обработку ввода (автозамену, Shift+Backspace, Ctrl+Alt+Shift+X)
        if process_keyboard_input(vk, is_key_down) {
            return 1;
        }

        // 1. Обработка хоткея OCR (по умолчанию Alt+Q) — блокируем клавишу ТОЛЬКО если модуль OCR включен
        let ocr_spec = HOTKEY_OCR_SPEC.load(Ordering::Relaxed);
        if OCR_ENABLED.load(Ordering::Relaxed) > 0 && matches_any_hotkey(ocr_spec, mods, vk, is_key_down, state_changed) {
            if let Some(app) = APP_HANDLE.lock().unwrap().as_ref() {
                let app_clone = app.clone();
                tauri::async_runtime::spawn(async move {
                    let visible = OCR_WINDOW_VISIBLE.load(std::sync::atomic::Ordering::SeqCst);
                    if visible {
                        let _ = hide_ocr_window(app_clone).await;
                    } else {
                        let _ = show_ocr_window(app_clone).await;
                    }
                });
            }
            if (ocr_spec & 0xFFFF) != 0 {
                return 1;
            }
        }

        // 2. Обработка хоткея добавления текста в очередь TTS (по умолчанию Ctrl+Tab)
        let tts_append_spec = HOTKEY_TTS_APPEND_SPEC.load(Ordering::Relaxed);
        if WIDGET_ENABLED.load(Ordering::Relaxed) > 0 && matches_any_hotkey(tts_append_spec, mods, vk, is_key_down, state_changed) {
            if !SHORTCUT_ACTIVE.swap(true, Ordering::SeqCst) {
                if let Some(app) = APP_HANDLE.lock().unwrap().as_ref() {
                    let _ = app.emit("tts-action-append", ());
                }
                SHORTCUT_ACTIVE.store(false, Ordering::SeqCst);
            }
            // Если это не стандартный Ctrl+Tab или если зажат именно пользовательский хоткей, не ломаем переключение вкладок в браузерах
            if tts_append_spec != (MOD_BIT_CTRL | 0x09) && (tts_append_spec & 0xFFFF) != 0 {
                return 1;
            }
        }

        // 3. Обработка Escape во время записи/паузы капсулы
        if vk == VK_ESCAPE && is_key_down {
            if CAPSULE_ENABLED.load(Ordering::Relaxed) > 0 && RECORDING_OR_PAUSED.load(Ordering::Relaxed) {
                if let Some(app) = APP_HANDLE.lock().unwrap().as_ref() {
                    let _ = app.emit("global-escape", ());
                }
            }
        }

        // 4. Обработка хоткея конвертации выделенного текста (по умолчанию Ctrl+Pause)
        let layout_convert_spec = HOTKEY_LAYOUT_CONVERT_SPEC.load(Ordering::Relaxed);
        if LAYOUT_CONVERTER_ENABLED.load(Ordering::Relaxed) > 0 && matches_any_hotkey(layout_convert_spec, mods, vk, is_key_down, state_changed) {
            convert_selected_text_layout();
            if (layout_convert_spec & 0xFFFF) != 0 {
                return 1;
            }
        }

        // 5. Обработка хоткеев Озвучки (Чтение: Ctrl+Shift, Перевод: Ctrl+Alt)
        if WIDGET_ENABLED.load(Ordering::Relaxed) > 0 {
            let tts_read_spec = HOTKEY_TTS_READ_SPEC.load(Ordering::Relaxed);
            let tts_translate_spec = HOTKEY_TTS_TRANSLATE_SPEC.load(Ordering::Relaxed);

            if matches_any_hotkey(tts_read_spec, mods, vk, is_key_down, state_changed) {
                if !SHORTCUT_ACTIVE.swap(true, Ordering::SeqCst) {
                    if let Some(app) = APP_HANDLE.lock().unwrap().as_ref() {
                        let _ = app.emit("tts-action-read", ());
                    }
                    SHORTCUT_ACTIVE.store(false, Ordering::SeqCst);
                }
            } else if matches_any_hotkey(tts_translate_spec, mods, vk, is_key_down, state_changed) {
                if !SHORTCUT_ACTIVE.swap(true, Ordering::SeqCst) {
                    if let Some(app) = APP_HANDLE.lock().unwrap().as_ref() {
                        let _ = app.emit("tts-action-translate", ());
                    }
                    SHORTCUT_ACTIVE.store(false, Ordering::SeqCst);
                }
            }
        }

        // 6. Обработка хоткеев Капсулы (Запись: Ctrl+Win, Принудительная отправка: Win+Alt, Якорь: Alt+A)
        if CAPSULE_ENABLED.load(Ordering::Relaxed) > 0 {
            let record_spec = HOTKEY_RECORD_SPEC.load(Ordering::Relaxed);
            let force_send_spec = HOTKEY_FORCE_SEND_SPEC.load(Ordering::Relaxed);
            let anchor_spec = HOTKEY_ANCHOR_SPEC.load(Ordering::Relaxed);

            if matches_any_hotkey(anchor_spec, mods, vk, is_key_down, state_changed) {
                // Не перехватываем хоткей в окне настроек (чтобы его можно было перезаписать), если якорь сейчас не стоит
                let skip_for_settings = is_own_process_foreground() && !is_anchor_currently_active();
                if !skip_for_settings {
                    if !ANCHOR_HOTKEY_ACTIVE.swap(true, Ordering::SeqCst) {
                        if let Some(app) = APP_HANDLE.lock().unwrap().as_ref() {
                            let app_clone = app.clone();
                            std::thread::spawn(move || {
                                let _ = toggle_anchor_hotkey(app_clone);
                            });
                        }
                    }
                    if (anchor_spec & 0xFFFF) != 0 {
                        return 1;
                    }
                }
            } else if ANCHOR_HOTKEY_ACTIVE.load(Ordering::Relaxed) {
                let req_mods = anchor_spec & MOD_MASK;
                let req_vk = anchor_spec & 0xFFFF;
                if (mods & req_mods) != req_mods || (!is_key_down && req_vk != 0 && vk == req_vk) {
                    ANCHOR_HOTKEY_ACTIVE.store(false, Ordering::SeqCst);
                }
            }

            if matches_any_hotkey(force_send_spec, mods, vk, is_key_down, state_changed) {
                if !FORCE_SEND_ACTIVE.swap(true, Ordering::SeqCst) {
                    if let Some(app) = APP_HANDLE.lock().unwrap().as_ref() {
                        let _ = app.emit("global-force-send", ());
                    }
                }
            } else if FORCE_SEND_ACTIVE.load(Ordering::Relaxed) {
                let req_mods = force_send_spec & MOD_MASK;
                let req_vk = force_send_spec & 0xFFFF;
                if (mods & req_mods) != req_mods || (!is_key_down && req_vk != 0 && vk == req_vk) {
                    FORCE_SEND_ACTIVE.store(false, Ordering::SeqCst);
                }
            }

            if matches_any_hotkey(record_spec, mods, vk, is_key_down, state_changed) {
                if !RECORD_HOTKEY_ACTIVE.swap(true, Ordering::SeqCst) {
                    if !RECORDING_OR_PAUSED.load(Ordering::Relaxed) {
                        capture_recording_start_target_now();
                    }
                    if let Some(app) = APP_HANDLE.lock().unwrap().as_ref() {
                        let _ = app.emit("global-shortcut-pressed", ());
                    }
                }
            } else if RECORD_HOTKEY_ACTIVE.load(Ordering::Relaxed) {
                let req_mods = record_spec & MOD_MASK;
                let req_vk = record_spec & 0xFFFF;
                if (mods & req_mods) != req_mods || (!is_key_down && req_vk != 0 && vk == req_vk) {
                    if RECORD_HOTKEY_ACTIVE.swap(false, Ordering::SeqCst) {
                        if let Some(app) = APP_HANDLE.lock().unwrap().as_ref() {
                            let _ = app.emit("global-shortcut-released", ());
                        }
                    }
                }
            }
        }
    }
    CallNextHookEx(0, code, w_param, l_param)
}

#[tauri::command]
fn set_capsule_active(active: bool) {
    RECORDING_OR_PAUSED.store(active, Ordering::SeqCst);
}

#[tauri::command]
fn set_module_mode(module: String, mode: u8) {
    println!("SINC PRO MODULE MODE: {} -> {}", module, mode);
    match module.as_str() {
        "capsule" => CAPSULE_ENABLED.store(mode, Ordering::SeqCst),
        "widget" => WIDGET_ENABLED.store(mode, Ordering::SeqCst),
        "ocr" => OCR_ENABLED.store(mode, Ordering::SeqCst),
        "layout" => LAYOUT_CONVERTER_ENABLED.store(mode, Ordering::SeqCst),
        _ => {}
    }
}


#[tauri::command]
fn cancel_active_request() {
    CANCEL_REQUEST.store(true, std::sync::atomic::Ordering::SeqCst);
    println!("SINC PRO BACKEND: Request cancellation triggered.");
}

#[tauri::command]
fn is_minimized_startup() -> bool {
    MINIMIZED_STARTUP.load(std::sync::atomic::Ordering::SeqCst)
}

fn apply_autostart_registry(enabled: bool) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        let current_exe = std::env::current_exe()
            .map_err(|e| format!("Не удалось получить путь к исполняемому файлу: {}", e))?;
        let exe_str = current_exe.to_string_lossy();
        
        let run_key_path = r#"HKCU\Software\Microsoft\Windows\CurrentVersion\Run"#;
        let val_name = "SincPro";
        
        if enabled {
            let val_data = format!("\"{}\" --minimized", exe_str);
            let mut cmd = std::process::Command::new("reg");
            #[cfg(target_os = "windows")]
            cmd.creation_flags(0x08000000);
            let status = cmd
                .args(&["add", run_key_path, "/v", val_name, "/t", "REG_SZ", "/d", &val_data, "/f"])
                .status()
                .map_err(|e| format!("Не удалось выполнить reg add: {}", e))?;
            
            if !status.success() {
                return Err("Ошибка reg add при записи автозапуска".to_string());
            }
        } else {
            let mut cmd = std::process::Command::new("reg");
            #[cfg(target_os = "windows")]
            cmd.creation_flags(0x08000000);
            let _ = cmd
                .args(&["delete", run_key_path, "/v", val_name, "/f"])
                .status();
        }
        Ok(())
    }
    #[cfg(not(target_os = "windows"))]
    {
        Err("Поддерживается только Windows".to_string())
    }
}

fn check_autostart_registry() -> Result<bool, String> {
    #[cfg(target_os = "windows")]
    {
        let run_key_path = r#"HKCU\Software\Microsoft\Windows\CurrentVersion\Run"#;
        let val_name = "SincPro";
        
        let mut cmd = std::process::Command::new("reg");
        #[cfg(target_os = "windows")]
        cmd.creation_flags(0x08000000);
        let output = cmd
            .args(&["query", run_key_path, "/v", val_name])
            .output()
            .map_err(|e| format!("Не удалось выполнить reg query: {}", e))?;
        
        Ok(output.status.success())
    }
    #[cfg(not(target_os = "windows"))]
    {
        Ok(false)
    }
}

#[tauri::command]
fn set_autostart_enabled(app_handle: tauri::AppHandle, enabled: bool) -> Result<(), String> {
    apply_autostart_registry(enabled)?;
    let mut config = load_config_internal(&app_handle).unwrap_or_default();
    config.autostart_enabled = Some(enabled);
    if let Ok(config_dir) = app_handle.path().app_config_dir() {
        let _ = std::fs::create_dir_all(&config_dir);
        if let Ok(json_str) = serde_json::to_string_pretty(&config) {
            let _ = std::fs::write(config_dir.join("config.json"), json_str);
        }
    }
    Ok(())
}

#[tauri::command]
fn is_autostart_enabled(app_handle: tauri::AppHandle) -> Result<bool, String> {
    let reg_enabled = check_autostart_registry()?;
    if let Ok(mut config) = load_config_internal(&app_handle) {
        if config.autostart_enabled == Some(true) && !reg_enabled {
            let _ = apply_autostart_registry(true);
            return Ok(true);
        }
        if config.autostart_enabled.is_none() && reg_enabled {
            config.autostart_enabled = Some(true);
            if let Ok(config_dir) = app_handle.path().app_config_dir() {
                if let Ok(json_str) = serde_json::to_string_pretty(&config) {
                    let _ = std::fs::write(config_dir.join("config.json"), json_str);
                }
            }
            return Ok(true);
        }
        if let Some(cfg_val) = config.autostart_enabled {
            return Ok(cfg_val);
        }
    }
    Ok(reg_enabled)
}

#[tauri::command]
async fn show_capsule_window(app_handle: tauri::AppHandle) -> Result<(), String> {
    if let Some(w) = app_handle.get_webview_window("capsule") {
        #[cfg(target_os = "windows")]
        {
            use raw_window_handle::{HasWindowHandle, RawWindowHandle};
            use winapi::um::winuser::{ShowWindow, SW_SHOWNOACTIVATE};
            if let Ok(handle) = w.window_handle() {
                if let RawWindowHandle::Win32(win_handle) = handle.as_raw() {
                    let hwnd = win_handle.hwnd.get() as isize;
                    make_overlay_borderless(hwnd);
                    unsafe {
                        ShowWindow(hwnd as _, SW_SHOWNOACTIVATE);
                    }
                    ensure_overlay_topmost(hwnd);
                }
            }
            ensure_webview_window_borderless(&w);
        }
        #[cfg(not(target_os = "windows"))]
        w.show().map_err(|e| e.to_string())?;
        HIT_REGIONS_DIRTY.store(true, Ordering::Relaxed);
        let _ = w.emit("window-visibility", serde_json::json!({ "visible": true }));
    }
    Ok(())
}

#[tauri::command]
async fn hide_capsule_window(app_handle: tauri::AppHandle) -> Result<(), String> {
    if let Some(w) = app_handle.get_webview_window("capsule") {
        let _ = w.emit("window-visibility", serde_json::json!({ "visible": false }));
        w.hide().map_err(|e| e.to_string())?;
        HIT_REGIONS_DIRTY.store(true, Ordering::Relaxed);
    }
    Ok(())
}

#[tauri::command]
async fn show_widget_window(app_handle: tauri::AppHandle) -> Result<(), String> {
    if let Some(w) = app_handle.get_webview_window("widget") {
        #[cfg(target_os = "windows")]
        {
            use raw_window_handle::{HasWindowHandle, RawWindowHandle};
            use winapi::um::winuser::{ShowWindow, SW_SHOWNOACTIVATE};
            if let Ok(handle) = w.window_handle() {
                if let RawWindowHandle::Win32(win_handle) = handle.as_raw() {
                    let hwnd = win_handle.hwnd.get() as isize;
                    make_overlay_borderless(hwnd);
                    unsafe {
                        ShowWindow(hwnd as _, SW_SHOWNOACTIVATE);
                    }
                    ensure_overlay_topmost(hwnd);
                }
            }
            ensure_webview_window_borderless(&w);
        }
        #[cfg(not(target_os = "windows"))]
        w.show().map_err(|e| e.to_string())?;
        HIT_REGIONS_DIRTY.store(true, Ordering::Relaxed);
        let _ = w.emit("window-visibility", serde_json::json!({ "visible": true }));
        let _ = w.emit("widget-shown", ());
    }
    Ok(())
}

#[tauri::command]
async fn hide_widget_window(app_handle: tauri::AppHandle) -> Result<(), String> {
    if let Some(w) = app_handle.get_webview_window("widget") {
        let _ = w.emit("window-visibility", serde_json::json!({ "visible": false }));
        w.hide().map_err(|e| e.to_string())?;
        HIT_REGIONS_DIRTY.store(true, Ordering::Relaxed);
    }
    Ok(())
}

#[tauri::command]
async fn show_ocr_window(app_handle: tauri::AppHandle) -> Result<(), String> {
    if let Some(w) = app_handle.get_webview_window("ocr") {
        let _ = w.show();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        if let Ok(handle) = w.window_handle() {
            if let RawWindowHandle::Win32(win_handle) = handle.as_raw() {
                let hwnd = win_handle.hwnd.get() as isize;
                
                use winapi::um::winuser::{GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN};
                let x = unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) };
                let y = unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) };
                let width = unsafe { GetSystemMetrics(SM_CXVIRTUALSCREEN) };
                let height = unsafe { GetSystemMetrics(SM_CYVIRTUALSCREEN) };
                
                println!("SINC PRO OCR NATIVE SHOW: hwnd=0x{:X}, x={}, y={}, w={}, h={}", hwnd, x, y, width, height);
                
                #[link(name = "user32")]
                extern "system" {
                    fn SetWindowPos(
                        hWnd: isize,
                        hWndInsertAfter: isize,
                        X: i32,
                        Y: i32,
                        cx: i32,
                        cy: i32,
                        uFlags: u32,
                    ) -> i32;
                    fn ShowWindow(hWnd: isize, nCmdShow: i32) -> i32;
                    fn SetForegroundWindow(hWnd: isize) -> i32;
                }
                
                const HWND_TOPMOST: isize = -1;
                const SWP_NOACTIVATE: u32 = 0x0010;
                const SWP_NOCOPYBITS: u32 = 0x0100;
                const SWP_NOOWNERZORDER: u32 = 0x0200;
                const SWP_SHOWWINDOW: u32 = 0x0040;
                
                unsafe {
                    SetWindowPos(
                        hwnd,
                        HWND_TOPMOST,
                        x,
                        y,
                        width,
                        height,
                        SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_NOCOPYBITS | SWP_SHOWWINDOW,
                    );
                    ShowWindow(hwnd, 5); // SW_SHOW
                    SetForegroundWindow(hwnd);
                }
            }
        }
        let _ = w.set_always_on_top(true);
        let _ = w.emit("window-visibility", serde_json::json!({ "visible": true }));
        let _ = app_handle.emit("ocr-visibility-changed", true);
    }
    OCR_WINDOW_VISIBLE.store(true, std::sync::atomic::Ordering::SeqCst);
    Ok(())
}

#[tauri::command]
async fn hide_ocr_window(app_handle: tauri::AppHandle) -> Result<(), String> {
    println!("SINC PRO OCR: hide_ocr_window command called");
    if let Some(w) = app_handle.get_webview_window("ocr") {
        let _ = w.emit("window-visibility", serde_json::json!({ "visible": false }));
        #[cfg(target_os = "windows")]
        {
            use raw_window_handle::{HasWindowHandle, RawWindowHandle};
            if let Ok(handle) = w.window_handle() {
                if let RawWindowHandle::Win32(win_handle) = handle.as_raw() {
                    let hwnd = win_handle.hwnd.get() as isize;
                    #[link(name = "user32")]
                    extern "system" {
                        fn ShowWindow(hWnd: isize, nCmdShow: i32) -> i32;
                    }
                    unsafe {
                        ShowWindow(hwnd, 0); // SW_HIDE
                    }
                    println!("SINC PRO OCR: Native ShowWindow SW_HIDE executed for hwnd=0x{:X}", hwnd);
                }
            }
        }
        w.hide().map_err(|e| e.to_string())?;
        let _ = app_handle.emit("ocr-visibility-changed", false);
        println!("SINC PRO OCR: ocr-visibility-changed false emitted");
    }
    OCR_WINDOW_VISIBLE.store(false, std::sync::atomic::Ordering::SeqCst);
    Ok(())
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct LocalAiServer {
    pub id: String,
    pub name: String,
    pub url: String,
    pub model: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct AppConfig {
    #[serde(default = "default_ui_lang")]
    pub ui_lang: String,
    #[serde(default = "default_dictation_lang")]
    pub dictation_lang: String,
    #[serde(default)]
    pub user_name: String,
    #[serde(default)]
    pub api_key: String,
    #[serde(default)]
    pub yandex_api_key: String,
    #[serde(default = "default_ai_model")]
    pub ai_model: String,
    #[serde(default = "default_ocr_mode")]
    pub ocr_mode: String,
    
    // Режимы работы окон
    #[serde(default = "default_capsule_mode")]
    pub capsule_mode: u8,
    #[serde(default = "default_widget_mode")]
    pub widget_mode: u8,
    #[serde(default = "default_ocr_mode_switch")]
    pub ocr_mode_switch: u8,
    #[serde(default = "default_layout_converter_mode")]
    pub layout_converter_mode: u8,
    
    // Настройки капсулы, главного окна и масштаба виджетов
    #[serde(default)]
    pub autostart_enabled: Option<bool>,
    #[serde(default = "default_true")]
    pub capsule_magnet: bool,
    #[serde(default = "default_widget_scale")]
    pub widget_scale: f32,
    #[serde(default)]
    pub widget_x: Option<i32>,
    #[serde(default)]
    pub widget_y: Option<i32>,
    #[serde(default)]
    pub capsule_x: Option<i32>,
    #[serde(default)]
    pub capsule_y: Option<i32>,
    #[serde(default = "default_capsule_preset")]
    pub capsule_preset: String,
    #[serde(default)]
    pub main_x: Option<i32>,
    #[serde(default)]
    pub main_y: Option<i32>,
    #[serde(default)]
    pub main_width: Option<u32>,
    #[serde(default)]
    pub main_height: Option<u32>,
    #[serde(default)]
    pub dashboard_view_mode: Option<String>,
    
    // Настройки TTS
    #[serde(default = "default_tts_speed")]
    pub tts_speed: f32,
    #[serde(default = "default_tts_volume")]
    pub tts_volume: f32,
    #[serde(default = "default_tts_voice")]
    pub tts_voice: String,
    #[serde(default = "default_false")]
    pub tts_translate: bool,
    #[serde(default = "default_true")]
    pub tts_expressive_intonation: bool,
    #[serde(default = "default_tts_start_buffer_chars")]
    pub tts_start_buffer_chars: usize,

    // Движки для STT и TTS
    #[serde(default = "default_stt_engine")]
    pub stt_engine: String,
    #[serde(default = "default_tts_engine")]
    pub tts_engine: String,
    #[serde(default = "default_stt_local_model")]
    pub stt_local_model: String,
    #[serde(default = "default_tts_local_voice")]
    pub tts_local_voice: String,
    #[serde(default = "default_tts_gemini_model")]
    pub tts_gemini_model: String,
    #[serde(default = "default_tts_gemini_thinking")]
    pub tts_gemini_thinking: String,

    // Горячие клавиши смены раскладки (обратная совместимость)
    #[serde(default = "default_layout_hotkey_modifier")]
    pub layout_hotkey_modifier: String,
    #[serde(default = "default_layout_hotkey_key")]
    pub layout_hotkey_key: String,

    // Настраиваемые глобальные комбинации клавиш
    #[serde(default = "default_hotkey_record")]
    pub hotkey_record: String,
    #[serde(default = "default_hotkey_force_send")]
    pub hotkey_force_send: String,
    #[serde(default = "default_hotkey_anchor")]
    pub hotkey_anchor: String,
    #[serde(default = "default_hotkey_tts_read")]
    pub hotkey_tts_read: String,
    #[serde(default = "default_hotkey_tts_translate")]
    pub hotkey_tts_translate: String,
    #[serde(default = "default_hotkey_tts_append")]
    pub hotkey_tts_append: String,
    #[serde(default = "default_hotkey_ocr")]
    pub hotkey_ocr: String,
    #[serde(default = "default_hotkey_layout_convert")]
    pub hotkey_layout_convert: String,
    #[serde(default = "default_hotkey_layout_undo")]
    pub hotkey_layout_undo: String,
    #[serde(default = "default_hotkey_layout_exclude")]
    pub hotkey_layout_exclude: String,
    
    #[serde(default = "default_layout_excluded_words")]
    pub layout_excluded_words: Vec<String>,
    
    #[serde(default = "default_layout_excluded_processes")]
    pub layout_excluded_processes: Vec<String>,
    
    #[serde(default)]
    pub ai_servers: Vec<LocalAiServer>,
}

impl Default for AppConfig {
    fn default() -> Self {
        AppConfig {
            ui_lang: "ru".to_string(),
            dictation_lang: "auto".to_string(),
            user_name: "".to_string(),
            api_key: "".to_string(),
            yandex_api_key: "".to_string(),
            ai_model: "gemini-2.0-flash".to_string(),
            ocr_mode: "text".to_string(),
            capsule_mode: 2,
            widget_mode: 2,
            ocr_mode_switch: 0,
            layout_converter_mode: 2,
            autostart_enabled: None,
            capsule_magnet: true,
            widget_scale: 1.0,
            widget_x: None,
            widget_y: None,
            capsule_x: None,
            capsule_y: None,
            capsule_preset: default_capsule_preset(),
            main_x: None,
            main_y: None,
            main_width: None,
            main_height: None,
            dashboard_view_mode: None,
            tts_speed: 1.0,
            tts_volume: 1.0,
            tts_voice: "ru-RU-SvetlanaNeural".to_string(),
            tts_translate: false,
            tts_expressive_intonation: true,
            tts_start_buffer_chars: 300,
            stt_engine: "gemini".to_string(),
            tts_engine: "edge".to_string(),
            stt_local_model: "ggml-base.bin".to_string(),
            tts_local_voice: "ru_RU-dmitri-medium.onnx".to_string(),
            tts_gemini_model: default_tts_gemini_model(),
            tts_gemini_thinking: default_tts_gemini_thinking(),
            layout_hotkey_modifier: "Ctrl".to_string(),
            layout_hotkey_key: "Pause".to_string(),
            hotkey_record: default_hotkey_record(),
            hotkey_force_send: default_hotkey_force_send(),
            hotkey_anchor: default_hotkey_anchor(),
            hotkey_tts_read: default_hotkey_tts_read(),
            hotkey_tts_translate: default_hotkey_tts_translate(),
            hotkey_tts_append: default_hotkey_tts_append(),
            hotkey_ocr: default_hotkey_ocr(),
            hotkey_layout_convert: default_hotkey_layout_convert(),
            hotkey_layout_undo: default_hotkey_layout_undo(),
            hotkey_layout_exclude: default_hotkey_layout_exclude(),
            layout_excluded_words: default_layout_excluded_words(),
            layout_excluded_processes: default_layout_excluded_processes(),
            ai_servers: vec![],
        }
    }
}

fn default_widget_scale() -> f32 {
    1.0
}

fn default_capsule_preset() -> String {
    "summary".to_string()
}

fn default_tts_volume() -> f32 {
    1.0
}

fn default_tts_start_buffer_chars() -> usize {
    300
}

fn default_tts_gemini_model() -> String {
    "gemini-2.5-flash-native-audio-latest".to_string()
}

fn default_tts_gemini_thinking() -> String {
    "off".to_string()
}

fn default_layout_excluded_words() -> Vec<String> {
    vec![
        "ok".to_string(),
        "id".to_string(),
        "ip".to_string(),
        "ui".to_string(),
        "ux".to_string(),
        "ai".to_string(),
        "api".to_string(),
        "rgb".to_string(),
        "fps".to_string(),
        "gpu".to_string(),
        "cpu".to_string(),
        "ram".to_string(),
        "ssd".to_string(),
        "usb".to_string(),
        "pdf".to_string(),
        "mp3".to_string(),
        "mp4".to_string(),
        "png".to_string(),
        "jpg".to_string(),
        "svg".to_string(),
        "css".to_string(),
        "html".to_string(),
        "json".to_string(),
        "sql".to_string(),
        "git".to_string(),
        "ssh".to_string(),
        "vpn".to_string(),
        "dns".to_string(),
        "url".to_string(),
    ]
}

fn default_layout_excluded_processes() -> Vec<String> {
    vec![
        "cmd.exe".to_string(),
        "powershell.exe".to_string(),
        "git.exe".to_string(),
        "cargo.exe".to_string(),
        "code.exe".to_string(),
        "idea64.exe".to_string(),
        "clion64.exe".to_string(),
        "studio64.exe".to_string(),
    ]
}

fn default_ui_lang() -> String {
    "ru".to_string()
}
fn default_dictation_lang() -> String {
    "auto".to_string()
}
fn default_ai_model() -> String {
    "gemini-2.0-flash".to_string()
}
fn default_ocr_mode() -> String {
    "text".to_string()
}
fn default_capsule_mode() -> u8 {
    2
}
fn default_widget_mode() -> u8 {
    2
}
fn default_ocr_mode_switch() -> u8 {
    0
}
fn default_true() -> bool {
    true
}
fn default_false() -> bool {
    false
}
fn default_tts_speed() -> f32 {
    1.0
}
fn default_tts_voice() -> String {
    "ru-RU-SvetlanaNeural".to_string()
}
fn default_layout_converter_mode() -> u8 {
    2
}
fn default_layout_hotkey_modifier() -> String {
    "Ctrl".to_string()
}
fn default_layout_hotkey_key() -> String {
    "Pause".to_string()
}
fn default_hotkey_record() -> String {
    "Ctrl+Win".to_string()
}
fn default_hotkey_force_send() -> String {
    "Win+Alt".to_string()
}
fn default_hotkey_anchor() -> String {
    "Alt+A".to_string()
}
fn default_hotkey_tts_read() -> String {
    "Ctrl+Shift".to_string()
}
fn default_hotkey_tts_translate() -> String {
    "Ctrl+Alt".to_string()
}
fn default_hotkey_tts_append() -> String {
    "Ctrl+Tab".to_string()
}
fn default_hotkey_ocr() -> String {
    "Alt+Q".to_string()
}
fn default_hotkey_layout_convert() -> String {
    "Ctrl+Pause".to_string()
}
fn default_hotkey_layout_undo() -> String {
    "Shift+Backspace".to_string()
}
fn default_hotkey_layout_exclude() -> String {
    "Ctrl+Alt+Shift+X".to_string()
}
fn default_stt_engine() -> String {
    "gemini".to_string()
}
fn default_tts_engine() -> String {
    "edge".to_string()
}
fn default_stt_local_model() -> String {
    "ggml-base.bin".to_string()
}
fn default_tts_local_voice() -> String {
    "ru_RU-dmitri-medium.onnx".to_string()
}

// Один AI-результат (может быть несколько на одну запись)
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct AiResult {
    pub preset: String,
    pub preset_label: String,
    pub text: String,
    pub timestamp: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct HistoryEntry {
    pub id: String,
    pub timestamp: String,
    pub duration_secs: u32,
    // Новое поле: дословная транскрипция
    #[serde(default)]
    pub raw_transcript: String,
    // Обратная совместимость со старыми записями (transcript вместо raw_transcript)
    #[serde(default)]
    pub transcript: String,
    // Пресет (для обратной совместимости)
    #[serde(default)]
    pub preset: String,
    #[serde(default)]
    pub preset_label: String,
    // Список AI-результатов
    #[serde(default)]
    pub ai_results: Vec<AiResult>,
    pub audio_path: String,
    #[serde(default)]
    pub stt_model: String,
    #[serde(default)]
    pub llm_model: String,
}

#[derive(Deserialize)]
struct GeminiResponse {
    candidates: Option<Vec<GeminiCandidate>>,
}

#[derive(Deserialize)]
struct GeminiCandidate {
    content: Option<GeminiContent>,
}

#[derive(Deserialize)]
struct GeminiContent {
    parts: Option<Vec<GeminiPart>>,
}

#[derive(Deserialize)]
struct GeminiPart {
    text: Option<String>,
}

fn parse_hotkey_modifier(m: &str) -> u8 {
    match m {
        "Ctrl" => 1,
        "Alt" => 2,
        "Shift" => 3,
        "Win" => 4,
        _ => 1,
    }
}

fn parse_hotkey_key(k: &str) -> u32 {
    match k {
        "Pause" => 0x13,
        "`" => 0xC0,
        "CapsLock" => 0x14,
        "Insert" => 0x2D,
        "ScrollLock" => 0x91,
        "F12" => 0x7B,
        _ => 0x13,
    }
}

fn sanitize_excluded_processes(procs: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for p in procs {
        let lower = p.trim().to_lowercase();
        if lower.is_ascii()
            && lower.ends_with(".exe")
            && lower.len() > 4
            && lower
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
            && seen.insert(lower.clone())
        {
            out.push(lower);
        }
    }
    out
}

fn sync_layout_config(config: &AppConfig) {
    LAYOUT_CONVERTER_ENABLED.store(config.layout_converter_mode, Ordering::SeqCst);
    LAYOUT_HOTKEY_MODIFIER.store(parse_hotkey_modifier(&config.layout_hotkey_modifier), Ordering::SeqCst);
    LAYOUT_HOTKEY_KEY.store(parse_hotkey_key(&config.layout_hotkey_key), Ordering::SeqCst);

    // Синхронизируем все 9 глобальных комбинаций клавиш
    let rec_spec = parse_hotkey_spec(&config.hotkey_record);
    if rec_spec != 0 { HOTKEY_RECORD_SPEC.store(rec_spec, Ordering::SeqCst); }

    let send_spec = parse_hotkey_spec(&config.hotkey_force_send);
    if send_spec != 0 { HOTKEY_FORCE_SEND_SPEC.store(send_spec, Ordering::SeqCst); }

    let anchor_spec = parse_hotkey_spec(&config.hotkey_anchor);
    if anchor_spec != 0 { HOTKEY_ANCHOR_SPEC.store(anchor_spec, Ordering::SeqCst); }

    let read_spec = parse_hotkey_spec(&config.hotkey_tts_read);
    if read_spec != 0 { HOTKEY_TTS_READ_SPEC.store(read_spec, Ordering::SeqCst); }

    let tr_spec = parse_hotkey_spec(&config.hotkey_tts_translate);
    if tr_spec != 0 { HOTKEY_TTS_TRANSLATE_SPEC.store(tr_spec, Ordering::SeqCst); }

    let app_spec = parse_hotkey_spec(&config.hotkey_tts_append);
    if app_spec != 0 { HOTKEY_TTS_APPEND_SPEC.store(app_spec, Ordering::SeqCst); }

    let ocr_spec = parse_hotkey_spec(&config.hotkey_ocr);
    if ocr_spec != 0 { HOTKEY_OCR_SPEC.store(ocr_spec, Ordering::SeqCst); }

    let layout_combo = if config.hotkey_layout_convert == "Ctrl+Pause"
        && (config.layout_hotkey_modifier != "Ctrl" || config.layout_hotkey_key != "Pause")
    {
        format!("{}+{}", config.layout_hotkey_modifier, config.layout_hotkey_key)
    } else {
        config.hotkey_layout_convert.clone()
    };
    let conv_spec = parse_hotkey_spec(&layout_combo);
    if conv_spec != 0 { HOTKEY_LAYOUT_CONVERT_SPEC.store(conv_spec, Ordering::SeqCst); }

    let undo_spec = parse_hotkey_spec(&config.hotkey_layout_undo);
    if undo_spec != 0 { HOTKEY_LAYOUT_UNDO_SPEC.store(undo_spec, Ordering::SeqCst); }

    let excl_spec = parse_hotkey_spec(&config.hotkey_layout_exclude);
    if excl_spec != 0 { HOTKEY_LAYOUT_EXCLUDE_SPEC.store(excl_spec, Ordering::SeqCst); }

    let mut word_set = EXCLUDED_WORDS.lock().unwrap();
    word_set.clear();
    for word in &config.layout_excluded_words {
        word_set.insert(word.to_lowercase());
    }

    let sanitized_procs = sanitize_excluded_processes(config.layout_excluded_processes.clone());
    let mut proc_set = EXCLUDED_PROCESSES.lock().unwrap();
    proc_set.clear();
    for proc in sanitized_procs {
        proc_set.insert(proc);
    }
}

fn clean_gemini_error(err: &str) -> String {
    if err.contains("RESOURCE_EXHAUSTED") || err.contains("quota") || err.contains("429") {
        "Превышена квота запросов (429 Rate Limit)".to_string()
    } else if err.contains("API_KEY_INVALID") || err.contains("API key not valid") || (err.contains("400") && err.contains("key")) {
        "Неверный API-ключ Gemini".to_string()
    } else if err.contains("503") || err.contains("Service Unavailable") {
        "Сервис Gemini временно недоступен (503)".to_string()
    } else if err.contains("404") || err.contains("not found") {
        "Модель Gemini не найдена (404)".to_string()
    } else {
        let clean = err.replace('\n', " ").replace('\r', "");
        if clean.len() > 80 {
            format!("{}...", &clean[..80])
        } else {
            clean
        }
    }
}

fn load_config_internal(app_handle: &tauri::AppHandle) -> Result<AppConfig, String> {
    let config_dir = app_handle
        .path()
        .app_config_dir()
        .map_err(|e| e.to_string())?;
    let config_path = config_dir.join("config.json");
    if !config_path.exists() {
        return Ok(AppConfig::default());
    }
    let json_str = std::fs::read_to_string(config_path).map_err(|e| e.to_string())?;
    let mut config: AppConfig = serde_json::from_str(&json_str).map_err(|e| e.to_string())?;
    let ai_lower = config.ai_model.trim().to_lowercase();
    if ai_lower.contains("native-audio") || ai_lower.contains("-live") {
        config.ai_model = "gemini-2.5-flash".to_string();
    }
    config.tts_gemini_model = normalize_gemini_live_tts_model(&config.tts_gemini_model);
    config.tts_gemini_thinking = "off".to_string();
    config.layout_excluded_processes = sanitize_excluded_processes(config.layout_excluded_processes);
    Ok(config)
}

#[tauri::command]
async fn load_config(app_handle: tauri::AppHandle) -> Result<AppConfig, String> {
    let cfg = load_config_internal(&app_handle)?;
    maybe_prewarm_gemini_live_ws(&cfg);
    Ok(cfg)
}

#[tauri::command]
async fn save_config(app_handle: tauri::AppHandle, mut config: AppConfig) -> Result<(), String> {
    config.tts_gemini_model = normalize_gemini_live_tts_model(&config.tts_gemini_model);
    config.tts_gemini_thinking = "off".to_string();
    config.layout_excluded_processes = sanitize_excluded_processes(config.layout_excluded_processes);
    let config_dir = app_handle
        .path()
        .app_config_dir()
        .map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&config_dir).map_err(|e| e.to_string())?;
    let config_path = config_dir.join("config.json");
    let json_str = serde_json::to_string_pretty(&config).map_err(|e| e.to_string())?;
    std::fs::write(config_path, json_str).map_err(|e| e.to_string())?;

    // Синхронизируем глобальные атомики
    CAPSULE_ENABLED.store(config.capsule_mode, Ordering::SeqCst);
    WIDGET_ENABLED.store(config.widget_mode, Ordering::SeqCst);
    OCR_ENABLED.store(config.ocr_mode_switch, Ordering::SeqCst);
    if let Ok(mut locks) = MODEL_LOCKS.lock() {
        locks.clear();
    }
    if let Ok(mut penalty) = MODEL_TIMECODE_PENALTY.lock() {
        penalty.clear();
    }
    if let Ok(mut last_m) = LAST_WORKING_MODEL.lock() {
        *last_m = None;
    }
    sync_layout_config(&config);
    maybe_prewarm_gemini_live_ws(&config);
    let _ = app_handle.emit("config-updated", &config);

    Ok(())
}

#[tauri::command]
async fn update_config_fields(app_handle: tauri::AppHandle, fields: serde_json::Value) -> Result<(), String> {
    let mut config = load_config_internal(&app_handle).unwrap_or_else(|_| AppConfig::default());

    if let Some(obj) = fields.as_object() {
        if let Some(val) = obj.get("ui_lang") {
            if let Some(s) = val.as_str() { config.ui_lang = s.to_string(); }
        }
        if let Some(val) = obj.get("dictation_lang") {
            if let Some(s) = val.as_str() { config.dictation_lang = s.to_string(); }
        }
        if let Some(val) = obj.get("user_name") {
            if let Some(s) = val.as_str() { config.user_name = s.to_string(); }
        }
        if let Some(val) = obj.get("api_key") {
            if let Some(s) = val.as_str() { config.api_key = s.to_string(); }
        }
        if let Some(val) = obj.get("yandex_api_key") {
            if let Some(s) = val.as_str() { config.yandex_api_key = s.to_string(); }
        }
        if let Some(val) = obj.get("ai_model") {
            if let Some(s) = val.as_str() { config.ai_model = s.to_string(); }
        }
        if let Some(val) = obj.get("ocr_mode") {
            if let Some(s) = val.as_str() { config.ocr_mode = s.to_string(); }
        }
        if let Some(val) = obj.get("capsule_mode") {
            if let Some(n) = val.as_u64() { config.capsule_mode = n as u8; }
        }
        if let Some(val) = obj.get("widget_mode") {
            if let Some(n) = val.as_u64() { config.widget_mode = n as u8; }
        }
        if let Some(val) = obj.get("ocr_mode_switch") {
            if let Some(n) = val.as_u64() { config.ocr_mode_switch = n as u8; }
        }
        if let Some(val) = obj.get("autostart_enabled") {
            if let Some(b) = val.as_bool() { config.autostart_enabled = Some(b); }
        }
        if let Some(val) = obj.get("capsule_magnet") {
            if let Some(b) = val.as_bool() { config.capsule_magnet = b; }
        }
        if let Some(val) = obj.get("widget_scale") {
            if let Some(f) = val.as_f64() { config.widget_scale = (f as f32).clamp(0.7, 1.5); }
            else if let Some(n) = val.as_u64() { config.widget_scale = (n as f32).clamp(0.7, 1.5); }
        }
        if let Some(val) = obj.get("widget_x") {
            if let Some(n) = val.as_i64() { config.widget_x = Some(n as i32); }
            else if let Some(f) = val.as_f64() { config.widget_x = Some(f.round() as i32); }
        }
        if let Some(val) = obj.get("widget_y") {
            if let Some(n) = val.as_i64() { config.widget_y = Some(n as i32); }
            else if let Some(f) = val.as_f64() { config.widget_y = Some(f.round() as i32); }
        }
        if let Some(val) = obj.get("capsule_x") {
            if let Some(n) = val.as_i64() { config.capsule_x = Some(n as i32); }
            else if let Some(f) = val.as_f64() { config.capsule_x = Some(f.round() as i32); }
        }
        if let Some(val) = obj.get("capsule_y") {
            if let Some(n) = val.as_i64() { config.capsule_y = Some(n as i32); }
            else if let Some(f) = val.as_f64() { config.capsule_y = Some(f.round() as i32); }
        }
        if let Some(val) = obj.get("capsule_preset") {
            if let Some(s) = val.as_str() { config.capsule_preset = s.to_string(); }
        }
        if let Some(val) = obj.get("main_x") {
            if let Some(n) = val.as_i64() { config.main_x = Some(n as i32); }
            else if let Some(f) = val.as_f64() { config.main_x = Some(f.round() as i32); }
        }
        if let Some(val) = obj.get("main_y") {
            if let Some(n) = val.as_i64() { config.main_y = Some(n as i32); }
            else if let Some(f) = val.as_f64() { config.main_y = Some(f.round() as i32); }
        }
        if let Some(val) = obj.get("main_width") {
            if let Some(n) = val.as_u64() { config.main_width = Some(n as u32); }
            else if let Some(f) = val.as_f64() { config.main_width = Some(f.round().max(100.0) as u32); }
        }
        if let Some(val) = obj.get("main_height") {
            if let Some(n) = val.as_u64() { config.main_height = Some(n as u32); }
            else if let Some(f) = val.as_f64() { config.main_height = Some(f.round().max(100.0) as u32); }
        }
        if let Some(val) = obj.get("dashboard_view_mode") {
            if let Some(s) = val.as_str() { config.dashboard_view_mode = Some(s.to_string()); }
        }
        if let Some(val) = obj.get("tts_speed") {
            if let Some(f) = val.as_f64() { config.tts_speed = f as f32; }
            else if let Some(n) = val.as_u64() { config.tts_speed = n as f32; }
        }
        if let Some(val) = obj.get("tts_volume") {
            if let Some(f) = val.as_f64() { config.tts_volume = (f as f32).clamp(0.0, 2.0); }
            else if let Some(n) = val.as_u64() { config.tts_volume = (n as f32).clamp(0.0, 2.0); }
        }
        if let Some(val) = obj.get("tts_voice") {
            if let Some(s) = val.as_str() { config.tts_voice = s.to_string(); }
        }
        if let Some(val) = obj.get("tts_translate") {
            if let Some(b) = val.as_bool() { config.tts_translate = b; }
        }
        if let Some(val) = obj.get("tts_expressive_intonation") {
            if let Some(b) = val.as_bool() { config.tts_expressive_intonation = b; }
        }
        if let Some(val) = obj.get("tts_start_buffer_chars") {
            if let Some(n) = val.as_u64() { config.tts_start_buffer_chars = (n as usize).min(5000); }
            else if let Some(f) = val.as_f64() { config.tts_start_buffer_chars = (f.round().max(0.0) as usize).min(5000); }
        }
        if let Some(val) = obj.get("stt_engine") {
            if let Some(s) = val.as_str() { config.stt_engine = s.to_string(); }
        }
        if let Some(val) = obj.get("tts_engine") {
            if let Some(s) = val.as_str() { config.tts_engine = s.to_string(); }
        }
        if let Some(val) = obj.get("stt_local_model") {
            if let Some(s) = val.as_str() { config.stt_local_model = s.to_string(); }
        }
        if let Some(val) = obj.get("tts_local_voice") {
            if let Some(s) = val.as_str() { config.tts_local_voice = s.to_string(); }
        }
        if let Some(val) = obj.get("tts_gemini_model") {
            if let Some(s) = val.as_str() {
                config.tts_gemini_model = normalize_gemini_live_tts_model(s);
            }
        }
        if obj.contains_key("tts_gemini_thinking") {
            config.tts_gemini_thinking = "off".to_string();
        }
        if let Some(val) = obj.get("layout_converter_mode") {
            if let Some(n) = val.as_u64() { config.layout_converter_mode = n as u8; }
        }
        if let Some(val) = obj.get("layout_hotkey_modifier") {
            if let Some(s) = val.as_str() {
                config.layout_hotkey_modifier = s.to_string();
                config.hotkey_layout_convert = format!("{}+{}", config.layout_hotkey_modifier, config.layout_hotkey_key);
            }
        }
        if let Some(val) = obj.get("layout_hotkey_key") {
            if let Some(s) = val.as_str() {
                config.layout_hotkey_key = s.to_string();
                config.hotkey_layout_convert = format!("{}+{}", config.layout_hotkey_modifier, config.layout_hotkey_key);
            }
        }
        if let Some(val) = obj.get("hotkey_record") {
            if let Some(s) = val.as_str() { config.hotkey_record = s.to_string(); }
        }
        if let Some(val) = obj.get("hotkey_force_send") {
            if let Some(s) = val.as_str() { config.hotkey_force_send = s.to_string(); }
        }
        if let Some(val) = obj.get("hotkey_anchor") {
            if let Some(s) = val.as_str() { config.hotkey_anchor = s.to_string(); }
        }
        if let Some(val) = obj.get("hotkey_tts_read") {
            if let Some(s) = val.as_str() { config.hotkey_tts_read = s.to_string(); }
        }
        if let Some(val) = obj.get("hotkey_tts_translate") {
            if let Some(s) = val.as_str() { config.hotkey_tts_translate = s.to_string(); }
        }
        if let Some(val) = obj.get("hotkey_tts_append") {
            if let Some(s) = val.as_str() { config.hotkey_tts_append = s.to_string(); }
        }
        if let Some(val) = obj.get("hotkey_ocr") {
            if let Some(s) = val.as_str() { config.hotkey_ocr = s.to_string(); }
        }
        if let Some(val) = obj.get("hotkey_layout_convert") {
            if let Some(s) = val.as_str() { config.hotkey_layout_convert = s.to_string(); }
        }
        if let Some(val) = obj.get("hotkey_layout_undo") {
            if let Some(s) = val.as_str() { config.hotkey_layout_undo = s.to_string(); }
        }
        if let Some(val) = obj.get("hotkey_layout_exclude") {
            if let Some(s) = val.as_str() { config.hotkey_layout_exclude = s.to_string(); }
        }
        if let Some(val) = obj.get("layout_excluded_words") {
            if let Ok(words) = serde_json::from_value::<Vec<String>>(val.clone()) {
                config.layout_excluded_words = words;
            }
        }
        if let Some(val) = obj.get("layout_excluded_processes") {
            if let Ok(procs) = serde_json::from_value::<Vec<String>>(val.clone()) {
                config.layout_excluded_processes = sanitize_excluded_processes(procs);
            }
        }
        if let Some(val) = obj.get("ai_servers") {
            if let Ok(servers) = serde_json::from_value::<Vec<LocalAiServer>>(val.clone()) {
                config.ai_servers = servers;
            }
        }
    }

    let config_dir = app_handle
        .path()
        .app_config_dir()
        .map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&config_dir).map_err(|e| e.to_string())?;
    let config_path = config_dir.join("config.json");
    let json_str = serde_json::to_string_pretty(&config).map_err(|e| e.to_string())?;
    std::fs::write(config_path, json_str).map_err(|e| e.to_string())?;

    // Обновляем глобальные атомики
    CAPSULE_ENABLED.store(config.capsule_mode, Ordering::SeqCst);
    WIDGET_ENABLED.store(config.widget_mode, Ordering::SeqCst);
    OCR_ENABLED.store(config.ocr_mode_switch, Ordering::SeqCst);
    sync_layout_config(&config);
    maybe_prewarm_gemini_live_ws(&config);
    let _ = app_handle.emit("config-updated", &config);

    Ok(())
}
#[tauri::command]
async fn get_installed_voices(app_handle: tauri::AppHandle) -> Result<Vec<String>, String> {
    let app_data_dir = app_handle
        .path()
        .app_data_dir()
        .map_err(|e| e.to_string())?;
    let ext_dir = app_data_dir.join("extensions").join("tts");
    if !ext_dir.exists() {
        return Ok(vec![]);
    }
    let mut voices = Vec::new();
    if let Ok(entries) = std::fs::read_dir(ext_dir) {
        for entry in entries.filter_map(|e| e.ok()) {
            let path = entry.path();
            if path.is_file() {
                if let Some(ext) = path.extension() {
                    if ext == "onnx" {
                        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                            voices.push(name.to_string());
                        }
                    }
                }
            }
        }
    }
    Ok(voices)
}

#[tauri::command]
async fn get_installed_stt_models(app_handle: tauri::AppHandle) -> Result<Vec<String>, String> {
    let app_data_dir = app_handle
        .path()
        .app_data_dir()
        .map_err(|e| e.to_string())?;
    let ext_dir = app_data_dir.join("extensions").join("stt");
    if !ext_dir.exists() {
        return Ok(vec![]);
    }
    let mut models = Vec::new();
    if let Ok(entries) = std::fs::read_dir(ext_dir) {
        for entry in entries.filter_map(|e| e.ok()) {
            let path = entry.path();
            if path.is_file() {
                if let Some(ext) = path.extension() {
                    if ext == "bin" {
                        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                            models.push(name.to_string());
                        }
                    }
                }
            }
        }
    }
    Ok(models)
}

#[tauri::command]
async fn ping_ai_server(url: String) -> Result<String, String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_millis(2000))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());

    let check_url = format!("{}/v1/models", url.trim_end_matches('/'));

    match client.get(&check_url).send().await {
        Ok(res) => {
            if res.status().is_success() {
                Ok("online".to_string())
            } else {
                Ok("online".to_string())
            }
        }
        Err(_) => {
            let root_url = url.trim_end_matches('/').to_string();
            match client.get(&root_url).send().await {
                Ok(_) => Ok("online".to_string()),
                Err(_) => Ok("offline".to_string())
            }
        }
    }
}

#[tauri::command]
async fn check_extension_status(app_handle: tauri::AppHandle, ext_type: String) -> Result<String, String> {
    let app_data_dir = app_handle
        .path()
        .app_data_dir()
        .map_err(|e| e.to_string())?;

    let ext_dir = app_data_dir.join("extensions").join(&ext_type);

    if !ext_dir.exists() {
        return Ok("NotInstalled".to_string());
    }

    let has_exe = std::fs::read_dir(&ext_dir)
        .map(|entries| {
            entries.filter_map(|e| e.ok()).any(|entry| {
                let path = entry.path();
                path.is_file() && path.extension().map_or(false, |ext| ext == "exe")
            })
        })
        .unwrap_or(false);

    if has_exe {
        Ok("Installed".to_string())
    } else {
        Ok("NotInstalled".to_string())
    }
}

#[tauri::command]
async fn download_file_with_progress(
    app_handle: &tauri::AppHandle,
    _client: &reqwest::Client,
    url: &str,
    dest_path: &std::path::Path,
    ext_type: &str,
    progress_offset: f64,
    progress_scale: f64,
) -> Result<(), String> {
    use tauri::Emitter;
    use tokio::time::{sleep, Duration};

    println!("[DOWNLOAD] Starting curl download for: {}", url);

    if dest_path.exists() {
        let _ = std::fs::remove_file(dest_path);
    }

    let expected_size: u64 = if url.contains("piper_windows_amd64.zip") {
        15_600_000
    } else if url.contains("whisper-bin-x64.zip") {
        3_600_000
    } else if url.contains(".onnx") {
        63_200_000
    } else {
        5_000
    };

    let mut cmd = tokio::process::Command::new("curl");
    #[cfg(target_os = "windows")]
    cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    let mut child = cmd
        .arg("-L")
        .arg("-s")
        .arg("-o")
        .arg(dest_path)
        .arg(url)
        .spawn()
        .map_err(|e| format!("Не удалось запустить curl: {}", e))?;

    loop {
        tokio::select! {
            status = child.wait() => {
                match status {
                    Ok(s) if s.success() => {
                        println!("[DOWNLOAD] curl finished successfully");
                        break;
                    }
                    Ok(s) => return Err(format!("curl завершился с ошибкой: {}", s)),
                    Err(e) => return Err(format!("Ошибка ожидания curl: {}", e)),
                }
            }
            _ = sleep(Duration::from_millis(300)) => {
                if let Ok(meta) = std::fs::metadata(dest_path) {
                    let downloaded = meta.len();
                    let file_percent = if expected_size > 0 {
                        (downloaded as f64 / expected_size as f64).min(1.0)
                    } else {
                        0.0
                    };
                    let overall_percent = ((progress_offset + file_percent * progress_scale) * 100.0) as u32;
                    let _ = app_handle.emit("extension-progress", serde_json::json!({
                        "ext_type": ext_type,
                        "percent": overall_percent.clamp(0, 100),
                        "downloaded": downloaded,
                        "total": expected_size
                    }));
                }
            }
        }
    }

    let overall_percent = ((progress_offset + progress_scale) * 100.0) as u32;
    let _ = app_handle.emit("extension-progress", serde_json::json!({
        "ext_type": ext_type,
        "percent": overall_percent.clamp(0, 100),
        "downloaded": expected_size,
        "total": expected_size
    }));

    Ok(())
}

#[tauri::command]
async fn install_extension(app_handle: tauri::AppHandle, ext_type: String, model_id: String) -> Result<(), String> {
    use tauri::Emitter;

    let app_data_dir = app_handle
        .path()
        .app_data_dir()
        .map_err(|e| e.to_string())?;
    let ext_dir = app_data_dir.join("extensions").join(&ext_type);
    std::fs::create_dir_all(&ext_dir).map_err(|e| e.to_string())?;

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(300))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());

    if ext_type == "stt" {
        let whisper_exe = ext_dir.join("whisper-cli.exe");
        let ffmpeg_exe = ext_dir.join("ffmpeg.exe");

        if !whisper_exe.exists() {
            // Шаг 1: Скачиваем whisper-bin-x64.zip (3.5 MB) -> Прогресс 0% - 15%
            let zip_url = "https://github.com/ggml-org/whisper.cpp/releases/download/v1.9.1/whisper-bin-x64.zip";
            let temp_zip_path = ext_dir.join("temp.zip");
            download_file_with_progress(&app_handle, &client, zip_url, &temp_zip_path, "stt", 0.0, 0.15).await?;

            // Рапасковка ZIP-архива -> Прогресс 15% - 20%
            let _ = app_handle.emit("extension-progress", serde_json::json!({
                "ext_type": "stt",
                "percent": 15,
                "downloaded": 0,
                "total": 100
            }));

            let zip_file = std::fs::File::open(&temp_zip_path).map_err(|e| e.to_string())?;
            let mut archive = zip::ZipArchive::new(zip_file).map_err(|e| e.to_string())?;
            for i in 0..archive.len() {
                let mut file = archive.by_index(i).map_err(|e| e.to_string())?;
                let outpath = match file.enclosed_name() {
                    Some(path) => {
                        if let Some(file_name) = path.file_name() {
                            ext_dir.join(file_name)
                        } else {
                            continue;
                        }
                    }
                    None => continue,
                };
                if file.name().ends_with('/') {
                    std::fs::create_dir_all(&outpath).map_err(|e| e.to_string())?;
                } else {
                    let mut outfile = std::fs::File::create(&outpath).map_err(|e| e.to_string())?;
                    std::io::copy(&mut file, &mut outfile).map_err(|e| e.to_string())?;
                }
            }
            let _ = std::fs::remove_file(temp_zip_path);
        } else {
            let _ = app_handle.emit("extension-progress", serde_json::json!({
                "ext_type": "stt",
                "percent": 20,
                "downloaded": 0,
                "total": 100
            }));
        }

        if !ffmpeg_exe.exists() {
            // Шаг 2: Скачиваем ffmpeg.exe (50 MB) -> Прогресс 20% - 50%
            let ffmpeg_url = "https://huggingface.co/lj1995/VoiceConversionWebUI/resolve/main/ffmpeg.exe";
            let ffmpeg_path = ext_dir.join("ffmpeg.exe");
            download_file_with_progress(&app_handle, &client, ffmpeg_url, &ffmpeg_path, "stt", 0.20, 0.30).await?;
        } else {
            let _ = app_handle.emit("extension-progress", serde_json::json!({
                "ext_type": "stt",
                "percent": 50,
                "downloaded": 0,
                "total": 100
            }));
        }

        // Шаг 3: Скачиваем выбранную модель Whisper -> Прогресс 50% - 100%
        let model_url = format!("https://huggingface.co/ggerganov/whisper.cpp/resolve/main/{}", model_id);
        let model_path = ext_dir.join(&model_id);
        if !model_path.exists() {
            download_file_with_progress(&app_handle, &client, &model_url, &model_path, "stt", 0.50, 0.50).await?;
        } else {
            let _ = app_handle.emit("extension-progress", serde_json::json!({
                "ext_type": "stt",
                "percent": 100,
                "downloaded": 0,
                "total": 100
            }));
        }

        // Сохраняем в конфигурацию
        if let Ok(mut config) = load_config_internal(&app_handle) {
            config.stt_local_model = model_id;
            if let Ok(config_dir) = app_handle.path().app_config_dir() {
                let _ = std::fs::write(config_dir.join("config.json"), serde_json::to_string_pretty(&config).unwrap_or_default());
            }
        }

    } else if ext_type == "tts" {
        let piper_exe = ext_dir.join("piper.exe");
        let espeak_data_dir = ext_dir.join("espeak-ng-data");

        println!("[TTS INSTALL] piper_exe exists: {}, espeak_data_dir exists: {}", piper_exe.exists(), espeak_data_dir.exists());

        if !piper_exe.exists() || !espeak_data_dir.exists() {
            // Шаг 1: Скачиваем piper_windows_amd64.zip (15 MB) -> Прогресс 0% - 40%
            let zip_url = "https://github.com/rhasspy/piper/releases/download/2023.11.14-2/piper_windows_amd64.zip";
            let temp_zip_path = ext_dir.join("temp.zip");
            println!("[TTS INSTALL] Starting download of piper zip from: {}", zip_url);
            let dl_res = download_file_with_progress(&app_handle, &client, zip_url, &temp_zip_path, "tts", 0.0, 0.4).await;
            println!("[TTS INSTALL] Download piper zip result: {:?}", dl_res);
            dl_res?;

            // Распаковка ZIP-архива -> Прогресс 40% - 50%
            let _ = app_handle.emit("extension-progress", serde_json::json!({
                "ext_type": "tts",
                "percent": 40,
                "downloaded": 0,
                "total": 100
            }));

            let zip_file = std::fs::File::open(&temp_zip_path).map_err(|e| e.to_string())?;
            let mut archive = zip::ZipArchive::new(zip_file).map_err(|e| e.to_string())?;
            for i in 0..archive.len() {
                let mut file = archive.by_index(i).map_err(|e| e.to_string())?;
                let filepath = file.name();
                let clean_path = if filepath.starts_with("piper/") {
                    &filepath[6..]
                } else {
                    filepath
                };
                if clean_path.is_empty() {
                    continue;
                }
                let outpath = ext_dir.join(clean_path);
                
                if filepath.ends_with('/') {
                    std::fs::create_dir_all(&outpath).map_err(|e| e.to_string())?;
                } else {
                    if let Some(p) = outpath.parent() {
                        if !p.exists() {
                            std::fs::create_dir_all(p).map_err(|e| e.to_string())?;
                        }
                    }
                    let mut outfile = std::fs::File::create(&outpath).map_err(|e| e.to_string())?;
                    std::io::copy(&mut file, &mut outfile).map_err(|e| e.to_string())?;
                }
            }
            let _ = std::fs::remove_file(temp_zip_path);
        } else {
            let _ = app_handle.emit("extension-progress", serde_json::json!({
                "ext_type": "tts",
                "percent": 50,
                "downloaded": 0,
                "total": 100
            }));
        }

        // Шаг 2: Скачиваем выбранный ONNX голос -> Прогресс 50% - 90%
        let speaker = if model_id.contains("dmitri") { "dmitri" } else { "irina" };
        let voice_url = format!("https://huggingface.co/rhasspy/piper-voices/resolve/v1.0.0/ru/ru_RU/{}/medium/{}", speaker, model_id);
        let voice_path = ext_dir.join(&model_id);
        let config_path = ext_dir.join(format!("{}.json", model_id));

        println!("[TTS INSTALL] voice_path exists: {} ({:?})", voice_path.exists(), voice_path);
        println!("[TTS INSTALL] config_path exists: {} ({:?})", config_path.exists(), config_path);

        if !voice_path.exists() {
            println!("[TTS INSTALL] Downloading voice from: {}", voice_url);
            let dl_res = download_file_with_progress(&app_handle, &client, &voice_url, &voice_path, "tts", 0.50, 0.40).await;
            println!("[TTS INSTALL] Download voice result: {:?}", dl_res);
            dl_res?;
        }
        if !config_path.exists() {
            let config_url = format!("{}.json", voice_url);
            println!("[TTS INSTALL] Downloading config from: {}", config_url);
            let dl_res = download_file_with_progress(&app_handle, &client, &config_url, &config_path, "tts", 0.90, 0.10).await;
            println!("[TTS INSTALL] Download config result: {:?}", dl_res);
            dl_res?;
        }

        let _ = app_handle.emit("extension-progress", serde_json::json!({
            "ext_type": "tts",
            "percent": 100,
            "downloaded": 0,
            "total": 100
        }));

        // Сохраняем в конфигурацию
        if let Ok(mut config) = load_config_internal(&app_handle) {
            config.tts_local_voice = model_id;
            if let Ok(config_dir) = app_handle.path().app_config_dir() {
                let _ = std::fs::write(config_dir.join("config.json"), serde_json::to_string_pretty(&config).unwrap_or_default());
            }
        }
    } else {
        return Err("Неизвестный тип расширения".to_string());
    }

    Ok(())
}

#[tauri::command]
async fn uninstall_model(app_handle: tauri::AppHandle, ext_type: String, model_id: String) -> Result<(), String> {
    let app_data_dir = app_handle
        .path()
        .app_data_dir()
        .map_err(|e| e.to_string())?;
    let ext_dir = app_data_dir.join("extensions").join(&ext_type);

    let model_path = ext_dir.join(&model_id);
    if model_path.exists() {
        let _ = std::fs::remove_file(&model_path);
    }

    if ext_type == "tts" {
        let config_path = ext_dir.join(format!("{}.json", model_id));
        if config_path.exists() {
            let _ = std::fs::remove_file(&config_path);
        }
    }

    // Проверяем, остались ли еще файлы моделей
    let mut has_other_models = false;
    if let Ok(entries) = std::fs::read_dir(&ext_dir) {
        for entry in entries.filter_map(|e| e.ok()) {
            let path = entry.path();
            if path.is_file() {
                if let Some(ext) = path.extension() {
                    if (ext_type == "tts" && ext == "onnx") || (ext_type == "stt" && ext == "bin") {
                        has_other_models = true;
                        break;
                    }
                }
            }
        }
    }

    if !has_other_models {
        let _ = std::fs::remove_dir_all(&ext_dir);
    }

    Ok(())
}

#[tauri::command]
async fn uninstall_extension(app_handle: tauri::AppHandle, ext_type: String) -> Result<(), String> {
    let app_data_dir = app_handle
        .path()
        .app_data_dir()
        .map_err(|e| e.to_string())?;

    let ext_dir = app_data_dir.join("extensions").join(&ext_type);
    if ext_dir.exists() {
        std::fs::remove_dir_all(&ext_dir).map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[tauri::command]
fn open_external_url(url: String) -> Result<(), String> {
    let trimmed = url.trim();
    if !trimmed.starts_with("https://") && !trimmed.starts_with("http://") {
        return Err("Разрешены только http/https ссылки".to_string());
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        std::process::Command::new("rundll32")
            .args(["url.dll,FileProtocolHandler", trimmed])
            .creation_flags(0x08000000)
            .spawn()
            .map_err(|e| format!("Не удалось открыть браузер: {}", e))?;
    }
    #[cfg(not(target_os = "windows"))]
    {
        std::process::Command::new("xdg-open")
            .arg(trimmed)
            .spawn()
            .map_err(|e| format!("Не удалось открыть браузер: {}", e))?;
    }
    Ok(())
}

#[tauri::command]
async fn fetch_github_repo_info() -> Result<serde_json::Value, String> {
    const REPO_URL: &str = "https://github.com/WiseYaroslav28/sinc-pro-voice-widget";
    if let Ok(guard) = CACHED_GITHUB_STARS.lock() {
        if let Some((fetched_at, stars)) = *guard {
            if fetched_at.elapsed() < std::time::Duration::from_secs(1800) {
                return Ok(serde_json::json!({ "stars": stars, "url": REPO_URL }));
            }
        }
    }

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(6))
        .build()
        .map_err(|e| e.to_string())?;
    let resp = client
        .get("https://api.github.com/repos/WiseYaroslav28/sinc-pro-voice-widget")
        .header("User-Agent", "SincPro-Desktop")
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|e| format!("GitHub API request failed: {}", e))?;

    if !resp.status().is_success() {
        return Err(format!("GitHub API returned status {}", resp.status()));
    }

    let json: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| format!("GitHub API parse failed: {}", e))?;
    let stars = json
        .get("stargazers_count")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);

    if let Ok(mut guard) = CACHED_GITHUB_STARS.lock() {
        *guard = Some((Instant::now(), stars));
    }

    Ok(serde_json::json!({ "stars": stars, "url": REPO_URL }))
}

#[tauri::command]
fn get_update_popup_data() -> Option<serde_json::Value> {
    LATEST_UPDATE_POPUP_DATA
        .lock()
        .ok()
        .and_then(|g| g.clone())
}

#[tauri::command]
fn show_update_popup(app_handle: tauri::AppHandle, payload: serde_json::Value) -> Result<(), String> {
    if let Ok(mut guard) = LATEST_UPDATE_POPUP_DATA.lock() {
        *guard = Some(payload.clone());
    }

    let win = app_handle
        .get_webview_window("update-popup")
        .ok_or_else(|| "Окно update-popup не найдено".to_string())?;

    let _ = win.emit("update-popup-data", payload);

    #[cfg(target_os = "windows")]
    {
        ensure_webview_window_borderless(&win);
        let mon = get_cursor_monitor().unwrap_or(CursorMonitorInfo {
            work_left: 0,
            work_top: 0,
            work_right: 1920,
            work_bottom: 1040,
            scale_factor: 1.0,
        });
        let sf = if mon.scale_factor > 0.5 {
            mon.scale_factor
        } else {
            1.0
        };
        let width_phys = (380.0 * sf).round() as i32;
        let height_phys = (276.0 * sf).round() as i32;
        let margin_phys = (18.0 * sf).round() as i32;
        let x = mon.work_right - width_phys - margin_phys;
        let y = mon.work_bottom - height_phys - margin_phys;

        let win_clone = win.clone();
        let _ = win.run_on_main_thread(move || {
            use raw_window_handle::{HasWindowHandle, RawWindowHandle};
            use winapi::um::winuser::{
                SetWindowPos, ShowWindow, HWND_TOPMOST, SWP_NOACTIVATE, SWP_SHOWWINDOW,
                SW_SHOWNOACTIVATE,
            };
            if let Ok(handle) = win_clone.window_handle() {
                if let RawWindowHandle::Win32(win_handle) = handle.as_raw() {
                    let hwnd = win_handle.hwnd.get() as winapi::shared::windef::HWND;
                    unsafe {
                        SetWindowPos(
                            hwnd,
                            HWND_TOPMOST,
                            x,
                            y,
                            width_phys,
                            height_phys,
                            SWP_NOACTIVATE | SWP_SHOWWINDOW,
                        );
                        ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                    }
                }
            }
        });
    }

    #[cfg(not(target_os = "windows"))]
    {
        let _ = win.show();
    }

    Ok(())
}

#[tauri::command]
fn hide_update_popup(app_handle: tauri::AppHandle) {
    if let Some(win) = app_handle.get_webview_window("update-popup") {
        let _ = win.hide();
    }
}

#[tauri::command]
fn open_main_from_update_popup(app_handle: tauri::AppHandle) {
    if let Some(win) = app_handle.get_webview_window("update-popup") {
        let _ = win.hide();
    }
    show_and_focus_main_window(&app_handle);
    if let Some(main_win) = app_handle.get_webview_window("main") {
        let _ = main_win.emit("open-update-modal", ());
    }
}

#[tauri::command]
async fn fetch_gemini_models(api_key: String) -> Result<serde_json::Value, String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|e| e.to_string())?;

    let url = format!(
        "https://generativelanguage.googleapis.com/v1beta/models?key={}&pageSize=100",
        api_key.trim()
    );

    let resp = client.get(&url)
        .send()
        .await
        .map_err(|e| format!("Сетевая ошибка при запросе моделей: {}", e))?;

    if !resp.status().is_success() {
        let status = resp.status();
        let err_body = resp.text().await.unwrap_or_default();
        return Err(format!("Google AI вернул ошибку {}: {}", status, err_body));
    }

    let mut data: serde_json::Value = resp.json()
        .await
        .map_err(|e| format!("Ошибка парсинга JSON: {}", e))?;

    if let Some(models_arr) = data.get_mut("models").and_then(|v| v.as_array_mut()) {
        models_arr.retain(|m| {
            let name = m.get("name").and_then(|n| n.as_str()).unwrap_or("");
            let id = name.strip_prefix("models/").unwrap_or(name);
            let methods = m.get("supportedGenerationMethods").and_then(|arr| arr.as_array());
            let has_generate = methods
                .map(|arr| arr.iter().any(|x| x.as_str() == Some("generateContent")))
                .unwrap_or(false);
            has_generate && is_valid_multimodal_gemini_model(id)
        });
    }

    Ok(data)
}


fn load_history_internal(app_handle: &tauri::AppHandle) -> Result<Vec<HistoryEntry>, String> {
    let config_dir = app_handle
        .path()
        .app_config_dir()
        .map_err(|e| e.to_string())?;
    let history_path = config_dir.join("history.json");
    if !history_path.exists() {
        return Ok(Vec::new());
    }
    let json_str = std::fs::read_to_string(history_path).map_err(|e| e.to_string())?;
    let history: Vec<HistoryEntry> = serde_json::from_str(&json_str).map_err(|e| e.to_string())?;
    Ok(history)
}

fn save_history_internal(
    app_handle: &tauri::AppHandle,
    history: &Vec<HistoryEntry>,
) -> Result<(), String> {
    let config_dir = app_handle
        .path()
        .app_config_dir()
        .map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&config_dir).map_err(|e| e.to_string())?;
    let history_path = config_dir.join("history.json");
    let json_str = serde_json::to_string_pretty(history).map_err(|e| e.to_string())?;
    std::fs::write(history_path, json_str).map_err(|e| e.to_string())?;
    Ok(())
}

fn save_to_history_internal(
    app_handle: &tauri::AppHandle,
    entry: HistoryEntry,
) -> Result<(), String> {
    let mut history = load_history_internal(app_handle)?;
    history.insert(0, entry);
    if history.len() > 50 {
        history.truncate(50);
    }
    save_history_internal(app_handle, &history)
}

#[tauri::command]
async fn load_history(app_handle: tauri::AppHandle) -> Result<Vec<HistoryEntry>, String> {
    load_history_internal(&app_handle)
}

#[tauri::command]
async fn delete_history_entry(
    app_handle: tauri::AppHandle,
    id: String,
) -> Result<Vec<HistoryEntry>, String> {
    let mut history = load_history_internal(&app_handle)?;
    if let Some(entry) = history.iter().find(|e| e.id == id) {
        let path = std::path::Path::new(&entry.audio_path);
        if path.exists() {
            let _ = std::fs::remove_file(path);
        }
    }
    history.retain(|e| e.id != id);
    save_history_internal(&app_handle, &history)?;
    let _ = app_handle.emit("history-updated", ());
    Ok(history)
}

#[tauri::command]
async fn open_audio_folder(app_handle: tauri::AppHandle, path: String) -> Result<(), String> {
    let cleaned = path.trim().trim_matches('"').replace("\\\\", "\\").replace('/', "\\");
    if !cleaned.is_empty() {
        let p = std::path::Path::new(&cleaned);
        if p.exists() {
            let canonical = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
            let clean_str = canonical.to_string_lossy().trim_start_matches(r"\\?\").to_string();
            let mut cmd = std::process::Command::new("explorer.exe");
            #[cfg(target_os = "windows")]
            cmd.raw_arg(format!("/select,\"{}\"", clean_str));
            #[cfg(not(target_os = "windows"))]
            cmd.arg(format!("/select,{}", clean_str));
            cmd.spawn().map_err(|e| e.to_string())?;
            return Ok(());
        }
        if let Some(parent) = p.parent() {
            if parent.exists() {
                std::process::Command::new("explorer.exe")
                    .arg(parent)
                    .spawn()
                    .map_err(|e| e.to_string())?;
                return Ok(());
            }
        }
    }

    if let Ok(app_data_dir) = app_handle.path().app_data_dir() {
        let records_dir = app_data_dir.join("records");
        let _ = std::fs::create_dir_all(&records_dir);
        std::process::Command::new("explorer.exe")
            .arg(&records_dir)
            .spawn()
            .map_err(|e| e.to_string())?;
        return Ok(());
    }

    Err("Файл не существует".to_string())
}

#[tauri::command]
async fn get_audio_base64(path: String) -> Result<String, String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err("Путь к аудиофайлу пуст".to_string());
    }
    let p = std::path::Path::new(trimmed);
    if !p.exists() {
        return Err("Аудиофайл не существует на диске".to_string());
    }
    let bytes = std::fs::read(p).map_err(|e| format!("Ошибка чтения файла: {}", e))?;
    if bytes.len() < 64 {
        return Err("Аудиофайл пуст или поврежден".to_string());
    }
    let mime = if trimmed.to_lowercase().ends_with(".wav") {
        "audio/wav"
    } else if trimmed.to_lowercase().ends_with(".mp3") {
        "audio/mpeg"
    } else {
        "audio/webm"
    };
    Ok(format!("data:{};base64,{}", mime, STANDARD.encode(&bytes)))
}

fn get_preset_prompt_and_label(preset: &str) -> (&'static str, &'static str) {
    match preset {
        "tasks" => (
            "Прослушай запись и выдели все поручения, задачи, действия и сроки, которые упоминаются. Сделай структурированный список задач TODO на русском языке.",
            "Задачи"
        ),
        "transcript" => (
            "Возьми дословный текст из поля 'transcript' и очисти его от слов-паразитов (ну, э-э, значит, как бы, короче, вот, типа, эм и т.п.), повторов слов, заиканий и запинаний. При этом сохрани исходный порядок слов, весь смысл и структуру предложений. Выдай очищенный, грамотный текст без заголовков, пояснений и форматирования.",
            "Текст"
        ),
        "email" => (
            "На основе этой аудиозаписи составь структурированное деловое письмо (email) на русском языке.",
            "Письмо"
        ),
        _ => (
            "Transform the scattered speech into a clear structured concept. Rules: 1) Remove filler, repetitions, chaos. 2) Merge all fragments into one logical concept. 3) Keep ALL important details and nuances. 4) Structure logically: main idea first, then details. 5) NO preamble, no 'In this recording...', no 'The speech is about...'. 6) Start IMMEDIATELY with the essence. Format: one-line concept title, then bullet points (bullet) for key ideas and details. Answer in Russian.",
            "Суть"
        ),
    }
}

fn parse_retry_delay(body: &str) -> Option<Duration> {
    let val: serde_json::Value = serde_json::from_str(body).ok()?;
    let details = val.get("error")?.get("details")?.as_array()?;
    for detail in details {
        if let Some(delay_str) = detail.get("retryDelay").and_then(|v| v.as_str()) {
            if let Some(seconds_str) = delay_str.strip_suffix('s') {
                if let Ok(seconds) = seconds_str.parse::<f64>() {
                    return Some(Duration::from_secs_f64(seconds));
                }
            }
        }
    }
    None
}

fn is_stub_transcript(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed == "0" || trimmed == "null" || trimmed == "undefined" || trimmed == "{}" || trimmed == "[]" {
        return true;
    }
    let lower = trimmed.to_lowercase();
    lower.contains("предоставьте аудиозапись")
        || lower.contains("входные данные отсутствуют")
        || lower.contains("отсутствует аудиозапись")
        || lower.contains("аудиозапись не предоставлена")
        || lower.contains("пожалуйста, предоставьте аудио")
        || lower.contains("не могу распознать аудио")
        || lower.contains("аудиозапись отсутствует")
        || lower.contains("здесь будет дословная транскрипция")
        || lower.contains("очищенная от слов-паразитов")
        || lower.contains("сохранением всех мыслей")
        || lower.contains("на записи тишина")
        || lower.contains("в аудиозаписи нет речи")
        || lower.contains("речь отсутствует")
        || lower.contains("не удалось распознать речь")
        || lower.contains("аудио не содержит речи")
        || lower.contains("тишина на записи")
        || lower.contains("предоставьте текст")
        || lower.contains("пожалуйста, укажите текст")
}

static RECORDING_FILE: std::sync::LazyLock<Mutex<Option<String>>> =
    std::sync::LazyLock::new(|| Mutex::new(None));

#[tauri::command]
async fn start_recording_session(app_handle: tauri::AppHandle) -> Result<(), String> {
    CANCEL_REQUEST.store(false, std::sync::atomic::Ordering::SeqCst);

    #[cfg(target_os = "windows")]
    capture_recording_start_target_if_needed();

    let app_data_dir = app_handle
        .path()
        .app_data_dir()
        .map_err(|e| e.to_string())?;
    let temp_dir = app_data_dir.join("temp");
    std::fs::create_dir_all(&temp_dir).map_err(|e| e.to_string())?;
    let temp_file = temp_dir.join("current_recording.webm");

    if temp_file.exists() {
        let _ = std::fs::remove_file(&temp_file);
    }

    *RECORDING_FILE.lock().unwrap() = Some(temp_file.to_string_lossy().to_string());

    Ok(())
}

#[tauri::command]
fn append_audio_chunk(bytes: Vec<u8>) -> Result<(), String> {
    let lock = RECORDING_FILE.lock().unwrap();
    if let Some(path) = lock.as_ref() {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|e| e.to_string())?;
        file.write_all(&bytes).map_err(|e| e.to_string())?;
    }
    Ok(())
}

async fn run_local_stt(app_handle: &tauri::AppHandle, audio_path: &str) -> Result<String, String> {
    let app_data_dir = app_handle
        .path()
        .app_data_dir()
        .map_err(|e| e.to_string())?;
    let ext_dir = app_data_dir.join("extensions").join("stt");

    let whisper_exe = ext_dir.join("whisper-cli.exe");
    let config = load_config_internal(app_handle).unwrap_or_else(|_| AppConfig::default());

    let model_file = if config.stt_local_model.is_empty() {
        "ggml-base.bin".to_string()
    } else {
        config.stt_local_model.clone()
    };
    let model_path = ext_dir.join(&model_file);
    let ffmpeg_exe = ext_dir.join("ffmpeg.exe");

    if !whisper_exe.exists() || !model_path.exists() || !ffmpeg_exe.exists() {
        return Err("Локальный модуль STT или его компоненты не найдены. Пожалуйста, выполните установку повторно.".to_string());
    }

    // Создаем временный WAV-файл для конвертации
    let temp_wav_path = ext_dir.join("temp_input_16k.wav");

    // Конвертируем с помощью ffmpeg в 16kHz mono PCM 16bit WAV
    let mut ffmpeg_cmd = tokio::process::Command::new(&ffmpeg_exe);
    #[cfg(target_os = "windows")]
    ffmpeg_cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    let ffmpeg_output = ffmpeg_cmd
        .arg("-y")
        .arg("-i")
        .arg(audio_path)
        .arg("-ar")
        .arg("16000")
        .arg("-ac")
        .arg("1")
        .arg("-c:a")
        .arg("pcm_s16le")
        .arg(&temp_wav_path)
        .output()
        .await
        .map_err(|e| format!("Не удалось запустить конвертацию звука: {}", e))?;

    if !ffmpeg_output.status.success() {
        let err_msg = String::from_utf8_lossy(&ffmpeg_output.stderr).to_string();
        return Err(format!("Ошибка конвертации звука через ffmpeg: {}", err_msg));
    }

    // Запускаем whisper-cli
    let mut whisper_cmd = tokio::process::Command::new(&whisper_exe);
    #[cfg(target_os = "windows")]
    whisper_cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    let output = whisper_cmd
        .arg("-m")
        .arg(&model_path)
        .arg("-f")
        .arg(&temp_wav_path)
        .arg("--no-timestamps")
        .arg("--language")
        .arg("ru")
        .output()
        .await
        .map_err(|e| format!("Не удалось запустить whisper-cli: {}", e))?;

    // Чистим за собой временный wav-файл
    let _ = std::fs::remove_file(&temp_wav_path);

    if !output.status.success() {
        let err_msg = String::from_utf8_lossy(&output.stderr).to_string();
        return Err(format!("Ошибка распознавания (код {}): {}", output.status.code().unwrap_or(-1), err_msg));
    }

    let result_text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if result_text.is_empty() {
        return Err("Локальный STT вернул пустой текст".to_string());
    }

    Ok(result_text)
}

async fn run_local_llm_fallback(
    config: &AppConfig,
    prompt: &str,
) -> Result<(String, String), String> {
    // 1. Пытаемся вызвать локальные серверы из конфига
    for server in &config.ai_servers {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        match call_local_llm(&client, server, prompt).await {
            Ok(res) => {
                let used_model = format!("{} ({}) (Offline Fallback)", server.name, server.model);
                return Ok((res, used_model));
            }
            Err(e) => {
                log_tts_error("Local AI server fallback error", &format!("Server: {}, Error: {}", server.name, e));
            }
        }
    }

    // 2. Если ничего не сработало, пробуем стандартный Ollama по списку моделей
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|e| e.to_string())?;

    let models = vec!["gemma2:9b", "gemma2", "llama3", "qwen2.5", "mistral"];
    let mut last_err = String::new();

    for model in models {
        let payload = serde_json::json!({
            "model": model,
            "prompt": prompt,
            "stream": false
        });

        match client.post("http://localhost:11434/api/generate")
            .json(&payload)
            .send()
            .await 
        {
            Ok(res) => {
                let status = res.status();
                if status.is_success() {
                    if let Ok(json_res) = res.json::<serde_json::Value>().await {
                        if let Some(response_text) = json_res.get("response").and_then(|v| v.as_str()) {
                            let used_model = format!("Ollama Local ({}) (Offline Fallback)", model);
                            return Ok((response_text.trim().to_string(), used_model));
                        }
                    }
                }
                last_err = format!("Ollama returned status {}", status);
            }
            Err(e) => {
                last_err = e.to_string();
            }
        }
    }

    Err(format!("Не удалось выполнить обработку через локальный ИИ. Убедитесь, что Ollama или ваш локальный сервер запущены. Детали: {}", last_err))
}

async fn run_local_llm_postprocess(transcript: &str, user_preset_prompt: &str) -> Result<String, String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|e| e.to_string())?;

    let combined_prompt = format!(
        "Выполни постобработку текста по правилу: \"{}\". \
         Верни только итоговый обработанный текст, без комментариев и без кавычек.\n\n\
         Текст для обработки:\n{}",
        user_preset_prompt, transcript
    );

    // Пробуем несколько возможных имен моделей в Ollama
    let models = vec!["gemma2:9b", "gemma2", "llama3", "qwen2.5", "mistral"];
    let mut last_err = String::new();

    for model in models {
        let payload = serde_json::json!({
            "model": model,
            "prompt": combined_prompt,
            "stream": false
        });

        match client.post("http://localhost:11434/api/generate")
            .json(&payload)
            .send()
            .await 
        {
            Ok(res) => {
                let status = res.status();
                if status.is_success() {
                    if let Ok(json_res) = res.json::<serde_json::Value>().await {
                        if let Some(response_text) = json_res.get("response").and_then(|v| v.as_str()) {
                            return Ok(response_text.trim().to_string());
                        }
                    }
                }
                last_err = format!("Ollama returned status {}", status);
            }
            Err(e) => {
                last_err = e.to_string();
            }
        }
    }

    Err(format!("Не удалось обработать текст через локальную LLM (Ollama). Убедитесь, что Ollama запущена и модель установлена. Детали: {}", last_err))
}

async fn run_rest_text_postprocess(
    api_key: &str,
    primary_model: &str,
    source_text: &str,
    preset: &str,
    user_preset_prompt: &str,
) -> Result<(String, String), String> {
    let text_prompt = format!(
        "Выполни задание строго по тексту пользователя. Верни ТОЛЬКО готовый результат — без вводных фраз, пояснений и блоков ```.\n\nЗадание: {}\n\nТекст:\n{}",
        user_preset_prompt, source_text
    );

    let contents = serde_json::json!([{
        "parts": [
            {"text": text_prompt}
        ]
    }]);

    let client = build_gemini_http_client(std::time::Duration::from_secs(60));
    let fallback_models = build_audio_capable_models(primary_model);
    let mut last_err = String::new();

    for model in &fallback_models {
        if CANCEL_REQUEST.load(std::sync::atomic::Ordering::SeqCst) {
            return Err("Запрос отменен пользователем".to_string());
        }
        if is_model_locked(model) {
            last_err = format!("Модель {} временно заблокирована из-за квоты", model);
            continue;
        }
        let url = format!(
            "https://generativelanguage.googleapis.com/v1beta/models/{}:generateContent?key={}",
            model, api_key
        );
        match send_gemini_generate_content(&client, &url, &contents, model, preset, 0.2, false).await
        {
            Err(e) => {
                if CANCEL_REQUEST.load(std::sync::atomic::Ordering::SeqCst) {
                    return Err("Запрос отменен пользователем".to_string());
                }
                last_err = e;
                continue;
            }
            Ok(Err((status_code, err_text))) => {
                last_err = record_and_format_rest_error(model, status_code, &err_text);
                continue;
            }
            Ok(Ok(body)) => {
                if let Some(raw_text) = extract_gemini_response_text(&body) {
                    record_model_success(model);
                    let cleaned = raw_text.trim().to_string();
                    return Ok((cleaned, format!("Gemini Cloud ({})", model)));
                }
            }
        }
    }

    if CANCEL_REQUEST.load(std::sync::atomic::Ordering::SeqCst) {
        Err("Запрос отменен пользователем".to_string())
    } else if last_err.is_empty() {
        Err("Не удалось выполнить REST-постобработку".to_string())
    } else {
        Err(last_err)
    }
}

fn extract_gemini_response_text(body: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    let parts = v
        .get("candidates")?
        .as_array()?
        .first()?
        .get("content")?
        .get("parts")?
        .as_array()?;
    let mut out = String::new();
    let mut has_text_part = false;
    for p in parts {
        if p.get("thought").and_then(|b| b.as_bool()).unwrap_or(false) {
            continue;
        }
        if let Some(t) = p.get("text").and_then(|x| x.as_str()) {
            has_text_part = true;
            out.push_str(t);
        }
    }
    if has_text_part {
        Some(out)
    } else {
        None
    }
}

fn record_and_format_rest_error(model: &str, status: u16, err_text: &str) -> String {
    if status == 429 {
        let delay = record_model_failure(model, 429, err_text);
        let msg = format!("Модель {} заблокирована (429) на {:?}", model, delay);
        log_tts_error("Gemini rate limit 429", &msg);
        return msg;
    }
    if status == 503 {
        let msg = format!("Сервис недоступен (503) для {}", model);
        log_tts_error("Gemini service unavailable 503", &msg);
        return msg;
    }
    let msg = format!("Ошибка {} ({}): {}", status, model, err_text);
    log_tts_error("Gemini API error status", &msg);
    if status == 404
        || status == 400
        || err_text.contains("RESOURCE_EXHAUSTED")
        || err_text.contains("quota")
    {
        record_model_failure(model, status, err_text);
    }
    msg
}

#[tauri::command]
async fn save_audio(
    app_handle: tauri::AppHandle,
    duration_secs: u32,
    preset: String,
    custom_prompt: Option<String>,
    is_cancelled: Option<bool>,
    hard_delete: Option<bool>,
) -> Result<HistoryEntry, String> {
    CANCEL_REQUEST.store(false, std::sync::atomic::Ordering::SeqCst);
    let temp_file_path = {
        let mut lock = RECORDING_FILE.lock().unwrap();
        lock.clone()
    };

    if hard_delete.unwrap_or(false) {
        if let Some(path) = temp_file_path {
            let _ = std::fs::remove_file(&path);
        }
        return Ok(HistoryEntry {
            id: String::new(),
            timestamp: String::new(),
            duration_secs: 0,
            raw_transcript: String::new(),
            transcript: String::new(),
            preset: "hard_delete".to_string(),
            preset_label: String::new(),
            ai_results: vec![],
            audio_path: String::new(),
            stt_model: String::new(),
            llm_model: String::new(),
        });
    }

    let bytes = if let Some(path) = temp_file_path {
        std::fs::read(&path).unwrap_or_default()
    } else {
        Vec::new()
    };

    if bytes.len() < 100 {
        return Err("Запись отменена: аудиофайл пуст или слишком мал (нет звука)".to_string());
    }

    let app_data_dir = app_handle
        .path()
        .app_data_dir()
        .map_err(|e| e.to_string())?;
    let records_dir = app_data_dir.join("records");
    std::fs::create_dir_all(&records_dir).map_err(|e| e.to_string())?;

    let now_millis = Local::now().timestamp_millis();
    let id = format!("rec_{}", now_millis);
    let file_name = format!("{}.webm", id);
    let file_path = records_dir.join(&file_name);
    std::fs::write(&file_path, &bytes).map_err(|e| e.to_string())?;

    let timestamp = Local::now().format("%d.%m.%Y • %H:%M").to_string();
    let mut used_stt_model = String::new();
    let mut used_llm_model = String::new();

    // Если запись отменена пользователем — сохраняем в историю без Gemini (для Escape отмен)
    if is_cancelled.unwrap_or(false) {
        let entry = HistoryEntry {
            id: id.clone(),
            timestamp,
            duration_secs,
            raw_transcript: "[Запись отменена пользователем]".to_string(),
            transcript: String::new(),
            preset: "cancelled".to_string(),
            preset_label: "Отменено".to_string(),
            ai_results: vec![],
            audio_path: file_path.to_string_lossy().to_string(),
            stt_model: used_stt_model.clone(),
            llm_model: used_llm_model.clone(),
        };
        save_to_history_internal(&app_handle, entry.clone())?;
        let _ = app_handle.emit("history-updated", entry.clone());
        return Ok(entry);
    }

    // Проверяем наличие API-ключа
    let config = load_config_internal(&app_handle)?;
    if config.api_key.trim().is_empty() {
        let ts_clone = timestamp.clone();
        let entry = HistoryEntry {
            id: id.clone(),
            timestamp,
            duration_secs,
            raw_transcript: "[Ошибка: API-ключ Gemini не настроен]".to_string(),
            transcript: String::new(),
            preset: "error".to_string(),
            preset_label: "Ошибка API".to_string(),
            ai_results: vec![AiResult {
                preset: "error".to_string(),
                preset_label: "Ошибка API".to_string(),
                text: "Укажите API-ключ в Настройках и переотправьте запись.".to_string(),
                timestamp: ts_clone,
            }],
            audio_path: file_path.to_string_lossy().to_string(),
            stt_model: used_stt_model.clone(),
            llm_model: used_llm_model.clone(),
        };
        save_to_history_internal(&app_handle, entry.clone())?;
        let _ = app_handle.emit("history-updated", entry.clone());
        return Ok(entry);
    }

    let base64_audio = STANDARD.encode(&bytes);

    // Определяем пользовательский пресет
    let (user_preset_prompt, preset_label_str) = if let Some(ref cp) = custom_prompt {
        if !cp.trim().is_empty() {
            // Берём первые 60 символов промпта как заголовок
            let short = if cp.len() > 60 {
                format!("{}...", &cp[..60])
            } else {
                cp.clone()
            };
            (cp.clone(), format!("Свой: {}", short))
        } else {
            let (p, l) = get_preset_prompt_and_label(&preset);
            (p.to_string(), l.to_string())
        }
    } else {
        let (p, l) = get_preset_prompt_and_label(&preset);
        (p.to_string(), l.to_string())
    };

    used_stt_model = if config.stt_engine == "local" {
        format!("Whisper Local ({})", config.stt_local_model)
    } else {
        "Gemini Cloud (Audio)".to_string()
    };

    let audio_timeout = compute_gemini_audio_timeout(duration_secs);

    if preset == "none" {
        let (raw_transcript, is_error) = if config.stt_engine == "local" {
            match run_local_stt(&app_handle, &file_path.to_string_lossy()).await {
                Ok(t) => (t, false),
                Err(e) => (format!("[Ошибка локального STT: {}]", e), true)
            }
        } else {
            if config.api_key.trim().is_empty() {
                ("[Ошибка: API-ключ Gemini не настроен]".to_string(), true)
            } else {
                let api_key = config.api_key.trim().to_string();
                let mut gemini_text: Option<String> = None;
                let mut sanitized_backup: Option<(String, String)> = None;
                let mut last_err = String::new();

                if !CANCEL_REQUEST.load(std::sync::atomic::Ordering::SeqCst) {
                    let combined_prompt = format!(
                        "Сделай точную дословную транскрипцию речи из этой аудиозаписи на русском языке. Запиши речь точно так, как она звучит, без комментариев и постобработки. {} ВАЖНО: если на записи тишина, только фоновый шум, вздохи или нет разборчивой человеческой речи — верни строго пустую строку (ничего не выдумывай).",
                        NO_TIMESTAMPS_AUDIO_RULE
                    );
                    let contents = serde_json::json!([{
                        "parts": [
                            {"inlineData": {"mimeType": "audio/webm", "data": base64_audio}},
                            {"text": combined_prompt}
                        ]
                    }]);

                    let fallback_models = build_audio_capable_models(&config.ai_model);
                    let client = build_gemini_http_client(audio_timeout);

                    for model in &fallback_models {
                        if CANCEL_REQUEST.load(std::sync::atomic::Ordering::SeqCst) {
                            last_err = "Запрос отменен пользователем".to_string();
                            break;
                        }
                        if is_model_locked(model) {
                            continue;
                        }

                        // Проверяем локальные лимиты RPM/RPD перед запросом
                        let (rpm, _rpd) = match check_and_record_rate_limit(model) {
                            Ok((rpm, rpd)) => (rpm, rpd),
                            Err(limit_err) => {
                                last_err = format!("Модель {} пропущена: {}", model, limit_err);
                                log_tts_error("Gemini local limit skipped", &last_err);
                                continue;
                            }
                        };

                        let url = format!(
                            "https://generativelanguage.googleapis.com/v1beta/models/{}:generateContent?key={}",
                            model, api_key
                        );
                        match send_gemini_generate_content(&client, &url, &contents, model, "none", 0.1, false).await {
                            Ok(Ok(body)) => {
                                if let Some(text) = extract_gemini_response_text(&body) {
                                    if !text.trim().is_empty() && is_stub_transcript(&text) {
                                        last_err = format!("Модель {} вернула заглушку: {}", model, text);
                                        continue;
                                    }
                                    if has_stt_timestamp_pollution(&text) {
                                        log_tts_error(
                                            "Gemini STT timestamp pollution",
                                            &format!("Model: {}, preset: none", model),
                                        );
                                        record_model_timecode_pollution(model);
                                        let cleaned = sanitize_stt_timestamps(&text);
                                        if !cleaned.is_empty() && sanitized_backup.is_none() {
                                            sanitized_backup = Some((
                                                cleaned,
                                                format!("Gemini Cloud ({}) (RPM: {})", model, rpm),
                                            ));
                                        }
                                        last_err = format!("Модель {} вернула таймкоды в тексте, пробуем следующую модель", model);
                                        continue;
                                    }
                                    let clean_text = sanitize_stt_timestamps(&text);
                                    record_model_success(model);
                                    gemini_text = Some(clean_text);
                                    used_stt_model = format!("Gemini Cloud ({}) (RPM: {})", model, rpm);
                                    break;
                                } else {
                                    last_err = format!("Пустой ответ от {}", model);
                                }
                            }
                            Ok(Err((status_code, err_text))) => {
                                last_err = record_and_format_rest_error(model, status_code, &err_text);
                                if status_code == 429
                                    || status_code == 404
                                    || status_code == 400
                                    || err_text.contains("RESOURCE_EXHAUSTED")
                                    || err_text.contains("quota")
                                {
                                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                                }
                            }
                            Err(e) => {
                                if CANCEL_REQUEST.load(std::sync::atomic::Ordering::SeqCst) {
                                    last_err = "Запрос отменен пользователем".to_string();
                                    break;
                                }
                                last_err = format!("Сетевая ошибка ({}): {}", model, e);
                                log_tts_error("Gemini STT network error", &last_err);
                            }
                        }
                    }
                    if gemini_text.is_none() {
                        if let Some((backup_text, backup_stt)) = sanitized_backup {
                            gemini_text = Some(backup_text);
                            used_stt_model = backup_stt;
                        }
                    }
                }

                match gemini_text {
                    Some(t) => (t, false),
                    None => {
                        if CANCEL_REQUEST.load(std::sync::atomic::Ordering::SeqCst)
                            || last_err == "Запрос отменен пользователем"
                        {
                            ("[Запрос отменен пользователем]".to_string(), true)
                        } else {
                            log_tts_error("Gemini failed entirely", &format!("Attempting local STT fallback. Gemini error: {}", last_err));
                            let friendly_err = clean_gemini_error(&last_err);
                            let _ = app_handle.emit("stt-fallback", format!("Сбой Gemini ({friendly_err}). Включен локальный Whisper."));
                            let _ = app_handle.emit(
                                "api-status-changed",
                                serde_json::json!({
                                    "status": "warning",
                                    "message": format!("Квота Gemini ({friendly_err}) — локальный Whisper")
                                }),
                            );
                            match run_local_stt(&app_handle, &file_path.to_string_lossy()).await {
                                Ok(t) => {
                                    used_stt_model = format!("Whisper Local ({}) (Offline Fallback)", config.stt_local_model);
                                    (t, false)
                                }
                                Err(local_err) => {
                                    let _ = app_handle.emit(
                                        "api-status-changed",
                                        serde_json::json!({
                                            "status": "error",
                                            "message": format!("Ошибка ИИ: {friendly_err}")
                                        }),
                                    );
                                    (format!("[Ошибка распознавания (облако и локально): {}; {}]", clean_gemini_error(&last_err), local_err), true)
                                }
                            }
                        }
                    }
                }
            }
        };

        if !is_error && (raw_transcript.trim().is_empty() || is_stub_transcript(&raw_transcript)) {
            let _ = std::fs::remove_file(&file_path);
            return Err("На записи не обнаружена разборчивая речь (тишина или фоновый шум)".to_string());
        }

        let entry = HistoryEntry {
            id: id.clone(),
            timestamp,
            duration_secs,
            raw_transcript: raw_transcript.clone(),
            transcript: if is_error { String::new() } else { raw_transcript.clone() },
            preset: if is_error { "error".to_string() } else { "transcript".to_string() },
            preset_label: if is_error { "Ошибка".to_string() } else { "Транскрипция".to_string() },
            ai_results: vec![],
            audio_path: file_path.to_string_lossy().to_string(),
            stt_model: used_stt_model,
            llm_model: "Нет (чистая транскрипция)".to_string(),
        };

        save_to_history_internal(&app_handle, entry.clone())?;
        let _ = app_handle.emit("history-updated", entry.clone());
        return Ok(entry);
    }

    // Если выбран локальный STT
    if config.stt_engine == "local" {
        let local_transcript = match run_local_stt(&app_handle, &file_path.to_string_lossy()).await {
            Ok(t) => t,
            Err(e) => {
                let ts_clone = timestamp.clone();
                let entry = HistoryEntry {
                    id: id.clone(),
                    timestamp,
                    duration_secs,
                    raw_transcript: format!("[Ошибка локального STT: {}]", e),
                    transcript: String::new(),
                    preset: preset.clone(),
                    preset_label: preset_label_str.clone(),
                    ai_results: vec![AiResult {
                        preset: preset.clone(),
                        preset_label: preset_label_str.clone(),
                        text: format!("Ошибка запуска локального ASR: {}. Убедитесь, что модуль установлен.", e),
                        timestamp: ts_clone,
                    }],
                    audio_path: file_path.to_string_lossy().to_string(),
                    stt_model: used_stt_model.clone(),
                    llm_model: used_llm_model.clone(),
                };
                let _ = save_to_history_internal(&app_handle, entry.clone());
                let _ = app_handle.emit("history-updated", entry.clone());
                return Ok(entry);
            }
        };

        if local_transcript.trim().is_empty() || is_stub_transcript(&local_transcript) {
            let _ = std::fs::remove_file(&file_path);
            return Err("На записи не обнаружена разборчивая речь (тишина или фоновый шум)".to_string());
        }

        let (raw_transcript, ai_result_text, is_error) = if config.ai_model.starts_with("local_") {
            if let Some(server) = config.ai_servers.iter().find(|s| s.id == config.ai_model) {
                let combined_prompt = format!(
                    "Выполни постобработку текста по правилу: \"{}\". \
                     Верни только итоговый обработанный текст, без комментариев и без кавычек.\n\n\
                     Текст для обработки:\n{}",
                    user_preset_prompt, local_transcript
                );
                
                let client = reqwest::Client::builder()
                    .timeout(Duration::from_secs(120))
                    .build()
                    .unwrap_or_else(|_| reqwest::Client::new());

                match call_local_llm(&client, server, &combined_prompt).await {
                    Ok(processed) => {
                        used_llm_model = format!("{} ({})", server.name, server.model);
                        (local_transcript.clone(), processed, false)
                    }
                    Err(_e) => {
                        used_llm_model = "Нет (чистая транскрипция Whisper)".to_string();
                        (local_transcript.clone(), local_transcript.clone(), false)
                    }
                }
            } else {
                used_llm_model = "Нет (чистая транскрипция Whisper)".to_string();
                (local_transcript.clone(), local_transcript.clone(), false)
            }
        } else if !config.api_key.trim().is_empty() {
            let api_key = config.api_key.trim().to_string();
            match run_rest_text_postprocess(
                &api_key,
                &config.ai_model,
                &local_transcript,
                &preset,
                &user_preset_prompt,
            )
            .await
            {
                Ok((ai, llm_label)) => {
                    used_llm_model = llm_label;
                    let final_ai = if ai.trim().is_empty() {
                        local_transcript.clone()
                    } else {
                        ai
                    };
                    (local_transcript.clone(), final_ai, false)
                }
                Err(last_err) => {
                    if CANCEL_REQUEST.load(std::sync::atomic::Ordering::SeqCst)
                        || last_err == "Запрос отменен пользователем"
                    {
                        used_llm_model = "Отменено".to_string();
                        (
                            "[Запрос отменен пользователем]".to_string(),
                            "[Запрос отменен пользователем]".to_string(),
                            true,
                        )
                    } else {
                        used_llm_model = "Ollama Local (Offline Fallback)".to_string();
                        match run_local_llm_postprocess(&local_transcript, &user_preset_prompt).await {
                            Ok(processed) => (local_transcript.clone(), processed, false),
                            Err(_e) => {
                                used_llm_model = "Нет (чистая транскрипция Whisper)".to_string();
                                (local_transcript.clone(), local_transcript.clone(), false)
                            }
                        }
                    }
                }
            }
        } else {
            used_llm_model = "Ollama Local (Offline Fallback)".to_string();
            match run_local_llm_postprocess(&local_transcript, &user_preset_prompt).await {
                Ok(processed) => (local_transcript.clone(), processed, false),
                Err(_e) => {
                    used_llm_model = "Нет (чистая транскрипция Whisper)".to_string();
                    (local_transcript.clone(), local_transcript.clone(), false)
                }
            }
        };

        let entry = HistoryEntry {
            id: id.clone(),
            timestamp: timestamp.clone(),
            duration_secs,
            raw_transcript: raw_transcript.clone(),
            transcript: raw_transcript.clone(),
            preset: if is_error { "error".to_string() } else { preset.clone() },
            preset_label: if is_error { "Отменено".to_string() } else { preset_label_str.clone() },
            ai_results: vec![AiResult {
                preset: if is_error { "error".to_string() } else { preset.clone() },
                preset_label: if is_error { "Отменено".to_string() } else { preset_label_str.clone() },
                text: ai_result_text,
                timestamp: timestamp.clone(),
            }],
            audio_path: file_path.to_string_lossy().to_string(),
            stt_model: used_stt_model.clone(),
            llm_model: used_llm_model.clone(),
        };

        let _ = save_to_history_internal(&app_handle, entry.clone());
        let _ = app_handle.emit("history-updated", entry.clone());
        return Ok(entry);
    }

    let api_key = config.api_key.trim().to_string();
    let mut last_err = String::new();
    let mut gemini_text: Option<String> = None;
    let mut sanitized_backup: Option<(String, String, String)> = None;
    let mut detected_silence = false;

    let has_custom_prompt = custom_prompt
        .as_ref()
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
    let is_direct_clean_transcript = preset == "transcript" && !has_custom_prompt;

    if !CANCEL_REQUEST.load(std::sync::atomic::Ordering::SeqCst) {
        let combined_prompt = if is_direct_clean_transcript {
            format!(
                r#"Сделай точную и полную литературно-грамотную транскрипцию всей речи из этой аудиозаписи на русском языке:
- Расставь правильную пунктуацию, заглавные буквы и абзацы по смыслу.
- Убери явные звуки-паразиты («э-э», «м-м»), случайные заикания и оговорки, но ПОЛНОСТЬЮ сохрани все слова, детали, факты, структуру мысли и авторскую подачу без сокращений и без пересказа.
- {}
- КАТЕГОРИЧЕСКИ ЗАПРЕЩЕНО отвечать на вопросы из аудио, комментировать речь, добавлять вводные фразы или обёртки ```.
- КРИТИЧЕСКОЕ ПРАВИЛО НА ТИШИНУ: если на записи тишина, только фоновый шум, шорохи, вздохи, щелчки микрофона или нет разборчивой человеческой речи — верни СТРОГО маркер __SILENCE__ (ничего не выдумывай).
Верни ТОЛЬКО готовый чистый текст речи (или __SILENCE__)."#,
                NO_TIMESTAMPS_AUDIO_RULE
            )
        } else {
            // Единый JSON-промпт: транскрипция + AI-результат в одном запросе с жесткой защитой от галлюцинаций на тишине
            format!(
                r#"Ответь СТРОГО в формате JSON без markdown, без пояснений, без ```json, только чистый JSON:
{{"transcript":"...","ai_result":"..."}}

КРИТИЧЕСКИ ВАЖНОЕ ПРАВИЛО ПРОТИВ ГАЛЛЮЦИНАЦИЙ:
Сначала прослушай аудиозапись. Если на записи тишина, только фоновый шум, шорохи, вздохи, щелчки микрофона или нет разборчивой человеческой речи — верни СТРОГО пустые строки в обоих полях:
{{"transcript":"","ai_result":""}}
Категорически запрещено выдумывать текст, отвечать на сам промпт или генерировать примеры, если в аудио нет речи!

Правила (только если в аудио ЕСТЬ разборчивая речь):
- {}
- "transcript": абсолютная дословная транскрипция речи из аудио (включая все слова-паразиты, заикания, повторы, оговорки и т.д.). Запиши только то, что реально произнесено голосом, без художественной обработки и без каких-либо таймкодов.
- "ai_result": примени следующую инструкцию ТОЛЬКО к распознанной речи из поля transcript: {}

В JSON-строках экранируй кавычки через \" и переносы строк через \n."#,
                NO_TIMESTAMPS_AUDIO_RULE,
                user_preset_prompt
            )
        };

        let contents = serde_json::json!([{
            "parts": [
                {"inlineData": {"mimeType": "audio/webm", "data": base64_audio}},
                {"text": combined_prompt}
            ]
        }]);

        // Цепочка проверенных мультимодальных моделей Gemini, поддерживающих аудио
        let fallback_models = build_audio_capable_models(&config.ai_model);
        let client = build_gemini_http_client(audio_timeout);

        // Пробуем модели по очереди
        for model in &fallback_models {
            if CANCEL_REQUEST.load(std::sync::atomic::Ordering::SeqCst) {
                last_err = "Запрос отменен пользователем".to_string();
                break;
            }
            // Проверяем блокировку модели по времени разблокировки
            if is_model_locked(model) {
                last_err = format!("Модель {} временно заблокирована из-за 429", model);
                continue;
            }

            // Проверяем локальные лимиты RPM/RPD перед запросом
            let (rpm, _rpd) = match check_and_record_rate_limit(model) {
                Ok((rpm, rpd)) => (rpm, rpd),
                Err(limit_err) => {
                    last_err = format!("Модель {} пропущена: {}", model, limit_err);
                    log_tts_error("Gemini local limit skipped", &last_err);
                    continue;
                }
            };

            let url = format!(
                "https://generativelanguage.googleapis.com/v1beta/models/{}:generateContent?key={}",
                model, api_key
            );
            match send_gemini_generate_content(
                &client,
                &url,
                &contents,
                model,
                &preset,
                0.15,
                !is_direct_clean_transcript,
            )
            .await
            {
                Err(e) => {
                    if CANCEL_REQUEST.load(std::sync::atomic::Ordering::SeqCst) {
                        last_err = "Запрос отменен пользователем".to_string();
                        break;
                    }
                    last_err = format!("Сетевая ошибка ({}): {}", model, e);
                    log_tts_error("Gemini network error", &last_err);
                    continue;
                }
                Ok(Err((status_code, err_text))) => {
                    last_err = record_and_format_rest_error(model, status_code, &err_text);
                    if status_code == 429
                        || status_code == 404
                        || status_code == 400
                        || err_text.contains("RESOURCE_EXHAUSTED")
                        || err_text.contains("quota")
                    {
                        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    }
                    continue;
                }
                Ok(Ok(body)) => {
                    if let Some(text) = extract_gemini_response_text(&body) {
                        if is_direct_clean_transcript {
                            let mut clean = text.trim().to_string();
                            if let Some(rest) = clean.strip_prefix("```text") {
                                clean = rest.to_string();
                            } else if let Some(rest) = clean.strip_prefix("```") {
                                clean = rest.to_string();
                            }
                            if let Some(rest) = clean.strip_suffix("```") {
                                clean = rest.to_string();
                            }
                            clean = clean.trim().to_string();

                            if clean.is_empty() || clean == "__SILENCE__" {
                                detected_silence = true;
                                break;
                            }
                            if is_stub_transcript(&clean) {
                                last_err = format!("Модель {} вернула пустую речь или заглушку", model);
                                log_tts_error("Gemini stub/empty transcript returned", &last_err);
                                detected_silence = true;
                                break;
                            }
                            if has_stt_timestamp_pollution(&clean) {
                                log_tts_error(
                                    "Gemini STT timestamp pollution",
                                    &format!("Model: {}, preset: transcript", model),
                                );
                                record_model_timecode_pollution(model);
                                let sanitized = sanitize_stt_timestamps(&clean);
                                if !sanitized.is_empty() && sanitized_backup.is_none() {
                                    sanitized_backup = Some((
                                        sanitized,
                                        format!("Gemini Cloud ({}) (RPM: {})", model, rpm),
                                        format!("Gemini Cloud ({}) (Single-Pass)", model),
                                    ));
                                }
                                last_err = format!("Модель {} вернула таймкоды в тексте, пробуем следующую модель", model);
                                continue;
                            }

                            clean = sanitize_stt_timestamps(&clean);
                            record_model_success(model);
                            gemini_text = Some(clean);
                            used_stt_model = format!("Gemini Cloud ({}) (RPM: {})", model, rpm);
                            used_llm_model = format!("Gemini Cloud ({}) (Single-Pass)", model);
                            break;
                        } else {
                            let mut probe_clean = text.trim().to_string();
                            if let (Some(start), Some(end)) = (probe_clean.find('{'), probe_clean.rfind('}')) {
                                if start <= end {
                                    probe_clean = probe_clean[start..=end].to_string();
                                }
                            }

                            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&probe_clean) {
                                let tr = v.get("transcript").and_then(|val| val.as_str()).unwrap_or("").trim();
                                let ai = v.get("ai_result").and_then(|val| val.as_str()).unwrap_or("").trim();

                                if tr.is_empty() && ai.is_empty() {
                                    detected_silence = true;
                                    break;
                                }
                                if tr.is_empty() || is_stub_transcript(tr) || is_stub_transcript(ai) {
                                    last_err = format!("Модель {} вернула пустую речь или заглушку", model);
                                    log_tts_error("Gemini stub/empty transcript returned", &last_err);
                                    detected_silence = true;
                                    break;
                                }
                                if has_stt_timestamp_pollution(tr) || has_stt_timestamp_pollution(ai) {
                                    log_tts_error(
                                        "Gemini STT timestamp pollution",
                                        &format!("Model: {}, preset: {}", model, preset),
                                    );
                                    record_model_timecode_pollution(model);
                                    let san_tr = sanitize_stt_timestamps(tr);
                                    let san_ai = sanitize_stt_timestamps(ai);
                                    if !san_tr.is_empty() && sanitized_backup.is_none() {
                                        let san_json = serde_json::json!({
                                            "transcript": san_tr,
                                            "ai_result": san_ai
                                        })
                                        .to_string();
                                        sanitized_backup = Some((
                                            san_json,
                                            format!("Gemini Cloud ({}) (RPM: {})", model, rpm),
                                            format!("Gemini Cloud ({})", model),
                                        ));
                                    }
                                    last_err = format!("Модель {} вернула таймкоды в JSON, пробуем следующую модель", model);
                                    continue;
                                }
                            } else if is_stub_transcript(&text) {
                                last_err = format!("Модель {} вернула заглушку: {}", model, text);
                                log_tts_error("Gemini stub returned", &last_err);
                                continue;
                            }

                            record_model_success(model);
                            gemini_text = Some(text);
                            used_stt_model = format!("Gemini Cloud ({}) (RPM: {})", model, rpm);
                            used_llm_model = format!("Gemini Cloud ({})", model);
                            break;
                        }
                    } else {
                        last_err = format!("Пустой ответ от {}", model);
                        log_tts_error("Gemini empty candidates", &last_err);
                    }
                }
            }
        }
        if gemini_text.is_none() {
            if let Some((backup_text, backup_stt, backup_llm)) = sanitized_backup {
                gemini_text = Some(backup_text);
                used_stt_model = backup_stt;
                used_llm_model = backup_llm;
            }
        }
    }

    if detected_silence && gemini_text.is_none() {
        let _ = std::fs::remove_file(&file_path);
        return Err("На записи не обнаружена разборчивая речь (тишина или фоновый шум)".to_string());
    }

    // Парсим результат (Single-Pass текст или JSON-ответ от Gemini)
    let (raw_transcript, ai_result_text, is_error) = match gemini_text {
        None => {
            if CANCEL_REQUEST.load(std::sync::atomic::Ordering::SeqCst)
                || last_err == "Запрос отменен пользователем"
            {
                ("[Запрос отменен пользователем]".to_string(), String::new(), true)
            } else {
                log_tts_error("Gemini failed entirely", &format!("Attempting local STT + LLM fallback. Gemini error: {}", last_err));
                let friendly_err = clean_gemini_error(&last_err);
                let _ = app_handle.emit("stt-fallback", format!("Сбой Gemini ({friendly_err}). Включен локальный Whisper."));
                let _ = app_handle.emit(
                    "api-status-changed",
                    serde_json::json!({
                        "status": "warning",
                        "message": format!("Квота Gemini ({friendly_err}) — локальный Whisper")
                    }),
                );
                match run_local_stt(&app_handle, &file_path.to_string_lossy()).await {
                    Ok(local_tr) => {
                        if local_tr.trim().is_empty() || is_stub_transcript(&local_tr) {
                            let _ = std::fs::remove_file(&file_path);
                            return Err("На записи не обнаружена разборчивая речь (тишина или фоновый шум)".to_string());
                        }
                        used_stt_model = format!("Whisper Local ({}) (Offline Fallback)", config.stt_local_model);
                        let combined_prompt = format!(
                            "Выполни постобработку текста по правилу: \"{}\". \
                             Верни только итоговый обработанный текст, без комментариев и без кавычек.\n\n\
                             Текст для обработки:\n{}",
                            user_preset_prompt, local_tr
                        );
                        match run_local_llm_fallback(&config, &combined_prompt).await {
                            Ok((processed_text, model_name)) => {
                                used_llm_model = model_name;
                                (local_tr, processed_text, false)
                            }
                            Err(_e) => {
                                // Речь успешно распознана локальным Whisper! Не помечаем как ошибку — вставляем распознанный текст
                                used_llm_model = "Нет (чистая транскрипция Whisper)".to_string();
                                (local_tr.clone(), local_tr, false)
                            }
                        }
                    }
                    Err(_local_err) => {
                        let _ = app_handle.emit(
                            "api-status-changed",
                            serde_json::json!({
                                "status": "error",
                                "message": format!("Ошибка ИИ: {friendly_err}")
                            }),
                        );
                        (format!("[Ошибка связи с сервером ИИ: {}]", friendly_err), String::new(), true)
                    }
                }
            }
        }
        Some(raw_resp) if is_direct_clean_transcript => {
            if raw_resp.trim().is_empty()
                || raw_resp.trim() == "__SILENCE__"
                || is_stub_transcript(&raw_resp)
            {
                let _ = std::fs::remove_file(&file_path);
                return Err("На записи не обнаружена разборчивая речь (тишина или фоновый шум)".to_string());
            }
            (raw_resp.clone(), raw_resp, false)
        }
        Some(raw_json) => {
            // Очищаем от Markdown и мусора
            let mut cleaned = raw_json.trim().to_string();
            if cleaned.starts_with("```json") {
                cleaned = cleaned.trim_start_matches("```json").to_string();
            } else if cleaned.starts_with("```") {
                cleaned = cleaned.trim_start_matches("```").to_string();
            }
            if cleaned.ends_with("```") {
                cleaned = cleaned.trim_end_matches("```").to_string();
            }
            cleaned = cleaned.trim().to_string();

            // Извлекаем от первой { до последней }
            if let (Some(start), Some(end)) = (cleaned.find('{'), cleaned.rfind('}')) {
                if start <= end {
                    cleaned = cleaned[start..=end].to_string();
                }
            }

            // Пытаемся распарсить JSON
            match serde_json::from_str::<serde_json::Value>(&cleaned) {
                Ok(v) => {
                    let tr = sanitize_stt_timestamps(
                        v.get("transcript").and_then(|val| val.as_str()).unwrap_or("").trim(),
                    );
                    let ai = sanitize_stt_timestamps(
                        v.get("ai_result").and_then(|val| val.as_str()).unwrap_or("").trim(),
                    );
                    if tr.is_empty() || is_stub_transcript(&tr) || is_stub_transcript(&ai) {
                        let _ = std::fs::remove_file(&file_path);
                        return Err("На записи не обнаружена разборчивая речь (тишина или фоновый шум)".to_string());
                    }
                    (tr, ai, false)
                }
                Err(e) => {
                    // Логируем ошибку парсинга в файл
                    println!("SINC PRO ERROR: Ошибка парсинга JSON от Gemini: {}. Пробуем регулярные выражения.", e);
                    log_tts_error("Gemini JSON parse failed", &format!("Error: {}, Raw input: {}", e, cleaned));
                    
                    // Пытаемся вытащить значения полей регулярными выражениями
                    let re_tr = regex::Regex::new(r#""transcript"\s*:\s*"((?:[^"\\]|\\.)*)""#).unwrap();
                    let re_ai = regex::Regex::new(r#""ai_result"\s*:\s*"((?:[^"\\]|\\.)*)""#).unwrap();
                    
                    let tr = if let Some(cap) = re_tr.captures(&cleaned) {
                        sanitize_stt_timestamps(
                            &cap.get(1).map(|m| m.as_str().replace("\\n", "\n").replace("\\\"", "\"").replace("\\\\", "\\").trim().to_string()).unwrap_or_default(),
                        )
                    } else {
                        String::new()
                    };
                    
                    let ai = if let Some(cap) = re_ai.captures(&cleaned) {
                        sanitize_stt_timestamps(
                            &cap.get(1).map(|m| m.as_str().replace("\\n", "\n").replace("\\\"", "\"").replace("\\\\", "\\").trim().to_string()).unwrap_or_default(),
                        )
                    } else {
                        String::new()
                    };

                    if !tr.is_empty() && !is_stub_transcript(&tr) && !is_stub_transcript(&ai) {
                        (tr, ai, false)
                    } else {
                        // Никогда не вставляем сырой нераспарсенный JSON или нули в курсор пользователя
                        let _ = std::fs::remove_file(&file_path);
                        return Err("На записи не обнаружена разборчивая речь (тишина или некорректный ответ модели)".to_string());
                    }
                }
            }
        }
    };

    let preset_key = if is_error {
        "error".to_string()
    } else if custom_prompt
        .as_ref()
        .map(|p| !p.trim().is_empty())
        .unwrap_or(false)
    {
        "custom".to_string()
    } else {
        preset.clone()
    };

    let ts = timestamp.clone(); // клон для ai_results
    let ai_results = if is_error {
        vec![AiResult {
            preset: "error".to_string(),
            preset_label: "Ошибка API".to_string(),
            text: raw_transcript.clone(),
            timestamp: ts,
        }]
    } else if !ai_result_text.is_empty() {
        vec![AiResult {
            preset: preset_key.clone(),
            preset_label: preset_label_str.clone(),
            text: ai_result_text,
            timestamp: ts,
        }]
    } else {
        vec![]
    };

    let entry = HistoryEntry {
        id: id.clone(),
        timestamp,
        duration_secs,
        raw_transcript: raw_transcript.clone(),
        transcript: if is_error { String::new() } else { raw_transcript },
        preset: if is_error { "error".to_string() } else { preset_key },
        preset_label: if is_error { "Ошибка".to_string() } else { preset_label_str },
        ai_results,
        audio_path: file_path.to_string_lossy().to_string(),
        stt_model: used_stt_model,
        llm_model: used_llm_model,
    };

    save_to_history_internal(&app_handle, entry.clone())?;
    let _ = app_handle.emit("history-updated", entry.clone());

    Ok(entry)
}

async fn call_local_llm(
    client: &reqwest::Client,
    server: &LocalAiServer,
    prompt: &str,
) -> Result<String, String> {
    let url = format!("{}/v1/chat/completions", server.url.trim_end_matches('/'));
    let payload = serde_json::json!({
        "model": server.model,
        "messages": [
            {"role": "user", "content": prompt}
        ],
        "temperature": 0.3
    });

    let resp = client.post(&url)
        .json(&payload)
        .send()
        .await
        .map_err(|e| format!("Не удалось отправить запрос на локальный сервер LLM: {}", e))?;

    if !resp.status().is_success() {
        let status = resp.status();
        let err_text = resp.text().await.unwrap_or_default();
        return Err(format!("Локальный LLM сервер вернул ошибку {}: {}", status, err_text));
    }

    let json_resp: serde_json::Value = resp.json()
        .await
        .map_err(|e| format!("Не удалось распарсить ответ локального сервера: {}", e))?;

    let text = json_resp["choices"][0]["message"]["content"]
        .as_str()
        .ok_or_else(|| "Не удалось извлечь текст ответа из choices[0].message.content".to_string())?;

    Ok(text.to_string())
}

#[tauri::command]
async fn process_ai_request(
    app_handle: tauri::AppHandle,
    entry_id: String,
    source_type: String,     // "audio", "text"
    source_text: String,     // Исходный текст для обработки (если source_type != "audio")
    preset: String,          // "tasks", "transcript", "email", "essence", "custom"
    custom_prompt: Option<String>,
    result_label: String,    // Название для результата ИИ, например "Суть (Транскрипция)"
) -> Result<Vec<HistoryEntry>, String> {
    CANCEL_REQUEST.store(false, std::sync::atomic::Ordering::SeqCst);

    // 1. Загружаем историю
    let mut history = load_history_internal(&app_handle)?;
    let entry_idx = history.iter().position(|e| e.id == entry_id)
        .ok_or_else(|| "Запись не найдена в истории".to_string())?;

    // 2. Получаем конфиг
    let config = load_config_internal(&app_handle)?;
    let local_server = if config.ai_model.starts_with("local_") {
        config.ai_servers.iter().find(|s| s.id == config.ai_model)
    } else {
        None
    };

    if local_server.is_none() && config.api_key.trim().is_empty() {
        return Err("API ключ Gemini не настроен. Укажите его в Настройках.".to_string());
    }

    // 3. Формируем промпт
    let prompt_essence = if preset == "custom" {
        custom_prompt.clone().unwrap_or_default()
    } else {
        get_preset_prompt_and_label(&preset).0.to_string()
    };

    if prompt_essence.trim().is_empty() {
        return Err("Промпт не может быть пустым".to_string());
    }

    // Обработка через локальную LLM
    if let Some(server) = local_server {
        use tauri::Emitter;
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(120))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());

        let transcribed_text = if source_type == "audio" {
            let audio_path = history[entry_idx].audio_path.clone();
            if audio_path.is_empty() {
                return Err("Аудиофайл не найден для этой записи".to_string());
            }
            run_local_stt(&app_handle, &audio_path).await?
        } else {
            source_text.clone()
        };

        let combined_prompt = if source_type == "audio" {
            format!(
                "Прослушана аудиозапись. Вот расшифрованный текст:\n---\n{}\n---\nВыполни следующую задачу: {}\nОтветь на русском языке.",
                transcribed_text, prompt_essence
            )
        } else {
            format!(
                "Вот исходный текст:\n---\n{}\n---\nВыполни следующую задачу с этим текстом:\n{}\nОтветь на русском языке.",
                transcribed_text, prompt_essence
            )
        };

        let ai_result_text = call_local_llm(&client, server, &combined_prompt).await?;

        // Сохраняем результат
        let timestamp = chrono::Local::now().format("%d.%m.%Y %H:%M").to_string();
        let preset_key = if preset == "custom" { "custom".to_string() } else { preset.clone() };

        let ai_results = vec![AiResult {
            preset: preset_key,
            preset_label: result_label.clone(),
            text: ai_result_text,
            timestamp: timestamp.clone(),
        }];

        history[entry_idx].ai_results.extend(ai_results);
        history[entry_idx].llm_model = format!("{} ({})", server.name, server.model);

        save_history_internal(&app_handle, &history)?;
        let _ = app_handle.emit("history-updated", serde_json::json!({ "updated_id": entry_id }));

        return Ok(history);
    }

    let audio_path_str = history[entry_idx].audio_path.clone();
    if source_type == "audio" && audio_path_str.is_empty() {
        return Err("Аудиофайл не найден для этой записи".to_string());
    }

    let api_key = config.api_key.trim().to_string();
    let mut last_err = String::new();
    let mut gemini_text: Option<String> = None;
    let mut sanitized_backup: Option<(String, String)> = None;
    let mut used_llm_model = String::new();

    if !CANCEL_REQUEST.load(std::sync::atomic::Ordering::SeqCst) {
        let (contents, req_timeout) = if source_type == "audio" {
            let bytes = std::fs::read(&audio_path_str)
                .map_err(|e| format!("Не удалось прочитать аудиофайл: {}", e))?;
            let est_secs = ((bytes.len() / 2000) as u32).max(history[entry_idx].duration_secs);
            let timeout = compute_gemini_audio_timeout(est_secs);
            let base64_audio = STANDARD.encode(&bytes);

            let combined_prompt = if preset == "transcript" {
                format!(
                    "Сделай точную и полную литературно-грамотную транскрипцию всей речи из этой аудиозаписи на русском языке: расставь пунктуацию и абзацы, убери слова-паразиты и случайные оговорки, но полностью сохрани весь смысл и детали. {} Верни ТОЛЬКО готовый чистый текст речи без вводных фраз.",
                    NO_TIMESTAMPS_AUDIO_RULE
                )
            } else {
                format!(
                    "Прослушай аудиозапись и выполни следующую задачу:\n{}\n{}\nОтветь на русском языке.",
                    prompt_essence,
                    NO_TIMESTAMPS_AUDIO_RULE
                )
            };

            let payload = serde_json::json!([{
                "parts": [
                    {"inlineData": {"mimeType": "audio/webm", "data": base64_audio}},
                    {"text": combined_prompt}
                ]
            }]);
            (payload, timeout)
        } else {
            let combined_prompt = format!(
                r#"Вот исходный текст:
            ---
            {}
            ---
            Выполни следующую задачу с этим текстом:
            {}
            Ответь на русском языке."#,
                source_text,
                prompt_essence
            );

            let payload = serde_json::json!([{
                "parts": [
                    {"text": combined_prompt}
                ]
            }]);
            (payload, std::time::Duration::from_secs(60))
        };

        // 4. Подготавливаем цепочку проверенных моделей
        let fallback_models = build_audio_capable_models(&config.ai_model);
        let client = build_gemini_http_client(req_timeout);

        for model in &fallback_models {
            if CANCEL_REQUEST.load(std::sync::atomic::Ordering::SeqCst) {
                last_err = "Запрос отменен пользователем".to_string();
                break;
            }

            // Проверяем блокировку модели
            if is_model_locked(model) {
                last_err = format!("Модель {} временно заблокирована из-за 429", model);
                continue;
            }

            let url = format!(
                "https://generativelanguage.googleapis.com/v1beta/models/{}:generateContent?key={}",
                model, api_key
            );

            match send_gemini_generate_content(&client, &url, &contents, model, &preset, 0.3, false).await {
                Err(e) => {
                    if CANCEL_REQUEST.load(std::sync::atomic::Ordering::SeqCst) {
                        last_err = "Запрос отменен пользователем".to_string();
                        break;
                    }
                    last_err = format!("Сетевая ошибка ({}): {}", model, e);
                    log_tts_error("Gemini network error", &last_err);
                    continue;
                }
                Ok(Err((status_code, err_text))) => {
                    last_err = record_and_format_rest_error(model, status_code, &err_text);
                    continue;
                }
                Ok(Ok(body)) => {
                    if let Some(text) = extract_gemini_response_text(&body) {
                        if source_type == "audio" && has_stt_timestamp_pollution(&text) {
                            log_tts_error(
                                "Gemini STT timestamp pollution",
                                &format!("Model: {}, process_ai_request preset: {}", model, preset),
                            );
                            record_model_timecode_pollution(model);
                            let cleaned = sanitize_stt_timestamps(&text);
                            if !cleaned.is_empty() && sanitized_backup.is_none() {
                                sanitized_backup =
                                    Some((cleaned, format!("Gemini Cloud ({})", model)));
                            }
                            last_err = format!("Модель {} вернула таймкоды в тексте, пробуем следующую модель", model);
                            continue;
                        }
                        let final_text = if source_type == "audio" {
                            sanitize_stt_timestamps(&text)
                        } else {
                            text
                        };
                        record_model_success(model);
                        gemini_text = Some(final_text);
                        used_llm_model = format!("Gemini Cloud ({})", model);
                        break;
                    } else {
                        last_err = format!("Пустой ответ от {}", model);
                        log_tts_error("Gemini empty candidates", &last_err);
                    }
                }
            }
        }
        if gemini_text.is_none() {
            if let Some((backup_text, backup_llm)) = sanitized_backup {
                gemini_text = Some(backup_text);
                used_llm_model = backup_llm;
            }
        }
    }

    let ai_result_text = match gemini_text {
        None => {
            if CANCEL_REQUEST.load(std::sync::atomic::Ordering::SeqCst)
                || last_err == "Запрос отменен пользователем"
            {
                return Err("Запрос отменен пользователем".to_string());
            }
            log_tts_error("Gemini failed entirely in process_ai_request", &format!("Attempting local fallback. Gemini error: {}", last_err));
            let transcribed_text = if source_type == "audio" {
                let audio_path = history[entry_idx].audio_path.clone();
                if audio_path.is_empty() {
                    return Err("Аудиофайл не найден для этой записи".to_string());
                }
                match run_local_stt(&app_handle, &audio_path).await {
                    Ok(t) => {
                        history[entry_idx].raw_transcript = t.clone();
                        history[entry_idx].transcript = t.clone();
                        history[entry_idx].stt_model = format!("Whisper Local ({}) (Offline Fallback)", config.stt_local_model);
                        t
                    }
                    Err(e) => return Err(format!("Ошибка облачной и локальной транскрибации: {} / {}", last_err, e))
                }
            } else {
                source_text.clone()
            };

            let combined_prompt = if source_type == "audio" {
                format!(
                    "Прослушана аудиозапись. Вот расшифрованный текст:\n---\n{}\n---\nВыполни следующую задачу: {}\nОтветь на русском языке.",
                    transcribed_text, prompt_essence
                )
            } else {
                format!(
                    "Вот исходный текст:\n---\n{}\n---\nВыполни следующую задачу с этим текстом:\n{}\nОтветь на русском языке.",
                    transcribed_text, prompt_essence
                )
            };

            match run_local_llm_fallback(&config, &combined_prompt).await {
                Ok((processed_text, model_name)) => {
                    used_llm_model = model_name;
                    processed_text
                }
                Err(e) => {
                    return Err(format!("Ошибка Gemini и локальной LLM: {} / {}", last_err, e));
                }
            }
        }
        Some(t) => {
            let mut cleaned = t.trim();
            if cleaned.starts_with("```json") && cleaned.ends_with("```") {
                cleaned = &cleaned[7..cleaned.len() - 3].trim();
            } else if cleaned.starts_with("```") && cleaned.ends_with("```") {
                cleaned = &cleaned[3..cleaned.len() - 3].trim();
            }
            if source_type == "audio" {
                sanitize_stt_timestamps(cleaned)
            } else {
                cleaned.to_string()
            }
        }
    };

    // 5. Создаем новый AiResult и сохраняем
    let new_result = AiResult {
        preset: preset.clone(),
        preset_label: result_label.clone(),
        text: ai_result_text,
        timestamp: Local::now().format("%d.%m.%Y • %H:%M").to_string(),
    };

    history[entry_idx].ai_results.push(new_result);
    history[entry_idx].llm_model = used_llm_model;
    if history[entry_idx].stt_model.is_empty() {
        history[entry_idx].stt_model = "Gemini Cloud (Audio)".to_string();
    }
    save_history_internal(&app_handle, &history)?;

    let _ = app_handle.emit("history-updated", serde_json::json!({ "updated_id": entry_id }));
    Ok(history)
}

#[tauri::command]
async fn retranscribe_history_entry(
    app_handle: tauri::AppHandle,
    entry_id: String,
    mode: String,                   // "base" | "transcript_only" | "ai_index"
    target_ai_index: Option<usize>,
    model_override: Option<String>, // "different" | "auto" | "whisper_local" | "gemini-..." | "local_..."
    preset_override: Option<String>,
) -> Result<Vec<HistoryEntry>, String> {
    CANCEL_REQUEST.store(false, std::sync::atomic::Ordering::SeqCst);

    let mut history = load_history_internal(&app_handle)?;
    let entry_idx = history
        .iter()
        .position(|e| e.id == entry_id)
        .ok_or_else(|| "Запись не найдена в истории".to_string())?;

    let audio_path_str = history[entry_idx].audio_path.clone();
    if audio_path_str.trim().is_empty() || !std::path::Path::new(&audio_path_str).exists() {
        return Err("Исходный аудиофайл для этой записи не найден на диске".to_string());
    }

    let config = load_config_internal(&app_handle)?;
    let mode_norm = mode.trim().to_lowercase();
    let model_opt = model_override
        .as_deref()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty());

    // Определяем целевой пресет
    let effective_preset = if mode_norm == "transcript_only" {
        "none".to_string()
    } else if let Some(ref po) = preset_override {
        let p = po.trim();
        if !p.is_empty() {
            p.to_string()
        } else {
            "transcript".to_string()
        }
    } else if mode_norm == "ai_index" {
        let idx = target_ai_index.unwrap_or(0);
        history[entry_idx]
            .ai_results
            .get(idx)
            .map(|r| r.preset.clone())
            .filter(|p| !p.is_empty() && p != "error" && p != "custom")
            .unwrap_or_else(|| "transcript".to_string())
    } else {
        history[entry_idx]
            .ai_results
            .first()
            .map(|r| r.preset.clone())
            .filter(|p| !p.is_empty() && p != "error" && p != "custom")
            .or_else(|| {
                let p = history[entry_idx].preset.trim();
                if !p.is_empty() && p != "error" && p != "custom" {
                    Some(p.to_string())
                } else {
                    None
                }
            })
            .unwrap_or_else(|| "transcript".to_string())
    };

    let (user_preset_prompt, preset_label_str) = if effective_preset == "none" {
        (String::new(), "Транскрипция".to_string())
    } else {
        let (p, l) = get_preset_prompt_and_label(&effective_preset);
        (p.to_string(), l.to_string())
    };

    let now_ts = Local::now().format("%d.%m.%Y • %H:%M").to_string();
    let use_whisper_only = model_opt == Some("whisper_local")
        || (model_opt.is_none() || model_opt == Some("auto")) && config.stt_engine == "local";
    let explicit_local_server = model_opt
        .filter(|m| m.starts_with("local_"))
        .and_then(|id| config.ai_servers.iter().find(|s| s.id == id))
        .or_else(|| {
            if (model_opt.is_none() || model_opt == Some("auto"))
                && config.ai_model.starts_with("local_")
            {
                config.ai_servers.iter().find(|s| s.id == config.ai_model)
            } else {
                None
            }
        });

    let (new_raw_opt, new_ai_opt, new_stt_model, new_llm_model): (
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    ) = if use_whisper_only || explicit_local_server.is_some() {
        let local_tr = sanitize_stt_timestamps(&run_local_stt(&app_handle, &audio_path_str).await?);
        if local_tr.trim().is_empty() || is_stub_transcript(&local_tr) {
            return Err("Локальный Whisper не обнаружил разборчивую речь на записи".to_string());
        }
        let stt_label = format!("Whisper Local ({})", config.stt_local_model);

        if mode_norm == "transcript_only" || effective_preset == "none" {
            (
                Some(local_tr),
                None,
                Some(stt_label),
                Some("Нет (чистая транскрипция)".to_string()),
            )
        } else if let Some(server) = explicit_local_server {
            let prompt = format!(
                "Выполни постобработку текста по правилу: \"{}\". {}\nВерни только итоговый обработанный текст, без комментариев и без кавычек.\n\nТекст:\n{}",
                user_preset_prompt, NO_TIMESTAMPS_AUDIO_RULE, local_tr
            );
            let client = reqwest::Client::builder()
                .timeout(Duration::from_secs(120))
                .build()
                .unwrap_or_else(|_| reqwest::Client::new());
            let processed = sanitize_stt_timestamps(&call_local_llm(&client, server, &prompt).await?);
            (
                Some(local_tr),
                Some(processed),
                Some(stt_label),
                Some(format!("{} ({})", server.name, server.model)),
            )
        } else if model_opt == Some("whisper_local") {
            // При явном выборе Локального Whisper — если выбран пресет, пробуем аккуратную постобработку или возвращаем чистый Whisper
            if !config.api_key.trim().is_empty() && effective_preset != "transcript" {
                match run_rest_text_postprocess(
                    config.api_key.trim(),
                    &config.ai_model,
                    &local_tr,
                    &effective_preset,
                    &user_preset_prompt,
                )
                .await
                {
                    Ok((processed, llm_lbl)) => (
                        Some(local_tr),
                        Some(sanitize_stt_timestamps(&processed)),
                        Some(stt_label),
                        Some(llm_lbl),
                    ),
                    Err(_) => (
                        Some(local_tr.clone()),
                        Some(local_tr),
                        Some(stt_label),
                        Some("Нет (чистая транскрипция Whisper)".to_string()),
                    ),
                }
            } else {
                (
                    Some(local_tr.clone()),
                    Some(local_tr),
                    Some(stt_label),
                    Some("Нет (чистая транскрипция Whisper)".to_string()),
                )
            }
        } else if !config.api_key.trim().is_empty() {
            match run_rest_text_postprocess(
                config.api_key.trim(),
                &config.ai_model,
                &local_tr,
                &effective_preset,
                &user_preset_prompt,
            )
            .await
            {
                Ok((processed, llm_lbl)) => (
                    Some(local_tr),
                    Some(sanitize_stt_timestamps(&processed)),
                    Some(stt_label),
                    Some(llm_lbl),
                ),
                Err(_) => (
                    Some(local_tr.clone()),
                    Some(local_tr),
                    Some(stt_label),
                    Some("Нет (чистая транскрипция Whisper)".to_string()),
                ),
            }
        } else {
            (
                Some(local_tr.clone()),
                Some(local_tr),
                Some(stt_label),
                Some("Нет (чистая транскрипция Whisper)".to_string()),
            )
        }
    } else {
        let api_key = config.api_key.trim().to_string();
        if api_key.is_empty() {
            return Err("API-ключ Gemini не настроен. Укажите его в Настройках или выберите Локальный Whisper.".to_string());
        }

        let bytes = std::fs::read(&audio_path_str)
            .map_err(|e| format!("Не удалось прочитать аудиофайл: {}", e))?;
        let est_secs = ((bytes.len() / 2000) as u32).max(history[entry_idx].duration_secs);
        let audio_timeout = compute_gemini_audio_timeout(est_secs);
        let base64_audio = STANDARD.encode(&bytes);

        let prev_model = extract_gemini_model_from_label(&history[entry_idx].stt_model)
            .or_else(|| extract_gemini_model_from_label(&history[entry_idx].llm_model));
        let candidate_models = prioritize_audio_models_for_retry(
            &config.ai_model,
            model_opt,
            prev_model.as_deref(),
        );
        let explicit_gemini_choice = model_opt
            .filter(|m| is_valid_multimodal_gemini_model(m))
            .map(|m| m.to_string());

        let is_pure_verbatim = mode_norm == "transcript_only" || effective_preset == "none";
        let is_direct_clean_transcript =
            !is_pure_verbatim && effective_preset == "transcript";
        let is_base_json = !is_pure_verbatim && !is_direct_clean_transcript && mode_norm == "base";

        let combined_prompt = if is_pure_verbatim {
            format!(
                "Сделай точную дословную транскрипцию речи из этой аудиозаписи на русском языке. Запиши речь точно так, как она звучит, без комментариев и постобработки. {} ВАЖНО: если на записи тишина или нет разборчивой речи — верни строго __SILENCE__.",
                NO_TIMESTAMPS_AUDIO_RULE
            )
        } else if is_direct_clean_transcript {
            format!(
                r#"Сделай точную и полную литературно-грамотную транскрипцию всей речи из этой аудиозаписи на русском языке:
- Расставь правильную пунктуацию, заглавные буквы и абзацы по смыслу.
- Убери явные звуки-паразиты («э-э», «м-м»), случайные заикания и оговорки, но ПОЛНОСТЬЮ сохрани все слова, детали, факты, структуру мысли и авторскую подачу без сокращений и без пересказа.
- {}
- КАТЕГОРИЧЕСКИ ЗАПРЕЩЕНО отвечать на вопросы из аудио, комментировать речь, добавлять вводные фразы или обёртки ```.
- Если на записи тишина или нет разборчивой речи — верни СТРОГО маркер __SILENCE__.
Верни ТОЛЬКО готовый чистый текст речи (или __SILENCE__)."#,
                NO_TIMESTAMPS_AUDIO_RULE
            )
        } else if is_base_json {
            format!(
                r#"Ответь СТРОГО в формате JSON без markdown, без пояснений, без ```json, только чистый JSON:
{{"transcript":"...","ai_result":"..."}}

Правила:
- Если в аудио нет разборчивой речи, верни {{"transcript":"","ai_result":""}}.
- {}
- "transcript": дословная транскрипция речи из аудио без таймкодов.
- "ai_result": примени следующую инструкцию ТОЛЬКО к распознанной речи из поля transcript: {}

В JSON-строках экранируй кавычки через \" и переносы строк через \n."#,
                NO_TIMESTAMPS_AUDIO_RULE, user_preset_prompt
            )
        } else {
            format!(
                "Прослушай аудиозапись и выполни следующую задачу:\n{}\n{}\nОтветь на русском языке без вводных фраз и обёрток ```.",
                user_preset_prompt, NO_TIMESTAMPS_AUDIO_RULE
            )
        };

        let contents = serde_json::json!([{
            "parts": [
                {"inlineData": {"mimeType": "audio/webm", "data": base64_audio}},
                {"text": combined_prompt}
            ]
        }]);

        let client = build_gemini_http_client(audio_timeout);
        let mut last_err = String::new();
        let mut success_pair: Option<(Option<String>, Option<String>, String, String)> = None;
        let mut sanitized_backup: Option<(Option<String>, Option<String>, String, String)> = None;

        for model in &candidate_models {
            if CANCEL_REQUEST.load(std::sync::atomic::Ordering::SeqCst) {
                return Err("Запрос отменен пользователем".to_string());
            }
            let is_user_explicit = explicit_gemini_choice
                .as_deref()
                .map(|m| m.eq_ignore_ascii_case(model))
                .unwrap_or(false);
            if !is_user_explicit && is_model_locked(model) {
                last_err = format!("Модель {} временно заблокирована из-за 429", model);
                continue;
            }
            let (rpm, _rpd) = match check_and_record_rate_limit(model) {
                Ok(v) => v,
                Err(limit_err) => {
                    last_err = format!("Модель {} пропущена: {}", model, limit_err);
                    continue;
                }
            };

            let url = format!(
                "https://generativelanguage.googleapis.com/v1beta/models/{}:generateContent?key={}",
                model, api_key
            );
            let preset_for_cfg = if is_pure_verbatim { "none" } else { &effective_preset };
            match send_gemini_generate_content(
                &client,
                &url,
                &contents,
                model,
                preset_for_cfg,
                0.15,
                is_base_json,
            )
            .await
            {
                Err(e) => {
                    if CANCEL_REQUEST.load(std::sync::atomic::Ordering::SeqCst) {
                        return Err("Запрос отменен пользователем".to_string());
                    }
                    last_err = format!("Сетевая ошибка ({}): {}", model, e);
                    continue;
                }
                Ok(Err((status_code, err_text))) => {
                    last_err = record_and_format_rest_error(model, status_code, &err_text);
                    continue;
                }
                Ok(Ok(body)) => {
                    let Some(raw_out) = extract_gemini_response_text(&body) else {
                        last_err = format!("Пустой ответ от {}", model);
                        continue;
                    };

                    if is_base_json {
                        let mut cleaned = raw_out.trim().to_string();
                        if let (Some(s), Some(e)) = (cleaned.find('{'), cleaned.rfind('}')) {
                            if s <= e {
                                cleaned = cleaned[s..=e].to_string();
                            }
                        }
                        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&cleaned) {
                            let tr_raw = v.get("transcript").and_then(|x| x.as_str()).unwrap_or("").trim();
                            let ai_raw = v.get("ai_result").and_then(|x| x.as_str()).unwrap_or("").trim();
                            if tr_raw.is_empty() || is_stub_transcript(tr_raw) {
                                last_err = format!("Модель {} вернула пустую речь или заглушку", model);
                                continue;
                            }
                            let polluted = has_stt_timestamp_pollution(tr_raw)
                                || has_stt_timestamp_pollution(ai_raw);
                            let tr_clean = sanitize_stt_timestamps(tr_raw);
                            let ai_clean = sanitize_stt_timestamps(ai_raw);
                            let stt_lbl = format!("Gemini Cloud ({}) (RPM: {})", model, rpm);
                            let llm_lbl = format!("Gemini Cloud ({})", model);
                            if polluted {
                                log_tts_error(
                                    "Gemini STT timestamp pollution",
                                    &format!("Model: {}, retranscribe JSON preset: {}", model, effective_preset),
                                );
                                record_model_timecode_pollution(model);
                                if !tr_clean.is_empty() && sanitized_backup.is_none() {
                                    sanitized_backup = Some((
                                        Some(tr_clean),
                                        Some(ai_clean),
                                        stt_lbl,
                                        llm_lbl,
                                    ));
                                }
                                last_err = format!("Модель {} вернула таймкоды, пробуем следующую", model);
                                continue;
                            }
                            record_model_success(model);
                            success_pair = Some((Some(tr_clean), Some(ai_clean), stt_lbl, llm_lbl));
                            break;
                        } else {
                            last_err = format!("Некорректный JSON от {}", model);
                            continue;
                        }
                    } else {
                        let mut clean = raw_out.trim().to_string();
                        if let Some(rest) = clean.strip_prefix("```text") {
                            clean = rest.to_string();
                        } else if let Some(rest) = clean.strip_prefix("```") {
                            clean = rest.to_string();
                        }
                        if let Some(rest) = clean.strip_suffix("```") {
                            clean = rest.to_string();
                        }
                        clean = clean.trim().to_string();

                        if clean.is_empty() || clean == "__SILENCE__" || is_stub_transcript(&clean) {
                            last_err = format!("Модель {} вернула пустую речь или заглушку", model);
                            continue;
                        }

                        let polluted = has_stt_timestamp_pollution(&clean);
                        let sanitized = sanitize_stt_timestamps(&clean);
                        let stt_lbl = format!("Gemini Cloud ({}) (RPM: {})", model, rpm);
                        let llm_lbl = if is_pure_verbatim {
                            "Нет (чистая транскрипция)".to_string()
                        } else if is_direct_clean_transcript {
                            format!("Gemini Cloud ({}) (Single-Pass)", model)
                        } else {
                            format!("Gemini Cloud ({})", model)
                        };

                        if polluted {
                            log_tts_error(
                                "Gemini STT timestamp pollution",
                                &format!("Model: {}, retranscribe mode: {}", model, mode_norm),
                            );
                            record_model_timecode_pollution(model);
                            if !sanitized.is_empty() && sanitized_backup.is_none() {
                                let (r_opt, a_opt) = if is_pure_verbatim {
                                    (Some(sanitized), None)
                                } else if mode_norm == "ai_index" && !is_direct_clean_transcript {
                                    (None, Some(sanitized))
                                } else {
                                    (Some(sanitized.clone()), Some(sanitized))
                                };
                                sanitized_backup = Some((r_opt, a_opt, stt_lbl, llm_lbl));
                            }
                            last_err = format!("Модель {} вернула таймкоды, пробуем следующую", model);
                            continue;
                        }

                        record_model_success(model);
                        let (r_opt, a_opt) = if is_pure_verbatim {
                            (Some(sanitized), None)
                        } else if mode_norm == "ai_index" && !is_direct_clean_transcript {
                            (None, Some(sanitized))
                        } else {
                            (Some(sanitized.clone()), Some(sanitized))
                        };
                        success_pair = Some((r_opt, a_opt, stt_lbl, llm_lbl));
                        break;
                    }
                }
            }
        }

        let resolved = success_pair.or(sanitized_backup);
        match resolved {
            Some((r_opt, a_opt, stt_lbl, llm_lbl)) => {
                (r_opt, a_opt, Some(stt_lbl), Some(llm_lbl))
            }
            None => {
                return Err(format!(
                    "Не удалось пересоздать транскрипцию: {}",
                    clean_gemini_error(&last_err)
                ));
            }
        }
    };

    // Обновляем запись в истории НА МЕСТЕ (без дублирования!)
    if let Some(ref raw_tr) = new_raw_opt {
        history[entry_idx].raw_transcript = raw_tr.clone();
        history[entry_idx].transcript = raw_tr.clone();
    }
    if let Some(stt_lbl) = new_stt_model {
        if mode_norm != "ai_index" || history[entry_idx].stt_model.is_empty() || new_raw_opt.is_some() {
            history[entry_idx].stt_model = stt_lbl;
        }
    }
    if let Some(llm_lbl) = new_llm_model {
        if mode_norm != "transcript_only" || history[entry_idx].ai_results.is_empty() {
            history[entry_idx].llm_model = llm_lbl;
        }
    }

    if mode_norm == "transcript_only" {
        if history[entry_idx].preset == "error" || history[entry_idx].preset.is_empty() {
            history[entry_idx].preset = "transcript".to_string();
            history[entry_idx].preset_label = "Транскрипция".to_string();
        }
    } else if mode_norm == "ai_index" {
        if let Some(ai_text) = new_ai_opt {
            let idx = target_ai_index.unwrap_or(0);
            if let Some(existing) = history[entry_idx].ai_results.get_mut(idx) {
                existing.text = ai_text;
                existing.timestamp = now_ts;
                if preset_override.as_deref().map(|s| !s.trim().is_empty()).unwrap_or(false) {
                    existing.preset = effective_preset.clone();
                    existing.preset_label = preset_label_str.clone();
                }
            } else {
                history[entry_idx].ai_results.push(AiResult {
                    preset: effective_preset.clone(),
                    preset_label: preset_label_str.clone(),
                    text: ai_text,
                    timestamp: now_ts,
                });
            }
        }
    } else {
        // mode == "base": обновляем базовый пресет и основной результат ai_results[0] на месте
        history[entry_idx].preset = if effective_preset == "none" {
            "transcript".to_string()
        } else {
            effective_preset.clone()
        };
        history[entry_idx].preset_label = preset_label_str.clone();

        if let Some(ai_text) = new_ai_opt {
            if let Some(first) = history[entry_idx].ai_results.first_mut() {
                first.preset = effective_preset.clone();
                first.preset_label = preset_label_str.clone();
                first.text = ai_text;
                first.timestamp = now_ts;
            } else {
                history[entry_idx].ai_results.push(AiResult {
                    preset: effective_preset.clone(),
                    preset_label: preset_label_str.clone(),
                    text: ai_text,
                    timestamp: now_ts,
                });
            }
        }
    }

    save_history_internal(&app_handle, &history)?;
    let _ = app_handle.emit("history-updated", serde_json::json!({ "updated_id": entry_id }));
    Ok(history)
}

#[cfg(target_os = "windows")]
fn set_clipboard_text(text: &str) -> Result<(), String> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "user32")]
    extern "system" {
        fn OpenClipboard(hWndNewOwner: isize) -> i32;
        fn CloseClipboard() -> i32;
        fn EmptyClipboard() -> i32;
        fn SetClipboardData(uFormat: u32, hMem: isize) -> isize;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GlobalAlloc(uFlags: u32, dwBytes: usize) -> isize;
        fn GlobalLock(hMem: isize) -> *mut u16;
        fn GlobalUnlock(hMem: isize) -> i32;
    }

    const CF_UNICODETEXT: u32 = 13;
    const GMEM_MOVEABLE: u32 = 2;

    unsafe {
        let mut opened = false;
        for _ in 0..15 {
            if OpenClipboard(0) != 0 {
                opened = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        if !opened {
            return Err("Не удалось открыть буфер обмена".to_string());
        }
        EmptyClipboard();
        if text.is_empty() {
            CloseClipboard();
            return Ok(());
        }
        let wide: Vec<u16> = OsStr::new(text)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let size = wide.len() * 2;
        let h_mem = GlobalAlloc(GMEM_MOVEABLE, size);
        if h_mem == 0 {
            CloseClipboard();
            return Err("Ошибка выделения памяти для буфера".to_string());
        }
        let ptr = GlobalLock(h_mem);
        if ptr.is_null() {
            CloseClipboard();
            return Err("Ошибка блокировки памяти".to_string());
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
        GlobalUnlock(h_mem);
        if SetClipboardData(CF_UNICODETEXT, h_mem) == 0 {
            CloseClipboard();
            return Err("Ошибка записи данных".to_string());
        }
        CloseClipboard();
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn get_clipboard_text_raw() -> Result<String, String> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;

    #[link(name = "user32")]
    extern "system" {
        fn OpenClipboard(hWndNewOwner: isize) -> i32;
        fn CloseClipboard() -> i32;
        fn GetClipboardData(uFormat: u32) -> isize;
        fn IsClipboardFormatAvailable(format: u32) -> i32;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GlobalLock(hMem: isize) -> *mut u16;
        fn GlobalUnlock(hMem: isize) -> i32;
    }

    const CF_UNICODETEXT: u32 = 13;

    unsafe {
        let mut opened = false;
        for _ in 0..15 {
            if OpenClipboard(0) != 0 {
                opened = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        if !opened {
            return Err("Не удалось открыть буфер обмена".to_string());
        }
        if IsClipboardFormatAvailable(CF_UNICODETEXT) == 0 {
            CloseClipboard();
            return Ok(String::new());
        }
        let h_mem = GetClipboardData(CF_UNICODETEXT);
        if h_mem == 0 {
            CloseClipboard();
            return Err("Не удалось получить данные из буфера обмена".to_string());
        }
        let ptr = GlobalLock(h_mem);
        if ptr.is_null() {
            CloseClipboard();
            return Err("Ошибка блокировки памяти буфера".to_string());
        }

        let mut len = 0;
        while *ptr.add(len) != 0 {
            len += 1;
        }

        let slice = std::slice::from_raw_parts(ptr, len);
        let os_str = OsString::from_wide(slice);
        GlobalUnlock(h_mem);
        CloseClipboard();

        os_str
            .into_string()
            .map_err(|_| "Не удалось конвертировать текст из буфера обмена в UTF-8".to_string())
    }
}

#[tauri::command]
async fn read_clipboard_text() -> Result<String, String> {
    #[cfg(target_os = "windows")]
    {
        get_clipboard_text_raw()
    }
    #[cfg(not(target_os = "windows"))]
    {
        Err("Поддерживается только Windows".to_string())
    }
}

#[tauri::command]
async fn write_clipboard_text(text: String) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        set_clipboard_text(&text)
    }
    #[cfg(not(target_os = "windows"))]
    {
        Err("Поддерживается только Windows".to_string())
    }
}


#[cfg(target_os = "windows")]
fn log_to_file(msg: &str) {
    let log_path = std::env::temp_dir().join("sincpro_layout.log");
    let truncate = std::fs::metadata(&log_path)
        .map(|m| m.len() > 262_144)
        .unwrap_or(false);
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).write(true);
    if truncate {
        opts.truncate(true);
    } else {
        opts.append(true);
    }
    if let Ok(mut file) = opts.open(&log_path) {
        use std::io::Write;
        let _ = writeln!(file, "[{}] {}", chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f"), msg);
    }
}

#[cfg(target_os = "windows")]
fn backup_clipboard() -> Result<Vec<(u32, Vec<u8>)>, String> {
    #[link(name = "user32")]
    extern "system" {
        fn OpenClipboard(hWnd: isize) -> i32;
        fn CloseClipboard() -> i32;
        fn EnumClipboardFormats(format: u32) -> u32;
        fn GetClipboardData(uFormat: u32) -> isize;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GlobalLock(hMem: isize) -> *const u8;
        fn GlobalUnlock(hMem: isize) -> i32;
        fn GlobalSize(hMem: isize) -> usize;
    }

    log_to_file("backup_clipboard: Start backing up");
    let mut backup = Vec::new();
    unsafe {
        let mut opened = false;
        for i in 0..15 {
            if OpenClipboard(0) != 0 {
                opened = true;
                break;
            }
            log_to_file(&format!("backup_clipboard: OpenClipboard failed, retry {}/15...", i + 1));
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        if !opened {
            log_to_file("backup_clipboard: Failed to open clipboard after 15 retries");
            return Err("Не удалось открыть буфер обмена для бэкапа".to_string());
        }
        let mut format = 0;
        loop {
            format = EnumClipboardFormats(format);
            if format == 0 {
                break;
            }
            // Skip GDI handle-based formats that cannot be backed up as raw byte arrays
            if format == 2 || format == 3 || format == 9 || format == 14 {
                continue;
            }
            let h_mem = GetClipboardData(format);
            if h_mem != 0 {
                let size = GlobalSize(h_mem);
                if size > 0 && size < 1024 * 1024 * 10 {
                    let ptr = GlobalLock(h_mem);
                    if !ptr.is_null() {
                        let mut data = vec![0u8; size];
                        std::ptr::copy_nonoverlapping(ptr, data.as_mut_ptr(), size);
                        GlobalUnlock(h_mem);
                        backup.push((format, data));
                    }
                }
            }
        }
        CloseClipboard();
    }
    log_to_file(&format!("backup_clipboard: Backup successful. Saved {} formats", backup.len()));
    Ok(backup)
}

#[cfg(target_os = "windows")]
fn restore_clipboard(backup: Vec<(u32, Vec<u8>)>) -> Result<(), String> {
    #[link(name = "user32")]
    extern "system" {
        fn OpenClipboard(hWnd: isize) -> i32;
        fn CloseClipboard() -> i32;
        fn EmptyClipboard() -> i32;
        fn SetClipboardData(uFormat: u32, hMem: isize) -> isize;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GlobalAlloc(uFlags: u32, dwBytes: usize) -> isize;
        fn GlobalLock(hMem: isize) -> *mut u8;
        fn GlobalUnlock(hMem: isize) -> i32;
    }
    const GMEM_MOVEABLE: u32 = 2;

    log_to_file(&format!("restore_clipboard: Start restoring {} formats", backup.len()));

    unsafe {
        let mut opened = false;
        for i in 0..15 {
            if OpenClipboard(0) != 0 {
                opened = true;
                break;
            }
            log_to_file(&format!("restore_clipboard: OpenClipboard failed, retry {}/15...", i + 1));
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        if !opened {
            log_to_file("restore_clipboard: Failed to open clipboard after 15 retries");
            return Err("Не удалось открыть буфер обмена для восстановления".to_string());
        }
        EmptyClipboard();
        if backup.is_empty() {
            CloseClipboard();
            log_to_file("restore_clipboard: Backup was empty, clipboard cleared");
            return Ok(());
        }

        for (format, data) in backup {
            let size = data.len();
            let h_mem = GlobalAlloc(GMEM_MOVEABLE, size);
            if h_mem != 0 {
                let ptr = GlobalLock(h_mem);
                if !ptr.is_null() {
                    std::ptr::copy_nonoverlapping(data.as_ptr(), ptr, size);
                    GlobalUnlock(h_mem);
                    SetClipboardData(format, h_mem);
                }
            }
        }
        CloseClipboard();
    }
    log_to_file("restore_clipboard: Restore successful");
    Ok(())
}

#[cfg(target_os = "windows")]
fn simulate_ctrl_c() {
    #[repr(C)]
    struct INPUT {
        type_: u32,
        u: INPUT_UNION,
    }
    #[repr(C)]
    union INPUT_UNION {
        ki: KEYBDINPUT,
        mi: [u8; 32],
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct KEYBDINPUT {
        wVk: u16,
        wScan: u16,
        dwFlags: u32,
        time: u32,
        dwExtraInfo: usize,
    }
    const INPUT_KEYBOARD: u32 = 1;
    const KEYEVENTF_EXTENDEDKEY: u32 = 0x0001;
    const KEYEVENTF_KEYUP: u32 = 0x0002;
    const VK_CONTROL: u16 = 0x11;
    const VK_LCONTROL: u16 = 0xA2;
    const VK_C: u16 = 0x43;

    #[link(name = "user32")]
    extern "system" {
        fn SendInput(cInputs: u32, pInputs: *const INPUT, cbSize: i32) -> u32;
        fn MapVirtualKeyW(uCode: u32, uMapType: u32) -> u32;
    }

    unsafe {
        let mut inputs: Vec<INPUT> = Vec::new();
        let make_key = |vk: u16, is_up: bool| -> INPUT {
            let scan = MapVirtualKeyW(vk as u32, 0) as u16;
            let is_extended = matches!(vk, 0xA3 | 0xA5 | 0x5B | 0x5C);
            let mut flags = if is_up { KEYEVENTF_KEYUP } else { 0 };
            if is_extended {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
            INPUT {
                type_: INPUT_KEYBOARD,
                u: INPUT_UNION {
                    ki: KEYBDINPUT {
                        wVk: vk,
                        wScan: scan,
                        dwFlags: flags,
                        time: 0,
                        dwExtraInfo: 0x12345678,
                    },
                },
            }
        };

        // КРИТИЧНО: Сначала гарантированно удерживаем Ctrl нажатым ПЕРЕД отпусканием Alt!
        // Если отпустить Ctrl раньше Alt, то при отпускании Alt окно получит чистый WM_SYSKEYUP (VK_MENU),
        // что активирует верхнее меню окна (File/Edit/...) и сбросит фокус выделения текста!
        inputs.push(make_key(VK_CONTROL, false));
        inputs.push(make_key(VK_LCONTROL, false));

        // Отпускаем Alt, Shift и Win при зажатом Ctrl (меню окна НЕ активируется)
        let release_non_ctrl = [
            0x12, 0xA4, 0xA5, // Alt / LAlt / RAlt
            0x10, 0xA0, 0xA1, // Shift / LShift / RShift
            0x5B, 0x5C,       // LWin / RWin
            0xA3,             // RCtrl
        ];
        for &k in &release_non_ctrl {
            inputs.push(make_key(k, true));
        }

        // Нажимаем и отпускаем C при чистом зажатом Ctrl
        inputs.push(make_key(VK_C, false));
        inputs.push(make_key(VK_C, true));

        // Отпускаем Ctrl
        inputs.push(make_key(VK_LCONTROL, true));
        inputs.push(make_key(VK_CONTROL, true));

        SendInput(inputs.len() as u32, inputs.as_ptr(), std::mem::size_of::<INPUT>() as i32);
    }
}

static TRANSLATION_CACHE: std::sync::LazyLock<Mutex<Option<HashMap<String, String>>>> =
    std::sync::LazyLock::new(|| Mutex::new(None));

fn get_translation_cache_path(app_handle: &tauri::AppHandle) -> Result<std::path::PathBuf, String> {
    let config_dir = app_handle
        .path()
        .app_config_dir()
        .map_err(|e| e.to_string())?;
    Ok(config_dir.join("translation_cache.json"))
}

fn load_translation_cache(app_handle: &tauri::AppHandle) -> HashMap<String, String> {
    let mut cache_lock = TRANSLATION_CACHE.lock().unwrap();
    if let Some(ref cache) = *cache_lock {
        return cache.clone();
    }
    let mut cache = HashMap::new();
    if let Ok(path) = get_translation_cache_path(app_handle) {
        if path.exists() {
            if let Ok(json_str) = std::fs::read_to_string(&path) {
                if let Ok(parsed) = serde_json::from_str::<HashMap<String, String>>(&json_str) {
                    let has_legacy = parsed.keys().any(|k| k.contains("__NUM") || k.contains("__FILE"))
                        || parsed.values().any(|v| v.contains("__NUM") || v.contains("__") || v.contains("НОМЕР") || v.contains("ЧИСЛО") || v.contains("ФАЙЛ"));
                    if has_legacy {
                        println!("[Translation Cache] Legacy or corrupted cache detected. Clearing: {:?}", path);
                        let _ = std::fs::remove_file(&path);
                    } else {
                        cache = parsed;
                    }
                }
            }
        }
    }
    *cache_lock = Some(cache.clone());
    cache
}

fn save_translation_cache_item(app_handle: &tauri::AppHandle, key: String, val: String) {
    let mut cache_lock = TRANSLATION_CACHE.lock().unwrap();
    let cache_ref = cache_lock.get_or_insert_with(HashMap::new);
    cache_ref.insert(key, val);
    let cache_clone = cache_ref.clone();
    drop(cache_lock);
    
    if let Ok(path) = get_translation_cache_path(app_handle) {
        if let Ok(parent) = path.parent().ok_or("No parent") {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(json_str) = serde_json::to_string_pretty(&cache_clone) {
            let _ = std::fs::write(path, json_str);
        }
    }
}

fn normalize_and_extract_variables(text: &str) -> (String, Vec<(String, String)>) {
    let re_file = regex::Regex::new(r"[a-zA-Z0-9_-]+\.(?i)(md|json|rs|html|js|css|py|png|jpg|txt|toml|yml|yaml)").unwrap();
    let re_num = regex::Regex::new(r"\d+").unwrap();

    let mut template = text.to_string();
    let mut variables = Vec::new();

    // 1. Находим файлы
    let file_matches: Vec<(usize, usize, String)> = re_file.find_iter(text)
        .map(|mat| (mat.start(), mat.end(), mat.as_str().to_string()))
        .collect();

    // 2. Находим числа
    let num_matches: Vec<(usize, usize, String)> = re_num.find_iter(text)
        .map(|mat| (mat.start(), mat.end(), mat.as_str().to_string()))
        .collect();

    // 3. Отсекаем числа, которые лежат внутри диапазонов файлов или являются частью формул/переменных (O(1), x^2, y_1, 2x)
    let bytes = text.as_bytes();
    let filtered_nums: Vec<(usize, usize, String)> = num_matches.into_iter()
        .filter(|&(n_start, n_end, _)| {
            let in_file = file_matches.iter().any(|&(f_start, f_end, _)| {
                n_start >= f_start && n_end <= f_end
            });
            if in_file {
                return false;
            }
            let prev_b = if n_start > 0 { bytes[n_start - 1] } else { b' ' };
            let next_b = if n_end < bytes.len() { bytes[n_end] } else { b' ' };
            let attached_to_math_or_ident = prev_b.is_ascii_alphabetic()
                || next_b.is_ascii_alphabetic()
                || matches!(prev_b, b'^' | b'_' | b'(' | b'=')
                || matches!(next_b, b'^' | b'_' | b')');
            !attached_to_math_or_ident
        })
        .collect();

    #[derive(Clone)]
    enum VarType {
        File,
        Num,
    }
    struct MatchItem {
        start: usize,
        end: usize,
        var_type: VarType,
        val: String,
    }

    let mut all_matches = Vec::new();
    for (start, end, val) in file_matches {
        all_matches.push(MatchItem { start, end, var_type: VarType::File, val });
    }
    for (start, end, val) in filtered_nums {
        all_matches.push(MatchItem { start, end, var_type: VarType::Num, val });
    }

    // 5. Сортируем по убыванию начального индекса (с конца к началу)
    all_matches.sort_by_key(|m| std::cmp::Reverse(m.start));

    // 6. Выполняем замену
    let mut file_idx = 0;
    let mut num_idx = 0;
    for item in all_matches {
        match item.var_type {
            VarType::File => {
                let placeholder = format!("{{F{}}}", file_idx);
                variables.push((placeholder.clone(), item.val));
                template.replace_range(item.start..item.end, &placeholder);
                file_idx += 1;
            }
            VarType::Num => {
                let placeholder = format!("{{N{}}}", num_idx);
                variables.push((placeholder.clone(), item.val));
                template.replace_range(item.start..item.end, &placeholder);
                num_idx += 1;
            }
        }
    }

    (template, variables)
}

fn restore_variables(template: &str, variables: &[(String, String)]) -> String {
    let mut result = template.to_string();
    for (placeholder, val) in variables {
        result = result.replace(placeholder, val);
    }
    result
}

async fn translate_with_cache(
    app_handle: &tauri::AppHandle,
    text: &str,
    api_key: &str,
    model: &str,
    expressive: bool,
) -> Result<String, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }

    let (template_orig, variables) = normalize_and_extract_variables(trimmed);
    let cache_key = if expressive {
        template_orig.clone()
    } else {
        format!("{}__flat", template_orig)
    };

    let cache = load_translation_cache(app_handle);
    if let Some(cached_val) = cache.get(&cache_key) {
        println!("[Translation Cache] Hit: '{}' -> '{}'", cache_key, cached_val);
        return Ok(restore_variables(cached_val, &variables));
    }

    println!("[Translation Cache] Miss, calling Gemini with template: '{}'", template_orig);
    let translated = crate::translator::translate_hybrid(&template_orig, api_key, model, expressive).await?;

    save_translation_cache_item(app_handle, cache_key, translated.clone());

    Ok(restore_variables(&translated, &variables))
}

#[tauri::command]
async fn capture_clipboard_text(app_handle: tauri::AppHandle, translate: bool) -> Result<String, String> {
    #[cfg(target_os = "windows")]
    {
        let backup = backup_clipboard().unwrap_or_default();
        let _ = set_clipboard_text("");

        // Если физический Alt или Shift ещё зажат (например, хоткей Ctrl+Alt или Ctrl+Shift),
        // ждём до 210 мс перед эмуляцией Ctrl+C, чтобы браузеры/приложения не восприняли это как Ctrl+Shift+C или Ctrl+Alt+C
        for _ in 0..7 {
            let mod_down = unsafe {
                use winapi::um::winuser::GetAsyncKeyState;
                (GetAsyncKeyState(0x12) as u16 & 0x8000) != 0
                    || (GetAsyncKeyState(0xA4) as u16 & 0x8000) != 0
                    || (GetAsyncKeyState(0xA5) as u16 & 0x8000) != 0
                    || (GetAsyncKeyState(0x10) as u16 & 0x8000) != 0
                    || (GetAsyncKeyState(0xA0) as u16 & 0x8000) != 0
                    || (GetAsyncKeyState(0xA1) as u16 & 0x8000) != 0
            };
            if !mod_down {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        }

        let mut text = String::new();
        let delays = [120u64, 150u64, 180u64];
        for (attempt, &wait_ms) in delays.iter().enumerate() {
            if attempt > 0 {
                let _ = set_clipboard_text("");
                tokio::time::sleep(std::time::Duration::from_millis(40)).await;
            } else {
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            simulate_ctrl_c();
            tokio::time::sleep(std::time::Duration::from_millis(wait_ms)).await;
            text = get_clipboard_text_raw().unwrap_or_default();
            if !text.trim().is_empty() {
                break;
            }
        }

        unsafe {
            use winapi::um::winuser::GetAsyncKeyState;
            let ctrl_down = (GetAsyncKeyState(0x11) as u16 & 0x8000) != 0
                || (GetAsyncKeyState(0xA2) as u16 & 0x8000) != 0
                || (GetAsyncKeyState(0xA3) as u16 & 0x8000) != 0;
            let shift_down = (GetAsyncKeyState(0x10) as u16 & 0x8000) != 0
                || (GetAsyncKeyState(0xA0) as u16 & 0x8000) != 0
                || (GetAsyncKeyState(0xA1) as u16 & 0x8000) != 0;
            let alt_down = (GetAsyncKeyState(0x12) as u16 & 0x8000) != 0
                || (GetAsyncKeyState(0xA4) as u16 & 0x8000) != 0
                || (GetAsyncKeyState(0xA5) as u16 & 0x8000) != 0;
            CTRL_PRESSED.store(ctrl_down, Ordering::SeqCst);
            SHIFT_PRESSED.store(shift_down, Ordering::SeqCst);
            ALT_PRESSED.store(alt_down, Ordering::SeqCst);
        }

        let _ = restore_clipboard(backup);

        if text.trim().is_empty() {
            log_to_file("capture_clipboard_text: No active text selection copied after 3 attempts");
            return Ok("".to_string());
        }

        if translate {
            let config = load_config_internal(&app_handle)?;
            match translate_with_cache(&app_handle, &text, &config.api_key, &config.ai_model, config.tts_expressive_intonation).await {
                Ok(translated) if !translated.trim().is_empty() => return Ok(translated),
                Ok(_) => return Ok(text),
                Err(e) => {
                    log_to_file(&format!("capture_clipboard_text: Translation error ({}), returning original text", e));
                    return Ok(text);
                }
            }
        }
        Ok(text)
    }
    #[cfg(not(target_os = "windows"))]
    { Err("Поддерживается только Windows".to_string()) }
}

#[tauri::command]
async fn translate_hybrid(
    app_handle: tauri::AppHandle,
    text: String,
    target_lang: Option<String>,
) -> Result<String, String> {
    let config = load_config_internal(&app_handle)?;
    let translated = translate_with_cache(&app_handle, &text, &config.api_key, &config.ai_model, config.tts_expressive_intonation).await?;
    Ok(translated)
}


#[tauri::command]
async fn process_ocr_vision(
    app_handle: tauri::AppHandle,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
) -> Result<serde_json::Value, String> {
    // 1. Поиск монитора
    let center_x = x + (width as i32) / 2;
    let center_y = y + (height as i32) / 2;
    
    // Скрываем окно оверлея на время скриншота, чтобы его рамка и элементы (лоадер, тулбар) не попадали на снимок
    if let Some(w) = app_handle.get_webview_window("ocr") {
        let _ = w.hide();
        // Даем Windows время перерисовать рабочий стол под окном (асинхронно, чтобы не блокировать поток)
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    }
    
    let capture_res = (|| -> Result<(image::RgbaImage, f32, i32, i32), String> {
        let monitor = xcap::Monitor::from_point(center_x, center_y)
            .map_err(|e| format!("Не удалось найти монитор в точке ({}, {}): {}", center_x, center_y, e))?;
            
        let screenshot = monitor.capture_image()
            .map_err(|e| format!("Ошибка захвата экрана: {}", e))?;
            
        let scale = monitor.scale_factor().map_err(|e| e.to_string())?;
        let monitor_x = monitor.x().map_err(|e| e.to_string())?;
        let monitor_y = monitor.y().map_err(|e| e.to_string())?;
        
        Ok((screenshot, scale, monitor_x, monitor_y))
    })();

    // Показываем окно оверлея обратно
    if let Some(w) = app_handle.get_webview_window("ocr") {
        let _ = w.show();
        let _ = w.set_always_on_top(true);
    }

    let (screenshot, scale, monitor_x, monitor_y) = capture_res?;
    
    let local_x = x - monitor_x;
    let local_y = y - monitor_y;
    
    let phys_x = local_x.max(0) as u32;
    let phys_y = local_y.max(0) as u32;
    let phys_w = width;
    let phys_h = height;
    
    let img_w = screenshot.width();
    let img_h = screenshot.height();
    
    let crop_x = phys_x.min(img_w);
    let crop_y = phys_y.min(img_h);
    let crop_w = phys_w.min(img_w - crop_x);
    let crop_h = phys_h.min(img_h - crop_y);
    
    if crop_w == 0 || crop_h == 0 {
        return Err("Размер области захвата равен нулю".to_string());
    }
    
    // 4. Обрезка
    let cropped = image::imageops::crop_imm(&screenshot, crop_x, crop_y, crop_w, crop_h).to_image();
    
    // 5. Кодирование в PNG -> Base64
    let mut png_bytes = Vec::new();
    cropped.write_to(&mut std::io::Cursor::new(&mut png_bytes), image::ImageFormat::Png)
        .map_err(|e| format!("Ошибка сжатия PNG: {}", e))?;
        
    let base64_image = base64::engine::general_purpose::STANDARD.encode(&png_bytes);
    
    // 6. Gemini Vision API запрос
    let config = load_config_internal(&app_handle)?;
    let api_key = config.api_key.trim().to_string();
    if api_key.is_empty() {
        return Err("API ключ Gemini пуст в конфигурации".to_string());
    }
    
    let ocr_prompt = r#"Распознай весь текст на изображении (OCR) и верни его СТРОГО в формате JSON без markdown, без пояснений, без ```json, только чистый JSON.
Раздели текст на логические предложения. Каждое слово в предложении должно иметь точные координаты bounding box в виде нормализованных координат от 0 до 1000 относительно ширины и высоты изображения в формате: [ymin, xmin, ymax, xmax].

Формат ответа:
{
  "sentences": [
    {
      "text": "Полный текст предложения",
      "words": [
        {
          "text": "слово",
          "box": [ymin, xmin, ymax, xmax]
        }
      ]
    }
  ]
}

Правила:
- Координаты "box": [ymin, xmin, ymax, xmax] должны быть целыми числами от 0 до 1000.
- Не пропускай слова и не склеивай их. Каждое отдельное слово должно быть в массиве words.
- Ответ должен содержать ТОЛЬКО валидный JSON-объект."#;

    let request_payload = serde_json::json!({
        "contents": [{
            "parts": [
                {"inlineData": {"mimeType": "image/png", "data": base64_image}},
                {"text": ocr_prompt}
            ]
        }],
        "generationConfig": {
            "temperature": 0.1,
            "responseMimeType": "application/json"
        }
    });

    let fallback_models = build_audio_capable_models(&config.ai_model);

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());
    let mut last_err = String::new();
    let mut gemini_text: Option<String> = None;
    
    for model in &fallback_models {
        // Проверяем блокировку модели по времени разблокировки
        if is_model_locked(model) {
            last_err = format!("Модель {} временно заблокирована из-за 429", model);
            continue;
        }

        let url = format!(
            "https://generativelanguage.googleapis.com/v1beta/models/{}:generateContent?key={}",
            model, api_key
        );

        match client.post(&url).json(&request_payload).send().await {
            Err(e) => {
                last_err = format!("Сетевая ошибка для {}: {}", model, e);
                continue;
            }
            Ok(res) => {
                let status = res.status();
                if status.as_u16() == 429 {
                    let err_text = res.text().await.unwrap_or_default();
                    let delay = record_model_failure(model, 429, &err_text);
                    last_err = format!("Модель {} заблокирована (429) на {:?}", model, delay);
                    continue;
                }
                if !status.is_success() {
                    let err_text = res.text().await.unwrap_or_default();
                    last_err = format!("Ошибка {} для {}: {}", status, model, err_text);
                    if status.as_u16() == 404
                        || status.as_u16() == 400
                        || err_text.contains("RESOURCE_EXHAUSTED")
                        || err_text.contains("quota")
                    {
                        record_model_failure(model, status.as_u16(), &err_text);
                    }
                    continue;
                }
                match res.json::<GeminiResponse>().await {
                    Err(e) => {
                        last_err = format!("Парсинг ответа для {}: {}", model, e);
                        continue;
                    }
                    Ok(gr) => {
                        let mut found = false;
                        if let Some(cands) = gr.candidates {
                            for cand in cands {
                                if let Some(content) = cand.content {
                                    if let Some(parts) = content.parts {
                                        for part in parts {
                                            if let Some(text) = part.text {
                                                if !text.trim().is_empty() {
                                                    gemini_text = Some(text);
                                                    found = true;
                                                    break;
                                                }
                                            }
                                        }
                                    }
                                }
                                if found { break; }
                            }
                        }
                        if !found {
                            last_err = format!("Пустой ответ кандидатов от {}", model);
                        } else {
                            record_model_success(model);
                            break;
                        }
                    }
                }
            }
        }
    }
    
    let raw_json = match gemini_text {
        None => return Err(format!("Все модели ИИ недоступны. Последняя ошибка: {}", last_err)),
        Some(txt) => txt,
    };
    
    // Очищаем от markdown разметки типа ```json ... ```
    let mut cleaned = raw_json.trim().to_string();
    if cleaned.starts_with("```") {
        if let Some(first_newline) = cleaned.find('\n') {
            cleaned = cleaned[first_newline..].to_string();
        }
        if cleaned.ends_with("```") {
            cleaned.truncate(cleaned.len() - 3);
        }
        cleaned = cleaned.trim().to_string();
    }
    
    // Парсим ответ в JSON
    let parsed: serde_json::Value = serde_json::from_str(&cleaned)
        .map_err(|e| format!("Ошибка парсинга JSON от Gemini: {}. Исходный текст: {}", e, cleaned))?;
        
    // Пересчитываем нормализованные координаты в локальные пиксели оверлея
    let mut sentences_out = Vec::new();
    
    if let Some(sentences) = parsed["sentences"].as_array() {
        for sentence in sentences {
            let sentence_text = sentence["text"].as_str().unwrap_or("").to_string();
            let mut words_out = Vec::new();
            
            if let Some(words) = sentence["words"].as_array() {
                for word in words {
                    let word_text = word["text"].as_str().unwrap_or("").to_string();
                    if let Some(box_arr) = word["box"].as_array() {
                        if box_arr.len() == 4 {
                            let ymin = box_arr[0].as_f64().unwrap_or(0.0);
                            let xmin = box_arr[1].as_f64().unwrap_or(0.0);
                            let ymax = box_arr[2].as_f64().unwrap_or(0.0);
                            let xmax = box_arr[3].as_f64().unwrap_or(0.0);
                            
                            // Пересчет координат [0, 1000] в абсолютные физические на экране
                            let phys_crop_x = monitor_x + crop_x as i32;
                            let phys_crop_y = monitor_y + crop_y as i32;

                            let wx_rel = (xmin / 1000.0) * (crop_w as f64);
                            let wy_rel = (ymin / 1000.0) * (crop_h as f64);
                            let ww_rel = ((xmax - xmin) / 1000.0) * (crop_w as f64);
                            let wh_rel = ((ymax - ymin) / 1000.0) * (crop_h as f64);

                            let wx_abs = phys_crop_x as f64 + wx_rel;
                            let wy_abs = phys_crop_y as f64 + wy_rel;
                            
                            words_out.push(serde_json::json!({
                                "text": word_text,
                                "x": wx_abs.round() as i32,
                                "y": wy_abs.round() as i32,
                                "w": ww_rel.round() as i32,
                                "h": wh_rel.round() as i32
                            }));
                        }
                    }
                }
            }
            
            sentences_out.push(serde_json::json!({
                "text": sentence_text,
                "words": words_out
            }));
        }
    }
    
    Ok(serde_json::json!({
        "sentences": sentences_out
    }))
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct OcrWordInfo {
    text: String,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
}

#[cfg(target_os = "windows")]
fn recognize_bitmap(
    ocr_engine: &windows::Media::Ocr::OcrEngine,
    software_bitmap: &windows::Graphics::Imaging::SoftwareBitmap,
) -> Result<Vec<OcrWordInfo>, String> {
    let ocr_result = ocr_engine.RecognizeAsync(software_bitmap).map_err(|e| e.to_string())?.get()
        .map_err(|e| format!("Ошибка распознавания Windows OCR: {}", e))?;
        
    let mut words = Vec::new();
    let lines = ocr_result.Lines().map_err(|e| e.to_string())?;
    for line in lines {
        let line_words = line.Words().map_err(|e| e.to_string())?;
        for word in line_words {
            let text = word.Text().map_err(|e| e.to_string())?.to_string();
            let rect = word.BoundingRect().map_err(|e| e.to_string())?;
            words.push(OcrWordInfo {
                text,
                x: rect.X,
                y: rect.Y,
                width: rect.Width,
                height: rect.Height,
            });
        }
    }
    Ok(words)
}

fn has_extended_chars(s: &str) -> bool {
    s.chars().any(|c| {
        ('\u{0400}'..='\u{04FF}').contains(&c) || // Кириллица
        ('\u{0600}'..='\u{06FF}').contains(&c) || // Арабское письмо
        ('\u{4E00}'..='\u{9FFF}').contains(&c) || // CJK иероглифы
        ('\u{00C0}'..='\u{00FF}').contains(&c) || // Latin-1 Supplement (умлауты, акценты)
        ('\u{0100}'..='\u{017F}').contains(&c)    // Latin Extended-A
    })
}

fn select_best_word(w1: &OcrWordInfo, lang1: &str, w2: &OcrWordInfo, lang2: &str) -> OcrWordInfo {
    let ext1 = has_extended_chars(&w1.text);
    let ext2 = has_extended_chars(&w2.text);

    // 1. Если один вариант содержит национальные спецсимволы (кириллицу, арабский, умлауты, иероглифы), а второй нет
    if ext1 && !ext2 {
        return w1.clone();
    }
    if ext2 && !ext1 {
        return w2.clone();
    }

    // 2. Если оба содержат или оба не содержат (чистый ASCII):
    // Отдаем приоритет английскому движку
    let is_en1 = lang1.to_lowercase().contains("en");
    let is_en2 = lang2.to_lowercase().contains("en");
    if is_en1 && !is_en2 {
        return w1.clone();
    }
    if is_en2 && !is_en1 {
        return w2.clone();
    }

    // 3. Выбираем слово, которое длиннее
    if w1.text.len() >= w2.text.len() {
        w1.clone()
    } else {
        w2.clone()
    }
}

fn merge_two_ocr_results(
    words_a: Vec<OcrWordInfo>,
    lang_a: &str,
    words_b: Vec<OcrWordInfo>,
    lang_b: &str,
) -> Vec<OcrWordInfo> {
    let mut merged = Vec::new();
    let mut b_used = vec![false; words_b.len()];

    for w_a in words_a {
        let mut found_match_idx = None;
        for (idx, w_b) in words_b.iter().enumerate() {
            if b_used[idx] {
                continue;
            }
            // Вычисляем пересечение BoundingRect
            let ax1 = w_a.x;
            let ay1 = w_a.y;
            let ax2 = w_a.x + w_a.width;
            let ay2 = w_a.y + w_a.height;

            let bx1 = w_b.x;
            let by1 = w_b.y;
            let bx2 = w_b.x + w_b.width;
            let by2 = w_b.y + w_b.height;

            let overlap_x1 = ax1.max(bx1);
            let overlap_y1 = ay1.max(by1);
            let overlap_x2 = ax2.min(bx2);
            let overlap_y2 = ay2.min(by2);

            let overlap_w = overlap_x2 - overlap_x1;
            let overlap_h = overlap_y2 - overlap_y1;

            if overlap_w > 0.0 && overlap_h > 0.0 {
                let overlap_area = overlap_w * overlap_h;
                let area_a = w_a.width * w_a.height;
                let area_b = w_b.width * w_b.height;
                let min_area = area_a.min(area_b);
                
                if overlap_area > 0.4 * min_area {
                    found_match_idx = Some(idx);
                    break;
                }
            }
        }

        if let Some(idx) = found_match_idx {
            b_used[idx] = true;
            let w_b = &words_b[idx];
            merged.push(select_best_word(&w_a, lang_a, w_b, lang_b));
        } else {
            merged.push(w_a);
        }
    }

    for (idx, w_b) in words_b.into_iter().enumerate() {
        if !b_used[idx] {
            merged.push(w_b);
        }
    }

    merged
}

fn sort_ocr_words(mut words: Vec<OcrWordInfo>) -> Vec<OcrWordInfo> {
    if words.is_empty() {
        return words;
    }
    // 1. Сортируем по Y центра
    words.sort_by(|a, b| {
        let ay = a.y + a.height / 2.0;
        let by = b.y + b.height / 2.0;
        ay.partial_cmp(&by).unwrap_or(std::cmp::Ordering::Equal)
    });

    // 2. Группируем в строки
    let mut lines: Vec<Vec<OcrWordInfo>> = Vec::new();
    for w in words {
        let cy = w.y + w.height / 2.0;
        let mut added = false;
        for line in &mut lines {
            let line_cy = line.iter().map(|word| word.y + word.height / 2.0).sum::<f32>() / line.len() as f32;
            let line_h = line.iter().map(|word| word.height).sum::<f32>() / line.len() as f32;
            if (cy - line_cy).abs() < line_h * 0.8 {
                line.push(w.clone());
                added = true;
                break;
            }
        }
        if !added {
            lines.push(vec![w]);
        }
    }

    // 3. Сортируем слова внутри каждой строки по X
    for line in &mut lines {
        line.sort_by(|a, b| a.x.partial_cmp(&b.x).unwrap_or(std::cmp::Ordering::Equal));
    }

    // 4. Сортируем строки по Y
    lines.sort_by(|a, b| {
        let ay = a.iter().map(|w| w.y + w.height / 2.0).sum::<f32>() / a.len() as f32;
        let by = b.iter().map(|w| w.y + w.height / 2.0).sum::<f32>() / b.len() as f32;
        ay.partial_cmp(&by).unwrap_or(std::cmp::Ordering::Equal)
    });

    // 5. Собираем в плоский список
    lines.into_iter().flatten().collect()
}

#[cfg(target_os = "windows")]
async fn run_windows_ocr(png_bytes: &[u8]) -> Result<Vec<OcrWordInfo>, String> {
    use windows::Storage::Streams::InMemoryRandomAccessStream;
    use windows::Storage::Streams::DataWriter;
    use windows::Graphics::Imaging::BitmapDecoder;
    use windows::Media::Ocr::OcrEngine;

    let stream = InMemoryRandomAccessStream::new()
        .map_err(|e| format!("Ошибка создания WinRT Stream: {}", e))?;
    
    let writer = DataWriter::CreateDataWriter(&stream)
        .map_err(|e| format!("Ошибка создания DataWriter: {}", e))?;
    
    writer.WriteBytes(png_bytes)
        .map_err(|e| format!("Ошибка записи байт: {}", e))?;
        
    writer.StoreAsync().map_err(|e| e.to_string())?.get()
        .map_err(|e| format!("Ошибка сохранения потока DataWriter: {}", e))?;
        
    writer.FlushAsync().map_err(|e| e.to_string())?.get()
        .map_err(|e| format!("Ошибка сброса буфера DataWriter: {}", e))?;
        
    stream.Seek(0)
        .map_err(|e| format!("Ошибка перемотки потока: {}", e))?;
        
    let decoder = BitmapDecoder::CreateAsync(&stream).map_err(|e| e.to_string())?.get()
        .map_err(|e| format!("Ошибка создания BitmapDecoder: {}", e))?;
        
    let software_bitmap = decoder.GetSoftwareBitmapAsync().map_err(|e| e.to_string())?.get()
        .map_err(|e| format!("Ошибка декодирования SoftwareBitmap: {}", e))?;
        
    // Опрашиваем все доступные языки OCR в системе
    let mut lang_tags = Vec::new();
    if let Ok(langs) = OcrEngine::AvailableRecognizerLanguages() {
        if let Ok(size) = langs.Size() {
            for i in 0..size {
                if let Ok(lang) = langs.GetAt(i) {
                    if let Ok(tag) = lang.LanguageTag() {
                        lang_tags.push(tag.to_string());
                    }
                }
            }
        }
    }

    let mut all_words_by_lang = Vec::new();

    if lang_tags.is_empty() {
        if let Ok(default_engine) = OcrEngine::TryCreateFromUserProfileLanguages() {
            if let Ok(w) = recognize_bitmap(&default_engine, &software_bitmap) {
                all_words_by_lang.push(("default".to_string(), w));
            }
        }
    } else {
        // Ограничиваем первыми 3 языками для скорости
        for tag in lang_tags.into_iter().take(3) {
            use windows::Globalization::Language;
            if let Ok(lang) = Language::CreateLanguage(&tag.clone().into()) {
                if let Ok(engine) = OcrEngine::TryCreateFromLanguage(&lang) {
                    if let Ok(w) = recognize_bitmap(&engine, &software_bitmap) {
                        all_words_by_lang.push((tag, w));
                    }
                }
            }
        }
    }

    let mut merged_words = Vec::new();
    if !all_words_by_lang.is_empty() {
        let (first_lang, first_words) = all_words_by_lang.remove(0);
        merged_words = first_words;
        let mut current_lang = first_lang;

        for (next_lang, next_words) in all_words_by_lang {
            merged_words = merge_two_ocr_results(merged_words, &current_lang, next_words, &next_lang);
            if next_lang.to_lowercase().contains("en") {
                current_lang = next_lang;
            }
        }
    }

    Ok(sort_ocr_words(merged_words))
}

#[cfg(not(target_os = "windows"))]
async fn run_windows_ocr(_png_bytes: &[u8]) -> Result<Vec<OcrWordInfo>, String> {
    Err("Windows OCR поддерживается только на ОС Windows".to_string())
}

#[tauri::command]
async fn process_ocr_hybrid(
    app_handle: tauri::AppHandle,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
) -> Result<serde_json::Value, String> {
    // 1. Поиск монитора и захват скриншота
    let center_x = x + (width as i32) / 2;
    let center_y = y + (height as i32) / 2;
    
    // Скрываем окно оверлея
    if let Some(w) = app_handle.get_webview_window("ocr") {
        let _ = w.hide();
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    }
    
    let capture_res = (|| -> Result<(image::RgbaImage, f32, i32, i32), String> {
        let monitor = xcap::Monitor::from_point(center_x, center_y)
            .map_err(|e| format!("Не удалось найти монитор в точке ({}, {}): {}", center_x, center_y, e))?;
            
        let screenshot = monitor.capture_image()
            .map_err(|e| format!("Ошибка захвата экрана: {}", e))?;
            
        let scale = monitor.scale_factor().map_err(|e| e.to_string())?;
        let monitor_x = monitor.x().map_err(|e| e.to_string())?;
        let monitor_y = monitor.y().map_err(|e| e.to_string())?;
        
        Ok((screenshot, scale, monitor_x, monitor_y))
    })();

    // Показываем окно оверлея обратно
    if let Some(w) = app_handle.get_webview_window("ocr") {
        let _ = w.show();
        let _ = w.set_always_on_top(true);
    }

    let (screenshot, _scale, monitor_x, monitor_y) = capture_res?;
    
    let local_x = x - monitor_x;
    let local_y = y - monitor_y;
    
    let phys_x = local_x.max(0) as u32;
    let phys_y = local_y.max(0) as u32;
    let phys_w = width;
    let phys_h = height;
    
    let img_w = screenshot.width();
    let img_h = screenshot.height();
    
    let crop_x = phys_x.min(img_w);
    let crop_y = phys_y.min(img_h);
    let crop_w = phys_w.min(img_w - crop_x);
    let crop_h = phys_h.min(img_h - crop_y);
    
    if crop_w == 0 || crop_h == 0 {
        return Err("Размер области захвата равен нулю".to_string());
    }
    
    // Обрезка
    let cropped = image::imageops::crop_imm(&screenshot, crop_x, crop_y, crop_w, crop_h).to_image();
    
    // Кодирование в PNG
    let mut png_bytes = Vec::new();
    cropped.write_to(&mut std::io::Cursor::new(&mut png_bytes), image::ImageFormat::Png)
        .map_err(|e| format!("Ошибка сжатия PNG: {}", e))?;
        
    // Запускаем локальный Windows OCR
    let words = run_windows_ocr(&png_bytes).await?;
    
    if words.is_empty() {
        return Ok(serde_json::json!({ "sentences": [] }));
    }
    
    // Формируем плоский текст для Gemini (просто склеиваем слова через пробел)
    let mut ocr_flat_text = String::new();
    for w in &words {
        ocr_flat_text.push_str(&w.text);
        ocr_flat_text.push(' ');
    }
    
    // Запрос к Gemini (текстовый) для разбивки на предложения
    let config = load_config_internal(&app_handle)?;
    let api_key = config.api_key.trim().to_string();
    if api_key.is_empty() {
        return Err("API ключ Gemini пуст в конфигурации".to_string());
    }
    
    let prompt = r#"Ты — помощник по сегментации текста.
Тебе дан сырой текст, полученный в результате распознавания экрана (OCR). Раздели этот текст на правильные, грамматически и логически связные предложения.
Игнорируй случайный мусор (например, битые символы распознавания), но объединяй слова, которые логически составляют одну фразу или предложение.

Формат ответа — СТРОГО JSON без markdown (без ```json, без пояснений):
{
  "sentences": [
    "Первое предложение",
    "Второе предложение"
  ]
}

Правила:
1. Не придумывай новые слова, не изменяй окончания слов, используй только те, что даны в тексте.
2. Каждое предложение должно быть грамматически полным и правильным.
3. Сохраняй исходную пунктуацию в конце предложений (точки, знаки восклицания, вопросы).
4. СТРОГО ЗАПРЕЩЕНО объединять в одно предложение строки, разделенные переносом строки (\n), если они не являются непосредственным грамматическим продолжением друг друга.
5. Технические логи (например, "Worked for 38s", "Worked for 46s"), служебные сообщения, заголовки и пункты списков ДОЛЖНЫ быть выделены в отдельные предложения. Никогда не склеивай их с основным текстом.
6. Если в тексте встречается точка (.), восклицательный (!) или вопросительный (?) знак, за которым следует новое предложение с заглавной буквы (даже на той же строке), СТРОГО разделяй их на разные предложения.
7. Никогда не выделяй текст в скобках в конце предложения в отдельное предложение, если завершающий знак препинания (точка/вопрос/восклицание) стоит после закрывающей скобки. Текст в скобках должен оставаться частью основного предложения."#;

    let request_payload = serde_json::json!({
        "contents": [{
            "parts": [
                {"text": format!("{}\n\nТекст для разделения:\n{}", prompt, ocr_flat_text)}
            ]
        }],
        "generationConfig": {
            "temperature": 0.1,
            "responseMimeType": "application/json"
        }
    });

    let fallback_models = build_audio_capable_models(&config.ai_model);

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());
    let mut last_err = String::new();
    let mut gemini_response_text: Option<String> = None;
    
    for model in &fallback_models {
        if is_model_locked(model) {
            last_err = format!("Модель {} заблокирована", model);
            continue;
        }

        let url = format!(
            "https://generativelanguage.googleapis.com/v1beta/models/{}:generateContent?key={}",
            model, api_key
        );

        match client.post(&url).json(&request_payload).send().await {
            Err(e) => {
                last_err = format!("Ошибка сети для {}: {}", model, e);
                continue;
            }
            Ok(res) => {
                let status = res.status();
                if status.as_u16() == 429 {
                    let err_text = res.text().await.unwrap_or_default();
                    let delay = record_model_failure(model, 429, &err_text);
                    last_err = format!("Модель {} 429 ({:?})", model, delay);
                    continue;
                }
                if !status.is_success() {
                    let err_text = res.text().await.unwrap_or_default();
                    last_err = format!("Код {} от {}: {}", status, model, err_text);
                    if status.as_u16() == 404
                        || status.as_u16() == 400
                        || err_text.contains("RESOURCE_EXHAUSTED")
                        || err_text.contains("quota")
                    {
                        record_model_failure(model, status.as_u16(), &err_text);
                    }
                    continue;
                }
                match res.json::<GeminiResponse>().await {
                    Err(e) => {
                        last_err = format!("Ошибка парсинга JSON для {}: {}", model, e);
                        continue;
                    }
                    Ok(gr) => {
                        let mut found = false;
                        if let Some(cands) = gr.candidates {
                            for cand in cands {
                                if let Some(content) = cand.content {
                                    if let Some(parts) = content.parts {
                                        for part in parts {
                                            if let Some(text) = part.text {
                                                if !text.trim().is_empty() {
                                                    gemini_response_text = Some(text);
                                                    found = true;
                                                    break;
                                                }
                                            }
                                        }
                                    }
                                }
                                if found { break; }
                            }
                        }
                        if found {
                            record_model_success(model);
                            break;
                        }
                    }
                }
            }
        }
    }

    let raw_json = match gemini_response_text {
        None => return Err(format!("Все модели ИИ недоступны. Последняя ошибка: {}", last_err)),
        Some(txt) => txt,
    };

    let mut cleaned = raw_json.trim().to_string();
    if cleaned.starts_with("```") {
        if let Some(first_newline) = cleaned.find('\n') {
            cleaned = cleaned[first_newline..].to_string();
        }
        if cleaned.ends_with("```") {
            cleaned.truncate(cleaned.len() - 3);
        }
        cleaned = cleaned.trim().to_string();
    }

    // Парсим результат от Gemini
    let parsed: serde_json::Value = serde_json::from_str(&cleaned)
        .map_err(|e| format!("Ошибка парсинга JSON от Gemini: {}. Ответ: {}", e, cleaned))?;

    // Получаем список предложений из ответа Gemini
    let mut sentences_vec = Vec::new();
    if let Some(arr) = parsed["sentences"].as_array() {
        for val in arr {
            if let Some(s) = val.as_str() {
                sentences_vec.push(s.to_string());
            }
        }
    }

    if sentences_vec.is_empty() {
        return Ok(serde_json::json!({ "sentences": [] }));
    }

    let phys_crop_x = monitor_x + crop_x as i32;
    let phys_crop_y = monitor_y + crop_y as i32;

    let sentences_out = format_sentences_with_words(&sentences_vec, &words, phys_crop_x, phys_crop_y);

    Ok(serde_json::json!({
        "sentences": sentences_out
    }))
}

// ─── Asynchronous Three-Phase OCR Scan (start_ocr_scan_async) ────────────────

async fn call_gemini_text_api(
    app_handle: &tauri::AppHandle,
    api_key: &str,
    primary_model: &str,
    prompt: &str,
    text: &str,
) -> Result<(Vec<String>, String), String> {
    let fallback_models = build_audio_capable_models(primary_model);

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(12))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());

    let request_payload = serde_json::json!({
        "contents": [{
            "parts": [
                {"text": format!("{}\n\nТекст для разделения:\n{}", prompt, text)}
            ]
        }],
        "generationConfig": {
            "temperature": 0.1,
            "responseMimeType": "application/json"
        }
    });

    let mut last_err = String::new();
    let mut gemini_response_text = None;
    let mut used_model_info = String::new();

    for model in &fallback_models {
        if is_model_locked(model) {
            last_err = format!("Модель {} заблокирована", model);
            continue;
        }

        // Проверяем локальные лимиты RPM/RPD перед запросом
        let (rpm, rpd) = match check_and_record_rate_limit(model) {
            Ok((rpm, rpd)) => (rpm, rpd),
            Err(err_msg) => {
                last_err = format!("Модель {} пропущена ({})", model, err_msg);
                let _ = app_handle.emit("ocr-status-update", format!("⚠️ Пропущена {}: {}. Переключаю...", model, err_msg));
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                continue;
            }
        };

        let (max_rpm_label, max_rpd_label) = match model.as_str() {
            "gemini-2.5-pro" => (5, 34),
            "gemini-2.5-flash" => (10, 250),
            "gemini-2.5-flash-lite" => (15, 1000),
            "gemini-2.0-flash" => (15, 1500),
            "gemini-2.0-flash-lite" => (30, 1500),
            "gemini-1.5-flash" => (15, 1500),
            "gemini-1.5-pro" => (2, 58),
            _ => {
                if model.contains("lite") { (30, 1500) }
                else if model.contains("pro") { (3, 58) }
                else { (15, 1500) }
            }
        };

        let _ = app_handle.emit(
            "ocr-status-update",
            format!("⏳ Попытка ИИ: {} (минута {}/{}, день {}/{})...", model, rpm, max_rpm_label, rpd, max_rpd_label)
        );

        let url = format!(
            "https://generativelanguage.googleapis.com/v1beta/models/{}:generateContent?key={}",
            model, api_key
        );

        match client.post(&url).json(&request_payload).send().await {
            Err(e) => {
                last_err = format!("Ошибка сети для {}: {}", model, e);
                let _ = app_handle.emit("ocr-status-update", format!("⚠️ Ошибка сети {}. Ожидание 1с...", model));
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                continue;
            }
            Ok(res) => {
                let status = res.status();
                if status.as_u16() == 429 {
                    let err_text = res.text().await.unwrap_or_default();
                    record_model_failure(model, 429, &err_text);
                    last_err = format!("Модель {} 429", model);
                    let _ = app_handle.emit("ocr-status-update", format!("⚠️ Сбой {} (429). Ожидание 1с перед следующей попыткой...", model));
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                    continue;
                }
                if !status.is_success() {
                    let err_text = res.text().await.unwrap_or_default();
                    last_err = format!("Код {} от {}: {}", status, model, err_text);
                    let _ = app_handle.emit("ocr-status-update", format!("⚠️ Сбой {} ({}). Ожидание 1с...", model, status));
                    if status.as_u16() == 404
                        || status.as_u16() == 400
                        || err_text.contains("RESOURCE_EXHAUSTED")
                        || err_text.contains("quota")
                    {
                        record_model_failure(model, status.as_u16(), &err_text);
                    }
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                    continue;
                }
                match res.json::<GeminiResponse>().await {
                    Err(e) => {
                        last_err = format!("Ошибка парсинга JSON для {}: {}", model, e);
                        continue;
                    }
                    Ok(gr) => {
                        let mut found = false;
                        if let Some(cands) = gr.candidates {
                            for cand in cands {
                                if let Some(content) = cand.content {
                                    if let Some(parts) = content.parts {
                                        for part in parts {
                                            if let Some(txt) = part.text {
                                                if !txt.trim().is_empty() {
                                                    gemini_response_text = Some(txt);
                                                    used_model_info = format!("{} (RPM: {}/15)", model, rpm);
                                                    found = true;
                                                    break;
                                                }
                                            }
                                        }
                                    }
                                }
                                if found { break; }
                            }
                        }
                        if found {
                            record_model_success(model);
                            break;
                        }
                    }
                }
            }
        }
    }

    let raw_json = gemini_response_text.ok_or_else(|| format!("Все модели недоступны. Последняя ошибка: {}", last_err))?;
    let mut cleaned = raw_json.trim().to_string();
    if cleaned.starts_with("```") {
        if let Some(first_newline) = cleaned.find('\n') {
            cleaned = cleaned[first_newline..].to_string();
        }
        if cleaned.ends_with("```") {
            cleaned.truncate(cleaned.len() - 3);
        }
        cleaned = cleaned.trim().to_string();
    }

    let parsed: serde_json::Value = serde_json::from_str(&cleaned)
        .map_err(|e| format!("Ошибка парсинга JSON от Gemini: {}. Ответ: {}", e, cleaned))?;

    let mut sentences_vec = Vec::new();
    if let Some(arr) = parsed["sentences"].as_array() {
        for val in arr {
            if let Some(s) = val.as_str() {
                sentences_vec.push(s.to_string());
            }
        }
    }

    Ok((sentences_vec, used_model_info))
}

async fn call_gemini_vision_api(
    api_key: &str,
    primary_model: &str,
    prompt: &str,
    base64_image: &str,
) -> Result<serde_json::Value, String> {
    let fallback_models = build_audio_capable_models(primary_model);

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());

    let request_payload = serde_json::json!({
        "contents": [{
            "parts": [
                {"text": prompt.to_string()},
                {
                    "inlineData": {
                        "mimeType": "image/png",
                        "data": base64_image.to_string()
                    }
                }
            ]
        }],
        "generationConfig": {
            "temperature": 0.1,
            "responseMimeType": "application/json"
        }
    });

    let mut last_err = String::new();
    let mut gemini_response_text = None;

    for model in &fallback_models {
        {
            let locks = MODEL_LOCKS.lock().unwrap();
            if let Some(unlock_time) = locks.get(model) {
                if std::time::Instant::now() < *unlock_time {
                    last_err = format!("Модель {} заблокирована", model);
                    continue;
                }
            }
        }

        let url = format!(
            "https://generativelanguage.googleapis.com/v1beta/models/{}:generateContent?key={}",
            model, api_key
        );

        match client.post(&url).json(&request_payload).send().await {
            Err(e) => {
                last_err = format!("Ошибка сети для {}: {}", model, e);
                let unlock_time = std::time::Instant::now() + std::time::Duration::from_secs(60);
                {
                    let mut locks = MODEL_LOCKS.lock().unwrap();
                    locks.insert(model.clone(), unlock_time);
                }
                continue;
            }
            Ok(res) => {
                let status = res.status();
                if status.as_u16() == 429 {
                    let unlock_time = std::time::Instant::now() + std::time::Duration::from_secs(60);
                    {
                        let mut locks = MODEL_LOCKS.lock().unwrap();
                        locks.insert(model.clone(), unlock_time);
                    }
                    last_err = format!("Модель {} 429", model);
                    continue;
                }
                if !status.is_success() {
                    let err_text = res.text().await.unwrap_or_default();
                    last_err = format!("Код {} от {}: {}", status, model, err_text);
                    let unlock_time = std::time::Instant::now() + std::time::Duration::from_secs(60);
                    {
                        let mut locks = MODEL_LOCKS.lock().unwrap();
                        locks.insert(model.clone(), unlock_time);
                    }
                    continue;
                }
                match res.json::<GeminiResponse>().await {
                    Err(e) => {
                        last_err = format!("Ошибка парсинга JSON для {}: {}", model, e);
                        continue;
                    }
                    Ok(gr) => {
                        let mut found = false;
                        if let Some(cands) = gr.candidates {
                            for cand in cands {
                                if let Some(content) = cand.content {
                                    if let Some(parts) = content.parts {
                                        for part in parts {
                                            if let Some(txt) = part.text {
                                                if !txt.trim().is_empty() {
                                                    gemini_response_text = Some(txt);
                                                    found = true;
                                                    break;
                                                }
                                            }
                                        }
                                    }
                                }
                                if found { break; }
                            }
                        }
                        if found {
                            if let Ok(mut last_model_lock) = LAST_WORKING_MODEL.lock() {
                                *last_model_lock = Some(model.clone());
                            }
                            break;
                        }
                    }
                }
            }
        }
    }

    let raw_json = gemini_response_text.ok_or_else(|| format!("Все модели недоступны. Последняя ошибка: {}", last_err))?;
    let mut cleaned = raw_json.trim().to_string();
    if cleaned.starts_with("```") {
        if let Some(first_newline) = cleaned.find('\n') {
            cleaned = cleaned[first_newline..].to_string();
        }
        if cleaned.ends_with("```") {
            cleaned.truncate(cleaned.len() - 3);
        }
        cleaned = cleaned.trim().to_string();
    }

    let parsed: serde_json::Value = serde_json::from_str(&cleaned)
        .map_err(|e| format!("Ошибка парсинга JSON от Gemini Vision: {}. Ответ: {}", e, cleaned))?;

    Ok(parsed)
}

struct OcrLineInfo {
    text: String,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    avg_word_height: f32,
    text_start_x: f32,
}

fn split_text_into_sentences(text: &str) -> Vec<String> {
    if text.trim().is_empty() {
        return Vec::new();
    }
    let mut sentences = Vec::new();
    let mut current = String::new();
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    
    while i < chars.len() {
        let c = chars[i];
        current.push(c);
        
        let is_terminal = c == '.' || c == '!' || c == '?';
        let mut should_split = false;
        
        if is_terminal {
            // Проверяем, не является ли это сокращением (например, "сокр.", "т.д.", "lib.rs")
            let is_abbreviation = {
                let prev_words: Vec<&str> = current.split_whitespace().collect();
                if let Some(&last_word) = prev_words.last() {
                    let clean = last_word.to_lowercase().trim_matches(|ch: char| !ch.is_alphabetic()).to_string();
                    clean == "vs" || clean == "rs" || clean == "mr" || clean == "ms" || clean == "dr" || clean == "eg" || clean == "ie" || clean == "lib"
                } else {
                    false
                }
            };
            
            if !is_abbreviation {
                // За точкой может следовать закрывающая скобка или кавычка
                let mut next_idx = i + 1;
                while next_idx < chars.len() && (chars[next_idx] == ')' || chars[next_idx] == ']' || chars[next_idx] == '"' || chars[next_idx] == '\'' || chars[next_idx] == '»') {
                    current.push(chars[next_idx]);
                    next_idx += 1;
                }
                i = next_idx - 1; // сдвигаем указатель
                
                // Теперь ищем следующий непробельный символ
                let mut check_idx = next_idx;
                while check_idx < chars.len() && chars[check_idx].is_whitespace() {
                    check_idx += 1;
                }
                
                if check_idx < chars.len() {
                    let next_char = chars[check_idx];
                    // Если следующий символ — заглавная буква, начинаем новое предложение
                    if next_char.is_uppercase() || next_char.is_ascii_digit() || next_char == '-' || next_char == '*' || next_char == '•' {
                        should_split = true;
                    }
                } else {
                    // Конец текста
                    should_split = true;
                }
            }
        }
        
        if should_split {
            let trimmed = current.trim().to_string();
            if !trimmed.is_empty() {
                sentences.push(trimmed);
            }
            current.clear();
        }
        
        i += 1;
    }
    
    let trimmed = current.trim().to_string();
    if !trimmed.is_empty() {
        sentences.push(trimmed);
    }
    
    sentences
}

fn is_list_marker(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed == "-" || trimmed == "*" || trimmed == "•" || trimmed == "+" || trimmed == "—" {
        return true;
    }
    if trimmed.ends_with('.') || trimmed.ends_with(')') {
        let core = &trimmed[..trimmed.len() - 1];
        if !core.is_empty() && core.chars().all(|c| c.is_ascii_digit()) {
            return true;
        }
        if core.len() == 1 && core.chars().next().unwrap().is_alphabetic() {
            return true;
        }
    }
    false
}

fn starts_with_list_item_marker(text: &str) -> bool {
    let trimmed = text.trim_start();
    let Some(first_char) = trimmed.chars().next() else {
        return false;
    };

    if matches!(first_char, '*' | '-' | '+' | '•' | '—') {
        let rest = &trimmed[first_char.len_utf8()..];
        return rest.is_empty()
            || rest
                .chars()
                .next()
                .map(|c| c.is_whitespace())
                .unwrap_or(false);
    }

    if !first_char.is_ascii_digit() {
        return false;
    }

    let digit_count = trimmed
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .count();

    let after_digits = &trimmed[digit_count..];
    after_digits.starts_with('.') || after_digits.starts_with(')')
}

fn is_technical_log_line(text: &str) -> bool {
    const LOG_PREFIXES: &[&str] = &[
        "[TRACE]",
        "[DEBUG]",
        "[INFO]",
        "[WARN]",
        "[WARNING]",
        "[ERROR]",
        "[FATAL]",
        "TRACE:",
        "DEBUG:",
        "INFO:",
        "WARN:",
        "WARNING:",
        "ERROR:",
        "FATAL:",
    ];

    let uppercase = text.trim_start().to_ascii_uppercase();
    LOG_PREFIXES
        .iter()
        .any(|prefix| uppercase.starts_with(prefix))
}

fn ends_with_connector(text: &str) -> bool {
    const CONNECTORS: &[&str] = &[
        "и", "или", "а", "но", "да", "хотя", "что", "чтобы", "если", "как", "в", "на", "с",
        "у", "к", "под", "над", "за", "из", "от", "до", "без", "для", "о", "об", "обо", "при",
        "про", "and", "or", "but", "yet", "so", "for", "in", "on", "at", "with", "to", "of",
        "by", "about", "under", "over", "from", "into", "through", "after", "before", "between",
        "against", "during", "without", "because", "the", "a", "an", "is", "are", "was", "were",
        "be", "been", "has", "have", "had",
    ];

    let Some(last_word) = text.split_whitespace().last() else {
        return false;
    };

    let lowercase = last_word.to_lowercase();
    let clean_last = lowercase.trim_matches(|c: char| !c.is_alphabetic());
    CONNECTORS.contains(&clean_last)
}

fn clean_ends_with_terminal(text: &str) -> bool {
    let cleaned = text.trim_end_matches(|c: char| c.is_whitespace() || c.is_control() || c == '\u{200b}');
    cleaned.ends_with('.') 
        || cleaned.ends_with('?') 
        || cleaned.ends_with('!')
        || cleaned.ends_with(':')
        || cleaned.ends_with(';')
        || cleaned.ends_with('>')
}

fn is_valid_single_word_start(text: &str) -> bool {
    let lower = text.to_lowercase();
    matches!(lower.as_str(), "я" | "в" | "с" | "у" | "к" | "о" | "а" | "и" | "i" | "a")
}

fn build_fallback_sentences_from_words(words: &[OcrWordInfo]) -> Vec<String> {
    if words.is_empty() {
        return Vec::new();
    }
    let sorted = sort_ocr_words(words.to_vec());
    
    // 1. Группируем слова в строки по Y и горизонтальным зазорам
    let mut lines: Vec<Vec<OcrWordInfo>> = Vec::new();
    let mut current_line: Vec<OcrWordInfo> = Vec::new();
    
    if !sorted.is_empty() {
        let mut last_x = sorted[0].x;
        let mut last_w = sorted[0].width;
        
        for w in sorted {
            let mut is_new_line = false;
            
            if !current_line.is_empty() {
                let ref_h = current_line.iter()
                    .map(|word| word.height)
                    .fold(w.height, |a, b| a.max(b));
                
                let line_cy = current_line.iter()
                    .map(|word| word.y + word.height / 2.0)
                    .sum::<f32>() / current_line.len() as f32;
                
                let cy = w.y + w.height / 2.0;
                
                is_new_line = (cy - line_cy).abs() > ref_h * 0.8;
                
                if !is_new_line {
                    let gap_x = w.x - (last_x + last_w);
                    if gap_x > ref_h * 4.0 {
                        is_new_line = true;
                    }
                }
            }
            
            if is_new_line && !current_line.is_empty() {
                lines.push(current_line);
                current_line = Vec::new();
            }
            
            last_x = w.x;
            last_w = w.width;
            current_line.push(w);
        }
        if !current_line.is_empty() {
            lines.push(current_line);
        }
    }
    
    // Переводим строки в структурный вид с геометрией
    let mut text_lines: Vec<OcrLineInfo> = Vec::new();
    for line in lines {
        if line.is_empty() { continue; }
        
        let min_x = line.iter().map(|w| w.x).fold(f32::INFINITY, f32::min);
        let max_x = line.iter().map(|w| w.x + w.width).fold(f32::NEG_INFINITY, f32::max);
        let min_y = line.iter().map(|w| w.y).fold(f32::INFINITY, f32::min);
        let max_y = line.iter().map(|w| w.y + w.height).fold(f32::NEG_INFINITY, f32::max);
        
        let avg_word_height = line.iter().map(|w| w.height).sum::<f32>() / line.len() as f32;
        
        let mut text_start_x = min_x;
        if line.len() > 1 {
            if is_list_marker(&line[0].text) {
                text_start_x = line[1].x;
            }
        }
        
        let line_str = line.iter().map(|w| w.text.as_str()).collect::<Vec<&str>>().join(" ");
        let trimmed = line_str.trim().to_string();
        
        if !trimmed.is_empty() {
            text_lines.push(OcrLineInfo {
                text: trimmed,
                x: min_x,
                y: min_y,
                width: max_x - min_x,
                height: max_y - min_y,
                avg_word_height,
                text_start_x,
            });
        }
    }
    
    if text_lines.is_empty() {
        return Vec::new();
    }
    
    // 2. Объединяем строки в абзацы по геометрическим и грамматическим признакам
    let max_line_width = text_lines.iter().map(|l| l.width).fold(0.0_f32, f32::max);
    let mut paragraphs = Vec::new();
    let mut current_paragraph = text_lines[0].text.clone();
    let mut prev_line = &text_lines[0];
    
    for i in 1..text_lines.len() {
        let curr_line = &text_lines[i];
        
        let prev_trimmed = current_paragraph.trim();
        let curr_trimmed = curr_line.text.trim();
        
        if curr_trimmed.is_empty() {
            continue;
        }
        
        let last_char = prev_trimmed.chars().last().unwrap_or(' ');
        
        // Используем максимальную высоту пары для всех геометрических порогов.
        let pair_h = prev_line
            .avg_word_height
            .max(curr_line.avg_word_height)
            .max(1.0);
            
        let gap_y = curr_line.y - (prev_line.y + prev_line.height);
        
        let overlap_x = (prev_line.x + prev_line.width)
            .min(curr_line.x + curr_line.width)
            - prev_line.x.max(curr_line.x);
            
        let font_ratio = if curr_line.avg_word_height > f32::EPSILON {
            prev_line.avg_word_height / curr_line.avg_word_height
        } else {
            f32::INFINITY
        };
        
        let x_shift = (curr_line.text_start_x - prev_line.text_start_x).abs();
        
        // Жесткие причины разделения
        let vertical_hard_split = gap_y > pair_h * 2.2;
        let column_hard_split = overlap_x <= 0.0;
        let list_item_hard_split = starts_with_list_item_marker(curr_trimmed);
        let tech_log_hard_split = is_technical_log_line(curr_trimmed);
        
        let hard_split = vertical_hard_split
            || column_hard_split
            || list_item_hard_split
            || tech_log_hard_split;
            
        // Мягкие геометрические признаки
        let font_changed = font_ratio < 0.70 || font_ratio > 1.40;
        let x_shift_split = x_shift > pair_h * 3.0;
        let soft_geometry_split = font_changed || x_shift_split;
        
        // Грамматическое продолжение
        let words_curr: Vec<&str> = curr_trimmed.split_whitespace().collect();
        let mut is_lowercase_start = false;
        let mut starts_with_bracket = false;
        
        if !words_curr.is_empty() {
            let mut target_word = words_curr[0];
            
            // Если первое слово состоит из одного символа, и оно НЕ является валидным предлогом/местоимением,
            // и есть второе слово, то мы считаем первое слово иконкой/мусором и анализируем второе.
            if target_word.chars().count() == 1 
                && !is_valid_single_word_start(target_word) 
                && words_curr.len() > 1 
            {
                target_word = words_curr[1];
            }
            
            let first_alphabetic_char = target_word.chars().find(|c| c.is_alphabetic());
            is_lowercase_start = first_alphabetic_char
                .map(|c| c.is_lowercase())
                .unwrap_or(false);
                
            starts_with_bracket = target_word.starts_with('(')
                || target_word.starts_with('[')
                || target_word.starts_with('{')
                || target_word.starts_with('«')
                || target_word.starts_with('"')
                || target_word.starts_with('\'');
        }
        
        let prev_ends_with_terminal = clean_ends_with_terminal(prev_trimmed);
            
        let is_prev_line_long = prev_line.width >= max_line_width * 0.75
            && prev_line.width >= prev_line.avg_word_height * 12.0;
            
        // Если предыдущая строка длинная (заполнена по ширине) и не заканчивается точкой,
        // то даже начало с заглавной буквы при идеальной геометрии считается продолжением.
        let is_continuation_by_flow = !prev_ends_with_terminal 
            && is_prev_line_long 
            && !soft_geometry_split;
            
        let is_continuation = is_lowercase_start || starts_with_bracket || is_continuation_by_flow;
        let connector_continuation = ends_with_connector(prev_trimmed);
        let punctuation_continuation = matches!(
            last_char,
            ',' | '-' | '—' | '–' | '(' | '[' | '{'
        );
        let merge_by_grammar = connector_continuation || punctuation_continuation;
        
        let (merge, reason) = if hard_split {
            (false, "hard_split")
        } else if is_continuation {
            // Грамматическое продолжение отменяет все мягкие признаки.
            (true, "grammatical_continuation")
        } else if soft_geometry_split {
            (false, "soft_geometry_without_continuation")
        } else if merge_by_grammar {
            (true, "connector_or_punctuation")
        } else {
            (false, "no_merge_rule")
        };
        
        eprintln!(
            "[ocr-line-merge] merge={} reason={} prev={:?} curr={:?} gap_y={:.2} pair_h={:.2} overlap_x={:.2} font_ratio={:.2} x_shift={:.2} hard=[v:{} c:{} l:{} t:{}] soft=[f:{} x:{}] grammar=[l:{} b:{} conn:{} p:{}]",
            merge,
            reason,
            prev_trimmed,
            curr_trimmed,
            gap_y,
            pair_h,
            overlap_x,
            font_ratio,
            x_shift,
            vertical_hard_split,
            column_hard_split,
            list_item_hard_split,
            tech_log_hard_split,
            font_changed,
            x_shift_split,
            is_lowercase_start,
            starts_with_bracket,
            connector_continuation,
            punctuation_continuation,
        );
        
        if merge {
            if !current_paragraph.ends_with(' ') {
                current_paragraph.push(' ');
            }
            current_paragraph.push_str(curr_trimmed);
        } else {
            paragraphs.push(current_paragraph.trim().to_string());
            current_paragraph = curr_line.text.clone();
        }
        prev_line = curr_line;
    }
    
    if !current_paragraph.is_empty() {
        paragraphs.push(current_paragraph.trim().to_string());
    }
    
    // 3. Каждую склеенную область разбиваем по точкам на предложения
    let mut sentences = Vec::new();
    for p in paragraphs {
        let p_sentences = split_text_into_sentences(&p);
        sentences.extend(p_sentences);
    }
    
    sentences
}

fn build_multiline_text_from_words(words: &[OcrWordInfo]) -> String {
    if words.is_empty() {
        return String::new();
    }
    let sorted = sort_ocr_words(words.to_vec());
    let mut multiline_text = String::new();
    
    let mut current_line_words: Vec<&OcrWordInfo> = Vec::new();
    let mut last_x = sorted[0].x;
    let mut last_w = sorted[0].width;
    
    for w in &sorted {
        let mut is_new_line = false;
        if !current_line_words.is_empty() {
            let ref_h = current_line_words.iter()
                .map(|word| word.height)
                .fold(w.height, |a, b| a.max(b));
                
            let line_cy = current_line_words.iter()
                .map(|word| word.y + word.height / 2.0)
                .sum::<f32>() / current_line_words.len() as f32;
                
            let cy = w.y + w.height / 2.0;
            
            is_new_line = (cy - line_cy).abs() > ref_h * 0.8;
            if !is_new_line {
                let gap_x = w.x - (last_x + last_w);
                if gap_x > ref_h * 4.0 {
                    is_new_line = true;
                }
            }
        }
        
        if is_new_line && !multiline_text.is_empty() {
            if multiline_text.ends_with(' ') {
                multiline_text.pop();
            }
            multiline_text.push('\n');
            current_line_words.clear();
        }
        
        multiline_text.push_str(&w.text);
        multiline_text.push(' ');
        
        last_x = w.x;
        last_w = w.width;
        current_line_words.push(w);
    }
    
    multiline_text.trim().to_string()
}

fn clean_word(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

fn levenshtein_distance(s1: &str, s2: &str) -> usize {
    let v1: Vec<char> = s1.chars().collect();
    let v2: Vec<char> = s2.chars().collect();
    let len1 = v1.len();
    let len2 = v2.len();
    
    let mut dp = vec![vec![0; len2 + 1]; len1 + 1];
    for i in 0..=len1 { dp[i][0] = i; }
    for j in 0..=len2 { dp[0][j] = j; }
    
    for i in 1..=len1 {
        for j in 1..=len2 {
            if v1[i-1] == v2[j-1] {
                dp[i][j] = dp[i-1][j-1];
            } else {
                dp[i][j] = 1 + dp[i-1][j-1].min(dp[i-1][j].min(dp[i][j-1]));
            }
        }
    }
    dp[len1][len2]
}

fn is_fuzzy_match(w1: &str, w2: &str) -> bool {
    let clean_w1 = clean_word(w1);
    let clean_w2 = clean_word(w2);
    if clean_w1.is_empty() || clean_w2.is_empty() {
        return false;
    }
    if clean_w1 == clean_w2 {
        return true;
    }
    if clean_w1.contains(&clean_w2) || clean_w2.contains(&clean_w1) {
        return true;
    }
    let dist = levenshtein_distance(&clean_w1, &clean_w2);
    let max_len = clean_w1.len().max(clean_w2.len());
    if max_len > 4 {
        dist <= 2
    } else {
        dist <= 1
    }
}

fn format_sentences_with_words(
    sentences_vec: &[String],
    words: &[OcrWordInfo],
    phys_crop_x: i32,
    phys_crop_y: i32,
) -> Vec<serde_json::Value> {
    let sorted_words = sort_ocr_words(words.to_vec());
    let clean_words: Vec<String> = sorted_words.iter().map(|w| clean_word(&w.text)).collect();
    
    // Фаза 1: Точное и нечеткое сопоставление слов ИИ с исходными словами OCR (помечаем индексы предложений)
    let mut word_to_sentence = vec![None; sorted_words.len()];
    let mut w_idx = 0;

    for (s_idx, sentence_text) in sentences_vec.iter().enumerate() {
        let query_words: Vec<&str> = sentence_text.split_whitespace().collect();
        for qw in query_words {
            let clean_qw = clean_word(qw);
            if clean_qw.is_empty() {
                continue;
            }

            let search_limit = (w_idx + 12).min(sorted_words.len());
            let mut found_idx = None;

            for i in w_idx..search_limit {
                if clean_words[i] == clean_qw {
                    found_idx = Some(i);
                    break;
                }
            }

            if found_idx.is_none() {
                for i in w_idx..search_limit {
                    if is_fuzzy_match(&clean_words[i], &clean_qw) {
                        found_idx = Some(i);
                        break;
                    }
                }
            }

            if let Some(match_idx) = found_idx {
                word_to_sentence[match_idx] = Some(s_idx);
                w_idx = match_idx + 1;
            }
        }
    }

    // Фаза 2: Распределение несопоставленных слов по ближайшим соседям
    for i in 0..sorted_words.len() {
        if word_to_sentence[i].is_none() {
            // Ищем ближайшего левого сопоставленного соседа
            let mut left_neighbor = None;
            for l in (0..i).rev() {
                if let Some(s_idx) = word_to_sentence[l] {
                    left_neighbor = Some((l, s_idx));
                    break;
                }
            }

            // Ищем ближайшего правого сопоставленного соседа
            let mut right_neighbor = None;
            for r in (i + 1)..sorted_words.len() {
                if let Some(s_idx) = word_to_sentence[r] {
                    right_neighbor = Some((r, s_idx));
                    break;
                }
            }

            // Определяем, к какому соседу привязать слово
            let assigned_s_idx = match (left_neighbor, right_neighbor) {
                (Some((l, s_idx_l)), Some((r, s_idx_r))) => {
                    if s_idx_l == s_idx_r {
                        s_idx_l
                    } else {
                        // Оба соседа есть и они из разных предложений.
                        // Проверяем, на одной ли строке слово с левым или правым соседом.
                        let cy_i = sorted_words[i].y + sorted_words[i].height / 2.0;
                        let cy_l = sorted_words[l].y + sorted_words[l].height / 2.0;
                        let cy_r = sorted_words[r].y + sorted_words[r].height / 2.0;

                        let diff_l = (cy_i - cy_l).abs();
                        let diff_r = (cy_i - cy_r).abs();
                        let threshold_l = sorted_words[i].height.max(sorted_words[l].height) * 0.8;
                        let threshold_r = sorted_words[i].height.max(sorted_words[r].height) * 0.8;

                        if diff_l < threshold_l && diff_r >= threshold_r {
                            s_idx_l
                        } else if diff_r < threshold_r && diff_l >= threshold_l {
                            s_idx_r
                        } else {
                            // Если оба на одной строке или оба на разных — привязываем к левому (предыдущему)
                            s_idx_l
                        }
                    }
                }
                (Some((_, s_idx_l)), None) => s_idx_l,
                (None, Some((_, s_idx_r))) => s_idx_r,
                (None, None) => 0, // По умолчанию первое предложение
            };

            word_to_sentence[i] = Some(assigned_s_idx);
        }
    }

    // Собираем результаты
    let mut sentence_word_indices = vec![Vec::new(); sentences_vec.len()];
    for (w_idx, s_idx_opt) in word_to_sentence.iter().enumerate() {
        if let Some(s_idx) = s_idx_opt {
            if *s_idx < sentence_word_indices.len() {
                sentence_word_indices[*s_idx].push(w_idx);
            }
        }
    }

    let mut sentences_out = Vec::new();
    for (s_idx, sentence_text) in sentences_vec.iter().enumerate() {
        let mut indices = sentence_word_indices[s_idx].clone();
        if indices.is_empty() {
            continue;
        }
        indices.sort_unstable();

        let mut words_out = Vec::new();
        for &idx in &indices {
            let w = &sorted_words[idx];
            let wx_abs = phys_crop_x as f32 + w.x;
            let wy_abs = phys_crop_y as f32 + w.y;

            words_out.push(serde_json::json!({
                "text": w.text.clone(),
                "x": wx_abs.round() as i32,
                "y": wy_abs.round() as i32,
                "w": w.width.round() as i32,
                "h": w.height.round() as i32
            }));
        }

        if !words_out.is_empty() {
            sentences_out.push(serde_json::json!({
                "text": sentence_text.clone(),
                "words": words_out
            }));
        }
    }
    sentences_out
}

fn align_and_format_vision_data(
    vision_data: &serde_json::Value,
    local_words: &[OcrWordInfo],
    phys_crop_x: i32,
    phys_crop_y: i32,
    crop_w: u32,
    crop_h: u32,
) -> Option<Vec<serde_json::Value>> {
    let sentences = vision_data["sentences"].as_array()?;
    if sentences.is_empty() {
        return None;
    }

    let mut sentences_out = Vec::new();
    let mut has_new_words = false;

    for s in sentences {
        let text = match s["text"].as_str() {
            Some(t) => t.to_string(),
            None => continue,
        };
        let words = match s["words"].as_array() {
            Some(w) => w,
            None => continue,
        };
        let mut words_out = Vec::new();

        for w in words {
            let w_text = match w["text"].as_str() {
                Some(t) => t.to_string(),
                None => continue,
            };
            let box_arr = match w["box"].as_array() {
                Some(b) => b,
                None => continue,
            };
            if box_arr.len() < 4 {
                continue;
            }

            let ymin = match box_arr[0].as_f64() { Some(val) => val as f32, None => continue };
            let xmin = match box_arr[1].as_f64() { Some(val) => val as f32, None => continue };
            let ymax = match box_arr[2].as_f64() { Some(val) => val as f32, None => continue };
            let xmax = match box_arr[3].as_f64() { Some(val) => val as f32, None => continue };

            let w_x_rel = (xmin / 1000.0) * crop_w as f32;
            let w_y_rel = (ymin / 1000.0) * crop_h as f32;
            let w_w = ((xmax - xmin) / 1000.0) * crop_w as f32;
            let w_h = ((ymax - ymin) / 1000.0) * crop_h as f32;

            let mut final_x = phys_crop_x as f32 + w_x_rel;
            let mut final_y = phys_crop_y as f32 + w_y_rel;
            let mut final_w = w_w;
            let mut final_h = w_h;

            let mut matched_local = false;

            for local_w in local_words {
                let ax1 = final_x;
                let ay1 = final_y;
                let ax2 = final_x + final_w;
                let ay2 = final_y + final_h;

                let bx1 = phys_crop_x as f32 + local_w.x;
                let by1 = phys_crop_y as f32 + local_w.y;
                let bx2 = bx1 + local_w.width;
                let by2 = by1 + local_w.height;

                let overlap_x1 = ax1.max(bx1);
                let overlap_y1 = ay1.max(by1);
                let overlap_x2 = ax2.min(bx2);
                let overlap_y2 = ay2.min(by2);

                let overlap_w = overlap_x2 - overlap_x1;
                let overlap_h = overlap_y2 - overlap_y1;

                if overlap_w > 0.0 && overlap_h > 0.0 {
                    let overlap_area = overlap_w * overlap_h;
                    let area_a = final_w * final_h;
                    let area_b = local_w.width * local_w.height;
                    let min_area = area_a.min(area_b);

                    if overlap_area > 0.4 * min_area {
                        final_x = bx1;
                        final_y = by1;
                        final_w = local_w.width;
                        final_h = local_w.height;
                        matched_local = true;
                        break;
                    }
                }
            }

            if !matched_local {
                has_new_words = true;
            }

            words_out.push(serde_json::json!({
                "text": w_text,
                "x": final_x.round() as i32,
                "y": final_y.round() as i32,
                "w": final_w.round() as i32,
                "h": final_h.round() as i32
            }));
        }

        if !words_out.is_empty() {
            sentences_out.push(serde_json::json!({
                "text": text,
                "words": words_out
            }));
        }
    }

    if has_new_words {
        Some(sentences_out)
    } else {
        None
    }
}

#[tauri::command]
async fn start_ocr_scan_async(
    app_handle: tauri::AppHandle,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
) -> Result<(), String> {
    let center_x = x + (width as i32) / 2;
    let center_y = y + (height as i32) / 2;
    
    if let Some(w) = app_handle.get_webview_window("ocr") {
        let _ = w.hide();
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    }
    
    let capture_res = (|| -> Result<(image::RgbaImage, f32, i32, i32), String> {
        let monitor = xcap::Monitor::from_point(center_x, center_y)
            .map_err(|e| format!("Не удалось найти монитор в точке ({}, {}): {}", center_x, center_y, e))?;
            
        let screenshot = monitor.capture_image()
            .map_err(|e| format!("Ошибка захвата экрана: {}", e))?;
            
        let scale = monitor.scale_factor().map_err(|e| e.to_string())?;
        let monitor_x = monitor.x().map_err(|e| e.to_string())?;
        let monitor_y = monitor.y().map_err(|e| e.to_string())?;
        
        Ok((screenshot, scale, monitor_x, monitor_y))
    })();

    if let Some(w) = app_handle.get_webview_window("ocr") {
        let _ = w.show();
        let _ = w.set_always_on_top(true);
    }

    let (screenshot, _scale, monitor_x, monitor_y) = capture_res?;
    
    let local_x = x - monitor_x;
    let local_y = y - monitor_y;
    
    let phys_x = local_x.max(0) as u32;
    let phys_y = local_y.max(0) as u32;
    let phys_w = width;
    let phys_h = height;
    
    let img_w = screenshot.width();
    let img_h = screenshot.height();
    
    let crop_x = phys_x.min(img_w);
    let crop_y = phys_y.min(img_h);
    let crop_w = phys_w.min(img_w - crop_x);
    let crop_h = phys_h.min(img_h - crop_y);
    
    if crop_w == 0 || crop_h == 0 {
        return Err("Размер области захвата равен нулю".to_string());
    }
    
    let cropped = image::imageops::crop_imm(&screenshot, crop_x, crop_y, crop_w, crop_h).to_image();
    
    let mut png_bytes = Vec::new();
    cropped.write_to(&mut std::io::Cursor::new(&mut png_bytes), image::ImageFormat::Png)
        .map_err(|e| format!("Ошибка сжатия PNG: {}", e))?;
        
    let local_words = run_windows_ocr(&png_bytes).await?;
    let base64_image = STANDARD.encode(&png_bytes);
    
    let phys_crop_x = monitor_x + crop_x as i32;
    let phys_crop_y = monitor_y + crop_y as i32;

    let words_out: Vec<serde_json::Value> = local_words.iter().map(|w| {
        serde_json::json!({
            "text": w.text.clone(),
            "x": (phys_crop_x as f32 + w.x).round() as i32,
            "y": (phys_crop_y as f32 + w.y).round() as i32,
            "w": w.width.round() as i32,
            "h": w.height.round() as i32
        })
    }).collect();

    let _ = app_handle.emit("ocr-words-ready", &words_out);

    let config = load_config_internal(&app_handle)?;
    let api_key = config.api_key.trim().to_string();
    if api_key.is_empty() {
        return Err("API ключ Gemini пуст в конфигурации".to_string());
    }

    let mut primary_model = if config.ai_model.is_empty() {
        "gemini-2.5-flash-lite".to_string()
    } else {
        config.ai_model.clone()
    };
    if primary_model.contains("tts-preview") {
        primary_model = "gemini-2.0-flash".to_string();
    }

    // Собираем структурированный многострочный текст с переносами строк
    let multiline_text = build_multiline_text_from_words(&local_words);

    let app_handle_clone = app_handle.clone();
    let api_key_clone = api_key.clone();
    let model_clone = primary_model.clone();
    let local_words_clone = local_words.clone();
    let base64_image_clone = base64_image.clone();
    let ocr_mode_clone = config.ocr_mode.clone();

    tokio::spawn(async move {
        let mut vision_success = false;

        if ocr_mode_clone == "vision" {
            let ocr_prompt = r#"Распознай весь текст на изображении (OCR) и верни его СТРОГО в формате JSON без markdown, без пояснений, без ```json, только чистый JSON.
Раздели текст на логические предложения. Каждое слово в предложении должно иметь точные координаты bounding box в виде нормализованных координат от 0 до 1000 относительно ширины и высоты изображения в формате: [ymin, xmin, ymax, xmax].

Формат ответа:
{
  "sentences": [
    {
      "text": "Полный текст предложения",
      "words": [
        {
          "text": "слово",
          "box": [ymin, xmin, ymax, xmax]
        }
      ]
    }
  ]
}

Правила:
- Координаты "box": [ymin, xmin, ymax, xmax] должны быть целыми числами от 0 до 1000.
- Не пропускай слова и не склеивай их. Каждое отдельное слово должно быть в массиве words.
- Связанность блока после двоеточия (:) для перевода должна сохраняться целиком. Если после двоеточия (:) идет перечисление в этой же строке (или в новой строке) со строчной (маленькой) буквы, объединяй это в одно предложение с двоеточием. Если перечисление начинается с новой строки и с Заглавной буквы, или оформлено как отдельный пункт списка, разделяй их на отдельные предложения.
- Ответ должен содержать ТОЛЬКО валидный JSON-объект."#;

            let res = call_gemini_vision_api(&api_key_clone, &model_clone, ocr_prompt, &base64_image_clone).await;
            match res {
                Ok(parsed) => {
                    let mut sentences_out = Vec::new();
                    if let Some(sentences) = parsed["sentences"].as_array() {
                        for sentence in sentences {
                            let sentence_text = sentence["text"].as_str().unwrap_or("").to_string();
                            let mut words_out = Vec::new();
                            if let Some(words) = sentence["words"].as_array() {
                                for word in words {
                                    let word_text = word["text"].as_str().unwrap_or("").to_string();
                                    if let Some(box_arr) = word["box"].as_array() {
                                        if box_arr.len() == 4 {
                                            let ymin = box_arr[0].as_f64().unwrap_or(0.0);
                                            let xmin = box_arr[1].as_f64().unwrap_or(0.0);
                                            let ymax = box_arr[2].as_f64().unwrap_or(0.0);
                                            let xmax = box_arr[3].as_f64().unwrap_or(0.0);

                                            let wx_rel = (xmin / 1000.0) * (crop_w as f64);
                                            let wy_rel = (ymin / 1000.0) * (crop_h as f64);
                                            let ww_rel = ((xmax - xmin) / 1000.0) * (crop_w as f64);
                                            let wh_rel = ((ymax - ymin) / 1000.0) * (crop_h as f64);

                                            let wx_abs = phys_crop_x as f64 + wx_rel;
                                            let wy_abs = phys_crop_y as f64 + wy_rel;

                                            words_out.push(serde_json::json!({
                                                "text": word_text,
                                                "x": wx_abs.round() as i32,
                                                "y": wy_abs.round() as i32,
                                                "w": ww_rel.round() as i32,
                                                "h": wh_rel.round() as i32
                                            }));
                                        }
                                    }
                                }
                            }
                            sentences_out.push(serde_json::json!({
                                "text": sentence_text,
                                "words": words_out
                            }));
                        }
                    }
                    
                    let _ = app_handle_clone.emit("ocr-sentences-ready", serde_json::json!({
                        "sentences": sentences_out,
                        "model": format!("ИИ Vision: {}", model_clone)
                    }));
                    vision_success = true;
                }
                Err(err) => {
                    eprintln!("[OCR] Gemini Vision API task failed, falling back to text mode: {}", err);
                    let _ = app_handle_clone.emit("ocr-status-update", format!("⚠️ Сбой Vision. Переход в текстовый режим..."));
                }
            }
        }

        if !vision_success {
            let prompt = r#"Ты — помощник по сегментации текста.
Тебе дан сырой текст, полученный в результате распознавания экрана (OCR). Раздели этот текст на правильные, грамматически и логически связные предложения.
Игнорируй случайный мусор (например, битые символы распознавания), но объединяй слова, которые логически составляют одну фразу или предложение.

Формат ответа — СТРОГО JSON без markdown (без ```json, без пояснений):
{
  "sentences": [
    "Первое предложение",
    "Второе предложение"
  ]
}

Правила:
1. Не придумывай новые слова, не изменяй окончания слов, используй только те, что даны в тексте.
2. Каждое предложение должно быть грамматически полным и правильным.
3. Сохраняй исходную пунктуацию в конце предложений (точки, знаки восклицания, вопросы).
4. СТРОГО ЗАПРЕЩЕНО объединять в одно предложение строки, разделенные переносом строки (\n), если они не являются непосредственным грамматическим продолжением друг друга.
5. Технические логи (например, "Worked for 38s", "Worked for 46s"), служебные сообщения, заголовки и пункты списков ДОЛЖНЫ быть выделены в отдельные предложения. Никогда не склеивай их с основным текстом.
6. Если в тексте встречается точка (.), восклицательный (!) или вопросительный (?) знак, за которым следует новое предложение с заглавной буквы (даже на той же строке), СТРОГО разделяй их на разные предложения.
7. Никогда не выделяй текст в скобках в конце предложения в отдельное предложение, если завершающий знак препинания (точка/вопрос/восклицание) стоит после закрывающей скобки. Текст в скобках должен оставаться частью основного предложения.
8. Связанность блока после двоеточия (:) для перевода должна сохраняться целиком. Если после двоеточия (:) идет перечисление в этой же строке (или в новой строке) со строчной (маленькой) буквы, это является продолжением текущего предложения. Однако, если перечисление начинается с новой строки и с Заглавной буквы, или оформлено как отдельный пункт списка, это должно восприниматься как отдельное предложение."#;

            if ocr_mode_clone == "local" {
                let sentences_vec = build_fallback_sentences_from_words(&local_words_clone);
                let formatted = format_sentences_with_words(&sentences_vec, &local_words_clone, phys_crop_x, phys_crop_y);
                let _ = app_handle_clone.emit("ocr-sentences-ready", serde_json::json!({
                    "sentences": formatted,
                    "model": "Локальный (Принудительно)"
                }));
            } else {
                match call_gemini_text_api(&app_handle_clone, &api_key_clone, &model_clone, prompt, &multiline_text).await {
                    Ok((sentences_vec, used_model)) => {
                        let formatted = format_sentences_with_words(&sentences_vec, &local_words_clone, phys_crop_x, phys_crop_y);
                        let _ = app_handle_clone.emit("ocr-sentences-ready", serde_json::json!({
                            "sentences": formatted,
                            "model": format!("ИИ Text: {}", used_model)
                        }));
                    }
                    Err(e) => {
                        eprintln!("[OCR] Gemini Text API task failed, using local fallback: {}", e);
                        let sentences_vec = build_fallback_sentences_from_words(&local_words_clone);
                        let formatted = format_sentences_with_words(&sentences_vec, &local_words_clone, phys_crop_x, phys_crop_y);
                        let _ = app_handle_clone.emit("ocr-sentences-ready", serde_json::json!({
                            "sentences": formatted,
                            "model": "Локальный fallback",
                            "error": format!("ИИ недоступен: {}", e)
                        }));
                    }
                }
            }
        }
        
        let _ = app_handle_clone.emit("ocr-scan-finished", serde_json::json!({}));
    });

    Ok(())
}

#[derive(Clone, Debug)]
struct PhysicalHitRect {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    radius: i32,
}

static WINDOW_HIT_RECTS: std::sync::LazyLock<Mutex<HashMap<String, Vec<PhysicalHitRect>>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

static WINDOW_IGNORE_STATE: std::sync::LazyLock<Mutex<HashMap<String, bool>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

static CUSTOM_DRAG_ACTIVE: AtomicBool = AtomicBool::new(false);
static HIT_REGIONS_DIRTY: AtomicBool = AtomicBool::new(false);

fn should_raise_overlay_topmost(
    has_topmost_ex_style: bool,
    fg_changed: bool,
    elapsed_ms_since_last_raise: u64,
) -> bool {
    if !has_topmost_ex_style {
        return true;
    }
    fg_changed && elapsed_ms_since_last_raise >= 350
}

fn compute_hit_test_sleep_ms(
    any_overlay_visible: bool,
    anchor_active: bool,
    custom_drag_active: bool,
    idle_ms: u64,
) -> u64 {
    if custom_drag_active {
        return 25;
    }
    if !any_overlay_visible && !anchor_active {
        return 250;
    }
    if idle_ms < 400 {
        25
    } else if idle_ms < 2000 {
        100
    } else {
        250
    }
}

fn point_in_rounded_rect(px: i32, py: i32, r: &PhysicalHitRect) -> bool {
    if px < r.x || px > r.x + r.width || py < r.y || py > r.y + r.height {
        return false;
    }
    let rad = r.radius.min(r.width / 2).min(r.height / 2);
    if rad <= 0 {
        return true;
    }
    let left_cx = r.x + rad;
    let right_cx = r.x + r.width - rad;
    let top_cy = r.y + rad;
    let bottom_cy = r.y + r.height - rad;

    let dx = if px < left_cx {
        left_cx - px
    } else if px > right_cx {
        px - right_cx
    } else {
        0
    };
    let dy = if py < top_cy {
        top_cy - py
    } else if py > bottom_cy {
        py - bottom_cy
    } else {
        0
    };
    if dx > 0 && dy > 0 {
        (dx * dx + dy * dy) <= (rad * rad)
    } else {
        true
    }
}

#[cfg(target_os = "windows")]
static SUBCLASSED_OVERLAY_HWNDS: std::sync::LazyLock<Mutex<std::collections::HashSet<isize>>> =
    std::sync::LazyLock::new(|| Mutex::new(std::collections::HashSet::new()));

#[cfg(target_os = "windows")]
unsafe extern "system" fn overlay_subclass_proc(
    hwnd: isize,
    msg: u32,
    wparam: usize,
    lparam: isize,
    _uid_subclass: usize,
    _ref_data: usize,
) -> isize {
    use winapi::um::wingdi::{GetStockObject, BLACK_BRUSH};
    use winapi::um::winuser::{
        FillRect, GetClientRect, GWL_EXSTYLE, GWL_STYLE, WS_BORDER, WS_CAPTION, WS_CLIPCHILDREN,
        WS_CLIPSIBLINGS, WS_DLGFRAME, WS_EX_APPWINDOW, WS_EX_CLIENTEDGE, WS_EX_DLGMODALFRAME,
        WS_EX_STATICEDGE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_WINDOWEDGE, WS_MAXIMIZEBOX,
        WS_MINIMIZEBOX, WS_POPUP, WS_SYSMENU, WS_THICKFRAME,
    };

    #[repr(C)]
    struct STYLESTRUCT {
        style_old: u32,
        style_new: u32,
    }

    #[repr(C)]
    struct WINDOWPOS {
        hwnd: isize,
        hwnd_insert_after: isize,
        x: i32,
        y: i32,
        cx: i32,
        cy: i32,
        flags: u32,
    }

    #[repr(C)]
    struct PAINTSTRUCT {
        hdc: isize,
        f_erase: i32,
        rc_paint: winapi::shared::windef::RECT,
        f_restore: i32,
        f_inc_update: i32,
        rgb_reserved: [u8; 32],
    }

    #[link(name = "comctl32")]
    extern "system" {
        fn DefSubclassProc(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> isize;
        fn RemoveWindowSubclass(
            hwnd: isize,
            pfn_subclass: unsafe extern "system" fn(isize, u32, usize, isize, usize, usize) -> isize,
            uid_subclass: usize,
        ) -> i32;
    }

    #[link(name = "user32")]
    extern "system" {
        fn BeginPaint(hWnd: isize, lpPaint: *mut PAINTSTRUCT) -> isize;
        fn EndPaint(hWnd: isize, lpPaint: *const PAINTSTRUCT) -> i32;
    }

    const WM_DESTROY: u32 = 0x0002;
    const WM_SETTEXT: u32 = 0x000C;
    const WM_PAINT: u32 = 0x000F;
    const WM_ERASEBKGND: u32 = 0x0014;
    const WM_WINDOWPOSCHANGING: u32 = 0x0046;
    const WM_STYLECHANGING: u32 = 0x007C;
    const WM_NCCALCSIZE: u32 = 0x0083;
    const WM_NCPAINT: u32 = 0x0085;
    const WM_NCACTIVATE: u32 = 0x0086;
    const WM_NCLBUTTONDOWN: u32 = 0x00A1;
    const HTCAPTION: usize = 2;
    const SWP_NOZORDER: u32 = 0x0004;

    match msg {
        WM_NCLBUTTONDOWN => {
            // Блокируем нативный цикл перетаскивания Windows (HTCAPTION), который при отпускании мыши
            // принудительно отталкивает верхнюю границу окна (HWND.top) к Y >= 0 и создает отступ сверху
            if wparam == HTCAPTION {
                return 0;
            }
        }
        WM_WINDOWPOSCHANGING => {
            let wp = lparam as *mut WINDOWPOS;
            if !wp.is_null() {
                // Гарантируем, что оверлей всегда остается в самом верху HWND_TOPMOST (-1), поверх панели задач
                (*wp).hwnd_insert_after = -1;
                (*wp).flags &= !SWP_NOZORDER;
            }
        }
        WM_STYLECHANGING => {
            let ss = lparam as *mut STYLESTRUCT;
            if !ss.is_null() {
                if wparam as i32 == GWL_STYLE {
                    let bad_bits = WS_CAPTION
                        | WS_THICKFRAME
                        | WS_SYSMENU
                        | WS_MINIMIZEBOX
                        | WS_MAXIMIZEBOX
                        | WS_BORDER
                        | WS_DLGFRAME;
                    (*ss).style_new =
                        ((*ss).style_new & !bad_bits) | WS_POPUP | WS_CLIPSIBLINGS | WS_CLIPCHILDREN;
                } else if wparam as i32 == GWL_EXSTYLE {
                    let bad_ex = WS_EX_WINDOWEDGE
                        | WS_EX_DLGMODALFRAME
                        | WS_EX_CLIENTEDGE
                        | WS_EX_STATICEDGE
                        | WS_EX_APPWINDOW;
                    (*ss).style_new = ((*ss).style_new & !bad_ex) | WS_EX_TOOLWINDOW | WS_EX_TOPMOST;
                }
            }
            return 0;
        }
        WM_NCCALCSIZE => {
            if wparam != 0 {
                return 0;
            }
        }
        WM_NCPAINT => {
            return 0;
        }
        WM_NCACTIVATE => {
            // Передаем lparam = -1, чтобы DefWindowProcW не перерисовывал неклиентскую шапку окна
            return DefSubclassProc(hwnd, msg, wparam, -1);
        }
        WM_SETTEXT => {
            return 1;
        }
        WM_ERASEBKGND => {
            let hdc = wparam as isize;
            if hdc != 0 {
                let mut rc = winapi::shared::windef::RECT {
                    left: 0,
                    top: 0,
                    right: 4000,
                    bottom: 4000,
                };
                GetClientRect(hwnd as _, &mut rc);
                FillRect(hdc as _, &rc, GetStockObject(BLACK_BRUSH as i32) as _);
            }
            return 1;
        }
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            if hdc != 0 {
                FillRect(hdc as _, &ps.rc_paint, GetStockObject(BLACK_BRUSH as i32) as _);
            }
            EndPaint(hwnd, &ps);
            return 0;
        }
        WM_DESTROY => {
            if let Ok(mut guard) = SUBCLASSED_OVERLAY_HWNDS.lock() {
                guard.remove(&hwnd);
            }
            RemoveWindowSubclass(hwnd, overlay_subclass_proc, 0x53494E43);
        }
        _ => {}
    }

    DefSubclassProc(hwnd, msg, wparam, lparam)
}

#[cfg(target_os = "windows")]
fn make_overlay_borderless(hwnd: isize) {
    use winapi::um::wingdi::{CreateRectRgn, DeleteObject, GetStockObject, BLACK_BRUSH};
    use winapi::um::winuser::{
        FillRect, GetClientRect, GetWindowDC, GetWindowLongW, ReleaseDC, SetWindowLongW,
        SetWindowPos, SetWindowRgn, SetWindowTextW, GWL_EXSTYLE, GWL_STYLE, HWND_TOPMOST,
        SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE, WS_BORDER,
        WS_CAPTION, WS_CLIPCHILDREN, WS_CLIPSIBLINGS, WS_DLGFRAME, WS_EX_APPWINDOW,
        WS_EX_CLIENTEDGE, WS_EX_DLGMODALFRAME, WS_EX_STATICEDGE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
        WS_EX_WINDOWEDGE, WS_MAXIMIZEBOX, WS_MINIMIZEBOX, WS_POPUP, WS_SYSMENU, WS_THICKFRAME,
    };

    #[repr(C)]
    struct DWM_BLURBEHIND {
        dw_flags: u32,
        f_enable: i32,
        h_rgn_blur: isize,
        f_transition_on_maximized: i32,
    }

    #[link(name = "comctl32")]
    extern "system" {
        fn SetWindowSubclass(
            hwnd: isize,
            pfn_subclass: unsafe extern "system" fn(isize, u32, usize, isize, usize, usize) -> isize,
            uid_subclass: usize,
            dw_ref_data: usize,
        ) -> i32;
    }

    #[link(name = "dwmapi")]
    extern "system" {
        fn DwmEnableBlurBehindWindow(hWnd: isize, pBlurBehind: *const DWM_BLURBEHIND) -> i32;
        fn DwmSetWindowAttribute(
            hwnd: isize,
            dwAttribute: u32,
            pvAttribute: *const std::ffi::c_void,
            cbAttribute: u32,
        ) -> i32;
    }

    unsafe {
        let already_subclassed = {
            let guard = SUBCLASSED_OVERLAY_HWNDS.lock().unwrap();
            guard.contains(&hwnd)
        };

        let mut newly_subclassed = false;
        if !already_subclassed {
            if SetWindowSubclass(hwnd, overlay_subclass_proc, 0x53494E43, 0) != 0 {
                let mut guard = SUBCLASSED_OVERLAY_HWNDS.lock().unwrap();
                guard.insert(hwnd);
                newly_subclassed = true;
            }
        }

        let style = GetWindowLongW(hwnd as _, GWL_STYLE) as u32;
        let bad_bits = WS_CAPTION
            | WS_THICKFRAME
            | WS_SYSMENU
            | WS_MINIMIZEBOX
            | WS_MAXIMIZEBOX
            | WS_BORDER
            | WS_DLGFRAME;
        let new_style = (style & !bad_bits) | WS_POPUP | WS_CLIPSIBLINGS | WS_CLIPCHILDREN;
        let mut changed = newly_subclassed;
        if new_style != style {
            SetWindowLongW(hwnd as _, GWL_STYLE, new_style as i32);
            changed = true;
        }

        let ex_style = GetWindowLongW(hwnd as _, GWL_EXSTYLE) as u32;
        let bad_ex = WS_EX_WINDOWEDGE
            | WS_EX_DLGMODALFRAME
            | WS_EX_CLIENTEDGE
            | WS_EX_STATICEDGE
            | WS_EX_APPWINDOW;
        let new_ex_style = (ex_style & !bad_ex) | WS_EX_TOOLWINDOW | WS_EX_TOPMOST;
        if new_ex_style != ex_style {
            SetWindowLongW(hwnd as _, GWL_EXSTYLE, new_ex_style as i32);
            changed = true;
        }

        if changed {
            let empty_title: [u16; 1] = [0];
            SetWindowTextW(hwnd as _, empty_title.as_ptr());

            // Отключаем DWM non-client рендеринг (DWMWA_NCRENDERING_POLICY = 2, DWMNCRP_DISABLED = 1)
            let ncrp_disabled: u32 = 1;
            let _ = DwmSetWindowAttribute(
                hwnd,
                2,
                &ncrp_disabled as *const u32 as *const std::ffi::c_void,
                std::mem::size_of::<u32>() as u32,
            );

            // Сбрасываем любой GDI-регион и восстанавливаем DwmEnableBlurBehindWindow с пустым регионом (-1)
            SetWindowRgn(hwnd as _, std::ptr::null_mut(), 1);
            let hrgn = CreateRectRgn(0, 0, -1, -1) as isize;
            let bb = DWM_BLURBEHIND {
                dw_flags: 0x00000001 | 0x00000002, // DWM_BB_ENABLE | DWM_BB_BLURREGION
                f_enable: 1,
                h_rgn_blur: hrgn,
                f_transition_on_maximized: 0,
            };
            let _ = DwmEnableBlurBehindWindow(hwnd, &bb);
            if hrgn != 0 {
                DeleteObject(hrgn as _);
            }

            SetWindowPos(
                hwnd as _,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE
                    | SWP_NOSIZE
                    | SWP_NOACTIVATE
                    | SWP_NOOWNERZORDER
                    | SWP_FRAMECHANGED,
            );

            // Очищаем GDI-поверхность родительского HWND прозрачным черным (0x00000000),
            // чтобы стереть голубую полоску шапки, нарисованную DefWindowProcW при создании окна в tao
            let hdc = GetWindowDC(hwnd as _);
            if !hdc.is_null() {
                let mut rc = winapi::shared::windef::RECT {
                    left: 0,
                    top: 0,
                    right: 4000,
                    bottom: 4000,
                };
                GetClientRect(hwnd as _, &mut rc);
                FillRect(hdc, &rc, GetStockObject(BLACK_BRUSH as i32) as _);
                ReleaseDC(hwnd as _, hdc);
            }
        }
    }
}

#[cfg(target_os = "windows")]
fn ensure_overlay_topmost(hwnd: isize) {
    use winapi::um::winuser::{
        SetWindowPos, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE,
    };

    unsafe {
        SetWindowPos(
            hwnd as _,
            HWND_TOPMOST,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
        );
    }
}

#[cfg(target_os = "windows")]
fn ensure_overlay_topmost_if_needed(
    hwnd: isize,
    fg_changed: bool,
    last_raise: &mut HashMap<isize, std::time::Instant>,
) {
    use winapi::um::winuser::{GetWindowLongW, GWL_EXSTYLE, WS_EX_TOPMOST};

    let ex_style = unsafe { GetWindowLongW(hwnd as _, GWL_EXSTYLE) as u32 };
    let has_topmost = (ex_style & WS_EX_TOPMOST) != 0;
    let now = std::time::Instant::now();
    let elapsed_ms = last_raise
        .get(&hwnd)
        .map(|prev| now.saturating_duration_since(*prev).as_millis() as u64)
        .unwrap_or(u64::MAX);

    if should_raise_overlay_topmost(has_topmost, fg_changed, elapsed_ms) {
        ensure_overlay_topmost(hwnd);
        last_raise.insert(hwnd, now);
    }
}

#[cfg(target_os = "windows")]
fn ensure_webview_window_borderless(w: &tauri::WebviewWindow) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    if let Ok(handle) = w.window_handle() {
        if let RawWindowHandle::Win32(win_handle) = handle.as_raw() {
            let hwnd = win_handle.hwnd.get() as isize;
            make_overlay_borderless(hwnd);
            let _ = w.run_on_main_thread(move || {
                make_overlay_borderless(hwnd);
            });
        }
    }
}

#[cfg(target_os = "windows")]
fn set_ignore_cursor_events_hwnd(hwnd: isize, ignore: bool) {
    use winapi::um::winuser::{
        GetWindowLongW, SetWindowLongW, SetWindowPos, GWL_EXSTYLE, HWND_TOPMOST, SWP_NOACTIVATE,
        SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE, WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
        WS_EX_TRANSPARENT,
    };
    unsafe {
        make_overlay_borderless(hwnd);
        let ex_style = GetWindowLongW(hwnd as _, GWL_EXSTYLE) as u32;
        let mut new_ex = ex_style | WS_EX_TOOLWINDOW | WS_EX_LAYERED | WS_EX_TOPMOST;
        if ignore {
            new_ex |= WS_EX_TRANSPARENT;
        } else {
            new_ex &= !WS_EX_TRANSPARENT;
        }
        if new_ex != ex_style {
            SetWindowLongW(hwnd as _, GWL_EXSTYLE, new_ex as i32);
            SetWindowPos(
                hwnd as _,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
            );
        }
    }
}

#[cfg(target_os = "windows")]
fn evaluate_overlay_hit_test<F>(label: &str, hwnd: isize, emit_fn: F)
where
    F: Fn(&str, serde_json::Value),
{
    #[repr(C)]
    #[derive(Default)]
    struct POINT {
        x: i32,
        y: i32,
    }
    #[repr(C)]
    #[derive(Default)]
    struct RECT {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }
    #[link(name = "user32")]
    extern "system" {
        fn GetCursorPos(lpPoint: *mut POINT) -> i32;
        fn GetWindowRect(hWnd: isize, lpRect: *mut RECT) -> i32;
        fn ClientToScreen(hWnd: isize, lpPoint: *mut POINT) -> i32;
        fn GetAsyncKeyState(vKey: i32) -> i16;
    }

    let rects_opt = {
        let guard = WINDOW_HIT_RECTS.lock().unwrap();
        guard.get(label).cloned()
    };
    let Some(rects) = rects_opt else {
        return;
    };
    if rects.is_empty() {
        return;
    }

    let mut pt = POINT::default();
    let mut client_origin = POINT::default();
    let mut wr = RECT::default();
    unsafe {
        if GetCursorPos(&mut pt) == 0 || GetWindowRect(hwnd, &mut wr) == 0 {
            return;
        }
        if ClientToScreen(hwnd, &mut client_origin) == 0 {
            client_origin.x = wr.left;
            client_origin.y = wr.top;
        }
    }

    let rel_x = pt.x - client_origin.x;
    let rel_y = pt.y - client_origin.y;
    let inside = rects.iter().any(|r| point_in_rounded_rect(rel_x, rel_y, r));

    let prev_ignore = {
        let guard = WINDOW_IGNORE_STATE.lock().unwrap();
        guard.get(label).copied()
    };

    let lbutton_down = unsafe { (GetAsyncKeyState(0x01) as u16 & 0x8000) != 0 }
        || CUSTOM_DRAG_ACTIVE.load(Ordering::Relaxed);

    let should_ignore = if prev_ignore == Some(false) && lbutton_down {
        false
    } else {
        !inside
    };

    if prev_ignore != Some(should_ignore) {
        set_ignore_cursor_events_hwnd(hwnd, should_ignore);
        {
            let mut guard = WINDOW_IGNORE_STATE.lock().unwrap();
            guard.insert(label.to_string(), should_ignore);
        }
        if should_ignore {
            emit_fn("cursor-left-region", serde_json::json!({}));
        } else {
            emit_fn(
                "cursor-entered-region",
                serde_json::json!({
                    "phys_x": rel_x,
                    "phys_y": rel_y
                }),
            );
        }
    }
}

#[tauri::command]
fn set_ignore_cursor_events(window: tauri::Window, ignore: bool) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        let label = window.label();
        if label == "widget" || label == "capsule" || label == "anchor" {
            use raw_window_handle::{HasWindowHandle, RawWindowHandle};
            if let Ok(handle) = window.window_handle() {
                if let RawWindowHandle::Win32(win_handle) = handle.as_raw() {
                    let hwnd = win_handle.hwnd.get() as isize;
                    set_ignore_cursor_events_hwnd(hwnd, ignore);
                    let mut guard = WINDOW_IGNORE_STATE.lock().unwrap();
                    guard.insert(label.to_string(), ignore);
                    return Ok(());
                }
            }
        }
    }
    window.set_ignore_cursor_events(ignore).map_err(|e| e.to_string())?;
    Ok(())
}

#[derive(serde::Serialize)]
pub struct CursorPos {
    pub x: i32,
    pub y: i32,
}

#[tauri::command]
async fn get_cursor_pos() -> Result<CursorPos, String> {
    #[cfg(target_os = "windows")]
    {
        #[repr(C)]
        struct POINT {
            x: i32,
            y: i32,
        }
        #[link(name = "user32")]
        extern "system" {
            fn GetCursorPos(lpPoint: *mut POINT) -> i32;
        }
        let mut pt = POINT { x: 0, y: 0 };
        unsafe {
            GetCursorPos(&mut pt);
        }
        Ok(CursorPos { x: pt.x, y: pt.y })
    }
    #[cfg(not(target_os = "windows"))]
    {
        Ok(CursorPos { x: 0, y: 0 })
    }
}

#[derive(serde::Deserialize)]
pub struct RegionRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    #[serde(default)]
    pub radius: f64,
}

#[tauri::command]
async fn set_click_region(
    window: tauri::Window,
    rects: Vec<RegionRect>,
    scale_factor: f64,
) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        use winapi::um::winuser::SetWindowRgn;

        let hwnd = match window.window_handle().map_err(|e| e.to_string())?.as_raw() {
            RawWindowHandle::Win32(handle) => handle.hwnd.get() as isize,
            _ => return Err("Не Win32 окно".into()),
        };

        unsafe {
            // Всегда держим SetWindowRgn = NULL, чтобы DWM DirectComposition рисовал чистую альфа-прозрачность
            // без классической белой шапки Windows и без обрезки левой тени
            SetWindowRgn(hwnd as _, std::ptr::null_mut(), 1);
        }
        make_overlay_borderless(hwnd);

        let phys_rects: Vec<PhysicalHitRect> = rects
            .into_iter()
            .map(|r| PhysicalHitRect {
                x: (r.x * scale_factor).round() as i32,
                y: (r.y * scale_factor).round() as i32,
                width: (r.width * scale_factor).round() as i32,
                height: (r.height * scale_factor).round() as i32,
                radius: (r.radius * scale_factor).round() as i32,
            })
            .collect();

        let label = window.label().to_string();
        {
            let mut guard = WINDOW_HIT_RECTS.lock().unwrap();
            guard.insert(label.clone(), phys_rects);
        }
        HIT_REGIONS_DIRTY.store(true, Ordering::Relaxed);

        evaluate_overlay_hit_test(&label, hwnd, |event_name, payload| {
            let _ = window.emit(event_name, payload);
        });
    }
    Ok(())
}

#[tauri::command]
async fn start_custom_drag(
    window: tauri::Window,
    top_glow_offset_phys: i32,
) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        let hwnd = match window.window_handle().map_err(|e| e.to_string())?.as_raw() {
            RawWindowHandle::Win32(handle) => handle.hwnd.get() as isize,
            _ => return Err("Не Win32 окно".into()),
        };

        let label_str = window.label().to_string();
        let hit_top_offset = {
            let guard = WINDOW_HIT_RECTS.lock().unwrap();
            guard
                .get(&label_str)
                .and_then(|rects| rects.first())
                .map(|r| r.y)
                .unwrap_or(0)
        };
        let effective_top_offset = top_glow_offset_phys.max(hit_top_offset);

        CUSTOM_DRAG_ACTIVE.store(true, Ordering::SeqCst);
        set_ignore_cursor_events_hwnd(hwnd, false);

        std::thread::spawn(move || {
            #[repr(C)]
            #[derive(Default, Clone, Copy)]
            struct POINT {
                x: i32,
                y: i32,
            }
            #[repr(C)]
            #[derive(Default, Clone, Copy)]
            struct RECT {
                left: i32,
                top: i32,
                right: i32,
                bottom: i32,
            }
            #[repr(C)]
            struct MONITORINFO {
                cb_size: u32,
                rc_monitor: RECT,
                rc_work: RECT,
                dw_flags: u32,
            }
            #[link(name = "user32")]
            extern "system" {
                fn GetCursorPos(lpPoint: *mut POINT) -> i32;
                fn GetWindowRect(hWnd: isize, lpRect: *mut RECT) -> i32;
                fn SetWindowPos(
                    hWnd: isize,
                    hWndInsertAfter: isize,
                    X: i32,
                    Y: i32,
                    cx: i32,
                    cy: i32,
                    uFlags: u32,
                ) -> i32;
                fn GetAsyncKeyState(vKey: i32) -> i16;
                fn MonitorFromPoint(pt: POINT, dwFlags: u32) -> isize;
                fn GetMonitorInfoW(hMonitor: isize, lpmi: *mut MONITORINFO) -> i32;
            }
            const HWND_TOPMOST: isize = -1;
            const SWP_NOSIZE: u32 = 0x0001;
            const SWP_NOACTIVATE: u32 = 0x0010;
            const SWP_NOOWNERZORDER: u32 = 0x0200;
            const MONITOR_DEFAULTTONEAREST: u32 = 2;

            unsafe {
                make_overlay_borderless(hwnd);
                let mut start_cursor = POINT::default();
                let mut start_rect = RECT::default();
                GetCursorPos(&mut start_cursor);
                GetWindowRect(hwnd, &mut start_rect);

                let offset_x = start_cursor.x - start_rect.left;
                let offset_y = start_cursor.y - start_rect.top;
                let mut last_x = start_rect.left;
                let mut last_y = start_rect.top;

                while (GetAsyncKeyState(0x01) as u16 & 0x8000) != 0 {
                    let mut cur = POINT::default();
                    GetCursorPos(&mut cur);

                    let new_x = cur.x - offset_x;
                    let mut new_y = cur.y - offset_y;

                    let hmon = MonitorFromPoint(cur, MONITOR_DEFAULTTONEAREST);
                    if hmon != 0 {
                        let mut mi = MONITORINFO {
                            cb_size: std::mem::size_of::<MONITORINFO>() as u32,
                            rc_monitor: RECT::default(),
                            rc_work: RECT::default(),
                            dw_flags: 0,
                        };
                        if GetMonitorInfoW(hmon, &mut mi) != 0 {
                            let min_y = mi.rc_monitor.top - effective_top_offset;
                            if cur.y <= mi.rc_monitor.top + 4 || new_y <= min_y + 4 {
                                new_y = min_y;
                            }
                        }
                    }

                    if new_x != last_x || new_y != last_y {
                        SetWindowPos(
                            hwnd,
                            HWND_TOPMOST,
                            new_x,
                            new_y,
                            0,
                            0,
                            SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
                        );
                        last_x = new_x;
                        last_y = new_y;
                    }

                    std::thread::sleep(std::time::Duration::from_millis(8));
                }

                SetWindowPos(
                    hwnd,
                    HWND_TOPMOST,
                    last_x,
                    last_y,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
                );

                CUSTOM_DRAG_ACTIVE.store(false, Ordering::SeqCst);
                let _ = window.emit(
                    "custom-drag-ended",
                    serde_json::json!({
                        "x": last_x,
                        "y": last_y
                    }),
                );
            }
        });
    }
    Ok(())
}

// ============================================================================
// УМНЫЙ ЗАХВАТ ОКНА СТАРТА ЗАПИСИ И ЯКОРЬ ВСТАВКИ (📌)
// ============================================================================

#[derive(Clone, Debug)]
struct TargetWindowInfo {
    root_hwnd: isize,
    focus_hwnd: isize,
    process_id: u32,
    app_name: String,
    window_title: String,
    badge_offset_x: i32,
    badge_offset_y: i32,
    badge_from_right: bool,
    badge_from_bottom: bool,
    drop_click_offset: Option<(i32, i32, bool, bool)>,
    captured_at: std::time::Instant,
}

static ANCHOR_ACTIVE: AtomicBool = AtomicBool::new(false);
static ANCHOR_DRAG_ACTIVE: AtomicBool = AtomicBool::new(false);
static ANCHOR_NEEDS_REFOCUS_CLICK: AtomicBool = AtomicBool::new(false);

lazy_static::lazy_static! {
    static ref ANCHOR_STATE: Mutex<Option<TargetWindowInfo>> = Mutex::new(None);
    static ref RECORDING_START_TARGET: Mutex<Option<TargetWindowInfo>> = Mutex::new(None);
    static ref LAST_EXTERNAL_FG: Mutex<Option<(isize, isize, u32)>> = Mutex::new(None);
    // (win_x, win_y, w_phys, h_phys, visible, occluded)
    static ref ANCHOR_LAST_GEOM: Mutex<(i32, i32, i32, i32, bool, bool)> = Mutex::new((0, 0, 0, 0, false, false));
}

fn compute_edge_offset(
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
    pt_x: i32,
    pt_y: i32,
) -> (i32, i32, bool, bool) {
    let w = (right - left).max(1);
    let h = (bottom - top).max(1);
    let from_right = (pt_x - left) > (w / 2);
    let from_bottom = (pt_y - top) > (h / 2);
    let off_x = if from_right { right - pt_x } else { pt_x - left };
    let off_y = if from_bottom { bottom - pt_y } else { pt_y - top };
    (off_x, off_y, from_right, from_bottom)
}

fn resolve_edge_offset(
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
    off_x: i32,
    off_y: i32,
    from_right: bool,
    from_bottom: bool,
    margin: i32,
) -> (i32, i32) {
    let raw_x = if from_right { right - off_x } else { left + off_x };
    let raw_y = if from_bottom { bottom - off_y } else { top + off_y };
    let min_x = left + margin;
    let max_x = right - margin;
    let min_y = top + margin;
    let max_y = bottom - margin;
    let x = if min_x <= max_x { raw_x.clamp(min_x, max_x) } else { left + (right - left) / 2 };
    let y = if min_y <= max_y { raw_y.clamp(min_y, max_y) } else { top + (bottom - top) / 2 };
    (x, y)
}

fn is_anchor_currently_active() -> bool {
    ANCHOR_ACTIVE.load(Ordering::Relaxed)
}

#[cfg(target_os = "windows")]
fn is_own_process_hwnd(hwnd: isize) -> bool {
    if hwnd == 0 {
        return false;
    }
    use winapi::um::processthreadsapi::GetCurrentProcessId;
    use winapi::um::winuser::GetWindowThreadProcessId;
    unsafe {
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd as _, &mut pid);
        pid != 0 && pid == GetCurrentProcessId()
    }
}

#[cfg(not(target_os = "windows"))]
fn is_own_process_hwnd(_hwnd: isize) -> bool {
    false
}

#[cfg(target_os = "windows")]
fn is_own_process_foreground() -> bool {
    use winapi::um::winuser::GetForegroundWindow;
    let fg = unsafe { GetForegroundWindow() as isize };
    is_own_process_hwnd(fg)
}

#[cfg(not(target_os = "windows"))]
fn is_own_process_foreground() -> bool {
    false
}

#[cfg(target_os = "windows")]
fn get_hwnd_pid(hwnd: isize) -> u32 {
    if hwnd == 0 {
        return 0;
    }
    use winapi::um::winuser::GetWindowThreadProcessId;
    unsafe {
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd as _, &mut pid);
        pid
    }
}

#[cfg(target_os = "windows")]
fn get_hwnd_class_lower(hwnd: isize) -> String {
    if hwnd == 0 {
        return String::new();
    }
    use winapi::um::winuser::GetClassNameW;
    let mut buf = [0u16; 256];
    let len = unsafe { GetClassNameW(hwnd as _, buf.as_mut_ptr(), 256) };
    if len > 0 {
        String::from_utf16_lossy(&buf[..len as usize]).to_lowercase()
    } else {
        String::new()
    }
}

#[cfg(target_os = "windows")]
fn is_shell_or_desktop_class(class_lower: &str) -> bool {
    class_lower.contains("progman")
        || class_lower.contains("workerw")
        || class_lower.contains("shell_traywnd")
        || class_lower.contains("shell_secondarytraywnd")
        || class_lower.contains("notifyiconoverflowwindow")
        || class_lower.contains("multitaskingviewframe")
}

#[cfg(target_os = "windows")]
fn is_hwnd_insertable(hwnd: isize) -> bool {
    if hwnd == 0 {
        return false;
    }
    use winapi::um::winuser::{GetAncestor, IsWindow};
    unsafe {
        if IsWindow(hwnd as _) == 0 {
            return false;
        }
        if is_own_process_hwnd(hwnd) {
            return false;
        }
        let class_self = get_hwnd_class_lower(hwnd);
        if is_shell_or_desktop_class(&class_self) {
            return false;
        }
        let root = GetAncestor(hwnd as _, 2) as isize; // GA_ROOT
        if root != 0 && root != hwnd {
            if is_own_process_hwnd(root) {
                return false;
            }
            let class_root = get_hwnd_class_lower(root);
            if is_shell_or_desktop_class(&class_root) {
                return false;
            }
        }
        true
    }
}

#[cfg(target_os = "windows")]
fn get_hwnd_identity(root_hwnd: isize) -> (u32, String, String) {
    use winapi::um::handleapi::CloseHandle;
    use winapi::um::processthreadsapi::OpenProcess;
    use winapi::um::winuser::{GetWindowTextW, GetWindowThreadProcessId};
    #[link(name = "kernel32")]
    extern "system" {
        fn QueryFullProcessImageNameW(
            hProcess: *mut std::ffi::c_void,
            dwFlags: u32,
            lpExeName: *mut u16,
            lpdwSize: *mut u32,
        ) -> i32;
    }

    let mut pid: u32 = 0;
    let mut title = String::new();
    let mut app_name = "Окно ввода".to_string();

    unsafe {
        GetWindowThreadProcessId(root_hwnd as _, &mut pid);
        let mut tbuf = [0u16; 512];
        let tlen = GetWindowTextW(root_hwnd as _, tbuf.as_mut_ptr(), tbuf.len() as i32);
        if tlen > 0 {
            title = String::from_utf16_lossy(&tbuf[..tlen as usize]).trim().to_string();
        }
        if pid != 0 {
            // PROCESS_QUERY_LIMITED_INFORMATION = 0x1000
            let hproc = OpenProcess(0x1000, 0, pid);
            if !hproc.is_null() {
                let mut pbuf = [0u16; 512];
                let mut plen: u32 = pbuf.len() as u32;
                if QueryFullProcessImageNameW(hproc as _, 0, pbuf.as_mut_ptr(), &mut plen) != 0 && plen > 0 {
                    let full = String::from_utf16_lossy(&pbuf[..plen as usize]);
                    if let Some(base) = full.rsplit(&['\\', '/'][..]).next() {
                        let clean = base.strip_suffix(".exe").or_else(|| base.strip_suffix(".EXE")).unwrap_or(base);
                        if !clean.is_empty() {
                            app_name = clean.to_string();
                        }
                    }
                }
                CloseHandle(hproc);
            }
        }
    }
    if title.is_empty() {
        title = app_name.clone();
    }
    (pid, app_name, title)
}

#[cfg(target_os = "windows")]
fn get_thread_focus_and_caret(root_hwnd: isize) -> (isize, Option<(i32, i32)>) {
    use winapi::shared::windef::POINT;
    use winapi::um::winuser::{ClientToScreen, GetGUIThreadInfo, GetWindowThreadProcessId, GUITHREADINFO};
    unsafe {
        let mut pid = 0;
        let tid = GetWindowThreadProcessId(root_hwnd as _, &mut pid);
        if tid == 0 {
            return (0, None);
        }
        let mut gti: GUITHREADINFO = std::mem::zeroed();
        gti.cbSize = std::mem::size_of::<GUITHREADINFO>() as u32;
        if GetGUIThreadInfo(tid, &mut gti) == 0 {
            return (0, None);
        }
        let focus_hwnd = gti.hwndFocus as isize;
        let caret_pos = if !gti.hwndCaret.is_null()
            && (gti.rcCaret.right > gti.rcCaret.left || gti.rcCaret.bottom > gti.rcCaret.top)
        {
            let mut pt = POINT {
                x: gti.rcCaret.left,
                y: gti.rcCaret.top,
            };
            if ClientToScreen(gti.hwndCaret, &mut pt) != 0 {
                Some((pt.x, pt.y))
            } else {
                None
            }
        } else {
            None
        };
        (focus_hwnd, caret_pos)
    }
}

#[cfg(target_os = "windows")]
fn get_monitor_scale_at_point(x: i32, y: i32) -> f64 {
    use winapi::shared::windef::POINT;
    use winapi::um::winuser::{MonitorFromPoint, MONITOR_DEFAULTTONEAREST};
    unsafe {
        let hmon = MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST) as isize;
        if hmon != 0 {
            let mut dpi_x: u32 = 96;
            let mut dpi_y: u32 = 96;
            if GetDpiForMonitor(hmon, 0, &mut dpi_x, &mut dpi_y) == 0 && dpi_x > 0 {
                return (dpi_x as f64 / 96.0).clamp(0.75, 4.0);
            }
        }
    }
    1.0
}

#[cfg(target_os = "windows")]
fn build_target_info(
    root_hwnd: isize,
    focus_hwnd: isize,
    badge_pt: (i32, i32),
    drop_pt: Option<(i32, i32)>,
) -> Option<TargetWindowInfo> {
    use winapi::shared::windef::RECT;
    use winapi::um::winuser::{GetWindowRect, IsWindow};
    if !is_hwnd_insertable(root_hwnd) {
        return None;
    }
    let mut wr = RECT { left: 0, top: 0, right: 0, bottom: 0 };
    unsafe {
        if IsWindow(root_hwnd as _) == 0 || GetWindowRect(root_hwnd as _, &mut wr) == 0 {
            return None;
        }
    }
    let (pid, app_name, window_title) = get_hwnd_identity(root_hwnd);
    if pid == 0 {
        return None;
    }
    let (bx_off, by_off, b_right, b_bot) =
        compute_edge_offset(wr.left, wr.top, wr.right, wr.bottom, badge_pt.0, badge_pt.1);
    let drop_click_offset = drop_pt.map(|(dx, dy)| {
        compute_edge_offset(wr.left, wr.top, wr.right, wr.bottom, dx, dy)
    });
    Some(TargetWindowInfo {
        root_hwnd,
        focus_hwnd,
        process_id: pid,
        app_name,
        window_title,
        badge_offset_x: bx_off,
        badge_offset_y: by_off,
        badge_from_right: b_right,
        badge_from_bottom: b_bot,
        drop_click_offset,
        captured_at: std::time::Instant::now(),
    })
}

#[cfg(target_os = "windows")]
fn capture_recording_start_target_now() {
    use winapi::shared::windef::RECT;
    use winapi::um::winuser::{GetAncestor, GetForegroundWindow, GetWindowRect, IsWindow};
    let fg = unsafe { GetForegroundWindow() as isize };
    let (root_hwnd, focus_hwnd) = if is_hwnd_insertable(fg) {
        let root = unsafe {
            let r = GetAncestor(fg as _, 2) as isize;
            if r != 0 { r } else { fg }
        };
        let (f_hwnd, _) = get_thread_focus_and_caret(root);
        (root, f_hwnd)
    } else if let Ok(guard) = LAST_EXTERNAL_FG.lock() {
        match *guard {
            Some((r, f, pid)) if unsafe { IsWindow(r as _) != 0 } && get_hwnd_pid(r) == pid && is_hwnd_insertable(r) => (r, f),
            _ => return,
        }
    } else {
        return;
    };

    let mut wr = RECT { left: 0, top: 0, right: 0, bottom: 0 };
    unsafe {
        if GetWindowRect(root_hwnd as _, &mut wr) == 0 {
            return;
        }
    }
    let badge_pt = (wr.right - 36, wr.bottom - 52);
    if let Some(info) = build_target_info(root_hwnd, focus_hwnd, badge_pt, None) {
        if let Ok(mut guard) = RECORDING_START_TARGET.lock() {
            *guard = Some(info);
        }
    }
}

#[cfg(target_os = "windows")]
fn capture_recording_start_target_if_needed() {
    let should_capture = RECORDING_START_TARGET
        .lock()
        .map(|g| match g.as_ref() {
            Some(t) => t.captured_at.elapsed() > std::time::Duration::from_millis(1500),
            None => true,
        })
        .unwrap_or(true);
    if should_capture {
        capture_recording_start_target_now();
    }
}

#[cfg(target_os = "windows")]
fn activate_window_reliably(root_hwnd: isize, focus_hwnd: isize) -> bool {
    use winapi::um::processthreadsapi::GetCurrentThreadId;
    use winapi::um::winuser::{
        AttachThreadInput, BringWindowToTop, GetForegroundWindow, GetWindowThreadProcessId,
        IsIconic, IsWindow, SetFocus, SetForegroundWindow, ShowWindow, SW_RESTORE,
    };
    unsafe {
        if root_hwnd == 0 || IsWindow(root_hwnd as _) == 0 {
            return false;
        }
        if IsIconic(root_hwnd as _) != 0 {
            ShowWindow(root_hwnd as _, SW_RESTORE);
            std::thread::sleep(std::time::Duration::from_millis(120));
        }

        let cur_fg = GetForegroundWindow() as isize;
        if cur_fg != root_hwnd {
            let my_tid = GetCurrentThreadId();
            let cur_fg_tid = if cur_fg != 0 {
                GetWindowThreadProcessId(cur_fg as _, std::ptr::null_mut())
            } else {
                0
            };
            let target_tid = GetWindowThreadProcessId(root_hwnd as _, std::ptr::null_mut());

            let attached_cur = if cur_fg_tid != 0 && cur_fg_tid != my_tid {
                AttachThreadInput(my_tid, cur_fg_tid, 1) != 0
            } else {
                false
            };
            let attached_tgt = if target_tid != 0 && target_tid != my_tid && target_tid != cur_fg_tid {
                AttachThreadInput(my_tid, target_tid, 1) != 0
            } else {
                false
            };

            BringWindowToTop(root_hwnd as _);
            SetForegroundWindow(root_hwnd as _);

            if focus_hwnd != 0 && focus_hwnd != root_hwnd && IsWindow(focus_hwnd as _) != 0 {
                SetFocus(focus_hwnd as _);
            }

            if attached_tgt {
                AttachThreadInput(my_tid, target_tid, 0);
            }
            if attached_cur {
                AttachThreadInput(my_tid, cur_fg_tid, 0);
            }

            // Fallback-трюк через собственное окно при редкой блокировке Foreground Lock в Windows
            if (GetForegroundWindow() as isize) != root_hwnd {
                if let Some(app) = APP_HANDLE.lock().unwrap().as_ref() {
                    if let Some(w) = app.get_webview_window("capsule") {
                        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
                        if let Ok(handle) = w.window_handle() {
                            if let RawWindowHandle::Win32(wh) = handle.as_raw() {
                                let cap_hwnd = wh.hwnd.get() as isize;
                                if cap_hwnd != 0 {
                                    SetForegroundWindow(cap_hwnd as _);
                                    SetForegroundWindow(root_hwnd as _);
                                }
                            }
                        }
                    }
                }
            }
        }
        true
    }
}

#[cfg(target_os = "windows")]
fn simulate_left_click_at(screen_x: i32, screen_y: i32, restore_cursor: bool) {
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MOUSEINPUT_RAW {
        dx: i32,
        dy: i32,
        mouseData: u32,
        dwFlags: u32,
        time: u32,
        dwExtraInfo: usize,
    }
    #[repr(C)]
    union INPUT_UNION_MOUSE {
        mi: MOUSEINPUT_RAW,
        _pad: [u8; 32],
    }
    #[repr(C)]
    struct INPUT_MOUSE_WRAPPER {
        type_: u32,
        u: INPUT_UNION_MOUSE,
    }

    use winapi::shared::windef::POINT;
    use winapi::um::winuser::{GetCursorPos, SetCursorPos};
    #[link(name = "user32")]
    extern "system" {
        fn SendInput(cInputs: u32, pInputs: *const INPUT_MOUSE_WRAPPER, cbSize: i32) -> u32;
    }

    const INPUT_MOUSE: u32 = 0;
    const MOUSEEVENTF_LEFTDOWN: u32 = 0x0002;
    const MOUSEEVENTF_LEFTUP: u32 = 0x0004;

    unsafe {
        let mut orig = POINT { x: 0, y: 0 };
        let has_orig = restore_cursor && GetCursorPos(&mut orig) != 0;

        SetCursorPos(screen_x, screen_y);
        std::thread::sleep(std::time::Duration::from_millis(12));

        let down = INPUT_MOUSE_WRAPPER {
            type_: INPUT_MOUSE,
            u: INPUT_UNION_MOUSE {
                mi: MOUSEINPUT_RAW {
                    dx: 0,
                    dy: 0,
                    mouseData: 0,
                    dwFlags: MOUSEEVENTF_LEFTDOWN,
                    time: 0,
                    dwExtraInfo: 0x53494E43,
                },
            },
        };
        let up = INPUT_MOUSE_WRAPPER {
            type_: INPUT_MOUSE,
            u: INPUT_UNION_MOUSE {
                mi: MOUSEINPUT_RAW {
                    dx: 0,
                    dy: 0,
                    mouseData: 0,
                    dwFlags: MOUSEEVENTF_LEFTUP,
                    time: 0,
                    dwExtraInfo: 0x53494E43,
                },
            },
        };
        let inputs = [down, up];
        SendInput(2, inputs.as_ptr(), std::mem::size_of::<INPUT_MOUSE_WRAPPER>() as i32);

        if has_orig {
            std::thread::sleep(std::time::Duration::from_millis(18));
            SetCursorPos(orig.x, orig.y);
        }
    }
}

const ANCHOR_WIN_SIZE_LOGICAL: f64 = 128.0;
const ANCHOR_BADGE_SIZE_LOGICAL: f64 = 30.0;
const ANCHOR_HIT_SIZE_LOGICAL: f64 = 32.0;

#[cfg(target_os = "windows")]
fn update_anchor_hit_rect_phys(scale: f64) {
    let offset = (ANCHOR_WIN_SIZE_LOGICAL - ANCHOR_HIT_SIZE_LOGICAL) * 0.5;
    let radius = ANCHOR_HIT_SIZE_LOGICAL * 0.5;
    let rect = PhysicalHitRect {
        x: (offset * scale).round() as i32,
        y: (offset * scale).round() as i32,
        width: (ANCHOR_HIT_SIZE_LOGICAL * scale).round() as i32,
        height: (ANCHOR_HIT_SIZE_LOGICAL * scale).round() as i32,
        radius: (radius * scale).round() as i32,
    };
    if let Ok(mut guard) = WINDOW_HIT_RECTS.lock() {
        guard.insert("anchor".to_string(), vec![rect]);
    }
}

fn emit_anchor_state(app: &tauri::AppHandle) {
    let payload = if let Ok(guard) = ANCHOR_STATE.lock() {
        if let Some(info) = guard.as_ref() {
            serde_json::json!({
                "active": true,
                "app_name": info.app_name,
                "window_title": info.window_title,
            })
        } else {
            serde_json::json!({
                "active": false,
                "app_name": "",
                "window_title": "",
            })
        }
    } else {
        serde_json::json!({ "active": false, "app_name": "", "window_title": "" })
    };
    let _ = app.emit("anchor-state-changed", payload);
}

#[cfg(target_os = "windows")]
fn get_anchor_hwnd(app: &tauri::AppHandle) -> Option<isize> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let w = app.get_webview_window("anchor")?;
    let handle = w.window_handle().ok()?;
    match handle.as_raw() {
        RawWindowHandle::Win32(wh) => Some(wh.hwnd.get() as isize),
        _ => None,
    }
}

#[cfg(target_os = "windows")]
fn clear_anchor_internal(app: &tauri::AppHandle, show_toast: bool) {
    ANCHOR_ACTIVE.store(false, Ordering::SeqCst);
    if let Ok(mut guard) = ANCHOR_STATE.lock() {
        *guard = None;
    }
    ANCHOR_NEEDS_REFOCUS_CLICK.store(false, Ordering::SeqCst);
    if let Ok(mut geom) = ANCHOR_LAST_GEOM.lock() {
        *geom = (0, 0, 0, 0, false, false);
    }
    if let Some(w) = app.get_webview_window("anchor") {
        let _ = w.emit("window-visibility", serde_json::json!({ "visible": false }));
    }
    if let Some(anchor_hwnd) = get_anchor_hwnd(app) {
        use winapi::um::winuser::{ShowWindow, SW_HIDE};
        unsafe {
            ShowWindow(anchor_hwnd as _, SW_HIDE);
        }
    }
    emit_anchor_state(app);
    if show_toast {
        let _ = app.emit(
            "anchor-toast",
            serde_json::json!({ "message": "🔓 Якорь вставки снят", "is_error": false }),
        );
    }
}

#[cfg(not(target_os = "windows"))]
fn clear_anchor_internal(app: &tauri::AppHandle, show_toast: bool) {
    ANCHOR_ACTIVE.store(false, Ordering::SeqCst);
    if let Ok(mut guard) = ANCHOR_STATE.lock() {
        *guard = None;
    }
    emit_anchor_state(app);
    if show_toast {
        let _ = app.emit(
            "anchor-toast",
            serde_json::json!({ "message": "🔓 Якорь вставки снят", "is_error": false }),
        );
    }
}

#[cfg(target_os = "windows")]
fn pin_window_from_focus(app: &tauri::AppHandle, target_root: isize, target_focus: isize) -> bool {
    use winapi::shared::windef::{POINT, RECT};
    use winapi::um::winuser::{GetCursorPos, GetWindowRect};

    if !is_hwnd_insertable(target_root) {
        return false;
    }
    let mut wr = RECT { left: 0, top: 0, right: 0, bottom: 0 };
    if unsafe { GetWindowRect(target_root as _, &mut wr) } == 0 {
        return false;
    }
    let (auto_focus, caret_opt) = get_thread_focus_and_caret(target_root);
    let eff_focus = if target_focus != 0 { target_focus } else { auto_focus };
    let mut cur = POINT { x: 0, y: 0 };
    let has_cur = unsafe { GetCursorPos(&mut cur) != 0 };

    let scale = get_monitor_scale_at_point(
        (wr.left + wr.right) / 2,
        (wr.top + wr.bottom) / 2,
    );

    let raw_badge = if let Some((cx, cy)) = caret_opt {
        (cx + (20.0 * scale) as i32, cy - (14.0 * scale) as i32)
    } else if has_cur
        && cur.x >= wr.left + 16
        && cur.x <= wr.right - 16
        && cur.y >= wr.top + 16
        && cur.y <= wr.bottom - 16
    {
        (cur.x + (20.0 * scale) as i32, cur.y - (16.0 * scale) as i32)
    } else {
        (wr.right - (42.0 * scale) as i32, wr.bottom - (58.0 * scale) as i32)
    };

    let margin = (20.0 * scale).round() as i32;
    let clamped_x = if wr.left + margin <= wr.right - margin {
        raw_badge.0.clamp(wr.left + margin, wr.right - margin)
    } else {
        (wr.left + wr.right) / 2
    };
    let clamped_y = if wr.top + margin <= wr.bottom - margin {
        raw_badge.1.clamp(wr.top + margin, wr.bottom - margin)
    } else {
        (wr.top + wr.bottom) / 2
    };

    let Some(info) = build_target_info(target_root, eff_focus, (clamped_x, clamped_y), None) else {
        return false;
    };
    let label_name = if !info.window_title.is_empty() && info.window_title != info.app_name {
        let short: String = info.window_title.chars().take(34).collect();
        if info.window_title.chars().count() > 34 {
            format!("{}…", short)
        } else {
            short
        }
    } else {
        info.app_name.clone()
    };

    if let Ok(mut guard) = ANCHOR_STATE.lock() {
        *guard = Some(info);
    }
    ANCHOR_ACTIVE.store(true, Ordering::SeqCst);
    ANCHOR_NEEDS_REFOCUS_CLICK.store(false, Ordering::SeqCst);
    if let Ok(mut geom) = ANCHOR_LAST_GEOM.lock() {
        *geom = (0, 0, 0, 0, false, false);
    }
    sync_anchor_beacon_position(app);
    emit_anchor_state(app);
    let _ = app.emit(
        "anchor-toast",
        serde_json::json!({
            "message": format!("📌 Якорь закреплён: {}", label_name),
            "is_error": false
        }),
    );
    true
}

#[cfg(target_os = "windows")]
fn update_last_external_fg_and_click_state(fg: isize, fg_changed: bool, lbutton_down: bool) {
    use winapi::shared::windef::{POINT, RECT};
    use winapi::um::winuser::{GetAncestor, GetCursorPos, GetWindowRect};

    if fg_changed && fg != 0 && !is_own_process_hwnd(fg) {
        if is_hwnd_insertable(fg) {
            let root = unsafe {
                let r = GetAncestor(fg as _, 2) as isize;
                if r != 0 { r } else { fg }
            };
            let pid = get_hwnd_pid(root);
            let (focus_hwnd, _) = get_thread_focus_and_caret(root);
            if let Ok(mut guard) = LAST_EXTERNAL_FG.lock() {
                *guard = Some((root, focus_hwnd, pid));
            }
        } else {
            // Рабочий стол / панель задач — сбрасываем, чтобы клик по капсуле не вставлял в закрытое/неактуальное окно
            if let Ok(mut guard) = LAST_EXTERNAL_FG.lock() {
                *guard = None;
            }
        }
    }

    if lbutton_down
        && ANCHOR_ACTIVE.load(Ordering::Relaxed)
        && !ANCHOR_DRAG_ACTIVE.load(Ordering::Relaxed)
    {
        let check_info = ANCHOR_STATE
            .lock()
            .ok()
            .and_then(|g| g.as_ref().and_then(|a| a.drop_click_offset.map(|d| (a.root_hwnd, d))));
        if let Some((root_hwnd, (dx_off, dy_off, from_right, from_bottom))) = check_info {
            if fg == root_hwnd {
                let mut pt = POINT { x: 0, y: 0 };
                let mut wr = RECT { left: 0, top: 0, right: 0, bottom: 0 };
                unsafe {
                    if GetCursorPos(&mut pt) != 0 && GetWindowRect(root_hwnd as _, &mut wr) != 0 {
                        let (tx, ty) = resolve_edge_offset(
                            wr.left, wr.top, wr.right, wr.bottom,
                            dx_off, dy_off, from_right, from_bottom, 8,
                        );
                        let dx = (pt.x - tx) as f64;
                        let dy = (pt.y - ty) as f64;
                        if (dx * dx + dy * dy).sqrt() > 55.0 {
                            ANCHOR_NEEDS_REFOCUS_CLICK.store(true, Ordering::Relaxed);
                        }
                    }
                }
            }
        }
    }
}

#[cfg(target_os = "windows")]
fn sync_anchor_beacon_position(app: &tauri::AppHandle) {
    if !ANCHOR_ACTIVE.load(Ordering::Relaxed) || ANCHOR_DRAG_ACTIVE.load(Ordering::Relaxed) {
        return;
    }

    let anchor_opt = ANCHOR_STATE.lock().ok().and_then(|g| g.clone());
    let Some(anchor) = anchor_opt else {
        return;
    };

    use winapi::shared::windef::{POINT, RECT};
    use winapi::um::winuser::{
        GetAncestor, GetWindowRect, IsIconic, IsWindow, IsWindowVisible, SetWindowPos, ShowWindow,
        WindowFromPoint, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOOWNERZORDER, SWP_SHOWWINDOW, SW_HIDE,
    };

    let alive = unsafe { IsWindow(anchor.root_hwnd as _) != 0 } && get_hwnd_pid(anchor.root_hwnd) == anchor.process_id;
    if !alive {
        clear_anchor_internal(app, false);
        return;
    }

    let Some(anchor_hwnd) = get_anchor_hwnd(app) else {
        return;
    };

    let minimized_or_hidden = unsafe {
        IsIconic(anchor.root_hwnd as _) != 0 || IsWindowVisible(anchor.root_hwnd as _) == 0
    };
    if minimized_or_hidden {
        let should_hide = ANCHOR_LAST_GEOM.lock().map(|g| g.4).unwrap_or(true);
        if should_hide {
            unsafe {
                ShowWindow(anchor_hwnd as _, SW_HIDE);
            }
            if let Ok(mut g) = ANCHOR_LAST_GEOM.lock() {
                g.4 = false;
            }
        }
        return;
    }

    let mut wr = RECT { left: 0, top: 0, right: 0, bottom: 0 };
    if unsafe { GetWindowRect(anchor.root_hwnd as _, &mut wr) } == 0 {
        return;
    }

    let approx_scale = get_monitor_scale_at_point((wr.left + wr.right) / 2, (wr.top + wr.bottom) / 2);
    let margin = (18.0 * approx_scale).round() as i32;
    let (bx, by) = resolve_edge_offset(
        wr.left,
        wr.top,
        wr.right,
        wr.bottom,
        anchor.badge_offset_x,
        anchor.badge_offset_y,
        anchor.badge_from_right,
        anchor.badge_from_bottom,
        margin,
    );

    let scale = get_monitor_scale_at_point(bx, by);
    let w_phys = (ANCHOR_WIN_SIZE_LOGICAL * scale).round() as i32;
    let h_phys = (ANCHOR_WIN_SIZE_LOGICAL * scale).round() as i32;
    let win_x = bx - w_phys / 2;
    let win_y = by - h_phys / 2;

    // Если клики сейчас проходят сквозь прозрачный бейдж (мышь не над ним), проверяем, перекрыто ли окно другим окном
    let ignore_active = WINDOW_IGNORE_STATE
        .lock()
        .ok()
        .and_then(|g| g.get("anchor").copied())
        .unwrap_or(false);
    let occluded = if ignore_active {
        unsafe {
            let under = WindowFromPoint(POINT { x: bx, y: by }) as isize;
            if under == 0 {
                false
            } else {
                let under_root = GetAncestor(under as _, 2) as isize;
                under_root != 0 && under_root != anchor.root_hwnd && !is_own_process_hwnd(under_root)
            }
        }
    } else {
        false
    };

    let (prev_x, prev_y, prev_w, prev_h, prev_vis, prev_occ) = ANCHOR_LAST_GEOM
        .lock()
        .map(|g| *g)
        .unwrap_or((0, 0, 0, 0, false, false));

    if prev_x != win_x || prev_y != win_y || prev_w != w_phys || prev_h != h_phys || !prev_vis {
        make_overlay_borderless(anchor_hwnd);
        update_anchor_hit_rect_phys(scale);
        unsafe {
            SetWindowPos(
                anchor_hwnd as _,
                HWND_TOPMOST,
                win_x,
                win_y,
                w_phys,
                h_phys,
                SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_SHOWWINDOW,
            );
        }
        make_overlay_borderless(anchor_hwnd);
    }

    if prev_occ != occluded || !prev_vis {
        if let Some(w) = app.get_webview_window("anchor") {
            let _ = w.emit("anchor-occluded", serde_json::json!({ "occluded": occluded }));
        }
    }

    if let Ok(mut g) = ANCHOR_LAST_GEOM.lock() {
        *g = (win_x, win_y, w_phys, h_phys, true, occluded);
    }
}

#[tauri::command]
fn get_anchor_state() -> serde_json::Value {
    if let Ok(guard) = ANCHOR_STATE.lock() {
        if let Some(info) = guard.as_ref() {
            return serde_json::json!({
                "active": true,
                "app_name": info.app_name,
                "window_title": info.window_title,
            });
        }
    }
    serde_json::json!({ "active": false, "app_name": "", "window_title": "" })
}

#[tauri::command]
fn clear_anchor(app_handle: tauri::AppHandle) -> Result<(), String> {
    clear_anchor_internal(&app_handle, true);
    Ok(())
}

#[tauri::command]
fn toggle_anchor_hotkey(app_handle: tauri::AppHandle) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        if is_anchor_currently_active() {
            clear_anchor_internal(&app_handle, true);
            return Ok(());
        }
        use winapi::shared::windef::POINT;
        use winapi::um::winuser::{
            GetAncestor, GetCursorPos, GetForegroundWindow, IsWindow, WindowFromPoint,
        };
        let fg = unsafe { GetForegroundWindow() as isize };
        let pinned = if is_hwnd_insertable(fg) {
            let root = unsafe {
                let r = GetAncestor(fg as _, 2) as isize;
                if r != 0 { r } else { fg }
            };
            pin_window_from_focus(&app_handle, root, 0)
        } else {
            // Если фокус сейчас на SincPro или системном окне — пробуем окно под курсором мыши
            let mut cursor_pinned = false;
            unsafe {
                let mut pt = POINT { x: 0, y: 0 };
                if GetCursorPos(&mut pt) != 0 {
                    let hover_hwnd = WindowFromPoint(pt) as isize;
                    if hover_hwnd != 0 {
                        let root = GetAncestor(hover_hwnd as _, 2) as isize;
                        let target_root = if root != 0 { root } else { hover_hwnd };
                        if !is_own_process_hwnd(target_root) && is_hwnd_insertable(target_root) {
                            let _ = activate_window_reliably(target_root, 0);
                            cursor_pinned = pin_window_from_focus(&app_handle, target_root, 0);
                        }
                    }
                }
            }
            if cursor_pinned {
                true
            } else if let Ok(guard) = LAST_EXTERNAL_FG.lock() {
                match *guard {
                    Some((root, focus, pid))
                        if unsafe { IsWindow(root as _) != 0 }
                            && get_hwnd_pid(root) == pid
                            && is_hwnd_insertable(root) =>
                    {
                        pin_window_from_focus(&app_handle, root, focus)
                    }
                    _ => false,
                }
            } else {
                false
            }
        };
        if !pinned {
            let _ = app_handle.emit(
                "anchor-toast",
                serde_json::json!({
                    "message": "Поставьте курсор в нужное окно ввода или перетащите 📌 мышкой",
                    "is_error": true
                }),
            );
        }
    }
    Ok(())
}

#[tauri::command]
async fn start_anchor_pin_drag(app_handle: tauri::AppHandle, from_beacon: bool) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        if ANCHOR_DRAG_ACTIVE.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        let app_clone = app_handle.clone();
        std::thread::spawn(move || {
            use winapi::shared::windef::{POINT, RECT};
            use winapi::um::winuser::{
                GetAncestor, GetAsyncKeyState, GetCursorPos, GetWindowRect, IsWindow,
                SetWindowPos, ShowWindow, WindowFromPoint, HWND_TOPMOST, SWP_NOACTIVATE,
                SWP_NOOWNERZORDER, SWP_SHOWWINDOW, SW_HIDE,
            };

            let Some(anchor_hwnd) = get_anchor_hwnd(&app_clone) else {
                ANCHOR_DRAG_ACTIVE.store(false, Ordering::SeqCst);
                return;
            };

            make_overlay_borderless(anchor_hwnd);
            // Пропускаем клики сквозь перетаскиваемый бейдж, чтобы WindowFromPoint видел целевое окно под курсором
            set_ignore_cursor_events_hwnd(anchor_hwnd, true);

            let mut start_pt = POINT { x: 0, y: 0 };
            unsafe {
                GetCursorPos(&mut start_pt);
            }

            let mut dragged = false;
            let mut cancelled = false;
            let mut end_pt = start_pt;

            loop {
                unsafe {
                    if (GetAsyncKeyState(0x1B) as u16 & 0x8000) != 0 {
                        cancelled = true;
                        break;
                    }
                    if (GetAsyncKeyState(0x01) as u16 & 0x8000) == 0 {
                        break;
                    }
                    let mut cur = POINT { x: 0, y: 0 };
                    if GetCursorPos(&mut cur) != 0 {
                        end_pt = cur;
                        let dx = (cur.x - start_pt.x) as f64;
                        let dy = (cur.y - start_pt.y) as f64;
                        let dist = (dx * dx + dy * dy).sqrt();
                        if !dragged && dist >= 6.0 {
                            dragged = true;
                            let _ = app_clone.emit("anchor-drag-state", serde_json::json!({ "dragging": true }));
                        }
                        if dragged {
                            let scale = get_monitor_scale_at_point(cur.x, cur.y);
                            let w_phys = (ANCHOR_WIN_SIZE_LOGICAL * scale).round() as i32;
                            let h_phys = (ANCHOR_WIN_SIZE_LOGICAL * scale).round() as i32;
                            update_anchor_hit_rect_phys(scale);
                            SetWindowPos(
                                anchor_hwnd as _,
                                HWND_TOPMOST,
                                cur.x - w_phys / 2,
                                cur.y - h_phys / 2,
                                w_phys,
                                h_phys,
                                SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_SHOWWINDOW,
                            );
                        }
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(8));
            }

            let _ = app_clone.emit("anchor-drag-state", serde_json::json!({ "dragging": false }));

            if cancelled {
                if !from_beacon && !is_anchor_currently_active() {
                    unsafe {
                        ShowWindow(anchor_hwnd as _, SW_HIDE);
                    }
                }
                if let Ok(mut g) = ANCHOR_LAST_GEOM.lock() {
                    *g = (0, 0, 0, 0, false, false);
                }
            } else if !dragged {
                if from_beacon {
                    clear_anchor_internal(&app_clone, true);
                } else if is_anchor_currently_active() {
                    clear_anchor_internal(&app_clone, true);
                } else {
                    let prev_ext = LAST_EXTERNAL_FG.lock().ok().and_then(|g| *g);
                    let pinned = match prev_ext {
                        Some((root, focus, pid))
                            if unsafe { IsWindow(root as _) != 0 }
                                && get_hwnd_pid(root) == pid
                                && is_hwnd_insertable(root) =>
                        {
                            pin_window_from_focus(&app_clone, root, focus)
                        }
                        _ => false,
                    };
                    if !pinned {
                        let _ = app_clone.emit(
                            "anchor-toast",
                            serde_json::json!({
                                "message": "Перетащите 📌 на нужное поле ввода или нажмите Alt+A внутри окна",
                                "is_error": false
                            }),
                        );
                    }
                }
            } else {
                // Пользователь отпустил перетаскиваемый 📌 в точке end_pt
                let hwnd_at = unsafe { WindowFromPoint(end_pt) as isize };
                let root_hwnd = unsafe {
                    if hwnd_at != 0 {
                        let r = GetAncestor(hwnd_at as _, 2) as isize;
                        if r != 0 { r } else { hwnd_at }
                    } else {
                        0
                    }
                };

                if is_own_process_hwnd(root_hwnd) {
                    if from_beacon {
                        clear_anchor_internal(&app_clone, true);
                    } else {
                        unsafe {
                            ShowWindow(anchor_hwnd as _, SW_HIDE);
                        }
                        if let Ok(mut g) = ANCHOR_LAST_GEOM.lock() {
                            *g = (0, 0, 0, 0, false, false);
                        }
                    }
                } else if !is_hwnd_insertable(root_hwnd) {
                    if !from_beacon && !is_anchor_currently_active() {
                        unsafe {
                            ShowWindow(anchor_hwnd as _, SW_HIDE);
                        }
                    }
                    if let Ok(mut g) = ANCHOR_LAST_GEOM.lock() {
                        *g = (0, 0, 0, 0, false, false);
                    }
                    let _ = app_clone.emit(
                        "anchor-toast",
                        serde_json::json!({
                            "message": "Нельзя закрепить на рабочем столе — перетащите 📌 на окно ввода",
                            "is_error": true
                        }),
                    );
                } else {
                    // Активируем целевое окно и ставим каретку кликом точно в точку броска 📌
                    let _ = activate_window_reliably(root_hwnd, hwnd_at);
                    std::thread::sleep(std::time::Duration::from_millis(25));
                    simulate_left_click_at(end_pt.x, end_pt.y, false);
                    std::thread::sleep(std::time::Duration::from_millis(45));

                    let (focus_hwnd, _) = get_thread_focus_and_caret(root_hwnd);
                    let mut wr = RECT { left: 0, top: 0, right: 0, bottom: 0 };
                    let rect_ok = unsafe { GetWindowRect(root_hwnd as _, &mut wr) != 0 };
                    let scale = get_monitor_scale_at_point(end_pt.x, end_pt.y);
                    let raw_bx = end_pt.x + (22.0 * scale).round() as i32;
                    let raw_by = end_pt.y - (18.0 * scale).round() as i32;
                    let (bx, by) = if rect_ok {
                        let margin = (20.0 * scale).round() as i32;
                        let cx = if wr.left + margin <= wr.right - margin {
                            raw_bx.clamp(wr.left + margin, wr.right - margin)
                        } else {
                            raw_bx
                        };
                        let cy = if wr.top + margin <= wr.bottom - margin {
                            raw_by.clamp(wr.top + margin, wr.bottom - margin)
                        } else {
                            raw_by
                        };
                        (cx, cy)
                    } else {
                        (raw_bx, raw_by)
                    };

                    if let Some(info) = build_target_info(root_hwnd, focus_hwnd, (bx, by), Some((end_pt.x, end_pt.y))) {
                        let label_name = if !info.window_title.is_empty() && info.window_title != info.app_name {
                            let short: String = info.window_title.chars().take(34).collect();
                            if info.window_title.chars().count() > 34 {
                                format!("{}…", short)
                            } else {
                                short
                            }
                        } else {
                            info.app_name.clone()
                        };
                        if let Ok(mut guard) = ANCHOR_STATE.lock() {
                            *guard = Some(info);
                        }
                        ANCHOR_ACTIVE.store(true, Ordering::SeqCst);
                        ANCHOR_NEEDS_REFOCUS_CLICK.store(false, Ordering::SeqCst);
                        if let Ok(mut g) = ANCHOR_LAST_GEOM.lock() {
                            *g = (0, 0, 0, 0, false, false);
                        }
                        emit_anchor_state(&app_clone);
                        let _ = app_clone.emit(
                            "anchor-toast",
                            serde_json::json!({
                                "message": format!("📌 Якорь закреплён: {}", label_name),
                                "is_error": false
                            }),
                        );
                    }
                }
            }

            // Возвращаем кликабельность бейджа (следующий цикл hit-test точнее выставит регион)
            set_ignore_cursor_events_hwnd(anchor_hwnd, false);
            ANCHOR_DRAG_ACTIVE.store(false, Ordering::SeqCst);
            sync_anchor_beacon_position(&app_clone);
        });
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn is_insertion_possible() -> bool {
    #[link(name = "user32")]
    extern "system" {
        fn GetForegroundWindow() -> isize;
    }
    let hwnd = unsafe { GetForegroundWindow() };
    is_hwnd_insertable(hwnd)
}

#[cfg(target_os = "windows")]
fn simulate_ctrl_v() {
    #[repr(C)]
    struct INPUT {
        type_: u32,
        u: INPUT_UNION,
    }
    #[repr(C)]
    union INPUT_UNION {
        ki: KEYBDINPUT,
        mi: [u8; 32],
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct KEYBDINPUT {
        wVk: u16,
        wScan: u16,
        dwFlags: u32,
        time: u32,
        dwExtraInfo: usize,
    }
    const INPUT_KEYBOARD: u32 = 1;
    const KEYEVENTF_KEYUP: u32 = 2;
    const VK_CONTROL: u16 = 17;
    const VK_V: u16 = 86;

    #[link(name = "user32")]
    extern "system" {
        fn SendInput(cInputs: u32, pInputs: *const INPUT, cbSize: i32) -> u32;
    }

    unsafe {
        let ctrl_down = INPUT {
            type_: INPUT_KEYBOARD,
            u: INPUT_UNION {
                ki: KEYBDINPUT {
                    wVk: VK_CONTROL,
                    wScan: 0,
                    dwFlags: 0,
                    time: 0,
                    dwExtraInfo: 0x12345678,
                },
            },
        };
        let v_down = INPUT {
            type_: INPUT_KEYBOARD,
            u: INPUT_UNION {
                ki: KEYBDINPUT {
                    wVk: VK_V,
                    wScan: 0,
                    dwFlags: 0,
                    time: 0,
                    dwExtraInfo: 0x12345678,
                },
            },
        };
        let v_up = INPUT {
            type_: INPUT_KEYBOARD,
            u: INPUT_UNION {
                ki: KEYBDINPUT {
                    wVk: VK_V,
                    wScan: 0,
                    dwFlags: KEYEVENTF_KEYUP,
                    time: 0,
                    dwExtraInfo: 0x12345678,
                },
            },
        };
        let ctrl_up = INPUT {
            type_: INPUT_KEYBOARD,
            u: INPUT_UNION {
                ki: KEYBDINPUT {
                    wVk: VK_CONTROL,
                    wScan: 0,
                    dwFlags: KEYEVENTF_KEYUP,
                    time: 0,
                    dwExtraInfo: 0x12345678,
                },
            },
        };

        let inputs = [ctrl_down, v_down, v_up, ctrl_up];
        SendInput(4, inputs.as_ptr(), std::mem::size_of::<INPUT>() as i32);
    }
}

fn show_result_window(app_handle: &tauri::AppHandle, text: String) {
    if let Some(win) = app_handle.get_webview_window("result") {
        let _ = win.emit("set-result-text", text);
        let _ = win.show();
        let _ = win.set_focus();
    }
}

#[tauri::command]
async fn paste_text(app_handle: tauri::AppHandle, text: String) -> Result<bool, String> {
    #[cfg(target_os = "windows")]
    {
        use winapi::shared::windef::RECT;
        use winapi::um::winuser::{GetAncestor, GetForegroundWindow, GetWindowRect, IsWindow};

        // Всегда забираем и сбрасываем снимок окна старта записи, чтобы не протух для будущих сессий
        let start_target_opt = RECORDING_START_TARGET.lock().ok().and_then(|mut g| g.take());
        let anchor_opt = ANCHOR_STATE.lock().ok().and_then(|g| g.clone());

        let cur_fg_raw = unsafe { GetForegroundWindow() as isize };
        let cur_fg_root = if cur_fg_raw != 0 {
            unsafe {
                let r = GetAncestor(cur_fg_raw as _, 2) as isize;
                if r != 0 { r } else { cur_fg_raw }
            }
        } else {
            0
        };
        let prev_external_fg = if cur_fg_root != 0 && !is_own_process_hwnd(cur_fg_root) {
            cur_fg_root
        } else {
            0
        };

        // Приоритет 1: Активный постоянный Якорь вставки 📌
        if let Some(anchor) = anchor_opt {
            let alive = unsafe { IsWindow(anchor.root_hwnd as _) != 0 }
                && get_hwnd_pid(anchor.root_hwnd) == anchor.process_id;
            if !alive {
                clear_anchor_internal(&app_handle, false);
                let _ = app_handle.emit(
                    "anchor-toast",
                    serde_json::json!({
                        "message": "Закреплённое окно было закрыто — якорь снят",
                        "is_error": true
                    }),
                );
            } else {
                log_to_file(&format!(
                    "paste_text: Inserting into pinned anchor '{}' (hwnd=0x{:X})",
                    anchor.window_title, anchor.root_hwnd
                ));
                let backup = backup_clipboard().unwrap_or_default();
                let _ = set_clipboard_text(&text);

                let need_restore_focus = prev_external_fg != 0 && prev_external_fg != anchor.root_hwnd;
                activate_window_reliably(anchor.root_hwnd, anchor.focus_hwnd);
                tokio::time::sleep(std::time::Duration::from_millis(90)).await;

                if ANCHOR_NEEDS_REFOCUS_CLICK.swap(false, Ordering::SeqCst) {
                    if let Some((dx_off, dy_off, from_right, from_bottom)) = anchor.drop_click_offset {
                        let mut wr = RECT { left: 0, top: 0, right: 0, bottom: 0 };
                        if unsafe { GetWindowRect(anchor.root_hwnd as _, &mut wr) } != 0 {
                            let (tx, ty) = resolve_edge_offset(
                                wr.left, wr.top, wr.right, wr.bottom,
                                dx_off, dy_off, from_right, from_bottom, 8,
                            );
                            simulate_left_click_at(tx, ty, true);
                            tokio::time::sleep(std::time::Duration::from_millis(70)).await;
                        }
                    }
                }

                simulate_ctrl_v();
                if let Some(w) = app_handle.get_webview_window("anchor") {
                    let _ = w.emit("anchor-paste-pulse", ());
                }

                tokio::time::sleep(std::time::Duration::from_millis(240)).await;
                if need_restore_focus && unsafe { IsWindow(prev_external_fg as _) != 0 } {
                    activate_window_reliably(prev_external_fg, 0);
                    tokio::time::sleep(std::time::Duration::from_millis(60)).await;
                }
                let _ = restore_clipboard(backup);
                return Ok(true);
            }
        }

        // Приоритет 2: Окно, активное на момент старта записи (если пользователь переключился пока шёл анализ)
        if let Some(start_target) = start_target_opt {
            let alive = unsafe { IsWindow(start_target.root_hwnd as _) != 0 }
                && get_hwnd_pid(start_target.root_hwnd) == start_target.process_id;
            if alive {
                let backup = backup_clipboard().unwrap_or_default();
                let _ = set_clipboard_text(&text);

                let switched_away = prev_external_fg != 0 && prev_external_fg != start_target.root_hwnd;
                if cur_fg_root != start_target.root_hwnd {
                    log_to_file(&format!(
                        "paste_text: Restoring recording-start target '{}' (hwnd=0x{:X})",
                        start_target.window_title, start_target.root_hwnd
                    ));
                    activate_window_reliably(start_target.root_hwnd, start_target.focus_hwnd);
                    tokio::time::sleep(std::time::Duration::from_millis(90)).await;
                } else {
                    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
                }

                simulate_ctrl_v();
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;

                if switched_away && unsafe { IsWindow(prev_external_fg as _) != 0 } {
                    activate_window_reliably(prev_external_fg, 0);
                    tokio::time::sleep(std::time::Duration::from_millis(60)).await;
                }
                let _ = restore_clipboard(backup);
                return Ok(true);
            }
        }

        // Приоритет 3: Текущее окно ввода (или последнее внешнее окно, если фокус был на капсуле)
        if is_own_process_hwnd(cur_fg_raw) {
            if let Some((ext_root, ext_focus, ext_pid)) = LAST_EXTERNAL_FG.lock().ok().and_then(|g| *g) {
                if unsafe { IsWindow(ext_root as _) != 0 } && get_hwnd_pid(ext_root) == ext_pid && is_hwnd_insertable(ext_root) {
                    activate_window_reliably(ext_root, ext_focus);
                    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
                }
            }
        }

        let possible = is_insertion_possible();
        log_to_file(&format!("paste_text: Started. Text length = {}, insertion possible = {}", text.len(), possible));
        if possible {
            let backup = match backup_clipboard() {
                Ok(b) => b,
                Err(e) => {
                    log_to_file(&format!("paste_text: backup_clipboard failed: {}", e));
                    Vec::new()
                }
            };

            let _ = set_clipboard_text(&text);
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            simulate_ctrl_v();
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            let _ = restore_clipboard(backup);
            Ok(true)
        } else {
            show_result_window(&app_handle, text);
            log_to_file("paste_text: Finished (showing result window)");
            Ok(false)
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        show_result_window(&app_handle, text);
        Ok(false)
    }
}

#[tauri::command]
#[cfg(target_os = "windows")]
fn resize_window(window: tauri::Window, width: i32, height: i32) -> Result<(), String> {
    if width <= 0 || height <= 0 {
        return Err("Ширина и высота должны быть положительными".into());
    }
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let hwnd = match window.window_handle().map_err(|e| e.to_string())?.as_raw() {
        RawWindowHandle::Win32(handle) => handle.hwnd.get() as isize,
        _ => return Err("Текущее окно не является Win32 HWND".into()),
    };
    let label = window.label();
    if label == "widget" || label == "capsule" || label == "anchor" {
        make_overlay_borderless(hwnd);
    }
    #[link(name = "user32")]
    extern "system" {
        fn SetWindowPos(hWnd: isize, hWndInsertAfter: isize, X: i32, Y: i32, cx: i32, cy: i32, uFlags: u32) -> i32;
    }
    const HWND_TOPMOST: isize = -1;
    const SWP_NOMOVE: u32 = 0x0002;
    const SWP_NOACTIVATE: u32 = 0x0010;
    const SWP_NOOWNERZORDER: u32 = 0x0200;
    unsafe {
        let res = SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, width, height, SWP_NOMOVE | SWP_NOACTIVATE | SWP_NOOWNERZORDER);
        if res == 0 { return Err("Ошибка SetWindowPos".into()); }
    }
    Ok(())
}

#[tauri::command]
#[cfg(target_os = "windows")]
fn resize_bottom_up_phys(
    window: tauri::Window,
    width: i32,
    height: i32,
    x: i32,
    y: i32,
) -> Result<(), String> {
    if width <= 0 || height <= 0 {
        return Err("Ширина и высота должны быть положительными числами".into());
    }

    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let hwnd = match window.window_handle().map_err(|e| e.to_string())?.as_raw() {
        RawWindowHandle::Win32(handle) => handle.hwnd.get() as isize,
        _ => return Err("Текущее окно не является Win32 HWND".into()),
    };

    let label = window.label();
    if label == "widget" || label == "capsule" || label == "anchor" {
        make_overlay_borderless(hwnd);
    }

    #[link(name = "user32")]
    extern "system" {
        fn SetWindowPos(
            hWnd: isize,
            hWndInsertAfter: isize,
            X: i32,
            Y: i32,
            cx: i32,
            cy: i32,
            uFlags: u32,
        ) -> i32;
        fn ShowWindow(hWnd: isize, nCmdShow: i32) -> i32;
        fn SetForegroundWindow(hWnd: isize) -> i32;
    }

    const HWND_TOPMOST: isize = -1;
    const SWP_NOACTIVATE: u32 = 0x0010;
    const SWP_NOCOPYBITS: u32 = 0x0100;
    const SWP_NOOWNERZORDER: u32 = 0x0200;
    const SWP_SHOWWINDOW: u32 = 0x0040;
    const SWP_FRAMECHANGED: u32 = 0x0020;

    unsafe {
        let res = SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            x,
            y,
            width,
            height,
            SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_NOCOPYBITS | SWP_SHOWWINDOW | SWP_FRAMECHANGED,
        );
        if res == 0 {
            println!("SINC PRO OCR: SetWindowPos FAILED!");
            return Err("Ошибка при вызове SetWindowPos".into());
        }
        
        if label == "ocr" {
            ShowWindow(hwnd, 5); // SW_SHOW
            SetForegroundWindow(hwnd);
        }
    }
    
    // Важно: НЕ вызываем window.set_always_on_top(true) для widget, capsule и anchor,
    // т.к. в tao-0.35.3 это принудительно выставляет WS_CAPTION обратно!
    // Флаг HWND_TOPMOST уже выставлен напрямую через SetWindowPos выше.
    if label != "widget" && label != "capsule" && label != "anchor" {
        let _ = window.set_always_on_top(true);
    } else {
        make_overlay_borderless(hwnd);
    }

    Ok(())
}

#[tauri::command]
#[cfg(not(target_os = "windows"))]
fn resize_bottom_up_phys(
    _window: tauri::Window,
    _width: i32,
    _height: i32,
    _x: i32,
    _y: i32,
) -> Result<(), String> {
    Err("resize_bottom_up_phys реализован только для Windows".into())
}

#[link(name = "shcore")]
extern "system" {
    fn GetDpiForMonitor(hmonitor: isize, dpi_type: u32, dpi_x: *mut u32, dpi_y: *mut u32) -> i32;
}

#[derive(Serialize, Clone, Debug)]
pub struct CursorMonitorInfo {
    pub work_left: i32,
    pub work_top: i32,
    pub work_right: i32,
    pub work_bottom: i32,
    pub scale_factor: f64,
}

#[cfg(target_os = "windows")]
fn get_monitor_info_at_point(x: i32, y: i32) -> (isize, CursorMonitorInfo) {
    #[repr(C)]
    struct POINTL {
        x: i32,
        y: i32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct RECT {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }

    #[repr(C)]
    struct MONITORINFO {
        cb_size: u32,
        rc_monitor: RECT,
        rc_work: RECT,
        dw_flags: u32,
    }

    #[link(name = "user32")]
    extern "system" {
        fn MonitorFromPoint(pt: POINTL, dw_flags: u32) -> isize;
        fn GetMonitorInfoW(h_monitor: isize, lp_mi: *mut MONITORINFO) -> i32;
    }

    const MONITOR_DEFAULTTONEAREST: u32 = 2;

    unsafe {
        let hmon = MonitorFromPoint(POINTL { x, y }, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cb_size: std::mem::size_of::<MONITORINFO>() as u32,
            rc_monitor: RECT::default(),
            rc_work: RECT::default(),
            dw_flags: 0,
        };
        GetMonitorInfoW(hmon, &mut mi);

        let mut dpi_x = 0;
        let mut dpi_y = 0;
        let _ = GetDpiForMonitor(hmon, 0, &mut dpi_x, &mut dpi_y);
        let scale_factor = if dpi_x > 0 { dpi_x as f64 / 96.0 } else { 1.0 };

        (
            hmon,
            CursorMonitorInfo {
                work_left: mi.rc_work.left,
                work_top: mi.rc_work.top,
                work_right: mi.rc_work.right,
                work_bottom: mi.rc_work.bottom,
                scale_factor,
            },
        )
    }
}

#[tauri::command]
#[cfg(target_os = "windows")]
fn get_cursor_monitor() -> Result<CursorMonitorInfo, String> {
    use winapi::shared::windef::POINT;
    use winapi::um::winuser::GetCursorPos;

    unsafe {
        let mut pt = POINT { x: 0, y: 0 };
        GetCursorPos(&mut pt);
        let (_hmon, info) = get_monitor_info_at_point(pt.x, pt.y);
        Ok(info)
    }
}

#[tauri::command]
#[cfg(not(target_os = "windows"))]
fn get_cursor_monitor() -> Result<CursorMonitorInfo, String> {
    Err("get_cursor_monitor реализован только для Windows".into())
}

#[tauri::command]
#[cfg(target_os = "windows")]
fn get_virtual_desktop_rect() -> Result<serde_json::Value, String> {
    use winapi::um::winuser::{GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN};
    unsafe {
        let x = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let y = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let width = GetSystemMetrics(SM_CXVIRTUALSCREEN);
        let height = GetSystemMetrics(SM_CYVIRTUALSCREEN);
        
        println!("SINC PRO OCR: get_virtual_desktop_rect -> x={}, y={}, width={}, height={}", x, y, width, height);
        
        if width == 0 || height == 0 {
            use winapi::um::winuser::{SM_CXSCREEN, SM_CYSCREEN};
            let w = GetSystemMetrics(SM_CXSCREEN);
            let h = GetSystemMetrics(SM_CYSCREEN);
            return Ok(serde_json::json!({ "x": 0, "y": 0, "width": w, "height": h }));
        }
        
        Ok(serde_json::json!({
            "x": x,
            "y": y,
            "width": width,
            "height": height
        }))
    }
}

#[tauri::command]
#[cfg(not(target_os = "windows"))]
fn get_virtual_desktop_rect() -> Result<serde_json::Value, String> {
    Ok(serde_json::json!({ "x": 0, "y": 0, "width": 1920, "height": 1080 }))
}

fn show_and_focus_main_window(app: &tauri::AppHandle) {
    MINIMIZED_STARTUP.store(false, std::sync::atomic::Ordering::SeqCst);
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();

        #[cfg(target_os = "windows")]
        {
            use raw_window_handle::{HasWindowHandle, RawWindowHandle};
            if let Ok(handle) = w.window_handle() {
                if let RawWindowHandle::Win32(win_handle) = handle.as_raw() {
                    let hwnd = win_handle.hwnd.get() as isize;
                    unsafe {
                        use winapi::um::winuser::{
                            BringWindowToTop, IsIconic, SetFocus, SetForegroundWindow,
                            SetWindowPos, ShowWindow, HWND_NOTOPMOST, HWND_TOPMOST,
                            SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SW_RESTORE, SW_SHOW,
                        };
                        let hwnd_ptr = hwnd as winapi::shared::windef::HWND;
                        if IsIconic(hwnd_ptr) != 0 {
                            ShowWindow(hwnd_ptr, SW_RESTORE);
                        } else {
                            ShowWindow(hwnd_ptr, SW_SHOW);
                        }
                        SetWindowPos(
                            hwnd_ptr,
                            HWND_TOPMOST,
                            0,
                            0,
                            0,
                            0,
                            SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
                        );
                        SetWindowPos(
                            hwnd_ptr,
                            HWND_NOTOPMOST,
                            0,
                            0,
                            0,
                            0,
                            SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
                        );
                        BringWindowToTop(hwnd_ptr);
                        SetForegroundWindow(hwnd_ptr);
                        SetFocus(hwnd_ptr);
                    }
                }
            }
        }

        use tauri::Emitter;
        let _ = w.emit("window-visibility", serde_json::json!({ "visible": true }));
        let _ = w.emit("main-shown", ());
    }
}

#[cfg(target_os = "windows")]
fn cleanup_stale_uninstall_entries() {
    const CREATE_NO_WINDOW: u32 = 0x08000000;
    let current_ver = env!("CARGO_PKG_VERSION");

    // 1. Всегда удаляем устаревшие записи от старого идентификатора "tauri-app"
    for stale_key in [
        r"HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\tauri-app",
        r"HKLM\Software\Microsoft\Windows\CurrentVersion\Uninstall\tauri-app",
        r"HKLM\Software\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\tauri-app",
    ] {
        let _ = std::process::Command::new("reg")
            .args(["delete", stale_key, "/f"])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
    }

    // 2. Синхронизируем основную запись SincPro и убираем дубликат между HKCU и HKLM
    let exe_lower = std::env::current_exe()
        .map(|p| p.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let is_program_files = exe_lower.contains("program files");

    if is_program_files {
        let _ = std::process::Command::new("reg")
            .args([
                "delete",
                r"HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\SincPro",
                "/f",
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        let _ = std::process::Command::new("reg")
            .args([
                "add",
                r"HKLM\Software\Microsoft\Windows\CurrentVersion\Uninstall\SincPro",
                "/v",
                "DisplayVersion",
                "/t",
                "REG_SZ",
                "/d",
                current_ver,
                "/f",
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
    } else {
        let _ = std::process::Command::new("reg")
            .args([
                "add",
                r"HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\SincPro",
                "/v",
                "DisplayVersion",
                "/t",
                "REG_SZ",
                "/d",
                current_ver,
                "/f",
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
    }

    // 3. Очищаем дублирующиеся MSI {GUID}-записи от старых версий SincPro / tauri-app в реестре
    for root in [
        r"HKLM\Software\Microsoft\Windows\CurrentVersion\Uninstall",
        r"HKLM\Software\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall",
        r"HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall",
    ] {
        if let Ok(out) = std::process::Command::new("reg")
            .args(["query", root, "/s", "/v", "DisplayName"])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
        {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let mut current_subkey = String::new();
            for line in stdout.lines() {
                let trimmed = line.trim();
                if trimmed.starts_with("HKEY_") {
                    current_subkey = trimmed.to_string();
                } else if trimmed.starts_with("DisplayName") && !current_subkey.is_empty() {
                    let lower = trimmed.to_lowercase();
                    if (lower.contains("sincpro") || lower.contains("tauri-app"))
                        && !current_subkey.ends_with(r"\SincPro")
                    {
                        let _ = std::process::Command::new("reg")
                            .args(["delete", &current_subkey, "/f"])
                            .creation_flags(CREATE_NO_WINDOW)
                            .output();
                    }
                }
            }
        }
    }
}

pub fn run() {
    let minimize_startup = std::env::args().any(|arg| arg == "--minimized");
    MINIMIZED_STARTUP.store(minimize_startup, std::sync::atomic::Ordering::SeqCst);

    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            if !args.iter().any(|arg| arg == "--minimized") {
                show_and_focus_main_window(app);
            }
        }))
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .setup(|app| {
            // Сохраняем handle для отправки событий
            *APP_HANDLE.lock().unwrap() = Some(app.handle().clone());

            #[cfg(target_os = "windows")]
            std::thread::spawn(|| {
                cleanup_stale_uninstall_entries();
            });

            // Загружаем конфигурацию
            let app_handle = app.handle();
            let config = load_config_internal(app_handle).unwrap_or_else(|_| AppConfig::default());

            // Синхронизируем глобальные атомики
            CAPSULE_ENABLED.store(config.capsule_mode, std::sync::atomic::Ordering::SeqCst);
            WIDGET_ENABLED.store(config.widget_mode, std::sync::atomic::Ordering::SeqCst);
            OCR_ENABLED.store(config.ocr_mode_switch, std::sync::atomic::Ordering::SeqCst);
            sync_layout_config(&config);

            // Автозапуск: синхронизируем между config.json и реестром Windows
            // (если при ручной переустановке деинсталлятор стёр ключ в реестре, восстанавливаем его из config.json)
            let reg_autostart = check_autostart_registry().unwrap_or(false);
            match config.autostart_enabled {
                Some(true) => {
                    let _ = apply_autostart_registry(true);
                }
                Some(false) => {
                    if reg_autostart {
                        let _ = apply_autostart_registry(false);
                    }
                }
                None => {
                    if reg_autostart {
                        let _ = apply_autostart_registry(true);
                        let mut updated_cfg = config.clone();
                        updated_cfg.autostart_enabled = Some(true);
                        if let Ok(config_dir) = app.handle().path().app_config_dir() {
                            if let Ok(json_str) = serde_json::to_string_pretty(&updated_cfg) {
                                let _ = std::fs::write(config_dir.join("config.json"), json_str);
                            }
                        }
                    }
                }
            }

            // Устанавливаем Win32 subclass и безрамочный POPUP-стиль ДО показа окон
            #[cfg(target_os = "windows")]
            {
                for label in &["widget", "capsule", "anchor", "update-popup"] {
                    if let Some(w) = app.get_webview_window(label) {
                        ensure_webview_window_borderless(&w);
                    }
                }
            }

            let minimize = MINIMIZED_STARTUP.load(std::sync::atomic::Ordering::SeqCst);
            if !minimize {
                if let Some(w) = app.get_webview_window("main") {
                    let _ = w.show();
                }
                if config.capsule_mode == 2 {
                    if let Some(w) = app.get_webview_window("capsule") {
                        let _ = w.show();
                    }
                }
                if config.widget_mode == 2 {
                    if let Some(w) = app.get_webview_window("widget") {
                        let _ = w.show();
                    }
                }
            }

            #[cfg(target_os = "windows")]
            {
                for label in &["widget", "capsule", "anchor", "update-popup"] {
                    if let Some(w) = app.get_webview_window(label) {
                        ensure_webview_window_borderless(&w);
                    }
                }

                // Адаптивный нативный поток hit-test для плавающих оверлеев (widget, capsule и anchor).
                // Заменяет JS-поллинг по IPC, спит 250 мс в простое (< 0.02% CPU), мгновенно ускоряется до 25 мс
                // при движении мыши, НЕ спамит SetWindowPos(HWND_TOPMOST) на системных окнах Win11
                // и сам отправляет событие смены монитора в capsule при переходе курсора.
                let hit_app_handle = app.handle().clone();
                std::thread::spawn(move || {
                    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
                    use winapi::shared::windef::POINT;
                    use winapi::um::winuser::{
                        GetAsyncKeyState, GetCursorPos, GetForegroundWindow, IsWindowVisible,
                    };

                    let mut cached_overlays: [(&str, Option<(tauri::WebviewWindow, isize)>); 3] = [
                        ("widget", None),
                        ("capsule", None),
                        ("anchor", None),
                    ];
                    let mut last_cursor_pt: Option<(i32, i32)> = None;
                    let mut last_lbutton = false;
                    let mut last_fg: isize = 0;
                    let mut last_activity = std::time::Instant::now();
                    let mut last_topmost_raise: HashMap<isize, std::time::Instant> = HashMap::new();
                    let mut last_capsule_monitor: Option<(isize, i32, i32, i32, i32)> = None;
                    let mut last_monitor_check = std::time::Instant::now();
                    let mut sleep_ms: u64 = 100;
                    let mut first_tick = true;

                    loop {
                        std::thread::sleep(std::time::Duration::from_millis(sleep_ms));

                        let (lbutton_down, any_mouse_click) = unsafe {
                            let l_state = GetAsyncKeyState(0x01) as u16;
                            let r_state = GetAsyncKeyState(0x02) as u16;
                            let m_state = GetAsyncKeyState(0x04) as u16;
                            let l_down = (l_state & 0x8000) != 0;
                            let clicked = !first_tick
                                && (((l_state & 0x8001) != 0)
                                    || ((r_state & 0x8001) != 0)
                                    || ((m_state & 0x8001) != 0));
                            (l_down, clicked)
                        };
                        first_tick = false;
                        if any_mouse_click {
                            MOUSE_CLICKED_SINCE_KEY.store(true, Ordering::Relaxed);
                        }

                        let mut pt = POINT { x: 0, y: 0 };
                        let has_cursor = unsafe { GetCursorPos(&mut pt) != 0 };
                        let cur_pt = (pt.x, pt.y);
                        let cursor_moved = has_cursor && last_cursor_pt != Some(cur_pt);
                        if has_cursor {
                            last_cursor_pt = Some(cur_pt);
                        }

                        let lbutton_changed = lbutton_down != last_lbutton;
                        last_lbutton = lbutton_down;

                        let fg = unsafe { GetForegroundWindow() as isize };
                        let fg_changed = fg != last_fg;
                        if fg_changed {
                            last_fg = fg;
                        }

                        let dirty = HIT_REGIONS_DIRTY.swap(false, Ordering::Relaxed);
                        let custom_drag = CUSTOM_DRAG_ACTIVE.load(Ordering::Relaxed);
                        let anchor_active = ANCHOR_ACTIVE.load(Ordering::Relaxed);

                        let now = std::time::Instant::now();
                        if cursor_moved || lbutton_changed || fg_changed || dirty || custom_drag {
                            last_activity = now;
                        }

                        // Отслеживаем последнее внешнее окно ввода (только при смене fg) и клик мимо якоря (только при активном якоре)
                        if fg_changed || (lbutton_down && anchor_active) {
                            update_last_external_fg_and_click_state(fg, fg_changed, lbutton_down);
                        }

                        // Синхронизируем позицию визуального замочка-якоря с привязанным окном (быстрый return без блокировок если якоря нет)
                        if anchor_active {
                            sync_anchor_beacon_position(&hit_app_handle);
                        }

                        let mut any_overlay_visible = false;
                        let need_hit_eval = cursor_moved || lbutton_changed || dirty || custom_drag;
                        let external_fg_changed = fg_changed && fg != 0 && !is_own_process_hwnd(fg);

                        for (label, cached_slot) in cached_overlays.iter_mut() {
                            if *label == "anchor" && ANCHOR_DRAG_ACTIVE.load(Ordering::Relaxed) {
                                continue;
                            }
                            if cached_slot.is_none() {
                                if let Some(w) = hit_app_handle.get_webview_window(label) {
                                    if let Ok(handle) = w.window_handle() {
                                        if let RawWindowHandle::Win32(win_handle) = handle.as_raw() {
                                            let hwnd = win_handle.hwnd.get() as isize;
                                            *cached_slot = Some((w, hwnd));
                                        }
                                    }
                                }
                            }
                            if let Some((w, hwnd)) = cached_slot.as_ref() {
                                let visible = unsafe { IsWindowVisible(*hwnd as _) != 0 };
                                if visible {
                                    any_overlay_visible = true;
                                    // Поднимаем topmost ТОЛЬКО при смене внешнего активного окна (или потере флага WS_EX_TOPMOST)
                                    if external_fg_changed || dirty {
                                        ensure_overlay_topmost_if_needed(
                                            *hwnd,
                                            external_fg_changed,
                                            &mut last_topmost_raise,
                                        );
                                    }
                                    if need_hit_eval {
                                        evaluate_overlay_hit_test(label, *hwnd, |event_name, payload| {
                                            let _ = w.emit(event_name, payload);
                                        });
                                    }
                                    // Событийное отслеживание монитора для капсулы (заменяет 800ms JS setInterval)
                                    if *label == "capsule"
                                        && cursor_moved
                                        && CAPSULE_ENABLED.load(Ordering::Relaxed) == 2
                                        && now.saturating_duration_since(last_monitor_check).as_millis() >= 250
                                    {
                                        last_monitor_check = now;
                                        let (hmon, mon_info) = get_monitor_info_at_point(cur_pt.0, cur_pt.1);
                                        let mon_key = (
                                            hmon,
                                            mon_info.work_left,
                                            mon_info.work_top,
                                            mon_info.work_right,
                                            mon_info.work_bottom,
                                        );
                                        if last_capsule_monitor != Some(mon_key) {
                                            last_capsule_monitor = Some(mon_key);
                                            let _ = w.emit("cursor-monitor-changed", &mon_info);
                                        }
                                    }
                                }
                            }
                        }

                        let idle_ms = now.saturating_duration_since(last_activity).as_millis() as u64;
                        sleep_ms = compute_hit_test_sleep_ms(
                            any_overlay_visible,
                            anchor_active,
                            custom_drag,
                            idle_ms,
                        );
                    }
                });
            }

            // Инициализация системного трея
            use tauri::menu::{MenuBuilder, MenuItem};
            use tauri::tray::{TrayIconBuilder, TrayIconEvent, MouseButton, MouseButtonState};

            let quit_i = MenuItem::with_id(app, "quit", "Выход", true, None::<&str>)?;
            let show_main_i = MenuItem::with_id(app, "show_main", "Показать главное окно", true, None::<&str>)?;
            let show_widget_i = MenuItem::with_id(app, "show_widget", "Показать виджет озвучки", true, None::<&str>)?;
            let show_ocr_i = MenuItem::with_id(app, "show_ocr", "Показать оверлей переводчика", true, None::<&str>)?;

            let menu = MenuBuilder::new(app)
                .item(&show_main_i)
                .item(&show_widget_i)
                .item(&show_ocr_i)
                .separator()
                .item(&quit_i)
                .build()?;

            let tray_icon = app.default_window_icon().cloned();
            let mut tray_builder = TrayIconBuilder::new()
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, event| {
                    match event.id().as_ref() {
                        "quit" => {
                            app.exit(0);
                        }
                        "show_main" => {
                            show_and_focus_main_window(app);
                        }
                        "show_widget" => {
                            if let Some(w) = app.get_webview_window("widget") {
                                let _ = w.show();
                                #[cfg(target_os = "windows")]
                                ensure_webview_window_borderless(&w);
                                let _ = w.set_focus();
                                HIT_REGIONS_DIRTY.store(true, Ordering::Relaxed);
                                let _ = w.emit("window-visibility", serde_json::json!({ "visible": true }));
                                let _ = w.emit("widget-shown", ());
                            }
                        }
                        "show_ocr" => {
                            if let Some(w) = app.get_webview_window("ocr") {
                                let _ = w.show();
                                let _ = w.set_focus();
                                let _ = w.emit("window-visibility", serde_json::json!({ "visible": true }));
                            }
                        }
                        _ => {}
                    }
                })
                .on_tray_icon_event(|tray, event| {
                    match event {
                        TrayIconEvent::Click {
                            button: MouseButton::Left,
                            button_state: MouseButtonState::Up,
                            ..
                        }
                        | TrayIconEvent::DoubleClick {
                            button: MouseButton::Left,
                            ..
                        } => {
                            show_and_focus_main_window(tray.app_handle());
                        }
                        _ => {}
                    }
                });

            if let Some(icon) = tray_icon {
                tray_builder = tray_builder.icon(icon);
            }

            let _tray = tray_builder.build(app)?;

            // Запускаем глобальный низкоуровневый хук клавиатуры на Windows
            #[cfg(target_os = "windows")]
            {
                std::thread::spawn(|| {
                    unsafe {
                        let h_instance = GetModuleHandleW(std::ptr::null());
                        let hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(low_level_keyboard_proc), h_instance, 0);
                        if hook == 0 {
                            println!("SINC PRO: Ошибка установки глобального хука клавиатуры");
                            return;
                        }
                        println!("SINC PRO: Глобальный низкоуровневый хук клавиатуры успешно зарегистрирован");
                        
                        let mut msg = std::mem::zeroed();
                        while GetMessageW(&mut msg, 0, 0, 0) > 0 {
                            // Цикл сообщений потока
                        }
                        
                        UnhookWindowsHookEx(hook);
                    }
                });
            }

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            write_js_log,
            load_config,
            save_config,
            update_config_fields,
            get_installed_voices,
            get_installed_stt_models,
            ping_ai_server,
            check_extension_status,
            install_extension,
            uninstall_extension,
            uninstall_model,
            open_external_url,
            fetch_github_repo_info,
            get_update_popup_data,
            show_update_popup,
            hide_update_popup,
            open_main_from_update_popup,
            fetch_gemini_models,
            set_module_mode,
            load_history,
            get_audio_base64,
            delete_history_entry,
            open_audio_folder,
            start_recording_session,
            append_audio_chunk,
            save_audio,
            cancel_active_request,
            is_minimized_startup,
            set_autostart_enabled,
            is_autostart_enabled,
            paste_text,
            get_anchor_state,
            clear_anchor,
            toggle_anchor_hotkey,
            start_anchor_pin_drag,
            set_capsule_active,
            show_capsule_window,
            hide_capsule_window,
            show_widget_window,
            hide_widget_window,
            show_ocr_window,
            hide_ocr_window,
            resize_window,
            resize_bottom_up_phys,
            get_cursor_monitor,
            speak_edge_tts,
            read_clipboard_text,
            write_clipboard_text,
            get_cursor_pos,
            set_click_region,
            set_ignore_cursor_events,
            start_custom_drag,
            capture_clipboard_text,
            translate_hybrid,
            process_ocr_vision,
            process_ocr_hybrid,
            start_ocr_scan_async,
            get_virtual_desktop_rect,
            process_ai_request,
            retranscribe_history_entry
        ])
        .on_window_event(|window, event| {
            match event {
                tauri::WindowEvent::CloseRequested { api, .. } => {
                    api.prevent_close();
                    let _ = window.emit("window-visibility", serde_json::json!({ "visible": false }));
                    let _ = window.hide();
                }
                tauri::WindowEvent::Resized(_) => {
                    if let Ok(minimized) = window.is_minimized() {
                        let visible = !minimized && window.is_visible().unwrap_or(true);
                        let _ = window.emit("window-visibility", serde_json::json!({ "visible": visible }));
                    }
                }
                tauri::WindowEvent::Focused(true) => {
                    if window.is_visible().unwrap_or(false) && !window.is_minimized().unwrap_or(false) {
                        let _ = window.emit("window-visibility", serde_json::json!({ "visible": true }));
                    }
                }
                _ => {}
            }
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod layout_tests {
    use super::*;

    fn en_to_ru_str(s: &str) -> String {
        let en = "qwertyuiop[]asdfghjkl;'zxcvbnm,.`";
        let ru: Vec<char> = "йцукенгшщзхъфывапролджэячсмитьбюё".chars().collect();
        s.chars()
            .map(|c| {
                let lower = c.to_ascii_lowercase();
                if let Some(idx) = en.find(lower) {
                    let r = ru[idx];
                    if c.is_uppercase() {
                        r.to_uppercase().next().unwrap_or(r)
                    } else {
                        r
                    }
                } else {
                    c
                }
            })
            .collect()
    }

    fn ru_to_en_str(s: &str) -> String {
        let en: Vec<char> = "qwertyuiop[]asdfghjkl;'zxcvbnm,.`".chars().collect();
        let ru: Vec<char> = "йцукенгшщзхъфывапролджэячсмитьбюё".chars().collect();
        s.chars()
            .map(|c| {
                let lower = c.to_lowercase().next().unwrap_or(c);
                if let Some(idx) = ru.iter().position(|&r| r == lower) {
                    let e = en[idx];
                    if c.is_uppercase() {
                        e.to_ascii_uppercase()
                    } else {
                        e
                    }
                } else {
                    c
                }
            })
            .collect()
    }

    fn simulate_phrase_typing(words: &[&str], start_is_en: bool) -> String {
        let mut is_en = start_is_en;
        let mut after_en_context = false;
        let mut pending: Vec<PendingShortWord> = Vec::new();
        let mut screen = String::new();

        for (idx, &raw_word) in words.iter().enumerate() {
            let word_current = if is_en == start_is_en {
                raw_word.to_string()
            } else if is_en {
                // Layout switched to EN; user intended EN, so raw_word in RU keys maps to EN directly
                ru_to_en_str(raw_word)
            } else {
                // Layout switched to RU; user intended RU, so raw_word in EN keys maps to RU directly
                en_to_ru_str(raw_word)
            };
            let word_alternate = if is_en {
                en_to_ru_str(&word_current)
            } else {
                ru_to_en_str(&word_current)
            };
            let char_count = word_current.chars().count();

            screen.push_str(&word_current);

            let should_convert = if char_count >= 3 {
                should_autocorrect_layout(&word_current, &word_alternate, is_en)
            } else if char_count == 2 {
                should_autocorrect_short_word(&word_current, &word_alternate, is_en)
            } else if char_count == 1 {
                should_autocorrect_single_letter_word(
                    &word_current,
                    &word_alternate,
                    is_en,
                    DelimiterKind::Space,
                    after_en_context,
                    false,
                )
            } else {
                false
            };

            if should_convert {
                let mut full_current = String::new();
                let mut full_alternate = String::new();
                if !pending.is_empty() && pending.iter().all(|p| p.is_english_layout == is_en) {
                    for p in &pending {
                        full_current.push_str(&p.word_current);
                        full_current.push(' ');
                        full_alternate.push_str(&p.word_alternate);
                        full_alternate.push(' ');
                    }
                }
                pending.clear();
                full_current.push_str(&word_current);
                full_alternate.push_str(&word_alternate);

                let replace_len = full_current.chars().count();
                let remaining_chars = screen.chars().count() - replace_len;
                screen = screen.chars().take(remaining_chars).collect();
                screen.push_str(&full_alternate);
                after_en_context = !is_en;
                is_en = !is_en;
            } else if (1..=2).contains(&char_count) && is_valid_pending_short_word(&word_current, &word_alternate, is_en) {
                pending.push(PendingShortWord {
                    word_current,
                    word_alternate,
                    is_english_layout: is_en,
                });
            } else {
                pending.clear();
                let ended_sentence = word_current.ends_with('.')
                    || word_current.ends_with('!')
                    || word_current.ends_with('?');
                if ended_sentence || !is_en {
                    after_en_context = false;
                } else if word_current.chars().any(|c| c.is_ascii_alphabetic()) {
                    after_en_context = true;
                }
            }

            if idx + 1 < words.len() {
                screen.push(' ');
            }
        }
        screen
    }

    #[test]
    fn test_user_reported_phrases_and_words() {
        // 1. "а если у меня" typed in EN layout ("f tckb e vtyz")
        assert_eq!(
            simulate_phrase_typing(&["f", "tckb", "e", "vtyz"], true),
            "а если у меня"
        );
        // Even if OS layout never switched between words, each pair ("f tckb" and "e vtyz") converts!
        assert_eq!(
            simulate_phrase_typing(&["f", "tckb"], true),
            "а если"
        );
        assert_eq!(
            simulate_phrase_typing(&["e", "vtyz"], true),
            "у меня"
        );
        assert_eq!(
            simulate_phrase_typing(&["Z", "gbie", "f", "tckb", "e", "vtyz"], true),
            "Я пишу а если у меня"
        );
        assert_eq!(
            simulate_phrase_typing(&["kbim", "jlyf", "rjv,byfwbz", "bp", "vyjub["], true),
            "лишь одна комбинация из многих"
        );

        // 2. Words with "ck"="сл", "th"="ер", "ch"="ср" must convert EN -> RU
        for ru_word in &[
            "если", "после", "слово", "случай", "мысли", "через", "перед", "теперь",
            "первый", "сервер", "верно", "наверное", "проверить", "вчера", "вечер",
            "сразу", "среди", "среда", "срочно", "интересно", "уверен", "размер", "номер",
            "одна", "один", "много", "мало", "книга", "улица", "группа", "машина", "комната",
            "знаю", "думаю", "понимаю", "говорю", "смотрю", "люблю",
        ] {
            let en_typed = ru_to_en_str(ru_word);
            assert!(
                should_autocorrect_layout(&en_typed, ru_word, true),
                "Expected EN->RU conversion for '{}' (typed as '{}')",
                ru_word,
                en_typed
            );
        }

        // 3. Real English words (including with trailing punctuation) must NEVER convert to non-existent Russian words
        for en_word in &[
            "date.", "name.", "site.", "page.", "mode.", "node.", "code.", "game.", "love.", "save.",
            "expert", "effort", "entire", "ensure", "explore", "exist", "desert", "desire",
            "self", "pub", "gif", "roof", "rhythm", "hello,", "world.", "update", "updated", "making",
        ] {
            let ru_alt = en_to_ru_str(en_word);
            assert!(
                !should_autocorrect_layout(en_word, &ru_alt, true),
                "Real English word '{}' must NOT convert to '{}'",
                en_word,
                ru_alt
            );
        }

        // 4. Real Russian words (including collision words) must NEVER convert to English or fake English words
        for ru_word in &[
            "рук", "руку", "руки", "руке", "уму", "внук", "учу", "дом", "год", "шаг", "код",
            "мир", "сон", "кот", "лес", "сад", "зал", "душ", "муж", "нож", "чай", "бой",
            "путь", "суть", "чуть", "круг", "звук", "брат",
        ] {
            let en_alt = ru_to_en_str(ru_word);
            assert!(
                !should_autocorrect_layout(ru_word, &en_alt, false),
                "Real Russian word '{}' must NOT convert to '{}'",
                ru_word,
                en_alt
            );
        }

        // 5. Fake English forms ("thers", "thess", "befors", "peopls", "writed") must not be recognized as English
        for fake_en in &["thers", "thess", "befors", "peopls", "writed", "maked", "taked", "ared", "thed"] {
            assert!(
                !is_recognized_english_word(fake_en),
                "Non-existent English word '{}' must not be recognized",
                fake_en
            );
        }

        // 6. TTS numeral suffixes and numeric ranges
        let norm_gemini = normalize_text_for_gemini_live("Вот так — в 12–15 слов и 6–7 карточек в 5-м блоке с 1-го шага!");
        assert!(norm_gemini.contains("12, 15 слов"), "norm_gemini was: {}", norm_gemini);
        assert!(norm_gemini.contains("6, 7 карточек"), "norm_gemini was: {}", norm_gemini);
        assert!(norm_gemini.contains("в пятом блоке"), "norm_gemini was: {}", norm_gemini);
        assert!(norm_gemini.contains("с первого шага"), "norm_gemini was: {}", norm_gemini);

        let (ssml_edge, _, _) = build_expressive_ssml_params("В 5-м блоке 6–7 карточек для gemini-3.5-flash.", 1.0, true);
        assert!(ssml_edge.contains("В пятом блоке 6, 7 карточек"), "ssml_edge was: {}", ssml_edge);
        assert!(ssml_edge.contains("gemini 3.5 flash"), "ssml_edge was: {}", ssml_edge);

        // 7. Insertion anchor edge-aware coordinate tracking across window moves and resizes
        let (ox1, oy1, r1, b1) = compute_edge_offset(100, 100, 900, 700, 820, 650);
        assert!(r1 && b1);
        assert_eq!((ox1, oy1), (80, 50));
        // Move + resize larger: bottom-right chat input stays 80px from right and 50px from bottom
        assert_eq!(resolve_edge_offset(200, 150, 1200, 950, ox1, oy1, r1, b1, 18), (1120, 900));

        // Top-left field anchored
        let (ox2, oy2, r2, b2) = compute_edge_offset(100, 100, 900, 700, 160, 140);
        assert!(!r2 && !b2);
        assert_eq!(resolve_edge_offset(50, 80, 500, 400, ox2, oy2, r2, b2, 18), (110, 120));

        // Clamping when window shrinks very small
        assert_eq!(resolve_edge_offset(10, 20, 50, 60, 200, 200, false, false, 18), (32, 42));

        // 8. Anchor transparent canvas provides >= 45px unclipped glow margin around max-scaled badge
        let anchor_bleed_margin = (ANCHOR_WIN_SIZE_LOGICAL - ANCHOR_BADGE_SIZE_LOGICAL * 1.14) * 0.5;
        assert!(anchor_bleed_margin >= 45.0, "Anchor glow bleed margin too small: {}", anchor_bleed_margin);
    }

    #[test]
    fn test_internal_punctuation_compound_and_symmetric_switching() {
        // 1. Точная фраза пользователя: "gjlndth;lf. yb;t еще дополнения:"
        assert!(should_autocorrect_layout("gjlndth;lf.", "подтверждаю", true));
        assert!(should_autocorrect_layout("yb;t", "ниже", true));
        assert_eq!(
            simulate_phrase_typing(&["gjlndth;lf.", "yb;t", "tot", "ljgjkytybz"], true),
            "подтверждаю ниже еще дополнения"
        );

        // 2. Слова со знаками препинания (';', ':', ',', '[', ']', ''', '`', '.') внутри/в начале
        for &(en_raw, ru_expected) in &[
            ("e;t", "уже"),
            (";le", "жду"),
            ("hf,jnf", "работа"),
            (",jr", "бок"),
            ("[jhjij", "хорошо"),
            ("j,]trn", "объект"),
            ("dc`", "всё"),
            ("'nj", "это"),
            ("gj'njve", "поэтому"),
            ("rk.x", "ключ"),
            ("gk.c", "плюс"),
        ] {
            assert!(
                should_autocorrect_layout(en_raw, ru_expected, true),
                "Expected internal-punctuation word '{}' -> '{}'",
                en_raw,
                ru_expected
            );
        }

        // 3. Ранее пропускавшиеся русские окончания (-аю/-яю/-лю/-рю/-ню/-лся, -од/-кт/-нт/-ец) и короткие слова
        for ru_word in &[
            "отправляю", "проверяю", "отправлю", "проверю", "помню", "оказался", "получился",
            "подход", "проект", "клиент", "конец", "раз", "сто", "чат",
        ] {
            let en_typed = ru_to_en_str(ru_word);
            assert!(
                should_autocorrect_layout(&en_typed, ru_word, true),
                "Expected EN->RU conversion for '{}' (typed as '{}')",
                ru_word,
                en_typed
            );
        }

        // 4. Защита доменов, имён файлов, английских сокращений и обёрток от ложного перевода
        for protected_en in &[
            "google.com", "index.html", "config.json", "lib.rs", "SincPro.exe", "node.js",
            "don't", "doesn't", "it's", "can't", "i'm", "you're", "we've", "user's",
            "[link]", "'hello'", "\"test\"", "<div>",
        ] {
            let ru_alt = en_to_ru_str(protected_en);
            assert!(
                !should_autocorrect_layout(protected_en, &ru_alt, true),
                "Protected English token '{}' must NOT convert to '{}'",
                protected_en,
                ru_alt
            );
        }

        // 5. Симметричное переключение RU -> EN по фонетике и словарю
        for &(ru_raw, en_expected) in &[
            ("ыудусеуд", "selectel"),
            ("акщтеутв", "frontend"),
            ("ифслутв", "backend"),
            ("цуирщщл", "webhook"),
            ("реез", "http"),
            ("ещьд", "toml"),
        ] {
            assert!(
                should_autocorrect_layout(ru_raw, en_expected, false),
                "Expected symmetric RU->EN conversion '{}' -> '{}'",
                ru_raw,
                en_expected
            );
        }

        // 6. Классификация триггеров: дефис составных слов и знаки препинания
        assert_eq!(
            classify_layout_delimiter(0xBD, false, true),
            Some(DelimiterKind::Punct { curr: '-', alt: '-' })
        );
        assert_eq!(
            classify_layout_delimiter(0xBF, true, true),
            Some(DelimiterKind::Punct { curr: '?', alt: ',' })
        );
        assert_eq!(
            classify_layout_delimiter(0xBF, false, true),
            Some(DelimiterKind::Punct { curr: '/', alt: '.' })
        );
        assert_eq!(
            classify_layout_delimiter(0x36, true, true),
            Some(DelimiterKind::Punct { curr: '^', alt: ':' })
        );
        assert_eq!(
            classify_layout_delimiter(0x37, true, true),
            Some(DelimiterKind::Punct { curr: '&', alt: '?' })
        );
        assert_eq!(
            classify_layout_delimiter(0x31, true, true),
            Some(DelimiterKind::Punct { curr: '!', alt: '!' })
        );
        assert_eq!(
            classify_layout_delimiter(0x0D, true, true),
            Some(DelimiterKind::Enter { shift: true })
        );

        // 7. Shift-маппинг русских букв на пунктуационных клавишах и санитайзер процессов
        assert_eq!(map_vk_to_chars_with_state(0xBA, true, false), Some((':', 'Ж')));
        assert_eq!(map_vk_to_chars_with_state(0xBE, true, false), Some(('>', 'Ю')));
        assert_eq!(
            sanitize_excluded_processes(vec![
                "впн".to_string(),
                "chrome.exe".to_string(),
                "Code.EXE".to_string(),
                "vpn".to_string(),
                "а".to_string(),
            ]),
            vec!["chrome.exe".to_string(), "code.exe".to_string()]
        );
    }

    #[test]
    fn test_multimodal_model_priority_and_adaptive_timeout() {
        assert_eq!(compute_gemini_audio_timeout(0).as_secs(), 35);
        assert_eq!(compute_gemini_audio_timeout(136).as_secs(), 62);
        assert_eq!(compute_gemini_audio_timeout(600).as_secs(), 150);
        assert_eq!(compute_gemini_audio_timeout(1200).as_secs(), 150);

        assert!(!is_valid_multimodal_gemini_model("gemini-2.5-flash-native-audio-latest"));
        assert!(!is_valid_multimodal_gemini_model("gemini-3.1-flash-live-preview"));
        assert!(is_valid_multimodal_gemini_model("gemini-2.5-flash"));

        MODEL_LOCKS.lock().unwrap().clear();
        *LAST_WORKING_MODEL.lock().unwrap() = Some("gemini-2.5-flash-lite".to_string());

        let list = build_audio_capable_models("gemini-2.5-flash");
        assert_eq!(list[0], "gemini-2.5-flash");
        assert_eq!(list[1], "gemini-2.5-flash-lite");

        MODEL_LOCKS.lock().unwrap().insert(
            "gemini-2.5-flash".to_string(),
            std::time::Instant::now() + std::time::Duration::from_secs(30),
        );
        let fallback_list = build_audio_capable_models("gemini-2.5-flash");
        assert_eq!(fallback_list[0], "gemini-2.5-flash-lite");

        MODEL_LOCKS.lock().unwrap().clear();
        *LAST_WORKING_MODEL.lock().unwrap() = None;
    }

    #[test]
    fn test_fast_dictation_thinking_config() {
        let cfg_25 = build_fast_dictation_gen_config("gemini-2.5-flash", "none", 0.1, false);
        assert_eq!(cfg_25["thinkingConfig"]["thinkingBudget"], 0);
        assert!(cfg_25.get("responseMimeType").is_none());

        let cfg_25_custom = build_fast_dictation_gen_config("gemini-2.5-flash-lite", "custom", 0.3, true);
        assert_eq!(cfg_25_custom["thinkingConfig"]["thinkingBudget"], 256);
        assert_eq!(cfg_25_custom["responseMimeType"], "application/json");

        let cfg_3 = build_fast_dictation_gen_config("gemini-3-flash-preview", "tasks", 0.15, true);
        assert_eq!(cfg_3["thinkingConfig"]["thinkingLevel"], "MINIMAL");

        let cfg_3_custom = build_fast_dictation_gen_config("gemini-3-flash-preview", "custom", 0.3, false);
        assert_eq!(cfg_3_custom["thinkingConfig"]["thinkingLevel"], "LOW");

        let cfg_pro = build_fast_dictation_gen_config("gemini-2.5-pro", "none", 0.1, false);
        assert!(cfg_pro.get("thinkingConfig").is_none());
    }

    #[test]
    fn test_extract_gemini_response_skips_thought_parts() {
        let body = r#"{
            "candidates": [{
                "content": {
                    "parts": [
                        {"thought": true, "text": "internal reasoning"},
                        {"text": "Готовый текст"}
                    ]
                }
            }]
        }"#;
        assert_eq!(extract_gemini_response_text(body).as_deref(), Some("Готовый текст"));

        let empty_body = r#"{"candidates":[{"content":{"parts":[{"text":""}]}}]}"#;
        assert_eq!(extract_gemini_response_text(empty_body).as_deref(), Some(""));
    }

    #[test]
    fn test_websites_domains_and_single_letter_russian_words() {
        // 1. Точный пример пользователя: "ыгзфифыуюсщь" ("supabase.com", набранный в RU-раскладке) -> EN
        assert!(should_autocorrect_layout("ыгзфифыуюсщь", "supabase.com", false));
        for &(ru_domain, en_domain) in &[
            ("ыгзфифыуюсщь", "supabase.com"),
            ("цццюыгзфифыуюсщь", "www.supabase.com"),
            ("пщщпдуюсщь", "google.com"),
            ("мсюкг", "vc.ru"),
            ("ррюкг", "hh.ru"),
            ("циюкг", "wb.ru"),
            ("ешдвфюсс", "tilda.cc"),
            ("ищдеютуц", "bolt.new"),
            ("2пшыюкг", "2gis.ru"),
            ("м0ювум", "v0.dev"),
            ("192ю168ю0ю1", "192.168.0.1"),
            ("реезыЖ", "https:"),
            ("ыгзфифыу", "supabase"),
            ("муксуд", "vercel"),
        ] {
            assert!(
                should_autocorrect_layout(ru_domain, en_domain, false),
                "Expected RU->EN domain/brand conversion '{}' -> '{}'",
                ru_domain,
                en_domain
            );
        }

        // 2. Сайты, домены, короткие ссылки и tech-бренды на EN НИКОГДА не конвертируются в RU
        for en_site in &[
            "supabase.com", "vc.ru", "hh.ru", "wb.ru", "rbc.ru", "cbr.ru", "vtb.ru", "rzd.ru",
            "clck.ru", "t.co", "g.co", "vk.cc", "ya.cc", "tilda.cc", "tilda.ws", "bit.ly",
            "youtu.be", "bolt.new", "ray.so", "linktr.ee", "mysite.store", "mysite.agency",
            "habr", "dzen", "tbank", "trpc", "http:", "https:",
        ] {
            let ru_alt = en_to_ru_str(en_site);
            assert!(
                !should_autocorrect_layout(en_site, &ru_alt, true),
                "Website/brand '{}' must NOT convert to '{}'",
                en_site,
                ru_alt
            );
        }

        // 3. Реальные русские слова с 'ю' по-прежнему переводятся EN->RU и НЕ трогаются в RU
        for &(en_raw, ru_expected) in &[
            ("rk.x", "ключ"),
            ("gk.c", "плюс"),
            ("gk.cf", "плюса"),
            ("gk.cs", "плюсы"),
            ("k.lb", "люди"),
            ("dfk.nf", "валюта"),
            ("b.km", "июль"),
            ("yflt.cm", "надеюсь"),
            ("rfcnh.kz", "кастрюля"),
            ("rk.tv", "клюем"),
            ("rk.de", "клюву"),
            ("gjlndth;lf.", "подтверждаю"),
        ] {
            assert!(
                should_autocorrect_layout(en_raw, ru_expected, true),
                "Expected EN->RU conversion for '{}' -> '{}'",
                en_raw,
                ru_expected
            );
            assert!(
                !should_autocorrect_layout(ru_expected, en_raw, false),
                "Real Russian word '{}' must NOT convert back to '{}'",
                ru_expected,
                en_raw
            );
        }

        // 4. Числа с русскими единицами остаются RU, а ASCII+цифры tech-токены переводятся RU->EN
        for &(ru_qty, en_alt) in &[("5шт", "5in"), ("10кг", "10ru"), ("20см", "20cv")] {
            assert!(
                !should_autocorrect_layout(ru_qty, en_alt, false),
                "Russian quantity '{}' must NOT convert to '{}'",
                ru_qty,
                en_alt
            );
        }
        for &(ru_tech, en_tech) in &[("ьз4", "mp4"), ("геа8", "utf8"), ("ифыу64", "base64")] {
            assert!(
                should_autocorrect_layout(ru_tech, en_tech, false),
                "Expected RU->EN tech token conversion '{}' -> '{}'",
                ru_tech,
                en_tech
            );
        }

        // 5. Однобуквенные русские слова (а, в, и, к, о, с, у, я) в EN-раскладке переводятся сразу по пробелу,
        // включая строчные после английских слов/доменов, но не ломают дефисные термины, код-операторы и заглавные метки (Option B)
        for &(en_char, ru_char) in &[
            ("f", "а"), ("d", "в"), ("b", "и"), ("r", "к"),
            ("j", "о"), ("c", "с"), ("e", "у"), ("z", "я"),
            ("F", "А"), ("D", "В"), ("Z", "Я"),
        ] {
            assert!(
                should_autocorrect_single_letter_word(en_char, ru_char, true, DelimiterKind::Space, false, false),
                "Single-letter '{}' must convert to '{}' on Space",
                en_char,
                ru_char
            );
            assert!(
                !should_autocorrect_single_letter_word(
                    en_char,
                    ru_char,
                    true,
                    DelimiterKind::Punct { curr: '-', alt: '-' },
                    false,
                    false,
                ),
                "Single-letter '{}' must NOT convert on hyphen '-'",
                en_char
            );
            assert!(
                !should_autocorrect_single_letter_word(en_char, ru_char, true, DelimiterKind::Space, true, true),
                "Single-letter '{}' must NOT convert right after code/math operator",
                en_char
            );
            let is_upper = en_char.chars().next().map_or(false, |c| c.is_uppercase());
            assert_eq!(
                should_autocorrect_single_letter_word(en_char, ru_char, true, DelimiterKind::Space, true, false),
                !is_upper,
                "Single-letter '{}' after EN word: lowercase must convert, uppercase must stay EN",
                en_char
            );
            assert!(
                !should_autocorrect_single_letter_word(ru_char, en_char, false, DelimiterKind::Space, false, false),
                "Russian single-letter '{}' must NEVER convert to English '{}'",
                ru_char,
                en_char
            );
        }

        // 6. Список исключений проверяет только реально набранное слово (word_current), а не целевой перевод:
        // добавление "а"/"и"/"я" защищает русские буквы, но не мешает переводить английские "f"/"b"/"z" в русские
        let mut excl = HashSet::new();
        excl.insert("а".to_string());
        excl.insert("и".to_string());
        excl.insert("я".to_string());
        assert!(is_word_excluded("а", &excl));
        assert!(is_word_excluded("и", &excl));
        assert!(is_word_excluded("я", &excl));
        assert!(!is_word_excluded("f", &excl));
        assert!(!is_word_excluded("F", &excl));
        assert!(!is_word_excluded("b", &excl));
        assert!(!is_word_excluded("z", &excl));

        // 7. Русские "ща" и "глюки" не переводятся в "of" и "uk.rb"
        assert!(!should_autocorrect_short_word("ща", "of", false));
        assert!(!should_autocorrect_layout("глюки", "uk.rb", false));

        assert_eq!(simulate_phrase_typing(&["z"], true), "я");
        assert_eq!(simulate_phrase_typing(&["d"], true), "в");
        assert_eq!(simulate_phrase_typing(&["F", "d", "rfrjq", "vjvtyn"], true), "А в какой момент");
        assert_eq!(simulate_phrase_typing(&["Done.", "F", "d", "rfrjq", "vjvtyn"], true), "Done. А в какой момент");
        assert_eq!(simulate_phrase_typing(&["Option", "F", "d", "rfrjq", "vjvtyn"], true), "Option А в какой момент");
        assert_eq!(simulate_phrase_typing(&["Option", "F", "is", "good"], true), "Option F is good");
        assert_eq!(simulate_phrase_typing(&["d", "5", "xfcjd"], true), "в 5 часов");
        assert_eq!(simulate_phrase_typing(&["d", "supabase.com"], true), "в supabase.com");
        assert_eq!(simulate_phrase_typing(&["supabase.com", "f", "gjnjv"], true), "supabase.com а потом");
        assert_eq!(simulate_phrase_typing(&["github", "b", "telegram"], true), "github и telegram");
        assert_eq!(simulate_phrase_typing(&["Option", "B", "is", "good"], true), "Option B is good");
        assert_eq!(simulate_phrase_typing(&["Vitamin", "C", "works"], true), "Vitamin C works");
        assert_eq!(simulate_phrase_typing(&["hello", "z", "levf."], true), "hello я думаю");
    }

    #[test]
    fn test_gemini_live_tts_always_disables_thinking() {
        assert_eq!(
            normalize_gemini_live_tts_model(""),
            "gemini-2.5-flash-native-audio-latest"
        );
        assert_eq!(
            normalize_gemini_live_tts_model("models/gemini-2.5-flash-native-audio-latest"),
            "gemini-2.5-flash-native-audio-latest"
        );
        assert_eq!(
            normalize_gemini_live_tts_model("gemini-3.8-live-extended-thinking"),
            "gemini-3.8-live"
        );
        assert_eq!(
            normalize_gemini_live_tts_model("models/gemini-3.8-live-extended-thinking"),
            "gemini-3.8-live"
        );
        assert_eq!(
            normalize_gemini_live_tts_model("gemini-3.1-flash-live-preview"),
            "gemini-3.1-flash-live-preview"
        );

        let cfg_25 = build_gemini_live_tts_gen_config(
            "models/gemini-2.5-flash-native-audio-latest",
            "Aoede",
        );
        assert_eq!(cfg_25["thinkingConfig"]["thinkingBudget"], 0);
        assert_eq!(cfg_25["thinkingConfig"]["includeThoughts"], false);
        assert!(cfg_25["thinkingConfig"].get("thinkingLevel").is_none());
        assert_eq!(
            cfg_25["speechConfig"]["voiceConfig"]["prebuiltVoiceConfig"]["voiceName"],
            "Aoede"
        );

        let cfg_31 = build_gemini_live_tts_gen_config(
            "models/gemini-3.1-flash-live-preview",
            "Kore",
        );
        assert_eq!(cfg_31["thinkingConfig"]["thinkingLevel"], "MINIMAL");
        assert_eq!(cfg_31["thinkingConfig"]["includeThoughts"], false);
        assert!(cfg_31["thinkingConfig"].get("thinkingBudget").is_none());

        let cfg_38 = build_gemini_live_tts_gen_config("models/gemini-3.8-live", "Charon");
        assert!(cfg_38.get("thinkingConfig").is_none());
    }

    #[test]
    fn test_stt_timestamp_detection_sanitization_and_retry_order() {
        // 1. Точный пример со скриншота пользователя (inline SRT + разрыв слова "на" / "ложение")
        let screenshot_sample = concat!(
            "Ну пройдись по всему терминалу, его 00:00:03,800 --> 00:00:05,280\n",
            " недавно обновили.\n",
            "Похоже 00:00:05,520 --> 00:00:08,260\n",
            ", появились много чего ещё нужно перевести 00:00:08,260 --> 00:00:10,240\n",
            ", новые функции появились и так далее. 00:00:10,720 --> 00:00:13,240\n",
            "А ещё посмотри какой-то баг 00:00:13,760 --> 00:00:15,700\n",
            " происходит в тот момент, когда я нажимаю 00:00:15,700 --> 00:00:17,320\n",
            " на три точки,\n",
            "происходит на 00:00:18,520 --> 00:00:23,100\n",
            "ложение нашей панели переключения языков."
        );
        assert!(has_stt_timestamp_pollution(screenshot_sample));
        let cleaned = sanitize_stt_timestamps(screenshot_sample);
        assert!(!has_stt_timestamp_pollution(&cleaned));
        assert!(cleaned.contains("его недавно обновили."));
        assert!(cleaned.contains("Похоже, появились"));
        assert!(cleaned.contains("перевести, новые функции появились и так далее."));
        assert!(cleaned.contains("происходит наложение нашей панели переключения языков."));
        assert!(!cleaned.contains("-->"));
        assert!(!cleaned.contains("00:00:"));

        // 2. Классический многострочный SRT не должен склеивать отдельные слова
        let classic_srt = "1\n00:00:00,000 --> 00:00:02,000\nпривет\n\n2\n00:00:02,000 --> 00:00:04,000\nмир";
        assert!(has_stt_timestamp_pollution(classic_srt));
        let cleaned_srt = sanitize_stt_timestamps(classic_srt);
        assert_eq!(cleaned_srt, "привет мир");

        // 3. Скобочные и WEBVTT таймкоды
        let vtt = "WEBVTT\n\n00:00.000 --> 00:02.500\n[00:00] Проверка связи.\n[00:03] Всё работает.";
        assert!(has_stt_timestamp_pollution(vtt));
        assert_eq!(sanitize_stt_timestamps(vtt), "Проверка связи.\nВсё работает.");

        // 4. Обычная живая речь со временем НЕ должна считаться таймкодами и НЕ должна портиться
        let normal_speech = "Встреча назначена на 14:30, а созвон с 10:00 до 12:00.";
        assert!(!has_stt_timestamp_pollution(normal_speech));
        assert_eq!(sanitize_stt_timestamps(normal_speech), normal_speech);

        // 5. Извлечение имени модели из подписи и порядок выбора другой модели при повторной транскрибации
        assert_eq!(
            extract_gemini_model_from_label("Gemini Cloud (gemini-3.5-flash) (RPM: 1)").as_deref(),
            Some("gemini-3.5-flash")
        );
        assert_eq!(
            extract_gemini_model_from_label("Whisper Local (ggml-base.bin)"),
            None
        );

        let diff_order = prioritize_audio_models_for_retry(
            "gemini-3.5-flash",
            Some("different"),
            Some("gemini-3.5-flash"),
        );
        assert!(!diff_order.is_empty());
        assert_ne!(diff_order[0], "gemini-3.5-flash");
        assert_eq!(diff_order.last().map(|s| s.as_str()), Some("gemini-3.5-flash"));

        let explicit_order = prioritize_audio_models_for_retry(
            "gemini-3.5-flash",
            Some("gemini-2.5-flash"),
            Some("gemini-3.5-flash"),
        );
        assert_eq!(explicit_order.first().map(|s| s.as_str()), Some("gemini-2.5-flash"));
    }

    #[test]
    fn test_idle_hit_test_sleep_and_topmost_throttling() {
        // 1. В простое без активного окна и без смены fg НЕ спамим SetWindowPos(HWND_TOPMOST)
        assert!(!should_raise_overlay_topmost(true, false, 10_000));
        // 2. Если ОС сняла WS_EX_TOPMOST — восстанавливаем немедленно даже без смены fg
        assert!(should_raise_overlay_topmost(false, false, 0));
        // 3. При смене fg уважаем cooldown 350 мс, чтобы не устраивать шторм SetWindowPos
        assert!(!should_raise_overlay_topmost(true, true, 120));
        assert!(should_raise_overlay_topmost(true, true, 350));
        assert!(should_raise_overlay_topmost(true, true, 5_000));

        // 4. Адаптивный интервал сна hit-test потока
        assert_eq!(compute_hit_test_sleep_ms(false, false, false, 0), 250);
        assert_eq!(compute_hit_test_sleep_ms(true, false, false, 50), 25);
        assert_eq!(compute_hit_test_sleep_ms(true, false, false, 600), 100);
        assert_eq!(compute_hit_test_sleep_ms(true, false, false, 2_500), 250);
        assert_eq!(compute_hit_test_sleep_ms(false, true, false, 100), 25);
        assert_eq!(compute_hit_test_sleep_ms(false, false, true, 10_000), 25);
    }
}
