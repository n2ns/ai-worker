//! Programs on this computer: finding, starting and ending them.

use nexus_core::Error;
use std::{
    env, fs,
    io::{self, Read},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
    thread,
    time::{Duration, Instant},
};

/// Look for a program where a terminal would, and where the user has their own programs.
/// `package` is where npm on Windows keeps it, next to a script of that name.
pub fn find(name: &str, package: &str) -> Option<PathBuf> {
    let name = format!("{name}{}", env::consts::EXE_SUFFIX);
    places()
        .into_iter()
        .filter(|place| place.is_absolute())
        .flat_map(|place| {
            let packaged = place.join("node_modules").join(package).join(&name);
            [place.join(&name), packaged]
        })
        .find(|program| is_program(program))
}

#[cfg(not(target_os = "macos"))]
fn places() -> Vec<PathBuf> {
    let path = env::var_os("PATH").unwrap_or_default();
    let own = env::home_dir().map(|home| home.join(".local/bin"));
    env::split_paths(&path).chain(own).collect()
}

/// The system does not tell a program with a window about the places that a terminal knows, so ask the shell
/// of the user, once. Without its answer, there are the usual ones.
#[cfg(target_os = "macos")]
fn places() -> Vec<PathBuf> {
    use std::sync::OnceLock;
    static PLACES: OnceLock<Vec<PathBuf>> = OnceLock::new();
    let find = || {
        let shell = env::var_os("SHELL").unwrap_or_else(|| "/bin/zsh".into());
        // Its own files can write something as well.
        let ask = "echo nexus-path; /usr/bin/printenv PATH";
        let mut command = Command::new(shell);
        command.args(["-ilc", ask]);
        let answer = answer(command)
            .inspect_err(|error| log::warn!("the shell does not tell where programs are: {error}"));
        let told = answer.ok().and_then(|(_, text)| {
            let mut lines = text.lines().skip_while(|line| *line != "nexus-path");
            lines.nth(1).map(str::to_owned)
        });
        let here = env::var_os("PATH").unwrap_or_default();
        let own = env::home_dir().map(|home| home.join(".local/bin"));
        let usual = ["/opt/homebrew/bin", "/usr/local/bin"].map(PathBuf::from);
        let mut places = Vec::new();
        for place in env::split_paths(&told.unwrap_or_default())
            .chain(env::split_paths(&here))
            .chain(own)
            .chain(usual)
        {
            if !places.contains(&place) {
                places.push(place);
            }
        }
        places
    };
    PLACES.get_or_init(find).clone()
}

/// Let it find the programs that it needs, such as `node`, as it would in a terminal.
#[cfg(target_os = "macos")]
fn as_in_a_terminal(command: &mut Command) {
    if let Ok(path) = env::join_paths(places()) {
        command.env("PATH", path);
    }
}

/// Ask a program for a short answer. Returns whether it succeeded, and what it wrote. It is an error if
/// it does not end in time.
pub fn run(program: &Path, arguments: &[&str]) -> Result<(bool, String), Error> {
    let mut command = Command::new(program);
    command.args(arguments);
    #[cfg(target_os = "macos")]
    as_in_a_terminal(&mut command);
    answer(command)
}

fn answer(mut command: Command) -> Result<(bool, String), Error> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut process = Process::start(&mut command)?;
    process.asked = true;
    if !process.ends() {
        return Err(format!("it does not end within {} s", PATIENCE.as_secs()).into());
    }
    // It has ended, and such an answer fits into the pipe. Something that it has started may keep the
    // pipe open, so do not wait for its end.
    process.group.kill();
    let mut text = String::new();
    process
        .child
        .stdout
        .take()
        .ok_or("no output")?
        .read_to_string(&mut text)?;
    let success = process.child.wait()?.success();
    process.finished = true;
    Ok((success, text))
}

/// npm leaves a text in place of the program until its script has run.
fn is_program(file: &Path) -> bool {
    let mut start = [0; 2];
    file.is_file()
        && (!cfg!(windows)
            || fs::File::open(file)
                .is_ok_and(|mut file| file.read_exact(&mut start).is_ok() && start == *b"MZ"))
}

pub struct Call<'a> {
    pub program: &'a str,
    pub arguments: &'a [&'a str],
    pub variables: &'a [(&'a str, &'a str)],
}

/// Start a program in this folder, with pipes for its input, output and errors. The folder is made if it
/// is not there.
pub fn start(folder: &Path, call: &Call) -> Result<Process, Error> {
    fs::create_dir_all(folder).inspect_err(|error| {
        let folder = folder.display();
        log::warn!("cannot make the directory {folder} for the work: {error}");
    })?;
    let mut command = Command::new(call.program);
    command
        .current_dir(folder)
        .args(call.arguments)
        .envs(call.variables.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(target_os = "macos")]
    as_in_a_terminal(&mut command);
    Ok(Process::start_as(&mut command, system::on_its_own)?)
}

/// How long the program may take to end on its own.
const PATIENCE: Duration = Duration::from_secs(5);

/// How many there are of [`Process`].
static RUNNING: AtomicUsize = AtomicUsize::new(0);

/// Before this program ends, wait until those that it has told to end have done so. Returns whether all have
/// in this time.
pub fn all_ended(limit: Duration) -> bool {
    let begin = Instant::now();
    while RUNNING.load(Ordering::Acquire) > 0 {
        if begin.elapsed() >= limit {
            return false;
        }
        thread::sleep(Duration::from_millis(20));
    }
    true
}

/// A program that has been started. Dropping it ends the program and everything it has started, unless it
/// has [finished](Self::finish).
pub struct Process {
    /// For the log.
    name: String,
    child: Child,
    group: system::Group,
    finished: bool,
    /// How long it may take to end when it is told to.
    patience: Duration,
    /// Asked for a short answer again and again, so its problems are told elsewhere, and once.
    asked: bool,
}

impl Process {
    pub(crate) fn start(command: &mut Command) -> io::Result<Self> {
        Self::start_as(command, |_| Ok(()))
    }

    fn start_as(
        command: &mut Command,
        prepare: fn(&mut Command) -> io::Result<()>,
    ) -> io::Result<Self> {
        system::prepare(command);
        prepare(command)?;
        let mut child = command.spawn()?;
        let group = system::Group::of(&child).inspect_err(|_| {
            let _ = child.kill();
            let _ = child.wait();
        })?;
        RUNNING.fetch_add(1, Ordering::AcqRel);
        Ok(Self {
            name: Path::new(command.get_program()).display().to_string(),
            child,
            group,
            finished: false,
            patience: PATIENCE,
            asked: false,
        })
    }

    /// Somebody waits for its end, so it is killed soon if it does not end when it is told to.
    pub(crate) fn hurry(&mut self) {
        self.patience = Duration::from_millis(500);
        self.asked = true;
    }

    fn ends(&mut self) -> bool {
        let start = Instant::now();
        while start.elapsed() < self.patience {
            match self.child.try_wait() {
                Ok(None) => thread::sleep(Duration::from_millis(20)),
                Ok(Some(_)) => return true,
                Err(_) => return false,
            }
        }
        false
    }

    pub fn child(&mut self) -> &mut Child {
        &mut self.child
    }

    /// The work is done. What the program has opened for the user stays open.
    pub fn finish(&mut self) {
        self.finished = self.ends() && self.group.release();
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if !self.finished {
            self.end();
        }
        RUNNING.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Process {
    fn end(&mut self) {
        let stays =
            matches!(self.child.try_wait(), Ok(None)) && self.group.ask_to_end() && !self.ends();
        if stays && !self.asked {
            let (name, time) = (&self.name, PATIENCE.as_secs());
            log::warn!("{name} does not end within {time} s when it is told to, so it is killed");
        }
        self.group.kill();
        let _ = self.child.wait();
    }
}

#[cfg(unix)]
mod system {
    use super::others;
    use std::{
        cell::RefCell,
        io,
        os::unix::process::CommandExt,
        process::{Child, Command},
    };

    /// The program leads a process group.
    pub struct Group {
        leader: i32,
        /// What it had started outside its group by the time it was told to end.
        others: RefCell<Vec<others::Other>>,
    }

    pub fn prepare(command: &mut Command) {
        command.process_group(0);
        // The program inherits the signals that this thread blocks, and would never hear that it has
        // to end.
        // SAFETY: Both functions may be called between fork and exec.
        unsafe {
            command.pre_exec(|| {
                let mut none = std::mem::zeroed();
                libc::sigemptyset(&mut none);
                match libc::pthread_sigmask(libc::SIG_SETMASK, &none, std::ptr::null_mut()) {
                    0 => Ok(()),
                    error => Err(io::Error::from_raw_os_error(error)),
                }
            });
        }
    }

    #[cfg(target_os = "macos")]
    pub use others::on_its_own;

    /// Nothing else is needed to find what it starts.
    #[cfg(not(target_os = "macos"))]
    pub fn on_its_own(_: &mut Command) -> io::Result<()> {
        Ok(())
    }

    impl Group {
        pub fn of(child: &Child) -> io::Result<Self> {
            Ok(Self {
                leader: child.id() as i32,
                others: RefCell::default(),
            })
        }

        /// Claude Code then ends its commands, which run in groups of their own.
        pub fn ask_to_end(&self) -> bool {
            // Once the program has ended, nothing tells any more what belonged to it.
            *self.others.borrow_mut() = others::of(self.leader);
            // SAFETY: The child has not been waited for, so the number still belongs to it.
            unsafe { libc::kill(self.leader, libc::SIGTERM) == 0 }
        }

        pub fn kill(&self) {
            // SAFETY: This only sends a signal, and fails if nothing of the group is left.
            unsafe { libc::kill(-self.leader, libc::SIGKILL) };
            others::kill(&self.others.take());
        }

        pub fn release(&self) -> bool {
            true
        }
    }
}

/// What a program has started in a group or session of its own, for example with `setsid`.
#[cfg(target_os = "linux")]
mod others {
    use std::{collections::HashMap, fs};

    /// A process, by its number and the time of its start, because another one can get the number later.
    #[derive(Clone, Copy, PartialEq, Eq)]
    pub struct Other {
        id: i32,
        start: u64,
    }

    /// The parent, and when it started.
    fn look(id: i32) -> Option<(i32, u64)> {
        let text = fs::read(format!("/proc/{id}/stat")).ok()?;
        // The name can have spaces and brackets in it, and nothing else after it can.
        let end = text.iter().rposition(|byte| *byte == b')')?;
        let rest = str::from_utf8(&text[end + 1..]).ok()?;
        let mut fields = rest.split_whitespace();
        let parent = fields.nth(1)?.parse().ok()?;
        let start = fields.nth(17)?.parse().ok()?;
        Some((parent, start))
    }

    /// All that this process has started, and what those have started.
    pub fn of(leader: i32) -> Vec<Other> {
        let Ok(all) = fs::read_dir("/proc") else {
            return Vec::new();
        };
        let mut children: HashMap<i32, Vec<Other>> = HashMap::new();
        for id in all
            .flatten()
            .filter_map(|it| it.file_name().to_str()?.parse().ok())
        {
            if let Some((parent, start)) = look(id) {
                children
                    .entry(parent)
                    .or_default()
                    .push(Other { id, start });
            }
        }
        let mut found = children.remove(&leader).unwrap_or_default();
        let mut next = 0;
        while let Some(one) = found.get(next) {
            let more = children.remove(&one.id).unwrap_or_default();
            found.extend(more);
            next += 1;
        }
        found
    }

    pub fn kill(all: &[Other]) {
        for one in all {
            // They may have started more meanwhile.
            for it in [*one].into_iter().chain(of(one.id)) {
                if look(it.id).is_some_and(|(_, start)| start == it.start) {
                    // SAFETY: This only sends a signal.
                    unsafe { libc::kill(it.id, libc::SIGKILL) };
                }
            }
        }
    }
}

/// The same on macOS. A program that is responsible for itself, and not Mr Six for it, also is for everything
/// that it starts, whatever group that is in and whether its parent still runs. The system forgets this when
/// the program ends, so look before that.
#[cfg(target_os = "macos")]
mod others {
    use std::{
        collections::HashSet,
        env,
        ffi::{CString, OsStr, OsString, c_char, c_int, c_void},
        io,
        mem::{size_of, transmute, zeroed},
        os::unix::{ffi::OsStrExt, process::CommandExt},
        process::Command,
        ptr::{null, null_mut},
        thread,
        time::{Duration, Instant},
    };

    /// How long it may take until all have ended that were killed.
    const LIMIT: Duration = Duration::from_secs(1);

    /// A process, by its number and the one that no other process ever gets.
    #[derive(Clone, Copy, PartialEq, Eq)]
    pub struct Other {
        id: i32,
        unique: u64,
    }

    /// `proc_uniqidentifierinfo` of `sys/proc_info.h`, which `libc` does not have.
    #[repr(C)]
    struct Numbers {
        program: [u8; 16],
        own: u64,
        parent: u64,
        more: [u64; 3],
    }
    const NUMBERS: c_int = 17;

    /// Its unique number and that of its parent. None once it has ended.
    fn look(id: i32) -> Option<(u64, u64)> {
        let size = size_of::<Numbers>() as c_int;
        // SAFETY: All zeros are valid numbers, and the pointer and the size are theirs.
        unsafe {
            let mut numbers: Numbers = zeroed();
            let got = libc::proc_pidinfo(id, NUMBERS, 0, (&raw mut numbers).cast(), size);
            (got == size).then_some((numbers.own, numbers.parent))
        }
    }

    /// All processes with the unique number of their parent, in the order in which they have started.
    fn everybody() -> Vec<(Other, u64)> {
        // SAFETY: Without a buffer it only tells how many there are. The size is that of the buffer.
        let ids = unsafe {
            let count = libc::proc_listallpids(null_mut(), 0).max(0) as usize;
            // Some may start meanwhile.
            let mut ids = vec![0; count + 100];
            let size = (ids.len() * size_of::<i32>()) as c_int;
            let count = libc::proc_listallpids(ids.as_mut_ptr().cast(), size).max(0) as usize;
            ids.truncate(count);
            ids
        };
        let mut all: Vec<_> = ids
            .into_iter()
            .filter_map(|id| look(id).map(|(unique, parent)| (Other { id, unique }, parent)))
            .collect();
        all.sort_unstable_by_key(|(one, _)| one.unique);
        all
    }

    /// No header has these two, but browsers and debuggers use them. Without them, only those are found
    /// whose parents still run.
    type Disclaim = unsafe extern "C" fn(*mut libc::posix_spawnattr_t, c_int) -> c_int;
    type Responsible = unsafe extern "C" fn(libc::pid_t) -> libc::pid_t;

    fn function(name: &std::ffi::CStr) -> Option<*mut c_void> {
        // SAFETY: The name ends with a zero.
        let found = unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()) };
        (!found.is_null()).then_some(found)
    }

    /// Make the program responsible for itself. This has to be the last preparation. It also has a use for
    /// the user: the system then asks in the name of that program whether it may look into their folders.
    pub fn on_its_own(command: &mut Command) -> io::Result<()> {
        let Some(disclaim) = function(c"responsibility_spawnattrs_setdisclaim") else {
            log::warn!("the system does not let a program be responsible for itself");
            return Ok(());
        };
        // SAFETY: This is its type.
        let disclaim: Disclaim = unsafe { transmute(disclaim) };
        let text = |text: &OsStr| CString::new(text.as_bytes()).map_err(io::Error::from);
        let program = text(command.get_program())?;
        let arguments = command.get_args().map(text);
        let arguments = std::iter::once(Ok(program.clone())).chain(arguments);
        let arguments = arguments.collect::<Result<Vec<_>, _>>()?;
        let set: Vec<(OsString, Option<OsString>)> = command
            .get_envs()
            .map(|(name, value)| (name.into(), value.map(Into::into)))
            .collect();
        let mut variables = Vec::new();
        for (name, value) in env::vars_os()
            .filter(|(name, _)| !set.iter().any(|(other, _)| other == name))
            .chain(
                set.iter()
                    .cloned()
                    .filter_map(|(name, value)| Some((name, value?))),
            )
        {
            let mut one = name;
            one.push("=");
            one.push(value);
            variables.push(text(&one)?);
        }
        let begin = move || {
            // Everything that needs memory was done before the fork, except for these small lists.
            let list = |all: &[CString]| -> Vec<*mut c_char> {
                let all = all.iter().map(|one| one.as_ptr().cast_mut());
                all.chain([null_mut()]).collect()
            };
            let (arguments, variables) = (list(&arguments), list(&variables));
            // SAFETY: Both lists end with null, and what they point to lives as long as this. This process
            // becomes the program, so nothing returns unless it fails.
            let error = unsafe {
                let mut how: libc::posix_spawnattr_t = zeroed();
                match libc::posix_spawnattr_init(&mut how) {
                    0 => {}
                    error => return Err(io::Error::from_raw_os_error(error)),
                }
                libc::posix_spawnattr_setflags(&mut how, libc::POSIX_SPAWN_SETEXEC as _);
                disclaim(&mut how, 1);
                libc::posix_spawnp(
                    null_mut(),
                    program.as_ptr(),
                    null(),
                    &how,
                    arguments.as_ptr(),
                    variables.as_ptr(),
                )
            };
            Err(io::Error::from_raw_os_error(error))
        };
        // SAFETY: On macOS, memory can be used after a fork.
        unsafe { command.pre_exec(begin) };
        Ok(())
    }

    /// All that this process has started, and what those have started.
    pub fn of(leader: i32) -> Vec<Other> {
        // SAFETY: This is its type.
        let responsible = function(c"responsibility_get_pid_responsible_for_pid")
            .map(|found| unsafe { transmute::<*mut c_void, Responsible>(found) });
        // SAFETY: This only asks for a number.
        let its = |id| responsible.is_some_and(|ask| unsafe { ask(id) } == leader);
        let mut members: HashSet<_> = look(leader).map(|(unique, _)| unique).into_iter().collect();
        let mut found = Vec::new();
        for (one, parent) in everybody() {
            if one.id != leader && (members.contains(&parent) || its(one.id)) {
                members.insert(one.unique);
                found.push(one);
            }
        }
        found
    }

    pub fn kill(all: &[Other]) {
        if all.is_empty() {
            return;
        }
        let mut members: HashSet<_> = all.iter().map(|one| one.unique).collect();
        let begin = Instant::now();
        loop {
            let mut left = 0;
            for (one, parent) in everybody() {
                // They may have started more meanwhile.
                if members.contains(&one.unique) || members.contains(&parent) {
                    members.insert(one.unique);
                    left += 1;
                    if look(one.id).is_some_and(|(unique, _)| unique == one.unique) {
                        // SAFETY: This only sends a signal.
                        unsafe { libc::kill(one.id, libc::SIGKILL) };
                    }
                }
            }
            if left == 0 {
                return;
            }
            if begin.elapsed() > LIMIT {
                log::warn!("{left} processes of a program do not end");
                return;
            }
            thread::sleep(Duration::from_millis(5));
        }
    }
}

/// Mr Six does not know how these systems tell it.
#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
mod others {
    pub type Other = ();

    pub fn of(_: i32) -> Vec<Other> {
        Vec::new()
    }

    pub fn kill(_: &[Other]) {}
}

#[cfg(windows)]
mod system {
    use std::{
        io,
        mem::size_of,
        os::windows::{
            io::{AsRawHandle, FromRawHandle, OwnedHandle},
            process::CommandExt,
        },
        process::{Child, Command},
        ptr::null,
    };
    use windows_sys::Win32::System::{
        JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject, TerminateJobObject,
        },
        Threading::CREATE_NO_WINDOW,
    };

    /// A job object, to which everything belongs that the program starts. The system ends them
    /// too if this process dies.
    pub struct Group(OwnedHandle);

    pub fn prepare(command: &mut Command) {
        command.creation_flags(CREATE_NO_WINDOW);
    }

    /// The job object is enough to find what it starts.
    pub fn on_its_own(_: &mut Command) -> io::Result<()> {
        Ok(())
    }

    impl Group {
        pub fn of(child: &Child) -> io::Result<Self> {
            // SAFETY: Both pointers may be null, and the new handle has no other owner.
            let job = unsafe {
                let job = CreateJobObjectW(null(), null());
                if job.is_null() {
                    return Err(io::Error::last_os_error());
                }
                Self(OwnedHandle::from_raw_handle(job))
            };
            // SAFETY: Both handles are open.
            let assigned = job.limit(JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE)
                && unsafe {
                    AssignProcessToJobObject(job.0.as_raw_handle(), child.as_raw_handle())
                } != 0;
            if assigned {
                Ok(job)
            } else {
                Err(io::Error::last_os_error())
            }
        }

        fn limit(&self, flags: u32) -> bool {
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            limits.BasicLimitInformation.LimitFlags = flags;
            // SAFETY: The handle is open, and the pointer and the size are those of `limits`.
            unsafe {
                SetInformationJobObject(
                    self.0.as_raw_handle(),
                    JobObjectExtendedLimitInformation,
                    (&raw const limits).cast(),
                    size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                ) != 0
            }
        }

        /// There is no such signal here.
        pub fn ask_to_end(&self) -> bool {
            false
        }

        pub fn kill(&self) {
            // SAFETY: The handle is open.
            unsafe { TerminateJobObject(self.0.as_raw_handle(), 1) };
        }

        pub fn release(&self) -> bool {
            self.limit(0)
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};

    /// Whether it still runs. Its new parent may be slow to notice its end.
    fn runs(id: &str) -> bool {
        fs::read_to_string(format!("/proc/{id}/stat"))
            .is_ok_and(|text| !text.contains(") Z ") && !text.contains(") X "))
    }

    #[test]
    fn dropping_it_ends_what_has_left_its_group() {
        for ends_at_once in [true, false] {
            let trap = if ends_at_once { "" } else { "trap '' TERM;" };
            let text = format!("{trap} setsid sh -c 'echo $$; sleep 60' & sleep 60");
            let mut command = Command::new("sh");
            command.args(["-c", &text]).stdout(Stdio::piped());
            let mut process = Process::start(&mut command).unwrap();
            process.hurry();
            let mut id = String::new();
            let output = process.child().stdout.take().unwrap();
            BufReader::new(output).read_line(&mut id).unwrap();
            assert!(runs(id.trim()));

            drop(process);
            let begin = Instant::now();
            while runs(id.trim()) {
                assert!(begin.elapsed() < Duration::from_secs(5));
                thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};

    /// macOS has no `setsid` command.
    const DETACHED: &str = "perl -MPOSIX -e 'fork and exit; POSIX::setsid(); exec @ARGV' sh -c 'echo $$; sleep 60 & wait'";

    fn runs(id: i32) -> bool {
        // SAFETY: This sends nothing.
        unsafe { libc::kill(id, 0) == 0 }
    }

    /// Start it, and return what it and its children say that they are.
    fn start(text: &str, count: usize) -> (Process, Vec<i32>) {
        let mut command = Command::new("sh");
        command.args(["-c", text]).stdout(Stdio::piped());
        let mut process = Process::start_as(&mut command, system::on_its_own).unwrap();
        let output = process.child().stdout.take().unwrap();
        let lines = BufReader::new(output).lines().take(count);
        let ids = lines.map(|line| line.unwrap().parse().unwrap()).collect();
        (process, ids)
    }

    fn end(ids: &[i32]) {
        let begin = Instant::now();
        while ids.iter().any(|id| runs(*id)) {
            assert!(
                begin.elapsed() < Duration::from_secs(5),
                "{ids:?} still run"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// The one that has started it may have ended long ago, so that it belongs to nobody.
    #[test]
    fn dropping_it_ends_what_has_left_its_group() {
        let nested = format!("(sh -c \"{}\" &)", DETACHED.replace('$', "\\$"));
        for (text, count) in [
            (format!("{DETACHED}; sleep 60"), 1),
            (format!("trap '' TERM; {DETACHED}; {DETACHED}; sleep 60"), 2),
            (format!("{nested}; sleep 60"), 1),
        ] {
            let (mut process, ids) = start(&text, count);
            assert_eq!(ids.len(), count);
            let children = |id: &i32| {
                let output = Command::new("pgrep").args(["-P", &id.to_string()]).output();
                let text = String::from_utf8(output.unwrap().stdout).unwrap();
                text.lines()
                    .map(|id| id.parse().unwrap())
                    .collect::<Vec<i32>>()
            };
            // The shell says its number before it starts its child.
            thread::sleep(Duration::from_millis(300));
            let mut all: Vec<_> = ids.iter().flat_map(children).collect();
            assert_eq!(all.len(), count);
            all.extend(ids);
            process.hurry();
            drop(process);
            end(&all);
        }
    }

    #[test]
    fn leaves_what_is_not_its_own_and_what_stays_open_for_the_user() {
        // The same program, started by somebody else.
        let (mut other, others) = start(&format!("{DETACHED}; sleep 60"), 1);
        let (mut process, ids) = start(&format!("{DETACHED}; sleep 60"), 1);
        process.hurry();
        drop(process);
        end(&ids);
        assert!(runs(others[0]));
        other.hurry();
        drop(other);
        end(&others);

        let (mut process, ids) = start(DETACHED, 1);
        process.finish();
        drop(process);
        thread::sleep(Duration::from_millis(100));
        assert!(runs(ids[0]));
        // SAFETY: It leads the session that this test has started.
        unsafe { libc::kill(-ids[0], libc::SIGKILL) };
        end(&ids);
    }

    /// Each has left both its group and its parent within a moment, as a daemon does.
    #[test]
    fn ends_many_that_leave_at_once() {
        let text = "for n in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do (perl -MPOSIX -e \
             'fork and exit; POSIX::setsid(); fork and exit; exec @ARGV' \
             sh -c 'echo $$; exec sleep 60' &); done; sleep 60";
        let (mut process, ids) = start(text, 20);
        assert_eq!(ids.len(), 20);
        process.hurry();
        drop(process);
        end(&ids);
    }
}
