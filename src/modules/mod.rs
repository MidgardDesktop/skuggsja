//! Daemon-side surface modules — the sibling shape PLAN.md's Architecture
//! names ("Every module maps to a signal, not a poll"): a state struct,
//! `view(&Theme) -> Element`, `subscription()`, and a nested `Message` enum.
//!
//! Stage 6 (PLAN.md, "Flash + toast: the PrintScr MVP") added the first two —
//! [`flash`] (the camera-flash overlay) and [`toast`] (the notification
//! stack) — Stage 7 added the third, [`overlay`] (region selection), and
//! Stage 8 added the fourth, [`countdown`] (the delayed-capture pill). All
//! four are owned by `main.rs`'s `Daemon` and mapped onto layer-shell
//! surfaces via the `SurfaceRole` registry there.
//!
//! [`app`] (PLAN.md Stage 9) is a different shape from the other four: it is
//! not a daemon surface at all, but the **separate-process** window/editor —
//! a plain `iced::application`, run by `main.rs::run_window`, never touching
//! `Daemon`'s `SurfaceRole` registry. Stage 11 adds [`recorder`], the
//! recording state machine PLAN.md's tree sketch names — also not a
//! `SurfaceRole` (it draws nothing). Stage 12 adds [`tray`], which is
//! neither: no surface, no state-machine-with-a-view, just a served D-Bus
//! object — see that module's own doc comment for why it doesn't follow the
//! `view`/`subscription`/`Message` shape at all. Stage 14 adds [`editor`],
//! the real annotation editor rendered inside [`app`]'s `ViewState::Editor`
//! (also not a `SurfaceRole` — it's a body widget of the app window, not a
//! surface of its own); see its own doc comment for the canvas architecture.
//! Stage 16 adds two more window-process modules, following [`editor`]'s
//! shape rather than a daemon `SurfaceRole`'s: [`history`] (the capture
//! library, rendered inside [`app`]'s `ViewState::History`) and [`picker`]
//! (the `PickColor` client — its own async orchestration plus the pure
//! hex/decode helpers, called from *both* `dbus.rs`'s served method and, for
//! the CLI's stdout formatting, `main.rs`).

pub mod app;
pub mod countdown;
pub mod editor;
pub mod flash;
pub mod history;
pub mod overlay;
pub mod picker;
pub mod recorder;
pub mod toast;
pub mod tray;

use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use midgard::live::{AppearanceEvent, WatchOptions};
use midgard::theme::Color;
use midgard::{Chrome, Theme};

/// Where a process reads `theme.toml`: `--config-dir` (`config_dir`) when it
/// was given, else the Midgard config folder. The settings portal is asked for
/// the system's light or dark setting.
pub(crate) fn watch_options(config_dir: Option<&Path>) -> WatchOptions {
    WatchOptions {
        config_dir: config_dir.map(Path::to_path_buf),
        portal: true,
    }
}

/// Fold one report of the theme watcher into the theme a process draws with.
/// Both processes go through here, each with its own watcher.
///
/// Returns `true` when `theme` is now a different one. A theme that cannot be
/// loaded keeps the current one and costs one line on stderr.
pub(crate) fn follow_appearance(theme: &mut Arc<Theme>, event: AppearanceEvent) -> bool {
    match event {
        // The watcher's first report usually repeats the theme the process
        // started with.
        AppearanceEvent::Changed(new) if new == *theme => false,
        AppearanceEvent::Changed(new) => {
            *theme = new;
            true
        }
        AppearanceEvent::Rejected { error, kept: _ } => {
            eprintln!("skuggsja: theme: {error} \u{2014} keeping the current look");
            false
        }
    }
}

/// The daemon's theme, for the code that draws outside its event loop: the
/// tray icon is drawn on request by the D-Bus service. The daemon writes it
/// each time its theme changes.
#[derive(Debug, Clone, Default)]
pub(crate) struct SharedTheme(Arc<Mutex<Arc<Theme>>>);

impl SharedTheme {
    pub(crate) fn set(&self, theme: Arc<Theme>) {
        // A poisoned lock still holds a whole `Arc`, so it is safe to use.
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = theme;
    }

    pub(crate) fn get(&self) -> Arc<Theme> {
        Arc::clone(&self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

/// iced keys a subscription on a hash of its data. Two handles to the same
/// theme are the same subscription, whatever the theme in it is.
impl std::hash::Hash for SharedTheme {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        Arc::as_ptr(&self.0).hash(state);
    }
}

/// Classic in light mode, a theme with known colors for tests: a dark ground
/// for shell chrome and an ivory one for windows.
#[cfg(test)]
pub(crate) fn classic_theme() -> Theme {
    Theme::classic(midgard::theme::Mode::Light)
}

/// The darker and the lighter of a ground's text and background colors, in
/// that order. The two swap between light and dark mode, so anything that
/// needs a dark or a light color whatever the theme sorts them by brightness.
pub(crate) fn dark_and_light(theme: &Theme, chrome: Chrome) -> (Color, Color) {
    let ground = theme.ground(chrome);
    let brightness = |color: Color| u32::from(color.r) + u32::from(color.g) + u32::from(color.b);
    let (text, base) = (ground.text.primary, ground.surface.base);
    if brightness(text) <= brightness(base) {
        (text, base)
    } else {
        (base, text)
    }
}

/// What the watcher reports for a `theme.toml` it cannot use, made by the
/// loader itself.
#[cfg(test)]
pub(crate) fn rejected_event() -> AppearanceEvent {
    let dir = std::env::temp_dir().join(format!(
        "skuggsja-broken-theme-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    std::fs::create_dir_all(&dir).expect("scratch dir");
    std::fs::write(dir.join("theme.toml"), "not [[[ toml").expect("write");
    let loaded = midgard::live::current(&WatchOptions {
        config_dir: Some(dir.clone()),
        portal: false,
    });
    std::fs::remove_dir_all(&dir).ok();
    AppearanceEvent::Rejected {
        error: Arc::new(loaded.error.expect("a broken file is an error")),
        kept: Arc::new(loaded.theme),
    }
}

/// The themes a change to how something is drawn is tested against: both
/// built-in themes in both modes, so that nothing quietly assumes Classic.
#[cfg(test)]
pub(crate) fn every_theme() -> [(&'static str, Theme); 4] {
    use midgard::theme::Mode;
    [
        ("Classic light", Theme::classic(Mode::Light)),
        ("Classic dark", Theme::classic(Mode::Dark)),
        ("Index light", Theme::index(Mode::Light)),
        ("Index dark", Theme::index(Mode::Dark)),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn changed(theme: Theme) -> AppearanceEvent {
        AppearanceEvent::Changed(Arc::new(theme))
    }

    #[test]
    fn a_changed_theme_replaces_the_current_one() {
        let mut theme = Arc::new(classic_theme());
        for (name, next) in every_theme().into_iter().skip(1) {
            assert!(
                follow_appearance(&mut theme, changed(next.clone())),
                "{name}"
            );
            assert!(*theme == next, "{name}");
        }
    }

    #[test]
    fn the_same_theme_again_is_no_change() {
        let mut theme = Arc::new(classic_theme());
        assert!(!follow_appearance(&mut theme, changed(classic_theme())));
    }

    #[test]
    fn a_rejected_theme_keeps_the_current_one() {
        let mut theme = Arc::new(classic_theme());
        assert!(!follow_appearance(&mut theme, rejected_event()));
        assert!(*theme == classic_theme());
    }

    #[test]
    fn the_config_dir_decides_where_the_theme_is_read() {
        let options = watch_options(Some(Path::new("/scratch")));
        assert_eq!(options.config_dir.as_deref(), Some(Path::new("/scratch")));
        assert!(options.portal);
        assert_eq!(watch_options(None).config_dir, None);
    }

    #[test]
    fn a_shared_theme_hands_out_the_last_one_set() {
        let shared = SharedTheme::default();
        shared.clone().set(Arc::new(classic_theme()));
        assert!(*shared.get() == classic_theme());
    }

    #[test]
    fn shell_chrome_is_dark_and_app_windows_are_ivory() {
        let theme = classic_theme();
        let ink = Color::rgb(0x0C, 0x0A, 0x00);
        let ivory = Color::rgb(0xFF, 0xFF, 0xF0);

        let shell = theme.ground(Chrome::Shell);
        assert_eq!((shell.surface.base, shell.text.primary), (ink, ivory));
        let window = theme.ground(Chrome::Window);
        assert_eq!((window.surface.base, window.text.primary), (ivory, ink));
    }
}
