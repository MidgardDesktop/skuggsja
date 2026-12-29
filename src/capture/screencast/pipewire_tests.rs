//! The PipeWire thread against a private PipeWire: how a recording's stream
//! ends, and what must not end it.

use std::sync::mpsc::RecvTimeoutError;
use std::time::Instant;

use super::fakes::{FakeCast, PrivatePipeWire, PATIENCE};
use super::{CastControl, PipeWireStream, VideoFrame};

/// Read control messages up to `Ended`, returning the errors among them.
fn errors_until_ended(stream: &PipeWireStream) -> Vec<String> {
    let mut errors = Vec::new();
    loop {
        match stream.control().recv_timeout(PATIENCE) {
            Ok(CastControl::Ended) => return errors,
            Ok(CastControl::Error(why)) => errors.push(why),
            Ok(CastControl::Negotiated(_)) => {}
            Err(err) => panic!("the stream never ended ({err}), errors so far: {errors:?}"),
        }
    }
}

fn next_frame(stream: &PipeWireStream) -> VideoFrame {
    match stream.frames().recv_timeout(PATIENCE) {
        Ok(frame) => frame,
        Err(err) => panic!(
            "no frame arrived ({err}); control said {:?}",
            stream.control().try_iter().collect::<Vec<_>>()
        ),
    }
}

#[test]
fn a_cast_that_goes_away_ends_the_stream_without_an_error() {
    let Some(pipewire) = PrivatePipeWire::start() else {
        return;
    };
    let mut cast = FakeCast::start(pipewire.remote(), (64, 32), 10);
    let stream = PipeWireStream::connect_to(cast.node_id, Some(pipewire.remote())).unwrap();
    cast.wait_for_consumer();

    cast.close();

    assert_eq!(errors_until_ended(&stream), Vec::<String>::new());
}

#[test]
fn a_lost_pipewire_connection_ends_the_stream_with_the_reason() {
    let Some(mut pipewire) = PrivatePipeWire::start() else {
        return;
    };
    let cast = FakeCast::start(pipewire.remote(), (64, 32), 10);
    let stream = PipeWireStream::connect_to(cast.node_id, Some(pipewire.remote())).unwrap();
    cast.wait_for_consumer();

    pipewire.kill();

    let errors = errors_until_ended(&stream);
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(errors[0].contains("connection to PipeWire"), "{errors:?}");
}

#[test]
fn a_stream_never_moves_to_another_source() {
    let Some(pipewire) = PrivatePipeWire::start_with_session_manager() else {
        return;
    };
    let mut chosen = FakeCast::start(pipewire.remote(), (64, 32), 10);
    let _other = FakeCast::start(pipewire.remote(), (64, 32), 200);
    let stream = PipeWireStream::connect_to(chosen.node_id, Some(pipewire.remote())).unwrap();
    assert_eq!(next_frame(&stream).bytes[0], 10);

    chosen.close();

    let deadline = Instant::now() + PATIENCE;
    loop {
        match stream.frames().recv_timeout(PATIENCE) {
            Ok(frame) => assert_eq!(frame.bytes[0], 10, "a frame from another source"),
            Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => panic!("the stream never ended"),
        }
        assert!(Instant::now() < deadline, "the stream never ended");
    }
    assert_eq!(errors_until_ended(&stream), Vec::<String>::new());
}

/// The window can close between the compositor naming its node and the stream
/// being linked. No removal is ever seen then, because the node was gone before
/// this client looked.
#[test]
fn a_cast_gone_before_the_first_link_is_not_replaced_by_another_source() {
    let Some(pipewire) = PrivatePipeWire::start_with_session_manager() else {
        return;
    };
    let mut chosen = FakeCast::start(pipewire.remote(), (64, 32), 10);
    let _other = FakeCast::start(pipewire.remote(), (64, 32), 200);
    let node_id = chosen.node_id;
    chosen.close();

    let stream = PipeWireStream::connect_to(node_id, Some(pipewire.remote())).unwrap();

    match stream.frames().recv_timeout(PATIENCE) {
        Err(RecvTimeoutError::Disconnected) => {}
        Err(RecvTimeoutError::Timeout) => panic!("the stream never ended"),
        Ok(frame) => panic!("recorded a source of shade {}", frame.bytes[0]),
    }
    let errors = errors_until_ended(&stream);
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(errors[0].contains("target not found"), "{errors:?}");
}

#[test]
fn a_change_of_format_does_not_end_the_stream() {
    let Some(pipewire) = PrivatePipeWire::start_with_session_manager() else {
        return;
    };
    let cast = FakeCast::start(pipewire.remote(), (64, 32), 10);
    let stream = PipeWireStream::connect_to(cast.node_id, Some(pipewire.remote())).unwrap();
    assert_eq!(next_frame(&stream).width, 64);

    cast.resize(128, 64);

    let deadline = Instant::now() + PATIENCE;
    while next_frame(&stream).width != 128 {
        assert!(Instant::now() < deadline, "the new size never arrived");
    }
    let news: Vec<_> = stream.control().try_iter().collect();
    assert!(
        news.iter().all(|m| matches!(m, CastControl::Negotiated(_))),
        "{news:?}"
    );
}
