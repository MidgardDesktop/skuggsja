//! What the daemon does between "a screenshot was asked for" and "the
//! picture is taken": wait out the delay, and get the daemon's own countdown
//! and toasts off the screen.
//!
//! # The order, and why it is a module of its own
//!
//! 1. **Show the countdown**, if there is a delay.
//! 2. **Wait** with `tokio::time::sleep`. A waiting shot is a suspended task
//!    and holds no thread. It used to be a sleep in tokio's blocking pool,
//!    which has 512 threads: with that many delayed shots waiting, every
//!    other capture queued behind them without a word.
//! 3. **Clear the screen** ([`DaemonEvent::ClearScreen`]). Screencopy
//!    includes layer-shell surfaces, so whatever the daemon has mapped ends
//!    up in the picture. `main.rs` removes the countdown and the toasts, and
//!    answers once the surfaces are destroyed.
//! 4. **Capture**, on the blocking pool, after a last look at the
//!    compositor's own list of surfaces (the `gone` argument of [`take`]).
//! 5. **Give the screen back**: [`ClearedScreen`]'s `Drop` sends
//!    [`DaemonEvent::ScreenReleased`], and toasts that are still alive return.
//!
//! # Stopping a shot that is waiting
//!
//! Drop the future [`take`] returned. Nothing outside it holds the wait, and
//! if the screen was already cleared the drop gives it back.

use std::time::{Duration, Instant};

use iced::futures::channel::mpsc;
use iced::futures::StreamExt;

use crate::dbus::{run_blocking, DaemonEvent};

/// The longest a shot waits for the daemon's surfaces to go away.
///
/// Normally this takes a few frames. It is an upper limit for the cases with
/// no answer at all (an output unplugged at that moment, a stuck event loop):
/// a picture with a toast in it is better than no picture.
pub const CLEAR_LIMIT: Duration = Duration::from_secs(1);

/// Proof that the countdown and the toasts are being kept off the screen.
/// They may come back when this is dropped, on whichever path that happens:
/// picture taken, capture failed, or the whole call abandoned.
struct ClearedScreen {
    events: mpsc::Sender<DaemonEvent>,
}

impl Drop for ClearedScreen {
    fn drop(&mut self) {
        // A clone, because every new `futures` sender has one guaranteed slot
        // in the channel: this cannot fail because the channel is full. It
        // fails when the event loop is gone, and then there is no screen to
        // give back.
        let _ = self.events.clone().try_send(DaemonEvent::ScreenReleased);
    }
}

/// Waits `delay` seconds, clears the screen, and runs `capture`.
///
/// `gone` runs just before `capture`, on the same blocking thread, with the
/// number of surfaces the daemon still has mapped on purpose. In the daemon it
/// is `capture::screencopy::wait_for_layers`; tests pass a fake.
pub async fn take<T, G, C>(
    events: &mpsc::Sender<DaemonEvent>,
    delay: u32,
    gone: G,
    capture: C,
) -> Result<T, String>
where
    T: Send + 'static,
    G: FnOnce(usize) + Send + 'static,
    C: FnOnce() -> Result<T, String> + Send + 'static,
{
    if delay > 0 {
        let shown = events.clone().try_send(DaemonEvent::CountdownStarted {
            seconds: delay,
            started: Instant::now(),
        });
        if shown.is_err() {
            eprintln!(
                "skuggsja: daemon: could not show the delay countdown (the daemon's event \
                 loop is gone) — capturing anyway"
            );
        }
        tokio::time::sleep(Duration::from_secs(u64::from(delay))).await;
    }

    let (screen, left) = clear(events).await;
    run_blocking(move || {
        // Moved in, so that the screen is given back when the picture is
        // taken and not before, even if the caller is gone by then.
        let _screen = screen;
        if let Some(left) = left {
            gone(left);
        }
        capture()
    })
    .await
}

/// Asks for the screen to be cleared and waits for the answer: how many
/// surfaces the daemon still has. `None` when no answer came in time.
async fn clear(events: &mpsc::Sender<DaemonEvent>) -> (Option<ClearedScreen>, Option<usize>) {
    let (cleared, mut answer) = mpsc::channel(1);
    if events
        .clone()
        .try_send(DaemonEvent::ClearScreen { cleared })
        .is_err()
    {
        // The event loop is gone, and its surfaces with it.
        return (None, None);
    }
    let screen = ClearedScreen {
        events: events.clone(),
    };
    let left = tokio::time::timeout(CLEAR_LIMIT, answer.next())
        .await
        .ok()
        .flatten();
    if left.is_none() {
        eprintln!(
            "skuggsja: daemon: the countdown and notifications did not go away in time — \
             the picture may contain them"
        );
    }
    (Some(screen), left)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    type Log = Arc<Mutex<Vec<String>>>;

    fn note(log: &Log, what: impl Into<String>) {
        log.lock()
            .expect("no test panics with it")
            .push(what.into());
    }

    fn noted(log: &Log) -> Vec<String> {
        log.lock().expect("no test panics with it").clone()
    }

    /// Stands in for `main.rs`: writes down every event, and answers a
    /// request to clear the screen after `slow`.
    fn screen(log: &Log, slow: Duration) -> mpsc::Sender<DaemonEvent> {
        let (events, mut received) = mpsc::channel(8);
        let log = Arc::clone(log);
        tokio::spawn(async move {
            while let Some(event) = received.next().await {
                match event {
                    DaemonEvent::CountdownStarted { seconds, .. } => {
                        note(&log, format!("countdown {seconds}"));
                    }
                    DaemonEvent::ClearScreen { mut cleared } => {
                        note(&log, "clear");
                        tokio::time::sleep(slow).await;
                        note(&log, "surfaces destroyed");
                        let _ = cleared.try_send(1);
                    }
                    DaemonEvent::ScreenReleased => note(&log, "released"),
                    _ => note(&log, "something else"),
                }
            }
        });
        events
    }

    #[tokio::test(start_paused = true)]
    async fn the_countdown_is_removed_before_the_picture_is_taken() {
        let log = Log::default();
        let events = screen(&log, Duration::from_millis(50));
        let started = tokio::time::Instant::now();

        let (gone, capture) = (Arc::clone(&log), Arc::clone(&log));
        let result = take(
            &events,
            1,
            move |left| note(&gone, format!("{left} left")),
            move || {
                note(&capture, "captured");
                Ok(7)
            },
        )
        .await;
        assert_eq!(result, Ok(7));

        let waited = started.elapsed();
        assert!(waited >= Duration::from_millis(1050), "{waited:?}");
        assert!(waited < Duration::from_secs(2), "counted once: {waited:?}");
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert_eq!(
            noted(&log),
            [
                "countdown 1",
                "clear",
                "surfaces destroyed",
                "1 left",
                "captured",
                "released",
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_shot_without_a_delay_clears_the_toasts_and_shows_no_countdown() {
        let log = Log::default();
        let events = screen(&log, Duration::ZERO);
        let capture = Arc::clone(&log);
        take(
            &events,
            0,
            |_| {},
            move || {
                note(&capture, "captured");
                Ok(())
            },
        )
        .await
        .expect("the capture succeeds");
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert_eq!(
            noted(&log),
            ["clear", "surfaces destroyed", "captured", "released"]
        );
    }

    /// More than tokio's blocking pool has threads (512).
    #[tokio::test(start_paused = true)]
    async fn a_normal_shot_works_while_600_delayed_ones_wait() {
        const DELAY: u32 = 5;
        let events = screen(&Log::default(), Duration::ZERO);
        let started = tokio::time::Instant::now();
        let waiting: Vec<_> = (0..600)
            .map(|_| {
                let events = events.clone();
                tokio::spawn(async move {
                    take(&events, DELAY, |_| {}, || Ok(())).await?;
                    Ok::<_, String>(started.elapsed())
                })
            })
            .collect();
        // Let every one of them start waiting.
        tokio::time::sleep(Duration::from_millis(1)).await;

        let real = Instant::now();
        assert_eq!(take(&events, 0, |_| {}, || Ok(1)).await, Ok(1));
        assert!(
            real.elapsed() < Duration::from_secs(u64::from(DELAY) - 1),
            "queued behind the waiting shots for {:?}",
            real.elapsed()
        );
        assert!(waiting.iter().all(|shot| !shot.is_finished()));

        for shot in waiting {
            let waited = shot.await.expect("no panic").expect("it captures");
            assert!(waited >= Duration::from_secs(u64::from(DELAY)));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_screen_that_never_clears_does_not_stop_the_picture() {
        // Nobody reads the events, so nobody answers.
        let (events, _unread) = mpsc::channel(8);
        let started = tokio::time::Instant::now();
        assert_eq!(take(&events, 0, |_| {}, || Ok(1)).await, Ok(1));
        assert_eq!(started.elapsed().as_secs(), CLEAR_LIMIT.as_secs());
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_capture_gives_the_screen_back() {
        let log = Log::default();
        let events = screen(&log, Duration::ZERO);
        let result: Result<(), _> = take(&events, 0, |_| {}, || Err("no".to_string())).await;
        assert_eq!(result, Err("no".to_string()));
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert_eq!(noted(&log).last().map(String::as_str), Some("released"));
    }

    #[tokio::test(start_paused = true)]
    async fn an_abandoned_wait_neither_captures_nor_clears() {
        let log = Log::default();
        let events = screen(&log, Duration::ZERO);
        let capture = Arc::clone(&log);
        let shot = take(
            &events,
            5,
            |_| {},
            move || {
                note(&capture, "captured");
                Ok(())
            },
        );
        let gave_up = tokio::time::timeout(Duration::from_secs(2), shot).await;
        assert!(gave_up.is_err());
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(noted(&log), ["countdown 5"]);
    }
}
