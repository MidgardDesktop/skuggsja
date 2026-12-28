//! Stand-ins for the two services a cast needs, for tests only.
//!
//! [`PrivatePipeWire`] is a second PipeWire with its own runtime directory, and
//! [`FakeCast`] plays the compositor's part on it. [`FakeCompositor`] serves
//! `org.gnome.Mutter.ScreenCast` on a bus of its own. Nothing here can reach the
//! real session: no hardware is opened, and every address is passed explicitly
//! rather than read from (or written to) this process's environment.
//!
//! The programs are looked up at run time. Where one is missing the constructor
//! answers `None` and the test skips with a message, because CI installs only
//! the libraries.

use std::collections::HashMap;
use std::io::BufRead;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use zbus::object_server::SignalEmitter;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};
use zbus::Connection;

use super::{buffers_pod, serialize_pod, CastControl, NegotiatedFormat, PipeWireStream};

/// How long any single step may take. Generous: the happy path is milliseconds.
pub(crate) const PATIENCE: Duration = Duration::from_secs(10);

/// A child process that is killed and reaped when the test ends.
struct Reaped(Child);

impl Reaped {
    fn kill(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Drop for Reaped {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Start `command`, or `None` (with a note) when the program is not installed.
fn spawn_if_installed(command: &mut Command) -> Option<Reaped> {
    match command.spawn() {
        Ok(child) => Some(Reaped(child)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("SKIPPED: {:?} is not installed", command.get_program());
            None
        }
        Err(err) => panic!("could not start {:?}: {err}", command.get_program()),
    }
}

// ---------------------------------------------------------------------------
// PipeWire
// ---------------------------------------------------------------------------

/// Only what a client needs to publish and consume a video node.
const PIPEWIRE_CONFIG: &str = r#"
context.properties = { core.daemon = true, core.name = pipewire-0 }
context.spa-libs = { support.* = support/libspa-support }
context.modules = [
    { name = libpipewire-module-protocol-native }
    { name = libpipewire-module-metadata }
    { name = libpipewire-module-client-node }
    { name = libpipewire-module-client-device }
    { name = libpipewire-module-adapter }
    { name = libpipewire-module-link-factory }
    { name = libpipewire-module-session-manager }
    { name = libpipewire-module-access }
]
"#;

pub(crate) struct PrivatePipeWire {
    // Dropped in this order: the session manager before the daemon it uses.
    _session_manager: Option<Reaped>,
    daemon: Reaped,
    dir: PathBuf,
}

impl PrivatePipeWire {
    /// PipeWire alone: nodes come and go, but nothing links them.
    pub(crate) fn start() -> Option<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "skuggsja-pw-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let config = dir.join("private.conf");
        std::fs::write(&config, PIPEWIRE_CONFIG).unwrap();

        let mut command = Command::new("pipewire");
        command.arg("-c").arg(&config);
        let daemon = spawn_if_installed(Self::isolate(&mut command, &dir))?;

        let socket = dir.join("pipewire-0");
        let deadline = Instant::now() + PATIENCE;
        while !socket.exists() {
            assert!(
                Instant::now() < deadline,
                "the private PipeWire never came up"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        Some(Self {
            _session_manager: None,
            daemon,
            dir,
        })
    }

    /// PipeWire with WirePlumber linking streams to their targets, as on a real
    /// desktop. Its `policy` profile has no device monitors, so no camera or
    /// sound card is ever opened.
    pub(crate) fn start_with_session_manager() -> Option<Self> {
        let mut private = Self::start()?;
        let mut command = Command::new("wireplumber");
        command.args(["-p", "policy"]);
        private._session_manager = Some(spawn_if_installed(Self::isolate(
            &mut command,
            &private.dir,
        ))?);
        Some(private)
    }

    fn isolate<'a>(command: &'a mut Command, dir: &PathBuf) -> &'a mut Command {
        command
            .env_remove("PIPEWIRE_REMOTE")
            .env("PIPEWIRE_RUNTIME_DIR", dir)
            .env("XDG_RUNTIME_DIR", dir)
            .env("XDG_CONFIG_HOME", dir)
            .env("XDG_STATE_HOME", dir)
            .env("XDG_CACHE_HOME", dir)
            .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
    }

    /// The absolute socket path, which PipeWire accepts as a remote name.
    pub(crate) fn remote(&self) -> String {
        self.dir.join("pipewire-0").display().to_string()
    }

    pub(crate) fn kill(&mut self) {
        self.daemon.kill();
    }
}

impl Drop for PrivatePipeWire {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

enum CastCommand {
    Resize(u32, u32),
    Close,
}

/// What the compositor puts on PipeWire for one cast: a BGRx, LINEAR video node
/// whose "dmabufs" are memfds, every byte of them `shade`.
pub(crate) struct FakeCast {
    pub(crate) node_id: u32,
    commands: pipewire::channel::Sender<CastCommand>,
    consumer: Receiver<()>,
    thread: Option<JoinHandle<()>>,
}

impl FakeCast {
    pub(crate) fn start(remote: String, size: (u32, u32), shade: u8) -> Self {
        let (commands, command_rx) = pipewire::channel::channel();
        let (node_tx, node_rx) = std::sync::mpsc::channel();
        let (consumer_tx, consumer) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            cast_thread(remote, size, shade, command_rx, node_tx, consumer_tx)
        });
        let node_id = node_rx
            .recv_timeout(PATIENCE)
            .expect("the fake cast never got a node");
        Self {
            node_id,
            commands,
            consumer,
            thread: Some(thread),
        }
    }

    /// Wait until this app's own stream exists on the same PipeWire.
    pub(crate) fn wait_for_consumer(&self) {
        self.consumer
            .recv_timeout(PATIENCE)
            .expect("the recording never connected");
    }

    /// Renegotiate, as the compositor does when a window is resized.
    pub(crate) fn resize(&self, width: u32, height: u32) {
        let _ = self.commands.send(CastCommand::Resize(width, height));
    }

    /// Take the node away, as the compositor does when the window closes.
    pub(crate) fn close(&mut self) {
        let _ = self.commands.send(CastCommand::Close);
        if let Some(thread) = self.thread.take() {
            thread.join().unwrap();
        }
    }
}

impl Drop for FakeCast {
    fn drop(&mut self) {
        self.close();
    }
}

struct CastState {
    shade: u8,
    format: Option<NegotiatedFormat>,
    node: Option<Sender<u32>>,
}

fn cast_thread(
    remote: String,
    size: (u32, u32),
    shade: u8,
    commands: pipewire::channel::Receiver<CastCommand>,
    node: Sender<u32>,
    consumer: Sender<()>,
) {
    use pipewire::spa::pod::Pod;
    use pipewire::stream::{StreamFlags, StreamState};

    let main_loop = pipewire::main_loop::MainLoopRc::new(None).unwrap();
    let context = pipewire::context::ContextRc::new(&main_loop, None).unwrap();
    let core = context
        .connect_rc(Some(pipewire::properties::properties! {
            *pipewire::keys::REMOTE_NAME => remote,
        }))
        .unwrap();
    let registry = core.get_registry_rc().unwrap();
    let _registry_listener = registry
        .add_listener_local()
        .global(move |global| {
            let class = global
                .props
                .and_then(|props| props.get(*pipewire::keys::MEDIA_CLASS));
            if class == Some("Stream/Input/Video") {
                let _ = consumer.send(());
            }
        })
        .register();

    let stream = pipewire::stream::StreamRc::new(
        core.clone(),
        "fake cast",
        pipewire::properties::properties! {
            *pipewire::keys::MEDIA_CLASS => "Video/Source",
        },
    )
    .unwrap();

    let _commands = commands.attach(main_loop.loop_(), {
        let main_loop = main_loop.clone();
        let stream = stream.clone();
        move |command| match command {
            CastCommand::Close => main_loop.quit(),
            CastCommand::Resize(width, height) => {
                let offer = offer_pod(width, height);
                stream
                    .update_params(&mut [Pod::from_bytes(&offer).unwrap()])
                    .unwrap();
            }
        }
    });

    let _listener = stream
        .add_local_listener_with_user_data(CastState {
            shade,
            format: None,
            node: Some(node),
        })
        .state_changed(|stream, state, _old, new| {
            if new == StreamState::Paused {
                if let Some(node) = state.node.take() {
                    let _ = node.send(stream.node_id());
                }
            }
        })
        .param_changed(|stream, state, id, param| {
            let Some(param) = param else { return };
            if id != pipewire::spa::param::ParamType::Format.as_raw() {
                return;
            }
            let mut info = pipewire::spa::param::video::VideoInfoRaw::new();
            info.parse(param).unwrap();
            let format = NegotiatedFormat {
                width: info.size().width,
                height: info.size().height,
                modifier: info.modifier(),
                framerate: (0, 1),
                max_framerate: (60, 1),
            };
            state.format = Some(format);
            let buffers = buffers_pod(&format).unwrap();
            stream
                .update_params(&mut [Pod::from_bytes(&buffers).unwrap()])
                .unwrap();
        })
        .add_buffer(|_stream, state, buffer| {
            let format = state.format.expect("buffers before a format");
            // SAFETY: PipeWire hands over a live buffer with one data block to
            // fill in; the memfd is written before anyone else can see it.
            unsafe {
                let fd = libc::memfd_create(c"fake-dmabuf".as_ptr(), libc::MFD_CLOEXEC);
                assert!(fd >= 0);
                let pixels = vec![state.shade; format.packed_len()];
                let wrote = libc::write(fd, pixels.as_ptr().cast(), pixels.len());
                assert_eq!(wrote, pixels.len() as isize);
                let data = &mut *(*(*buffer).buffer).datas;
                data.type_ = pipewire::spa::sys::SPA_DATA_DmaBuf;
                data.flags = pipewire::spa::sys::SPA_DATA_FLAG_READWRITE;
                data.fd = fd.into();
                data.mapoffset = 0;
                data.maxsize = pixels.len() as u32;
                data.data = std::ptr::null_mut();
            }
        })
        .remove_buffer(|_stream, _state, buffer| {
            // SAFETY: the fd `add_buffer` put there, closed exactly once.
            unsafe {
                libc::close((*(*(*buffer).buffer).datas).fd as i32);
            }
        })
        .process(|stream, state| {
            let Some(format) = state.format else { return };
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            if let Some(data) = buffer.datas_mut().first_mut() {
                let chunk = data.chunk_mut();
                *chunk.offset_mut() = 0;
                *chunk.stride_mut() = (format.width * 4) as i32;
                *chunk.size_mut() = 1;
            }
        })
        .register()
        .unwrap();

    let offer = offer_pod(size.0, size.1);
    stream
        .connect(
            pipewire::spa::utils::Direction::Output,
            None,
            StreamFlags::DRIVER | StreamFlags::ALLOC_BUFFERS,
            &mut [Pod::from_bytes(&offer).unwrap()],
        )
        .unwrap();

    let timer = main_loop.loop_().add_timer({
        let stream = stream.clone();
        move |_| {
            if stream.state() == StreamState::Streaming {
                // SAFETY: called on the loop's own thread with a live stream.
                unsafe { pipewire::sys::pw_stream_trigger_process(stream.as_raw_ptr()) };
            }
        }
    });
    let tick = Some(Duration::from_millis(10));
    timer.update_timer(tick, tick).into_result().unwrap();

    main_loop.run();
    let _ = stream.disconnect();
}

/// One fixed size, in the compositor's only format.
fn offer_pod(width: u32, height: u32) -> Vec<u8> {
    use pipewire::spa::param::format::{FormatProperties, MediaSubtype, MediaType};
    use pipewire::spa::param::video::VideoFormat;
    use pipewire::spa::param::ParamType;
    use pipewire::spa::pod::{Object, Property, PropertyFlags, Value};
    use pipewire::spa::utils::{Fraction, Id, Rectangle, SpaTypes};

    let id = |raw| Value::Id(Id(raw));
    serialize_pod(Value::Object(Object {
        type_: SpaTypes::ObjectParamFormat.as_raw(),
        id: ParamType::EnumFormat.as_raw(),
        properties: vec![
            Property::new(
                FormatProperties::MediaType.as_raw(),
                id(MediaType::Video.as_raw()),
            ),
            Property::new(
                FormatProperties::MediaSubtype.as_raw(),
                id(MediaSubtype::Raw.as_raw()),
            ),
            Property::new(
                FormatProperties::VideoFormat.as_raw(),
                id(VideoFormat::BGRx.as_raw()),
            ),
            Property {
                key: FormatProperties::VideoModifier.as_raw(),
                flags: PropertyFlags::MANDATORY,
                value: Value::Long(super::DRM_FORMAT_MOD_LINEAR as i64),
            },
            Property::new(
                FormatProperties::VideoSize.as_raw(),
                Value::Rectangle(Rectangle { width, height }),
            ),
            Property::new(
                FormatProperties::VideoFramerate.as_raw(),
                Value::Fraction(Fraction { num: 0, denom: 1 }),
            ),
        ],
    }))
    .unwrap()
}

/// A [`PipeWireStream`] fed by the test instead of by PipeWire.
pub(crate) fn stream_from_channels(
    control: Receiver<CastControl>,
    frames: Receiver<super::VideoFrame>,
) -> PipeWireStream {
    let (stop, _) = pipewire::channel::channel();
    PipeWireStream {
        control,
        frames,
        stop,
        thread: None,
        dropped: Arc::new(AtomicU64::new(0)),
    }
}

// ---------------------------------------------------------------------------
// The compositor's D-Bus half
// ---------------------------------------------------------------------------

const SESSION_PATH: &str = "/org/gnome/Mutter/ScreenCast/Session/u1";
const STREAM_PATH: &str = "/org/gnome/Mutter/ScreenCast/Stream/u1";

struct FakeScreenCast;

#[zbus::interface(name = "org.gnome.Mutter.ScreenCast")]
impl FakeScreenCast {
    fn create_session(&self, _properties: HashMap<String, OwnedValue>) -> OwnedObjectPath {
        OwnedObjectPath::try_from(SESSION_PATH).unwrap()
    }

    #[zbus(property)]
    fn version(&self) -> i32 {
        4
    }
}

struct FakeSession {
    stopped: Arc<AtomicBool>,
}

#[zbus::interface(name = "org.gnome.Mutter.ScreenCast.Session")]
impl FakeSession {
    fn record_monitor(
        &self,
        _connector: String,
        _properties: HashMap<String, OwnedValue>,
    ) -> OwnedObjectPath {
        OwnedObjectPath::try_from(STREAM_PATH).unwrap()
    }

    fn record_window(&self, _properties: HashMap<String, OwnedValue>) -> OwnedObjectPath {
        OwnedObjectPath::try_from(STREAM_PATH).unwrap()
    }

    async fn start(&self, #[zbus(connection)] connection: &Connection) {
        let emitter = SignalEmitter::new(connection, STREAM_PATH).unwrap();
        FakeStream::pipe_wire_stream_added(&emitter, 1)
            .await
            .unwrap();
    }

    fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
    }

    #[zbus(signal)]
    async fn closed(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}

struct FakeStream;

#[zbus::interface(name = "org.gnome.Mutter.ScreenCast.Stream")]
impl FakeStream {
    #[zbus(property)]
    fn parameters(&self) -> HashMap<String, Value<'static>> {
        HashMap::new()
    }

    #[zbus(signal, name = "PipeWireStreamAdded")]
    async fn pipe_wire_stream_added(emitter: &SignalEmitter<'_>, node_id: u32) -> zbus::Result<()>;
}

/// The compositor's screencast interface on a bus of its own.
pub(crate) struct FakeCompositor {
    connection: Connection,
    address: String,
    stopped: Arc<AtomicBool>,
    _bus: Reaped,
}

impl FakeCompositor {
    pub(crate) async fn start() -> Option<Self> {
        let mut bus = spawn_if_installed(
            Command::new("dbus-daemon")
                .args(["--session", "--nofork", "--nopidfile", "--print-address=1"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null()),
        )?;
        let mut address = String::new();
        std::io::BufReader::new(bus.0.stdout.take().unwrap())
            .read_line(&mut address)
            .unwrap();
        let address = address.trim().to_string();

        let stopped = Arc::new(AtomicBool::new(false));
        let session = FakeSession {
            stopped: Arc::clone(&stopped),
        };
        let connection = zbus::connection::Builder::address(address.as_str())
            .unwrap()
            .serve_at("/org/gnome/Mutter/ScreenCast", FakeScreenCast)
            .unwrap()
            .serve_at(SESSION_PATH, session)
            .unwrap()
            .serve_at(STREAM_PATH, FakeStream)
            .unwrap()
            .name("org.gnome.Mutter.ScreenCast")
            .unwrap()
            .build()
            .await
            .unwrap();
        Some(Self {
            connection,
            address,
            stopped,
            _bus: bus,
        })
    }

    /// A second connection to the same bus, for the code under test.
    pub(crate) async fn client(&self) -> Connection {
        zbus::connection::Builder::address(self.address.as_str())
            .unwrap()
            .build()
            .await
            .unwrap()
    }

    /// End the cast, as the compositor does when the window closes.
    pub(crate) async fn close_cast(&self) {
        let emitter = SignalEmitter::new(&self.connection, SESSION_PATH).unwrap();
        FakeSession::closed(&emitter).await.unwrap();
    }

    /// Whether anybody called `Session.Stop`.
    pub(crate) fn was_stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }
}
