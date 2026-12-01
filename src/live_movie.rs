//! Record the HDMI picture and sound from the capture card as a movie (MP4,
//! H.264 video, AAC sound).
//!
//! Encoding is done by an `ffmpeg` program installed on the computer (found
//! on the PATH or in the usual Homebrew / winget places), so the crate needs
//! no video codecs of its own. While recording, frames from a [`LiveStream`]
//! are piped to ffmpeg as raw RGB at a constant frame rate (a missed frame
//! repeats the one before; frames arriving early are skipped), and the sound
//! goes to a WAV file through [`AudioRecorder`]. Stopping finishes the video
//! and muxes the two into the final MP4 (the video is copied, not re-encoded),
//! shifting the sound so that it starts where it was captured relative to the
//! first frame.
//!
//! The card shows up as two devices (a camera and a sound input), so picture
//! and sound are lined up by their capture times. They come from one HDMI
//! signal, so they don't drift apart; [`MovieOptions::av_offset_ms`] corrects
//! a fixed difference in the two inputs' delays.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{bail, Context};

use crate::live::{Frame, LiveStream};
use crate::live_audio::{AudioRecorder, RecordOptions};

/// How to install ffmpeg, for error messages.
pub const INSTALL_HINT: &str = "install ffmpeg (macOS: brew install ffmpeg; Windows: winget install ffmpeg; Linux: apt install ffmpeg) or set M65_FFMPEG to its path";

fn exe_name() -> &'static str {
    if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    }
}

/// Find the ffmpeg program: `explicit`, then `$M65_FFMPEG`, the PATH, and
/// the usual install folders (an app started from the Finder doesn't get
/// the shell's PATH, so Homebrew's folders are checked by name).
pub fn find_ffmpeg(explicit: Option<&Path>) -> anyhow::Result<PathBuf> {
    if let Some(p) = explicit {
        if p.is_file() {
            return Ok(p.to_path_buf());
        }
        bail!("{} not found", p.display());
    }
    if let Some(p) = std::env::var_os("M65_FFMPEG").map(PathBuf::from) {
        if p.is_file() {
            return Ok(p);
        }
    }
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
    if cfg!(windows) {
        if let Some(l) = std::env::var_os("LOCALAPPDATA") {
            dirs.push(PathBuf::from(l).join("Microsoft").join("WinGet").join("Links"));
        }
        dirs.push(PathBuf::from(r"C:\ffmpeg\bin"));
    } else {
        for d in ["/opt/homebrew/bin", "/usr/local/bin", "/opt/local/bin", "/usr/bin", "/snap/bin"] {
            dirs.push(PathBuf::from(d));
        }
    }
    dirs.into_iter().map(|d| d.join(exe_name())).find(|p| p.is_file()).ok_or_else(|| anyhow::anyhow!("ffmpeg not found: {INSTALL_HINT}"))
}

fn command(ffmpeg: &Path) -> Command {
    #[allow(unused_mut)]
    let mut c = Command::new(ffmpeg);
    #[cfg(windows)]
    {
        // No console window flashing up from the GUI.
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000);
    }
    c
}

/// A video encoder ffmpeg offers, best first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Encoder {
    /// x264: best quality for sharp pixel graphics, and fast.
    X264,
    /// Apple's hardware H.264 encoder.
    VideoToolbox,
    /// Windows Media Foundation H.264.
    MediaFoundation,
    /// MPEG-4 part 2, built into every ffmpeg (larger files).
    Mpeg4,
}

impl Encoder {
    fn ffmpeg_name(self) -> &'static str {
        match self {
            Encoder::X264 => "libx264",
            Encoder::VideoToolbox => "h264_videotoolbox",
            Encoder::MediaFoundation => "h264_mf",
            Encoder::Mpeg4 => "mpeg4",
        }
    }

    /// The best one in `ffmpeg -encoders` output.
    pub fn pick(encoders_list: &str) -> Option<Encoder> {
        let has = |n: &str| encoders_list.lines().any(|l| l.split_whitespace().nth(1) == Some(n));
        [Encoder::X264, Encoder::VideoToolbox, Encoder::MediaFoundation, Encoder::Mpeg4].into_iter().find(|e| has(e.ffmpeg_name()))
    }

    fn detect(ffmpeg: &Path) -> anyhow::Result<Encoder> {
        let out = command(ffmpeg).args(["-hide_banner", "-encoders"]).stdin(Stdio::null()).output().with_context(|| format!("running {}", ffmpeg.display()))?;
        Encoder::pick(&String::from_utf8_lossy(&out.stdout)).ok_or_else(|| anyhow::anyhow!("{} offers no H.264 or MPEG-4 encoder", ffmpeg.display()))
    }

    /// Encoder arguments and the pixel format it wants.
    fn args(self) -> (&'static [&'static str], &'static str) {
        match self {
            Encoder::X264 => (&["-c:v", "libx264", "-preset", "veryfast", "-crf", "16"], "yuv420p"),
            Encoder::VideoToolbox => (&["-c:v", "h264_videotoolbox", "-b:v", "20M"], "yuv420p"),
            Encoder::MediaFoundation => (&["-c:v", "h264_mf", "-b:v", "20M"], "nv12"),
            Encoder::Mpeg4 => (&["-c:v", "mpeg4", "-q:v", "2"], "yuv420p"),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Encoder::X264 => "H.264 (x264)",
            Encoder::VideoToolbox => "H.264 (VideoToolbox)",
            Encoder::MediaFoundation => "H.264 (Media Foundation)",
            Encoder::Mpeg4 => "MPEG-4",
        }
    }
}

/// What to record.
#[derive(Clone, Debug)]
pub struct MovieOptions {
    /// ffmpeg to use (default: [`find_ffmpeg`]).
    pub ffmpeg: Option<PathBuf>,
    /// Record the sound too.
    pub sound: bool,
    /// Part of the sound input's name ("" = first capture card).
    pub sound_hint: String,
    /// Movie frame rate (default: the rate the video input was opened at).
    pub fps: Option<f64>,
    /// Move the sound this many milliseconds later (negative = earlier).
    pub av_offset_ms: f64,
    /// Stop after this long.
    pub max_seconds: Option<f64>,
    /// Scale the picture to this width:height ratio (e.g. 4/3 for a MEGA65
    /// set to 4:3 that the card stretches to widescreen); `None` keeps the
    /// card's picture as it is.
    pub aspect: Option<f64>,
}

impl Default for MovieOptions {
    fn default() -> Self {
        Self { ffmpeg: None, sound: true, sound_hint: String::new(), fps: None, av_offset_ms: 0.0, max_seconds: None, aspect: None }
    }
}

/// Result of a finished movie.
#[derive(Clone, Debug)]
pub struct MovieSummary {
    pub path: PathBuf,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    /// Frames in the movie.
    pub frames: u64,
    /// Frames repeated because the card's frame didn't arrive in time.
    pub repeated: u64,
    /// Sound input used (`None` = no sound in the movie).
    pub sound: Option<String>,
    /// Why there is no sound, if it was wanted.
    pub sound_problem: Option<String>,
    /// Loudest sample (0..1).
    pub peak: f32,
    /// Sound start relative to the first frame (seconds, after the offset).
    pub sound_shift: f64,
    pub bytes: u64,
    pub encoder: Encoder,
}

impl MovieSummary {
    pub fn seconds(&self) -> f64 {
        self.frames as f64 / self.fps
    }
}

#[derive(Default)]
struct Status {
    frames: AtomicU64,
    repeated: AtomicU64,
    done: AtomicBool,
    error: Mutex<Option<String>>,
    size: Mutex<(u32, u32)>,
    /// Capture time of the first frame in the movie.
    t0: Mutex<Option<Instant>>,
}

/// A movie being recorded. Call [`MovieRecorder::stop`] to finish it
/// (dropping it does the same, but can't report problems).
pub struct MovieRecorder {
    pub path: PathBuf,
    pub encoder: Encoder,
    pub fps: f64,
    /// The sound input (not `Send` on every system, so kept apart from `core`).
    audio: Option<AudioRecorder>,
    core: Option<MovieFinisher>,
}

/// A stopped recording still to be put together into the movie file (see
/// [`MovieRecorder::stop_capture`]); can be finished on another thread.
pub struct MovieFinisher {
    path: PathBuf,
    encoder: Encoder,
    fps: f64,
    video_tmp: PathBuf,
    sound_tmp: PathBuf,
    log: PathBuf,
    ffmpeg: PathBuf,
    av_offset: f64,
    aspect: Option<f64>,
    sound_problem: Option<String>,
    stop: Arc<AtomicBool>,
    status: Arc<Status>,
    worker: Option<JoinHandle<()>>,
    sound: Option<anyhow::Result<crate::live_audio::RecordSummary>>,
    audio_start: Option<Instant>,
}

/// `dir/.name.suffix`: work files next to the movie, on the same disk.
fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "movie".into());
    path.with_file_name(format!(".{name}.{suffix}"))
}

impl MovieRecorder {
    /// Start recording `stream` (which must be running) to `path` (an .mp4).
    pub fn start(stream: &LiveStream, path: impl Into<PathBuf>, opts: &MovieOptions) -> anyhow::Result<Self> {
        let path = path.into();
        let ffmpeg = find_ffmpeg(opts.ffmpeg.as_deref())?;
        let encoder = Encoder::detect(&ffmpeg)?;
        let fps = opts.fps.filter(|f| *f > 0.0).unwrap_or_else(|| match stream.frame_rate() {
            0 => 60.0,
            r => r as f64,
        });
        let (video_tmp, sound_tmp, log) = (sibling(&path, "video.mkv"), sibling(&path, "sound.wav"), sibling(&path, "ffmpeg.log"));
        // Sound first, so it is already running when the first frame is taken.
        let (audio, sound_problem) = if opts.sound {
            let hint = if opts.sound_hint.is_empty() { stream.device.name.clone() } else { opts.sound_hint.clone() };
            match AudioRecorder::start(&sound_tmp, &RecordOptions { hint, ..Default::default() }) {
                Ok(a) => (Some(a), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        } else {
            (None, None)
        };
        let rx = stream.subscribe(30);
        let stop = Arc::new(AtomicBool::new(false));
        let status = Arc::new(Status::default());
        let max_frames = opts.max_seconds.map(|s| (s * fps).round().max(1.0) as u64);
        let job = Job { rx, stop: stop.clone(), status: status.clone(), ffmpeg: ffmpeg.clone(), encoder, fps, out: video_tmp.clone(), log: log.clone(), max_frames, aspect: opts.aspect };
        let worker = std::thread::Builder::new().name("movie-writer".into()).spawn(move || {
            let st = job.status.clone();
            if let Err(e) = job.run() {
                st.error.lock().unwrap().get_or_insert(format!("{e:#}"));
            }
            st.done.store(true, Ordering::Relaxed);
        })?;
        let core = MovieFinisher {
            path: path.clone(),
            encoder,
            fps,
            video_tmp,
            sound_tmp,
            log,
            ffmpeg,
            av_offset: opts.av_offset_ms / 1000.0,
            aspect: opts.aspect,
            sound_problem,
            stop,
            status,
            worker: Some(worker),
            sound: None,
            audio_start: None,
        };
        Ok(Self { path, encoder, fps, audio, core: Some(core) })
    }

    fn core(&self) -> &MovieFinisher {
        self.core.as_ref().expect("recording")
    }

    /// Seconds of movie so far.
    pub fn seconds(&self) -> f64 {
        self.core().status.frames.load(Ordering::Relaxed) as f64 / self.fps
    }

    pub fn frames(&self) -> u64 {
        self.core().status.frames.load(Ordering::Relaxed)
    }

    /// Frames repeated so far because the card's frame came late or was missed.
    pub fn repeated(&self) -> u64 {
        self.core().status.repeated.load(Ordering::Relaxed)
    }

    /// Bytes written so far (video plus sound work files).
    pub fn bytes(&self) -> u64 {
        [&self.core().video_tmp, &self.core().sound_tmp].iter().filter_map(|p| std::fs::metadata(p).ok()).map(|m| m.len()).sum()
    }

    /// Recording has the sound too.
    pub fn has_sound(&self) -> bool {
        self.audio.is_some()
    }

    /// Why the sound isn't being recorded (when it was wanted).
    pub fn sound_problem(&self) -> Option<&str> {
        self.core().sound_problem.as_deref()
    }

    /// The writer has stopped by itself (time limit, the stream ended, or an error).
    pub fn finished(&self) -> bool {
        self.core().status.done.load(Ordering::Relaxed)
    }

    pub fn error(&self) -> Option<String> {
        self.core().status.error.lock().unwrap().clone().or_else(|| self.audio.as_ref().and_then(|a| a.error()))
    }

    /// Stop, finish the video and put picture and sound together into the
    /// movie file. Takes a moment (the video is copied, not re-encoded).
    pub fn stop(self) -> anyhow::Result<MovieSummary> {
        self.stop_capture().finish()
    }

    /// Stop taking picture and sound (quick); [`MovieFinisher::finish`]
    /// then makes the movie file and can run on another thread.
    pub fn stop_capture(mut self) -> MovieFinisher {
        self.take_finisher()
    }

    fn take_finisher(&mut self) -> MovieFinisher {
        let mut f = self.core.take().expect("recording");
        f.stop.store(true, Ordering::Relaxed);
        if let Some(a) = self.audio.take() {
            f.audio_start = a.started_at();
            f.sound = Some(a.stop());
        }
        f
    }
}

impl Drop for MovieRecorder {
    fn drop(&mut self) {
        if self.core.is_some() {
            let _ = self.take_finisher().finish();
        }
    }
}

impl MovieFinisher {
    /// Finish the video and put picture and sound together into the movie
    /// file. Takes a moment (the video is copied, not re-encoded).
    pub fn finish(mut self) -> anyhow::Result<MovieSummary> {
        if let Some(w) = self.worker.take() {
            w.join().map_err(|_| anyhow::anyhow!("movie writer panicked"))?;
        }
        let result = self.mux();
        if result.is_ok() {
            let _ = std::fs::remove_file(&self.log);
        }
        let _ = std::fs::remove_file(&self.video_tmp);
        let _ = std::fs::remove_file(&self.sound_tmp);
        result
    }

    fn mux(&mut self) -> anyhow::Result<MovieSummary> {
        let (sound, audio_start) = (self.sound.take(), self.audio_start);
        if let Some(e) = self.status.error.lock().unwrap().clone() {
            bail!("{e}");
        }
        let frames = self.status.frames.load(Ordering::Relaxed);
        if frames == 0 {
            bail!("no picture arrived from the capture card");
        }
        let (w, h) = *self.status.size.lock().unwrap();
        let (width, height) = (out_width(w, h, self.aspect), h & !1);
        let t0 = self.status.t0.lock().unwrap().expect("first frame time");
        let mut sound_problem = self.sound_problem.clone();
        let sound = match sound {
            Some(Ok(s)) if s.frames > 0 => Some(s),
            Some(Ok(_)) => {
                sound_problem = Some("no sound arrived from the capture card".into());
                None
            }
            Some(Err(e)) => {
                sound_problem = Some(format!("{e:#}"));
                None
            }
            None => None,
        };
        let seconds = frames as f64 / self.fps;
        let shift = match audio_start {
            Some(a) if a >= t0 => (a - t0).as_secs_f64(),
            Some(a) => -(t0 - a).as_secs_f64(),
            None => 0.0,
        } + self.av_offset;
        let mut c = command(&self.ffmpeg);
        c.args(["-hide_banner", "-loglevel", "error", "-y", "-i"]).arg(&self.video_tmp);
        if sound.is_some() {
            if shift >= 0.0 {
                c.args(["-itsoffset", &format!("{shift:.4}")]);
            } else {
                c.args(["-ss", &format!("{:.4}", -shift)]);
            }
            c.arg("-i").arg(&self.sound_tmp).args(["-map", "0:v", "-map", "1:a", "-c:a", "aac", "-b:a", "192k"]);
        }
        c.args(["-c:v", "copy", "-t", &format!("{seconds:.4}"), "-movflags", "+faststart"]).arg(&self.path);
        let out = c.stdin(Stdio::null()).output().with_context(|| format!("running {}", self.ffmpeg.display()))?;
        if !out.status.success() {
            bail!("ffmpeg could not write {}: {}", self.path.display(), String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(MovieSummary {
            path: self.path.clone(),
            width,
            height,
            fps: self.fps,
            frames,
            repeated: self.status.repeated.load(Ordering::Relaxed),
            sound: sound.as_ref().map(|s| s.device.clone()),
            sound_problem,
            peak: sound.as_ref().map_or(0.0, |s| s.peak),
            sound_shift: shift,
            bytes: std::fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0),
            encoder: self.encoder,
        })
    }
}

/// The writer thread's work: frames in, constant-rate raw video out to ffmpeg.
struct Job {
    rx: mpsc::Receiver<Frame>,
    stop: Arc<AtomicBool>,
    status: Arc<Status>,
    ffmpeg: PathBuf,
    encoder: Encoder,
    fps: f64,
    out: PathBuf,
    log: PathBuf,
    max_frames: Option<u64>,
    aspect: Option<f64>,
}

impl Job {
    fn spawn(&self, w: u32, h: u32) -> anyhow::Result<Child> {
        let (enc, pix) = self.encoder.args();
        let log = std::fs::File::create(&self.log).with_context(|| format!("creating {}", self.log.display()))?;
        command(&self.ffmpeg)
            .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "rawvideo", "-pix_fmt", "rgb24", "-s", &format!("{w}x{h}"), "-r", &format!("{}", self.fps), "-i", "-"])
            // Even size for 4:2:0, and say which colour matrix the YUV uses so
            // players don't guess (HD-sized pictures are taken as BT.709).
            .args(["-vf", &format!("scale={}:{}:flags=lanczos:out_color_matrix=bt709:out_range=tv,format={pix}", out_width(w, h, self.aspect), h & !1)])
            .args(["-colorspace", "bt709", "-color_primaries", "bt709", "-color_trc", "bt709", "-color_range", "tv"])
            .args(enc)
            .arg(&self.out)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .with_context(|| format!("starting {}", self.ffmpeg.display()))
    }

    fn log_tail(&self) -> String {
        let s = std::fs::read_to_string(&self.log).unwrap_or_default();
        s.lines().rev().take(3).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join(" / ")
    }

    fn run(self) -> anyhow::Result<()> {
        let mut child: Option<Child> = None;
        let mut pacer: Option<Pacer> = None;
        let mut last: Option<Frame> = None;
        let mut write_err = None;
        while !self.stop.load(Ordering::Relaxed) {
            let f = match self.rx.recv_timeout(Duration::from_millis(100)) {
                Ok(f) => f,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break, // the live stream stopped
            };
            if child.is_none() {
                child = Some(self.spawn(f.width, f.height)?);
                *self.status.size.lock().unwrap() = (f.width, f.height);
                *self.status.t0.lock().unwrap() = Some(f.captured);
                pacer = Some(Pacer::new(f.captured, self.fps));
            }
            let (w, h) = *self.status.size.lock().unwrap();
            if f.width != w || f.height != h {
                continue; // the picture changed size: keep the old one
            }
            let p = pacer.as_mut().unwrap();
            let (repeat, write) = p.place(f.captured);
            let stdin = child.as_mut().unwrap().stdin.as_mut().unwrap();
            let mut n = 0u64;
            if let Some(prev) = &last {
                for _ in 0..repeat {
                    if self.max_frames.is_some_and(|m| self.status.frames.load(Ordering::Relaxed) + n >= m) {
                        break;
                    }
                    if let Err(e) = stdin.write_all(&prev.rgb) {
                        write_err = Some(e);
                        break;
                    }
                    n += 1;
                }
                self.status.repeated.fetch_add(n, Ordering::Relaxed);
            }
            if write && write_err.is_none() && !self.max_frames.is_some_and(|m| self.status.frames.load(Ordering::Relaxed) + n >= m) {
                match stdin.write_all(&f.rgb) {
                    Ok(()) => n += 1,
                    Err(e) => write_err = Some(e),
                }
            }
            self.status.frames.fetch_add(n, Ordering::Relaxed);
            if write_err.is_some() {
                break;
            }
            if write {
                last = Some(f);
            }
            if self.max_frames.is_some_and(|m| self.status.frames.load(Ordering::Relaxed) >= m) {
                break;
            }
        }
        let Some(mut child) = child else { return Ok(()) };
        drop(child.stdin.take()); // end of video: ffmpeg finishes the file
        let st = child.wait()?;
        if write_err.is_some() || !st.success() {
            bail!("ffmpeg stopped: {}", self.log_tail());
        }
        Ok(())
    }
}

/// Movie width for a `w`x`h` picture shown at `aspect` (even, for 4:2:0).
fn out_width(w: u32, h: u32, aspect: Option<f64>) -> u32 {
    match aspect {
        Some(a) if a > 0.0 => ((h as f64 * a / 2.0).round() as u32 * 2).max(2),
        _ => w & !1,
    }
}

/// Places frames with capture times on a constant-rate timeline.
struct Pacer {
    t0: Instant,
    fps: f64,
    /// Frames placed so far (slots 0..next are filled).
    next: u64,
}

impl Pacer {
    fn new(t0: Instant, fps: f64) -> Self {
        Self { t0, fps, next: 0 }
    }

    /// For a frame captured at `t`: how many copies of the previous frame
    /// fill the gap before it, and whether it gets a slot (false = it came
    /// two or more slots too soon and is skipped). A frame just one slot
    /// early (timing jitter) takes the next free slot.
    fn place(&mut self, t: Instant) -> (u64, bool) {
        let mut slot = (t.saturating_duration_since(self.t0).as_secs_f64() * self.fps).round() as u64;
        if slot + 1 == self.next {
            slot = self.next;
        }
        if slot < self.next {
            return (0, false);
        }
        let repeat = slot - self.next;
        self.next = slot + 1;
        (repeat, true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_best_encoder() {
        let list = " V....D libx264              libx264 H.264\n V....D h264_videotoolbox    VideoToolbox H.264 Encoder\n V....D mpeg4                MPEG-4 part 2\n";
        assert_eq!(Encoder::pick(list), Some(Encoder::X264));
        assert_eq!(Encoder::pick(" V....D h264_videotoolbox VT\n V....D mpeg4 M\n"), Some(Encoder::VideoToolbox));
        assert_eq!(Encoder::pick(" V....D libx264rgb  x\n V....D mpeg4 M\n"), Some(Encoder::Mpeg4));
        assert_eq!(Encoder::pick(" A....D aac AAC\n"), None);
    }

    #[test]
    fn pacer_fills_gaps_and_skips_doubles() {
        let t0 = Instant::now();
        let ms = |m: u64| t0 + Duration::from_millis(m);
        let mut p = Pacer::new(t0, 50.0); // 20 ms slots
        assert_eq!(p.place(t0), (0, true));
        assert_eq!(p.place(ms(21)), (0, true)); // slot 1
        assert_eq!(p.place(ms(79)), (2, true)); // slot 4: slots 2 and 3 repeat
        assert_eq!(p.place(ms(85)), (0, true)); // slot 4 again: jitter, takes slot 5
        assert_eq!(p.place(ms(81)), (0, false)); // slot 4: two slots early now, skipped
        assert_eq!(p.place(ms(141)), (1, true)); // slot 7: slot 6 repeats
    }

    /// End to end without a capture card: synthetic frames (with a gap) and
    /// a WAV through ffmpeg into an MP4. Skipped when ffmpeg isn't installed.
    #[test]
    fn makes_a_movie_with_ffmpeg() {
        let Ok(ffmpeg) = find_ffmpeg(None) else { return eprintln!("no ffmpeg, skipped") };
        let dir = std::env::temp_dir().join(format!("m65-movie-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.mp4");
        let (video_tmp, sound_tmp, log) = (sibling(&path, "video.mkv"), sibling(&path, "sound.wav"), sibling(&path, "ffmpeg.log"));
        let mut wav = crate::live_audio::WavWriter::create(&sound_tmp, 48000, Default::default()).unwrap();
        wav.write(&vec![[0.25, -0.25]; 48000]).unwrap();
        let wav_frames = wav.finish().unwrap();
        let (tx, rx) = mpsc::sync_channel(100);
        let t0 = Instant::now();
        let (w, h) = (64u32, 48u32);
        for i in (0..50u64).filter(|i| !(20..23).contains(i)) {
            let rgb = vec![(i * 5) as u8; (w * h * 3) as usize];
            tx.send(Frame { width: w, height: h, rgb, seq: i, captured: t0 + Duration::from_millis(i * 20) }).unwrap();
        }
        drop(tx);
        let encoder = Encoder::detect(&ffmpeg).unwrap();
        let (stop, status) = (Arc::new(AtomicBool::new(false)), Arc::new(Status::default()));
        let job = Job { rx, stop: stop.clone(), status: status.clone(), ffmpeg: ffmpeg.clone(), encoder, fps: 50.0, out: video_tmp.clone(), log: log.clone(), max_frames: None, aspect: Some(4.0 / 3.0) };
        let worker = std::thread::spawn(move || job.run().unwrap());
        let sound = crate::live_audio::RecordSummary { path: sound_tmp.clone(), device: "test".into(), rate: 48000, frames: wav_frames, peak: 0.25 };
        let f = MovieFinisher {
            path: path.clone(), encoder, fps: 50.0, video_tmp, sound_tmp, log, ffmpeg: ffmpeg.clone(), av_offset: 0.0, aspect: Some(4.0 / 3.0), sound_problem: None, stop, status,
            worker: Some(worker), sound: Some(Ok(sound)), audio_start: Some(t0 + Duration::from_millis(100)),
        };
        let m = f.finish().unwrap();
        assert_eq!((m.frames, m.repeated, m.width, m.height), (50, 3, 64, 48));
        assert_eq!(out_width(1360, 768, Some(4.0 / 3.0)), 1024);
        assert_eq!(out_width(1361, 768, None), 1360);
        assert!((m.sound_shift - 0.1).abs() < 1e-6);
        assert!(m.bytes > 0);
        let names: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        assert_eq!(names, vec!["t.mp4".to_string()], "work files are removed");
        let probe = ffmpeg.with_file_name(if cfg!(windows) { "ffprobe.exe" } else { "ffprobe" });
        if probe.is_file() {
            let out = Command::new(&probe).args(["-v", "error", "-show_entries", "stream=codec_type,duration,start_time", "-of", "csv=p=0"]).arg(&path).output().unwrap();
            let text = String::from_utf8_lossy(&out.stdout).to_string();
            eprintln!("{text}");
            assert!(text.contains("video") && text.contains("audio"), "{text}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn work_files_sit_next_to_the_movie() {
        assert_eq!(sibling(Path::new("/x/y/game.mp4"), "video.mkv"), PathBuf::from("/x/y/.game.mp4.video.mkv"));
    }
}
