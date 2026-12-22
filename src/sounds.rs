//! Built-in procedural prank sound synthesizer and cross-platform audio player.
//! Works purely with `std` (zero extra crates) so CI `--locked` builds stay untouched.

use crate::models::LauncherPaths;
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;

/// Maximum allowed size for a custom audio file transferred over the encrypted relay (512 KB).
pub const MAX_CUSTOM_SOUND_BYTES: usize = 512 * 1024;

const SAMPLE_RATE: u32 = 22_050;
const MAX_CACHED_CUSTOM_FILES: usize = 15;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BuiltinSound {
    CreeperHiss,
    CaveAmbient,
    DiscordPing,
    UsbDisconnect,
    VineBoom,
    DoorKnock,
    Airhorn,
    ErrorChime,
}

impl BuiltinSound {
    pub const ALL: [BuiltinSound; 8] = [
        BuiltinSound::CreeperHiss,
        BuiltinSound::CaveAmbient,
        BuiltinSound::DiscordPing,
        BuiltinSound::UsbDisconnect,
        BuiltinSound::VineBoom,
        BuiltinSound::DoorKnock,
        BuiltinSound::Airhorn,
        BuiltinSound::ErrorChime,
    ];

    pub fn id(self) -> &'static str {
        match self {
            BuiltinSound::CreeperHiss => "creeper",
            BuiltinSound::CaveAmbient => "cave",
            BuiltinSound::DiscordPing => "discord_ping",
            BuiltinSound::UsbDisconnect => "usb_disconnect",
            BuiltinSound::VineBoom => "vine_boom",
            BuiltinSound::DoorKnock => "door_knock",
            BuiltinSound::Airhorn => "airhorn",
            BuiltinSound::ErrorChime => "error_chime",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        match id {
            "creeper" => Some(BuiltinSound::CreeperHiss),
            "cave" => Some(BuiltinSound::CaveAmbient),
            "discord_ping" => Some(BuiltinSound::DiscordPing),
            "usb_disconnect" => Some(BuiltinSound::UsbDisconnect),
            "vine_boom" => Some(BuiltinSound::VineBoom),
            "door_knock" => Some(BuiltinSound::DoorKnock),
            "airhorn" => Some(BuiltinSound::Airhorn),
            "error_chime" => Some(BuiltinSound::ErrorChime),
            _ => None,
        }
    }

    pub fn i18n_key(self) -> &'static str {
        match self {
            BuiltinSound::CreeperHiss => "sound.creeper",
            BuiltinSound::CaveAmbient => "sound.cave",
            BuiltinSound::DiscordPing => "sound.discord_ping",
            BuiltinSound::UsbDisconnect => "sound.usb_disconnect",
            BuiltinSound::VineBoom => "sound.vine_boom",
            BuiltinSound::DoorKnock => "sound.door_knock",
            BuiltinSound::Airhorn => "sound.airhorn",
            BuiltinSound::ErrorChime => "sound.error_chime",
        }
    }

    pub fn generate_wav(self) -> Vec<u8> {
        let samples = match self {
            BuiltinSound::CreeperHiss => synth_creeper_hiss(),
            BuiltinSound::CaveAmbient => synth_cave_ambient(),
            BuiltinSound::DiscordPing => synth_discord_ping(),
            BuiltinSound::UsbDisconnect => synth_usb_disconnect(),
            BuiltinSound::VineBoom => synth_vine_boom(),
            BuiltinSound::DoorKnock => synth_door_knock(),
            BuiltinSound::Airhorn => synth_airhorn(),
            BuiltinSound::ErrorChime => synth_error_chime(),
        };
        encode_pcm16_mono_wav(SAMPLE_RATE, &samples)
    }
}

struct Xorshift64(u64);

impl Xorshift64 {
    fn next_f32(&mut self) -> f32 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        ((x as u32) as f32 / (u32::MAX as f32)) * 2.0 - 1.0
    }
}

fn clamp_i16(sample: f32) -> i16 {
    (sample.clamp(-0.98, 0.98) * (i16::MAX as f32)) as i16
}

fn encode_pcm16_mono_wav(sample_rate: u32, samples: &[i16]) -> Vec<u8> {
    let data_bytes = (samples.len() as u32).saturating_mul(2);
    let riff_size = 36u32.saturating_add(data_bytes);
    let byte_rate = sample_rate.saturating_mul(2);

    let mut out = Vec::with_capacity(44 + samples.len() * 2);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes()); // PCM fmt chunk size
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM format
    out.extend_from_slice(&1u16.to_le_bytes()); // Mono
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes()); // Block align
    out.extend_from_slice(&16u16.to_le_bytes()); // Bits per sample
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());
    for &s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

fn synth_creeper_hiss() -> Vec<i16> {
    let sr = SAMPLE_RATE as f32;
    let total = (sr * 1.55) as usize;
    let mut rng = Xorshift64(0xC0EE_9E12_55AA_1234);
    let mut lp = 0.0_f32;
    let mut prev_n = 0.0_f32;
    let mut out = Vec::with_capacity(total);
    let tau = std::f32::consts::TAU;

    for i in 0..total {
        let t = i as f32 / sr;
        let p = (t / 1.55).clamp(0.0, 1.0);
        let n = rng.next_f32();
        let hp = n - prev_n * 0.86;
        prev_n = n;
        let alpha = 0.25 + p * 0.55;
        lp += alpha * (hp - lp);

        let crackle = (t * tau * (18.0 + p * 36.0)).sin().abs().powf(0.4);
        let fuse_tone = (t * tau * (320.0 + p * 1150.0)).sin() * 0.08 * p;
        let env = if p < 0.06 {
            p / 0.06
        } else if p < 0.88 {
            0.38 + 0.62 * ((p - 0.06) / 0.82).powf(1.3)
        } else {
            ((1.0 - p) / 0.12).max(0.0)
        };
        let val = (lp * 0.92 * crackle + fuse_tone) * env * 0.88;
        out.push(clamp_i16(val));
    }
    out
}

fn synth_cave_ambient() -> Vec<i16> {
    let sr = SAMPLE_RATE as f32;
    let total = (sr * 2.6) as usize;
    let tau = std::f32::consts::TAU;
    let mut out = Vec::with_capacity(total);

    for i in 0..total {
        let t = i as f32 / sr;
        let p = (t / 2.6).clamp(0.0, 1.0);
        let env = (p * std::f32::consts::PI).sin().powf(1.25);
        let glide = 1.0 - 0.12 * p;
        let f1 = (tau * 110.0 * glide * t).sin();
        let f2 = (tau * 155.6 * glide * t).sin(); // tritone dissonance
        let f3 = (tau * 233.1 * (1.0 + 0.015 * (tau * 1.4 * t).sin()) * t).sin();
        let sub = (tau * 55.0 * t).sin();
        let metallic = (tau * 466.2 * glide * t + f2 * 1.8).sin() * 0.16;
        let val = (sub * 0.35 + f1 * 0.25 + f2 * 0.22 + f3 * 0.14 + metallic) * env * 0.85;
        out.push(clamp_i16(val));
    }
    out
}

fn synth_discord_ping() -> Vec<i16> {
    let sr = SAMPLE_RATE as f32;
    let total = (sr * 0.38) as usize;
    let tau = std::f32::consts::TAU;
    let mut out = Vec::with_capacity(total);

    for i in 0..total {
        let t = i as f32 / sr;
        let tone1 = if t < 0.22 {
            let env = (1.0 - (t / 0.22)).powf(2.0) * (t / 0.008).min(1.0);
            ((tau * 987.77 * t).sin() + 0.28 * (tau * 1975.5 * t).sin()) * env
        } else {
            0.0
        };
        let tone2 = if t >= 0.095 {
            let dt = t - 0.095;
            let env = (1.0 - (dt / 0.285)).max(0.0).powf(2.2) * (dt / 0.008).min(1.0);
            ((tau * 1318.51 * dt).sin() + 0.25 * (tau * 2637.0 * dt).sin()) * env
        } else {
            0.0
        };
        out.push(clamp_i16((tone1 * 0.52 + tone2 * 0.62) * 0.8));
    }
    out
}

fn synth_usb_disconnect() -> Vec<i16> {
    let sr = SAMPLE_RATE as f32;
    let total = (sr * 0.52) as usize;
    let tau = std::f32::consts::TAU;
    let notes = [(0.00_f32, 830.6_f32), (0.11, 622.3), (0.22, 415.3)];
    let mut out = Vec::with_capacity(total);

    for i in 0..total {
        let t = i as f32 / sr;
        let mut acc = 0.0_f32;
        for (start, freq) in notes {
            if t >= start {
                let dt = t - start;
                if dt < 0.24 {
                    let attack = (dt / 0.006).min(1.0);
                    let decay = (-dt * 12.0).exp();
                    let w = (tau * freq * dt).sin() + 0.35 * (tau * freq * 2.0 * dt).sin();
                    acc += w * attack * decay * 0.42;
                }
            }
        }
        out.push(clamp_i16(acc));
    }
    out
}

fn synth_vine_boom() -> Vec<i16> {
    let sr = SAMPLE_RATE as f32;
    let total = (sr * 0.90) as usize;
    let tau = std::f32::consts::TAU;
    let mut phase = 0.0_f32;
    let mut out = Vec::with_capacity(total);

    for i in 0..total {
        let t = i as f32 / sr;
        let freq = 42.0 + 135.0 * (-t * 14.0).exp();
        phase += tau * freq / sr;
        let env = (t / 0.004).min(1.0) * (-t * 4.2).exp();
        let body = phase.sin() + 0.35 * (phase * 2.0).sin();
        let punch = (body * 1.65).tanh();
        out.push(clamp_i16(punch * env * 0.94));
    }
    out
}

fn synth_door_knock() -> Vec<i16> {
    let sr = SAMPLE_RATE as f32;
    let total = (sr * 1.05) as usize;
    let tau = std::f32::consts::TAU;
    let mut rng = Xorshift64(0xD002_6A0C_9911_7722);
    let hits = [0.04_f32, 0.33, 0.62];
    let mut out = Vec::with_capacity(total);

    for i in 0..total {
        let t = i as f32 / sr;
        let mut acc = 0.0_f32;
        for start in hits {
            if t >= start {
                let dt = t - start;
                if dt < 0.14 {
                    let attack = (dt / 0.002).min(1.0);
                    let wood = (tau * 185.0 * dt).sin() * (-dt * 42.0).exp() * 0.72
                        + (tau * 340.0 * dt).sin() * (-dt * 58.0).exp() * 0.36;
                    let click = rng.next_f32() * (-dt * 120.0).exp() * 0.45;
                    acc += (wood + click) * attack;
                }
            }
        }
        out.push(clamp_i16(acc * 0.92));
    }
    out
}

fn synth_airhorn() -> Vec<i16> {
    let sr = SAMPLE_RATE as f32;
    let total = (sr * 1.18) as usize;
    let bursts = [(0.00_f32, 0.20_f32), (0.26, 0.46), (0.52, 1.10)];
    let freqs = [440.0_f32, 444.5, 554.4, 659.3];
    let mut out = Vec::with_capacity(total);

    for i in 0..total {
        let t = i as f32 / sr;
        let mut active = 0.0_f32;
        for (start, end) in bursts {
            if t >= start && t <= end {
                let fade_in = ((t - start) / 0.012).min(1.0);
                let fade_out = ((end - t) / 0.035).min(1.0);
                active = fade_in * fade_out;
                break;
            }
        }
        if active <= 0.0 {
            out.push(0);
            continue;
        }
        let mut sig = 0.0_f32;
        for f in freqs {
            let cyc = (t * f).fract();
            sig += cyc * 2.0 - 1.0;
        }
        let driven = (sig * 0.42).tanh();
        out.push(clamp_i16(driven * active * 0.80));
    }
    out
}

fn synth_error_chime() -> Vec<i16> {
    let sr = SAMPLE_RATE as f32;
    let total = (sr * 0.52) as usize;
    let tau = std::f32::consts::TAU;
    let mut out = Vec::with_capacity(total);

    for i in 0..total {
        let t = i as f32 / sr;
        let attack = (t / 0.006).min(1.0);
        let decay = (-t * 6.5).exp();
        let chord = (tau * 220.0 * t).sin() * 0.45
            + (tau * 261.63 * t).sin() * 0.35
            + (tau * 311.13 * t).sin() * 0.25
            + (tau * 440.0 * t).sin() * 0.18;
        out.push(clamp_i16((chord * 1.15).tanh() * attack * decay * 0.85));
    }
    out
}

fn sound_cache_dir(paths: &LauncherPaths) -> PathBuf {
    let dir = paths.root.join("sound_cache");
    let _ = fs::create_dir_all(&dir);
    dir
}

fn sanitize_cache_stem(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(40)
        .collect();
    if cleaned.is_empty() {
        "sound".to_string()
    } else {
        cleaned
    }
}

fn prune_old_custom_cache(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            if !name.starts_with("custom_") {
                return None;
            }
            let meta = e.metadata().ok()?;
            if !meta.is_file() {
                return None;
            }
            let mtime = meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            Some((mtime, e.path()))
        })
        .collect();
    if files.len() <= MAX_CACHED_CUSTOM_FILES {
        return;
    }
    files.sort_by_key(|(ts, _)| *ts);
    let remove_count = files.len().saturating_sub(MAX_CACHED_CUSTOM_FILES);
    for (_, path) in files.into_iter().take(remove_count) {
        let _ = fs::remove_file(path);
    }
}

/// Validates a user-selected custom audio file (`.wav`, `.mp3`, `.ogg`, ≤ 512 KB).
/// Returns `(lowercase_ext, bytes)`.
pub fn validate_custom_sound_file(path: &Path) -> Result<(String, Vec<u8>), String> {
    if !path.is_file() {
        return Err(format!("Sound file not found: {}", path.display()));
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    if !matches!(ext.as_str(), "wav" | "mp3" | "ogg") {
        return Err("Only .wav, .mp3, and .ogg audio files are supported".to_string());
    }
    let meta = fs::metadata(path).map_err(|e| format!("Failed to read file metadata: {e}"))?;
    if meta.len() == 0 {
        return Err("Selected audio file is empty".to_string());
    }
    if meta.len() > MAX_CUSTOM_SOUND_BYTES as u64 {
        return Err(format!(
            "Audio file is too large ({} KB). Max allowed size is {} KB.",
            meta.len() / 1024,
            MAX_CUSTOM_SOUND_BYTES / 1024
        ));
    }
    let bytes = fs::read(path).map_err(|e| format!("Failed to read audio file: {e}"))?;
    if bytes.is_empty() || bytes.len() > MAX_CUSTOM_SOUND_BYTES {
        return Err("Audio file exceeds the 512 KB limit".to_string());
    }
    Ok((ext, bytes))
}

/// Synthesizes (if not yet cached) and plays a built-in sound on a background thread.
pub fn play_builtin_sound_async(paths: &LauncherPaths, sound: BuiltinSound, volume_pct: u32) {
    if volume_pct == 0 {
        return;
    }
    let dir = sound_cache_dir(paths);
    let wav_path = dir.join(format!("builtin_{}.wav", sound.id()));
    thread::spawn(move || {
        if !wav_path.is_file() {
            let wav = sound.generate_wav();
            if fs::write(&wav_path, wav).is_err() {
                return;
            }
        }
        let _ = play_audio_file_blocking(&wav_path, "wav", volume_pct.min(100));
    });
}

/// Writes custom received audio bytes into `sound_cache/` and plays them asynchronously.
pub fn play_audio_bytes_async(
    paths: &LauncherPaths,
    cache_name: &str,
    ext: &str,
    bytes: Vec<u8>,
    volume_pct: u32,
) -> Result<(), String> {
    if volume_pct == 0 {
        return Ok(());
    }
    let ext_low = ext.to_ascii_lowercase();
    if !matches!(ext_low.as_str(), "wav" | "mp3" | "ogg") {
        return Err("Unsupported audio format".to_string());
    }
    if bytes.is_empty() || bytes.len() > MAX_CUSTOM_SOUND_BYTES {
        return Err("Invalid audio payload size".to_string());
    }
    let dir = sound_cache_dir(paths);
    let stem = sanitize_cache_stem(cache_name);
    let file_path = dir.join(format!("custom_{stem}.{ext_low}"));
    fs::write(&file_path, bytes).map_err(|e| format!("Failed to cache received audio: {e}"))?;
    prune_old_custom_cache(&dir);

    let vol = volume_pct.min(100);
    thread::spawn(move || {
        let _ = play_audio_file_blocking(&file_path, &ext_low, vol);
    });
    Ok(())
}

/// Plays a local audio file asynchronously (used for admin soundboard preview).
pub fn play_audio_file_async(path: PathBuf, volume_pct: u32) {
    if volume_pct == 0 {
        return;
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_else(|| "wav".to_string());
    let vol = volume_pct.min(100);
    thread::spawn(move || {
        let _ = play_audio_file_blocking(&path, &ext, vol);
    });
}

fn play_audio_file_blocking(path: &Path, ext: &str, volume_pct: u32) -> Result<(), String> {
    if volume_pct == 0 {
        return Ok(());
    }
    let vol = volume_pct.min(100);

    #[cfg(target_os = "linux")]
    {
        use std::process::{Command, Stdio};
        let vol_f = format!("{:.2}", vol as f32 / 100.0);
        let vol_i = vol.to_string();
        let vol_pa = (vol * 655).min(65536).to_string();

        let run = |bin: &str, args: &[String]| -> bool {
            Command::new(bin)
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
        };

        let p = path.to_string_lossy().to_string();
        if run("pw-play", &["--volume".into(), vol_f.clone(), p.clone()]) {
            return Ok(());
        }
        if run(
            "ffplay",
            &[
                "-nodisp".into(),
                "-autoexit".into(),
                "-loglevel".into(),
                "quiet".into(),
                "-volume".into(),
                vol_i.clone(),
                p.clone(),
            ],
        ) {
            return Ok(());
        }
        if run(
            "mpv",
            &[
                "--no-video".into(),
                "--really-quiet".into(),
                format!("--volume={vol_i}"),
                p.clone(),
            ],
        ) {
            return Ok(());
        }
        if ext != "mp3" && run("paplay", &[format!("--volume={vol_pa}"), p.clone()]) {
            return Ok(());
        }
        if ext == "mp3" && run("mpg123", &["-q".into(), p.clone()]) {
            return Ok(());
        }
        if ext == "wav" && run("aplay", &["-q".into(), p]) {
            return Ok(());
        }
        Err("No compatible Linux audio player found (pw-play/ffplay/mpv/paplay/aplay)".to_string())
    }

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        use std::process::{Command, Stdio};
        use std::sync::atomic::{AtomicU64, Ordering};

        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        #[link(name = "winmm")]
        extern "system" {
            fn mciSendStringW(
                command: *const u16,
                return_string: *mut u16,
                return_length: u32,
                hwnd_callback: isize,
            ) -> u32;
        }

        fn send_mci(cmd: &str) -> u32 {
            let wide: Vec<u16> = cmd.encode_utf16().chain(std::iter::once(0)).collect();
            unsafe { mciSendStringW(wide.as_ptr(), std::ptr::null_mut(), 0, 0) }
        }

        if ext == "ogg" {
            let p = path.to_string_lossy().to_string();
            let vol_i = vol.to_string();
            let ok = Command::new("ffplay")
                .args([
                    "-nodisp",
                    "-autoexit",
                    "-loglevel",
                    "quiet",
                    "-volume",
                    &vol_i,
                    &p,
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW)
                .status()
                .is_ok_and(|s| s.success())
                || Command::new("mpv")
                    .args([
                        "--no-video",
                        "--really-quiet",
                        &format!("--volume={vol_i}"),
                        &p,
                    ])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .creation_flags(CREATE_NO_WINDOW)
                    .status()
                    .is_ok_and(|s| s.success());
            return if ok {
                Ok(())
            } else {
                Err("OGG playback on Windows requires ffplay or mpv in PATH".to_string())
            };
        }

        static ALIAS_SEQ: AtomicU64 = AtomicU64::new(1);
        let alias = format!("sunset_snd_{}", ALIAS_SEQ.fetch_add(1, Ordering::Relaxed));
        let escaped_path = path.to_string_lossy().replace('"', "");

        let mut open_rc = send_mci(&format!(
            "open \"{escaped_path}\" type mpegvideo alias {alias}"
        ));
        if open_rc != 0 && ext == "wav" {
            open_rc = send_mci(&format!(
                "open \"{escaped_path}\" type waveaudio alias {alias}"
            ));
        }
        if open_rc != 0 {
            return Err(format!("WinMM MCI open failed with code {open_rc}"));
        }
        let mci_vol = (vol * 10).min(1000);
        let _ = send_mci(&format!("setaudio {alias} volume to {mci_vol}"));
        let play_rc = send_mci(&format!("play {alias} wait"));
        let _ = send_mci(&format!("close {alias}"));
        if play_rc == 0 {
            Ok(())
        } else {
            Err(format!("WinMM MCI play failed with code {play_rc}"))
        }
    }

    #[cfg(target_os = "macos")]
    {
        use std::process::{Command, Stdio};
        let p = path.to_string_lossy().to_string();
        let vol_f = format!("{:.2}", vol as f32 / 100.0);
        if ext != "ogg"
            && Command::new("/usr/bin/afplay")
                .args(["-v", &vol_f, &p])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
        {
            return Ok(());
        }
        let vol_i = vol.to_string();
        if Command::new("ffplay")
            .args([
                "-nodisp",
                "-autoexit",
                "-loglevel",
                "quiet",
                "-volume",
                &vol_i,
                &p,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
            || Command::new("mpv")
                .args([
                    "--no-video",
                    "--really-quiet",
                    &format!("--volume={vol_i}"),
                    &p,
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
        {
            return Ok(());
        }
        Err("Failed to play audio on macOS".to_string())
    }

    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        let _ = (path, ext, vol);
        Err("Audio playback is not supported on this platform".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_builtin_sounds_generate_valid_wav() {
        for snd in BuiltinSound::ALL {
            assert_eq!(BuiltinSound::from_id(snd.id()), Some(snd));
            let wav = snd.generate_wav();
            assert!(wav.len() > 1000, "sound {:?} wav too short", snd);
            assert_eq!(&wav[0..4], b"RIFF");
            assert_eq!(&wav[8..12], b"WAVE");
            assert_eq!(&wav[12..16], b"fmt ");
            assert_eq!(&wav[36..40], b"data");

            let riff_size = u32::from_le_bytes([wav[4], wav[5], wav[6], wav[7]]) as usize;
            let data_size = u32::from_le_bytes([wav[40], wav[41], wav[42], wav[43]]) as usize;
            assert_eq!(riff_size + 8, wav.len());
            assert_eq!(data_size + 44, wav.len());

            let has_energy = wav[44..]
                .as_chunks::<2>()
                .0
                .iter()
                .any(|c| i16::from_le_bytes([c[0], c[1]]).unsigned_abs() > 100);
            assert!(has_energy, "sound {:?} is silent", snd);
        }
    }

    #[test]
    fn validate_custom_sound_rejects_bad_ext_and_oversized() {
        let dir = std::env::temp_dir().join(format!("sunset_snd_test_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);

        let bad_ext = dir.join("nope.flac");
        fs::write(&bad_ext, b"data").unwrap();
        assert!(validate_custom_sound_file(&bad_ext).is_err());

        let too_big = dir.join("big.mp3");
        fs::write(&too_big, vec![1u8; MAX_CUSTOM_SOUND_BYTES + 1]).unwrap();
        assert!(validate_custom_sound_file(&too_big).is_err());

        let ok_wav = dir.join("ok.WAV");
        let wav = BuiltinSound::DiscordPing.generate_wav();
        fs::write(&ok_wav, &wav).unwrap();
        let (ext, bytes) = validate_custom_sound_file(&ok_wav).unwrap();
        assert_eq!(ext, "wav");
        assert_eq!(bytes.len(), wav.len());

        let _ = fs::remove_dir_all(&dir);
    }
}
