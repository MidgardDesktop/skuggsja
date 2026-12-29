//! What the daemon does between "a screenshot was asked for" and "the caller
//! has its path": wait out the delay, take turns, and get the daemon's own
//! surfaces off the screen for the moment of the picture.
//!
//! # The order, and why it is a module of its own
//!
//! 1. **Wait out the delay** ([`wait`]), with the countdown on the screen. It
//!    is a `tokio::time::sleep`: a waiting shot is a suspended task and holds
//!    no thread. It used to be a sleep in tokio's blocking pool, which has 512
//!    threads: with that many delayed shots waiting, every other capture
//!    queued behind them without a word.
//! 2. **Take a turn** ([`Line::run`]). One shot at a time is captured, encoded
//!    and saved, so that a burst of requests holds one picture in memory and
//!    not one each. A shot joins the line after its delay, and an interactive
//!    region once the user has confirmed it, so neither holds up the others.
//! 3. **Clear the screen** ([`DaemonEvent::ClearScreen`], inside [`take`]).
//!    Screencopy includes layer-shell surfaces, so whatever the daemon has
//!    mapped ends up in the picture. `main.rs` removes the countdown, the
//!    toasts and a flash that is still fading, and answers once the surfaces
//!    are destroyed.
//! 4. **Capture**, on the blocking pool, after a last look at the
//!    compositor's own list of surfaces (the `gone` argument of [`take`]).
//! 5. **Give the screen back**: [`ClearedScreen`] sends
//!    [`DaemonEvent::ScreenReleased`], and toasts that are still alive return.
//!
//! The picture behind the selection overlay takes steps 1, 3, 4 and 5 without
//! a turn: it is taken before the user has chosen anything.
//!
//! # When something gets stuck
//!
//! A blocking call that never returns cannot be stopped, only left behind.
//! [`TURN_LIMIT`] and [`CAPTURE_LIMIT`] do that: the line moves on, and the
//! screen is given back, while the stuck shot keeps its caller waiting for a
//! result that may still come.
//!
//! # Stopping a shot that is waiting
//!
//! Drop its future. Nothing outside it holds the wait or the place in the
//! line, and if the screen was already cleared the drop gives it back.
//! [`Line::close`] ends the whole line when the daemon quits.

use std::future::Future;
use std::pin::pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use iced::futures::channel::mpsc;
use iced::futures::StreamExt;
use tokio::sync::Semaphore;

use crate::dbus::{run_blocking, DaemonEvent};

/// The longest a shot waits for the daemon's surfaces to go away.
///
/// Normally this takes a few frames. It is an upper limit for the cases with
/// no answer at all (an output unplugged at that moment, a stuck event loop):
/// a picture with a toast in it is better than no picture.
pub const CLEAR_LIMIT: Duration = Duration::from_secs(1);

/// How long a capture may keep the daemon's surfaces off the screen. Longer
/// than the capture's own limit on a compositor that does not answer
/// (`capture::screencopy`), so that this one is for a call with no limit.
pub const CAPTURE_LIMIT: Duration = Duration::from_secs(15);

/// How long one shot may keep the others waiting. A shot takes about a second;
/// this is for one that will never end, such as a save to a network disk that
/// is gone.
pub const TURN_LIMIT: Duration = Duration::from_secs(30);

/// The line in which the shots wait for each other. Clones share one line.
#[derive(Debug, Clone)]
pub struct Line {
    /// One permit: the turn. tokio's semaphore hands it out in the order in
    /// which it was asked for.
    turn: Arc<Semaphore>,
}

impl Default for Line {
    fn default() -> Self {
        Self {
            turn: Arc::new(Semaphore::new(1)),
        }
    }
}

impl Line {
    /// Waits for a turn, then does `work`, then lets the next one go.
    ///
    /// `work` must not own a picture before it runs, or every shot in the line
    /// holds one. The exception is a confirmed region: its picture is older
    /// than the selection.
    ///
    /// Work that takes longer than [`TURN_LIMIT`] loses its turn but is still
    /// finished, and the caller still gets its result.
    pub async fn run<T>(&self, work: impl Future<Output = Result<T, String>>) -> Result<T, String> {
        let turn = self
            .turn
            .acquire()
            .await
            .map_err(|_| "the daemon is shutting down".to_string())?;
        let mut work = pin!(work);
        match tokio::time::timeout(TURN_LIMIT, work.as_mut()).await {
            Ok(result) => result,
            Err(_) => {
                eprintln!(
                    "skuggsja: daemon: a screenshot is still not saved after {} s — the next \
                     one no longer waits for it",
                    TURN_LIMIT.as_secs()
                );
                drop(turn);
                work.await
            }
        }
    }

    /// The daemon is quitting: every shot that has not had its turn fails now.
    /// The one that has it goes on.
    pub fn close(&self) {
        self.turn.close();
    }
}

/// Proof that the countdown, the toasts and the flash are being kept off the
/// screen. They may come back after [`Self::release`], or when this is dropped
/// on whichever path that happens: capture panicked, or the whole call
/// abandoned.
struct ClearedScreen {
    events: mpsc::Sender<DaemonEvent>,
    released: AtomicBool,
}

impl ClearedScreen {
    /// Gives the screen back. Only the first call counts.
    fn release(&self) {
        if self.released.swap(true, Ordering::AcqRel) {
            return;
        }
        // A clone, because every new `futures` sender has one guaranteed slot
        // in the channel: this cannot fail because the channel is full. It
        // fails when the event loop is gone, and then there is no screen to
        // give back.
        let _ = self.events.clone().try_send(DaemonEvent::ScreenReleased);
    }
}

impl Drop for ClearedScreen {
    fn drop(&mut self) {
        self.release();
    }
}

/// Waits out a shot's delay of `delay` seconds, with the countdown showing.
pub async fn wait(events: &mpsc::Sender<DaemonEvent>, delay: u32) {
    if delay == 0 {
        return;
    }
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

/// Clears the screen and runs `capture`, now.
///
/// `gone` runs just before `capture`, on the same blocking thread, with the
/// number of surfaces the daemon still has mapped on purpose. In the daemon it
/// is `capture::screencopy::wait_for_layers`; tests pass a fake.
pub async fn take<T, G, C>(
    events: &mpsc::Sender<DaemonEvent>,
    gone: G,
    capture: C,
) -> Result<T, String>
where
    T: Send + 'static,
    G: FnOnce(usize) + Send + 'static,
    C: FnOnce() -> Result<T, String> + Send + 'static,
{
    let (screen, left) = clear(events).await;
    let screen = screen.map(Arc::new);
    let held = screen.clone();
    let mut running = pin!(run_blocking(move || {
        if let Some(left) = left {
            gone(left);
        }
        let result = capture();
        // Here, so that the screen is given back when the picture is taken,
        // even if the caller is gone by then.
        if let Some(held) = held {
            held.release();
        }
        result
    }));
    match tokio::time::timeout(CAPTURE_LIMIT, running.as_mut()).await {
        Ok(result) => result,
        Err(_) => {
            eprintln!(
                "skuggsja: daemon: a capture has not ended after {} s — notifications may \
                 show again",
                CAPTURE_LIMIT.as_secs()
            );
            if let Some(screen) = screen {
                screen.release();
            }
            running.await
        }
    }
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
        released: AtomicBool::new(false),
    };
    let left = tokio::time::timeout(CLEAR_LIMIT, answer.next())
        .await
        .ok()
        .flatten();
    if left.is_none() {
        eprintln!(
            "skuggsja: daemon: the daemon's own surfaces did not go away in time — \
             the picture may contain them"
        );
    }
    (Some(screen), left)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Mutex;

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

    /// One whole shot outside the line: the delay, then the picture.
    async fn take<T, G, C>(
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
        wait(events, delay).await;
        super::take(events, gone, capture).await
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

    /// Counts the shots that are between "captured" and "saved", which is when
    /// a shot holds a picture.
    #[derive(Default)]
    struct Pictures {
        now: AtomicUsize,
        most: AtomicUsize,
    }

    impl Pictures {
        fn taken(&self) {
            let now = self.now.fetch_add(1, Ordering::SeqCst) + 1;
            self.most.fetch_max(now, Ordering::SeqCst);
        }

        fn saved(&self) {
            self.now.fetch_sub(1, Ordering::SeqCst);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn of_200_shots_at_once_one_holds_a_picture_and_each_gets_its_own_result() {
        let events = screen(&Log::default(), Duration::ZERO);
        let line = Line::default();
        let pictures = Arc::new(Pictures::default());
        let shots: Vec<_> = (0..200)
            .map(|n| {
                let (events, line) = (events.clone(), line.clone());
                let pictures = Arc::clone(&pictures);
                tokio::spawn(async move {
                    line.run(async {
                        let taken = Arc::clone(&pictures);
                        let picture = super::take(
                            &events,
                            |_| {},
                            move || {
                                taken.taken();
                                Ok(n)
                            },
                        )
                        .await?;
                        run_blocking(move || {
                            std::thread::sleep(Duration::from_micros(200));
                            pictures.saved();
                            Ok(picture)
                        })
                        .await
                    })
                    .await
                })
            })
            .collect();
        for (n, shot) in shots.into_iter().enumerate() {
            assert_eq!(shot.await.expect("no panic"), Ok(n));
        }
        assert_eq!(pictures.most.load(Ordering::SeqCst), 1);
    }

    /// Starts a shot that takes a second and notes when it begins and ends.
    async fn queue(
        log: &Log,
        line: &Line,
        name: &'static str,
        delay: u64,
    ) -> tokio::task::JoinHandle<Result<(), String>> {
        let (log, line) = (Arc::clone(log), line.clone());
        let shot = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(delay)).await;
            line.run(async {
                note(&log, format!("{name} starts"));
                tokio::time::sleep(Duration::from_secs(1)).await;
                note(&log, format!("{name} ends"));
                Ok(())
            })
            .await
        });
        // Let it reach the line, or its delay, before the next one.
        tokio::time::sleep(Duration::from_millis(1)).await;
        shot
    }

    #[tokio::test(start_paused = true)]
    async fn shots_are_taken_in_the_order_they_join_and_a_delay_is_waited_out_first() {
        let log = Log::default();
        let line = Line::default();
        let shots = [
            queue(&log, &line, "delayed", 2).await,
            queue(&log, &line, "a", 0).await,
            queue(&log, &line, "b", 0).await,
            queue(&log, &line, "c", 0).await,
        ];
        for shot in shots {
            assert_eq!(shot.await.expect("no panic"), Ok(()));
        }
        assert_eq!(
            noted(&log),
            [
                "a starts",
                "a ends",
                "b starts",
                "b ends",
                "c starts",
                "c ends",
                "delayed starts",
                "delayed ends"
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_save_lets_the_next_shot_go() {
        let line = Line::default();
        let failed: Result<(), _> = line.run(async { Err("disk full".to_string()) }).await;
        assert_eq!(failed, Err("disk full".to_string()));
        assert_eq!(line.run(async { Ok(1) }).await, Ok(1));
    }

    #[tokio::test(start_paused = true)]
    async fn a_stuck_save_holds_the_line_for_a_while_and_still_answers_later() {
        let line = Line::default();
        let (mut disk_is_back, mut disk) = mpsc::channel::<()>(1);
        let stuck = tokio::spawn({
            let line = line.clone();
            async move {
                line.run(async {
                    let _ = disk.next().await;
                    Ok("saved late")
                })
                .await
            }
        });
        tokio::time::sleep(Duration::from_millis(1)).await;

        let started = tokio::time::Instant::now();
        let next = tokio::time::timeout(TURN_LIMIT * 2, line.run(async { Ok(1) })).await;
        assert_eq!(next, Ok(Ok(1)));
        assert!(started.elapsed() <= TURN_LIMIT, "{:?}", started.elapsed());

        assert!(!stuck.is_finished());
        disk_is_back.try_send(()).expect("it still waits");
        assert_eq!(stuck.await.expect("no panic"), Ok("saved late"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_stuck_capture_gives_the_screen_back_once() {
        let log = Log::default();
        let events = screen(&log, Duration::ZERO);
        let (compositor_is_back, compositor) = std::sync::mpsc::channel::<()>();
        let stuck = tokio::spawn(async move {
            super::take(
                &events,
                |_| {},
                move || {
                    let _ = compositor.recv();
                    Ok(1)
                },
            )
            .await
        });
        // The paused clock does not move by itself while a blocking call runs.
        while noted(&log).len() < 2 {
            tokio::task::yield_now().await;
        }
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
        assert_eq!(noted(&log), ["clear", "surfaces destroyed"]);
        tokio::time::advance(CAPTURE_LIMIT).await;
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
        assert_eq!(noted(&log).last().map(String::as_str), Some("released"));

        compositor_is_back.send(()).expect("it still waits");
        assert_eq!(stuck.await.expect("no panic"), Ok(1));
        tokio::time::sleep(Duration::from_millis(1)).await;
        let released = noted(&log).iter().filter(|e| *e == "released").count();
        assert_eq!(released, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_closed_line_refuses_the_waiting_shots_and_finishes_the_running_one() {
        let log = Log::default();
        let line = Line::default();
        let running = queue(&log, &line, "running", 0).await;
        let waiting = queue(&log, &line, "waiting", 0).await;
        line.close();
        let refused = Err("the daemon is shutting down".to_string());
        assert_eq!(waiting.await.expect("no panic"), refused);
        assert_eq!(running.await.expect("no panic"), Ok(()));
        assert_eq!(line.run(async { Ok(()) }).await, refused);
        assert_eq!(noted(&log), ["running starts", "running ends"]);
    }
}
