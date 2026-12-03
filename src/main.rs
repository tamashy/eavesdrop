//! eavesdrop — record audio locally: what plays on the computer (system audio)
//! plus your microphone, mixed into one Opus (or WAV) file.
//!
//! It captures the system's audio output via OS loopback, so it works with any
//! app that plays sound, without integrating with it.
//!
//!  * macOS 14.6+ : Core Audio process tap (needs "System Audio Recording" permission)
//!  * Windows     : WASAPI loopback
//!  * Linux       : PulseAudio / PipeWire monitor source

mod browser;
mod clock;
mod config;
mod input;
mod library;
mod meta;
mod meter;
mod mixer;
mod opus;
mod player;
mod record;
mod recover;
mod sink;
mod theme;
mod ui;

use std::{
    io::IsTerminal,
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
        mpsc,
    },
    time::Duration,
};

/// Live status of one track, shared between the audio threads and the UI.
#[derive(Default)]
pub struct Meter {
    /// Peak level (f32 bits) since the UI last read it.
    peak: AtomicU32,
    /// When set, silence is written instead of the input (mic mute).
    pub muted: AtomicBool,
    /// Last stream error, if any.
    pub error: Mutex<Option<String>>,
    /// Brief dropouts (buffer over/underruns) so far. On macOS these are
    /// reported whenever the device's audio processing was late, e.g. when
    /// the computer was busy or woke from sleep: worth a note, not an error.
    pub glitches: AtomicU32,
}

impl Meter {
    fn record_peak(&self, p: f32) {
        let _ = self
            .peak
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |old| {
                (p > f32::from_bits(old)).then_some(p.to_bits())
            });
    }
    /// Returns the peak since the previous call and resets it.
    pub fn take_peak(&self) -> f32 {
        f32::from_bits(self.peak.swap(0, Ordering::Relaxed))
    }
}

use anyhow::{Context, Result, anyhow, bail};
use clap::{Parser, Subcommand};
use cpal::{
    Device, Host, SupportedStreamConfig,
    traits::{DeviceTrait, HostTrait},
};

#[derive(Parser, Debug)]
#[command(
    version,
    about = "Record audio locally: what plays on the computer + your microphone",
    args_conflicts_with_subcommands = true
)]
struct Opt {
    #[command(subcommand)]
    cmd: Option<Cmd>,

    /// List audio devices and exit
    #[arg(long)]
    list: bool,

    /// Output folder (default: `output_dir` from the config file, else ~/Recordings/eavesdrop)
    #[arg(short, long, global = true)]
    out: Option<PathBuf>,

    /// Config file (default: ~/.config/eavesdrop/config.toml)
    #[arg(long, value_name = "PATH", global = true)]
    config: Option<PathBuf>,

    /// Color theme (default, catppuccin-mocha, catppuccin-latte, nord, …; `t` cycles in the app)
    #[arg(long, value_name = "NAME", global = true)]
    theme: Option<String>,

    /// Microphone to use (part of its name or id). Default: system default input
    #[arg(long)]
    mic: Option<String>,

    /// Output device to capture (part of its name or id). Default: system default output
    #[arg(long)]
    system: Option<String>,

    /// Don't record the microphone (only system audio)
    #[arg(long)]
    no_mic: bool,

    /// Microphone volume in the final mix (1.0 = unchanged)
    #[arg(long, default_value_t = 1.0)]
    mic_gain: f32,

    /// File format of the recording (default: `format` from the config file, else opus)
    #[arg(long, value_enum, global = true)]
    format: Option<config::Format>,

    /// Also keep the separate system / mic tracks (WAV) next to the mixed file
    #[arg(long)]
    keep_tracks: bool,

    /// Stop automatically after this many minutes
    #[arg(long)]
    minutes: Option<u64>,

    /// Plain text output instead of the live terminal UI (starts recording immediately)
    #[arg(long)]
    no_tui: bool,

    /// Start recording right away instead of waiting for Space in the terminal UI
    #[arg(long)]
    now: bool,

    /// What the recording is about; saved next to it (edit later with `e` in the app)
    #[arg(long, value_name = "TEXT")]
    about: Option<String>,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Browse recordings and play them back
    Play {
        /// Recording to play right away (default: pick one from the list)
        file: Option<PathBuf>,
    },
    /// Print the recordings in the output folder
    Recordings,
}

/// Recordings folder: --out, else `output_dir` from the config, else ~/Recordings/eavesdrop.
fn recordings_dir(opt: &Opt, cfg: &config::Config) -> Result<PathBuf> {
    match opt.out.clone().or(cfg.output_dir.clone()) {
        Some(p) => Ok(p),
        None => Ok(dirs::home_dir()
            .ok_or_else(|| anyhow!("cannot determine home directory, use --out"))?
            .join("Recordings")
            .join("eavesdrop")),
    }
}

/// Simple one-line progress for non-interactive use (piped output, --no-tui).
fn plain_progress(take: &record::Take, limit: Option<Duration>, stop: &mpsc::Receiver<()>) {
    use std::io::Write;
    println!("● Recording… press Ctrl+C to stop");
    let mut error_shown = false;
    loop {
        let t = take.clock.recorded();
        let db = |p: f32| {
            if p > 0.0 {
                format!("{:>4.0} dB", 20.0 * p.log10())
            } else {
                "  -∞ dB".into()
            }
        };
        print!(
            "\r  {}  {:>9}  system {}  mic {} ",
            ui::fmt_duration(t),
            ui::fmt_bytes(take.status.bytes.load(Ordering::Relaxed)),
            db(take.system.take_peak()),
            take.mic
                .as_ref()
                .map(|m| db(m.take_peak()))
                .unwrap_or_else(|| "  off  ".into())
        );
        std::io::stdout().flush().ok();
        if let Some(e) = take.status.error()
            && !error_shown
        {
            eprintln!("\n✗ Writing the recording failed: {e}");
            error_shown = true;
        }
        if take.status.full() {
            eprintln!("\n⚠ The WAV file is nearly at its 4 GB limit, stopping.");
            break;
        }
        if limit.is_some_and(|l| t >= l) {
            break;
        }
        match stop.recv_timeout(Duration::from_millis(500)) {
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            _ => break,
        }
    }
    println!();
}

fn main() -> std::process::ExitCode {
    let result = run();
    if let Err(e) = &result {
        eprintln!("Error: {e:#}");
    }
    pause_if_own_console();
    if result.is_ok() {
        std::process::ExitCode::SUCCESS
    } else {
        std::process::ExitCode::FAILURE
    }
}

/// Windows: when started by double-click, the console window belongs to this
/// process alone and would close immediately on exit, hiding the output.
#[cfg(windows)]
fn pause_if_own_console() {
    let mut pids = [0u32; 2];
    // SAFETY: the buffer is valid for `pids.len()` entries.
    let n =
        unsafe { windows_sys::Win32::System::Console::GetConsoleProcessList(pids.as_mut_ptr(), 2) };
    if n == 1 {
        println!("\nPress Enter to close…");
        let _ = std::io::stdin().read_line(&mut String::new());
    }
}

#[cfg(not(windows))]
fn pause_if_own_console() {}

fn run() -> Result<()> {
    let opt = Opt::parse();
    let host = cpal::default_host();

    if opt.list {
        return list_devices(&host);
    }

    let cfg = config::Config::load(opt.config.as_deref())?;
    if let Some(name) = opt.theme.as_deref().or(cfg.theme.as_deref()) {
        theme::set(name)?;
    }

    match &opt.cmd {
        Some(Cmd::Recordings) => {
            let dir = recordings_dir(&opt, &cfg)?;
            for msg in recover::finish_interrupted(&dir) {
                eprintln!("{msg}");
            }
            return browser::print_list(&dir);
        }
        Some(Cmd::Play { file }) => {
            if !std::io::stdout().is_terminal() {
                bail!("`eavesdrop play` needs a terminal (use `eavesdrop recordings` to list)");
            }
            return match file {
                // Play a given file: browse the folder it is in.
                Some(f) => {
                    let f = std::path::absolute(f)?;
                    if !f.is_file() {
                        bail!("no such file: {}", f.display());
                    }
                    let dir = f.parent().map(Path::to_path_buf).unwrap_or_default();
                    recover::finish_interrupted(&dir);
                    browser::run(dir, Some(f))
                }
                None => {
                    let dir = recordings_dir(&opt, &cfg)?;
                    recover::finish_interrupted(&dir);
                    browser::run(dir, None)
                }
            };
        }
        None => {}
    }

    let out_dir = recordings_dir(&opt, &cfg)?;
    std::fs::create_dir_all(&out_dir)
        .with_context(|| format!("cannot create {}", out_dir.display()))?;
    let format = opt.format.or(cfg.format).unwrap_or_default();

    // Recordings an earlier run couldn't finish (crash, killed, older version).
    let recovered = recover::finish_interrupted(&out_dir);
    let recovering: Vec<record::Saving> = recover::legacy_dirs(&out_dir)
        .into_iter()
        .map(|d| recover::convert_legacy(d, out_dir.clone(), format, opt.mic_gain))
        .collect();

    // ---- pick devices ----------------------------------------------------
    let (sys_dev, sys_cfg) = loopback_device(&host, opt.system.as_deref())?;
    println!("● System audio : {}", dev_name(&sys_dev));
    let mic = if opt.no_mic {
        None
    } else {
        match &opt.mic {
            // Explicitly requested mic: failing to open it is an error.
            Some(q) => {
                let dev = find_device(&host, q, |d| d.supports_input() && !is_monitor(d))?;
                let cfg = dev
                    .default_input_config()
                    .with_context(|| format!("cannot open microphone {}", dev_name(&dev)))?;
                println!("● Microphone   : {}", dev_name(&dev));
                Some((dev, cfg))
            }
            // Default mic: if there is none (e.g. Mac mini without a mic), continue without.
            None => match default_mic(&host) {
                Some((dev, cfg)) => {
                    println!("● Microphone   : {}", dev_name(&dev));
                    Some((dev, cfg))
                }
                None => {
                    eprintln!(
                        "⚠ No usable microphone found — recording system audio only \
                         (connect a mic or pick one with --mic, see --list)"
                    );
                    None
                }
            },
        }
    };
    let recorder = record::Recorder {
        system: record::Input::new(sys_dev, sys_cfg),
        mic: mic.map(|(d, c)| record::Input::new(d, c)),
        out_dir,
        mic_gain: opt.mic_gain,
        keep_tracks: opt.keep_tracks,
        format,
    };

    let (stop_tx, stop_rx) = mpsc::channel();
    ctrlc::set_handler(move || {
        let _ = stop_tx.send(());
    })?;

    let limit = opt.minutes.map(|m| Duration::from_secs(m * 60));
    if !opt.no_tui && std::io::stdout().is_terminal() {
        // Full app: record, then keep going (browse / listen / record again).
        let pending = ui::run(ui::Config {
            recorder,
            limit,
            start_now: opt.now,
            about: opt.about.clone().unwrap_or_default(),
            stop: stop_rx,
            notes: recovered,
            recovering,
        })?;
        if !pending.is_empty() {
            println!("■ Saving…");
        }
        let mut result = Ok(());
        for saving in pending {
            if let Err(e) = report(saving) {
                eprintln!("✗ {e:#}");
                result = Err(e);
            }
        }
        return result;
    }

    // Plain mode: one recording, starts immediately.
    for msg in &recovered {
        println!("{msg}");
    }
    if !recovering.is_empty() {
        println!(
            "… Recovering {} unfinished recording(s) in the background",
            recovering.len()
        );
    }
    let take = recorder.new_take()?;
    take.clock.resume();
    plain_progress(&take, limit, &stop_rx);
    println!(
        "■ Stopping… ({} recorded)",
        ui::fmt_duration(take.clock.recorded())
    );
    let mut result = report(take.stop(opt.about.clone().unwrap_or_default()));
    for saving in recovering {
        if let Err(e) = report(saving) {
            eprintln!("✗ {e:#}");
            result = result.and(Err(e));
        }
    }
    result
}

/// Waits for a take to be saved and prints the result.
fn report(saving: record::Saving) -> Result<()> {
    let outcome = saving
        .join()
        .map_err(|_| anyhow!("save thread panicked"))??;
    match outcome {
        record::Outcome::Discarded => println!("Recording was never started — nothing saved."),
        record::Outcome::Aborted => println!("✗ Recording discarded — nothing saved."),
        record::Outcome::Saved {
            path,
            recorded,
            extra,
            warnings,
        } => {
            for w in warnings {
                eprintln!("{w}");
            }
            println!(
                "✓ Saved {} ({})",
                path.display(),
                ui::fmt_duration(recorded)
            );
            for p in extra {
                println!("  + {}", p.display());
            }
            println!("  ▶ Listen: eavesdrop play \"{}\"", path.display());
        }
    }
    Ok(())
}

// ===========================================================================
// Device selection
// ===========================================================================

fn dev_name(d: &Device) -> String {
    d.description()
        .map(|x| x.name().to_string())
        .or_else(|_| d.id().map(|i| i.id().to_string()))
        .unwrap_or_else(|_| "<unknown>".into())
}

fn dev_id(d: &Device) -> String {
    d.id().map(|i| i.id().to_string()).unwrap_or_default()
}

/// PulseAudio/PipeWire "monitor" sources carry what is being played on a sink.
fn is_monitor(d: &Device) -> bool {
    cfg!(target_os = "linux") && dev_id(d).ends_with(".monitor")
}

fn matches(d: &Device, query: &str) -> bool {
    let q = query.to_lowercase();
    dev_name(d).to_lowercase().contains(&q) || dev_id(d).to_lowercase().contains(&q)
}

fn find_device(host: &Host, query: &str, filter: impl Fn(&Device) -> bool) -> Result<Device> {
    host.devices()?
        .find(|d| filter(d) && matches(d, query))
        .ok_or_else(|| anyhow!("no device matching \"{query}\" (see --list)"))
}

/// The system default microphone, validated. On macOS, when no input device exists,
/// the "default input" is kAudioObjectUnknown and opening it fails with '!obj',
/// so only accept it if it is in the list of real input devices and has a config.
fn default_mic(host: &Host) -> Option<(Device, SupportedStreamConfig)> {
    let dev = host.default_input_device()?;
    let id = dev.id().ok()?;
    let exists = host
        .input_devices()
        .ok()?
        .any(|d| d.id().ok().as_ref() == Some(&id) && !is_monitor(&d));
    if !exists {
        return None;
    }
    let cfg = dev.default_input_config().ok()?;
    Some((dev, cfg))
}

/// Returns the device + config to open as an *input* stream that captures
/// everything played through the speakers/headphones.
fn loopback_device(host: &Host, query: Option<&str>) -> Result<(Device, SupportedStreamConfig)> {
    if cfg!(target_os = "linux") {
        // Find "<default sink>.monitor" (or the one the user asked for).
        let monitors: Vec<Device> = host.devices()?.filter(is_monitor).collect();
        if monitors.is_empty() {
            bail!(
                "no PulseAudio/PipeWire monitor source found. Make sure PulseAudio or \
                 pipewire-pulse is running."
            );
        }
        let dev = if let Some(q) = query {
            monitors.into_iter().find(|d| matches(d, q))
        } else {
            let want = host
                .default_output_device()
                .map(|d| format!("{}.monitor", dev_id(&d)));
            let idx = monitors
                .iter()
                .position(|d| Some(dev_id(d)) == want)
                .unwrap_or(0);
            monitors.into_iter().nth(idx)
        }
        .ok_or_else(|| anyhow!("no monitor source matching the query (see --list)"))?;
        let cfg = dev.default_input_config()?;
        Ok((dev, cfg))
    } else {
        // macOS / Windows: open an input stream on the output device → cpal uses
        // a Core Audio process tap / WASAPI loopback.
        let dev = match query {
            Some(q) => find_device(host, q, |d| d.supports_output())?,
            None => host
                .default_output_device()
                .ok_or_else(|| anyhow!("no default output device"))?,
        };
        let cfg = dev.default_output_config()?;
        Ok((dev, cfg))
    }
}

fn list_devices(host: &Host) -> Result<()> {
    println!("Audio host: {}", host.id().name());
    let def_in = host.default_input_device().map(|d| dev_id(&d));
    let def_out = host.default_output_device().map(|d| dev_id(&d));
    for d in host.devices()? {
        let id = dev_id(&d);
        let kind = if is_monitor(&d) {
            "system (monitor)"
        } else {
            match (d.supports_input(), d.supports_output()) {
                (true, true) => "mic + output",
                (true, false) => "mic",
                (false, true) => "output",
                _ => "?",
            }
        };
        let mut flags = String::new();
        if Some(&id) == def_in.as_ref() {
            flags.push_str(" [default mic]");
        }
        if Some(&id) == def_out.as_ref() {
            flags.push_str(" [default output]");
        }
        println!(
            "  {:<18} {}{}\n  {:<18}   id: {}",
            kind,
            dev_name(&d),
            flags,
            "",
            id
        );
    }
    Ok(())
}
