# Review of the capture and recording core

**Date:** 2026-12-28. **Code reviewed:** commit `5ec85e9`; every line number
below refers to it. **Scope:** `src/capture/`, `src/encode/`, `src/audio.rs`,
`src/modules/recorder.rs`, and the parts of `src/dbus.rs`, `src/storage.rs` and
`src/main.rs` that start, stop and save what those files produce.

`dev` has since gained #29 and #30. They change a few lines in these files, and none
of those changes affects a finding, but some line numbers have moved.

This is a written review only. No source file was changed and nothing here has
been fixed.

The core is careful code. It has no `unwrap`, `expect` or `panic!` outside its
tests, its stop and start rules are sound, and a dead encoder is noticed and
reaped. The problems are at the edges, where something outside the process goes
wrong: the compositor ends the cast, ffmpeg stops reading, a disk is slow, or two
screenshots land in the same second. Five of those hang the recorder or lose a
file, and should be fixed before the first release.

Limits already written down in `AGENTS.md` and `docs/CAPTURE-RESEARCH.md` are not
repeated as findings. That covers the audio drift inside a recording, the end of a
recording when its window is resized, and recordings having no history row.

## How the evidence was gathered

Each finding says which of these backs it.

- **Reproduced, private PipeWire.** The crate's own `PipeWireStream` and
  `pump_frames`, run against a second PipeWire and WirePlumber with their own
  runtime directory and no hardware access. A small C program played niri's part:
  a BGRx, LINEAR video node whose "dmabufs" were memfds.
- **Reproduced, ffmpeg.** The crate's own `FfmpegSink`, driving either the real
  ffmpeg 9.1 or a fake `ffmpeg` script that hangs or prints chosen bytes.
- **Reproduced, unit.** A throwaway test calling the crate's own function.
- **Trace.** Reading the code path, with no run behind it.

The throwaway tests lived in a copy of the crate outside the repository. Versions:
PipeWire 1.6.12, WirePlumber 0.5.21, niri 26.04.

**What was not tested.** No recording was made of the real screen or microphone,
and a nested niri serves no screencast interface. So niri's side of a cast ending
is modelled, not observed: the fake node disconnects its stream, which is what
niri is expected to do. No whole daemon was run either. M2 in particular joins two
reproduced halves with a trace.

## Summary

| #   | Severity   | Finding                                                                        | Evidence                             |
| --- | ---------- | ------------------------------------------------------------------------------ | ------------------------------------ |
| M1  | Must fix   | When the cast ends, the recording can carry on, or switch to another source    | Reproduced, private PipeWire         |
| M2  | Must fix   | Quitting the daemon during a recording can hang it, with ffmpeg still running  | Parts reproduced, whole path traced  |
| M3  | Must fix   | An ffmpeg that stops responding wedges the recorder until the daemon is killed | Reproduced, ffmpeg                   |
| M4  | Must fix   | Stopping a long MP4 recording can destroy it                                   | Reproduced, ffmpeg                   |
| M5  | Must fix   | Two screenshots in the same second can overwrite each other                    | Reproduced, unit                     |
| S1  | Should fix | Frame and control callbacks share state from two threads without a lock        | Reproduced (threads), trace (effect) |
| S2  | Should fix | A failed log write inside a PipeWire callback aborts the daemon                | Reproduced, private PipeWire         |
| S3  | Should fix | A fatal stream error is reported as a normal end                               | Reproduced, private PipeWire         |
| S4  | Should fix | A full disk is detected, but the message blames something else                 | Reproduced, ffmpeg                   |
| S5  | Should fix | Regions on a rotated output are cut short or refused                           | Reproduced, unit                     |
| S6  | Should fix | Small regions cannot be recorded with the default preset                       | Reproduced, ffmpeg                   |
| N1–N11 | Note    | Smaller points                                                              | See each                             |

## Must fix

### M1. When the cast ends, the recording can carry on, or switch to another source

**Where:** `src/capture/screencast.rs:1090-1099` (`state_changed`),
`src/capture/screencast.rs:1153-1160` (the connect flags),
`src/capture/screencast.rs:636` (`CastSession::closed`),
`src/dbus.rs:1142-1186` (the recording tasks).

**How it fails.** The compositor ends a cast when the recorded window closes or the
output is unplugged. Nothing in a live recording listens for that:

- `CastSession::closed()` has one caller, `close()`, which runs after the pump has
  already returned. The `Closed` signal is received and never read.
- `state_changed` only reacts to `StreamState::Error`. A vanished node leaves the
  stream in `Paused`; a dead PipeWire daemon leaves it in `Unconnected`. Neither
  ends the loop.
- The stream connects with `AUTOCONNECT` and without `DONT_RECONNECT`, so the
  session manager is free to attach it to a different video source.

What happens next depends on what other video sources exist. All four were run:

| Situation                                      | Result                                                                                       |
| ---------------------------------------------- | -------------------------------------------------------------------------------------------- |
| No other video source                          | Stream goes to `Paused`. The pump was still running 11 s later and ended only when told to stop |
| A camera-like source (YUY2)                    | Relinked, no common format, stream error, recording ends (see S3)                            |
| A second BGRx source of the same size          | **Relinked, and its frames were written into the same recording**, 450 frames with no error  |
| The PipeWire daemon killed                     | Stream goes to `Unconnected`. The pump ran on until told to stop                             |

So on a machine with a webcam this usually looks fine by accident. On one without,
the daemon keeps saying it is recording. With `--audio mic` ffmpeg opens the
microphone itself, so it keeps recording the microphone too. The third row needs
a second matching cast, for example another program sharing the same output, and
then puts content in the file that the user did not choose.

**Fix sketch.**

1. Add `StreamFlags::DONT_RECONNECT` to the connect flags. This was tried: with it,
   both the first and third rows end within a second of the cast closing, with
   `Error("target not found")`.
2. Treat a move to `Unconnected` as an end and quit the loop. Do not do this for
   `Paused`, which also happens during a normal renegotiation.
3. In the supervisor, `select!` between the pump and `closed_signals.next()`, and
   set the stop flag when the session closes. This does not depend on the session
   manager, so it is the part that makes the behaviour certain.
4. Decide whether an ended cast is a clean finish. If it is, map this error to
   `StreamEnded` so the closing frame is still written.

### M2. Quitting the daemon during a recording can hang it, with ffmpeg still running

**Where:** `src/main.rs:788-797` (`Message::Shutdown`), `src/dbus.rs:1142` (the pump
on the blocking pool).

**How it fails.** The tray's "Quit daemon", SIGTERM and SIGINT all go straight to
`iced::exit()`. None of them sets the recording's stop flag. iced's executor is a
plain `tokio::runtime::Runtime`, and dropping one waits without a time limit for
running `spawn_blocking` work. The pump is such work and only returns when it is
told to stop or its stream ends.

On exit the supervisor task is cancelled, the D-Bus connection goes away and the
compositor closes the cast. If that ends the stream, as it does by accident with a
webcam, the daemon exits. If it does not (M1, first row), the process stays: no
bus name, no tray item, no way to stop it but a kill, and ffmpeg still running with
any microphone input open.

Even when it does exit, nobody is left to report the saved path or a failure.

**Evidence.** Reproduced separately: the pump outliving its cast (M1), and a tokio
runtime that had not finished dropping after 30 s with `pump_frames` on its
blocking pool. The path from `iced::exit()` to that drop is a trace through
`iced_layershell` 0.19.1 and tokio 1.53.1. An earlier live check recorded in
`AGENTS.md` saw a clean quit during a recording, on a machine with webcams, which
fits the second row of M1's table.

**Fix sketch.** On `Message::Shutdown`, if the recorder is active, return a `Task`
that awaits `dbus::stop_recording_now` with a time limit, and call `iced::exit()`
when it resolves. Fixing M1 and M3 removes the indefinite case, but this is still
needed for the recording to be finished and announced properly.

### M3. An ffmpeg that stops responding wedges the recorder until the daemon is killed

**Where:** `src/encode/ffmpeg_cli.rs:432` (`write_all`), `src/audio.rs:437-441`
(`list_devices`), `src/encode/ffmpeg_cli.rs:101-108` (`ffmpeg -version`).

**How it fails.** The finish path and the encoder probe both have time limits. These
three calls do not.

- **Writing a frame.** The pipe holds 64 KiB and a 2560×1600 frame is 16 MB, so
  every write waits for ffmpeg to read. If ffmpeg is alive but stuck (a GPU hang, a
  network or USB save directory that stalls, a sound server that does not answer),
  `write_all` never returns. `pump_until_done` checks the stop flag and the
  encoder's health only between writes, so neither is reached. `StopRecording`
  waits forever, the next one says "already stopping", and a new start is refused.
- **The first frame** is written the same way during start-up (`src/dbus.rs:1064`).
  The recorder then stays in `Starting`: a stop is accepted and has no effect.
- **Listing audio devices** uses `Command::output()`, before there is a recording to
  stop. The result is the same stuck `Starting`.

PipeWire itself is not blocked: its thread keeps dropping frames, as designed.

**Evidence.** With an `ffmpeg` that never reads its input, the pump had not returned
60 s after its stop flag was set. With one that never exits, `query_devices` had
not returned after 30 s.

**Fix sketch.** Put ffmpeg's stdin in non-blocking mode and write in a loop that
polls for writability in short steps, checking the stop flag, the child's health
and an overall limit each time (10 s without progress is generous). On the limit,
kill the child and return an error that says the encoder stopped responding. A
frame cut short by a stop must end the stream there, never be followed by another
frame. Give the two short commands the existing `wait_bounded` treatment, reading
stdout on a thread, and treat a timeout as "no devices", which already degrades to
video only.

### M4. Stopping a long MP4 recording can destroy it

**Where:** `src/encode/ffmpeg_cli.rs:65-68` (`FINISH_WAIT`, `SIGINT_WAIT`),
`src/encode/ffmpeg_cli.rs:493-514` (`finish`), `src/encode/mod.rs:765-769`
(`+faststart`).

**How it fails.** The `h264` preset writes MP4 with `+faststart`. After the last
frame, ffmpeg moves the whole file along to make room for the index and only then
writes the index. `finish` allows 30 s, sends SIGINT, allows 10 s more, then sends
SIGKILL. ffmpeg does not stop for SIGINT during this step. Killed there, the file
has no index and no player can open it, however long the recording was.

The time needed grows with the file, and the limit does not. At the 20 Mbit/s the
preset asks for, an hour is about 9 GB, which has to be read and written again in
40 s. That needs about 225 MB/s in each direction at once, more than a hard disk,
most USB drives or a network share can do. On a 50 MB/s target the limit is reached
at about 2 GB, or 13 minutes.

**Evidence.** Real ffmpeg with the crate's own arguments (using the software AV1
encoder to stay off the GPU) and an 8 s recording. Reads of the output file were
slowed with a preload shim to stand in for a slow disk. `finish` logged "ffmpeg
ignored SIGINT" and killed it after 40.1 s. `ffprobe` then said `moov atom not
found` on a 7 MB file. The same run at normal speed finished in 0.3 s and played.

**Fix sketch.** Do not kill on a fixed clock while ffmpeg is making progress. Poll
the child's `/proc/<pid>/io` counters, restart the limit whenever they move, and
kill only after a long time with no change. Better, remove the risk: drop
`+faststart`, which only helps streaming over HTTP, or write a fragmented MP4 so a
file that is cut short still plays. Any other ffmpeg death during an MP4 recording
has the same all-or-nothing result, so the second form fixes more.

### M5. Two screenshots in the same second can overwrite each other

**Where:** `src/storage.rs:218` (name chosen), `src/storage.rs:243` (file written),
`src/storage.rs:520-537` (`unique_stem_among`), `src/storage.rs:565` (`rename`).

**How it fails.** The name has one-second resolution. `unique_stem` checks that it is
free, then the image is encoded, and only then does the file appear. Nothing
reserves the name in between. `rename` replaces an existing file without a word. The
bus server runs each call on its own task, so a second `Screenshot` during that time
picks the same name. Both callers are told the same path, both see a success toast,
and the first picture is gone.

Double-pressing or holding the screenshot key is enough. Two `--no-daemon` shots
from a script can do it as well, since they are separate processes.

**Evidence.** Two calls to `save_capture_indexing_to` 100 ms apart, with different
2560×1600 pictures and the default WebP format, both returned
`Screenshot_2026-12-28_08-46-36.webp`. One file was on disk. In the other runs the
two calls fell in different seconds, or the first had finished, and both files
survived. Each large save took about 2 s, in a debug build on a busy machine; a
release build has a shorter window, not none.

**Fix sketch.** Reserve the name atomically. Either create the final path with
`OpenOptions::create_new(true)` when choosing it and move on to the next suffix on
`AlreadyExists`, or finish with `hard_link` of the temporary file, which fails when
the target exists, and retry with the next suffix. The temporary name needs the
same care: today both writers also share one `.part` file. An in-process lock is
not enough because of `--no-daemon`. A failed save must remove its reservation.

## Should fix

### S1. Frame and control callbacks share state from two threads without a lock

**Where:** `src/capture/screencast.rs:1158` (`RT_PROCESS`),
`src/capture/screencast.rs:1088-1115` (the listener), `src/capture/screencast.rs:971`
(`StreamState`).

**How it fails.** `RT_PROCESS` makes PipeWire call `process` from its data thread.
`state_changed`, `param_changed` and `remove_buffer` run on the main loop thread.
All four get `&mut StreamState`, and `pipewire-rs` passes that reference with no
lock and no `Send` check. The module's own notes assume a single thread. If
`mappings.clear()` or `mappings.remove()` ran during a frame copy, the copy would
read unmapped memory and the daemon would crash.

PipeWire appears to prevent the worst case in practice: it pauses the stream before
it takes buffers away. In 312 frames and 500 forced renegotiations, none of the
control callbacks was seen to start while `process` was running. So this is a
promise the code does not keep rather than a crash that was observed.

The same flag also has a documented condition that is not met: the callback must be
safe for a realtime thread. This one allocates and zeroes 16 MB, may call `mmap`,
and logs.

**Evidence.** Thread ids printed from the callbacks: `param_changed` and
`remove_buffer` on one, `process` on another, in every run.

**Fix sketch.** Remove `RT_PROCESS`. PipeWire then calls `process` on the main loop
thread and the module's notes become true. Check the frame rate on a real cast
afterwards. If the flag is ever needed, the state shared with `process` has to move
behind something realtime-safe.

### S2. A failed log write inside a PipeWire callback aborts the daemon

**Where:** `src/capture/screencast.rs:1093`, `:1392`, `:1491`.

**How it fails.** `eprintln!` panics when stderr cannot be written, for example when
the program reading a pipe has gone. A panic cannot leave a C callback, so Rust
aborts the whole process. The recording, the tray item and the screenshot key all
go with it, and the file is not finished cleanly by the daemon.

The same panic elsewhere in the core only loses one task, but the ffmpeg log thread
(`src/encode/ffmpeg_cli.rs:586`) is one of those places, and N2 describes what its
death does. A daemon started by the command line has `/dev/null` for stderr and is
safe; one started from a terminal pipeline or a wrapper script is not.

**Evidence.** Seen three times when the log was piped into `head`: exit status 134,
with a backtrace from the panic through `panic_cannot_unwind` into
`libpipewire`.

**Fix sketch.** Replace `eprintln!` with a small logging macro that uses `writeln!`
and ignores the result, across the daemon. Callbacks could also send their messages
over the control channel, which keeps I/O out of them.

### S3. A fatal stream error is reported as a normal end

**Where:** `src/modules/recorder.rs:457`, `src/capture/screencast.rs:1094-1096`.

**How it fails.** On a stream error the PipeWire thread sends `CastControl::Error`,
then quits, which drops the frame sender. The pump is normally waiting on the frame
channel, sees it disconnect and returns `StreamEnded` at once. It never goes back to
read the control channel, where the reason is waiting. `StreamEnded` counts as
clean, so the user gets a "Recording saved" toast for a recording that broke off on
its own.

**Evidence.** In M1's second run the stream reported `Error("no more input
formats")` and the pump returned `StreamEnded`.

**Fix sketch.** On `Disconnected`, drain the control channel once more and prefer an
`Error` found there. `await_first_frame` (`src/dbus.rs:496`) has the same shape and
loses the reason for a failed start in the same way.

### S4. A full disk is detected, but the message blames something else

**Where:** `src/encode/mod.rs:856-868` (`Died`), `src/encode/ffmpeg_cli.rs:482-488`
(`finish` after a reap), `src/dbus.rs:528-541` (`recording_result`).

**How it fails.** Two separate mistakes meet in one toast.

- The message quotes only the last stderr line. That is not always the reason. With
  the `av1` preset the encoder library prints its own closing line after ffmpeg's
  errors.
- When the child has already been reaped, `finish` builds its error with no exit
  status, and "no status" is worded as "killed by a signal". The duplicate check in
  `recording_result` compares text, so the two differ and both are shown.

**Evidence.** A recording to a 1 MiB tmpfs. ffmpeg printed "No space left on device"
six times and exited with 228, which the crate noticed at the next frame. The
combined message was:

> the encoder failed: ffmpeg exited with status 228: SvtMalloc[info]: you have no
> memory leak (ffmpeg was killed by a signal — whatever it had already written is
> on disk, but the file was never finalized)

It does not mention the disk, and it says something untrue about a signal.

**Fix sketch.** Keep the first real `EncodeError` (or the exit status) in the sink
and return it again from `finish`. Choose the quoted line by looking back through
the kept lines for a known cause such as `No space left on device`, then for the
last line that is not from an encoder library. Name the partial file when there is
one; today that is only done when `finish` succeeds.

### S5. Regions on a rotated output are cut short or refused

**Where:** `src/capture/screencopy.rs:728-763` (`output_infos`),
`src/capture/mod.rs:374-380` (`logical_to_pixel_rect`).

**How it fails.** `physical_width` and `physical_height` come from the `wl_output`
mode, which describes the panel before rotation. niri's logical size is after
rotation, and so is the captured frame, because `undo_output_transform` has already
swapped its sides. The region is therefore clamped to the wrong shape. The comment
there expects `Frame::crop` to catch this, but the clamp has already thrown the
area away.

**Evidence.** For a 1920×1080 panel turned to 1080×1920 at scale 1:

| Region asked for  | Result                                   |
| ----------------- | ---------------------------------------- |
| `400x200+0+100`   | correct                                  |
| `400x400+0+900`   | 180 rows instead of 400                  |
| `400x200+0+1200`  | refused as "does not overlap any output" |

Region recording uses the same function. Which way round niri delivers a rotated
monitor cast is not known, so check that before relying on one fix for both.

**Fix sketch.** Swap the two sizes in `output_infos` when the transform is one of the
four that turn by 90 or 270 degrees, and add a portrait case to the
`logical_to_pixel_rect` tests.

### S6. Small regions cannot be recorded with the default preset

**Where:** `src/encode/mod.rs:599-607` (`filter_chain`), `src/dbus.rs:744-796`.

**How it fails.** The hardware encoder has a smallest size: 130×128 for HEVC on this
machine. The selection overlay and `--geometry` both allow less. A region one pixel
wide or high is worse, because rounding down to even makes it zero. ffmpeg then
exits, and the user sees its words rather than "that region is too small". The
probe already knows about this limit for its own test frame.

**Evidence.** ffmpeg with the same filters, on a generated picture: 100×100 gave
"Hardware does not support encoding at size 128x112 (constraints: width 130-8192
height 128-4352)", and a 640×1 region gave "Invalid too big or non positive size".
Both exited with an error.

**Fix sketch.** Reject a crop that rounds to zero as soon as the region is known. For
a small region on a hardware encoder, either pad it up to the minimum or fall back
to `libsvtav1`, and say so. The upper limit (4096 for H.264) deserves the same
check for large outputs.

## Notes

- **N1. Frames still queued at the end are lost**
  (`src/modules/recorder.rs:411-438`, `:384`). The stop flag and `Ended` are both
  checked before the frame queue, so up to four captured frames are discarded, and
  the closing frame is a copy of an older one. *Reproduced, unit:* with four frames
  queued behind an `Ended`, only the earlier first frame was written. It matters
  only when the encoder is behind. Sketch: drain with `try_recv`, keep the newest,
  and seal with that.
- **N2. One stderr line that is not UTF-8 ends the log thread**
  (`src/encode/ffmpeg_cli.rs:582`). The comment says this is harmless because the
  pipe is still closed at exit. In fact the reading end closes at once. Later errors
  are lost, and an ffmpeg that is still starting up is killed by SIGPIPE.
  *Reproduced, ffmpeg:* status 141 when the reader left at once, no harm when it
  left three seconds in. Sketch: `read_until(b'\n')` and `from_utf8_lossy`.
- **N3. A failed screenshot write leaves its `.part` file behind**
  (`src/storage.rs:564`). Only a failed `rename` cleans up. *Reproduced, unit*, on a
  full tmpfs: an 8 KiB hidden file remained. On a full disk that uses space at the
  worst time.
- **N4. Closed windows leave zombies in the daemon** (`src/dbus.rs:2009`,
  `src/main.rs:1426`, `:1458`). The app window, the editor and `xdg-open` are
  spawned and never waited for, so each leaves one process entry until the daemon
  exits. *Trace.* Sketch: a short thread per child that calls `wait()`. ffmpeg
  itself is always reaped.
- **N5. A start that fails late can leave an empty recording**
  (`src/dbus.rs:1057-1065`). If the first frame cannot be written, the sink is
  dropped. `Drop` kills and reaps ffmpeg but, unlike `abort` and `finish`, does not
  remove an empty output file, and the library would list it. If the log thread
  cannot be started (`src/encode/ffmpeg_cli.rs:344-347`), the child is not reaped
  either. *Trace.*
- **N6. A failed `CastSession::open` can leave a session open**
  (`src/capture/screencast.rs:488-553`). Every `?` between `CreateSession` and
  `Start` returns without `Stop`. The bus connection lives as long as the daemon,
  so the compositor keeps the object until then. *Trace.*
- **N7. Some compositor calls have no time limit**
  (`src/capture/screencopy.rs:689-694`, and the niri IPC calls in the same file). A
  screenshot has a 10 s limit once it is under way, but the two opening round trips
  do not. If the compositor hangs, so does the call, and a recording stays in
  `Starting`. *Trace.*
- **N8. Cancelling a start blocks an async worker** (`src/dbus.rs:1489-1491`).
  `sink.abort()` and `stream.stop()` wait for a process and a thread, outside
  `run_blocking`. They also run encoder first, against the documented order. That is
  harmless, since no pump is running yet. *Trace.*
- **N9. A failed PNG copy hides a good screenshot** (`src/storage.rs:246-251`). With
  `png-also` on, an error writing the second file fails the whole call after the
  first is saved. The user is told it failed, and the history index never learns of
  it. *Trace.*
- **N10. A save directory that is not valid UTF-8 cannot be recorded to**
  (`src/encode/mod.rs:773`). The path goes through `to_string_lossy`, so ffmpeg is
  given a different directory. The export code already passes paths unchanged.
  *Trace.*
- **N11. The library can delete a recording that is still being made**
  (`src/modules/history.rs:329`). ffmpeg goes on writing to the removed file, and
  the stop then reports it as empty. *Trace.* It is outside this review's files, but
  it is a way to lose one.

## Dependencies

From `cargo tree -e normal` at the same commit:

- 19 direct dependencies, and 388 packages counting indirect ones. Almost all of them come from
  iced and its graphics and text stack, not from capture or recording.
- **27 crates appear in more than one version**, among them `rustix`, `calloop`,
  `smithay-client-toolkit`, `thiserror`, `png` and `zune-jpeg`. The older `rustix`,
  `calloop` and `smithay-client-toolkit` come in through `winit`, because the app
  window and the layer-shell daemon use different windowing stacks. That costs
  build time and size, not correctness, and only upstream can change it.
- **A second async stack is compiled in.** The project asks for `zbus` with only its
  `tokio` feature. `mundy`, which iced uses to read the desktop colour scheme, turns
  on `zbus/async-io` as well, and that adds `async-io`, `async-executor`,
  `async-process` and others. `zbus` picks tokio for its sockets when both features
  are on, so the daemon's own bus connection is not affected. The rule in `AGENTS.md`
  holds for this crate's code but not for the tree. The way out is upstream, or
  turning off iced's theme detection if its features allow it (not tried).
- `zbus` and `tokio` each resolve to a single version.
- **No ffmpeg or libav library is linked**, as the project's boundaries require.
  There is also no HTTP or TLS crate in the tree.
- **Licences.** `niri-ipc` is GPL-3.0-or-later, which `Cargo.toml` and `AGENTS.md`
  already record. `self_cell` offers GPL-2.0 only as one of two choices. Everything
  else is permissive.
- **Not checked:** known vulnerabilities. Neither `cargo-audit` nor `cargo-deny` is
  installed here, and nothing was installed for this review. One run before the
  release is worth doing.

## Checked and found sound

**Panics**

- Outside `#[cfg(test)]`, the reviewed files have no `unwrap`, `expect`, `panic!`,
  `unreachable!` or `todo!`. Buffer code uses `get`, `get_mut` and checked
  arithmetic. The exception is failed log writes (S2).
- A poisoned recorder lock is recovered, not passed on.

**Unsafe code**

- `copy_packed_rows` is only called after the mapping's real length has been checked
  against the exact number of bytes it reads, with overflow handled.
- The `mmap` result is checked, and each mapping has one owner that unmaps it.
- `chunk` is tested for null before use, because the binding would panic.
- The `memfd`, `poll`, `localtime_r` and `kill` calls check their results or can
  safely ignore them.

**PipeWire thread and encoder**

- The frame queue holds four frames and is filled with `try_send`, so a slow or
  stuck encoder never blocks the PipeWire thread. Drops are counted and logged at a
  limited rate.
- Control messages have their own unbounded queue, so a full frame queue cannot
  swallow a format or an error. S3 is about reading it, not sending it.
- Stopping the stream works from every state tried, including after the node or the
  daemon had gone, and took under 10 ms. Every buffer goes back to the pool on every
  path.
- Every early return in the PipeWire thread sends `Ended`, so nobody waits for a
  thread that has left.

**Start and stop**

- `Idle` to `Starting` happens under the lock before any slow work, so two starts
  cannot both proceed.
- A stop during a start is remembered and undoes the start.
- The waiting stop is registered under the same lock that sets the flag, so its
  answer cannot be missed. Only one place finishes a recording.
- `Stopping` counts as active, so a toggle cannot start a second ffmpeg over one
  that is finishing.
- `Stop` is not sent to a session known to be closed.

**The ffmpeg process**

- stderr is drained by its own thread for the child's whole life, so a full error
  pipe cannot block ffmpeg. The hundreds of lines printed in these runs caused no
  stall.
- ffmpeg is reaped on every path once the sink exists: finish, abort, an early
  death, and `Drop`.
- A dead encoder is noticed at the next write, or within about a second on a still
  screen.
- A frame of the wrong size is refused before it is written, and a change of format
  ends the recording rather than corrupting it.
- Only empty files are removed. Partial ones are kept.
- Arguments are passed as a list with no shell, so a file name cannot become a
  command.

**File names for recordings**

- The name is checked against both containers, and only one recording can run at a
  time, so M5 does not apply to recordings. ffmpeg does get `-y`, so a file created
  by something else between the check and the start would be replaced. That window
  is short, and longest on the first recording, while the encoder is probed.

**Screenshots**

- The copy waits have a time limit, the compositor's buffer size is limited and
  checked, and each offer's stride is checked before it is read.
- An interactive region is cropped from the frozen frame. There is no second
  capture that could include the overlay.

**Audio**

- A missing or unknown device never fails a recording. The device list parser
  accepts malformed lines without indexing into them. Only the missing time limit
  (M3) stands out.

## Suggested order

M1 and M3 first, as every other stop and quit path depends on the pump being able to
end. M2 is then small. M4 and M5 are independent of them and of each other. S1 and
S3 touch the same few lines as M1 and could go with it.
