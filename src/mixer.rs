//! Mixes tracks (system audio, mic) into one recording as their audio comes in.
//!
//! Each track is converted to stereo at the output rate and queued; whatever
//! all tracks have in common is mixed and written right away, so memory stays
//! small however long the recording is, and nothing is left to do at the end
//! but flush the last few milliseconds.

use std::collections::VecDeque;

use anyhow::Result;

use crate::sink::Sink;

/// Streaming linear-interpolation resampler for stereo frames.
struct Resampler {
    /// Input frames per output frame.
    step: f64,
    /// Position of the next output frame between `cur` (0) and the next input (1).
    pos: f64,
    cur: Option<[f32; 2]>,
}

impl Resampler {
    fn new(in_rate: u32, out_rate: u32) -> Self {
        Self {
            step: in_rate as f64 / out_rate as f64,
            pos: 0.0,
            cur: None,
        }
    }

    fn push(&mut self, next: [f32; 2], out: &mut VecDeque<[f32; 2]>) {
        let Some(cur) = self.cur else {
            self.cur = Some(next);
            return;
        };
        while self.pos < 1.0 {
            let t = self.pos as f32;
            out.push_back([
                cur[0] + (next[0] - cur[0]) * t,
                cur[1] + (next[1] - cur[1]) * t,
            ]);
            self.pos += self.step;
        }
        self.pos -= 1.0;
        self.cur = Some(next);
    }

    /// Emits what is due for the last input frame.
    fn flush(&mut self, out: &mut VecDeque<[f32; 2]>) {
        if let Some(cur) = self.cur.take() {
            while self.pos < 1.0 {
                out.push_back(cur);
                self.pos += self.step;
            }
        }
    }
}

/// One input of the mix.
pub struct Track {
    pub channels: usize,
    pub rate: u32,
    /// Volume in the mix.
    pub gain: f32,
    /// Also written on its own here (--keep-tracks).
    pub keep: Option<Sink>,
}

struct Lane {
    track: Track,
    rs: Resampler,
    /// Resampled, not yet mixed.
    queue: VecDeque<[f32; 2]>,
    /// Input frames received (silence included).
    received: u64,
    /// No more input will come: missing frames mix as silence.
    ended: bool,
}

pub struct Mixer {
    lanes: Vec<Lane>,
    out: Sink,
}

/// Silence is queued in pieces this long (input frames) so a long gap doesn't
/// pile up in memory before it is mixed.
const SILENCE_PIECE: u64 = 4800;

impl Mixer {
    pub fn new(out: Sink, out_rate: u32, tracks: Vec<Track>) -> Self {
        let lanes = tracks
            .into_iter()
            .map(|track| Lane {
                rs: Resampler::new(track.rate, out_rate),
                track,
                queue: VecDeque::new(),
                received: 0,
                ended: false,
            })
            .collect();
        Self { lanes, out }
    }

    /// Input frames received on `lane` so far.
    pub fn received(&self, lane: usize) -> u64 {
        self.lanes[lane].received
    }

    /// Adds interleaved samples to `lane` and mixes what is ready.
    pub fn push(&mut self, lane: usize, samples: &[f32]) -> Result<()> {
        let l = &mut self.lanes[lane];
        let ch = l.track.channels.max(1);
        for f in samples.chunks_exact(ch) {
            let frame = if ch == 1 { [f[0], f[0]] } else { [f[0], f[1]] };
            l.rs.push(frame, &mut l.queue);
        }
        l.received += (samples.len() / ch) as u64;
        self.mix()
    }

    /// Adds `frames` input frames of silence to `lane` and mixes what is ready.
    pub fn silence(&mut self, lane: usize, frames: u64) -> Result<()> {
        let mut left = frames;
        while left > 0 {
            let n = left.min(SILENCE_PIECE);
            let l = &mut self.lanes[lane];
            for _ in 0..n {
                l.rs.push([0.0; 2], &mut l.queue);
            }
            l.received += n;
            left -= n;
            self.mix()?;
        }
        Ok(())
    }

    /// No more input on `lane`; from now on it counts as silence.
    pub fn end(&mut self, lane: usize) -> Result<()> {
        let l = &mut self.lanes[lane];
        l.rs.flush(&mut l.queue);
        l.ended = true;
        self.mix()
    }

    /// Mixes as many frames as every running track has.
    fn mix(&mut self) -> Result<()> {
        let running = self.lanes.iter().filter(|l| !l.ended);
        let n = match running.map(|l| l.queue.len()).min() {
            Some(n) => n,
            // All tracks ended: mix out everything that is left.
            None => self.lanes.iter().map(|l| l.queue.len()).max().unwrap_or(0),
        };
        for _ in 0..n {
            let mut mix = [0f32; 2];
            for l in &mut self.lanes {
                let f = l.queue.pop_front().unwrap_or([0.0; 2]);
                if let Some(k) = &mut l.track.keep {
                    k.write(f)?;
                }
                mix[0] += f[0] * l.track.gain;
                mix[1] += f[1] * l.track.gain;
            }
            self.out.write(mix.map(soft_clip))?;
        }
        Ok(())
    }

    fn sinks(&mut self) -> impl Iterator<Item = &mut Sink> {
        std::iter::once(&mut self.out)
            .chain(self.lanes.iter_mut().filter_map(|l| l.track.keep.as_mut()))
    }

    pub fn flush(&mut self) -> Result<()> {
        self.sinks().try_for_each(Sink::flush)
    }

    pub fn sync(&mut self) -> Result<()> {
        self.sinks().try_for_each(Sink::sync)
    }

    /// A WAV output is close to its 4 GB limit.
    pub fn nearly_full(&mut self) -> bool {
        self.sinks().any(|s| s.nearly_full())
    }

    /// Ends all tracks and finishes the files.
    pub fn finish(mut self) -> Result<()> {
        for i in 0..self.lanes.len() {
            if !self.lanes[i].ended {
                self.end(i)?;
            }
        }
        self.out.finish()?;
        for l in self.lanes {
            if let Some(k) = l.track.keep {
                k.finish()?;
            }
        }
        Ok(())
    }
}

/// Gentle limiter above 0.9 so loud overlaps don't hard-clip.
fn soft_clip(x: f32) -> f32 {
    let x = if x.abs() > 0.9 {
        x.signum() * (0.9 + (x.abs() - 0.9).tanh() * 0.1)
    } else {
        x
    };
    x.clamp(-1.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::Format, opus};
    use std::sync::{Arc, atomic::AtomicU64};

    #[test]
    fn resampler_keeps_length() {
        for (from, to) in [
            (48_000, 48_000),
            (44_100, 48_000),
            (16_000, 48_000),
            (96_000, 48_000),
        ] {
            let mut rs = Resampler::new(from, to);
            let mut q = VecDeque::new();
            for i in 0..from {
                rs.push([i as f32; 2], &mut q);
            }
            rs.flush(&mut q);
            let want = to as i64;
            assert!(
                (q.len() as i64 - want).abs() <= 1,
                "{from}→{to}: {} frames",
                q.len()
            );
        }
        // Same rate is a plain copy.
        let mut rs = Resampler::new(48_000, 48_000);
        let mut q = VecDeque::new();
        for i in 0..10 {
            rs.push([i as f32, -(i as f32)], &mut q);
        }
        rs.flush(&mut q);
        assert_eq!(
            q.iter().map(|f| f[0]).collect::<Vec<_>>(),
            (0..10).map(|i| i as f32).collect::<Vec<_>>()
        );
    }

    #[test]
    fn mix_streams_in_pieces_and_keeps_length() {
        let dir = std::env::temp_dir().join(format!("eavesdrop-mixer-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let total = Arc::new(AtomicU64::new(0));
        let out = dir.join("mix.opus");
        let sink = Sink::create(&out, Format::Opus, opus::RATE, total.clone()).unwrap();
        let keep = Sink::create(
            &dir.join("sys.opus"),
            Format::Opus,
            opus::RATE,
            total.clone(),
        )
        .unwrap();
        // 2 s of stereo at 44.1 kHz + 1 s of mono mic at 16 kHz, fed in 10 ms chunks.
        let mut m = Mixer::new(
            sink,
            opus::RATE,
            vec![
                Track {
                    channels: 2,
                    rate: 44_100,
                    gain: 1.0,
                    keep: Some(keep),
                },
                Track {
                    channels: 1,
                    rate: 16_000,
                    gain: 1.0,
                    keep: None,
                },
            ],
        );
        let sys: Vec<f32> = (0..441 * 2)
            .map(|i| (i as f32 * 0.01).sin() * 0.3)
            .collect();
        let mic: Vec<f32> = (0..160).map(|i| (i as f32 * 0.02).sin() * 0.3).collect();
        for i in 0..200 {
            m.push(0, &sys).unwrap();
            if i < 100 {
                m.push(1, &mic).unwrap();
            } else if i == 100 {
                m.end(1).unwrap();
            }
            // Only what both tracks share is mixed; the rest waits (bounded).
            assert!(
                m.lanes[0].queue.len() < 1000,
                "queue {}",
                m.lanes[0].queue.len()
            );
        }
        m.finish().unwrap();
        for f in [out, dir.join("sys.opus")] {
            let d = opus::duration(&f).unwrap().as_secs_f64();
            assert!((d - 2.0).abs() < 0.001, "{}: duration {d}", f.display());
        }
        assert!(total.load(std::sync::atomic::Ordering::Relaxed) > 0);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn wav_output_at_system_rate() {
        let dir = std::env::temp_dir().join(format!("eavesdrop-mixer-wav-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("mix.wav");
        let sink = Sink::create(&out, Format::Wav, 44_100, Arc::default()).unwrap();
        let mut m = Mixer::new(
            sink,
            44_100,
            vec![Track {
                channels: 2,
                rate: 44_100,
                gain: 1.0,
                keep: None,
            }],
        );
        m.silence(0, 44_100).unwrap();
        m.finish().unwrap();
        let r = hound::WavReader::open(&out).unwrap();
        assert_eq!(
            (r.spec().channels, r.spec().sample_rate, r.duration()),
            (2, 44_100, 44_100)
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}
