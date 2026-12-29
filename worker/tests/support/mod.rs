//! A real Host on a fresh root, the worker, and another session that hands out tasks.

pub mod model;

use nexus_core::{Cancel, Contact};
use nexus_link::{Config, Link, LinkState, Session, SessionEvent, SessionInfo};
use nexus_worker::Work;
use serde_json::{Value, json};
use std::{
    fs,
    io::{self, BufRead, BufReader},
    net::{Shutdown, TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering},
        mpsc::Receiver,
    },
    thread,
    time::{Duration, Instant},
};

const WORKER: &str = "mr-six:worker";

pub fn until(what: &str, mut done: impl FnMut() -> bool) {
    let begin = Instant::now();
    while !done() {
        assert!(begin.elapsed() < Duration::from_secs(30), "never: {what}");
        thread::sleep(Duration::from_millis(50));
    }
}

/// A directory of one test, removed at its end.
pub struct Dir(pub PathBuf);

impl Dir {
    pub fn new() -> Self {
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let count = COUNT.fetch_add(1, Ordering::Relaxed);
        let name = format!("nexus-worker-{}-{count}", std::process::id());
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
    pub address: String,
    // Removed after the process has ended.
    dir: Dir,
}

impl Host {
    pub fn start() -> Self {
        let dir = Dir::new();
        let program = std::env::var_os("NEXUS_TEST_HOST")
            .expect("set NEXUS_TEST_HOST to the absolute path of n2n-nexus-host");
        let mut command = Command::new(program);
        command
            .args(["serve", "--host", "127.0.0.1", "--port", "0", "--root"])
            .arg(&dir.0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        // The Host must not pick up the settings of the developer.
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("NEXUS_") {
                command.env_remove(name);
            }
        }
        let mut process = command
            .spawn()
            .expect("start the Host from NEXUS_TEST_HOST");
        let mut lines = BufReader::new(process.stderr.take().unwrap()).lines();
        let ready = lines.by_ref().map_while(Result::ok).find_map(|line| {
            let (_, address) = line.split_once("listening on http://")?;
            Some(address.split_whitespace().next()?.to_string())
        });
        let Some(address) = ready else {
            let _ = process.kill();
            let _ = process.wait();
            panic!("the Host ended before it was ready");
        };
        thread::spawn(move || lines.map_while(Result::ok).for_each(drop));
        Self {
            process,
            address,
            dir,
        }
    }

    /// Connect a program of the test, with the state file `name`.
    pub fn link(&self, name: &str) -> Link {
        let config = Config::new(self.address.clone(), self.dir.0.join(name));
        let (link, states) = Link::start(config).unwrap();
        let state = states.recv_timeout(Duration::from_secs(10));
        assert_eq!(state, Ok(LinkState::Connected));
        link
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

/// The way of the worker to the Host, which can be cut.
pub struct Way {
    pub address: String,
    open: Arc<Mutex<(bool, Vec<TcpStream>)>>,
}

impl Way {
    pub fn to(host: String) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let open = Arc::new(Mutex::new((true, Vec::new())));
        let shared = open.clone();
        thread::spawn(move || {
            for near in listener.incoming().map_while(Result::ok) {
                let mut open = shared.lock().unwrap();
                if !open.0 {
                    continue;
                }
                let far = TcpStream::connect(&host).unwrap();
                for (from, to) in [(&near, &far), (&far, &near)] {
                    open.1.push(from.try_clone().unwrap());
                    let (mut from, mut to) = (from.try_clone().unwrap(), to.try_clone().unwrap());
                    thread::spawn(move || {
                        let _ = io::copy(&mut from, &mut to);
                        let _ = to.shutdown(Shutdown::Both);
                    });
                }
            }
        });
        Self { address, open }
    }

    pub fn cut(&self) {
        let mut open = self.open.lock().unwrap();
        open.0 = false;
        for stream in open.1.drain(..) {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }

    pub fn restore(&self) {
        self.open.lock().unwrap().0 = true;
    }
}

/// Stands in for the helpers of the user: the result is the brief. So that a task can take time or fail, a
/// brief can begin with `#wait <seconds>` or `#fail`.
struct StandIn;

impl Work for StandIn {
    fn run(
        &self,
        brief: &str,
        _: bool,
        cancel: &Cancel,
        _: &mut dyn Contact,
    ) -> Result<String, String> {
        let mut words = brief.split_whitespace();
        match words.next() {
            Some("#fail") => return Err(brief.into()),
            Some("#wait") => {
                let seconds = words.next().and_then(|word| word.parse().ok());
                let begin = Instant::now();
                let time = Duration::from_secs(seconds.unwrap_or(0));
                while begin.elapsed() < time && !cancel.cancelled() {
                    thread::sleep(Duration::from_millis(50));
                }
            }
            _ => {}
        }
        Ok(brief.into())
    }

    fn ask(&self, _: &str, _: &str) -> Result<String, String> {
        Err("there is no model here".into())
    }
}

const ROLE: &str = "NEXUS_TEST_WORKER";

/// This test program itself runs as the worker with the stand-in if it is started for that.
pub fn as_a_worker() {
    let Ok(address) = std::env::var(ROLE) else {
        return;
    };
    nexus_worker::start_log();
    let root = std::env::current_dir().unwrap();
    if std::env::var_os("NEXUS_TEST_SUPERVISED").is_some() {
        let drained =
            nexus_worker::supervised(address, &root, |_| Ok(Arc::new(StandIn)), "test").unwrap();
        std::process::exit(if drained { 75 } else { 1 });
    }
    nexus_worker::run(address, &root, |_| Ok(Arc::new(StandIn))).unwrap();
    std::process::exit(0);
}

/// The folder for new files, which the program of the user makes among their documents. Windows does not
/// tell it another place in a test. The last program that ends takes it away again, unless it was there
/// before the first one or has something in it.
#[cfg(windows)]
struct Desk;

/// How many programs run, and whether the folder was there before the first one.
#[cfg(windows)]
static DESKS: Mutex<(usize, bool)> = Mutex::new((0, false));

#[cfg(windows)]
impl Desk {
    fn path() -> PathBuf {
        dirs::document_dir().unwrap().join("Nexus")
    }

    fn new() -> Self {
        let mut desks = DESKS.lock().unwrap();
        if desks.0 == 0 {
            desks.1 = Self::path().exists();
        }
        desks.0 += 1;
        Self
    }
}

#[cfg(windows)]
impl Drop for Desk {
    fn drop(&mut self) {
        let mut desks = DESKS.lock().unwrap();
        desks.0 -= 1;
        if *desks == (0, false) {
            // This removes only an empty folder.
            let _ = fs::remove_dir(Self::path());
        }
    }
}

/// The running program and what it has logged.
pub struct Worker {
    process: Child,
    pub log: Arc<Mutex<Vec<String>>>,
    // Dropped after the process has ended.
    #[cfg(windows)]
    _desk: Desk,
}

impl Worker {
    /// With the stand-in.
    pub fn start(address: &str, root: &Path) -> Self {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", "as_a_worker", "--nocapture"])
            .env(ROLE, address)
            .env("NEXUS_EXAMPLES", "1")
            .current_dir(root);
        Self::run(command)
    }

    pub fn supervised(address: &str, root: &Path) -> Self {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", "as_a_worker", "--nocapture"])
            .env(ROLE, address)
            .env("NEXUS_TEST_SUPERVISED", "1")
            .current_dir(root);
        Self::run(command)
    }

    pub fn drain(&mut self) {
        use std::io::Write;
        self.process
            .stdin
            .as_mut()
            .unwrap()
            .write_all(&[1])
            .unwrap();
    }

    pub fn drained(&mut self) {
        until("the worker drained", || {
            self.process.try_wait().unwrap().is_some()
        });
        assert_eq!(self.process.wait().unwrap().code(), Some(75));
    }

    /// The program of the user, with its settings and folders within `home`.
    pub fn real(address: &str, home: &Path) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_nexus-worker"));
        command
            .args(["--host", address, "--root"])
            .arg(home.join("root"))
            .env("NEXUS_CONFIG", home.join("settings").join("config.json"))
            .env("HOME", home)
            .env("XDG_CONFIG_HOME", home.join("config"))
            .env("XDG_DATA_HOME", home.join("data"));
        // Programs of the test go before those of the developer.
        let path = std::env::var_os("PATH").unwrap_or_default();
        let own = [home.join("bin")].into_iter();
        let path = std::env::join_paths(own.chain(std::env::split_paths(&path)));
        command.env("PATH", path.unwrap());
        Self::run(command)
    }

    fn run(mut command: Command) -> Self {
        #[cfg(windows)]
        let _desk = Desk::new();
        let mut process = command
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let lines = BufReader::new(process.stderr.take().unwrap()).lines();
        let log = Arc::new(Mutex::new(Vec::new()));
        let shared = log.clone();
        thread::spawn(move || {
            for line in lines.map_while(Result::ok) {
                eprintln!("worker: {line}");
                shared.lock().unwrap().push(line);
            }
        });
        Self {
            process,
            log,
            #[cfg(windows)]
            _desk,
        }
    }

    pub fn count(&self, text: &str) -> usize {
        let log = self.log.lock().unwrap();
        log.iter().filter(|line| line.contains(text)).count()
    }

    pub fn logs(&self, text: &str) {
        until(text, || self.count(text) > 0);
    }

    pub fn kill(mut self) {
        self.process.kill().unwrap();
        self.process.wait().unwrap();
    }

    /// Ask it to end, as the system does.
    #[cfg(unix)]
    pub fn end(mut self) {
        let pid = self.process.id().to_string();
        assert!(Command::new("kill").arg(pid).status().unwrap().success());
        assert!(self.process.wait().unwrap().success());
    }

    #[cfg(not(unix))]
    pub fn end(self) {
        self.kill();
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

/// Another session, which hands out tasks.
pub struct Asker {
    pub session: Session,
    events: Receiver<SessionEvent>,
    _link: Link,
}

impl Asker {
    pub fn new(host: &Host) -> Self {
        let link = host.link("asker");
        let (session, events) = link.session(SessionInfo {
            client: "mr-six".into(),
            id: "asker".into(),
            cwd: String::new(),
            title: "asker".into(),
        });
        let first = events.recv_timeout(Duration::from_secs(10));
        assert!(matches!(first, Ok(SessionEvent::Registered { .. })));
        Self {
            session,
            events,
            _link: link,
        }
    }

    pub fn assign(&self, brief: &str) -> String {
        let args = json!({"to": WORKER, "brief": brief});
        let receipt = self.session.call("assign_task", args).unwrap();
        receipt["taskId"].as_str().unwrap().into()
    }

    pub fn task(&self, id: &str) -> Value {
        self.session
            .call("get_task", json!({"taskId": id}))
            .unwrap()
    }

    /// Wait for the end of the task and return its dispatch.
    pub fn result(&self, id: &str, status: &str) -> Value {
        // Begun once and ended once.
        self.result_after(id, status, 2)
    }

    /// The same if so many reports have been made.
    pub fn result_after(&self, id: &str, status: &str, reports: u64) -> Value {
        until(status, || self.task(id)["status"] == status);
        let task = self.task(id);
        assert_eq!(task["dispatches"].as_array().unwrap().len(), 1);
        assert_eq!(task["dispatch"]["status"], status);
        assert_eq!(task["dispatch"]["revision"], reports);
        task["dispatch"].clone()
    }

    pub fn online(&self) -> bool {
        let peers = self.session.call("peers", json!({})).unwrap();
        let mut peers = peers["peers"].as_array().unwrap().iter();
        peers.any(|peer| peer["id"] == WORKER)
    }

    /// Wait for a message with this in it, and return its ID.
    pub fn hears(&self, text: &str) -> String {
        loop {
            let event = self.events.recv_timeout(Duration::from_secs(30));
            let SessionEvent::Wake(wake) = event.expect("a message") else {
                continue;
            };
            self.session.handled(&wake).unwrap();
            self.session.event("Stop", Value::Null).unwrap();
            if wake.text.contains(text) {
                return wake.message_ids[0].clone();
            }
        }
    }

    /// How often the end of the task was told.
    pub fn told(&self, id: &str) -> usize {
        let mut count = 0;
        while let Ok(event) = self.events.recv_timeout(Duration::from_secs(1)) {
            if let SessionEvent::Wake(wake) = event {
                count += wake.text.matches(&format!("Task {id}, ")).count();
                self.session.handled(&wake).unwrap();
                self.session.event("Stop", Value::Null).unwrap();
            }
        }
        count
    }
}
