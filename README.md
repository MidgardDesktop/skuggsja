# Skuggsja

Skuggsja makes screenshots and video of the screen. Skuggsja runs on the niri compositor, in the Midgard desktop environment.

The program and the package are called `skuggsja`. The package also installs `midgard-capture`, an alias for the program. Use the alias when another app starts this one: it stays the same if the program gets a new name.

Up to version 0.1.0-dev.1 this project was called `saola-capture`. See "Moving from saola-capture" below.

## What this tool does

- Skuggsja makes an image of the full screen, one region, or one window.
- Skuggsja records video of the screen.
- The edit tool can crop an image, draw lines, add text, and hide private content.
- Skuggsja keeps a list of saved images and video files.
- Skuggsja can get the color of one point on screen.
- You can select the image format, the video format, and the audio device.

## Install

### Arch Linux package

This gets the PKGBUILD file of the latest release and builds the package.

```sh
mkdir -p ~/builds/skuggsja && cd ~/builds/skuggsja
curl -fLO https://github.com/MidgardDesktop/skuggsja/releases/latest/download/PKGBUILD
makepkg -si
```

Release tags are `v<version>`, such as `v0.1.0-dev.2`. A package version cannot contain a hyphen, so pacman shows that release as `0.1.0dev.2`. Use a release after 0.1.0-dev.1. The PKGBUILD files of the two releases before the rename do not build, because their package version contains a hyphen.

### Build from source code

These tools are needed: Rust 1.70 or later, ffmpeg (8.0 or later for the h264 preset), libwayland-dev, libxkbcommon-dev, libpipewire-0.3-dev, and clang.

```sh
cargo build --release
```

The program is then `target/release/skuggsja`. `cargo install --path .` puts it in `~/.cargo/bin`. Only the Arch package makes the alias. To make it yourself, run `ln -s skuggsja ~/.cargo/bin/midgard-capture`.

### Moving from saola-capture

Skuggsja does not read the old names, and it does not move or remove anything. Do these steps by hand, once.

1. Stop the old daemon: choose "Quit daemon" in its tray menu. If the old daemon keeps running, it answers the new commands too, because the D-Bus name is the same.

2. Replace the old program.
   - **Arch package:** build and install the new package with `makepkg -si`. When pacman says that `skuggsja` and `saola-capture` are in conflict and asks to remove the old one, answer yes. The default answer is no, and it cancels the install.
   - **cargo install:** run `cargo uninstall saola-capture`, then install again.
   - **A program in a checkout:** build again. The old `target/debug/saola-capture` or `target/release/saola-capture` stays there and still runs the old code, so delete it.

3. Edit `~/.config/niri/config.kdl`. Change `saola-capture` to `skuggsja` in each key binding that starts it, and in the `spawn-at-startup` line. A binding with a full path, such as `~/Developer/saola-capture/target/debug/saola-capture`, needs the new program name at the end. The folder changes only if you rename the folder.

4. Change `SAOLA_CAPTURE_FFMPEG_LOGLEVEL` to `MIDGARD_CAPTURE_FFMPEG_LOGLEVEL` where you set it.

5. Change the name in your own scripts. The window title now starts with "Midgard Capture", not "Saola Capture", so change a niri window rule that matches on the title. The tray item's ID is now `io.nodetwo.Midgard.Capture`, not `saola-capture`.

6. Start the new daemon with `skuggsja daemon`, or log in again.

The settings have since moved. See "Moving from capture.toml" below.

These stay the same: the capture history in `~/.local/share/saola/capture`, your saved files, the D-Bus names, and the layer-shell namespaces (`saola-capture`, `saola-capture-overlay` and `saola-capture-countdown`).

## Configure

All Midgard apps share one settings file, `~/.config/midgard/config.toml`. The settings of Skuggsja are in its `[capture]` table. Make the file or add the table:

```toml
[capture]
image-format = "webp"
delay = 0
```

Each item below has a default value. A bad value prints a message. Skuggsja then uses the default value for that item only. If the file is not valid TOML, Skuggsja prints a message, uses all the default values, and starts. Skuggsja reads the file when it starts, and never writes to it.

### Where Skuggsja looks

Skuggsja uses the first of these folders that is set:

1. The folder that `--config-dir` names.
2. The folder that `$MIDGARD_CONFIG_DIR` names.
3. `$XDG_CONFIG_HOME/midgard`, or `~/.config/midgard`.

If that folder has no `config.toml`, Skuggsja reads `midgard/config.toml` in `$XDG_CONFIG_DIRS` (default: `/etc/xdg`).

`--config-dir` applies to the command, to the windows that process opens, and to a daemon that the command starts. `skuggsja open` asks the daemon to open the window, so the window then uses the daemon's folder. Use `skuggsja window --config-dir <dir>` instead.

### The look

The colors, shapes and fonts come from the theme that `~/.config/midgard/theme.toml` names, as for the rest of the Midgard desktop. For example:

```toml
theme = "classic"
mode = "auto"
```

`theme` is `index` (the default) or `classic`, or a theme of your own. `mode` is `light`, `dark` or `auto` (the default), which follows the light or dark setting of the system.

The daemon and the app window follow a change to this file or to the system setting while they run. A file that cannot be used prints a message and keeps the current look. Without the file, Skuggsja uses the default theme. The app looks for `theme.toml` in the folder that "Where Skuggsja looks" gives for `config.toml`.

A picture that is open in the edit tool keeps the colors and text font it opened with. The controls around it change.

### Moving from capture.toml

Up to version 0.1.0-dev.2 the settings were in `~/.config/saola/capture.toml`. Skuggsja does not read or convert that file, and no longer reads `$SAOLA_CONFIG_DIR`. If the file is there, Skuggsja prints a notice. Move the settings by hand, once:

1. Open `~/.config/midgard/config.toml`. Make it if it is not there.
2. Add a `[capture]` line, and copy the lines of `capture.toml` below it. The names and values do not change.
3. Delete or rename `capture.toml`. This stops the notice.
4. If you set `$SAOLA_CONFIG_DIR` for this app, set `$MIDGARD_CONFIG_DIR` in its place.

### Settings

The lines below all go in the `[capture]` table.

`save-dir` is the save folder for images. Default: the Captures folder.

```toml
save-dir = "~/Pictures/Screenshots"
```

`image-format` is the image format, webp or png. Default: webp.

```toml
image-format = "webp"
```

`webp-quality` is a number from 1 to 100. PNG has no quality number; PNG is always lossless. Default: 90.

```toml
webp-quality = 90
```

`png-also` is true or false. True saves a PNG copy along with the main format. Default: false.

```toml
png-also = false
```

`video-preset` is the video codec: hevc, av1, or h264. Default: hevc.

```toml
video-preset = "hevc"
```

hevc and av1 save Matroska; h264 saves MP4, which plays in common players and browsers. An MP4 recording that was cut short still plays up to about that point. hevc and h264 use hardware encoding; av1 uses hardware encoding when ready, else software.

`vaapi-device` names the render device for hardware encoding. Default: Skuggsja finds one on its own.

```toml
vaapi-device = "/dev/dri/renderD128"
```

`audio` names the audio device to use. Default: none.

none records no audio; mic records the input device; system records the output device; both records both, mixed into one track.

```toml
audio = "none"
```

`audio-mic-source` names the input device. Default: Skuggsja finds one on its own.

```toml
audio-mic-source = "alsa_input.example-mic"
```

`audio-system-source` names the output device. Default: Skuggsja finds one on its own.

```toml
audio-system-source = "alsa_output.example-speakers.monitor"
```

`audio-offset` is a time shift for audio, in seconds. A positive number delays the audio. Range: −5 to 5. Default: 0.13.

```toml
audio-offset = 0.13
```

`cursor` is true or false. True shows the pointer in images and video. Default: true.

```toml
cursor = true
```

`delay` is a wait time before capture, in seconds. Default: 0.

```toml
delay = 0
```

`toasts` is true or false. True shows notices after capture. Default: true.

```toml
toasts = true
```

`copy` is true or false. True copies images to the clipboard. Default: true.

```toml
copy = true
```

## Command line

### Make an image

Skuggsja makes an image of the full screen.

```sh
skuggsja shot --fullscreen
```

Skuggsja shows a box on screen. Drag the box, then press Enter to keep it, or Escape to cancel.

```sh
skuggsja shot --region
```

This uses an exact position and size.

```sh
skuggsja shot --region --geometry 640x480+100+100
```

This is for the active window.

```sh
skuggsja shot --window
```

Skuggsja makes an image of one window, named by its window ID.

```sh
skuggsja shot --window --window-id 42
```

Skuggsja waits, then makes an image. This example waits 3 seconds.

```sh
skuggsja shot --fullscreen --delay 3
```

This example makes an image with the daemon off.

```sh
skuggsja shot --fullscreen --no-daemon --format=webp --output=/tmp
```

### Record video

This records video.

```sh
skuggsja record start
```

This command stops an active video capture.

```sh
skuggsja record stop
```

This toggles video capture on or off.

```sh
skuggsja record toggle
```

Skuggsja shows a box on screen for the region to record.

```sh
skuggsja record start --region
```

This uses an exact position and size.

```sh
skuggsja record start --region --geometry 640x480+100+100
```

This records one window, by ID.

```sh
skuggsja record start --window --window-id 42
```

This example records with system audio.

```sh
skuggsja record start --audio system
```

This turns audio off.

```sh
skuggsja record start --audio none
```

This example records for 5 seconds, then saves nothing.

```sh
skuggsja record start --dry-run
```

### Get a color

Press the screen to select a point. Skuggsja puts the color on the clipboard.

```sh
skuggsja pick-color
```

### Show the app window

This command shows the main window.

```sh
skuggsja window
```

This command shows the edit tool for one image.

```sh
skuggsja window edit ~/Pictures/Captures/Screenshot.webp
```

### Hide private content

In the edit tool, click "Pixelate" or "Blur" and drag a box over the content. When you release the button, a random pattern replaces that part of the image. Pixelate paints blocks in shades between two colors of the theme. Blur paints a soft version of the same kind of pattern. Neither tool uses the pixels under the box, so the pattern in the saved or copied image holds nothing of what was there.

Know the limits:

- The place and the size of the box still show, and so roughly how long the text was. Drag a larger box to hide that.
- Only the pixels inside the box are replaced. Check that the box covers all of the content.
- Lines and text that you added with the edit tool stay on top of the pattern. Delete them if they are private.
- "Undo" brings the content back while the edit tool is open. The saved image does not hold it.
- "Save As" with a new name does not change the image you opened. That file still shows the content.

### Run the daemon

This starts the background service.

```sh
skuggsja daemon
```

## Configure niri

Add Skuggsja to niri.

### Install ffmpeg

ffmpeg is necessary. Run this command:

```sh
sudo pacman -S ffmpeg
```

### Add key combinations

Edit `~/.config/niri/config.kdl`. Add these three lines to the `binds` section:

```kdl
Print hotkey-overlay-title="Screenshot (full screen)" { spawn "skuggsja" "shot" "--fullscreen"; }
Mod+Shift+S hotkey-overlay-title="Screenshot (region)" { spawn "skuggsja" "shot" "--region"; }
Mod+Shift+R hotkey-overlay-title="Record (toggle)" { spawn "skuggsja" "record" "toggle"; }
```

### Run the daemon at boot

Put this line by itself, not in binds.

```kdl
spawn-at-startup "skuggsja" "daemon"
```

## Check a release

Do these steps in order to prove that a build works. They take some minutes and need a niri session, ffmpeg, a panel with a tray, a sound output and an app that accepts pasted images.

The results below are for the default settings. If `save-dir` is set, look there instead of `~/Pictures/Captures`.

### Get ready

1. Install the build that you want to check (see "Install"). Set up the `Print` key from "Add key combinations".
2. If a Skuggsja tray icon shows, right-click it and click "Quit daemon".
3. In a terminal, run this command and leave the terminal open.

```sh
skuggsja daemon
```

**You see:** the Skuggsja icon, a ring, in the tray.

Run the other commands in a second terminal.

### 1. Screenshot with Print

Press `Print`. Then paste into an app that accepts images.

**You see:** the screen flashes and a "Screenshot saved" notice names a new `Screenshot_….webp` file. The file is in `~/Pictures/Captures`, and the paste gives the same image.

### 2. Region

```sh
skuggsja shot --region
```

Drag a box, then press Enter.

**You see:** the screen stands still while you drag, with the size of the box next to it. After Enter, the terminal prints the path of the file. The image holds only the box.

### 3. Window

```sh
skuggsja shot --window
```

**You see:** the terminal prints a path. The image holds only the terminal window.

### 4. Edit and export an image

```sh
skuggsja shot --fullscreen
```

1. Click the "Screenshot saved" notice before it fades.
2. Click "Arrow" and drag on the image.
3. Click "Blur" and drag a box over some small text. Then click "Pixelate" and drag a box over some other text.
4. In the path field at the bottom, change the `.webp` at the end to `-edited.png`. Then click "Save As".

**You see:** the edit tool opens with the image. The arrow shows. A soft random pattern replaces the text in the first box, and a pattern of blocks replaces the text in the second. After "Save As" the window shows "Saved:" and the new path.

```sh
xdg-open ~/Pictures/Captures
```

**You see:** the folder has both files. Open them: the `-edited.png` file has the arrow and both patterns, and the first file has none of them.

### 5. Color picker

```sh
skuggsja pick-color
```

Click a point on the screen. Then paste into a text field.

**You see:** the terminal prints a color such as `#1A2B3C`, a "Color picked" notice shows that color, and the paste gives the same text.

### 6. Record with system audio

Play some sound, and keep it playing. Then run:

```sh
skuggsja record start --audio system
```

Wait 30 seconds. Right-click the tray icon and click "Stop recording".

**You see:** the tray icon fills while the recording runs. After the stop it is a ring again, and a "Recording saved" notice names a `Recording_….mkv` file.

```sh
ffprobe -v error -show_entries stream=codec_name:format=duration -of default=nw=1 "$(ls -t ~/Pictures/Captures/Recording_*.mkv | head -n 1)"
```

**You see:** `codec_name=hevc`, `codec_name=opus` and a duration of about 30 seconds.

```sh
ffplay -autoexit "$(ls -t ~/Pictures/Captures/Recording_*.mkv | head -n 1)"
```

**You see:** the recording of the screen plays, and you hear the sound.

### 7. GIF export

Make a short, small recording:

```sh
skuggsja record start --region --geometry 640x480+100+100
```

Move the pointer in the top left part of the screen for 5 seconds. Then run:

```sh
skuggsja record stop
```

Then open the app window:

```sh
skuggsja open
```

Click "History". In the row of the newest recording, click "Export GIF".

**You see:** the button shows "Exporting…", and then the window shows "Exported", the name of a `.gif` file and its size.

```sh
ffplay -loop 0 "$(ls -t ~/Pictures/Captures/Recording_*.gif | head -n 1)"
```

**You see:** the GIF shows the part of the screen that you recorded, again and again. Press `q` to close it.

### 8. Capture from a script, without the daemon

```sh
skuggsja shot --fullscreen --no-daemon --no-copy --format=png --output=/tmp/skuggsja-check
```

**You see:** the terminal prints the path of a `.png` file in `/tmp/skuggsja-check`, and the file shows the whole screen. No flash and no notice show.

### 9. Change the theme during a recording

Start a recording, and keep the app window open:

```sh
skuggsja record start
skuggsja open
```

In `~/.config/midgard/theme.toml`, set `theme = "classic"`. If it is `"classic"` already, set `theme = "index"`. Save the file, wait some seconds, then stop the recording:

```sh
skuggsja record stop
```

**You see:** the tray icon and the open window change their look, and the icon stays filled. After the stop, the terminal prints a path.

```sh
ffplay -autoexit "$(ls -t ~/Pictures/Captures/Recording_*.mkv | head -n 1)"
```

**You see:** the recording plays from start to end, with the change of look in it.

### 10. Follow light and dark

In `~/.config/midgard/theme.toml`, set `theme = "index"` and `mode = "auto"`. With the app window open, switch the system to light:

```sh
gsettings set org.gnome.desktop.interface color-scheme prefer-light
```

Then take a screenshot:

```sh
skuggsja shot --fullscreen
```

Switch to dark, and take one more:

```sh
gsettings set org.gnome.desktop.interface color-scheme prefer-dark
skuggsja shot --fullscreen
```

**You see:** after each switch, the open window, the tray icon and the next notice use the colors of the new mode. The tray icon is dark in light mode and light in dark mode.

When you finish, put your own values back in `theme.toml` and in the system setting.

## Facts to know

- The region box is for one screen only. You cannot select a region across two screens.
- Skuggsja reads Wayland and PipeWire on its own. Skuggsja does not use the desktop portal protocol.
- Notices show in a card for 5 seconds, then fade. A future project component will handle notices later.
- The edit tool has no video support. To edit a recorded video, export it to a GIF or an animated WebP from the history screen. Or, use a different program.

## How Skuggsja runs

Skuggsja runs as two programs.

- The daemon handles image capture, video capture, on-screen elements (the region box, notices), the tray menu, and D-Bus messages. The daemon uses the iced library.
- The app window shows the main screen, the edit tool, and the history screen. The app window is its own program. It starts when a command opens it.

Each command (`shot`, `record`, `pick-color`, and more) sends a D-Bus message to the daemon. A command starts the daemon if it is not active.

Skuggsja saves images to disk. Skuggsja puts them on the clipboard if `copy` is true. Skuggsja sends a message when a capture is done.

## Work on the code

This builds Skuggsja.

```sh
cargo build
```

This runs the lint tool. A warning becomes an error.

```sh
cargo clippy --all-targets -- -D warnings
```

This runs the tests.

```sh
cargo test
```

This runs the daemon.

```sh
cargo run -- daemon
```

This makes a screenshot.

```sh
cargo run -- shot --fullscreen
```

## License

This project has two licenses: MIT and Apache 2.0. You can pick MIT or Apache 2.0.
See LICENSE-MIT and LICENSE-APACHE for the full text of each license.

This project uses niri-ipc. niri-ipc has the GPLv3 license.
The built program combines every dependency into one binary. That binary follows the GPLv3 terms too.
