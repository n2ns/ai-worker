//! A real Host on a fresh root, and a TCP relay in front of it whose connections can be cut.

use nexus_link::{Config, Link, LinkState, Session, SessionEvent, SessionInfo, Wake};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{Shutdown, TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering},
        mpsc::{self, Receiver},
    },
    thread,
    time::Duration,
};

pub const SOON: Duration = Duration::from_secs(10);
/// Long enough for what should not come to come.
pub const QUIET: Duration = Duration::from_millis(500);

/// A directory of one test, removed at its end.
pub struct Dir(pub PathBuf);

impl Dir {
    pub fn new() -> Self {
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let count = COUNT.fetch_add(1, Ordering::Relaxed);
        let name = format!("nexus-link-{}-{count}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub struct Host {
    process: Child,
    pub relay: Relay,
    // Removed after the process has ended.
    pub dir: Dir,
}

impl Host {
    pub fn start() -> Self {
        let dir = Dir::new();
        let (process, port) = serve(&dir.0);
        let relay = Relay::start(port);
        Self {
            process,
            relay,
            dir,
        }
    }

    /// Stop the Host and start it again on the same root; the relay leads to it as before.
    pub fn restart(&mut self) {
        if self.process.try_wait().unwrap().is_none() {
            self.stop();
        }
        let (process, port) = serve(&self.dir.0);
        self.process = process;
        self.relay.state.lock().unwrap().port = port;
    }

    /// It can be started again with `restart`.
    pub fn stop(&mut self) {
        // Only Unix has a signal that lets the Host end in its own time.
        if cfg!(unix) {
            let pid = self.process.id().to_string();
            assert!(Command::new("kill").arg(pid).status().unwrap().success());
        } else {
            self.process.kill().unwrap();
        }
        self.process.wait().unwrap();
    }

    /// Connect a program through `relay`, with the state file `name`.
    pub fn link(&self, relay: &Relay, name: &str) -> (Link, Receiver<LinkState>) {
        let mut config = Config::new(relay.address(), self.dir.0.join(name));
        config.reconnect_min = Duration::from_millis(20);
        config.reconnect_max = Duration::from_millis(100);
        let (link, states) = Link::start(config).unwrap();
        assert_eq!(states.recv_timeout(SOON), Ok(LinkState::Connected));
        (link, states)
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

fn serve(root: &Path) -> (Child, u16) {
    let program = std::env::var_os("NEXUS_TEST_HOST")
        .expect("set NEXUS_TEST_HOST to the n2n-nexus-host executable");
    let mut command = Command::new(program);
    command
        .args(["serve", "--host", "127.0.0.1", "--port", "0", "--root"])
        .arg(root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    // The Host must not pick up the settings of the developer.
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("NEXUS_") {
            command.env_remove(name);
        }
    }
    let mut process = command.spawn().unwrap();
    let mut lines = BufReader::new(process.stderr.take().unwrap()).lines();
    let ready = lines.by_ref().map_while(Result::ok).find_map(|line| {
        let (_, address) = line.split_once("listening on http://")?;
        let address = address.split_whitespace().next()?;
        address.rsplit_once(':')?.1.parse().ok()
    });
    let Some(port) = ready else {
        let _ = process.kill();
        let _ = process.wait();
        panic!("the Host ended before it was ready");
    };
    thread::spawn(move || lines.map_while(Result::ok).for_each(drop));
    (process, port)
}

struct RelayState {
    port: u16,
    cut: bool,
    /// What a program sends is swallowed, and so are the answers.
    mute: bool,
    streams: Vec<TcpStream>,
}

pub struct Relay {
    port: u16,
    state: Arc<Mutex<RelayState>>,
}

impl Relay {
    pub fn start(port: u16) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let own = listener.local_addr().unwrap().port();
        let state = Arc::new(Mutex::new(RelayState {
            port,
            cut: false,
            mute: false,
            streams: Vec::new(),
        }));
        let shared = state.clone();
        thread::spawn(move || {
            for near in listener.incoming().map_while(Result::ok) {
                let mut state = shared.lock().unwrap();
                if state.cut {
                    continue;
                }
                let Ok(far) = TcpStream::connect(("127.0.0.1", state.port)) else {
                    continue;
                };
                for (from, to) in [(&near, &far), (&far, &near)] {
                    state.streams.push(from.try_clone().unwrap());
                    let (from, to) = (from.try_clone().unwrap(), to.try_clone().unwrap());
                    let shared = shared.clone();
                    thread::spawn(move || copy(from, to, &shared));
                }
            }
        });
        Self { port: own, state }
    }

    pub fn address(&self) -> String {
        format!("127.0.0.1:{}", self.port)
    }

    /// Another way to the same Host.
    pub fn another(&self) -> Self {
        Self::start(self.state.lock().unwrap().port)
    }

    /// End every connection and take no new one until `restore`.
    pub fn cut(&self) {
        let mut state = self.state.lock().unwrap();
        state.cut = true;
        for stream in state.streams.drain(..) {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }

    pub fn restore(&self) {
        let mut state = self.state.lock().unwrap();
        state.cut = false;
        state.mute = false;
    }

    pub fn mute(&self) {
        self.state.lock().unwrap().mute = true;
    }
}

fn copy(mut from: TcpStream, mut to: TcpStream, state: &Mutex<RelayState>) {
    let mut buffer = [0; 16 * 1024];
    while let Ok(n @ 1..) = from.read(&mut buffer) {
        if !state.lock().unwrap().mute && to.write_all(&buffer[..n]).is_err() {
            break;
        }
    }
    // In a network that has gone, nobody hears of the end either.
    while state.lock().unwrap().mute {
        thread::sleep(Duration::from_millis(20));
    }
    let _ = to.shutdown(Shutdown::Both);
}

pub fn info(client: &str, id: &str) -> SessionInfo {
    SessionInfo {
        client: client.into(),
        id: id.into(),
        cwd: String::new(),
        title: format!("title of {id}"),
    }
}

pub fn join(link: &Link, client: &str, id: &str) -> (Session, Receiver<SessionEvent>) {
    let (session, events) = link.session(info(client, id));
    registered(&events);
    (session, events)
}

pub fn registered(events: &Receiver<SessionEvent>) {
    match events.recv_timeout(SOON) {
        Ok(SessionEvent::Registered { introduction }) => assert!(!introduction.is_empty()),
        other => panic!("not registered: {other:?}"),
    }
}

pub fn wake(events: &Receiver<SessionEvent>) -> Wake {
    match events.recv_timeout(SOON) {
        Ok(SessionEvent::Wake(wake)) => wake,
        other => panic!("no wake: {other:?}"),
    }
}

pub fn quiet<T: std::fmt::Debug>(events: &Receiver<T>) {
    let got = events.recv_timeout(QUIET);
    assert!(
        matches!(got, Err(mpsc::RecvTimeoutError::Timeout)),
        "{got:?}"
    );
}

pub fn down(states: &Receiver<LinkState>) {
    let state = states.recv_timeout(SOON);
    assert!(
        matches!(state, Ok(LinkState::Disconnected { .. })),
        "{state:?}"
    );
}
