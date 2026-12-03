//! Files a recording is written to while it is being recorded.
//!
//! Writes are buffered; [`Sink::flush`] pushes them to the OS every couple of
//! seconds (WAV: with an up-to-date header), so a crash or a killed process
//! loses at most that much audio, and [`Sink::sync`] asks the disk to persist
//! them (power loss).

use std::{
    fs::File,
    io::{self, BufWriter, Seek, SeekFrom, Write},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use anyhow::{Context, Result, bail};

use crate::{config::Format, opus};

/// A WAV file can't be larger than 4 GiB (its sizes are 32-bit). Past this
/// many bytes the recording should be stopped; [`Sink::write`] refuses to go
/// beyond [`WAV_HARD_LIMIT`]. At 48 kHz stereo 16-bit that is ~5.8 hours.
pub const WAV_SOFT_LIMIT: u64 = 4_000_000_000;
const WAV_HARD_LIMIT: u64 = u32::MAX as u64 - 1_000_000;

/// The file behind a sink: buffered, and counting its size into a counter
/// shared by all files of a recording (shown while recording).
pub struct Output {
    file: BufWriter<File>,
    pos: u64,
    size: u64,
    total: Arc<AtomicU64>,
}

impl Write for Output {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.file.write(buf)?;
        self.pos += n as u64;
        if self.pos > self.size {
            self.total
                .fetch_add(self.pos - self.size, Ordering::Relaxed);
            self.size = self.pos;
        }
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

impl Seek for Output {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.pos = self.file.seek(to)?;
        Ok(self.pos)
    }
}

enum Kind {
    Wav(hound::WavWriter<Output>),
    Opus(Box<opus::Writer<Output>>),
}

pub struct Sink {
    kind: Kind,
    /// Second handle to the file, to fsync it.
    file: File,
    bytes: u64,
}

impl Sink {
    /// Output sample rate: the system audio's for WAV, Opus's own otherwise.
    pub fn rate(format: Format, system_rate: u32) -> u32 {
        match format {
            Format::Wav => system_rate,
            Format::Opus => opus::RATE,
        }
    }

    /// Creates `path` (stereo 16-bit WAV at `rate`, or mono Opus at 48 kHz).
    /// Its size is added to `total` as it grows.
    pub fn create(path: &Path, format: Format, rate: u32, total: Arc<AtomicU64>) -> Result<Self> {
        let file =
            File::create(path).with_context(|| format!("cannot create {}", path.display()))?;
        let out = Output {
            file: BufWriter::with_capacity(64 * 1024, file.try_clone()?),
            pos: 0,
            size: 0,
            total,
        };
        let kind = match format {
            Format::Wav => Kind::Wav(hound::WavWriter::new(
                out,
                hound::WavSpec {
                    channels: 2,
                    sample_rate: rate,
                    bits_per_sample: 16,
                    sample_format: hound::SampleFormat::Int,
                },
            )?),
            Format::Opus => Kind::Opus(Box::new(opus::Writer::new(out)?)),
        };
        Ok(Self {
            kind,
            file,
            bytes: 0,
        })
    }

    pub fn write(&mut self, f: [f32; 2]) -> Result<()> {
        match &mut self.kind {
            Kind::Wav(w) => {
                if self.bytes >= WAV_HARD_LIMIT {
                    bail!("WAV file is full (4 GB)");
                }
                for x in f {
                    w.write_sample((x * i16::MAX as f32) as i16)?;
                }
                self.bytes += 4;
            }
            // Calls don't need stereo: mono halves the bitrate needed for the same quality.
            Kind::Opus(w) => w.write((f[0] + f[1]) * 0.5)?,
        }
        Ok(())
    }

    /// True once a WAV file is close to its size limit.
    pub fn nearly_full(&self) -> bool {
        self.bytes >= WAV_SOFT_LIMIT
    }

    /// Hands what was written so far to the OS (a WAV header included).
    pub fn flush(&mut self) -> Result<()> {
        match &mut self.kind {
            Kind::Wav(w) => w.flush()?,
            Kind::Opus(w) => w.flush()?,
        }
        Ok(())
    }

    /// Asks the OS to write the file to disk.
    pub fn sync(&mut self) -> Result<()> {
        self.file.sync_data()?;
        Ok(())
    }

    pub fn finish(self) -> Result<()> {
        match self.kind {
            Kind::Wav(w) => w.finalize()?,
            Kind::Opus(w) => w.finish()?.flush()?,
        }
        self.file.sync_all()?;
        Ok(())
    }
}
