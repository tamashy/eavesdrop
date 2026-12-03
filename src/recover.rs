//! Rescues recordings that were interrupted (crash, killed process, closed
//! terminal, power loss), so no recording is ever silently lost:
//!
//!  * `<name>.opus.part` / `<name>.wav.part`: a recording that was being
//!    written. It is made consistent (cut-off end dropped, WAV header fixed)
//!    and renamed to `<name>.opus` / `<name>.wav`. Instant.
//!  * `.tmp-*` folders from versions before 0.4, which recorded raw tracks and
//!    converted them after stopping. They are mixed into a recording now
//!    (in the background: they can be gigabytes).

use std::{
    fs::{File, OpenOptions},
    io::{BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result, anyhow, bail};

use crate::{
    config::Format,
    mixer::{Mixer, Track},
    opus,
    record::{Outcome, PART, Saving, part, unique},
    sink::Sink,
};

/// Marks a `.part` file as being written: an OS lock on a hidden file next to
/// it, held by the recording eavesdrop. The OS releases it if that process
/// dies, which is how `recover` tells a crashed recording from a running one.
pub struct Lock {
    path: PathBuf,
    file: Option<File>,
}

impl Lock {
    fn path(part: &Path) -> PathBuf {
        let name = part.file_name().unwrap_or_default().to_string_lossy();
        part.with_file_name(format!(".{name}.lock"))
    }

    /// Fails if another process holds it.
    pub fn acquire(part: &Path) -> Result<Self> {
        let path = Self::path(part);
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .with_context(|| format!("cannot create {}", path.display()))?;
        match file.try_lock() {
            Ok(()) => Ok(Self {
                path,
                file: Some(file),
            }),
            Err(std::fs::TryLockError::WouldBlock) => bail!("{} is in use", part.display()),
            Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
        }
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        drop(self.file.take()); // unlocks
        std::fs::remove_file(&self.path).ok();
    }
}

/// Old-version folders changed more recently than this may still be in use by
/// a running old eavesdrop; they are left alone.
const BUSY: Duration = Duration::from_secs(60);

fn busy(path: &Path) -> bool {
    let recent = |p: &Path| {
        std::fs::metadata(p)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| SystemTime::now().duration_since(t).ok())
            .is_some_and(|age| age < BUSY)
    };
    if path.is_dir() {
        std::fs::read_dir(path)
            .map(|d| d.filter_map(|e| e.ok()).any(|e| recent(&e.path())))
            .unwrap_or(false)
    } else {
        recent(path)
    }
}

/// Completes the `.part` recordings in `dir`. Returns one message per file.
pub fn finish_interrupted(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut msgs = Vec::new();
    for e in entries.filter_map(|e| e.ok()) {
        let tmp = e.path();
        if tmp.extension().and_then(|x| x.to_str()) != Some(PART) {
            continue;
        }
        // Still being recorded by a running eavesdrop?
        let Ok(_lock) = Lock::acquire(&tmp) else {
            continue;
        };
        let file = tmp.with_extension("");
        let is_rec = file
            .extension()
            .and_then(|x| x.to_str())
            .is_some_and(|x| x == "opus" || x == "wav");
        if !is_rec {
            continue;
        }
        let name = file
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        match repair(&tmp) {
            Ok(d) if d.is_zero() => {
                std::fs::remove_file(&tmp).ok();
            }
            Ok(d) => {
                // Its own `.part` is still there: only a finished file blocks the name.
                let file = if file.exists() { unique(file) } else { file };
                match std::fs::rename(&tmp, &file) {
                    Ok(()) => msgs.push(format!(
                        "✓ Recovered {} ({}): it was interrupted before it was saved",
                        file.file_name().unwrap_or_default().to_string_lossy(),
                        crate::ui::fmt_duration(d)
                    )),
                    Err(e) => msgs.push(format!("✗ Cannot recover {name}: {e}")),
                }
            }
            Err(e) => msgs.push(format!(
                "✗ Cannot recover {}: {e:#}",
                tmp.file_name().unwrap_or_default().to_string_lossy()
            )),
        }
    }
    msgs
}

/// Makes a recording that was cut off while being written consistent.
/// Returns its audio length.
pub fn repair(path: &Path) -> Result<Duration> {
    let is_opus = path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.ends_with(".opus") || n.ends_with(&format!(".opus.{PART}")));
    if is_opus {
        opus::repair(path)
    } else {
        repair_wav(path)
    }
}

/// Old-version work folders (`.tmp-*`) in `dir`.
pub fn legacy_dirs(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.is_dir()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with(".tmp-"))
                && !busy(p)
        })
        .collect();
    // Folders without any audio (recording never got going) are just removed.
    dirs.retain(|d| {
        if has_audio(d) {
            return true;
        }
        std::fs::remove_dir_all(d).ok();
        false
    });
    dirs.sort();
    dirs
}

/// True unless every file in `dir` is a WAV file without audio. (Unreadable
/// files count as audio: better to try and report than to delete.)
fn has_audio(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return true;
    };
    entries.filter_map(|e| e.ok()).any(|e| {
        let p = e.path();
        let wav = p.extension().is_some_and(|x| x.eq_ignore_ascii_case("wav"));
        !wav || !matches!(RawWav::open(&p), Ok(None))
    })
}

/// Mixes the raw tracks an old version left in `work_dir` into a recording in
/// `out_dir`, in the background. The folder is removed once that worked (or if
/// it holds no audio at all); otherwise it is kept.
pub fn convert_legacy(
    work_dir: PathBuf,
    out_dir: PathBuf,
    format: Format,
    mic_gain: f32,
) -> Saving {
    std::thread::spawn(move || {
        convert(&work_dir, &out_dir, format, mic_gain)
            .with_context(|| format!("cannot recover {}", work_dir.display()))
    })
}

fn convert(work_dir: &Path, out_dir: &Path, format: Format, mic_gain: f32) -> Result<Outcome> {
    // system.wav + mic.wav (raw tracks); very old versions: call.wav.
    let mut names: Vec<PathBuf> = std::fs::read_dir(work_dir)?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("wav")))
        .collect();
    names.sort_by_key(|p| match p.file_name().and_then(|n| n.to_str()) {
        Some("system.wav") => 0,
        Some("mic.wav") => 1,
        _ => 2,
    });
    let mut tracks = Vec::new();
    for p in &names {
        if let Some(r) = RawWav::open(p)? {
            let gain = if p.ends_with("mic.wav") {
                mic_gain
            } else {
                1.0
            };
            tracks.push((r, gain));
        }
    }
    if tracks.is_empty() {
        std::fs::remove_dir_all(work_dir).ok();
        return Ok(Outcome::Discarded);
    }

    // `.tmp-<YYYY-mm-dd_HH-MM-SS>-<pid>-<n>`: name it after when it was recorded.
    let dir_name = work_dir.file_name().unwrap_or_default().to_string_lossy();
    let stamp = dir_name
        .strip_prefix(".tmp-")
        .and_then(|s| s.get(..19))
        .map(str::to_owned)
        .unwrap_or_else(|| chrono::Local::now().format("%Y-%m-%d_%H-%M-%S").to_string());
    let path = unique(out_dir.join(format!("eavesdrop_{stamp}.{}", format.extension())));
    let tmp = part(&path);

    let out_rate = Sink::rate(format, tracks[0].0.rate);
    let sink = Sink::create(&tmp, format, out_rate, Arc::default())?;
    let mut mixer = Mixer::new(
        sink,
        out_rate,
        tracks
            .iter()
            .map(|(r, gain)| Track {
                channels: r.channels,
                rate: r.rate,
                gain: *gain,
                keep: None,
            })
            .collect(),
    );
    let longest = tracks
        .iter()
        .map(|(r, _)| r.frames as f64 / r.rate as f64)
        .fold(0.0, f64::max);
    let result = (|| -> Result<()> {
        let mut buf = Vec::new();
        let mut open: Vec<bool> = vec![true; tracks.len()];
        while open.iter().any(|&o| o) {
            for (i, (r, _)) in tracks.iter_mut().enumerate() {
                if !open[i] {
                    continue;
                }
                // About 1 s per track per round keeps them in step.
                if r.read(r.rate as usize, &mut buf)? == 0 {
                    open[i] = false;
                    mixer.end(i)?;
                } else {
                    mixer.push(i, &buf)?;
                }
            }
        }
        mixer.finish()?;
        std::fs::rename(&tmp, &path)?;
        Ok(())
    })();
    if let Err(e) = result {
        std::fs::remove_file(&tmp).ok();
        return Err(e.context(format!("raw tracks kept in {}", work_dir.display())));
    }
    std::fs::remove_dir_all(work_dir).ok();
    Ok(Outcome::Saved {
        path,
        recorded: Duration::from_secs_f64(longest),
        extra: Vec::new(),
        warnings: vec!["ℹ Recovered a recording an older version could not finish.".into()],
    })
}

// ---------------------------------------------------------------------------
// WAV files that may have a broken header
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum SampleKind {
    F32,
    I16,
    I24,
    I32,
}

impl SampleKind {
    fn bytes(self) -> usize {
        match self {
            SampleKind::I16 => 2,
            SampleKind::I24 => 3,
            SampleKind::F32 | SampleKind::I32 => 4,
        }
    }
}

struct WavLayout {
    channels: usize,
    rate: u32,
    kind: SampleKind,
    /// Offset of the audio data.
    data: u64,
}

impl WavLayout {
    fn block(&self) -> u64 {
        (self.channels * self.kind.bytes()) as u64
    }
}

/// Reads the format and where the audio starts. The data size in the header
/// is ignored: it is wrong if the file was never finalized, and wraps around
/// past 4 GB.
fn layout(file: &mut File) -> Result<Option<WavLayout>> {
    let mut head = Vec::new();
    file.seek(SeekFrom::Start(0))?;
    file.take(64 * 1024).read_to_end(&mut head)?;
    if head.len() < 12 {
        return Ok(None); // empty: recording never got going
    }
    if &head[0..4] != b"RIFF" || &head[8..12] != b"WAVE" {
        bail!("not a WAV file");
    }
    let u16_at = |i: usize| u16::from_le_bytes([head[i], head[i + 1]]);
    let u32_at = |i: usize| u32::from_le_bytes(head[i..i + 4].try_into().unwrap());
    let mut fmt = None;
    let mut i = 12;
    while i + 8 <= head.len() {
        let (id, size) = (&head[i..i + 4], u32_at(i + 4) as usize);
        let body = i + 8;
        if id == b"fmt " && body + 16 <= head.len() {
            let mut tag = u16_at(body);
            if tag == 0xFFFE && body + 26 <= head.len() {
                tag = u16_at(body + 24); // WAVE_FORMAT_EXTENSIBLE: sub-format
            }
            let bits = u16_at(body + 14);
            let kind = match (tag, bits) {
                (3, 32) => SampleKind::F32,
                (1, 16) => SampleKind::I16,
                (1, 24) => SampleKind::I24,
                (1, 32) => SampleKind::I32,
                _ => bail!("unsupported WAV format (tag {tag}, {bits} bit)"),
            };
            fmt = Some((u16_at(body + 2) as usize, u32_at(body + 4), kind));
        }
        if id == b"data" {
            let (channels, rate, kind) = fmt.ok_or_else(|| anyhow!("WAV without format"))?;
            if channels == 0 || rate == 0 {
                bail!("invalid WAV format");
            }
            return Ok(Some(WavLayout {
                channels,
                rate,
                kind,
                data: body as u64,
            }));
        }
        i = body + size + (size & 1);
    }
    Ok(None)
}

/// Sets the sizes in a WAV header to what the file holds, dropping a partial
/// sample frame at the end. Returns the audio length.
fn repair_wav(path: &Path) -> Result<Duration> {
    let mut file = OpenOptions::new().read(true).write(true).open(path)?;
    let Some(l) = layout(&mut file)? else {
        return Ok(Duration::ZERO);
    };
    let len = file.metadata()?.len();
    let max = u32::MAX as u64 - l.data;
    let data = (len.saturating_sub(l.data).min(max) / l.block()) * l.block();
    file.set_len(l.data + data)?;
    file.seek(SeekFrom::Start(4))?;
    file.write_all(&((l.data + data - 8) as u32).to_le_bytes())?;
    file.seek(SeekFrom::Start(l.data - 4))?;
    file.write_all(&(data as u32).to_le_bytes())?;
    file.sync_all()?;
    Ok(Duration::from_secs_f64(
        (data / l.block()) as f64 / l.rate as f64,
    ))
}

/// Streams samples from a WAV file up to its end, whatever its header says.
struct RawWav {
    r: BufReader<File>,
    channels: usize,
    rate: u32,
    kind: SampleKind,
    /// Whole frames left.
    frames: u64,
    bytes: Vec<u8>,
}

impl RawWav {
    /// None if the file holds no audio.
    fn open(path: &Path) -> Result<Option<Self>> {
        let mut file = File::open(path)?;
        let Some(l) = layout(&mut file)? else {
            return Ok(None);
        };
        let frames = file.metadata()?.len().saturating_sub(l.data) / l.block();
        if frames == 0 {
            return Ok(None);
        }
        file.seek(SeekFrom::Start(l.data))?;
        Ok(Some(Self {
            r: BufReader::with_capacity(1 << 20, file),
            channels: l.channels,
            rate: l.rate,
            kind: l.kind,
            frames,
            bytes: Vec::new(),
        }))
    }

    /// Reads up to `max` frames into `out` (as f32); returns the frames read.
    fn read(&mut self, max: usize, out: &mut Vec<f32>) -> Result<usize> {
        let n = (max as u64).min(self.frames) as usize;
        let size = self.kind.bytes();
        self.bytes.resize(n * self.channels * size, 0);
        self.r.read_exact(&mut self.bytes)?;
        self.frames -= n as u64;
        out.clear();
        out.extend(self.bytes.chunks_exact(size).map(|b| match self.kind {
            SampleKind::F32 => f32::from_le_bytes([b[0], b[1], b[2], b[3]]),
            SampleKind::I16 => i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0,
            SampleKind::I24 => {
                (i32::from_le_bytes([0, b[0], b[1], b[2]]) >> 8) as f32 / 8_388_608.0
            }
            SampleKind::I32 => {
                i32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f32 / 2_147_483_648.0
            }
        }));
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("eavesdrop-recover-{name}-{}", std::process::id()));
        std::fs::remove_dir_all(&d).ok();
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// A raw track as old versions wrote it, optionally never finalized.
    fn raw_track(path: &Path, channels: u16, rate: u32, secs: u32, finalize: bool) {
        let spec = hound::WavSpec {
            channels,
            sample_rate: rate,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        };
        let mut w = hound::WavWriter::create(path, spec).unwrap();
        for i in 0..rate * secs * channels as u32 {
            w.write_sample((i as f32 * 0.01).sin() * 0.3).unwrap();
        }
        if finalize {
            w.finalize().unwrap();
        } else {
            w.flush().unwrap();
            // Simulate a crash: the header claims less than the file holds.
            std::mem::forget(w);
        }
    }

    #[test]
    fn legacy_folder_becomes_a_recording() {
        let out = temp("legacy");
        let work = out.join(".tmp-2026-11-06_22-23-10-81408-1");
        std::fs::create_dir_all(&work).unwrap();
        raw_track(&work.join("system.wav"), 2, 44_100, 3, true);
        raw_track(&work.join("mic.wav"), 1, 16_000, 2, false);
        let outcome = convert(&work, &out, Format::Opus, 1.0).unwrap();
        let Outcome::Saved { path, .. } = outcome else {
            panic!("not saved")
        };
        assert_eq!(path, out.join("eavesdrop_2026-11-06_22-23-10.opus"));
        let d = opus::duration(&path).unwrap().as_secs_f64();
        assert!((d - 3.0).abs() < 0.01, "duration {d}");
        assert!(!work.exists(), "work folder removed");
        std::fs::remove_dir_all(&out).ok();
    }

    #[test]
    fn empty_legacy_folder_is_removed() {
        let out = temp("legacy-empty");
        let work = out.join(".tmp-2026-11-08_09-50-03-12537-0");
        std::fs::create_dir_all(&work).unwrap();
        File::create(work.join("call.wav"))
            .unwrap()
            .set_modified(SystemTime::now() - BUSY * 2)
            .unwrap();
        assert!(legacy_dirs(&out).is_empty(), "nothing to recover");
        assert!(!work.exists());
        std::fs::create_dir_all(&work).unwrap();
        File::create(work.join("call.wav")).unwrap();
        assert!(matches!(
            convert(&work, &out, Format::Opus, 1.0).unwrap(),
            Outcome::Discarded
        ));
        assert!(!work.exists());
        std::fs::remove_dir_all(&out).ok();
    }

    #[test]
    fn interrupted_wav_gets_its_header_fixed() {
        let out = temp("part-wav");
        let tmp = out.join("eavesdrop_x.wav.part");
        raw_track(&tmp, 2, 48_000, 2, false);
        let msgs = finish_interrupted(&out);
        assert_eq!(msgs.len(), 1, "{msgs:?}");
        let r = hound::WavReader::open(out.join("eavesdrop_x.wav")).unwrap();
        assert_eq!(r.duration(), 96_000);
        assert!(!tmp.exists());
        std::fs::remove_dir_all(&out).ok();
    }

    #[test]
    fn busy_part_file_is_left_alone() {
        let out = temp("part-busy");
        let tmp = out.join("eavesdrop_x.opus.part");
        std::fs::write(&tmp, b"x").unwrap();
        let lock = Lock::acquire(&tmp).unwrap();
        assert!(finish_interrupted(&out).is_empty());
        assert!(tmp.exists());
        drop(lock);
        assert!(!Lock::path(&tmp).exists(), "lock file cleaned up");
        std::fs::remove_dir_all(&out).ok();
    }
}
