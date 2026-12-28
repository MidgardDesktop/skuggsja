# Review of the surfaces, the D-Bus service and the saved files

**Date:** 2026-12-28. **Code reviewed:** commit `be3df05`; every line number below
refers to it. **Scope:** `src/main.rs`, `src/dbus.rs`, `src/storage.rs`,
`src/config.rs` and everything in `src/modules/` except `recorder.rs`, plus the
window screenshot hand-off in `src/capture/screencopy.rs`.

This is a written review only. No source file was changed and nothing here has been
fixed. The recording core has its own review, [`capture-core.md`](capture-core.md).
Its findings are not repeated; they are named as "core M2" and so on.

The normal paths work and the code is careful about bad input. The problems are what
happens around them: an output is unplugged, the daemon is asked to quit, a caller
asks for something unreasonable, or one byte on disk goes bad. Six findings should be
fixed before the first release. The most serious is that **blurred text can be read
back from an exported file**, which the project promises cannot happen.

**Limits already written down in `AGENTS.md`**, listed once and not counted as
findings: the overlay covers one output only; a large blur stalls the editor; a second
`open` while the window is hidden starts a second process; toasts are interim; and the
named drawing sizes in the editor and the library (`StrokeWidth`, `STEP_BADGE_*`,
`QUALITY_FIELD_WIDTH`, `THUMBNAIL_MAX_DIM`).

## How the evidence was gathered

Each finding says which of these backs it.

- **Reproduced, live.** The real program in a nested niri 26.04, with its own D-Bus
  bus, home and config folders. The nested niri ran inside a headless sway, so nothing
  appeared on the real desktop.
- **Reproduced, two outputs.** The real daemon directly on that headless sway, which
  can add and unplug outputs, with a small script answering niri's IPC requests.
- **Reproduced, unit.** A throwaway test calling the crate's own functions, in a copy
  of the crate outside the repository.
- **Trace.** Reading the code path, with no run behind it.

**What was not tested.** Nothing was recorded, because a nested niri serves no
screencast interface. The colour picker was not run, because it grabs the real pointer.
Unplugging an output was tried on sway, not on niri: niri's nested backend keeps its
one output even when told to switch it off. All runs used a debug build, so timings
are on the slow side.

## Summary

| #      | Severity   | Finding                                                                     | Evidence                          |
| ------ | ---------- | --------------------------------------------------------------------------- | --------------------------------- |
| M1     | Must fix   | Blurred text can be recovered from the exported file                        | Reproduced, unit                  |
| M2     | Must fix   | Unplugging an output during a selection disables region capture             | Reproduced, two outputs and unit  |
| M3     | Must fix   | Quitting can leave the overlay up, holding the keyboard                     | Reproduced, live                  |
| M4     | Must fix   | Long delays sent over D-Bus stop every later capture                        | Reproduced, live                  |
| M5     | Must fix   | One bad byte empties the screenshot library                                 | Reproduced, unit                  |
| M6     | Must fix   | A delayed screenshot contains the countdown                                 | Reproduced, live                  |
| S1     | Should fix | `toasts = false` and `--no-toast` do nothing                                | Reproduced, live                  |
| S2     | Should fix | A window screenshot can be read half-written, or be an old one              | Reproduced, unit                  |
| S3     | Should fix | Save As writes files whose name and content disagree                        | Reproduced, unit                  |
| S4     | Should fix | Unredacted copies stay behind after a redacted save                         | Trace                             |
| S5     | Should fix | The tray item does not come back when the panel restarts                    | Reproduced, live                  |
| S6     | Should fix | Repeated calls are not limited                                              | Reproduced, live and unit         |
| S7     | Should fix | The overlay outlives its caller, and a stop does not close it               | Reproduced, live (part), trace    |
| S8     | Should fix | A toast under the pointer can stay for good                                 | Reproduced, live and unit         |
| S9     | Should fix | A copy from the library is lost when the window closes                      | Trace, part reproduced live       |
| S10    | Should fix | The library decodes every picture on the UI thread                          | Reproduced, unit (one picture)    |
| S11    | Should fix | A broken `theme.toml` at start is ignored without a message                 | Reproduced, live                  |
| S12    | Should fix | In a narrow editor window, Pixelate cannot be reached                       | Reproduced, live                  |
| S13    | Should fix | The app window waits forever if the daemon dies during a recording          | Trace                             |
| N1–N11 | Note       | Smaller points                                                              | See each                          |

## Must fix

### M1. Blurred text can be recovered from the exported file

**Where:** `src/modules/editor.rs:172` (`BLUR_RADIUS_PX`), `:175`
(`PIXELATE_BLOCK_PX`), `:1343` (`apply_redaction`), `:1877` (`pixelate_region`),
`:1935` (`blur_region`).

**How it fails.** The original pixels really are replaced, and no undo data reaches the
file. But the replacement is computed from the original by a fixed, public rule with no
randomness. Someone who can guess the font and size can blur every candidate with the
same program and keep the one that matches. Account numbers, codes and phone numbers
have few candidates, and the surrounding text usually gives away the font.

**Evidence.** Reproduced, unit. Three 12-digit numbers were drawn at 20 px,
redacted with the crate's own function, exported with its own encoder, and then guessed
digit by digit from the exported file alone.

| Redaction | Export      | Digits recovered (three numbers) |
| --------- | ----------- | -------------------------------- |
| Blur      | PNG         | **12, 12 and 12 of 12**          |
| Blur      | WebP, q90   | **12, 12 and 12 of 12**          |
| Pixelate  | PNG         | 12, 9 and 8 of 12                |
| Pixelate  | WebP, q90   | 9, 9 and 9 of 12                 |

The test knew the font, size, position and background, and that the text was digits. A
real attacker has to find those too, but they can be read from the unredacted text
nearby or searched for. Pixelate is stronger, because some different numbers give
identical blocks, but it still leaks most of the digits.

**Fix sketch.** Make the result independent of the content. The simplest is a solid fill
in a theme colour. If the softer look must stay, take the colours from outside the
rectangle, or draw a random pattern that only looks like a blur. Adding a little noise
or a larger radius only makes the guessing slower. Add a test that two different texts
of the same size give the same exported pixels. Until then, the documentation should
not call blur or pixelate safe for secrets.

### M2. Unplugging an output during a selection disables region capture

**Where:** `src/main.rs:1189-1204` (`begin_region`), `:1247` (`finish_overlay`),
`:1409-1421` (`overlay_event_subscription`).

**How it fails.** The overlay state is cleared only by `finish_overlay`, which only runs
on user input. When the output goes away, the compositor closes the surface, so no
input can arrive. The daemon does not listen for a closed surface, and it still
believes a selection is open. Every later `shot --region` and `record start --region`
is refused until the daemon is restarted, and the first caller waits forever. A laptop
leaving its dock during a selection is enough.

**Evidence.** Reproduced, two outputs. With the overlay up on the second output, that
output was unplugged. The first call never returned, and region shots on the remaining
output failed twice, some seconds apart, with `a region selection is already in
progress`. Screenshots confirmed that the overlay had been on the unplugged output
only. Full-screen shots still worked. A unit test showed that `Daemon::update` ignores
a `Closed` window event as well.

**Fix sketch.** Listening for `Closed` is needed but not enough: when an output is
removed, `iced_layershell` 0.19.1 drops its record of the surface first and then does
not pass the event on (`handle_closed_event` in its `multi_window.rs`). So also check
that the overlay's output still exists, on niri's output events or at least when a new
request comes in. If it is gone, answer the old caller "cancelled" and start again.

### M3. Quitting can leave the overlay up, holding the keyboard

**Where:** `src/main.rs:788-799` (`Message::Shutdown`), `:488-544` (`run_daemon`);
`src/dbus.rs:398` (`run_blocking`); `src/capture/mod.rs:684` (`sleep_for_delay`).

**How it fails.** Shutdown asks iced to exit without first removing the overlay. The
runtime then waits for every blocking task to finish, and a delayed screenshot sleeps
inside one. Until it ends the surface stays mapped with exclusive keyboard focus, but
the event loop has stopped, so Escape and Cancel do nothing. The bus name is already
released, so no command can reach the daemon.

**Evidence.** Reproduced, live. With the overlay up and a `--delay 40` shot waiting, the
daemon was sent SIGTERM. The bus name went at once. The process and its
exclusive-keyboard surface were still there at every check up to 35 seconds, and gone at
45. The delayed picture was saved in the end, but its caller had already been told that
the daemon was gone.

This is the same wait as core M2, which found it with a recording. There it leaves
ffmpeg running; here it takes the keyboard.

**Fix sketch.** On shutdown, first cancel the selection and remove the overlay, then
exit. Bound the wait as well, by shutting the runtime down with a timeout. Moving the
delay out of the blocking pool (M4) removes this trigger, but a stuck encoder is
another one, so the overlay must go first in any case.

### M4. Long delays sent over D-Bus stop every later capture

**Where:** `src/cli.rs:600` (the `delay` option), `src/config.rs:524` (`read_delay`),
`src/capture/mod.rs:684` (`sleep_for_delay`), `src/dbus.rs:398` (`run_blocking`).

**How it fails.** The delay has no upper limit, and it is a thread sleeping in tokio's
blocking pool, which holds 512 threads. Once 512 delayed calls are waiting, all other
capture work queues behind them with no error. The screenshot key then does nothing.
The callers do not have to stay connected.

**Evidence.** Reproduced, live. 512 `Screenshot` calls with a delay of 3600 seconds were
sent without waiting for replies. The daemon had 544 threads, and a normal
`shot --fullscreen` was still waiting when it was stopped after 20 seconds. The daemon
also did not exit within 10 seconds of SIGTERM (M3) and had to be killed.

Any program in the user's session can do this, by mistake or on purpose. One script with
a wrong unit is enough for a single call to wait for years.

**Fix sketch.** Wait with `tokio::time::sleep` before entering the blocking pool. Refuse
a delay over a sensible limit, such as five minutes, in both the D-Bus options and the
config. Allow only a few waiting shots (S6). Refusing values that were accepted before
narrows the D-Bus contract, so the maintainer should agree to it.

### M5. One bad byte empties the screenshot library

**Where:** `src/storage.rs:939-945` (`read_history_entries`), `:879-886`
(`append_history_line`).

**How it fails.** The history is read as one UTF-8 string. If any byte is not valid
UTF-8, or the file cannot be read at all, the function returns an empty list and says
nothing. The library then shows no screenshots, and it stays that way, because new rows
are added to the same damaged file.

Writing has a related fault. Each row is written in two steps, the text and then the
line break, so two writers can land between each other's steps and join two rows into
one unreadable line. The comment above the function says this cannot happen. A row cut
short by a crash also takes the next good row with it.

**Evidence.** Reproduced, unit.

| Damage                                     | Rows readable after                         |
| ------------------------------------------ | ------------------------------------------- |
| One byte changed to `0xff` in 500 rows     | **0**, and still 0 after three more captures |
| Last of three rows cut short, two added    | 3 of 4 good rows                            |
| Eight threads adding 500 rows each         | 1790 of 4000                                |

The last row is a stress test. In normal use it takes two captures finishing together.

**Fix sketch.** Read bytes, split on line breaks and parse each line by itself, so that a
bad line costs only itself. Report a read error in the library, and treat only a missing
file as empty. Write the row and its line break in one `write_all`, and start with a
line break if the file does not end in one.

### M6. A delayed screenshot contains the countdown

**Where:** `src/dbus.rs:1328-1344` (sends `CountdownStarted`), `src/capture/mod.rs:684`
(`sleep_for_delay`), `src/modules/countdown.rs`.

**How it fails.** The countdown and the capture are two separate clocks of the same
length. The capture starts the moment its sleep ends. The countdown is removed on a
timer tick after its own clock ends, and the compositor then needs another frame. So
the picture is taken with the countdown still on screen.

The same happens to any shot taken while a toast is up: the picture contains the toast
of the picture before it.

**Evidence.** Reproduced, live. Five `shot --fullscreen --delay 1` runs gave five
pictures with the countdown in the middle, showing "1". A second shot straight after a
first one contained the first one's "Screenshot saved" toast.

**Fix sketch.** Let the daemon own the wait: run the countdown, remove the surface, wait
until the compositor has drawn a frame without it, then capture. Hiding the toast during
a capture can use the same step.

## Should fix

### S1. `toasts = false` and `--no-toast` do nothing

**Where:** `src/cli.rs:480`, `:525` and `:603`; `src/dbus.rs:1381-1394`.

**How it fails.** The setting is read from the config, sent over D-Bus and decoded. After
that nothing looks at it, and `CaptureTaken` always raises a toast. The README documents
the setting, and `AGENTS.md` makes honouring it a rule.

**Evidence.** Reproduced, live. With `toasts = false` in the config and `--no-toast` on
the command line, the toast appeared.

**Fix sketch.** Carry the flag in `DaemonEvent::CaptureTaken` and skip the toast when it
is false. Decide whether warning, recording and colour toasts follow the setting too.

### S2. A window screenshot can be read half-written, or be an old one

**Where:** `src/capture/screencopy.rs:432-470` (`capture_window`), `:498`
(`window_screenshot_temp_path`), `:531-549` (`read_window_screenshot_with_retry`).

**How it fails.** niri writes the picture to a temporary file after it has replied. The
reader retries only while the file is missing. That leaves three gaps:

- **Half-written.** If the file exists but is not complete, the read succeeds and the
  decode fails.
- **Old picture.** If niri needs more than the 500 ms allowed, the call fails and the
  file arrives later. The next shot of that window finds it at once and saves the **old
  picture as if it were new**.
- **Shared name.** The name holds only the process and window ids, so two shots of one
  window at the same time read and delete each other's file.

**Evidence.** Reproduced, unit, for the first two, with a slow writer and a file already
in place. The third is a trace. niri itself was not caught doing it.

**Fix sketch.** Use a new name for every call, in a private folder. Retry until the file
decodes, not until it exists. Remove the file on every way out, including failure.

### S3. Save As writes files whose name and content disagree

**Where:** `src/modules/editor.rs:2250` (`format_for_path`), `:2237` (`load_canvas`),
`:2275` (`save_to_path`).

**How it fails.** Only `.png` and `.webp` are recognised. Any other name gets the default
format's bytes under the name as typed. The editor itself then cannot open the file,
because loading trusts the extension. Opening a real `photo.jpg` and pressing Save
replaces it with WebP data in the same way. In the other direction, the PNG/WebP picker
is ignored without a word when the path already ends in one of the two.

Two more faults in the same field: `~` is not expanded, and an existing file is
overwritten without a question.

**Evidence.** Reproduced, unit.

| Name typed   | Written | Opening it again                          |
| ------------ | ------- | ----------------------------------------- |
| `shot.jpg`   | WebP    | fails, "Error parsing image"              |
| `shot`       | WebP    | fails, "format could not be determined"   |
| `shot.v2`    | WebP    | fails, extension "not recognized"         |
| `shot.gif`   | WebP    | fails, "malformed GIF header"             |

`~/Pictures/a.webp` failed with "No such file or directory". Overwriting is a trace.

**Fix sketch.** Add the right extension when there is none, and refuse one that is not
supported, naming those that are. Load by content (`with_guessed_format`). Let the picker
change the extension in the field, so that both always agree. Expand `~`, and ask before
replacing a file other than the one that is open.

### S4. Unredacted copies stay behind after a redacted save

**Where:** `src/storage.rs:226-251` (the PNG copy), `src/modules/editor.rs:2275`
(`save_to_path`).

**How it fails.** With `png-also = true`, each WebP screenshot has a PNG beside it.
Redacting and saving the WebP leaves that PNG as it was, with the same name and the
secret in it. The clipboard also still holds the original from the capture, because
saving does not touch it. The user has reason to think the picture is now safe.

**Evidence.** Trace. The editor never looks for a sidecar, and only Copy and Save & Copy
write to the clipboard.

**Fix sketch.** When a saved picture has a sidecar, rewrite it from the same pixels. After
a save that includes a redaction, replace the clipboard if this program still owns it, or
say in the message that the original is still there.

### S5. The tray item does not come back when the panel restarts

**Where:** `src/modules/tray.rs:567-590` (`register_with_retry`), `:633-668` (`install`).

**How it fails.** The daemon registers its tray item once and then stops watching. If the
panel restarts, the new one is never told about the item. A recording started or running
after that has no tray item, although `AGENTS.md` requires one for the whole of every
recording.

**Evidence.** Reproduced, live, with a stand-in tray host. The first host received the
registration. It was replaced by a second, which received nothing in ten seconds.

**Fix sketch.** Keep watching the watcher's name for the daemon's whole life, and register
each time it gets a new owner. Subscribe before the first attempt, so that a host that
appears in between is not missed.

### S6. Repeated calls are not limited

**Where:** `src/dbus.rs:1310` (`screenshot`), `:398` (`run_blocking`), `:587-618` (the
region path), `:1649` (`open_window`); `src/main.rs:1703` (the event channel).

**How it fails.** Every `Screenshot` call starts at once and holds at least one full
frame. A region call copies the whole screen twice before it learns that another
selection is open. `OpenWindow` starts a process for every call. The channel to the
daemon's surfaces is meant to hold eight events, but every sender is a fresh `clone()`,
and each clone brings one guaranteed place of its own, so the limit never applies.

**Evidence.** Reproduced, live: 200 calls sent without waiting took the daemon from 90 MB
to a peak of 769 MB, at 1400×900. It still held 591 MB 25 seconds later. A larger screen
needs more for each call. Those 200 calls left only 43 files, which is core M5 at work,
so a burst also loses pictures. Reproduced, unit: a channel of eight accepted 10,000
events with nobody reading. `OpenWindow` is a trace.

**Fix sketch.** Allow one or two captures at a time with a semaphore, and refuse the rest
with a clear error once a short queue is full. Check for an open selection before
freezing the screen. Keep one sender behind a lock instead of cloning it for each send.
A new error for callers is a change in behaviour that the maintainer should agree to.

### S7. The overlay outlives its caller, and a stop does not close it

**Where:** `src/dbus.rs:607-630` (the wait for a selection), `:816` (the same for
recordings), `:1692-1714` (`stop_recording_now`).

**How it fails.** If the program that asked for a selection dies, the overlay stays up and
keeps the keyboard until somebody presses Escape. New region requests are refused
meanwhile. Stopping a region recording while the user is still choosing the region has a
similar result: the caller is told that the recording was cancelled, but the overlay
stays.

**Evidence.** Reproduced, live, for the first: five seconds after the caller was killed
the overlay was still there, and a new request was refused. Escape then worked. The
second is a trace.

**Fix sketch.** Watch the caller's bus name and cancel when it goes away. Give the overlay
a cancel message, and send it when a starting recording is stopped.

### S8. A toast under the pointer can stay for good

**Where:** `src/main.rs:1094-1123` (`sync_toast_surface`), `src/modules/toast.rs:312-318`
and `:622-623`.

**How it fails.** Resting the pointer on a toast pauses it, and leaving it resumes. When a
second toast arrives, the surface is replaced and the cards move. The new surface never
saw the pointer enter the old card, so it never reports it leaving. That toast is paused
for good.

**Evidence.** Reproduced, live: with the pointer moved well away, the older toast was
still on screen 25 seconds later, when the newer one had long gone. A unit test showed it
still there after an hour of ticks.

**Fix sketch.** Resume all paused toasts whenever the surface is replaced. If the pointer
is still on a card, the new surface will report it entering.

### S9. A copy from the library is lost when the window closes

**Where:** `src/modules/history.rs:482`, `src/storage.rs:744` (`spawn_clipboard_helper`).

**How it fails.** On Wayland the program that copied must stay alive to answer a paste.
The library copies from inside the app window, so closing the window empties the
clipboard, after a message saying "Copied to clipboard". The editor already avoids this
with a separate helper process.

**Evidence.** Trace for the library. The effect itself was reproduced live with the
daemon, which has the same limit: after it quit, the clipboard was empty.

**Fix sketch.** Use `ClipboardOwner::DetachedHelper` here too. Consider it for the daemon,
so that a restart does not lose the last screenshot.

### S10. The library decodes every picture on the UI thread

**Where:** `src/modules/history.rs:425-441` and `:645` (`build_thumbnail`).

**How it fails.** Opening the library, or pressing Refresh, decodes every screenshot at
full size, one after another, before the window can draw again. There is no limit and no
cache, so it gets slower with every capture.

**Evidence.** Reproduced, unit, for one picture: a 2560×1600 WebP took 310 ms in a debug
build. At that rate 200 pictures would freeze the window for about a minute. A release
build will be faster and was not measured.

**Fix sketch.** Show the rows at once and make thumbnails in the background, newest
first. Keep them on disk so that each is made once.

### S11. A broken `theme.toml` at start is ignored without a message

**Where:** `src/main.rs:493`, and the same call for the app window; `README.md:100`.

**How it fails.** The README says that a file that cannot be used prints a message. That
is true while the program runs, but not at start. `midgard::live::initial_with` returns
only a theme, and its documentation says that the error is not reported there and that
the first one is not repeated later. The user sees the default theme and no reason.

**Evidence.** Reproduced, live: a daemon started with a broken `theme.toml` ran with the
default theme, and its log did not mention the file.

**Fix sketch.** Load the theme at start with a call that returns the error, and print it.
If libmidgard has none, it belongs there.

### S12. In a narrow editor window, Pixelate cannot be reached

**Where:** `src/modules/editor.rs:2631-2633` (`toolbar_view`).

**How it fails.** The tools are one row that neither wraps nor scrolls. niri tiles windows
to fractions of the screen, so a narrow editor is normal.

**Evidence.** Reproduced, live. At 600 px the row ends after "Blur", and "Pixelate" is cut
off. Nothing shows that a tool is missing. Pixelate is the stronger of the two redaction
tools (M1).

**Fix sketch.** Wrap the row, or set a minimum window width that fits it. niri may still
make a tiled window narrower, so wrapping is safer.

### S13. The app window waits forever if the daemon dies during a recording

**Where:** `src/modules/app.rs:584-607` and `:1098-1135` (`record_signal_stream`).

**How it fails.** The window hides when a recording starts and comes back on a "finished"
or "error" signal. If the daemon crashes or is killed, neither is sent. The window's bus
connection is still fine, so the wait does not end, and the window stays hidden and busy.

**Evidence.** Trace. It could not be run, because it needs a real recording.

**Fix sketch.** Also watch the owner of the daemon's bus name. If it goes away during a
recording, show the window again with an error.

## Notes

- **N1. The daemon panics when there is no compositor.** Started with no Wayland display,
  it ends with `Cannot create layershell: ConnectError(NoCompositor)` and exit code 101.
  The `expect` is in `iced_layershell` 0.19.1, not here, but it breaks the no-panic rule.
  When a command starts the daemon in the background, the message is lost as well. A
  connection test before `run_daemon` would give a clear error. *Reproduced, live.*
- **N2. The flash is on the wrong screen with several outputs** (`src/main.rs:784`,
  `:1281`). Its one surface is made at start, on the output the compositor picks. It does
  not follow the captured output, and it is not made again if that output is unplugged.
  *Trace.*
- **N3. A redacted area can be up to a pixel short** (`src/modules/editor.rs:1839-1855`).
  The start and the size are rounded separately, so a drag from 10.4 to 20.8 covers
  pixels 10 to 19 and leaves out most of pixel 20. Round the start down and the end up.
  *Reproduced, unit.*
- **N4. The undo history has no limit** (`src/modules/editor.rs:1364`, `:1391`). Each blur,
  pixelate or crop keeps a full picture. 40 of them at 2560×1600 held 655 MB.
  *Reproduced, unit.*
- **N5. `--no-copy` with a window shot empties the clipboard** (`src/storage.rs:268-287`).
  niri overwrites it in any case, so the old content is lost before this code runs. The
  README could say so. *Trace.*
- **N6. A failed clipboard helper is not noticed** (`src/storage.rs:744`). The editor says
  "Copied" even if the helper then fails. *Trace.*
- **N7. The library forgets edits and moved files.** After an edit, the row keeps the old
  size. Files made with Save As, and screenshots whose row is lost, never appear, while
  recordings are found by looking in the folder. *Trace.*
- **N8. `OpenWindow` accepts anything** (`src/dbus.rs:1649`). An unknown mode opens the
  main window without an error, and a relative path is resolved against the daemon's
  folder, not the caller's. *Trace.*
- **N9. A second countdown replaces the first** (`src/modules/countdown.rs`). With two
  delayed shots waiting, only the later one is shown. *Trace.*
- **N10. A few sizes do not come from the theme**, beyond those `AGENTS.md` lists:
  spacing 2.0 and the 0.7 thumbnail ratio (`src/modules/history.rs:684`, `:694`, `:718`),
  the 1.0 rule (`src/modules/app.rs:810`), the window size multipliers
  (`src/modules/app.rs:244-271`), the 1.5 countdown ratio (`src/modules/countdown.rs:144`),
  and the arrowhead, preview line and selection margin in the editor
  (`src/modules/editor.rs:1762`, `:3132`, `:3146`, `:3334`, `:3365`). The preview line also
  ignores the chosen colour and width. The tray icon's 24 and 2.5
  (`src/modules/tray.rs:140`, `:168`) are the shape of a drawing. No interface colour is
  hardcoded; the only literal is a black pixel used when a thumbnail cannot be read
  (`src/modules/toast.rs:127`). *Trace.*
- **N11. Five `expect` calls in the tray code** (`src/modules/tray.rs:301`, `:367`, `:371`,
  `:397`, `:584`). All are on fixed values and cannot fail today, but the no-panic rule
  has no exception for that. *Trace.*

## Checked and found sound

**Panics**

- Apart from N1 and N11, the reviewed files have no `unwrap`, `expect`, `panic!` or
  unchecked indexing on a runtime path. Poisoned locks are recovered.

**Overlay and other surfaces**

- **After a crash the keyboard is free.** With the overlay up, the daemon was killed with
  SIGKILL. The surface was gone at the first check, half a second later, and the caller
  got an error. *Reproduced, live.*
- While the daemon runs, Escape and Cancel close the overlay, and a second request is
  refused instead of placed on top.
- Only the overlay takes the keyboard. The flash, toasts and countdown do not.
- The toast stack has a limit, and the toast and countdown surfaces are removed when they
  are empty. Selections are clamped to the output and cope with invalid numbers.

**D-Bus service**

- The name is claimed without queueing, and a second daemon exits.
- Slow work runs away from the bus connection, so one waiting call does not block others
  until the pool is full (M4).
- Unknown or badly typed options fall back to defaults. No method runs a command or
  writes outside what the user could already do.

**Saved files and config**

- Pictures are written under a temporary name and then renamed, so a reader never sees
  half a file. Core M5 and N3 cover the two gaps in this.
- History lines that are valid text but not valid rows are skipped one by one, and
  unknown keys are ignored.
- A bad setting gives a warning and that setting's default. The others are kept.
- Deleting from the library asks first and removes only the files in that row.

**Redaction**

- Blur and pixelate change the picture itself. No layer, undo step or metadata with the
  original reaches the exported file. M1 is about what the new pixels reveal.

**Theme**

- Colours come from the theme on every surface, and a broken `theme.toml` while the
  program runs keeps the current look.

## Suggested order

1. **M1**, with S4 and N3. It breaks a promise about private data, and a solid fill is a
   small change.
2. **M4, M3 and M6 together.** All three come from the delay being a sleep in a blocking
   thread. Moving it is most of the work.
3. **M2 and S7**, which both need a way to cancel the overlay from outside.
4. **M5** and **S1**, both small.
5. **S5, S2, S3 and S6**, then the rest.

The limits proposed in M4 and S6 change what D-Bus callers can expect. They need the
maintainer's agreement before they are built.
