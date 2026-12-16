use crate::subtitles::{active_subtitle_at, parse_subtitles, SubtitleCue};
use anyhow::{anyhow, Context, Result};
use rodio::source::Source;
use rodio::{ChannelCount, DeviceSinkBuilder, Player as AudioPlayer, Sample, SampleRate};
use serde::Deserialize;
use slint::{Rgb8Pixel, SharedPixelBuffer};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read};
use std::num::{NonZeroU16, NonZeroU32};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

const SAMPLE_RATE: u32 = 44_100;
const CHANNELS: u16 = 2;
const TARGET_FPS: f64 = 24.0;

#[derive(Debug, Clone)]
pub struct TrackChoice {
    pub id: String,
    pub label: String,
}

#[derive(Debug, Clone)]
pub struct ChapterMarker {
    pub title: String,
    pub start_secs: f64,
    pub end_secs: Option<f64>,
}

#[derive(Debug, Clone)]
pub struct MediaTechInfo {
    pub badge: String,
    pub duration_secs: f64,
    pub audio_tracks: Vec<TrackChoice>,
    pub subtitle_tracks: Vec<TrackChoice>,
    pub chapters: Vec<ChapterMarker>,
}

#[derive(Clone)]
pub struct PlaybackCallbacks {
    pub on_frame: Arc<dyn Fn(SharedPixelBuffer<Rgb8Pixel>) + Send + Sync>,
    pub on_progress: Arc<dyn Fn(f64, f64, String) + Send + Sync>,
    pub on_tracks: Arc<dyn Fn(MediaTechInfo) + Send + Sync>,
    pub on_state: Arc<dyn Fn(bool, String) + Send + Sync>,
    pub on_ended: Arc<dyn Fn() + Send + Sync>,
}

struct SessionState {
    generation: u64,
    url: String,
    sidecar_sub_url: Option<String>,
    duration_secs: f64,
    src_width: u32,
    src_height: u32,
    width: u32,
    height: u32,
    probed: bool,
    video_stream_idx: usize,
    has_audio: bool,
    audio_active: bool,
    last_position_secs: f64,
    audio_track_count: usize,
    selected_audio_idx: usize,
    stereo_mode: u8, // 0 = 2D, 1 = 3D SBS -> 2D, 2 = 3D OU -> 2D
    speed: f64,
    hw_accel: bool,
    audio_preset: String,
    ab_start: Option<f64>,
    ab_end: Option<f64>,
    paused: Arc<AtomicBool>,
    loop_playback: bool,
    volume: f32,
    muted: bool,
    sub_enabled: bool,
    selected_sub_id: String,
    sub_delay_secs: f64,
    sub_cues: Arc<Mutex<Vec<SubtitleCue>>>,
    sub_generation: Arc<AtomicU64>,
    sub_child: Arc<Mutex<Option<Child>>>,
    chapters: Vec<ChapterMarker>,
    last_frame: Arc<Mutex<Option<(Vec<u8>, u32, u32)>>>,
    audio_samples_played: Arc<AtomicU64>,
    base_seek_secs: f64,
    audio_child: Option<Child>,
    video_child: Option<Child>,
    audio_player: Option<AudioPlayer>,
    _sink_handle: Option<rodio::MixerDeviceSink>,
}

#[derive(Clone)]
pub struct BuiltinPlayer {
    state: Arc<Mutex<SessionState>>,
}

impl BuiltinPlayer {
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(SessionState {
                generation: 0,
                url: String::new(),
                sidecar_sub_url: None,
                duration_secs: 0.0,
                src_width: 1920,
                src_height: 1080,
                width: 1920,
                height: 1080,
                probed: false,
                video_stream_idx: 0,
                has_audio: true,
                audio_active: false,
                last_position_secs: 0.0,
                audio_track_count: 0,
                selected_audio_idx: 0,
                stereo_mode: 0,
                speed: 1.0,
                hw_accel: true,
                audio_preset: "Normal".to_string(),
                ab_start: None,
                ab_end: None,
                paused: Arc::new(AtomicBool::new(false)),
                loop_playback: false,
                volume: 1.0,
                muted: false,
                sub_enabled: true,
                selected_sub_id: "off".to_string(),
                sub_delay_secs: 0.0,
                sub_cues: Arc::new(Mutex::new(Vec::new())),
                sub_generation: Arc::new(AtomicU64::new(0)),
                sub_child: Arc::new(Mutex::new(None)),
                chapters: Vec::new(),
                last_frame: Arc::new(Mutex::new(None)),
                audio_samples_played: Arc::new(AtomicU64::new(0)),
                base_seek_secs: 0.0,
                audio_child: None,
                video_child: None,
                audio_player: None,
                _sink_handle: None,
            })),
        }
    }

    pub fn is_available() -> bool {
        let mut cmd = Command::new(resolve_bundled_tool("ffmpeg"));
        configure_no_window(&mut cmd);
        cmd.arg("-version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    pub fn open(
        &self,
        url: String,
        title: String,
        sidecar_sub_url: Option<String>,
        start_at_secs: f64,
        initial_stereo_mode: u8,
        callbacks: PlaybackCallbacks,
    ) {
        self.stop();

        let generation = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.generation += 1;
            st.url = url.clone();
            st.sidecar_sub_url = sidecar_sub_url.clone();
            st.base_seek_secs = start_at_secs.max(0.0);
            st.selected_audio_idx = 0;
            st.stereo_mode = initial_stereo_mode;
            st.speed = 1.0;
            st.ab_start = None;
            st.ab_end = None;
            st.sub_delay_secs = 0.0;
            st.selected_sub_id = "off".to_string();
            st.sub_enabled = false;
            st.sub_cues.lock().unwrap_or_else(|e| e.into_inner()).clear();
            st.paused.store(false, Ordering::Relaxed);
            st.generation
        };

        let state_arc = self.state.clone();
        std::thread::spawn(move || {
            (callbacks.on_state)(true, format!("Loading {title}..."));
            let probe = probe_media(&url, sidecar_sub_url.as_deref()).unwrap_or_else(|_| {
                ProbeInfo::fallback(sidecar_sub_url.as_deref())
            });

            let default_sub = probe
                .subtitle_tracks
                .iter()
                .find(|t| {
                    if t.id == "off" {
                        return false;
                    }
                    let low = t.label.to_lowercase();
                    !low.contains("sign") && !low.contains("song") && !low.contains("forced")
                })
                .or_else(|| probe.subtitle_tracks.iter().find(|t| t.id != "off"))
                .map(|t| t.id.clone())
                .unwrap_or_else(|| "off".to_string());

            let (cues_ref, sub_gen, sub_child_ref, my_sub_gen, should_spawn_sub) = {
                let mut st = state_arc.lock().unwrap_or_else(|e| e.into_inner());
                if st.generation != generation {
                    return;
                }
                st.duration_secs = probe.duration_secs;
                st.src_width = probe.src_width;
                st.src_height = probe.src_height;
                st.width = probe.width;
                st.height = probe.height;
                st.probed = probe.probed;
                st.video_stream_idx = probe.video_stream_idx;
                st.has_audio = probe.has_audio;
                st.last_position_secs = start_at_secs.max(0.0);
                st.audio_track_count = probe.audio_tracks.len();
                st.chapters = probe.chapters.clone();
                // Preserve an already-loaded local/offline sidecar subtitle (`file:...`)
                let keep_local_sub = st.selected_sub_id.starts_with("file:");
                if !keep_local_sub {
                    st.selected_sub_id = default_sub.clone();
                    st.sub_enabled = default_sub != "off";
                    let g = st.sub_generation.fetch_add(1, Ordering::Relaxed) + 1;
                    (
                        st.sub_cues.clone(),
                        st.sub_generation.clone(),
                        st.sub_child.clone(),
                        g,
                        default_sub != "off",
                    )
                } else {
                    let g = st.sub_generation.load(Ordering::Relaxed);
                    (
                        st.sub_cues.clone(),
                        st.sub_generation.clone(),
                        st.sub_child.clone(),
                        g,
                        false,
                    )
                }
            };

            (callbacks.on_tracks)(MediaTechInfo {
                badge: probe.tech_badge.clone(),
                duration_secs: probe.duration_secs,
                audio_tracks: probe.audio_tracks,
                subtitle_tracks: probe.subtitle_tracks,
                chapters: probe.chapters,
            });

            if should_spawn_sub {
                spawn_subtitle_loader(
                    url.clone(),
                    sidecar_sub_url,
                    default_sub,
                    cues_ref,
                    sub_gen,
                    sub_child_ref,
                    my_sub_gen,
                );
            }

            let start_pos = if probe.duration_secs > 10.0 && start_at_secs < probe.duration_secs - 15.0 {
                start_at_secs.max(0.0)
            } else {
                0.0
            };

            if let Err(e) = start_streams(state_arc, generation, start_pos, &callbacks) {
                (callbacks.on_state)(false, format!("Playback error: {e}"));
            }
        });
    }

    pub fn toggle_pause(&self) -> bool {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let next = !st.paused.load(Ordering::Relaxed);
        st.paused.store(next, Ordering::Relaxed);
        if let Some(ap) = st.audio_player.as_ref() {
            if next {
                ap.pause();
            } else {
                ap.play();
            }
        }
        next
    }

    pub fn set_volume(&self, vol: f32) {
        let clamped = vol.clamp(0.0, 1.5);
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.volume = clamped;
        let effective = if st.muted { 0.0 } else { clamped };
        if let Some(ap) = st.audio_player.as_ref() {
            ap.set_volume(effective);
        }
    }

    pub fn set_muted(&self, muted: bool) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.muted = muted;
        let effective = if muted { 0.0 } else { st.volume };
        if let Some(ap) = st.audio_player.as_ref() {
            ap.set_volume(effective);
        }
    }

    pub fn set_loop(&self, enabled: bool) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).loop_playback = enabled;
    }

    pub fn set_hw_accel(&self, enabled: bool) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).hw_accel = enabled;
    }

    pub fn set_hw_accel_live(&self, enabled: bool, callbacks: PlaybackCallbacks) -> bool {
        let pos = self.current_position_secs();
        let (changed, active) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let changed = st.hw_accel != enabled;
            st.hw_accel = enabled;
            (changed, !st.url.is_empty())
        };
        if changed && active {
            self.seek(pos, callbacks);
        }
        changed
    }

    pub fn set_audio_preset(&self, preset: &str, callbacks: PlaybackCallbacks) {
        let pos = self.current_position_secs();
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.audio_preset = preset.to_string();
        }
        if !self.state.lock().unwrap_or_else(|e| e.into_inner()).url.is_empty() {
            self.seek(pos, callbacks);
        }
    }

    pub fn cycle_ab_repeat(&self) -> String {
        let cur = self.current_position_secs();
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match (st.ab_start, st.ab_end) {
            (None, _) => {
                st.ab_start = Some(cur);
                st.ab_end = None;
                format!("A: {:02}:{:02}", (cur as u64) / 60, (cur as u64) % 60)
            }
            (Some(a), None) => {
                if cur > a + 1.0 {
                    st.ab_end = Some(cur);
                    format!(
                        "A–B {:02}:{:02}–{:02}:{:02}",
                        (a as u64) / 60,
                        (a as u64) % 60,
                        (cur as u64) / 60,
                        (cur as u64) % 60
                    )
                } else {
                    st.ab_start = None;
                    st.ab_end = None;
                    "Off".to_string()
                }
            }
            (Some(_), Some(_)) => {
                st.ab_start = None;
                st.ab_end = None;
                "Off".to_string()
            }
        }
    }

    pub fn chapters(&self) -> Vec<ChapterMarker> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .chapters
            .clone()
    }

    pub fn chapter_title_at(&self, secs: f64) -> String {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.chapters
            .iter()
            .rev()
            .find(|c| c.start_secs <= secs + 0.5)
            .map(|c| c.title.clone())
            .unwrap_or_default()
    }

    pub fn set_speed(&self, speed: f64, callbacks: PlaybackCallbacks) {
        let clamped = speed.clamp(0.5, 2.0);
        let pos = self.current_position_secs();
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.speed = clamped;
        }
        self.seek(pos, callbacks);
    }

    pub fn set_stereo_mode(&self, mode: u8, callbacks: PlaybackCallbacks) {
        let pos = self.current_position_secs();
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.stereo_mode = mode % 3;
        }
        self.seek(pos, callbacks);
    }

    pub fn select_audio_track(&self, idx: usize, callbacks: PlaybackCallbacks) {
        let pos = self.current_position_secs();
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if idx < st.audio_track_count {
                st.selected_audio_idx = idx;
            }
        }
        self.seek(pos, callbacks);
    }

    pub fn select_subtitle_track(&self, sub_id: &str) {
        let (url, sidecar, cues_ref, sub_gen, sub_child_ref, my_sub_gen) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.selected_sub_id = sub_id.to_string();
            st.sub_enabled = sub_id != "off";
            st.sub_cues.lock().unwrap_or_else(|e| e.into_inner()).clear();
            let g = st.sub_generation.fetch_add(1, Ordering::Relaxed) + 1;
            kill_sub_child(&st.sub_child);
            (
                st.url.clone(),
                st.sidecar_sub_url.clone(),
                st.sub_cues.clone(),
                st.sub_generation.clone(),
                st.sub_child.clone(),
                g,
            )
        };
        if sub_id != "off" && !url.is_empty() {
            spawn_subtitle_loader(
                url,
                sidecar,
                sub_id.to_string(),
                cues_ref,
                sub_gen,
                sub_child_ref,
                my_sub_gen,
            );
        }
    }

    pub fn load_external_subtitle_file(&self, file_path: &str) -> Result<String> {
        let p = std::path::Path::new(file_path.trim().trim_matches('"'));
        if !p.is_file() {
            return Err(anyhow!("Subtitle file not found: {}", p.display()));
        }
        let label = p
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("External Subtitle")
            .to_string();
        let id = format!("file:{}", p.display());
        let (cues_ref, sub_gen, sub_child_ref, my_sub_gen) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.selected_sub_id = id.clone();
            st.sub_enabled = true;
            st.sub_cues.lock().unwrap_or_else(|e| e.into_inner()).clear();
            let g = st.sub_generation.fetch_add(1, Ordering::Relaxed) + 1;
            kill_sub_child(&st.sub_child);
            (
                st.sub_cues.clone(),
                st.sub_generation.clone(),
                st.sub_child.clone(),
                g,
            )
        };
        spawn_subtitle_loader(
            String::new(),
            None,
            id,
            cues_ref,
            sub_gen,
            sub_child_ref,
            my_sub_gen,
        );
        Ok(label)
    }

    pub fn adjust_subtitle_delay(&self, delta_secs: f64) -> f64 {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.sub_delay_secs = ((st.sub_delay_secs + delta_secs) * 10.0).round() / 10.0;
        st.sub_delay_secs
    }

    pub fn seek(&self, target_secs: f64, callbacks: PlaybackCallbacks) {
        let (seek_to, generation) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.url.is_empty() {
                return;
            }
            kill_children(&mut st);
            st.generation += 1;
            let clamped = if st.duration_secs > 0.0 {
                target_secs.clamp(0.0, (st.duration_secs - 0.5).max(0.0))
            } else {
                target_secs.max(0.0)
            };
            st.base_seek_secs = clamped;
            st.paused.store(false, Ordering::Relaxed);
            (clamped, st.generation)
        };

        let state_arc = self.state.clone();
        std::thread::spawn(move || {
            if let Err(e) = start_streams(state_arc, generation, seek_to, &callbacks) {
                (callbacks.on_state)(false, format!("Seek error: {e}"));
            }
        });
    }

    pub fn current_position_secs(&self) -> f64 {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.audio_active {
            let samples = st.audio_samples_played.load(Ordering::Relaxed);
            let raw_elapsed = samples as f64 / (SAMPLE_RATE as f64 * CHANNELS as f64);
            st.base_seek_secs + raw_elapsed * st.speed
        } else {
            st.last_position_secs
        }
    }

    pub fn next_chapter_secs(&self) -> Option<f64> {
        let cur = self.current_position_secs();
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.chapters
            .iter()
            .find(|c| c.start_secs > cur + 2.0)
            .map(|c| c.start_secs)
    }

    pub fn take_snapshot(&self, title: &str) -> Result<std::path::PathBuf> {
        let frame_arc = self.state.lock().unwrap_or_else(|e| e.into_inner()).last_frame.clone();
        let guard = frame_arc.lock().unwrap_or_else(|e| e.into_inner());
        let Some((bytes, w, h)) = guard.as_ref() else {
            return Err(anyhow!("No video frame available yet"));
        };
        let img = image::RgbImage::from_raw(*w, *h, bytes.clone())
            .ok_or_else(|| anyhow!("Invalid frame dimensions"))?;
        let dir = dirs::picture_dir()
            .or_else(dirs::home_dir)
            .unwrap_or_else(|| std::path::PathBuf::from("."))
            .join("VeloFTP");
        std::fs::create_dir_all(&dir)?;
        let safe: String = title
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .take(40)
            .collect();
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let dest = dir.join(format!("{safe}_{ts}.png"));
        img.save(&dest)?;
        Ok(dest)
    }

    pub fn stop(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.generation += 1;
        st.sub_generation.fetch_add(1, Ordering::Relaxed);
        kill_sub_child(&st.sub_child);
        kill_children(&mut st);
    }
}

fn kill_sub_child(sub_child: &Arc<Mutex<Option<Child>>>) {
    if let Some(mut c) = sub_child.lock().unwrap_or_else(|e| e.into_inner()).take() {
        let _ = c.kill();
        let _ = c.wait();
    }
}

fn kill_children(st: &mut SessionState) {
    if let Some(ap) = st.audio_player.take() {
        ap.stop();
    }
    st._sink_handle = None;
    if let Some(mut c) = st.audio_child.take() {
        let _ = c.kill();
        let _ = c.wait();
    }
    if let Some(mut c) = st.video_child.take() {
        let _ = c.kill();
        let _ = c.wait();
    }
}

fn insert_cues_sorted(cues_ref: &Arc<Mutex<Vec<SubtitleCue>>>, new_cues: Vec<SubtitleCue>) {
    if new_cues.is_empty() {
        return;
    }
    let mut guard = cues_ref.lock().unwrap_or_else(|e| e.into_inner());
    let needs_sort = guard
        .last()
        .map(|last| new_cues.iter().any(|c| c.start_secs < last.start_secs))
        .unwrap_or(false);
    guard.extend(new_cues);
    if needs_sort {
        guard.sort_by(|a, b| {
            a.start_secs
                .partial_cmp(&b.start_secs)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
    }
}

fn spawn_subtitle_loader(
    media_url: String,
    sidecar_url: Option<String>,
    sub_id: String,
    cues_ref: Arc<Mutex<Vec<SubtitleCue>>>,
    sub_gen: Arc<AtomicU64>,
    sub_child_ref: Arc<Mutex<Option<Child>>>,
    my_sub_gen: u64,
) {
    std::thread::spawn(move || {
        let mut cmd = Command::new(resolve_bundled_tool("ffmpeg"));
        configure_no_window(&mut cmd);

        if let Some(idx_str) = sub_id.strip_prefix("emb:") {
            let map_spec = format!("0:s:{idx_str}");
            cmd.args([
                "-loglevel",
                "error",
                "-i",
                &media_url,
                "-vn",
                "-an",
                "-dn",
                "-map",
                &map_spec,
                "-f",
                "srt",
                "-",
            ]);
        } else if sub_id == "sidecar" {
            let Some(s_url) = sidecar_url else { return };
            cmd.args(["-loglevel", "error", "-i", &s_url, "-f", "srt", "-"]);
        } else if let Some(path) = sub_id.strip_prefix("file:") {
            if let Ok(raw) = std::fs::read_to_string(path) {
                let parsed = parse_subtitles(&raw);
                if !parsed.is_empty() && sub_gen.load(Ordering::Relaxed) == my_sub_gen {
                    *cues_ref.lock().unwrap_or_else(|e| e.into_inner()) = parsed;
                    return;
                }
            }
            cmd.args(["-loglevel", "error", "-i", path, "-f", "srt", "-"]);
        } else {
            return;
        }

        cmd.stdout(Stdio::piped()).stderr(Stdio::null());
        let Ok(mut child) = cmd.spawn() else {
            return;
        };
        let Some(stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return;
        };
        {
            let mut slot = sub_child_ref.lock().unwrap_or_else(|e| e.into_inner());
            if sub_gen.load(Ordering::Relaxed) != my_sub_gen {
                let _ = child.kill();
                let _ = child.wait();
                return;
            }
            if let Some(mut prev) = slot.replace(child) {
                let _ = prev.kill();
                let _ = prev.wait();
            }
        }

        let mut reader = BufReader::new(stdout);
        let mut block = String::new();
        let mut line = String::new();

        loop {
            if sub_gen.load(Ordering::Relaxed) != my_sub_gen {
                kill_sub_child(&sub_child_ref);
                return;
            }
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {
                    if line.trim().is_empty() {
                        if !block.is_empty() {
                            let parsed = parse_subtitles(&block);
                            if sub_gen.load(Ordering::Relaxed) == my_sub_gen {
                                insert_cues_sorted(&cues_ref, parsed);
                            }
                            block.clear();
                        }
                    } else {
                        block.push_str(&line);
                    }
                }
                Err(_) => break,
            }
        }

        if !block.is_empty() && sub_gen.load(Ordering::Relaxed) == my_sub_gen {
            let parsed = parse_subtitles(&block);
            insert_cues_sorted(&cues_ref, parsed);
        }
        if sub_gen.load(Ordering::Relaxed) == my_sub_gen {
            kill_sub_child(&sub_child_ref);
        }
    });
}

fn start_streams(
    state_arc: Arc<Mutex<SessionState>>,
    generation: u64,
    initial_seek_secs: f64,
    callbacks: &PlaybackCallbacks,
) -> Result<()> {
    let mut seek_secs = initial_seek_secs;

    'restart: loop {
    let (
        url,
        src_width,
        src_height,
        width,
        height,
        probed,
        video_stream_idx,
        duration_secs,
        has_audio,
        audio_idx,
        stereo_mode,
        speed,
        hw_accel,
        audio_preset,
        effective_vol,
        paused,
        samples_counter,
        cues_ref,
        last_frame_ref,
    ) = {
        let mut st = state_arc.lock().unwrap_or_else(|e| e.into_inner());
        if st.generation != generation {
            return Ok(());
        }
        st.audio_samples_played.store(0, Ordering::Relaxed);
        st.audio_active = false;
        st.base_seek_secs = seek_secs;
        st.last_position_secs = seek_secs;
        let eff_vol = if st.muted { 0.0 } else { st.volume };
        (
            st.url.clone(),
            st.src_width,
            st.src_height,
            st.width,
            st.height,
            st.probed,
            st.video_stream_idx,
            st.duration_secs,
            st.has_audio,
            st.selected_audio_idx,
            st.stereo_mode,
            st.speed,
            st.hw_accel,
            st.audio_preset.clone(),
            eff_vol,
            st.paused.clone(),
            st.audio_samples_played.clone(),
            st.sub_cues.clone(),
            st.last_frame.clone(),
        )
    };

    let seek_arg = format!("{seek_secs:.3}");

    let mut audio_active = false;
    if has_audio {
        let mut acmd = Command::new(resolve_bundled_tool("ffmpeg"));
        configure_no_window(&mut acmd);
        let map_arg = format!("0:a:{audio_idx}?");
        let eq_filter = match audio_preset.as_str() {
            "Dialogue Boost" => ",highpass=f=120,equalizer=f=2800:width_type=o:width=2:g=6,dynaudnorm=f=150:g=15",
            "Night Mode" => ",acompressor=threshold=-20dB:ratio=4:attack=5:release=100,dynaudnorm=f=100:g=11",
            "Bass Boost" => ",equalizer=f=80:width_type=o:width=1.5:g=6",
            _ => "",
        };
        let atempo_arg = format!("atempo={speed:.2}{eq_filter}");
        acmd.args([
            "-loglevel",
            "error",
            "-ss",
            &seek_arg,
            "-i",
            &url,
            "-map",
            &map_arg,
            "-vn",
            "-filter:a",
            &atempo_arg,
            "-f",
            "f32le",
            "-ac",
            "2",
            "-ar",
            "44100",
            "-",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

        if let Ok(mut achild) = acmd.spawn() {
            if let Some(astdout) = achild.stdout.take() {
                if let Ok(mut sink_handle) = DeviceSinkBuilder::open_default_sink() {
                    sink_handle.log_on_drop(false);
                    let player = AudioPlayer::connect_new(&sink_handle.mixer());
                    player.set_volume(effective_vol);
                    let src = PcmStreamSource::new(astdout, samples_counter.clone());
                    player.append(src);

                    let mut st = state_arc.lock().unwrap_or_else(|e| e.into_inner());
                    if st.generation != generation {
                        let _ = achild.kill();
                        let _ = achild.wait();
                        return Ok(());
                    }
                    st.audio_child = Some(achild);
                    st.audio_player = Some(player);
                    st._sink_handle = Some(sink_handle);
                    st.audio_active = true;
                    audio_active = true;
                } else {
                    let _ = achild.kill();
                    let _ = achild.wait();
                }
            }
        }
    }

    let mut vcmd = Command::new(resolve_bundled_tool("ffmpeg"));
    configure_no_window(&mut vcmd);
    let vf_opt = match stereo_mode {
        1 => Some(format!("crop=iw/2:ih:0:0,scale={width}:{height}:flags=lanczos")),
        2 => Some(format!("crop=iw:ih/2:0:0,scale={width}:{height}:flags=lanczos")),
        _ if !probed || width != src_width || height != src_height => {
            Some(format!("scale={width}:{height}:flags=lanczos"))
        }
        _ => None, // Native 1:1 resolution (e.g. 1080p) — zero rescaling blur
    };
    let vmap = format!("0:v:{video_stream_idx}");
    vcmd.args(["-loglevel", "error", "-ss", &seek_arg]);
    if hw_accel {
        vcmd.args(["-hwaccel", "auto"]);
    }
    vcmd.args([
        "-i",
        &url,
        "-map",
        &vmap,
        "-an",
        "-sws_flags",
        "lanczos+accurate_rnd+full_chroma_int",
    ]);
    if let Some(vf) = vf_opt.as_deref() {
        vcmd.args(["-vf", vf]);
    }
    vcmd.args([
        "-r",
        "24",
        "-f",
        "rawvideo",
        "-pix_fmt",
        "rgb24",
        "-",
    ])
    .stdout(Stdio::piped())
    .stderr(Stdio::null());

    let mut vchild = match vcmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let mut st = state_arc.lock().unwrap_or_else(|e| e.into_inner());
            if st.generation == generation {
                kill_children(&mut st);
            }
            return Err(e).context(
                "Failed to spawn ffmpeg. Ensure ffmpeg is bundled alongside veloftp.exe or installed on PATH.",
            );
        }
    };
    let mut vstdout = match vchild.stdout.take() {
        Some(s) => s,
        None => {
            let _ = vchild.kill();
            let _ = vchild.wait();
            let mut st = state_arc.lock().unwrap_or_else(|e| e.into_inner());
            if st.generation == generation {
                kill_children(&mut st);
            }
            return Err(anyhow!("Missing ffmpeg video stdout"));
        }
    };

    {
        let mut st = state_arc.lock().unwrap_or_else(|e| e.into_inner());
        if st.generation != generation {
            let _ = vchild.kill();
            let _ = vchild.wait();
            return Ok(());
        }
        st.video_child = Some(vchild);
    }

    (callbacks.on_state)(true, "Playing".to_string());

    let frame_bytes = (width as usize) * (height as usize) * 3;
    let mut buf = vec![0u8; frame_bytes];
    let mut frame_idx: u64 = 0;
    let wall_start = Instant::now();
    let mut paused_accum = Duration::ZERO;
    let mut last_progress = Instant::now();
    let mut consecutive_drops: u32 = 0;

    loop {
        if state_arc.lock().unwrap_or_else(|e| e.into_inner()).generation != generation {
            break;
        }

        if paused.load(Ordering::Relaxed) {
            let p_start = Instant::now();
            while paused.load(Ordering::Relaxed) {
                if state_arc.lock().unwrap_or_else(|e| e.into_inner()).generation != generation {
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(30));
            }
            paused_accum += p_start.elapsed();
        }

        if vstdout.read_exact(&mut buf).is_err() {
            break;
        }

        // Media seconds advanced since seek_secs
        let frame_media_pts = frame_idx as f64 / TARGET_FPS;
        frame_idx += 1;

        let media_clock = if audio_active {
            let samples = samples_counter.load(Ordering::Relaxed);
            let wall_audio = samples as f64 / (SAMPLE_RATE as f64 * CHANNELS as f64);
            wall_audio * speed
        } else {
            wall_start
                .elapsed()
                .saturating_sub(paused_accum)
                .as_secs_f64()
                * speed
        };

        let ahead_media = frame_media_pts - media_clock;
        let ahead_wall = ahead_media / speed;
        let drop_frame = if ahead_wall > 0.004 && ahead_wall < 2.0 {
            std::thread::sleep(Duration::from_secs_f64(ahead_wall));
            consecutive_drops = 0;
            false
        } else if ahead_wall < -0.15 && consecutive_drops < 4 {
            consecutive_drops += 1;
            true
        } else {
            consecutive_drops = 0;
            false
        };

        if !drop_frame {
            let pixel_buf = SharedPixelBuffer::<Rgb8Pixel>::clone_from_slice(&buf, width, height);
            (callbacks.on_frame)(pixel_buf);
        }

        if last_progress.elapsed() >= Duration::from_millis(120) {
            last_progress = Instant::now();
            if let Ok(mut lf) = last_frame_ref.try_lock() {
                *lf = Some((buf.clone(), width, height));
            }
            let current_pos = seek_secs + media_clock;
            let (sub_on, sub_delay, ab_loop_back) = {
                let mut st = state_arc.lock().unwrap_or_else(|e| e.into_inner());
                st.last_position_secs = current_pos;
                let ab_back = match (st.ab_start, st.ab_end) {
                    (Some(a), Some(b)) if current_pos >= b => Some(a),
                    _ => None,
                };
                (st.sub_enabled, st.sub_delay_secs, ab_back)
            };
            if let Some(a_secs) = ab_loop_back {
                {
                    let mut st = state_arc.lock().unwrap_or_else(|e| e.into_inner());
                    if st.generation != generation {
                        return Ok(());
                    }
                    kill_children(&mut st);
                }
                seek_secs = a_secs;
                continue 'restart;
            }
            let sub_line = if sub_on {
                let cues = cues_ref.lock().unwrap_or_else(|e| e.into_inner());
                active_subtitle_at(&cues, current_pos - sub_delay)
            } else {
                String::new()
            };
            (callbacks.on_progress)(current_pos, duration_secs, sub_line);
        }
    }

    let (same_gen, should_loop) = {
        let mut st = state_arc.lock().unwrap_or_else(|e| e.into_inner());
        let same = st.generation == generation;
        if same {
            kill_children(&mut st);
        }
        (same, same && st.loop_playback)
    };

    if should_loop && frame_idx > 0 {
        seek_secs = 0.0;
        continue 'restart;
    } else if same_gen {
        if frame_idx == 0 {
            (callbacks.on_state)(
                false,
                "Playback failed — stream could not be decoded or timed out".to_string(),
            );
        } else {
            (callbacks.on_ended)();
        }
    }

    return Ok(());
    }
}

struct ProbeInfo {
    duration_secs: f64,
    src_width: u32,
    src_height: u32,
    width: u32,
    height: u32,
    probed: bool,
    video_stream_idx: usize,
    has_audio: bool,
    tech_badge: String,
    audio_tracks: Vec<TrackChoice>,
    subtitle_tracks: Vec<TrackChoice>,
    chapters: Vec<ChapterMarker>,
}

impl ProbeInfo {
    fn fallback(sidecar_url: Option<&str>) -> Self {
        let mut subs = vec![TrackChoice {
            id: "off".to_string(),
            label: "Off".to_string(),
        }];
        if sidecar_url.is_some() {
            subs.push(TrackChoice {
                id: "sidecar".to_string(),
                label: "Server Sidecar (.SRT)".to_string(),
            });
        }
        Self {
            duration_secs: 0.0,
            src_width: 1920,
            src_height: 1080,
            width: 1920,
            height: 1080,
            probed: false,
            video_stream_idx: 0,
            has_audio: true,
            tech_badge: "HD Stream".to_string(),
            audio_tracks: vec![TrackChoice {
                id: "0".to_string(),
                label: "Track 1 (Default)".to_string(),
            }],
            subtitle_tracks: subs,
            chapters: Vec::new(),
        }
    }
}

#[derive(Deserialize)]
struct FfprobeOut {
    #[serde(default)]
    format: Option<FfprobeFormat>,
    #[serde(default)]
    streams: Vec<FfprobeStream>,
    #[serde(default)]
    chapters: Vec<FfprobeChapter>,
}

#[derive(Deserialize)]
struct FfprobeChapter {
    #[serde(default)]
    start_time: Option<String>,
    #[serde(default)]
    end_time: Option<String>,
    #[serde(default)]
    tags: HashMap<String, String>,
}

#[derive(Deserialize)]
struct FfprobeFormat {
    #[serde(default)]
    duration: Option<String>,
}

#[derive(Deserialize)]
struct FfprobeStream {
    #[serde(default)]
    codec_type: Option<String>,
    #[serde(default)]
    codec_name: Option<String>,
    #[serde(default)]
    width: Option<u32>,
    #[serde(default)]
    height: Option<u32>,
    #[serde(default)]
    channels: Option<u32>,
    #[serde(default)]
    tags: HashMap<String, String>,
    #[serde(default)]
    disposition: HashMap<String, i32>,
}

fn resolve_bundled_tool(name: &str) -> std::path::PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            #[cfg(windows)]
            let file_name = format!("{name}.exe");
            #[cfg(not(windows))]
            let file_name = name.to_string();

            let beside_exe = dir.join(&file_name);
            if beside_exe.is_file() {
                return beside_exe;
            }
            let in_bin = dir.join("bin").join(&file_name);
            if in_bin.is_file() {
                return in_bin;
            }
        }
    }
    std::path::PathBuf::from(name)
}

fn probe_media(url: &str, sidecar_url: Option<&str>) -> Result<ProbeInfo> {
    let mut cmd = Command::new(resolve_bundled_tool("ffprobe"));
    configure_no_window(&mut cmd);
    let out = cmd
        .args([
            "-v",
            "quiet",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
            "-show_chapters",
            url,
        ])
        .output()?;

    let parsed: FfprobeOut = serde_json::from_slice(&out.stdout)?;
    let duration_secs = parsed
        .format
        .and_then(|f| f.duration)
        .and_then(|d| d.parse::<f64>().ok())
        .unwrap_or(0.0);

    let mut src_w = 1920u32;
    let mut src_h = 1080u32;
    let mut vcodec = String::from("VIDEO");
    let mut found_primary_video = false;
    let mut audio_tracks = Vec::new();
    let mut subtitle_tracks = vec![TrackChoice {
        id: "off".to_string(),
        label: "Off".to_string(),
    }];

    if sidecar_url.is_some() {
        subtitle_tracks.push(TrackChoice {
            id: "sidecar".to_string(),
            label: "Server Subtitle (.SRT)".to_string(),
        });
    }

    let mut video_ord = 0usize;
    let mut video_stream_idx = 0usize;
    let mut audio_ord = 0usize;
    let mut sub_ord = 0usize;

    for s in parsed.streams {
        let lang = s
            .tags
            .get("language")
            .or_else(|| s.tags.get("LANGUAGE"))
            .map(|l| l.to_uppercase())
            .unwrap_or_else(|| "UND".to_string());
        let title_tag = s
            .tags
            .get("title")
            .or_else(|| s.tags.get("TITLE"))
            .cloned()
            .unwrap_or_default();
        let codec = s
            .codec_name
            .as_deref()
            .unwrap_or("unknown")
            .to_uppercase();

        match s.codec_type.as_deref() {
            Some("video") => {
                let is_attached_pic =
                    s.disposition.get("attached_pic").copied().unwrap_or(0) != 0;
                let is_cover_image = matches!(
                    codec.as_str(),
                    "MJPEG" | "PNG" | "WEBP" | "BMP" | "GIF" | "TIFF"
                );
                if let (Some(w), Some(h)) = (s.width, s.height) {
                    if w > 0 && h > 0 && !is_attached_pic {
                        // Never let an embedded cover thumbnail overwrite the real movie stream
                        if !found_primary_video && !is_cover_image {
                            src_w = w;
                            src_h = h;
                            vcodec = codec;
                            video_stream_idx = video_ord;
                            found_primary_video = true;
                        } else if !found_primary_video && (w > src_w || src_w == 1920) {
                            src_w = w;
                            src_h = h;
                            vcodec = codec;
                            video_stream_idx = video_ord;
                        }
                    }
                }
                video_ord += 1;
            }
            Some("audio") => {
                let ch = s.channels.map(|c| format!("{c}ch")).unwrap_or_default();
                let label = if title_tag.is_empty() {
                    format!("Audio {} • {lang} ({codec} {ch})", audio_ord + 1)
                } else {
                    format!("{} • {lang} ({codec})", title_tag)
                };
                audio_tracks.push(TrackChoice {
                    id: audio_ord.to_string(),
                    label: label.trim().to_string(),
                });
                audio_ord += 1;
            }
            Some("subtitle") => {
                // Skip bitmap-only PGS/DVD subtitles that can't be converted to text SRT
                let is_bitmap = codec.contains("PGS") || codec.contains("DVD_SUB");
                if !is_bitmap {
                    let label = if title_tag.is_empty() {
                        format!("Sub {} • {lang} ({codec})", sub_ord + 1)
                    } else {
                        format!("{} • {lang}", title_tag)
                    };
                    subtitle_tracks.push(TrackChoice {
                        id: format!("emb:{sub_ord}"),
                        label,
                    });
                }
                sub_ord += 1;
            }
            _ => {}
        }
    }

    let has_audio = !audio_tracks.is_empty();
    let tech_badge = format!("{src_w}×{src_h} • {vcodec}");

    // Keep native 1080p 1:1 (only downscale 4K+ to 1080p with Lanczos)
    let scale = (1920.0 / src_w as f64).min(1080.0 / src_h as f64).min(1.0);
    let mut w = ((src_w as f64 * scale).round() as u32).max(2);
    let mut h = ((src_h as f64 * scale).round() as u32).max(2);
    if w % 2 != 0 {
        w -= 1;
    }
    if h % 2 != 0 {
        h -= 1;
    }

    let chapters: Vec<ChapterMarker> = parsed
        .chapters
        .into_iter()
        .enumerate()
        .filter_map(|(i, c)| {
            let start = c.start_time?.parse::<f64>().ok()?;
            let end = c.end_time.and_then(|e| e.parse::<f64>().ok());
            let title = c
                .tags
                .get("title")
                .or_else(|| c.tags.get("TITLE"))
                .cloned()
                .unwrap_or_else(|| format!("Chapter {}", i + 1));
            Some(ChapterMarker {
                title,
                start_secs: start,
                end_secs: end,
            })
        })
        .collect();

    Ok(ProbeInfo {
        duration_secs,
        src_width: src_w,
        src_height: src_h,
        width: w,
        height: h,
        probed: true,
        video_stream_idx,
        has_audio,
        tech_badge,
        audio_tracks,
        subtitle_tracks,
        chapters,
    })
}

struct PcmStreamSource {
    reader: ChildStdout,
    buf: Vec<u8>,
    pos: usize,
    len: usize,
    samples_played: Arc<AtomicU64>,
}

impl PcmStreamSource {
    fn new(reader: ChildStdout, samples_played: Arc<AtomicU64>) -> Self {
        Self {
            reader,
            buf: vec![0u8; 16 * 1024],
            pos: 0,
            len: 0,
            samples_played,
        }
    }
}

impl Iterator for PcmStreamSource {
    type Item = Sample;

    fn next(&mut self) -> Option<Self::Item> {
        if self.pos + 4 > self.len {
            let leftover = self.len.saturating_sub(self.pos);
            if leftover > 0 {
                self.buf.copy_within(self.pos..self.len, 0);
            }
            self.pos = 0;
            self.len = leftover;

            while self.len < 4 {
                match self.reader.read(&mut self.buf[self.len..]) {
                    Ok(0) => return None,
                    Ok(n) => self.len += n,
                    Err(_) => return None,
                }
            }
        }

        let sample = f32::from_le_bytes([
            self.buf[self.pos],
            self.buf[self.pos + 1],
            self.buf[self.pos + 2],
            self.buf[self.pos + 3],
        ]);
        self.pos += 4;
        self.samples_played.fetch_add(1, Ordering::Relaxed);
        Some(sample)
    }
}

impl Source for PcmStreamSource {
    fn current_span_len(&self) -> Option<usize> {
        None
    }

    fn channels(&self) -> ChannelCount {
        NonZeroU16::MIN.saturating_add(CHANNELS.saturating_sub(1))
    }

    fn sample_rate(&self) -> SampleRate {
        NonZeroU32::MIN.saturating_add(SAMPLE_RATE.saturating_sub(1))
    }

    fn total_duration(&self) -> Option<Duration> {
        None
    }
}

fn configure_no_window(_cmd: &mut Command) {
    #[cfg(target_os = "windows")]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        _cmd.creation_flags(CREATE_NO_WINDOW);
    }
}
