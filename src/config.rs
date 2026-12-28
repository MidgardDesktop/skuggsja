//! Settings: the `[capture]` table of the shared Midgard config file,
//! `~/.config/midgard/config.toml`, which every Midgard app reads.
//!
//! `midgard-config` finds and reads the file. This module takes the table as a
//! plain [`toml::Table`] and reads it one setting at a time, instead of
//! deriving `serde::Deserialize` on [`CaptureConfig`]: with a derived type,
//! one bad value would turn the whole table into defaults, and the warning
//! could not name the setting.
//!
//! # Resilience rules (binding, see `AGENTS.md`)
//!
//! - **No file, or no `[capture]` table** gives the defaults, silently.
//! - **A broken file** (not valid TOML, unreadable, or `capture` is not a
//!   table) gives one warning and all the defaults.
//! - **One bad setting** gives one warning and that setting's default. The
//!   others still apply.
//!
//! The app only reads the file. The old `capture.toml` is neither read nor
//! converted; [`old_file_notice`] only checks that it is there.
//!
//! # Which folder
//!
//! `--config-dir`, then `$MIDGARD_CONFIG_DIR`, then `$XDG_CONFIG_HOME/midgard`,
//! then `~/.config/midgard` ([`config_folder`]). With no `config.toml` there,
//! `midgard-config` reads the system one in `$XDG_CONFIG_DIRS`.

use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use midgard::theme::paths::Env;
use midgard_config::Config;
use toml::Table;

/// The name of this app's table in the shared `config.toml`.
const TABLE: &str = "capture";

/// `image-format = "webp"|"png"` — the still-image codec `storage.rs`
/// (Stage 5) encodes into. WebP is the default per Architecture
/// ("space-efficient formats first"); PNG exists for lossless-only
/// workflows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ImageFormat {
    #[default]
    Webp,
    Png,
}

impl ImageFormat {
    /// `pub(crate)`, not private: `cli.rs`'s `--format` flag parses against
    /// this exact same vocabulary, so the CLI and the config file can never
    /// silently drift apart on what a valid format string is.
    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value {
            "webp" => Some(Self::Webp),
            "png" => Some(Self::Png),
            _ => None,
        }
    }

    /// The wire spelling, reused by [`crate::dbus`] when a `CaptureOptions`
    /// value has to travel as a D-Bus `a{sv}` string and by `--format`'s
    /// own parser in `cli.rs`, so the vocabulary is defined in exactly one
    /// place.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Webp => "webp",
            Self::Png => "png",
        }
    }
}

impl fmt::Display for ImageFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// `video-preset = "hevc"|"av1"|"h264"` — Stage 11's `EncoderSink` preset
/// table key. `av1` is software-encoded (CAPTURE-RESEARCH §3.4) and not
/// realtime at high resolutions; `cli.rs`'s `--help` text says so.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VideoPreset {
    #[default]
    Hevc,
    Av1,
    H264,
}

impl VideoPreset {
    /// `pub(crate)` for the same reason as [`ImageFormat::parse`]: `cli.rs`'s
    /// `--preset` flag reuses this exact vocabulary.
    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value {
            "hevc" => Some(Self::Hevc),
            "av1" => Some(Self::Av1),
            "h264" => Some(Self::H264),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hevc => "hevc",
            Self::Av1 => "av1",
            Self::H264 => "h264",
        }
    }
}

impl fmt::Display for VideoPreset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// `audio = "none"|"mic"|"system"|"both"` and `--audio`'s own vocabulary —
/// **Stage 13**. Which *kind* of audio a recording wants, never a device
/// name: the concrete PulseAudio sources are resolved at record time by
/// `crate::audio::plan_audio` (CAPTURE-RESEARCH §4.4 — "never hardcode: they
/// are hardware-path-derived").
///
/// Lives here rather than in `cli.rs` for the same reason [`ImageFormat`] and
/// [`VideoPreset`] do: the config file and the CLI flag parse against exactly
/// this vocabulary, and having one definition is what stops them drifting.
/// `cli` re-exports it, so `cli::AudioSource` still names this type.
///
/// **There is no `None` variant.** "No audio" is `Option<AudioSource>::None`
/// throughout — the spelling `"none"` is a *parse-level* answer
/// ([`parse_audio`]), which keeps every match on this type total over the
/// three things that actually have a device behind them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioSource {
    Mic,
    System,
    Both,
}

impl AudioSource {
    /// The wire/config/flag spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Mic => "mic",
            Self::System => "system",
            Self::Both => "both",
        }
    }
}

impl fmt::Display for AudioSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// `"none"|"mic"|"system"|"both"` → what the recording should do, with
/// `"none"` mapping to `Some(None)` (understood, and it means silence) and an
/// unrecognized word to `None` (not understood).
///
/// The double `Option` is deliberate and is why this is a free function
/// rather than `AudioSource::parse`: the two "no audio" answers are
/// different, and collapsing them would make `audio = "bluetooth"` silently
/// mean "record no audio" instead of warning.
pub(crate) fn parse_audio(value: &str) -> Option<Option<AudioSource>> {
    match value {
        "none" | "off" => Some(None),
        "mic" => Some(Some(AudioSource::Mic)),
        "system" => Some(Some(AudioSource::System)),
        "both" => Some(Some(AudioSource::Both)),
        _ => None,
    }
}

/// The whole `[capture]` table, resolved to typed values.
///
/// **Not `Eq`** since Stage 13: `audio-offset` is a float (seconds), and
/// `f64` has no total equality. Nothing in this crate needs `Eq` on a config
/// — every use is an `assert_eq!` in a test, which `PartialEq` serves.
///
/// `save_dir` is deliberately `Option<PathBuf>`, not a plain `PathBuf` with
/// `~/Pictures/Captures` baked in here: Stage 5's `storage.rs` owns that
/// fallback (PLAN.md Stage 5, item 3 — "save-dir resolution (config →
/// `~/Pictures/Captures` fallback ..., created on demand)"), so this module
/// only reports what the *file* said (or didn't). Every other field has no
/// such downstream owner, so it resolves to a concrete default right here.
#[derive(Debug, Clone, PartialEq)]
pub struct CaptureConfig {
    pub save_dir: Option<PathBuf>,
    pub image_format: ImageFormat,
    /// `webp-quality = 1..=100` — libwebp's lossy quality knob, used by
    /// `storage.rs` (PLAN.md Stage 5, item 3: "WebP encode … quality knob
    /// from config"). **Added in Stage 5**, the one schema addition since
    /// Stage 4's migration. Only affects WebP: PNG is lossless and has no
    /// quality dial at all, which is why the knob is named for the format
    /// it actually applies to rather than a generic `image-quality` that
    /// would silently do nothing half the time.
    pub webp_quality: u8,
    pub png_also: bool,
    pub video_preset: VideoPreset,
    /// `vaapi-device = "/dev/dri/renderD129"` — an explicit render node for
    /// the hardware encode presets. **Added in Stage 11** (PLAN.md Stage 11
    /// task 3, and CAPTURE-RESEARCH D6's 2026-08-08 amendment).
    ///
    /// `None`, the default, means "discover it": `encode::ffmpeg_cli` probes
    /// every `/dev/dri/renderD*` with a tiny trial encode and picks the best
    /// one. This knob exists for the cases discovery cannot know about — a
    /// machine where the *other* GPU should do the encoding (a dGPU that is
    /// idle while the iGPU drives the panel, say), or one where a node is
    /// present but misbehaving.
    ///
    /// Deliberately **not validated here**: whether a path is a usable render
    /// node is a runtime question about hardware, not a parse question about
    /// a config file, and this module has a firm rule about only reporting
    /// what the file said. A path that doesn't exist warns and falls back to
    /// full discovery at encoder start (`ffmpeg_cli::choose_encoder`), which
    /// is the same warn-and-default posture every other knob gets, applied at
    /// the layer that can actually check.
    pub vaapi_device: Option<PathBuf>,
    /// `audio = "none"|"mic"|"system"|"both"` — the default for a
    /// `record start` with no `--audio` flag. **Added in Stage 13.**
    ///
    /// `None` (the default) is "record video only", and `--audio none` is how
    /// a CLI invocation overrides a config file that turned audio on — see
    /// `cli::RecordOptions::resolve`.
    pub audio: Option<AudioSource>,
    /// `audio-mic-source = "alsa_input.…"` — an explicit PulseAudio source
    /// name for `--audio mic`/`both`. **Added in Stage 13.**
    ///
    /// `None`, the default, means "use the server's default input".
    /// Deliberately **not validated here**, exactly like [`Self::vaapi_device`]:
    /// whether a name is a real capture device is a runtime question about
    /// hardware, and a name that no longer exists warns and falls back to
    /// discovery in `crate::audio::plan_audio` — the same warn-and-default
    /// rule applied at the layer that can actually check.
    pub audio_mic_source: Option<String>,
    /// `audio-system-source = "….monitor"` — the same knob for the system
    /// audio half. `None` means "the default output's `.monitor`".
    pub audio_system_source: Option<String>,
    /// `audio-offset = 0.0` — seconds added to every audio input's timestamps
    /// (`-itsoffset`), the calibration knob CAPTURE-RESEARCH §4.4's mitigation
    /// 3 asks for. **Added in Stage 13.**
    ///
    /// Positive delays the audio (use it when the sound arrives *early*);
    /// negative advances it. The default is
    /// [`crate::audio::DEFAULT_SYNC_OFFSET`], which is where the measurement
    /// behind that number is written down.
    pub audio_offset: f64,
    pub cursor: bool,
    pub delay: u32,
    pub toasts: bool,
    pub copy: bool,
}

/// The default `webp-quality`. 90 is high enough that a screenshot of text
/// stays crisp (libwebp's own `cwebp` default is 75, which visibly softens
/// small type) while still landing a full-screen capture at a fraction of
/// the equivalent PNG.
pub const DEFAULT_WEBP_QUALITY: u8 = 90;

impl Default for CaptureConfig {
    /// WebP, no PNG sidecar, HEVC preset, cursor visible, no delay, toasts
    /// on, clipboard copy on — the Architecture's own stated defaults
    /// ("always-on `--copy` default", "space-efficient formats first").
    /// This is also what an absent file or table produces, and what a broken
    /// file falls back to in full.
    fn default() -> Self {
        CaptureConfig {
            save_dir: None,
            image_format: ImageFormat::default(),
            webp_quality: DEFAULT_WEBP_QUALITY,
            png_also: false,
            video_preset: VideoPreset::default(),
            vaapi_device: None,
            audio: None,
            audio_mic_source: None,
            audio_system_source: None,
            audio_offset: crate::audio::DEFAULT_SYNC_OFFSET,
            cursor: true,
            delay: 0,
            toasts: true,
            copy: true,
        }
    }
}

impl CaptureConfig {
    /// Load the settings, once, when a process starts. `cli_dir` is
    /// `--config-dir`. Never fails: every problem is a line on stderr and a
    /// default.
    pub fn load(cli_dir: Option<&Path>) -> Self {
        let env = Env::from_process();
        let folder = config_folder(cli_dir, env.clone());
        if let Some(notice) = old_file_notice(folder.as_deref(), &env) {
            eprintln!("skuggsja: {notice}");
        }
        // With no folder (no `$HOME` and nothing else set), `Config::new`
        // still reads the system file.
        let source = match folder {
            Some(folder) => Config::in_dir(folder),
            None => Config::new(),
        };
        let (config, warnings) = Self::load_from(&source);
        for warning in warnings {
            eprintln!("skuggsja: {warning}");
        }
        config
    }

    /// The settings in `source`, and what to tell the user about them.
    fn load_from(source: &Config) -> (Self, Vec<String>) {
        let loaded = source.load::<Table>(TABLE);
        match loaded.error {
            // The error names the file and the line.
            Some(error) => (Self::default(), vec![format!("{error} — using defaults")]),
            None => Self::from_table(&loaded.settings),
        }
    }

    /// Read each setting of the `[capture]` table on its own, so that a bad
    /// one costs only itself. Returns one warning for each bad setting.
    fn from_table(body: &Table) -> (Self, Vec<String>) {
        let mut warnings = Vec::new();
        let w = &mut warnings;

        let save_dir = read_str(body, "save-dir", w).map(expand_tilde);

        let image_format = read_str(body, "image-format", w)
            .and_then(|value| match_or_warn(value, "image-format", ImageFormat::parse, w))
            .unwrap_or_default();

        let webp_quality = read_webp_quality(body, w).unwrap_or(DEFAULT_WEBP_QUALITY);

        let png_also = read_bool(body, "png-also", w).unwrap_or(false);

        let video_preset = read_str(body, "video-preset", w)
            .and_then(|value| match_or_warn(value, "video-preset", VideoPreset::parse, w))
            .unwrap_or_default();

        // Same `expand_tilde` treatment `save-dir` gets: nothing else in the
        // process will expand it, and `~/dev/...` is a plausible thing to
        // write even though render nodes live under `/dev`.
        let vaapi_device = read_str(body, "vaapi-device", w).map(expand_tilde);

        // `audio` is the one setting whose "off" answer is also a legal
        // *value*, so it goes through `parse_audio`'s double `Option`: an
        // unrecognized word must warn and default (to "no audio"), while the
        // word `"none"` must resolve to "no audio" silently.
        let audio = read_str(body, "audio", w)
            .and_then(|value| match_or_warn(value, "audio", parse_audio, w))
            .flatten();
        // Device names are taken as written — see the fields' own doc
        // comments for why this module deliberately does not check them.
        let audio_mic_source = read_str(body, "audio-mic-source", w).map(str::to_string);
        let audio_system_source = read_str(body, "audio-system-source", w).map(str::to_string);
        let audio_offset = read_audio_offset(body, w).unwrap_or(crate::audio::DEFAULT_SYNC_OFFSET);

        let cursor = read_bool(body, "cursor", w).unwrap_or(true);

        let delay = read_delay(body, w).unwrap_or(0);

        let toasts = read_bool(body, "toasts", w).unwrap_or(true);

        let copy = read_bool(body, "copy", w).unwrap_or(true);

        let config = CaptureConfig {
            save_dir,
            image_format,
            webp_quality,
            png_also,
            video_preset,
            vaapi_device,
            audio,
            audio_mic_source,
            audio_system_source,
            audio_offset,
            cursor,
            delay,
            toasts,
            copy,
        };
        (config, warnings)
    }
}

/// The folder `config.toml` is read from: `--config-dir`, then
/// `$MIDGARD_CONFIG_DIR`, then the Midgard default. The environment is an
/// argument so that the order can be tested without changing this process's.
///
/// `None` when nothing names a folder (no `$HOME` either).
fn config_folder(cli_dir: Option<&Path>, mut env: Env) -> Option<PathBuf> {
    if let Some(dir) = cli_dir {
        env.midgard_config_dir = Some(dir.as_os_str().to_os_string());
    }
    env.config_dir()
}

/// The notice for a `capture.toml` that is still around: in the config folder,
/// or where the app used to look by default. Its existence is all that is
/// checked; the file is never opened. At most one notice, however many files.
fn old_file_notice(folder: Option<&Path>, env: &Env) -> Option<String> {
    let set = |value: &Option<OsString>| value.clone().filter(|value| !value.is_empty());
    let old_default = set(&env.xdg_config_home)
        .map(PathBuf::from)
        .or_else(|| set(&env.home).map(|home| PathBuf::from(home).join(".config")))
        .map(|config| config.join("saola"));

    let old = [folder.map(Path::to_path_buf), old_default]
        .into_iter()
        .flatten()
        .map(|dir| dir.join("capture.toml"))
        .find(|path| path.is_file())?;
    let new = folder.map_or_else(
        || PathBuf::from("config.toml"),
        |folder| folder.join("config.toml"),
    );
    Some(format!(
        "{} is no longer read — move its settings into the [{TABLE}] table of {}",
        old.display(),
        new.display()
    ))
}

/// The `--config-dir` this process was started with, for the windows it opens.
static CLI_DIR: OnceLock<PathBuf> = OnceLock::new();

/// Keep `--config-dir` so that [`forwarded_args`] can hand it on. `main` calls
/// this once.
pub fn remember_cli_dir(dir: Option<&Path>) {
    if let Some(dir) = dir {
        // A second call would be a second `main`; the first value stands.
        let _ = CLI_DIR.set(dir.to_path_buf());
    }
}

/// The arguments to put in front of `window` when this process spawns one, so
/// that the window reads the same config folder.
pub fn forwarded_args() -> Vec<OsString> {
    forwarded_args_for(CLI_DIR.get().map(PathBuf::as_path))
}

fn forwarded_args_for(dir: Option<&Path>) -> Vec<OsString> {
    match dir {
        Some(dir) => vec!["--config-dir".into(), dir.into()],
        None => Vec::new(),
    }
}

/// A leading `~/` (or a bare `~`) expands against `$HOME`; anything else
/// passes through unchanged. Same minimal scope as the panel's
/// `expand_tilde` — no `~user/` form, no crate dependency.
pub fn expand_tilde(path: &str) -> PathBuf {
    expand_tilde_with_home(path, std::env::var_os("HOME"))
}

/// The testable core of [`expand_tilde`]: `$HOME` as a plain argument
/// rather than read from the environment, for the same race-free-unit-test
/// reason as [`config_folder`].
fn expand_tilde_with_home(path: &str, home: Option<std::ffi::OsString>) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/") {
        if let Some(home) = home {
            return PathBuf::from(home).join(rest);
        }
    } else if path == "~" {
        if let Some(home) = home {
            return PathBuf::from(home);
        }
    }
    PathBuf::from(path)
}

/// The one shape every warning has: the file, the table, then the problem.
fn warn(warnings: &mut Vec<String>, problem: fmt::Arguments<'_>) {
    warnings.push(format!("config.toml: [{TABLE}] {problem}"));
}

/// Applies `parser` to `value`; on `None`, warns (naming the setting and the
/// value that didn't match) and returns `None` so the caller falls back to
/// that setting's default.
fn match_or_warn<T>(
    value: &str,
    knob: &str,
    parser: fn(&str) -> Option<T>,
    warnings: &mut Vec<String>,
) -> Option<T> {
    let parsed = parser(value);
    if parsed.is_none() {
        warn(
            warnings,
            format_args!("{knob}: unrecognized value \"{value}\" — using default"),
        );
    }
    parsed
}

/// `table.get(name)` as a string. A value of another type warns.
fn read_str<'a>(table: &'a Table, name: &str, warnings: &mut Vec<String>) -> Option<&'a str> {
    let value = table.get(name)?;
    let text = value.as_str();
    if text.is_none() {
        warn(
            warnings,
            format_args!("{name}: {value} is not a string — using default"),
        );
    }
    text
}

/// `table.get(name)` as a `bool`. A value of another type warns.
fn read_bool(table: &Table, name: &str, warnings: &mut Vec<String>) -> Option<bool> {
    let value = table.get(name)?;
    let flag = value.as_bool();
    if flag.is_none() {
        warn(
            warnings,
            format_args!("{name}: {value} is not a boolean — using default"),
        );
    }
    flag
}

/// `delay = <secs>` as a non-negative integer count of seconds. A fraction or
/// a negative number warns and defaults.
fn read_delay(table: &Table, warnings: &mut Vec<String>) -> Option<u32> {
    let value = table.get("delay")?;
    match value.as_integer() {
        Some(secs) if secs >= 0 => Some(secs.min(u32::MAX as i64) as u32),
        _ => {
            warn(
                warnings,
                format_args!("delay: {value} is not a non-negative integer — using default"),
            );
            None
        }
    }
}

/// `webp-quality = <1..=100>`. A `0` would be a legal libwebp value but
/// produces an unusable image, so the floor is 1 and anything outside warns
/// and defaults rather than being silently clamped (a clamp would hide a
/// typo'd `webp-quality = 900`).
fn read_webp_quality(table: &Table, warnings: &mut Vec<String>) -> Option<u8> {
    let value = table.get("webp-quality")?;
    match value.as_integer() {
        Some(quality) if (1..=100).contains(&quality) => Some(quality as u8),
        _ => {
            warn(
                warnings,
                format_args!(
                    "webp-quality: {value} is not an integer in 1..=100 — using default \
                     ({DEFAULT_WEBP_QUALITY})"
                ),
            );
            None
        }
    }
}

/// `audio-offset = <seconds>`, the A/V calibration knob.
///
/// Accepts a TOML float *or* integer (`audio-offset = 0` is a reasonable
/// thing to write), and only values inside ±[`MAX_AUDIO_OFFSET`]: a correction
/// larger than that is a typo (a millisecond value written as seconds, say),
/// and applying it would silently produce a recording whose audio is seconds
/// out.
fn read_audio_offset(table: &Table, warnings: &mut Vec<String>) -> Option<f64> {
    let value = table.get("audio-offset")?;
    let seconds = value
        .as_float()
        .or_else(|| value.as_integer().map(|whole| whole as f64));
    match seconds {
        Some(seconds) if seconds.is_finite() && seconds.abs() <= MAX_AUDIO_OFFSET => Some(seconds),
        _ => {
            warn(
                warnings,
                format_args!(
                    "audio-offset: {value} is not a number of seconds within \
                     ±{MAX_AUDIO_OFFSET} — using default"
                ),
            );
            None
        }
    }
}

/// The largest `audio-offset` this module will accept, in seconds. Generous
/// enough for any real device-latency correction (the measured residual on
/// this machine is single-digit milliseconds), small enough that an obviously
/// wrong number is caught.
const MAX_AUDIO_OFFSET: f64 = 5.0;

#[cfg(test)]
mod tests {
    use super::*;

    /// The settings a `[capture]` table with this body gives.
    fn parse(body: &str) -> CaptureConfig {
        CaptureConfig::from_table(&body.parse::<Table>().expect("well-formed TOML")).0
    }

    /// A scratch folder of its own for one test, empty.
    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("skuggsja-{name}-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    /// Load `config.toml` with this content through the real loader.
    fn load(name: &str, content: &str) -> (CaptureConfig, Vec<String>) {
        let dir = scratch(name);
        std::fs::write(dir.join("config.toml"), content).expect("write");
        let loaded = CaptureConfig::load_from(&Config::in_dir(&dir));
        std::fs::remove_dir_all(&dir).ok();
        loaded
    }

    fn env(midgard: Option<&str>, xdg: Option<&str>, home: Option<&str>) -> Env {
        Env {
            midgard_config_dir: midgard.map(Into::into),
            xdg_config_home: xdg.map(Into::into),
            home: home.map(Into::into),
            ..Env::default()
        }
    }

    #[test]
    fn an_empty_table_gives_the_defaults() {
        assert_eq!(parse(""), CaptureConfig::default());
    }

    /// Every knob PLAN.md lists, set to non-default values, all land
    /// correctly. Bare top-level keys, no `[capture]` wrapper table (Stage
    /// 4's schema decision).
    #[test]
    fn full_config_parses() {
        let toml = r#"
            save-dir = "~/Pictures/Screenshots"
            image-format = "png"
            webp-quality = 72
            png-also = true
            video-preset = "av1"
            vaapi-device = "/dev/dri/renderD129"
            audio = "both"
            audio-mic-source = "alsa_input.usb-Blue_Yeti"
            audio-system-source = "alsa_output.hdmi.monitor"
            audio-offset = 0.08
            cursor = false
            delay = 3
            toasts = false
            copy = false
        "#;
        let config = parse(toml);

        assert_eq!(
            config.save_dir,
            Some(expand_tilde("~/Pictures/Screenshots"))
        );
        assert_eq!(config.image_format, ImageFormat::Png);
        assert_eq!(config.webp_quality, 72);
        assert!(config.png_also);
        assert_eq!(config.video_preset, VideoPreset::Av1);
        assert_eq!(
            config.vaapi_device,
            Some(PathBuf::from("/dev/dri/renderD129"))
        );
        assert_eq!(config.audio, Some(AudioSource::Both));
        assert_eq!(
            config.audio_mic_source.as_deref(),
            Some("alsa_input.usb-Blue_Yeti")
        );
        assert_eq!(
            config.audio_system_source.as_deref(),
            Some("alsa_output.hdmi.monitor")
        );
        assert_eq!(config.audio_offset, 0.08);
        assert!(!config.cursor);
        assert_eq!(config.delay, 3);
        assert!(!config.toasts);
        assert!(!config.copy);
    }

    // -- Stage 13: the audio knobs -------------------------------------

    /// The default is silence, and it is reached by three different routes:
    /// an absent knob, the explicit word, and a nonsense value.
    #[test]
    fn audio_defaults_to_none_however_it_is_spelled_or_mis_spelled() {
        for toml in ["", r#"audio = "none""#, r#"audio = "bluetooth""#] {
            let config = parse(toml);
            assert_eq!(config.audio, None, "{toml}");
        }
    }

    #[test]
    fn audio_accepts_each_real_source() {
        for (value, expected) in [
            ("mic", AudioSource::Mic),
            ("system", AudioSource::System),
            ("both", AudioSource::Both),
        ] {
            let config = parse(&format!("audio = \"{value}\""));
            assert_eq!(config.audio, Some(expected));
            assert_eq!(expected.as_str(), value, "the vocabulary round-trips");
        }
    }

    /// A bad `audio` value must not blank the *other* audio knobs — the
    /// per-knob fallback rule, checked on the knobs most likely to be written
    /// together.
    #[test]
    fn a_nonsense_audio_value_keeps_the_device_overrides() {
        let toml = r#"
            audio = "surround"
            audio-mic-source = "alsa_input.usb"
        "#;
        let config = parse(toml);
        assert_eq!(config.audio, None);
        assert_eq!(config.audio_mic_source.as_deref(), Some("alsa_input.usb"));
    }

    /// Whether a name is a real device is not this module's question — see
    /// the fields' doc comments. It parses; `audio::plan_audio` warns.
    #[test]
    fn an_audio_source_that_cannot_exist_still_parses() {
        let config = parse(r#"audio-system-source = "nope.monitor""#);
        assert_eq!(config.audio_system_source.as_deref(), Some("nope.monitor"));
    }

    #[test]
    fn a_non_string_audio_source_falls_back_to_discovery() {
        let config = parse("audio-mic-source = 7");
        assert_eq!(config.audio_mic_source, None);
    }

    #[test]
    fn audio_offset_accepts_floats_integers_and_negatives() {
        for (toml, expected) in [
            ("audio-offset = 0.08", 0.08),
            ("audio-offset = 0", 0.0),
            ("audio-offset = -0.25", -0.25),
            ("audio-offset = 5.0", MAX_AUDIO_OFFSET),
        ] {
            let config = parse(toml);
            assert_eq!(config.audio_offset, expected, "{toml}");
        }
    }

    #[test]
    fn an_out_of_range_or_wrong_typed_audio_offset_falls_back_to_the_default() {
        for toml in [
            "audio-offset = 500",
            "audio-offset = -12.5",
            r#"audio-offset = "0.1s""#,
            "audio-offset = nan",
        ] {
            let config = parse(toml);
            assert_eq!(
                config.audio_offset,
                crate::audio::DEFAULT_SYNC_OFFSET,
                "{toml} must warn and default"
            );
        }
    }

    /// A config that only overrides a couple of knobs leaves the rest at
    /// their defaults — knob-by-knob fallback, not "any knob present
    /// disables all defaults".
    #[test]
    fn partial_config_parses() {
        let toml = r#"
            image-format = "png"
            delay = 5
        "#;
        let config = parse(toml);

        assert_eq!(config.image_format, ImageFormat::Png);
        assert_eq!(config.delay, 5);
        assert_eq!(config.save_dir, None);
        assert!(!config.png_also);
        assert_eq!(config.video_preset, VideoPreset::default());
        assert_eq!(config.vaapi_device, None);
        assert_eq!(config.audio, None);
        assert_eq!(config.audio_mic_source, None);
        assert_eq!(config.audio_system_source, None);
        assert_eq!(config.audio_offset, crate::audio::DEFAULT_SYNC_OFFSET);
        assert!(config.cursor);
        assert!(config.toasts);
        assert!(config.copy);
    }

    /// A `vaapi-device` that isn't a string falls through to `None` —
    /// discovery — rather than failing the whole document, the same
    /// per-knob rule every other knob gets. **Stage 11.**
    #[test]
    fn a_non_string_vaapi_device_falls_back_to_discovery() {
        let config = parse("vaapi-device = 128");
        assert_eq!(config.vaapi_device, None);
    }

    /// Whether the path is a real render node is deliberately *not* this
    /// module's question — see the field's doc comment. A nonsense path
    /// parses fine here and is warned about (and ignored) at encoder start.
    #[test]
    fn a_vaapi_device_that_cannot_exist_still_parses() {
        let config = parse(r#"vaapi-device = "/dev/dri/renderD999""#);
        assert_eq!(
            config.vaapi_device,
            Some(PathBuf::from("/dev/dri/renderD999"))
        );
    }

    // -- the file -------------------------------------------------------

    #[test]
    fn the_capture_table_of_config_toml_is_read() {
        let (config, warnings) = load(
            "table",
            "delay = 9\n[panel]\ndelay = 8\n[capture]\ndelay = 4\nimage-format = \"png\"\n",
        );
        assert_eq!(config.delay, 4);
        assert_eq!(config.image_format, ImageFormat::Png);
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    /// The system `config.toml` in `$XDG_CONFIG_DIRS` is read in place of a
    /// missing one, so the check runs in a second test process whose
    /// `$XDG_CONFIG_DIRS` is an empty folder.
    #[test]
    fn a_missing_file_gives_the_defaults_silently() {
        const CHILD: &str = "SKUGGSJA_TEST_WITHOUT_SYSTEM_CONFIG";
        if std::env::var_os(CHILD).is_none() {
            let empty = scratch("no-system-file");
            let output =
                std::process::Command::new(std::env::current_exe().expect("this test binary"))
                    .args([
                        "--exact",
                        "config::tests::a_missing_file_gives_the_defaults_silently",
                    ])
                    .env(CHILD, "1")
                    .env("XDG_CONFIG_DIRS", &empty)
                    .output()
                    .expect("run the test again");
            std::fs::remove_dir_all(&empty).ok();
            let report = String::from_utf8_lossy(&output.stdout);
            assert!(output.status.success(), "{report}");
            assert!(report.contains("1 passed"), "{report}");
            return;
        }
        let dir = scratch("missing");
        let (config, warnings) = CaptureConfig::load_from(&Config::in_dir(&dir));
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(config, CaptureConfig::default());
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[test]
    fn a_missing_table_gives_the_defaults_silently() {
        let (config, warnings) = load("no-table", "[panel]\nposition = \"top\"\n");
        assert_eq!(config, CaptureConfig::default());
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[test]
    fn a_broken_file_gives_all_defaults_and_one_warning() {
        for content in ["[capture]\ndelay = 4\nnot [[[ toml", "capture = 5"] {
            let (config, warnings) = load("broken", content);
            assert_eq!(config, CaptureConfig::default(), "{content}");
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            assert!(warnings[0].contains("config.toml:"), "{warnings:?}");
        }
    }

    #[test]
    fn each_bad_setting_gives_one_warning_and_the_others_apply() {
        for setting in [
            "save-dir",
            "image-format",
            "webp-quality",
            "png-also",
            "video-preset",
            "vaapi-device",
            "audio",
            "audio-mic-source",
            "audio-system-source",
            "audio-offset",
            "cursor",
            "delay",
            "toasts",
            "copy",
        ] {
            // An array is the wrong type for every setting.
            let other = if setting == "delay" {
                "webp-quality = 5"
            } else {
                "delay = 5"
            };
            let (config, warnings) =
                load("one-bad", &format!("[capture]\n{setting} = []\n{other}\n"));
            assert_eq!(warnings.len(), 1, "{setting}: {warnings:?}");
            assert!(warnings[0].contains(setting), "{warnings:?}");
            let expected = parse(other);
            assert_eq!(config, expected, "{setting}");
        }
    }

    // -- the old file ---------------------------------------------------

    #[test]
    fn an_old_file_in_the_old_default_folder_gives_a_notice_naming_both() {
        let home = scratch("notice-home");
        let old_dir = home.join(".config/saola");
        std::fs::create_dir_all(&old_dir).expect("temp dir");
        // Not TOML: a notice must not depend on reading the file.
        std::fs::write(old_dir.join("capture.toml"), [0xff, 0xfe]).expect("write");
        let env = env(None, None, home.to_str());
        let folder = home.join(".config/midgard");

        let notice = old_file_notice(Some(&folder), &env).expect("a notice");
        std::fs::remove_dir_all(&home).ok();

        for path in [old_dir.join("capture.toml"), folder.join("config.toml")] {
            assert!(notice.contains(&path.display().to_string()), "{notice}");
        }
    }

    #[test]
    fn old_files_in_two_places_give_one_notice() {
        let root = scratch("notice-two");
        let folder = root.join("midgard");
        for dir in [&folder, &root.join("saola")] {
            std::fs::create_dir_all(dir).expect("temp dir");
            std::fs::write(dir.join("capture.toml"), "").expect("write");
        }
        let env = env(None, root.to_str(), None);

        let notice = old_file_notice(Some(&folder), &env).expect("a notice");
        std::fs::remove_dir_all(&root).ok();

        assert_eq!(notice.matches("capture.toml").count(), 1, "{notice}");
    }

    #[test]
    fn no_old_file_gives_no_notice() {
        let home = scratch("notice-none");
        let notice = old_file_notice(Some(&home), &env(None, None, home.to_str()));
        std::fs::remove_dir_all(&home).ok();
        assert_eq!(notice, None);
    }

    // -- the --config-dir a spawned window gets ------------------------

    #[test]
    fn a_config_dir_is_forwarded_to_a_spawned_window() {
        assert_eq!(
            forwarded_args_for(Some(Path::new("/scratch"))),
            ["--config-dir", "/scratch"]
        );
        assert!(forwarded_args_for(None).is_empty());
    }

    /// A nonsense `image-format` warns and defaults, but leaves the rest of
    /// the document intact — proves per-knob (not whole-document) fallback.
    #[test]
    fn nonsense_image_format_falls_back_to_default_and_keeps_the_rest() {
        let toml = r#"
            image-format = "jpeg"
            delay = 7
        "#;
        let config = parse(toml);
        assert_eq!(config.image_format, ImageFormat::default());
        assert_eq!(config.delay, 7, "a bad image-format must not blank delay");
    }

    #[test]
    fn nonsense_video_preset_falls_back_to_default() {
        let toml = r#"video-preset = "prores""#;
        let config = parse(toml);
        assert_eq!(config.video_preset, VideoPreset::default());
    }

    #[test]
    fn nonsense_bool_falls_back_to_default() {
        let toml = r#"cursor = "sure""#;
        let config = parse(toml);
        assert!(
            config.cursor,
            "a non-boolean cursor value keeps the default"
        );
    }

    #[test]
    fn out_of_range_webp_quality_falls_back_to_the_default() {
        for toml in [
            "webp-quality = 0",
            "webp-quality = 101",
            "webp-quality = -5",
        ] {
            let config = parse(toml);
            assert_eq!(
                config.webp_quality, DEFAULT_WEBP_QUALITY,
                "{toml} must warn and default"
            );
        }
    }

    #[test]
    fn fractional_webp_quality_falls_back_to_the_default() {
        let config = parse("webp-quality = 82.5");
        assert_eq!(config.webp_quality, DEFAULT_WEBP_QUALITY);
    }

    #[test]
    fn webp_quality_accepts_the_range_boundaries() {
        assert_eq!(parse("webp-quality = 1").webp_quality, 1);
        assert_eq!(parse("webp-quality = 100").webp_quality, 100);
    }

    #[test]
    fn negative_delay_falls_back_to_default() {
        let toml = "delay = -1";
        let config = parse(toml);
        assert_eq!(config.delay, 0);
    }

    #[test]
    fn fractional_delay_falls_back_to_default() {
        let toml = "delay = 1.5";
        let config = parse(toml);
        assert_eq!(config.delay, 0, "delay is whole seconds only");
    }

    // -- the folder order ----------------------------------------------

    #[test]
    fn config_dir_flag_wins() {
        let env = env(Some("/midgard"), Some("/xdg"), Some("/home/u"));
        let folder = config_folder(Some(Path::new("/cli")), env);
        assert_eq!(folder, Some(PathBuf::from("/cli")));
    }

    #[test]
    fn midgard_config_dir_comes_before_the_default() {
        let env = env(Some("/midgard"), Some("/xdg"), Some("/home/u"));
        assert_eq!(config_folder(None, env), Some(PathBuf::from("/midgard")));
    }

    #[test]
    fn the_default_folder_is_midgard_not_saola() {
        let xdg = env(None, Some("/xdg"), Some("/home/u"));
        assert_eq!(config_folder(None, xdg), Some("/xdg/midgard".into()));
        // An empty variable counts as unset.
        let home = env(Some(""), Some(""), Some("/home/u"));
        assert_eq!(
            config_folder(None, home),
            Some("/home/u/.config/midgard".into())
        );
        assert_eq!(config_folder(None, env(None, None, None)), None);
    }

    #[test]
    fn tilde_expands_against_home() {
        assert_eq!(
            expand_tilde_with_home("~/Pictures", Some("/home/jordan".into())),
            PathBuf::from("/home/jordan/Pictures")
        );
        assert_eq!(
            expand_tilde_with_home("~", Some("/home/jordan".into())),
            PathBuf::from("/home/jordan")
        );
        assert_eq!(
            expand_tilde_with_home("/already/absolute", Some("/home/jordan".into())),
            PathBuf::from("/already/absolute")
        );
    }
}
