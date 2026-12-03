//! Recording lifecycle: the chosen devices (`Recorder`) and one recording (`Take`).
//!
//! A take opens the capture streams right away (so meters are live) and writes
//! nothing until its clock is started. From then on a writer thread mixes and
//! encodes the audio as it arrives, straight into the final file (with a
//! `.part` suffix until it is finished). So stopping is instant whatever the
//! length, the disk only ever holds the compact recording, and a crash leaves
//! a playable file that `recover` completes on the next start.

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail};
use cpal::{
    Device, FromSample, Sample, SampleFormat, SizedSample, Stream, SupportedStreamConfig,
    traits::{DeviceTrait, StreamTrait},
};

use crate::{
    Meter,
    clock::{Clock, State},
    config::Format,
    dev_name,
    mixer::{Mixer, Track},
    recover::Lock,
    sink::Sink,
};

pub struct Input {
    dev: Device,
    cfg: SupportedStreamConfig,
    pub name: String,
}

impl Input {
    pub fn new(dev: Device, cfg: SupportedStreamConfig) -> Self {
        let name = dev_name(&dev);
        Self { dev, cfg, name }
    }
}

pub struct Recorder {
    pub system: Input,
    pub mic: Option<Input>,
    pub out_dir: PathBuf,
    pub mic_gain: f32,
    pub keep_tracks: bool,
    pub format: Format,
}

/// What the writer thread reports while recording.
#[derive(Default)]
pub struct Status {
    /// Size of the file(s) written so far.
    pub bytes: Arc<AtomicU64>,
    /// Writing failed; the audio up to that point is kept.
    pub error: Mutex<Option<String>>,
    /// A WAV file is about to hit its 4 GB limit: stop and save now.
    pub full: AtomicBool,
    /// The file being written, once recording has started.
    path: Mutex<Option<PathBuf>>,
}

impl Status {
    pub fn error(&self) -> Option<String> {
        self.error.lock().ok().and_then(|e| e.clone())
    }
    pub fn full(&self) -> bool {
        self.full.load(Ordering::Relaxed)
    }
}

pub struct Take {
    pub clock: Arc<Clock>,
    pub system: Arc<Meter>,
    pub mic: Option<Arc<Meter>>,
    pub status: Arc<Status>,
    streams: Vec<Stream>,
    writer: JoinHandle<Written>,
    out_dir: PathBuf,
    format: Format,
}

pub enum Outcome {
    /// Never started: nothing written.
    Discarded,
    /// Thrown away with `Take::discard`: nothing saved.
    Aborted,
    Saved {
        path: PathBuf,
        recorded: Duration,
        /// Separate system / mic tracks (with --keep-tracks).
        extra: Vec<PathBuf>,
        warnings: Vec<String>,
    },
}

/// A take being finished in the background.
pub type Saving = JoinHandle<Result<Outcome>>;

/// Audio captured by one stream.
struct Chunk {
    lane: usize,
    at: Instant,
    data: Vec<f32>,
}

impl Recorder {
    /// Opens the streams for a new take (in the Ready state).
    pub fn new_take(&self) -> Result<Take> {
        let clock = Arc::new(Clock::new(Instant::now()));
        let status = Arc::new(Status::default());
        let (tx, rx) = mpsc::channel::<Chunk>();

        let inputs: Vec<&Input> = std::iter::once(&self.system).chain(&self.mic).collect();
        let meters: Vec<Arc<Meter>> = inputs.iter().map(|_| Arc::default()).collect();
        let mut streams = Vec::new();
        for (lane, (input, meter)) in inputs.iter().zip(&meters).enumerate() {
            let stream = open_stream(input, lane, tx.clone(), meter.clone())
                .with_context(|| format!("cannot open {}", input.name))?;
            streams.push(stream);
        }
        // Only the streams hold senders now: once they are dropped, the writer ends.
        drop(tx);

        let lanes = inputs
            .iter()
            .zip(&meters)
            .enumerate()
            .map(|(i, (input, meter))| LaneInfo {
                name: if i == 0 { "system" } else { "mic" },
                channels: input.cfg.channels() as usize,
                rate: input.cfg.sample_rate(),
                gain: if i == 0 { 1.0 } else { self.mic_gain },
                meter: meter.clone(),
            })
            .collect();
        let writer = Writer {
            clock: clock.clone(),
            status: status.clone(),
            lanes,
            out_dir: self.out_dir.clone(),
            format: self.format,
            keep_tracks: self.keep_tracks,
            mixer: None,
            files: Vec::new(),
            locks: Vec::new(),
            peaks: Vec::new(),
            failed: false,
        };
        let writer = std::thread::Builder::new()
            .name("writer".into())
            .spawn(move || writer.run(rx))?;

        let mut meters = meters.into_iter();
        Ok(Take {
            clock,
            system: meters.next().unwrap_or_default(),
            mic: meters.next(),
            status,
            streams,
            writer,
            out_dir: self.out_dir.clone(),
            format: self.format,
        })
    }
}

impl Take {
    /// Where the recording is (or will be) saved: named after the moment it was
    /// started (or now, if not started yet).
    pub fn output_path(&self) -> PathBuf {
        if let Some(p) = self.status.path.lock().ok().and_then(|p| p.clone()) {
            return p;
        }
        output_path(&self.out_dir, &self.clock, self.format)
    }

    /// Stops capturing now and finishes the file (takes milliseconds: it was
    /// written while recording). `description` (may be empty) is saved as the
    /// recording's metadata.
    pub fn stop(self, description: String) -> Saving {
        self.finish(description, true)
    }

    /// Stops capturing and throws the recording away: nothing is saved.
    pub fn discard(self) -> Saving {
        self.finish(String::new(), false)
    }

    fn finish(self, description: String, save: bool) -> Saving {
        // Freeze the recorded time so all tracks end at the same point.
        if self.clock.state() == State::Recording {
            self.clock.toggle();
        }
        let recorded = self.clock.recorded();
        // Dropping the streams closes the channel, which lets the writer finish.
        drop(self.streams);
        let writer = self.writer;
        std::thread::spawn(move || {
            let w = writer
                .join()
                .map_err(|_| anyhow!("writer thread panicked"))?;
            // Held until the files are renamed or removed, so `recover` in
            // another eavesdrop leaves them alone.
            let _locks = w.locks;
            let Some((path, _)) = w.files.first().cloned() else {
                return match w.error {
                    Some(e) if save => Err(anyhow!(e)),
                    _ => Ok(Outcome::Discarded),
                };
            };
            if !save {
                for (_, part) in &w.files {
                    std::fs::remove_file(part).ok();
                }
                return Ok(Outcome::Aborted);
            }

            let mut warnings = silence_warnings(&w.peaks);
            if let Some(e) = &w.error {
                warnings.push(format!(
                    "⚠ Writing stopped early ({e}); the audio up to that point is saved."
                ));
            }
            for (file, part) in &w.files {
                if w.error.is_some() {
                    // Possibly cut off mid-write: make it consistent first.
                    crate::recover::repair(part).ok();
                }
                std::fs::rename(part, file).with_context(|| {
                    format!("cannot rename {} to {}", part.display(), file.display())
                })?;
            }
            if !description.trim().is_empty()
                && let Err(e) = crate::meta::set_description(&path, &description)
            {
                warnings.push(format!("⚠ Description not saved: {e:#}"));
            }
            Ok(Outcome::Saved {
                path,
                recorded,
                extra: w.files[1..].iter().map(|(f, _)| f.clone()).collect(),
                warnings,
            })
        })
    }
}

// ===========================================================================
// Capture
// ===========================================================================

fn open_stream(
    input: &Input,
    lane: usize,
    tx: mpsc::Sender<Chunk>,
    meter: Arc<Meter>,
) -> Result<Stream> {
    // Report errors through the meter (printing would garble the TUI).
    let err_fn = move |e: cpal::Error| match e.kind() {
        // Not failures: the stream keeps going. Xrun is reported on macOS when
        // the device's processing ran late (computer busy, wake from sleep), and
        // on Windows whenever a buffer is discontinuous, which loopback does each
        // time sound resumes after silence. Gaps are filled by wall-clock time
        // (see `Writer::chunk`), so the tracks stay in sync; nothing to show.
        cpal::ErrorKind::Xrun | cpal::ErrorKind::RealtimeDenied => {}
        _ => {
            if let Ok(mut slot) = meter.error.lock() {
                *slot = Some(e.to_string());
            }
        }
    };
    let (dev, cfg) = (&input.dev, input.cfg.config());
    let stream = match input.cfg.sample_format() {
        SampleFormat::F32 => build::<f32>(dev, cfg, lane, tx, err_fn)?,
        SampleFormat::I16 => build::<i16>(dev, cfg, lane, tx, err_fn)?,
        SampleFormat::I32 => build::<i32>(dev, cfg, lane, tx, err_fn)?,
        SampleFormat::U16 => build::<u16>(dev, cfg, lane, tx, err_fn)?,
        SampleFormat::I8 => build::<i8>(dev, cfg, lane, tx, err_fn)?,
        SampleFormat::U8 => build::<u8>(dev, cfg, lane, tx, err_fn)?,
        SampleFormat::F64 => build::<f64>(dev, cfg, lane, tx, err_fn)?,
        f => bail!("unsupported sample format {f}"),
    };
    stream.play()?;
    Ok(stream)
}

fn build<T>(
    dev: &Device,
    cfg: cpal::StreamConfig,
    lane: usize,
    tx: mpsc::Sender<Chunk>,
    err_fn: impl FnMut(cpal::Error) + Send + 'static,
) -> Result<Stream>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    Ok(dev.build_input_stream::<T, _, _>(
        cfg,
        move |data: &[T], _| {
            let data = data.iter().map(|&s| f32::from_sample(s)).collect();
            let _ = tx.send(Chunk {
                lane,
                at: Instant::now(),
                data,
            });
        },
        err_fn,
        None,
    )?)
}

// ===========================================================================
// Writer thread
// ===========================================================================

/// How often the writer looks at the clock when no audio arrives.
const TICK: Duration = Duration::from_millis(100);
/// How often written audio is handed to the OS (what a crash can lose at most).
const FLUSH_EVERY: Duration = Duration::from_secs(2);
/// How often the files are synced to disk (what a power loss can lose at most).
const SYNC_EVERY: Duration = Duration::from_secs(30);
/// A track may lag the clock this much before its gap is filled with silence.
const TOLERANCE: f64 = 0.2;
/// A track that delivers nothing (e.g. Windows loopback while nothing plays)
/// is filled with silence up to this far behind the clock, so the other track
/// doesn't wait for it, while audio that is merely late still fits in.
const STALL_LAG: f64 = 1.0;

struct LaneInfo {
    name: &'static str,
    channels: usize,
    rate: u32,
    gain: f32,
    meter: Arc<Meter>,
}

struct Writer {
    clock: Arc<Clock>,
    status: Arc<Status>,
    lanes: Vec<LaneInfo>,
    out_dir: PathBuf,
    format: Format,
    keep_tracks: bool,
    /// Created when recording starts.
    mixer: Option<Mixer>,
    /// (final path, path while being written); the mixed recording first.
    files: Vec<(PathBuf, PathBuf)>,
    /// Marks the files as being written.
    locks: Vec<Lock>,
    /// Loudest sample per track, to warn about silent tracks.
    peaks: Vec<f32>,
    failed: bool,
}

/// What the writer thread left behind.
struct Written {
    files: Vec<(PathBuf, PathBuf)>,
    locks: Vec<Lock>,
    peaks: Vec<f32>,
    error: Option<String>,
}

impl Writer {
    fn run(mut self, rx: mpsc::Receiver<Chunk>) -> Written {
        self.peaks = vec![0.0; self.lanes.len()];
        let mut last_tick = Instant::now();
        let mut last_flush = Instant::now();
        let mut last_sync = Instant::now();
        loop {
            match rx.recv_timeout(TICK) {
                Ok(chunk) => {
                    let r = self.chunk(chunk);
                    self.check(r);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
            if last_tick.elapsed() < TICK {
                continue;
            }
            last_tick = Instant::now();
            let r = self.ensure_started().and_then(|()| self.fill_stalled());
            self.check(r);
            if let Some(m) = &mut self.mixer {
                if m.nearly_full() {
                    self.status.full.store(true, Ordering::Relaxed);
                }
                if last_flush.elapsed() >= FLUSH_EVERY {
                    last_flush = Instant::now();
                    let r = m.flush();
                    self.check(r);
                }
            }
            if let Some(m) = &mut self.mixer
                && last_sync.elapsed() >= SYNC_EVERY
            {
                last_sync = Instant::now();
                let r = m.sync();
                self.check(r);
            }
        }
        // Started but no audio arrived at all (e.g. nothing played): still save it.
        let r = self.ensure_started();
        self.check(r);
        // Pad tracks that went quiet at the end, so all are as long as the recording.
        if let Some(mut m) = self.mixer.take() {
            let recorded = self.clock.recorded().as_secs_f64();
            let r = (0..self.lanes.len()).try_for_each(|i| {
                let expected = (recorded * self.lanes[i].rate as f64) as u64;
                let have = m.received(i);
                let tol = (TOLERANCE * self.lanes[i].rate as f64) as u64;
                if expected > have + tol {
                    m.silence(i, expected - have)?;
                }
                Ok(())
            });
            let r = r.and_then(|()| m.finish());
            self.check(r);
        }
        Written {
            files: self.files,
            locks: self.locks,
            peaks: self.peaks,
            error: self.status.error(),
        }
    }

    /// A write failed (e.g. disk full): stop writing, keep what is there.
    fn check(&mut self, r: Result<()>) {
        if let Err(e) = r {
            self.failed = true;
            if let Some(m) = self.mixer.take() {
                m.finish().ok();
            }
            if let Ok(mut slot) = self.status.error.lock() {
                slot.get_or_insert(format!("{e:#}"));
            }
        }
    }

    fn chunk(&mut self, Chunk { lane, at, data }: Chunk) -> Result<()> {
        let info = &self.lanes[lane];
        // Meters stay live even when not recording (ready / paused).
        let peak = data.iter().fold(0f32, |a, s| a.max(s.abs()));
        info.meter.record_peak(peak);
        // Position in the recording; None = captured before start or while paused.
        let Some(pos) = self.clock.position(at) else {
            return Ok(());
        };
        self.ensure_started()?;
        let info = &self.lanes[lane];
        let Some(m) = &mut self.mixer else {
            return Ok(());
        };
        // Insert silence for gaps, so the track stays aligned with wall-clock
        // time (loopback delivers nothing while silent on some platforms).
        let rate = info.rate as f64;
        let frames = (data.len() / info.channels.max(1)) as u64;
        let expected_start = ((pos.as_secs_f64() * rate) as u64).saturating_sub(frames);
        let have = m.received(lane);
        if expected_start > have + (TOLERANCE * rate) as u64 {
            m.silence(lane, expected_start - have)?;
        }
        if info.meter.muted.load(Ordering::Relaxed) {
            m.silence(lane, frames)
        } else {
            self.peaks[lane] = self.peaks[lane].max(peak);
            m.push(lane, &data)
        }
    }

    /// Fills tracks that have delivered nothing for a while with silence, so
    /// the mix keeps flowing (and memory stays flat).
    fn fill_stalled(&mut self) -> Result<()> {
        let Some(m) = &mut self.mixer else {
            return Ok(());
        };
        if self.clock.state() != State::Recording {
            return Ok(());
        }
        let now = self.clock.recorded().as_secs_f64();
        for (i, info) in self.lanes.iter().enumerate() {
            let rate = info.rate as f64;
            let due = ((now - STALL_LAG).max(0.0) * rate) as u64;
            let have = m.received(i);
            if due > have + (TOLERANCE * rate) as u64 {
                m.silence(i, due - have)?;
            }
        }
        Ok(())
    }

    /// Creates the files once recording has started (only once, even after an error).
    fn ensure_started(&mut self) -> Result<()> {
        if self.mixer.is_some() || self.failed || !self.clock.started() {
            return Ok(());
        }
        self.start()
    }

    fn start(&mut self) -> Result<()> {
        let path = unique(output_path(&self.out_dir, &self.clock, self.format));
        let ext = self.format.extension();
        let stem = path
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let out_rate = Sink::rate(self.format, self.lanes[0].rate);
        let bytes = self.status.bytes.clone();
        let mut files = vec![(path.clone(), part(&path))];
        // Locked before the file exists: `recover` must never see it unlocked.
        self.locks.push(Lock::acquire(&part(&path))?);
        let mut tracks = Vec::new();
        for info in &self.lanes {
            let keep = if self.keep_tracks {
                let file = self.out_dir.join(format!("{stem}_{}.{ext}", info.name));
                let tmp = part(&file);
                self.locks.push(Lock::acquire(&tmp)?);
                let sink = Sink::create(&tmp, self.format, out_rate, bytes.clone())?;
                files.push((file, tmp));
                Some(sink)
            } else {
                None
            };
            tracks.push(Track {
                channels: info.channels,
                rate: info.rate,
                gain: info.gain,
                keep,
            });
        }
        let out = Sink::create(&part(&path), self.format, out_rate, bytes)?;
        self.mixer = Some(Mixer::new(out, out_rate, tracks));
        self.files = files;
        if let Ok(mut p) = self.status.path.lock() {
            *p = Some(path);
        }
        Ok(())
    }
}

/// `eavesdrop_<start time>.<ext>` in `out_dir`.
fn output_path(out_dir: &Path, clock: &Clock, format: Format) -> PathBuf {
    let at = match clock.started_at() {
        Some(t) => {
            chrono::Local::now() - chrono::Duration::from_std(t.elapsed()).unwrap_or_default()
        }
        None => chrono::Local::now(),
    };
    out_dir.join(format!(
        "eavesdrop_{}.{}",
        at.format("%Y-%m-%d_%H-%M-%S"),
        format.extension()
    ))
}

/// Suffix of a recording that is still being written.
pub const PART: &str = "part";

/// `path` + `.part`: where a file is written until it is complete.
pub fn part(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".");
    s.push(PART);
    PathBuf::from(s)
}

fn silence_warnings(peaks: &[f32]) -> Vec<String> {
    let mut w = Vec::new();
    if peaks.first().is_some_and(|&p| p < 0.001) {
        w.push(format!(
            "⚠ System audio track is (almost) silent. {}",
            if cfg!(target_os = "macos") {
                "On macOS, allow your terminal app under System Settings › Privacy & Security › \
                 Screen & System Audio Recording (\"System Audio Recording Only\")."
            } else {
                "Check that the sound plays through the captured output device (see --list / --system)."
            }
        ));
    }
    if peaks.get(1).is_some_and(|&p| p < 0.001) {
        w.push("⚠ Microphone track is silent — check microphone permission / device.".into());
    }
    w
}

/// `path`, or `path` with `_2`, `_3`, … appended if it (or its `.part`) exists.
pub fn unique(path: PathBuf) -> PathBuf {
    let taken = |p: &Path| p.exists() || part(p).exists();
    if !taken(&path) {
        return path;
    }
    let stem = path
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let ext = path
        .extension()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let dir = path.parent().map(Path::to_path_buf).unwrap_or_default();
    (2..)
        .map(|n| dir.join(format!("{stem}_{n}.{ext}")))
        .find(|p| !taken(p))
        .unwrap_or(path)
}
