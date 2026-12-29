//! The one v0.1 [`EncoderSink`]: an `ffmpeg` child process fed raw BGRx
//! frames on stdin.
//!
//! **ffmpeg is an external CLI boundary** (CLAUDE.md Boundaries) — this file
//! spawns it, feeds it, reads its stderr and reaps it, and never links a
//! single libav symbol. Everything about *what* to spawn is in
//! [`super`]'s pure tables; everything about *the world* is here.
//!
//! # Four things this file exists to get right
//!
//! 1. **The stderr pipe must never fill.** A child whose stderr pipe is full
//!    blocks in `write`, stops reading its own stdin, and the recording
//!    deadlocks — with no error anywhere, because nothing failed. So stderr
//!    is drained continuously by a thread that both logs each line and keeps
//!    the last [`STDERR_TAIL_LINES`] for the error message. (This is the one
//!    kind of extra thread CLAUDE.md's "one runtime" rule doesn't need to
//!    sanction specially: it runs no executor, owns no state beyond a
//!    `Mutex<VecDeque<String>>`, and exits when the pipe closes. The
//!    alternative — `Stdio::inherit()` — needs no thread but throws away the
//!    stderr tail, which is exactly where "No space left on device" appears.)
//! 2. **A dead child must surface, not linger.** [`FfmpegSink::poll_health`]
//!    is called between frames, [`FfmpegSink::write_video`] turns a broken
//!    pipe into a real error with the child's own last words, and `Drop`
//!    kills and *waits* — a killed child that is never waited on is a zombie
//!    (this repo has already accumulated some, from an unrelated path).
//! 3. **No wait on ffmpeg is unbounded.** A child can be alive and stuck (a
//!    hung GPU, a stalled network share, a sound server that does not
//!    answer), and whatever waits for it then holds up the stop, and every
//!    later recording. Frames go through a non-blocking pipe, short questions
//!    through [`output_bounded`], and a kill through [`kill_bounded`].
//!    Finishing the file is limited by progress rather than by the clock
//!    ([`wait_for_finish`]).
//! 4. **The VAAPI device is discovered, never assumed.** See
//!    [`choose_encoder`] and CAPTURE-RESEARCH D6's 2026-08-08 amendment.

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use super::{
    ffmpeg_args, select_encoder, EncodeError, EncodePreset, EncoderChoice, EncoderSink, Heartbeat,
    RecordSpec, VideoEncoder,
};

/// How many stderr lines are kept for the error message. Enough to include
/// ffmpeg's usual two-line failure (the failing call plus the reason) with
/// room for whatever warnings preceded it; small enough to be worth holding
/// in memory for the whole recording.
const STDERR_TAIL_LINES: usize = 40;

/// The trial encode's frame size.
///
/// **Not arbitrary, and not smaller.** The first Stage 11 probe used 64×64
/// and every codec on every node "failed" with
/// `Hardware does not support encoding at size 64x64 (constraints: width
/// 130-8192 height 128-4352)` — a size rejection that looks exactly like a
/// missing entrypoint if you only check the exit status. 256×256 clears both
/// AMD constraint sets measured (HEVC needs ≥130×128, H.264 ≥128×128) with
/// margin, and still encodes in ~250 ms.
const PROBE_SIZE: u32 = 256;

/// How long any single probe encode may take before it is killed and treated
/// as unsupported. A wedged GPU must not wedge the daemon.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// How long [`FfmpegSink::finish`] waits for ffmpeg once stdin is closed. A
/// parameter for the same reason as [`WriteLimits`].
///
/// An ffmpeg that is getting somewhere is left alone: no SIGINT and no SIGKILL,
/// however long the file takes.
#[derive(Debug, Clone, Copy)]
struct FinishLimits {
    /// Time without progress before ffmpeg counts as stuck and gets SIGINT.
    stall: Duration,
    /// Time it gets after SIGINT before SIGKILL, unless it moves again.
    sigint_grace: Duration,
    /// Time in which the output file did not change before ffmpeg counts as
    /// stuck, whatever else it is doing. It ends an ffmpeg that stays a little
    /// busy without ever getting the recording written.
    unwritten: Duration,
    /// CPU time that counts as progress, for a software encoder that works
    /// through its queue without reading or writing. Less than this is a
    /// thread waking up now and then.
    cpu: Duration,
}

const FINISH_LIMITS: FinishLimits = FinishLimits {
    stall: Duration::from_secs(10),
    sigint_grace: Duration::from_secs(3),
    unwritten: Duration::from_secs(300),
    cpu: Duration::from_secs(1),
};

/// The status ffmpeg exits with when a signal made it stop, after it completed
/// the file.
const FFMPEG_STOPPED_BY_SIGNAL: i32 = 255;

/// How long the two short questions, `ffmpeg -version` and the audio device
/// list, may take. Both answer in well under a second.
pub(crate) const ANSWER_WAIT: Duration = Duration::from_secs(5);

/// How long [`FfmpegSink::write_video`] waits for ffmpeg. A parameter so tests
/// do not have to sit through the real values.
#[derive(Debug, Clone, Copy)]
struct WriteLimits {
    /// Time without a single byte taken before ffmpeg counts as stuck. Slow
    /// is fine, however slow: any progress starts it again.
    stall: Duration,
    /// Time a frame still gets once a stop was requested. A working ffmpeg
    /// takes a frame in milliseconds, and finishing it matters: on a screen
    /// that rarely changes, the frame before it may be a minute old.
    stop_grace: Duration,
}

const WRITE_LIMITS: WriteLimits = WriteLimits {
    stall: Duration::from_secs(10),
    stop_grace: Duration::from_secs(2),
};

/// How often a frame waiting for ffmpeg looks at the stop flag and the clock.
/// It wakes at once when ffmpeg reads, so this delays no frame.
const WRITE_POLL: Duration = Duration::from_millis(50);

/// How long a killed child, and then its stderr, may take to go away. SIGKILL
/// does not end a process stuck in the kernel (a hung GPU, a dead network
/// share) until the kernel lets go of it.
const KILL_WAIT: Duration = Duration::from_secs(2);

/// The longest an ffmpeg that does nothing at all can hold up the end of a
/// recording: the frame in flight, then the wait for a sign of life, SIGINT,
/// SIGKILL, and the last of its stderr.
pub(crate) const STUCK_LIMIT: Duration = WRITE_LIMITS
    .stop_grace
    .saturating_add(FINISH_LIMITS.stall)
    .saturating_add(FINISH_LIMITS.sigint_grace)
    .saturating_add(KILL_WAIT)
    .saturating_add(KILL_WAIT);

/// Poll granularity for every bounded wait in this file.
const WAIT_POLL: Duration = Duration::from_millis(25);

/// `-loglevel`'s value, overridable for debugging.
///
/// `warning` by default: ffmpeg's `info` level prints a full input/output
/// dump per recording and its per-frame stats line is suppressed separately
/// (`-nostats`). Set `MIDGARD_CAPTURE_FFMPEG_LOGLEVEL=verbose` to get the lines
/// that *prove* hardware encode — CAPTURE-RESEARCH §3.1's
/// `Using VAAPI entrypoint VAEntrypointEncSlice (6).` — which is exactly how
/// Stage 11's live verification was done.
fn loglevel() -> String {
    std::env::var("MIDGARD_CAPTURE_FFMPEG_LOGLEVEL").unwrap_or_else(|_| "warning".to_string())
}

// ---------------------------------------------------------------------
// Availability
// ---------------------------------------------------------------------

/// Is `ffmpeg` on `$PATH`? Cached for the process's life — the answer cannot
/// change usefully mid-run, and a `record start` should not fork a probe
/// process to re-learn it.
///
/// Deliberately checked **up front** (PLAN.md Stage 11 task 2: "missing-ffmpeg
/// detected up front with a clean error") rather than inferred from a spawn
/// failure later: by the time a spawn fails, a screencast session is already
/// open and a save path already allocated, and unwinding that to say
/// "install ffmpeg" is strictly worse than never starting.
pub fn ensure_ffmpeg_available() -> Result<(), EncodeError> {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    let available = match AVAILABLE.get() {
        Some(known) => *known,
        // No answer is an error for this caller only, never remembered: the
        // next recording asks again.
        None => {
            let answer = ffmpeg_runs(Path::new("ffmpeg"), ANSWER_WAIT)?;
            *AVAILABLE.get_or_init(|| answer)
        }
    };
    if available {
        Ok(())
    } else {
        Err(EncodeError::FfmpegMissing)
    }
}

/// Does `program -version` succeed? An error means it did not answer in time.
fn ffmpeg_runs(program: &Path, limit: Duration) -> Result<bool, EncodeError> {
    match output_bounded(Command::new(program).arg("-version"), limit) {
        Ok(Some((status, _))) => Ok(status.success()),
        Ok(None) => Err(EncodeError::NotResponding {
            doing: "reporting its version",
            after: limit,
        }),
        Err(_) => Ok(false),
    }
}

// ---------------------------------------------------------------------
// VAAPI device discovery
// ---------------------------------------------------------------------

/// Every DRM render node on this machine, sorted by name.
///
/// Sorted so the choice is deterministic across runs (readdir order is not),
/// which matters because "the first node that works" is half of
/// [`select_encoder`]'s rule. `renderD128` sorts before `renderD129`, so the
/// iGPU keeps winning ties on Jordan's machine, which is what we want: it is
/// the one driving the display, so its encoder reads the frames without a
/// cross-device copy.
pub fn render_nodes() -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir("/dev/dri") else {
        return Vec::new();
    };
    let mut nodes: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("renderD"))
        })
        .collect();
    nodes.sort();
    nodes
}

/// Can `device` open `encoder`? Answered by an actual trial encode, cached
/// per `(device, encoder)` pair for the process's life.
///
/// # Why a trial encode and not `vainfo`
///
/// PLAN.md Stage 11 task 3 is explicit: "do **not** add a runtime `vainfo`
/// dependency". Beyond keeping ffmpeg the sole external CLI, the trial encode
/// answers a strictly better question — `vainfo` reports what the *driver*
/// advertises, while this reports what *this ffmpeg build, on this device,
/// right now* can actually open. CAPTURE-RESEARCH §3.3's AV1 case is exactly
/// the gap: `av1_vaapi` exists in the ffmpeg build and the driver advertises
/// `VAProfileAV1Profile0`, and the encode still fails, because the profile is
/// decode-only.
///
/// A probe that times out counts as unsupported, and says so.
fn probe_encoder(device: &Path, encoder: VideoEncoder) -> bool {
    static CACHE: OnceLock<Mutex<HashMap<(PathBuf, VideoEncoder), bool>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let key = (device.to_path_buf(), encoder);

    // A poisoned lock (a panic while probing — nothing here can, but the
    // no-panic rule has no "cannot happen" exemption) is recovered rather
    // than propagated: the map holds only cached booleans, so the worst a
    // recovered guard can do is re-probe.
    if let Some(cached) = cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(&key)
    {
        return *cached;
    }

    let started = Instant::now();
    let supported = run_probe(device, encoder);
    eprintln!(
        "skuggsja: encode: probe {} on {} -> {} ({} ms)",
        encoder,
        device.display(),
        if supported { "yes" } else { "no" },
        started.elapsed().as_millis()
    );

    cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(key, supported);
    supported
}

/// One trial encode: a few frames of solid black from `lavfi`, uploaded and
/// encoded, muxed to `-f null -`. Writes nothing anywhere.
///
/// The filter chain here is deliberately the *simple* `format=nv12,hwupload`
/// rather than the real chain's `hwupload,scale_vaapi=…`: the question is
/// "does this encoder open on this device", and the simpler chain has fewer
/// ways to fail for reasons that are not the encoder's.
fn run_probe(device: &Path, encoder: VideoEncoder) -> bool {
    let size = format!("{PROBE_SIZE}x{PROBE_SIZE}");
    let child = Command::new("ffmpeg")
        .args(["-hide_banner", "-nostats", "-loglevel", "error", "-nostdin"])
        .args(["-f", "lavfi", "-i"])
        .arg(format!("color=c=black:s={size}:d=0.04:r=25"))
        .arg("-vaapi_device")
        .arg(device)
        .args(["-vf", "format=nv12,hwupload"])
        .arg("-c:v")
        .arg(encoder.as_str())
        .args(["-f", "null", "-"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();

    let Ok(mut child) = child else {
        return false;
    };

    match wait_bounded(&mut child, PROBE_TIMEOUT) {
        Some(status) => status.success(),
        None => {
            eprintln!(
                "skuggsja: encode: probing {} on {} timed out after {:?} — treating it as \
                 unsupported",
                encoder,
                device.display(),
                PROBE_TIMEOUT
            );
            kill_bounded(child);
            false
        }
    }
}

/// Can `program` write the hybrid fragmented MP4 the `h264` preset asks for?
/// Older ones fail on the option with a message that names neither it nor the
/// version, so this is asked before anything starts.
fn ensure_recoverable_mp4(program: &Path, limit: Duration) -> Result<(), EncodeError> {
    let help = output_bounded(
        Command::new(program).args(["-hide_banner", "-h", "muxer=mp4"]),
        limit,
    );
    match help {
        Ok(Some((_, text))) if String::from_utf8_lossy(&text).contains("hybrid_fragmented") => {
            Ok(())
        }
        Ok(Some(_)) => Err(EncodeError::FfmpegTooOld),
        Ok(None) => Err(EncodeError::NotResponding {
            doing: "listing its MP4 options",
            after: limit,
        }),
        Err(_) => Err(EncodeError::FfmpegMissing),
    }
}

/// Resolve `preset` to a concrete encoder and device on *this* machine.
///
/// `requested` is `config.toml`'s `vaapi-device` override. A node that
/// exists is used **on its own** (so the override genuinely overrides rather
/// than merely reordering); a node that doesn't exist warns and falls back to
/// full enumeration, per this repo's per-knob warn-and-default convention —
/// a stale path in a config file must not make recording impossible.
pub fn choose_encoder(
    preset: EncodePreset,
    requested: Option<&Path>,
) -> Result<EncoderChoice, EncodeError> {
    ensure_ffmpeg_available()?;
    if preset == EncodePreset::H264 {
        ensure_recoverable_mp4(Path::new("ffmpeg"), ANSWER_WAIT)?;
    }

    let devices = match requested {
        Some(path) if path.exists() => vec![path.to_path_buf()],
        Some(path) => {
            eprintln!(
                "skuggsja: config.toml: [capture] vaapi-device {} does not exist — probing every \
                 /dev/dri/renderD* instead",
                path.display()
            );
            render_nodes()
        }
        None => render_nodes(),
    };

    let started = Instant::now();
    let choice = select_encoder(preset, &devices, probe_encoder)?;
    eprintln!(
        "skuggsja: encode: {preset} preset resolved to {choice} ({} ms)",
        started.elapsed().as_millis()
    );
    Ok(choice)
}

// ---------------------------------------------------------------------
// The sink
// ---------------------------------------------------------------------

/// A running `ffmpeg`, mid-recording.
pub struct FfmpegSink {
    /// `None` once the child has been reaped by [`Self::finish`]/[`Self::abort`],
    /// which is also what stops `Drop` from killing it a second time.
    child: Option<Child>,
    /// Taken (and thereby closed) at the start of `finish`, which is what
    /// EOFs the rawvideo input.
    stdin: Option<std::process::ChildStdin>,
    stderr_drain: Option<std::thread::JoinHandle<()>>,
    tail: std::sync::Arc<Mutex<VecDeque<String>>>,
    path: PathBuf,
    frame_len: usize,
    /// The recording's stop flag, read while a frame waits for ffmpeg.
    stop: Arc<AtomicBool>,
    limits: WriteLimits,
    finish_limits: FinishLimits,
    /// [`io_counters`], replaced in tests.
    read_io: fn(u32) -> Option<[u64; 4]>,
    /// Whether CPU time is a sign of progress: only when the CPU is what
    /// encodes. A hardware encoder's driver can spin while it is hung.
    cpu_counts: bool,
    /// Told of each sign of progress while the file is finished.
    finishing: Heartbeat,
    /// Why there is no more stdin, for every later call to repeat.
    stalled: bool,
    interrupted: bool,
}

/// Why [`FfmpegSink::write_frame`] did not get the whole frame across.
enum WriteEnd {
    Stopped,
    Stalled,
    Failed(std::io::Error),
}

impl FfmpegSink {
    /// Spawn ffmpeg for `spec` with the device choice already made.
    ///
    /// The choice is an argument rather than something this constructor works
    /// out, because it depends on `config.toml`'s `vaapi-device` override and
    /// this module deliberately reads no config — [`choose_encoder`] is the
    /// other half, and the daemon calls the two in sequence.
    ///
    /// **Blocking, and not briefly**: a fork+exec, and (through
    /// [`choose_encoder`] just before it) the first recording in a daemon's
    /// life also pays the device probe. Callers run both on tokio's blocking
    /// pool (`dbus::run_blocking`), never on the executor.
    ///
    /// `stop` is the recording's own stop flag. The sink only reads it, to
    /// notice a stop while a frame is being written. `finishing` hears of each
    /// sign of progress while [`EncoderSink::finish`] runs.
    pub fn start(
        spec: &RecordSpec,
        choice: EncoderChoice,
        stop: Arc<AtomicBool>,
        finishing: Heartbeat,
    ) -> Result<Self, EncodeError> {
        ensure_ffmpeg_available()?;
        let mut sink = Self::spawn(Path::new("ffmpeg"), spec, choice, stop, WRITE_LIMITS)?;
        sink.finishing = finishing;
        Ok(sink)
    }

    fn spawn(
        program: &Path,
        spec: &RecordSpec,
        choice: EncoderChoice,
        stop: Arc<AtomicBool>,
        limits: WriteLimits,
    ) -> Result<Self, EncodeError> {
        let args = ffmpeg_args(spec, &choice, &loglevel());
        eprintln!(
            "skuggsja: encode: ffmpeg {}",
            args.iter()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join(" ")
        );

        let mut child = Command::new(program)
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|err| {
                if err.kind() == ErrorKind::NotFound {
                    EncodeError::FfmpegMissing
                } else {
                    EncodeError::Spawn(err)
                }
            })?;

        // Both pipes are `piped()` above, so `take()` yields `Some` — but a
        // `None` still has to produce an error rather than an unwrap, and
        // "ffmpeg started without the pipes we asked for" is not a state this
        // process can do anything with.
        let stdin = child.stdin.take().ok_or_else(|| {
            EncodeError::Spawn(std::io::Error::other("ffmpeg gave us no stdin pipe"))
        })?;
        let stderr = child.stderr.take().ok_or_else(|| {
            EncodeError::Spawn(std::io::Error::other("ffmpeg gave us no stderr pipe"))
        })?;

        let tail = std::sync::Arc::new(Mutex::new(VecDeque::with_capacity(STDERR_TAIL_LINES)));
        let drain_tail = std::sync::Arc::clone(&tail);
        let stderr_drain = std::thread::Builder::new()
            .name("ffmpeg-stderr".to_string())
            .spawn(move || drain_stderr(stderr, &drain_tail))
            .map_err(EncodeError::Spawn)?;

        let sink = FfmpegSink {
            child: Some(child),
            stdin: Some(stdin),
            stderr_drain: Some(stderr_drain),
            tail,
            path: spec.path.clone(),
            frame_len: spec.video.frame_len(),
            stop,
            limits,
            finish_limits: FINISH_LIMITS,
            read_io: io_counters,
            cpu_counts: !choice.encoder.is_vaapi(),
            finishing: Heartbeat::default(),
            stalled: false,
            interrupted: false,
        };
        // Done on the finished sink, so an error here still kills the child.
        if let Some(stdin) = &sink.stdin {
            set_nonblocking(stdin.as_fd()).map_err(EncodeError::Spawn)?;
        }
        Ok(sink)
    }

    /// The last stderr lines seen so far.
    fn tail_lines(&self) -> Vec<String> {
        self.tail
            .lock()
            .map(|lines| lines.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Turn "the child is gone" into the error that says why.
    fn died(&mut self, status: Option<ExitStatus>) -> EncodeError {
        let code = status.and_then(|status| status.code());
        EncodeError::Died {
            code,
            tail: self.tail_lines(),
        }
    }

    /// The error for a sink that already lost its child or its stdin.
    fn gone(&mut self) -> EncodeError {
        if self.stalled {
            return EncodeError::NotResponding {
                doing: "reading a frame",
                after: self.limits.stall,
            };
        }
        if self.interrupted {
            return EncodeError::Interrupted;
        }
        let status = self
            .child
            .as_mut()
            .and_then(|child| child.try_wait().ok().flatten());
        self.died(status)
    }

    /// Put one frame into the pipe, giving up when ffmpeg stops reading or
    /// when a stop cannot wait any longer.
    ///
    /// The pipe holds 64 KiB and a frame can be 16 MB, so this waits for
    /// ffmpeg many times per frame. stdin is non-blocking, which turns each of
    /// those waits into one this loop controls.
    fn write_frame(&mut self, mut rest: &[u8]) -> Result<(), WriteEnd> {
        let Some(stdin) = self.stdin.as_mut() else {
            return Err(WriteEnd::Failed(ErrorKind::BrokenPipe.into()));
        };
        let mut progress = Instant::now();
        let mut stop_seen: Option<Instant> = None;

        while !rest.is_empty() {
            match stdin.write(rest) {
                Ok(0) => return Err(WriteEnd::Failed(ErrorKind::WriteZero.into())),
                Ok(count) => {
                    rest = rest.get(count..).unwrap_or_default();
                    progress = Instant::now();
                    continue;
                }
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == ErrorKind::WouldBlock => {}
                Err(err) => return Err(WriteEnd::Failed(err)),
            }

            if self.stop.load(Ordering::Acquire) {
                let seen = *stop_seen.get_or_insert_with(Instant::now);
                if seen.elapsed() >= self.limits.stop_grace {
                    return Err(WriteEnd::Stopped);
                }
            }
            if progress.elapsed() >= self.limits.stall {
                return Err(WriteEnd::Stalled);
            }
            wait_writable(stdin.as_fd(), WRITE_POLL).map_err(WriteEnd::Failed)?;
        }
        Ok(())
    }

    /// Join the stderr thread, which returns once every holder of the pipe is
    /// gone. That is normally the child just reaped; a child that could not be
    /// reaped still holds it, and then the thread is left to end by itself.
    fn join_drain(&mut self) {
        let Some(handle) = self.stderr_drain.take() else {
            return;
        };
        let deadline = Instant::now() + KILL_WAIT;
        while !handle.is_finished() {
            if Instant::now() >= deadline {
                return;
            }
            std::thread::sleep(WAIT_POLL);
        }
        let _ = handle.join();
    }

    /// Wait for an ffmpeg whose stdin is closed, without ever giving up on one
    /// that is still working: writing out a long recording to a slow disk has
    /// no useful time limit.
    ///
    /// A stuck one gets SIGINT first, ffmpeg's graceful stop, which lets it
    /// complete the file if it can still move (a sound server that stopped
    /// answering, say). Writing `q` to stdin, the other documented way, is
    /// impossible here: stdin *is* the video pipe.
    fn wait_for_finish(&self, child: &mut Child) -> FinishEnd {
        let limits = self.finish_limits;
        let pid = child.id();
        let cpu = || self.cpu_counts.then(|| cpu_time(pid)).flatten();
        let mut io_seen = (self.read_io)(pid);
        let mut cpu_seen = cpu();
        let mut file_seen = file_state(&self.path);
        let mut progress = Instant::now();
        let mut written = progress;
        let mut interrupted: Option<(Instant, Duration)> = None;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    return FinishEnd {
                        status: Some(status),
                        stuck_for: interrupted.map(|(_, limit)| limit),
                    }
                }
                Err(_) => {
                    return FinishEnd {
                        status: None,
                        stuck_for: interrupted.map(|(_, limit)| limit),
                    }
                }
                Ok(None) => {}
            }

            // Counters the kernel will not give say nothing either way, so
            // only the output file is left to judge by.
            let io = (self.read_io)(pid);
            let cpu_now = cpu();
            let worked = matches!((cpu_now, cpu_seen), (Some(now), Some(seen))
                if now.saturating_sub(seen) >= limits.cpu);
            if io.is_none() || io != io_seen || worked {
                io_seen = io;
                cpu_seen = cpu_now;
                progress = Instant::now();
                self.finishing.beat();
            }
            let file = file_state(&self.path);
            if file != file_seen {
                file_seen = file;
                written = Instant::now();
            }

            let idle = progress.elapsed();
            let unwritten = written.elapsed();
            match interrupted {
                None if idle >= limits.stall || unwritten >= limits.unwritten => {
                    let limit = if idle >= limits.stall {
                        limits.stall
                    } else {
                        limits.unwritten
                    };
                    eprintln!(
                        "skuggsja: encode: ffmpeg is stuck finishing the file — sending SIGINT"
                    );
                    send_sigint(child);
                    interrupted = Some((Instant::now(), limit));
                }
                Some((sent, limit))
                    if sent.elapsed() >= limits.sigint_grace
                        && (idle >= limits.stall + limits.sigint_grace
                            || unwritten >= limits.unwritten + limits.sigint_grace) =>
                {
                    return FinishEnd {
                        status: None,
                        stuck_for: Some(limit),
                    };
                }
                _ => {}
            }
            std::thread::sleep(WAIT_POLL);
        }
    }

    /// Kill (SIGKILL) and reap. Infallible on purpose — everything that calls
    /// it is already handling some other failure.
    fn kill_and_reap(&mut self) {
        if let Some(child) = self.child.take() {
            kill_bounded(child);
        }
        self.join_drain();
    }

    /// Remove the output file if ffmpeg left nothing worth keeping.
    ///
    /// Only ever removes a **zero-byte** file: a recording that produced real
    /// bytes before dying is left on disk (Matroska survives truncation, and
    /// a partial recording is better than none — see [`RecordSpec::path`]).
    fn discard_if_empty(&self) {
        if std::fs::metadata(&self.path)
            .map(|meta| meta.len())
            .unwrap_or(1)
            == 0
        {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

impl EncoderSink for FfmpegSink {
    fn write_video(&mut self, bytes: &[u8]) -> Result<(), EncodeError> {
        // A short or long frame would not fail — it would silently reframe
        // every subsequent row, producing a diagonally sheared video. Caught
        // here rather than trusted, because the negotiated size can change
        // under us (`param_changed` can fire more than once).
        if bytes.len() != self.frame_len {
            return Err(EncodeError::Write(std::io::Error::other(format!(
                "frame is {} bytes, expected {}",
                bytes.len(),
                self.frame_len
            ))));
        }

        if self.stdin.is_none() {
            return Err(self.gone());
        }

        let Err(end) = self.write_frame(bytes) else {
            return Ok(());
        };

        // Part of the frame may be in the pipe, so nothing may follow it:
        // ffmpeg would read the next frame as the rest of this one. Closing
        // the pipe makes that impossible, and ffmpeg drops the partial frame.
        self.stdin = None;
        match end {
            WriteEnd::Stopped => {
                self.interrupted = true;
                Err(EncodeError::Interrupted)
            }
            WriteEnd::Stalled => {
                eprintln!("skuggsja: encode: ffmpeg stopped reading frames — killing it");
                self.stalled = true;
                self.kill_and_reap();
                Err(self.gone())
            }
            // A broken pipe means the child is gone; its own stderr says
            // why (a full disk, a rejected format, a SIGKILL from
            // somewhere else), and that is far more useful than "Broken
            // pipe". Give it a moment to be reaped so the exit status is
            // available.
            WriteEnd::Failed(err) if err.kind() == ErrorKind::BrokenPipe => {
                let status = self
                    .child
                    .as_mut()
                    .and_then(|child| wait_bounded(child, Duration::from_secs(2)));
                if status.is_some() {
                    // Already reaped by `wait_bounded`.
                    self.child = None;
                    self.join_drain();
                }
                Err(self.died(status))
            }
            WriteEnd::Failed(err) => Err(EncodeError::Write(err)),
        }
    }

    fn poll_health(&mut self) -> Result<(), EncodeError> {
        let exited = match self.child.as_mut() {
            Some(child) => child.try_wait().ok().flatten(),
            // Already reaped: whatever reaped it produced the real error, and
            // this is the follow-up call.
            None => return Err(self.died(None)),
        };
        match exited {
            None => Ok(()),
            Some(status) => {
                self.child = None;
                self.stdin = None;
                self.join_drain();
                Err(self.died(Some(status)))
            }
        }
    }

    fn finish(mut self: Box<Self>) -> Result<PathBuf, EncodeError> {
        // 1. EOF the rawvideo input. For a video-only recording this alone
        //    makes ffmpeg flush and exit.
        drop(self.stdin.take());

        let Some(mut child) = self.child.take() else {
            // The child already died and was reaped — `write_video`/
            // `poll_health` produced the real error; repeat it rather than
            // inventing a new one.
            let err = self.gone();
            self.discard_if_empty();
            return Err(err);
        };

        // 2. Wait for as long as ffmpeg is getting somewhere.
        let end = self.wait_for_finish(&mut child);

        // 3. Give up.
        let status = match end.status {
            Some(status) => Some(status),
            None => {
                eprintln!("skuggsja: encode: ffmpeg made no progress after SIGINT — killing it");
                kill_bounded(child)
            }
        };

        self.join_drain();

        let completed = status.is_some_and(|status| {
            status.success()
                || (end.stuck_for.is_some()
                    && status.code() == Some(FFMPEG_STOPPED_BY_SIGNAL)
                    && !failed_to_write(&self.tail_lines()))
        });
        if completed {
            return match std::fs::metadata(&self.path).map(|meta| meta.len()) {
                Ok(0) | Err(_) => {
                    self.discard_if_empty();
                    Err(EncodeError::EmptyOutput(self.path.clone()))
                }
                Ok(_) => Ok(self.path.clone()),
            };
        }
        // A status of its own is ffmpeg's answer; dying of a signal after it
        // got stuck is ours.
        let err = match end.stuck_for {
            Some(after) if status.and_then(|status| status.code()).is_none() => {
                EncodeError::NotResponding {
                    doing: "finishing the file",
                    after,
                }
            }
            _ => self.died(status),
        };
        self.discard_if_empty();
        Err(err)
    }

    fn abort(mut self: Box<Self>) {
        drop(self.stdin.take());
        self.kill_and_reap();
        self.discard_if_empty();
    }

    fn output_path(&self) -> &Path {
        &self.path
    }
}

/// Kill-on-drop plus zombie reaping (PLAN.md Stage 11 task 2).
///
/// `std::process::Child` deliberately does **not** kill on drop — the child
/// keeps running, orphaned, and its exit status is never collected. For a
/// recording that means an ffmpeg holding a VAAPI context and writing to a
/// file nobody is tracking, forever. Every early return in a start sequence
/// therefore relies on this.
impl Drop for FfmpegSink {
    fn drop(&mut self) {
        if self.child.is_some() {
            eprintln!(
                "skuggsja: encode: dropping a live ffmpeg for {} — killing it",
                self.path.display()
            );
        }
        drop(self.stdin.take());
        self.kill_and_reap();
    }
}

// ---------------------------------------------------------------------
// Process helpers
// ---------------------------------------------------------------------

/// Read `stderr` line by line until it closes, logging each line and keeping
/// the last [`STDERR_TAIL_LINES`].
///
/// Runs on its own thread for the child's whole life; see this module's doc
/// comment for why not draining is a deadlock rather than a lost log.
fn drain_stderr(stderr: std::process::ChildStderr, tail: &Mutex<VecDeque<String>>) {
    let reader = BufReader::new(stderr);
    for line in reader.lines() {
        // A non-UTF-8 line (ffmpeg can print a file name verbatim) ends the
        // drain early rather than looping — but the pipe still gets closed
        // when the child exits, so no deadlock follows.
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        eprintln!("skuggsja: ffmpeg: {line}");
        if let Ok(mut tail) = tail.lock() {
            if tail.len() == STDERR_TAIL_LINES {
                tail.pop_front();
            }
            tail.push_back(line);
        }
    }
}

/// `child.wait()`, but bounded: polls `try_wait` until `timeout` elapses.
/// `None` means "still running".
///
/// Polling rather than a blocking `wait()` because every caller needs an
/// escalation path — a `wait()` that never returns is exactly the failure
/// mode this file is written to avoid.
fn wait_bounded(child: &mut Child, timeout: Duration) -> Option<ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            // An error from `try_wait` means the child cannot be waited on at
            // all (it was reaped elsewhere); reporting "gone" beats spinning.
            Err(_) => return None,
            Ok(None) => {}
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(WAIT_POLL);
    }
}

/// How [`FfmpegSink::wait_for_finish`] ended.
struct FinishEnd {
    /// `None` when ffmpeg has to be killed.
    status: Option<ExitStatus>,
    /// Set when ffmpeg got stuck and was sent SIGINT: the limit it ran into.
    stuck_for: Option<Duration>,
}

/// Did ffmpeg say that it could not write the file? Its exit status does not
/// tell once a signal was involved.
fn failed_to_write(tail: &[String]) -> bool {
    const SIGNS: [&str; 4] = [
        "Error writing trailer",
        "Error closing file",
        "Error muxing",
        "No space left on device",
    ];
    tail.iter()
        .any(|line| SIGNS.iter().any(|sign| line.contains(sign)))
}

/// The output file's size and last change.
fn file_state(path: &Path) -> Option<(u64, std::time::SystemTime)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.len(), meta.modified().ok()?))
}

/// The CPU time all threads of `pid` have used.
fn cpu_time(pid: u32) -> Option<Duration> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The program's name is in brackets and may hold spaces; utime and stime
    // are the 12th and 13th fields after it.
    let mut fields = text.rsplit_once(')')?.1.split_whitespace().skip(11);
    let ticks = fields.next()?.parse::<u64>().ok()? + fields.next()?.parse::<u64>().ok()?;
    // SAFETY: `sysconf` takes a constant and returns an integer.
    let per_second = u64::try_from(unsafe { libc::sysconf(libc::_SC_CLK_TCK) }).ok()?;
    Some(Duration::from_millis(
        ticks.saturating_mul(1000).checked_div(per_second)?,
    ))
}

/// How much `pid` has read and written so far: bytes through system calls and
/// bytes to and from storage. `None` when the kernel will not say, which
/// counts as no progress.
fn io_counters(pid: u32) -> Option<[u64; 4]> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/io")).ok()?;
    let field = |name: &str| {
        text.lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix(": "))
            .and_then(|value| value.parse().ok())
    };
    Some([
        field("rchar")?,
        field("wchar")?,
        field("read_bytes")?,
        field("write_bytes")?,
    ])
}

/// SIGKILL and reap, in bounded time. `None` means the kernel has not let go
/// of the child yet; a thread then waits for it, so it leaves no zombie.
fn kill_bounded(mut child: Child) -> Option<ExitStatus> {
    let _ = child.kill();
    let status = wait_bounded(&mut child, KILL_WAIT);
    if status.is_none() {
        eprintln!("skuggsja: encode: a killed ffmpeg has not exited yet — going on without it");
        let _ = std::thread::Builder::new()
            .name("ffmpeg-reap".to_string())
            .spawn(move || child.wait());
    }
    status
}

/// Run a short command and return its exit status and stdout, or `None` when
/// it did not finish within `limit` and was killed.
///
/// `Command::output()` with a time limit. stdout is read on a thread because
/// a child that fills the pipe would otherwise never exit.
pub(crate) fn output_bounded(
    command: &mut Command,
    limit: Duration,
) -> std::io::Result<Option<(ExitStatus, Vec<u8>)>> {
    let deadline = Instant::now() + limit;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;

    let (sender, receiver) = std::sync::mpsc::channel();
    if let Some(mut stdout) = child.stdout.take() {
        let reader = std::thread::Builder::new()
            .name("ffmpeg-stdout".to_string())
            .spawn(move || {
                let mut bytes = Vec::new();
                let read = stdout.read_to_end(&mut bytes).map(|_| bytes);
                // The receiver is gone when the limit passed first.
                let _ = sender.send(read);
            });
        if let Err(err) = reader {
            kill_bounded(child);
            return Err(err);
        }
    }

    let Some(status) = wait_bounded(&mut child, limit) else {
        kill_bounded(child);
        return Ok(None);
    };
    // The child is gone, so its output is complete, unless something it
    // started still holds the pipe.
    match receiver.recv_timeout(
        deadline
            .saturating_duration_since(Instant::now())
            .max(WAIT_POLL),
    ) {
        Ok(bytes) => Ok(Some((status, bytes?))),
        Err(_) => Ok(None),
    }
}

/// Make writes to `fd` return `WouldBlock` instead of waiting. This changes
/// only our end of the pipe; ffmpeg's reads still block as usual.
fn set_nonblocking(fd: BorrowedFd<'_>) -> std::io::Result<()> {
    // SAFETY: `fd` is open for the length of the borrow, and these two `fcntl`
    // commands take and return plain integers.
    let result = unsafe {
        match libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) {
            -1 => -1,
            flags => libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK),
        }
    };
    if result == -1 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Wait until `fd` takes more bytes, its reader is gone, or `limit` passes.
/// Which of the three it was shows in the next write.
fn wait_writable(fd: BorrowedFd<'_>, limit: Duration) -> std::io::Result<()> {
    let mut poll = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLOUT,
        revents: 0,
    };
    let millis = i32::try_from(limit.as_millis()).unwrap_or(i32::MAX);
    // SAFETY: `poll` is one valid `pollfd` that outlives the call, and the
    // count says one.
    if unsafe { libc::poll(&mut poll, 1, millis) } == -1 {
        let err = std::io::Error::last_os_error();
        if err.kind() != ErrorKind::Interrupted {
            return Err(err);
        }
    }
    Ok(())
}

/// SIGINT to the child — ffmpeg's documented graceful stop.
///
/// Teaching note: `std::process::Child` can only `kill()` (SIGKILL), which
/// for ffmpeg means an unfinalized file. There is no std API for other
/// signals, so this is a one-line `libc::kill` — `libc` is already a
/// dependency (see its survey in `Cargo.toml`) and this adds nothing.
fn send_sigint(child: &Child) {
    let pid = match i32::try_from(child.id()) {
        Ok(pid) => pid,
        // A pid that doesn't fit in an `i32` cannot happen on Linux; the
        // no-panic rule still wants the fallible conversion answered.
        Err(_) => return,
    };
    // SAFETY: `kill` with a pid this process owns as a child, and a signal
    // constant. It cannot invalidate any Rust memory; the worst outcome is
    // `ESRCH` if the child was already reaped, which is ignored.
    unsafe {
        libc::kill(pid, libc::SIGINT);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The probe size must clear both constraint sets Stage 11 measured
    /// live — this is a regression guard on a value whose wrongness looks
    /// exactly like "this machine has no encoder".
    #[test]
    fn the_probe_size_clears_the_measured_hardware_minimums() {
        // hevc_vaapi: width 130-8192, height 128-4352.
        // h264_vaapi: width 128-4096, height 128-4096.
        // A `const` block so the check is a compile-time fact rather than a
        // runtime assertion clippy (correctly) calls pointless.
        const _: () = assert!(PROBE_SIZE >= 130 && PROBE_SIZE <= 4096);
        // Named here too, so the test's failure message would say what broke.
        assert_eq!(PROBE_SIZE, 256, "the measured-safe trial size");
    }

    #[test]
    fn render_nodes_are_sorted_and_only_render_nodes() {
        // Reads the real /dev/dri — a machine with no DRM at all (CI in a
        // container) legitimately returns an empty list, which is why this
        // asserts shape rather than content.
        let nodes = render_nodes();
        let mut sorted = nodes.clone();
        sorted.sort();
        assert_eq!(nodes, sorted, "enumeration must be deterministic");
        for node in &nodes {
            let name = node
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            assert!(name.starts_with("renderD"), "{name}");
        }
    }

    #[test]
    fn the_default_loglevel_is_quiet_but_overridable() {
        // Reads the process environment, never writes it — CLAUDE.md's
        // binding "never `std::env::set_var` in a test" rule.
        match std::env::var("MIDGARD_CAPTURE_FFMPEG_LOGLEVEL") {
            Ok(value) => assert_eq!(loglevel(), value),
            Err(_) => assert_eq!(loglevel(), "warning"),
        }
    }

    // -- an ffmpeg that stops responding -------------------------------

    /// Long enough to tell "gave up" from "waited for the fake to exit".
    const PROMPT: Duration = Duration::from_secs(5);

    const TEST_LIMITS: WriteLimits = WriteLimits {
        stall: Duration::from_millis(500),
        stop_grace: Duration::from_millis(200),
    };

    /// 1 MiB a frame, so one never fits in the 64 KiB pipe.
    const SIDE: u32 = 512;
    const FRAME: usize = (SIDE * SIDE * 4) as usize;

    /// Starts `body` as the recording's ffmpeg, writing to `dir/out.mkv`.
    fn fake_sink(dir: &fakes::TempDir, body: &str, limits: WriteLimits) -> FfmpegSink {
        let spec = RecordSpec {
            video: super::super::VideoSpec::new(SIDE, SIDE),
            audio: None,
            preset: EncodePreset::Av1,
            path: dir.path().join("out.mkv"),
        };
        let choice = EncoderChoice {
            encoder: VideoEncoder::LibSvtAv1,
            vaapi_device: None,
        };
        let stop = Arc::new(AtomicBool::new(false));
        FfmpegSink::spawn(&dir.program(body), &spec, choice, stop, limits).unwrap()
    }

    #[test]
    fn a_frame_ffmpeg_never_reads_is_given_up_and_reported() {
        let dir = fakes::TempDir::new("stall");
        let mut sink = fake_sink(&dir, "exec sleep 20", TEST_LIMITS);

        let started = Instant::now();
        let err = sink.write_video(&vec![0; FRAME]).unwrap_err();

        assert!(started.elapsed() < PROMPT, "took {:?}", started.elapsed());
        assert!(err.to_string().contains("stopped responding"), "{err}");
        assert!(sink.child.is_none(), "the stuck ffmpeg is gone");
        // The finish path must be quick too, and name the same cause.
        let err = Box::new(sink).finish().unwrap_err();
        assert!(started.elapsed() < PROMPT, "took {:?}", started.elapsed());
        assert!(err.to_string().contains("stopped responding"), "{err}");
    }

    #[test]
    fn a_slow_ffmpeg_that_keeps_reading_is_left_alone() {
        let dir = fakes::TempDir::new("slow");
        // 16 pieces, 0.1 s apart: far longer than the limit in total.
        let body = "for i in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16; do\n\
                    head -c 65536 >/dev/null; sleep 0.1; done\nexec cat >/dev/null";
        let limits = WriteLimits {
            stall: Duration::from_secs(1),
            ..TEST_LIMITS
        };
        let mut sink = fake_sink(&dir, body, limits);

        let started = Instant::now();
        sink.write_video(&vec![0; FRAME]).unwrap();
        assert!(started.elapsed() > limits.stall, "the test proves nothing");
    }

    #[test]
    fn a_stop_is_noticed_while_a_frame_is_being_written() {
        let dir = fakes::TempDir::new("stop");
        let limits = WriteLimits {
            stall: Duration::from_secs(60),
            ..TEST_LIMITS
        };
        let mut sink = fake_sink(&dir, "exec sleep 20", limits);
        let stop = Arc::clone(&sink.stop);
        let (frames_tx, frames) = std::sync::mpsc::channel();
        let (_control_tx, control) = std::sync::mpsc::channel();
        frames_tx
            .send(crate::capture::screencast::VideoFrame {
                width: SIDE,
                height: SIDE,
                bytes: vec![0; FRAME],
                sequence: 0,
                captured_at: Instant::now(),
            })
            .unwrap();

        let started = Instant::now();
        let stopper = std::thread::spawn({
            let stop = Arc::clone(&stop);
            move || {
                std::thread::sleep(Duration::from_millis(300));
                stop.store(true, Ordering::Release);
            }
        });
        let outcome = crate::modules::recorder::pump_frames(
            &frames,
            &control,
            &mut sink,
            &stop,
            &std::sync::atomic::AtomicU64::new(0),
            &super::super::NegotiatedGuard::new(super::super::VideoSpec::new(SIDE, SIDE)),
            None,
        );
        stopper.join().unwrap();

        assert!(started.elapsed() < PROMPT, "took {:?}", started.elapsed());
        assert_eq!(
            outcome,
            crate::modules::recorder::PumpOutcome::StopRequested
        );
    }

    #[test]
    fn a_frame_cut_short_is_the_last_thing_ffmpeg_gets() {
        let dir = fakes::TempDir::new("cut");
        // Takes one frame, stalls past the stop, then reads all there is.
        let body =
            format!("for out; do :; done\nhead -c {FRAME} >\"$out\"\nsleep 1\nexec cat >>\"$out\"");
        let mut sink = fake_sink(&dir, &body, TEST_LIMITS);
        sink.write_video(&vec![1; FRAME]).unwrap();
        sink.stop.store(true, Ordering::Release);

        let cut = sink.write_video(&vec![2; FRAME]).unwrap_err();
        assert!(matches!(cut, EncodeError::Interrupted), "{cut}");
        let refused = sink.write_video(&vec![3; FRAME]).unwrap_err();
        assert!(matches!(refused, EncodeError::Interrupted), "{refused}");

        let path = Box::new(sink).finish().unwrap();
        let taken = std::fs::read(path).unwrap();
        assert!(taken.len() > FRAME && taken.len() < 2 * FRAME);
        assert!(!taken.contains(&3), "a frame followed the cut one");
    }

    #[test]
    fn a_stop_still_lets_a_working_ffmpeg_have_the_closing_frame() {
        let dir = fakes::TempDir::new("closing");
        let body = "for out; do :; done\nexec cat >\"$out\"";
        let limits = WriteLimits {
            stop_grace: Duration::from_secs(5),
            ..TEST_LIMITS
        };
        let mut sink = fake_sink(&dir, body, limits);
        sink.stop.store(true, Ordering::Release);

        sink.write_video(&vec![1; FRAME]).unwrap();

        let path = Box::new(sink).finish().unwrap();
        assert_eq!(std::fs::metadata(path).unwrap().len(), FRAME as u64);
    }

    // -- finishing the file --------------------------------------------

    const TEST_FINISH: FinishLimits = FinishLimits {
        stall: Duration::from_millis(600),
        sigint_grace: Duration::from_millis(300),
        unwritten: Duration::from_secs(60),
        cpu: Duration::from_millis(30),
    };

    /// A shell script that ends like ffmpeg after `body`: status 255 if it got
    /// a SIGINT on the way, with the file complete.
    fn like_ffmpeg(body: &str) -> String {
        format!("s=0; trap 's=255' INT\nfor out; do :; done\n{body}\nexit $s")
    }

    #[test]
    fn an_ffmpeg_still_writing_is_never_interrupted_while_finishing() {
        let dir = fakes::TempDir::new("finishing");
        // Writes for far longer than every limit.
        let body = like_ffmpeg(
            "cat >/dev/null\nfor i in $(seq 30); do echo x >>\"$out\"; sleep 0.1; done\n\
             [ $s = 0 ] || echo interrupted >>\"$out\"",
        );
        let mut sink = fake_sink(&dir, &body, TEST_LIMITS);
        sink.finish_limits = TEST_FINISH;

        let started = Instant::now();
        let path = Box::new(sink).finish().unwrap();

        assert!(started.elapsed() > 2 * TEST_FINISH.stall);
        assert_eq!(std::fs::read_to_string(path).unwrap(), "x\n".repeat(30));
    }

    #[test]
    fn a_file_completed_after_sigint_is_reported_as_saved() {
        let dir = fakes::TempDir::new("recovered");
        // Silent past the stall limit, then finishes the file.
        let body = like_ffmpeg("cat >/dev/null; sleep 1\necho $s >\"$out\"");
        let mut sink = fake_sink(&dir, &body, TEST_LIMITS);
        sink.finish_limits = FinishLimits {
            sigint_grace: Duration::from_secs(2),
            ..TEST_FINISH
        };

        let path = Box::new(sink).finish().unwrap();

        assert_eq!(std::fs::read_to_string(path).unwrap(), "255\n");
    }

    #[test]
    fn a_write_error_after_sigint_is_still_an_error() {
        let dir = fakes::TempDir::new("trailer");
        let body = like_ffmpeg(
            "cat >/dev/null; sleep 1\necho x >\"$out\"\n\
             echo 'Error writing trailer: No space left on device' >&2",
        );
        let mut sink = fake_sink(&dir, &body, TEST_LIMITS);
        sink.finish_limits = FinishLimits {
            sigint_grace: Duration::from_secs(2),
            ..TEST_FINISH
        };

        let err = Box::new(sink).finish().unwrap_err();

        assert!(err.to_string().contains("No space left"), "{err}");
    }

    #[test]
    fn an_ffmpeg_whose_io_cannot_be_read_is_not_cut_off() {
        let dir = fakes::TempDir::new("no-io");
        let body = like_ffmpeg("cat >/dev/null; sleep 3\necho $s >\"$out\"");
        let mut sink = fake_sink(&dir, &body, TEST_LIMITS);
        sink.finish_limits = TEST_FINISH;
        sink.read_io = |_| None;

        let path = Box::new(sink).finish().unwrap();

        assert_eq!(std::fs::read_to_string(path).unwrap(), "0\n");
    }

    /// Busy for a few seconds without reading or writing anything.
    const SPIN: &str = "i=0; while [ $i -lt 3000000 ]; do i=$((i+1)); done";

    #[test]
    fn a_software_encoder_busy_without_io_is_not_cut_off() {
        let dir = fakes::TempDir::new("busy");
        let body = like_ffmpeg(&format!("cat >/dev/null; {SPIN}\necho $s >\"$out\""));
        let mut sink = fake_sink(&dir, &body, TEST_LIMITS);
        sink.finish_limits = TEST_FINISH;

        let started = Instant::now();
        let path = Box::new(sink).finish().unwrap();

        assert!(started.elapsed() > TEST_FINISH.stall + TEST_FINISH.sigint_grace);
        assert_eq!(std::fs::read_to_string(path).unwrap(), "0\n");
    }

    #[test]
    fn cpu_time_does_not_excuse_a_hardware_encoder() {
        let dir = fakes::TempDir::new("spinning");
        let body = format!("trap '' INT; cat >/dev/null; {SPIN}; {SPIN}; {SPIN}");
        let mut sink = fake_sink(&dir, &body, TEST_LIMITS);
        sink.finish_limits = TEST_FINISH;
        sink.cpu_counts = false;

        let err = Box::new(sink).finish().unwrap_err();

        assert!(err.to_string().contains("stopped responding"), "{err}");
    }

    #[test]
    fn an_ffmpeg_that_moves_but_never_writes_the_file_is_ended() {
        let dir = fakes::TempDir::new("trickle");
        let body = "trap '' INT; cat >/dev/null\n\
                    for i in $(seq 200); do echo x >/dev/null; sleep 0.1; done";
        let mut sink = fake_sink(&dir, body, TEST_LIMITS);
        sink.finish_limits = FinishLimits {
            unwritten: Duration::from_secs(1),
            ..TEST_FINISH
        };

        let started = Instant::now();
        let err = Box::new(sink).finish().unwrap_err();

        assert!(started.elapsed() < PROMPT, "took {:?}", started.elapsed());
        assert!(err.to_string().contains("stopped responding"), "{err}");
    }

    /// Finish `sink` while the clock of a quit runs, and insist that the
    /// result is in before the clock runs out.
    fn finish_during_a_quit(sink: FfmpegSink) -> Result<PathBuf, EncodeError> {
        use crate::shutdown::{wait_while_moving, Activity, Limits};

        let beats = sink.finishing.clone();
        let finish = std::thread::spawn(move || Box::new(sink).finish());
        let limits = Limits {
            recording: TEST_FINISH.stall + TEST_FINISH.sigint_grace + Duration::from_millis(500),
            other: Duration::ZERO,
        };
        wait_while_moving(limits, || Activity {
            recording: !finish.is_finished(),
            finishing: beats.count(),
        });
        assert!(finish.is_finished(), "the quit cut the recording off");
        finish.join().unwrap()
    }

    #[test]
    fn a_quit_waits_for_a_file_whose_ffmpeg_hides_its_io() {
        let dir = fakes::TempDir::new("quit-no-io");
        let body = like_ffmpeg("cat >/dev/null; sleep 3\necho $s >\"$out\"");
        let mut sink = fake_sink(&dir, &body, TEST_LIMITS);
        sink.finish_limits = TEST_FINISH;
        sink.read_io = |_| None;

        let path = finish_during_a_quit(sink).unwrap();

        assert_eq!(std::fs::read_to_string(path).unwrap(), "0\n");
    }

    #[test]
    fn a_quit_waits_for_a_software_encoder_busy_without_io() {
        let dir = fakes::TempDir::new("quit-busy");
        // Busy by the clock and not by a count, which takes a minute on a
        // loaded machine.
        let body = like_ffmpeg(
            "cat >/dev/null; trap 'done=1' USR1; (sleep 3; kill -USR1 $$) &\n\
             while [ -z \"$done\" ]; do :; done\necho $s >\"$out\"",
        );
        let mut sink = fake_sink(&dir, &body, TEST_LIMITS);
        sink.finish_limits = TEST_FINISH;

        let path = finish_during_a_quit(sink).unwrap();

        assert_eq!(std::fs::read_to_string(path).unwrap(), "0\n");
    }

    #[test]
    fn a_quit_waits_for_a_file_still_being_written() {
        let dir = fakes::TempDir::new("quit-writing");
        let body = like_ffmpeg(
            "cat >/dev/null\nfor i in $(seq 30); do echo x >>\"$out\"; sleep 0.1; done",
        );
        let mut sink = fake_sink(&dir, &body, TEST_LIMITS);
        sink.finish_limits = TEST_FINISH;

        let path = finish_during_a_quit(sink).unwrap();

        assert_eq!(std::fs::read_to_string(path).unwrap(), "x\n".repeat(30));
    }

    #[test]
    fn a_stuck_ffmpeg_is_reported_before_a_quit_gives_up() {
        let dir = fakes::TempDir::new("quit-stuck");
        let mut sink = fake_sink(&dir, "trap '' INT\nexec sleep 20", TEST_LIMITS);
        sink.finish_limits = TEST_FINISH;

        let err = finish_during_a_quit(sink).unwrap_err();

        assert!(err.to_string().contains("stopped responding"), "{err}");
    }

    #[test]
    fn an_ffmpeg_older_than_8_is_refused_for_mp4_by_name() {
        let dir = fakes::TempDir::new("old");
        let old = dir.program("echo '     faststart  E..  Run a second pass'");
        let new = dir.program("echo '     hybrid_fragmented  E..  For recoverability'");

        let err = ensure_recoverable_mp4(&old, PROMPT).unwrap_err();
        assert!(err.to_string().contains("ffmpeg 8.0 or newer"), "{err}");
        ensure_recoverable_mp4(&new, PROMPT).unwrap();
    }

    #[test]
    fn an_ffmpeg_stuck_before_the_stop_is_reported_as_not_responding() {
        let dir = fakes::TempDir::new("stuck-stop");
        let mut sink = fake_sink(&dir, "trap '' INT\nexec sleep 20", TEST_LIMITS);
        sink.finish_limits = TEST_FINISH;
        sink.stop.store(true, Ordering::Release);
        let cut = sink.write_video(&vec![0; FRAME]).unwrap_err();
        assert!(matches!(cut, EncodeError::Interrupted), "{cut}");

        let started = Instant::now();
        let err = Box::new(sink).finish().unwrap_err();

        assert!(started.elapsed() < PROMPT, "took {:?}", started.elapsed());
        assert!(err.to_string().contains("stopped responding"), "{err}");
    }

    #[test]
    fn a_stuck_ffmpeg_ends_within_about_fifteen_seconds_of_a_stop() {
        // A stuck ffmpeg neither reads, writes nor uses the CPU.
        let worst =
            WRITE_LIMITS.stop_grace + FINISH_LIMITS.stall + FINISH_LIMITS.sigint_grace + KILL_WAIT;
        assert!(worst <= Duration::from_secs(17), "{worst:?}");
    }

    /// A real ffmpeg with the recording's own MP4 options, fed generated
    /// frames and encoding on the CPU.
    #[test]
    fn an_mp4_cut_off_by_a_killed_ffmpeg_still_decodes() {
        if let Err(err) = ensure_recoverable_mp4(Path::new("ffmpeg"), ANSWER_WAIT) {
            eprintln!("skipped: {err}");
            return;
        }
        let dir = fakes::TempDir::new("mp4");

        for kill in [true, false] {
            let path = dir.path().join(format!("kill-{kill}.mp4"));
            record_generated(&path, kill);

            // A cut file may end inside a packet, which only the finished one
            // is not allowed to.
            let strict: &[&str] = if kill { &[] } else { &["-xerror"] };
            let (status, frames) = output_bounded(
                Command::new("ffmpeg")
                    .args(["-v", "error"])
                    .args(strict)
                    .arg("-i")
                    .arg(&path)
                    .args(["-f", "framemd5", "-"]),
                PROBE_TIMEOUT,
            )
            .unwrap()
            .unwrap();
            let decoded = String::from_utf8_lossy(&frames)
                .lines()
                .filter(|line| !line.starts_with('#'))
                .count();
            assert!(kill || status.success(), "the finished file: {status}");
            // 3 s at 20 frames a second; the last fragment may be lost.
            assert!(decoded >= 20, "kill={kill}: {decoded} frames");
        }
    }

    fn record_generated(path: &Path, kill: bool) {
        let spec = RecordSpec {
            video: super::super::VideoSpec::new(SIDE, SIDE),
            audio: None,
            preset: EncodePreset::H264,
            path: path.to_path_buf(),
        };
        let choice = EncoderChoice {
            encoder: VideoEncoder::LibSvtAv1,
            vaapi_device: None,
        };
        // ffmpeg's own MPEG-4 encoder in place of the preset's: every build
        // has it, and it holds no frames back.
        let mut args = ffmpeg_args(&spec, &choice, "error");
        let codec = args.iter().position(|arg| arg == "-c:v").unwrap();
        let end = args.iter().position(|arg| arg == "-g").unwrap();
        args.splice(codec + 1..end, ["mpeg4".into()]);

        let mut child = Command::new("ffmpeg")
            .args(&args)
            .stdin(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let mut frame = vec![0; FRAME];
        for number in 0..60u8 {
            frame.fill(number * 4);
            stdin.write_all(&frame).unwrap();
            std::thread::sleep(Duration::from_millis(50));
        }
        if kill {
            child.kill().unwrap();
            child.wait().unwrap();
        } else {
            drop(stdin);
            let status = wait_bounded(&mut child, PROBE_TIMEOUT).unwrap();
            assert!(status.success(), "{status}");
        }
    }

    #[test]
    fn a_version_question_without_an_answer_is_not_a_missing_ffmpeg() {
        let dir = fakes::TempDir::new("version");
        let limit = Duration::from_millis(300);

        let started = Instant::now();
        let err = ffmpeg_runs(&dir.program("exec sleep 20"), limit).unwrap_err();
        assert!(started.elapsed() < PROMPT, "took {:?}", started.elapsed());
        assert!(err.to_string().contains("stopped responding"), "{err}");

        // The same check once ffmpeg answers again, or is not there at all.
        assert!(ffmpeg_runs(&dir.program("exit 0"), PROMPT).unwrap());
        assert!(!ffmpeg_runs(&dir.path().join("nothing"), PROMPT).unwrap());
    }
}

/// Programs that stand in for ffmpeg, for tests here and in `audio`.
#[cfg(test)]
pub(crate) mod fakes {
    use super::*;
    use std::sync::atomic::AtomicU32;

    /// A directory of its own, removed when the test ends.
    pub(crate) struct TempDir(PathBuf);

    impl TempDir {
        pub(crate) fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("skuggsja-ffmpeg-{name}-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        pub(crate) fn path(&self) -> &Path {
            &self.0
        }

        /// An executable shell script with `body`.
        ///
        /// Written by a child process, not by this one: another test's `fork`
        /// could inherit a descriptor still open for writing, and running the
        /// script would then fail with "Text file busy".
        pub(crate) fn program(&self, body: &str) -> PathBuf {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let path = self
                .0
                .join(format!("fake-{}", NEXT.fetch_add(1, Ordering::Relaxed)));
            let status = Command::new("/bin/sh")
                .args([
                    "-c",
                    r#"printf '#!/bin/sh\n%s\n' "$1" >"$2" && chmod +x "$2""#,
                ])
                .args(["sh", body])
                .arg(&path)
                .status()
                .unwrap();
            assert!(status.success());
            path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}
