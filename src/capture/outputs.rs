//! Which screens are connected, asked once ([`connected`]) or followed for as
//! long as somebody listens ([`watch`]).
//!
//! # Why this exists
//!
//! A selection overlay belongs to one screen. When that screen is unplugged,
//! no input can reach the overlay any more, so nothing the user does ends the
//! selection. `iced_layershell` 0.19.1 does not report it either: it drops its
//! record of the surface first, and then finds no window to pass the closed
//! event on to. So the daemon has to hear it from the compositor.
//!
//! niri has no event for "a screen went away", but it sends the full list of
//! workspaces whenever one of them moves, and every connected screen has at
//! least one workspace. The screens named in that list are the connected ones.
//! Because these are events and not a poll, a screen that is gone for only a
//! moment is noticed too.

use std::io;

use iced::futures::channel::mpsc;
use iced::futures::{SinkExt, Stream};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

/// The names of the connected screens, or `None` if niri does not answer.
/// Blocking.
pub fn connected() -> Option<Vec<String>> {
    super::screencopy::niri_output_names()
}

/// The names of the connected screens: once at the start, and again after
/// every change. Dropping the stream closes the connection to niri.
///
/// It ends when niri cannot be asked. The daemon then learns that a screen is
/// gone only when the next selection is asked for (`dbus.rs`).
pub fn watch() -> impl Stream<Item = Vec<String>> {
    iced::stream::channel(4, async move |mut screens: mpsc::Sender<Vec<String>>| {
        let followed = async {
            let path = std::env::var_os(niri_ipc::socket::SOCKET_PATH_ENV)
                .ok_or_else(|| io::Error::other("NIRI_SOCKET is not set"))?;
            let niri = tokio::net::UnixStream::connect(path).await?;
            follow(niri, &mut screens).await
        };
        if let Err(err) = followed.await {
            eprintln!(
                "skuggsja: daemon: cannot follow which screens are connected ({err}) — a \
                 selection on an unplugged screen ends only when the next one is asked for"
            );
        }
    })
}

/// Asks for niri's event stream on `niri` and reports the screens from it.
/// Returns `Ok` when nobody listens any more.
///
/// `niri_ipc`'s own `Socket` would block a thread that nothing can stop, so
/// this speaks the protocol itself: one JSON value per line.
async fn follow(
    niri: impl AsyncRead + AsyncWrite + Unpin,
    screens: &mut mpsc::Sender<Vec<String>>,
) -> io::Result<()> {
    let mut niri = BufReader::new(niri);
    let mut request = serde_json::to_string(&niri_ipc::Request::EventStream)?;
    request.push('\n');
    niri.write_all(request.as_bytes()).await?;
    niri.flush().await?;

    let mut lines = niri.lines();
    let mut next = async || {
        let line = lines.next_line().await?;
        line.ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof))
    };
    let reply: niri_ipc::Reply = serde_json::from_str(&next().await?)?;
    reply.map_err(io::Error::other)?;

    loop {
        // A newer niri may send events this version does not know. They are
        // not about workspaces, so they are skipped like the ones it knows.
        let Ok(niri_ipc::Event::WorkspacesChanged { workspaces }) =
            serde_json::from_str(&next().await?)
        else {
            continue;
        };
        let mut names: Vec<String> = workspaces.into_iter().filter_map(|w| w.output).collect();
        names.sort_unstable();
        names.dedup();
        if screens.send(names).await.is_err() {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iced::futures::StreamExt;

    /// One `WorkspacesChanged` line, with one workspace on each of `outputs`.
    fn workspaces_on(outputs: &[Option<&str>]) -> String {
        let workspaces = outputs
            .iter()
            .zip(1..)
            .map(|(output, id)| niri_ipc::Workspace {
                id,
                idx: 1,
                name: None,
                output: output.map(str::to_string),
                is_urgent: false,
                is_active: true,
                is_focused: false,
                active_window_id: None,
            })
            .collect();
        let event = niri_ipc::Event::WorkspacesChanged { workspaces };
        serde_json::to_string(&event).expect("an event is valid JSON") + "\n"
    }

    /// Everything `follow` reports when niri answers with `answer` and hangs up.
    async fn reported(answer: String) -> (io::Result<()>, Vec<Vec<String>>) {
        let (ours, mut niri) = tokio::io::duplex(64 * 1024);
        niri.write_all(answer.as_bytes()).await.expect("it fits");
        let (mut screens, received) = mpsc::channel(8);
        let fake = async move {
            let mut request = String::new();
            BufReader::new(&mut niri)
                .read_line(&mut request)
                .await
                .expect("a request comes");
            assert_eq!(request, "\"EventStream\"\n");
        };
        let (result, ()) = tokio::join!(follow(ours, &mut screens), fake);
        drop(screens);
        (result, received.collect().await)
    }

    #[tokio::test]
    async fn every_change_of_the_workspaces_reports_the_screens_that_have_one() {
        let answer = [
            "{\"Ok\":\"Handled\"}\n".to_string(),
            workspaces_on(&[Some("eDP-1"), Some("DP-2"), Some("DP-2")]),
            "{\"SomethingNew\":{\"id\":1}}\n".to_string(),
            "{\"WorkspaceActivated\":{\"id\":1,\"focused\":true}}\n".to_string(),
            workspaces_on(&[Some("eDP-1"), Some("eDP-1")]),
            workspaces_on(&[None]),
        ];
        let (result, screens) = reported(answer.concat()).await;
        assert_eq!(
            screens,
            [vec!["DP-2", "eDP-1"], vec!["eDP-1"], Vec::<&str>::new()]
        );
        let ended = result.expect_err("niri hung up");
        assert_eq!(ended.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[tokio::test]
    async fn a_refused_event_stream_is_an_error_and_reports_no_screens() {
        let (result, screens) = reported("{\"Err\":\"no such request\"}\n".to_string()).await;
        assert_eq!(
            result.expect_err("refused").to_string(),
            "no such request".to_string()
        );
        assert!(screens.is_empty());
    }
}
