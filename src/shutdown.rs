//! How the daemon ends: what it waits for, and for how long.
//!
//! A quit does these things in this order:
//!
//! 1. [`enforce_limit`] tells a running recording to stop and starts the
//!    clock. It runs before the event loop hears of the quit, so a loop that
//!    is stuck cannot keep the process alive.
//! 2. `Daemon::update` cancels an open selection and takes every surface but
//!    the click-through flash off the screen. The keyboard is free again from
//!    here on, whatever the rest takes.
//! 3. [`finished`] waits for the surfaces, then for the recording to be saved
//!    and announced. Then the event loop exits.
//!
//! The clock is a plain thread and not a task, because what gets stuck may be
//! the runtime itself: dropping it waits, without a limit, for every
//! `spawn_blocking` call that is still running.

use std::time::{Duration, Instant};

use iced::futures::channel::mpsc;
use iced::futures::StreamExt;

use crate::dbus::{lock_recorder, stop_for_quit, SharedRecorder};
use crate::shutter::CLEAR_LIMIT;

/// How long a quit may take. A parameter so the tests do not have to wait.
#[derive(Debug, Clone, Copy)]
struct Limits {
    /// While a recording is being saved: the time in which ffmpeg neither read
    /// nor wrote anything. There is no limit on a file that is still being
    /// written. Long enough for the encoder's own, gentler limits to come
    /// first (`encode::ffmpeg_cli`).
    recording: Duration,
    /// For everything else, such as a screenshot that is still being encoded.
    other: Duration,
}

const LIMITS: Limits = Limits {
    recording: Duration::from_secs(15),
    other: Duration::from_secs(5),
};

const POLL: Duration = Duration::from_millis(100);

/// Between the last answer to a D-Bus caller and the end of the connection.
/// zbus sends a reply from a task of its own and does not say when it is out.
const REPLY_GRACE: Duration = Duration::from_millis(100);

/// Stop a running recording, and end the process if quitting gets stuck.
///
/// Call it for every quit, before the event loop is told.
pub(crate) fn enforce_limit(recorder: &SharedRecorder) {
    stop_for_quit(recorder);

    let recorder = recorder.clone();
    let clock = std::thread::Builder::new()
        .name("quit-limit".to_string())
        .spawn(move || {
            wait_while_moving(LIMITS, || Activity::now(&recorder));
            eprintln!("skuggsja: daemon: quitting is stuck — ending the process");
            for child in children_named("ffmpeg") {
                child.kill();
            }
            // SAFETY: `_exit` takes a plain integer and does not return.
            // `std::process::exit` would run the exit handlers of the graphics
            // libraries, which can get stuck too.
            unsafe { libc::_exit(1) }
        });
    if let Err(err) = clock {
        eprintln!("skuggsja: daemon: quitting without a time limit: {err}");
    }
}

/// Wait until the removed surfaces are gone (`surfaces` answers, or
/// [`CLEAR_LIMIT`] passes) and the recording is saved and announced.
///
/// The recording has no limit here; [`enforce_limit`] is the only one.
pub(crate) async fn finished(recorder: SharedRecorder, mut surfaces: mpsc::Receiver<usize>) {
    let _ = tokio::time::timeout(CLEAR_LIMIT, surfaces.next()).await;
    while !lock_recorder(&recorder).is_settled() {
        tokio::time::sleep(POLL).await;
    }
    tokio::time::sleep(REPLY_GRACE).await;
}

/// What the clock looks at. Any difference between two looks is progress.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Activity {
    recording: bool,
    /// The I/O counters of each ffmpeg.
    encoders: Vec<(libc::pid_t, String)>,
}

impl Activity {
    fn now(recorder: &SharedRecorder) -> Self {
        let recording = !lock_recorder(recorder).is_settled();
        let encoders = if recording {
            children_named("ffmpeg")
                .into_iter()
                .map(|child| (child.0, child.io_counters()))
                .collect()
        } else {
            Vec::new()
        };
        Self {
            recording,
            encoders,
        }
    }
}

/// Return once `look` has shown the same thing for the limit that applies.
fn wait_while_moving(limits: Limits, mut look: impl FnMut() -> Activity) {
    let mut seen = look();
    let mut since = Instant::now();
    loop {
        let limit = if seen.recording {
            limits.recording
        } else {
            limits.other
        };
        if since.elapsed() >= limit {
            return;
        }
        std::thread::sleep(POLL.min(limit));
        let now = look();
        if now != seen {
            seen = now;
            since = Instant::now();
        }
    }
}

/// A child process of the daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ChildProcess(libc::pid_t);

impl ChildProcess {
    /// Empty when the kernel will not say, which counts as no progress.
    fn io_counters(self) -> String {
        std::fs::read_to_string(format!("/proc/{}/io", self.0)).unwrap_or_default()
    }

    fn kill(self) {
        // SAFETY: `kill` takes plain integers. The process was a child of ours
        // a moment ago.
        unsafe {
            libc::kill(self.0, libc::SIGKILL);
        }
    }
}

/// The running children of this process with the program name `name`. The
/// daemon also starts app windows, and those must outlive it.
fn children_named(name: &str) -> Vec<ChildProcess> {
    let Ok(processes) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut children: Vec<_> = processes
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
        .filter(|pid: &libc::pid_t| {
            std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .is_ok_and(|stat| is_child(&stat, name, std::process::id()))
        })
        .collect();
    children.sort_unstable();
    children.into_iter().map(ChildProcess).collect()
}

/// Read a `/proc/<pid>/stat` line, `pid (name) state parent ...`. The name can
/// itself contain spaces and brackets.
fn is_child(stat: &str, name: &str, parent: u32) -> bool {
    let Some((_, rest)) = stat.split_once('(') else {
        return false;
    };
    let Some((its_name, rest)) = rest.rsplit_once(") ") else {
        return false;
    };
    let mut fields = rest.split(' ');
    let state = fields.next();
    its_name == name
        && state != Some("Z")
        && fields.next().and_then(|field| field.parse().ok()) == Some(parent)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::screencast::fakes::PATIENCE;
    use crate::encode::ffmpeg_cli::fakes::TempDir;

    const SHORT: Limits = Limits {
        recording: Duration::from_millis(400),
        other: Duration::from_millis(50),
    };

    fn activity(recording: bool, counter: u32) -> Activity {
        Activity {
            recording,
            encoders: vec![(1, counter.to_string())],
        }
    }

    #[test]
    fn a_recording_that_stops_moving_runs_into_the_limit() {
        let started = Instant::now();
        wait_while_moving(SHORT, || activity(true, 0));
        assert!(started.elapsed() >= SHORT.recording);
    }

    #[test]
    fn a_recording_still_being_written_is_not_cut_off() {
        let started = Instant::now();
        let writing = SHORT.recording * 4;
        let mut counter = 0;
        wait_while_moving(SHORT, || {
            if started.elapsed() < writing {
                counter += 1;
            }
            activity(true, counter)
        });
        assert!(started.elapsed() >= writing + SHORT.recording / 2);
    }

    #[test]
    fn without_a_recording_the_shorter_limit_applies() {
        let started = Instant::now();
        wait_while_moving(SHORT, || activity(false, 0));
        assert!(started.elapsed() < SHORT.recording);
    }

    #[test]
    fn only_our_own_children_with_the_name_are_found_and_killed() {
        let dir = TempDir::new("quit");
        let program = dir.program("read -r line; sleep 0; read -r line");
        let mut child = std::process::Command::new(&program)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let name = program.file_name().unwrap().to_str().unwrap();
        let pid = libc::pid_t::try_from(child.id()).unwrap();

        let deadline = Instant::now() + PATIENCE;
        while children_named(name).is_empty() {
            assert!(Instant::now() < deadline, "the child was never found");
            std::thread::sleep(Duration::from_millis(5));
        }
        let found = children_named(name);
        assert_eq!(found, [ChildProcess(pid)]);
        assert!(!found[0].io_counters().is_empty());
        assert!(children_named("no-such-program").is_empty());

        found[0].kill();
        assert!(!child.wait().unwrap().success());
        assert!(children_named(name).is_empty());
    }

    #[test]
    fn a_process_line_is_read_past_an_awkward_name() {
        assert!(is_child("7 (ffmpeg) S 42 7 7", "ffmpeg", 42));
        assert!(is_child("7 (a) S 1 (b) R 42 7", "a) S 1 (b", 42));
        assert!(!is_child("7 (ffmpeg) S 43 7 7", "ffmpeg", 42));
        assert!(!is_child("7 (ffmpeg) Z 42 7 7", "ffmpeg", 42));
        assert!(!is_child("7 (skuggsja) S 42 7 7", "ffmpeg", 42));
        assert!(!is_child("", "ffmpeg", 42));
    }

    #[tokio::test(start_paused = true)]
    async fn the_exit_waits_for_the_surfaces_and_then_for_the_recording() {
        let recorder = SharedRecorder::default();
        lock_recorder(&recorder)
            .begin_start(Instant::now())
            .unwrap();
        let (mut gone, surfaces) = mpsc::channel(1);
        let quit = tokio::spawn(finished(recorder.clone(), surfaces));

        gone.try_send(1).unwrap();
        tokio::time::sleep(Duration::from_secs(3600)).await;
        assert!(!quit.is_finished(), "the recording is not saved yet");

        lock_recorder(&recorder).start_failed("stopped");
        tokio::time::timeout(Duration::from_secs(1), quit)
            .await
            .expect("nothing is left to wait for")
            .unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn the_exit_waits_for_a_surface_and_not_for_ever() {
        let (gone, surfaces) = mpsc::channel(1);
        let started = tokio::time::Instant::now();
        finished(SharedRecorder::default(), surfaces).await;
        assert!(started.elapsed() >= CLEAR_LIMIT);
        drop(gone);
    }
}
