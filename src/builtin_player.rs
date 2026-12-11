use anyhow::{anyhow, Context, Result};
use rodio::source::Source;
use rodio::{ChannelCount, DeviceSinkBuilder, Player as AudioPlayer, Sample, SampleRate};
use serde::Deserialize;
use slint::{Rgb8Pixel, SharedPixelBuffer};
use std::io::Read;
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

#[derive(Clone)]
pub struct PlaybackCallbacks {
    pub on_frame: Arc<dyn Fn(SharedPixelBuffer<Rgb8Pixel>) + Send + Sync>,
    pub on_progress: Arc<dyn Fn(f64, f64) + Send + Sync>,
    pub on_state: Arc<dyn Fn(bool, String) + Send + Sync>,
    pub on_ended: Arc<dyn Fn() + Send + Sync>,
}

struct SessionState {
    generation: u64,
    url: String,
    title: String,
    duration_secs: f64,
    width: u32,
    height: u32,
    paused: Arc<AtomicBool>,
    volume: f32,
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
                title: String::new(),
                duration_secs: 0.0,
                width: 960,
                height: 540,
                paused: Arc::new(AtomicBool::new(false)),
                volume: 1.0,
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
        Command::new("ffmpeg")
            .arg("-version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    pub fn open(&self, url: String, title: String, callbacks: PlaybackCallbacks) {
        self.stop();

        let generation = {
            let mut st = self.state.lock().unwrap();
            st.generation += 1;
            st.url = url.clone();
            st.title = title.clone();
            st.base_seek_secs = 0.0;
            st.paused.store(false, Ordering::Relaxed);
            st.generation
        };

        let state_arc = self.state.clone();
        std::thread::spawn(move || {
            (callbacks.on_state)(true, format!("Loading {title}..."));
            let probe = probe_media(&url).unwrap_or(ProbeInfo {
                duration_secs: 0.0,
                width: 960,
                height: 540,
                has_audio: true,
            });

            {
                let mut st = state_arc.lock().unwrap();
                if st.generation != generation {
                    return;
                }
                st.duration_secs = probe.duration_secs;
                st.width = probe.width;
                st.height = probe.height;
            }

            if let Err(e) = start_streams(state_arc, generation, 0.0, probe.has_audio, &callbacks) {
                (callbacks.on_state)(false, format!("Playback error: {e}"));
            }
        });
    }

    pub fn toggle_pause(&self) -> bool {
        let st = self.state.lock().unwrap();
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
        let mut st = self.state.lock().unwrap();
        st.volume = clamped;
        if let Some(ap) = st.audio_player.as_ref() {
            ap.set_volume(clamped);
        }
    }

    pub fn seek(&self, target_secs: f64, callbacks: PlaybackCallbacks) {
        let (url, duration, generation) = {
            let mut st = self.state.lock().unwrap();
            if st.url.is_empty() {
                return;
            }
            kill_children(&mut st);
            st.generation += 1;
            let clamped = if st.duration_secs > 0.0 {
                target_secs.clamp(0.0, (st.duration_secs - 1.0).max(0.0))
            } else {
                target_secs.max(0.0)
            };
            st.base_seek_secs = clamped;
            st.paused.store(false, Ordering::Relaxed);
            (st.url.clone(), clamped, st.generation)
        };

        let state_arc = self.state.clone();
        std::thread::spawn(move || {
            let has_audio = probe_media(&url).map(|p| p.has_audio).unwrap_or(true);
            if let Err(e) = start_streams(state_arc, generation, duration, has_audio, &callbacks) {
                (callbacks.on_state)(false, format!("Seek error: {e}"));
            }
        });
    }

    pub fn current_position_secs(&self) -> f64 {
        let st = self.state.lock().unwrap();
        let samples = st.audio_samples_played.load(Ordering::Relaxed);
        st.base_seek_secs + (samples as f64 / (SAMPLE_RATE as f64 * CHANNELS as f64))
    }

    pub fn stop(&self) {
        let mut st = self.state.lock().unwrap();
        st.generation += 1;
        kill_children(&mut st);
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

fn start_streams(
    state_arc: Arc<Mutex<SessionState>>,
    generation: u64,
    seek_secs: f64,
    has_audio: bool,
    callbacks: &PlaybackCallbacks,
) -> Result<()> {
    let (url, width, height, duration_secs, volume, paused, samples_counter) = {
        let st = state_arc.lock().unwrap();
        if st.generation != generation {
            return Ok(());
        }
        st.audio_samples_played.store(0, Ordering::Relaxed);
        (
            st.url.clone(),
            st.width,
            st.height,
            st.duration_secs,
            st.volume,
            st.paused.clone(),
            st.audio_samples_played.clone(),
        )
    };

    let seek_arg = format!("{seek_secs:.3}");

    // Spawn audio ffmpeg if stream has audio
    if has_audio {
        let mut acmd = Command::new("ffmpeg");
        configure_no_window(&mut acmd);
        acmd.args([
            "-loglevel",
            "error",
            "-ss",
            &seek_arg,
            "-i",
            &url,
            "-vn",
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
                if let Ok(sink_handle) = DeviceSinkBuilder::open_default_sink() {
                    let player = AudioPlayer::connect_new(&sink_handle.mixer());
                    player.set_volume(volume);
                    let src = PcmStreamSource::new(astdout, samples_counter.clone());
                    player.append(src);

                    let mut st = state_arc.lock().unwrap();
                    if st.generation != generation {
                        let _ = achild.kill();
                        return Ok(());
                    }
                    st.audio_child = Some(achild);
                    st.audio_player = Some(player);
                    st._sink_handle = Some(sink_handle);
                } else {
                    let _ = achild.kill();
                }
            }
        }
    }

    // Spawn video ffmpeg
    let mut vcmd = Command::new("ffmpeg");
    configure_no_window(&mut vcmd);
    let scale_filter = format!("scale={width}:{height}");
    vcmd.args([
        "-loglevel",
        "error",
        "-ss",
        &seek_arg,
        "-i",
        &url,
        "-an",
        "-vf",
        &scale_filter,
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

    let mut vchild = vcmd
        .spawn()
        .context("Failed to spawn ffmpeg. Ensure ffmpeg is installed on PATH.")?;
    let mut vstdout = vchild
        .stdout
        .take()
        .ok_or_else(|| anyhow!("Missing ffmpeg video stdout"))?;

    {
        let mut st = state_arc.lock().unwrap();
        if st.generation != generation {
            let _ = vchild.kill();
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

    loop {
        if state_arc.lock().unwrap().generation != generation {
            break;
        }

        if paused.load(Ordering::Relaxed) {
            let p_start = Instant::now();
            while paused.load(Ordering::Relaxed) {
                if state_arc.lock().unwrap().generation != generation {
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(30));
            }
            paused_accum += p_start.elapsed();
        }

        if vstdout.read_exact(&mut buf).is_err() {
            break;
        }

        let frame_pts = frame_idx as f64 / TARGET_FPS;
        frame_idx += 1;

        let clock_secs = if has_audio {
            let samples = samples_counter.load(Ordering::Relaxed);
            samples as f64 / (SAMPLE_RATE as f64 * CHANNELS as f64)
        } else {
            wall_start
                .elapsed()
                .saturating_sub(paused_accum)
                .as_secs_f64()
        };

        let ahead = frame_pts - clock_secs;
        if ahead > 0.004 && ahead < 2.0 {
            std::thread::sleep(Duration::from_secs_f64(ahead));
        } else if ahead < -0.15 {
            // Drop frame to catch up with audio
            continue;
        }

        let pixel_buf = SharedPixelBuffer::<Rgb8Pixel>::clone_from_slice(&buf, width, height);
        (callbacks.on_frame)(pixel_buf);

        if last_progress.elapsed() >= Duration::from_millis(250) {
            last_progress = Instant::now();
            (callbacks.on_progress)(seek_secs + clock_secs, duration_secs);
        }
    }

    if state_arc.lock().unwrap().generation == generation {
        (callbacks.on_ended)();
    }

    Ok(())
}

struct ProbeInfo {
    duration_secs: f64,
    width: u32,
    height: u32,
    has_audio: bool,
}

#[derive(Deserialize)]
struct FfprobeOut {
    #[serde(default)]
    format: Option<FfprobeFormat>,
    #[serde(default)]
    streams: Vec<FfprobeStream>,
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
    width: Option<u32>,
    #[serde(default)]
    height: Option<u32>,
}

fn probe_media(url: &str) -> Result<ProbeInfo> {
    let mut cmd = Command::new("ffprobe");
    configure_no_window(&mut cmd);
    let out = cmd
        .args([
            "-v",
            "quiet",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
            url,
        ])
        .output()?;

    let parsed: FfprobeOut = serde_json::from_slice(&out.stdout)?;
    let duration_secs = parsed
        .format
        .and_then(|f| f.duration)
        .and_then(|d| d.parse::<f64>().ok())
        .unwrap_or(0.0);

    let mut src_w = 1280u32;
    let mut src_h = 720u32;
    let mut has_audio = false;

    for s in parsed.streams {
        match s.codec_type.as_deref() {
            Some("video") => {
                if let (Some(w), Some(h)) = (s.width, s.height) {
                    if w > 0 && h > 0 {
                        src_w = w;
                        src_h = h;
                    }
                }
            }
            Some("audio") => has_audio = true,
            _ => {}
        }
    }

    // Cap to max 1280x720 keeping aspect ratio and even dimensions
    let scale = (1280.0 / src_w as f64).min(720.0 / src_h as f64).min(1.0);
    let mut w = ((src_w as f64 * scale).round() as u32).max(2);
    let mut h = ((src_h as f64 * scale).round() as u32).max(2);
    if w % 2 != 0 {
        w -= 1;
    }
    if h % 2 != 0 {
        h -= 1;
    }

    Ok(ProbeInfo {
        duration_secs,
        width: w,
        height: h,
        has_audio,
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
        NonZeroU16::new(CHANNELS).unwrap()
    }

    fn sample_rate(&self) -> SampleRate {
        NonZeroU32::new(SAMPLE_RATE).unwrap()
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
