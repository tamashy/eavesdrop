# eavesdrop

Records audio locally: **what plays on your computer** (system audio) plus **your microphone**,
mixed into one compact Opus file (or WAV, if you prefer). It captures audio at the OS level, so it works with any app that plays
sound, without integrating with it.

> Recording laws differ by country/state. Some require consent from **everyone** who is recorded.
> Check what applies to you before recording other people.

## Install

**macOS and Linux, with [Homebrew](https://brew.sh):**

```sh
brew install tamashy/tap/eavesdrop
```

Update with `brew upgrade eavesdrop`. On macOS this needs no `xattr` step and gets no Gatekeeper
warning. The first time you record, macOS still asks you to allow your terminal app access to the
Microphone and to Screen & System Audio Recording; that's a privacy permission, see the table
below.

## Download

Or grab a single self-contained binary from the
[latest release](https://github.com/tamashy/eavesdrop/releases/latest). Nothing to install, just
run it.

| OS      | File | Run |
|---------|------|-----|
| Windows | `eavesdrop-windows-x86_64.zip` (ARM: `-aarch64`) | unzip, double-click `eavesdrop.exe` (or run it from a terminal for options) |
| macOS   | `eavesdrop-macos-universal.tar.gz` (Apple Silicon + Intel) | `tar xzf eavesdrop-macos-universal.tar.gz && xattr -d com.apple.quarantine eavesdrop; ./eavesdrop` |
| Linux   | `eavesdrop-linux-x86_64.tar.gz` (ARM: `-aarch64`) | `tar xzf eavesdrop-linux-x86_64.tar.gz && ./eavesdrop` |

- **Windows:** no Visual C++ redistributable needed (the C runtime is linked in). Windows
  SmartScreen may warn because the binary isn't signed: *More info → Run anyway*.
- **macOS:** the binary isn't notarized. The `xattr` command clears the "downloaded from the
  internet" flag, so Gatekeeper lets it run. Instead of that, you can right-click → Open once in Finder.
- **Linux:** needs glibc 2.35+ (Ubuntu 22.04, Debian 12, Fedora 36 or newer) and `libasound.so.2`
  (package `libasound2`/`alsa-lib`, present on any desktop install).

Every push to `main` also builds all platforms. The binaries are attached to the run under
*Actions* (artifact `eavesdrop-all-platforms`).

## Build

```sh
task                         # = cargo build --release → target/release/eavesdrop(.exe)
task install                 # copy to ~/.local/bin (override: task install PREFIX=/usr/local)
task run -- --list           # run with arguments
task --list                  # all tasks: build, run, test, lint, fmt, clean, …
```

Needs [Task](https://taskfile.dev) (`brew install go-task`), or use `cargo build --release` directly.
Release builds: push a tag, e.g. `git tag v0.1.0 && git push origin v0.1.0`; the workflow
publishes a GitHub Release with the binaries.

| OS      | How system audio is captured              | Requirements |
|---------|-------------------------------------------|--------------|
| macOS   | Core Audio process tap (system loopback)  | macOS 14.6+. Grant your terminal **Screen & System Audio Recording** + **Microphone** in System Settings › Privacy & Security |
| Windows | WASAPI loopback                           | none |
| Linux   | PulseAudio/PipeWire `*.monitor` source    | `libasound2-dev` + `pkg-config` to build; PulseAudio or `pipewire-pulse` running |

## Use

```sh
eavesdrop                        # open the app; Space starts → ~/Recordings/eavesdrop/eavesdrop_<date>.opus
eavesdrop --now                  # start recording immediately
eavesdrop --list                 # show devices
eavesdrop --mic "AirPods"        # choose microphone (substring of name/id)
eavesdrop --system "Headphones"  # choose output device to capture
eavesdrop --no-mic               # only system audio, no microphone
eavesdrop --format wav           # save uncompressed WAV instead of Opus
eavesdrop --keep-tracks          # also keep separate system/mic tracks
eavesdrop --minutes 60           # auto-stop after 60 min of recorded time
eavesdrop -o ~/Desktop           # output folder
eavesdrop --config ./my.toml     # use another config file
eavesdrop --about "Podcast ep. 3" # note what the recording is about (saved next to it)
eavesdrop --no-tui               # plain one-line output, records immediately (also used when piped)
eavesdrop play                   # open only the player (doesn't open recording devices)
eavesdrop play rec.opus          # … and play this file (.opus or .wav)
eavesdrop recordings             # print the list of recordings: date, length, size, file, about
```

## The app

`eavesdrop` opens one terminal app with two views. **Tab** switches between them, and the top
bar always shows whether you're recording. You can record, stop, listen, and record again
without leaving the app.

### ● Record

It opens in the **READY** state with the level meters already live, so you can check that system
audio and mic come through before you press Space.

System audio and the mic each get a meter on a -60…0 dB scale. The bar turns yellow at -12 dB
and red at -3 dB. A thin marker holds the recent peak, and a CLIP badge lights up when you hit
full scale. Below each meter you see the last 60 s of level. The screen also shows recorded
time, size so far, and warnings (e.g. no system audio → permission hint).

| Key                      | Action |
|--------------------------|--------|
| `Space` / `p` / `Enter`  | start recording · pause · resume |
| `s`                      | stop & save, then get ready for the next recording |
| `x`                      | discard: stop without saving (asks first) |
| `m`                      | mute/unmute your mic in the recording |
| `e`                      | note what this recording is about (saved with it) |
| `Tab`                    | go to Recordings |
| `t`                      | next color theme |
| `q` / `Esc` / `Ctrl+C`   | quit (saves the current recording first, if one was started) |

The recording is encoded while you record, so saving is instant however long the call was.
The new file shows up in Recordings, already selected: press Tab, then Enter, to listen to it.
`--minutes` stops & saves the same way.

### ♫ Recordings

The list shows the recordings (`.opus` and `.wav` files) in the recordings folder, newest first, with the first line of
each description. The details card on the right (below the list in a narrow terminal) shows
the selected recording's date, length, size and full description. The player sits at the
bottom and plays through the system default output device.

| Key                              | Action |
|----------------------------------|--------|
| `↑` `↓` / `j` `k`, `PgUp` `PgDn` | select recording |
| `Enter`                          | play selected |
| `Space` / `p`                    | pause · resume (at the end: play again) |
| `←` `→` / `h` `l`                | back / forward 5 s |
| `Shift+←` `Shift+→`, `[` `]`     | back / forward 30 s |
| `0`–`9`                          | jump to 0 %, 10 %, … 90 % |
| `Home`                           | back to the start |
| `+` / `-`                        | volume up / down (10 % steps, 0–200 %) |
| `e`                              | describe: what the recording is about (multi-line) |
| `J` `K`                          | scroll a long description in the details card |
| `r` / `F2`                       | rename (its description is renamed with it) |
| `d` / `Delete`                   | delete: moves it to the Trash / Recycle Bin after you confirm |
| `F5` / `R`                       | refresh the list |
| `t`                              | next color theme |
| `Tab` / `Esc`                    | back to Record |
| `q`                              | quit |

You can't start playback while a recording is running, because the recording would capture it.
Pause or stop the recording first. Starting or resuming a recording pauses playback.

In the description editor, `Enter` starts a new line, `Ctrl+S` (or `F2`) saves, and `Esc`
cancels; with unsaved changes, `Esc` asks once more before discarding them. Pasting works,
including several lines at once. If the Trash isn't available (e.g. on some network drives),
delete offers to remove the file permanently instead.

### Descriptions

A description lives in a small text file next to the recording, with the same name:

```
eavesdrop_2026-11-08_10-00-00.opus
eavesdrop_2026-11-08_10-00-00.meta.toml
```

```toml
description = """
Ideas for the onboarding redesign
Try the shorter sign-up flow first"""
```

The audio file itself is never modified. You can edit, grep or sync the `.meta.toml` files with
other tools. Renaming or deleting a recording in the app does the same to its description.

### File format

Recordings are saved as **Opus** (`.opus`): mono, 48 kHz, 32 kb/s. That is about **14 MB per
hour**, against ~690 MB for a 48 kHz stereo 16-bit WAV, and speech sounds the same. Opus is
what Zoom, Teams, Meet and WebRTC use for calls; `.opus` files play in VLC, browsers, ffmpeg and
most modern players.

For lossless files, set `format = "wav"` in the config or pass `--format wav`. The app lists and
plays both kinds. The separate tracks from `--keep-tracks` use the same format. A WAV file can't
be larger than 4 GB (~6 hours at 48 kHz stereo), so a WAV recording stops and saves itself
shortly before that; Opus has no such limit.

Paused time is cut out of the file (not filled with silence); system audio and mic stay in sync.

### If something goes wrong

The recording is written to disk as it happens: `eavesdrop_<date>.opus.part` while recording,
renamed to `.opus` when you stop. If eavesdrop doesn't get to finish it (crash, killed, terminal
closed, power loss), at most the last few seconds are lost. The next time you start eavesdrop
it completes the `.part` file and it shows up in Recordings as usual. A `.part` file that another
running eavesdrop is still recording is left alone.

If writing fails while recording (e.g. the disk is full), the app shows the error and keeps
everything recorded up to that point.

Buffer underruns/overruns reported by the audio system (the computer was busy, it woke from
sleep, or on Windows simply sound resuming after silence) are not shown: the recording goes on
and stays in sync, gaps are filled with silence.

Versions before 0.4 recorded raw tracks into a hidden `.tmp-…` folder and converted them after
stopping; for very long calls that could take long or fail. If such a folder is left in the
recordings folder, eavesdrop converts it into a recording in the background when it starts.

## Config

Optional TOML file at `~/.config/eavesdrop/config.toml` (or `$XDG_CONFIG_HOME/eavesdrop/config.toml`;
Windows: `%APPDATA%\eavesdrop\config.toml`):

```toml
# Folder where recordings are saved. `~` expands to your home directory.
output_dir = "~/Documents/Recordings"

# Color theme (see below).
theme = "catppuccin-mocha"

# File format of new recordings: "opus" (default, ~14 MB/hour) or "wav" (lossless, large).
format = "opus"
```

`--out` overrides `output_dir`. If neither is set, recordings go to `~/Recordings/eavesdrop`.

### Themes

`default` keeps your terminal's colors. The others set their own background:
`catppuccin-mocha` (or just `catppuccin`), `catppuccin-macchiato`, `catppuccin-frappe`,
`catppuccin-latte` (light), `gruvbox-dark`, `nord` and `tokyo-night`.

Press `t` in the app to cycle through them. To keep one, set `theme` in the config or pass
`--theme <name>`; the flag wins over the config.

Notes
- It captures *all* sound played through the chosen output device, so turn off sounds you
  don't want in the recording (other apps, notifications).
- Works with headphones: the capture is taken digitally from the output, not from the speakers.
- Gaps (when nothing is playing) are filled with silence, so system audio and mic stay in sync.
