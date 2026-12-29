//! A server that is a program on this computer, together with everything that it starts.

use crate::problem::Problem;
use nexus_settings::ToolServer;
use std::{
    env,
    ffi::OsString,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    process::{Child, ChildStdin, ChildStdout, Command},
    time::timeout,
};

/// How long it may take to end after its input has ended, and again after it was asked to.
const PATIENCE: Duration = Duration::from_secs(1);

/// Dropping it kills everything that is left.
pub struct Process {
    child: Child,
    group: system::Group,
}

impl Process {
    pub fn start(server: &ToolServer) -> Result<(Self, ChildStdout, ChildStdin), Problem> {
        let path = search_path(server);
        let home = env::home_dir().filter(|home| home.is_dir());
        let here = home.clone().unwrap_or_else(env::temp_dir);
        // This also finds scripts like npx.cmd on Windows.
        let program = which::which_in(server.command.trim(), Some(&path), here)
            .map_err(|_| Problem::NotFound(server.command.clone()))?;
        let mut command = Command::new(program);
        command
            .args(&server.args)
            .envs(&server.env)
            // Many of them are scripts that need other programs, like npx needs node.
            .env("PATH", &path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            // It can hold secrets.
            .stderr(Stdio::null())
            .kill_on_drop(true);
        if let Some(home) = home {
            command.current_dir(home);
        }
        system::prepare(&mut command);
        let cannot = |error: std::io::Error| Problem::CannotStart(error.kind());
        let mut child = command.spawn().map_err(cannot)?;
        let group = system::Group::of(&child).map_err(cannot)?;
        let (Some(output), Some(input)) = (child.stdout.take(), child.stdin.take()) else {
            unreachable!("both are pipes");
        };
        Ok((Self { child, group }, output, input))
    }

    /// Wait for its end. The pipes do not always tell, because something that it has started can keep
    /// them open.
    pub async fn wait(&mut self) -> Option<i32> {
        self.child.wait().await.ok()?.code()
    }

    /// The code that it has ended with, if it ends soon.
    pub async fn ended(&mut self) -> Option<Option<i32>> {
        let status = timeout(PATIENCE, self.child.wait()).await.ok()?.ok()?;
        Some(status.code())
    }

    /// Let it end. Its input must have ended already.
    pub async fn end(mut self) {
        if self.ended().await.is_none() && self.group.ask_to_end() {
            self.ended().await;
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        self.group.kill();
    }
}

/// Where to look for programs. The system does not tell a program with a window about all places that
/// a terminal knows.
fn search_path(server: &ToolServer) -> OsString {
    let path = |(name, value): (&String, &String)| {
        let same = name == "PATH" || cfg!(windows) && name.eq_ignore_ascii_case("PATH");
        same.then(|| OsString::from(value))
    };
    let path = server.env.iter().find_map(path);
    let path = path.or_else(|| env::var_os("PATH")).unwrap_or_default();
    let mut places: Vec<PathBuf> = env::split_paths(&path).collect();
    let own = env::home_dir().map(|home| home.join(".local/bin"));
    let usual = ["/opt/homebrew/bin", "/usr/local/bin"].map(PathBuf::from);
    let usual = usual.into_iter().filter(|_| cfg!(unix));
    for place in own.into_iter().chain(usual) {
        if !places.contains(&place) && Path::is_dir(&place) {
            places.push(place);
        }
    }
    env::join_paths(places).unwrap_or(path)
}

#[cfg(unix)]
mod system {
    use std::io;
    use tokio::process::{Child, Command};

    /// The program leads a process group.
    pub struct Group(i32);

    pub fn prepare(command: &mut Command) {
        command.process_group(0);
    }

    impl Group {
        pub fn of(child: &Child) -> io::Result<Self> {
            let id = child.id().ok_or(io::ErrorKind::NotFound)?;
            Ok(Self(id as i32))
        }

        pub fn ask_to_end(&self) -> bool {
            self.send(libc::SIGTERM)
        }

        pub fn kill(&self) {
            self.send(libc::SIGKILL);
        }

        fn send(&self, signal: i32) -> bool {
            // SAFETY: This only sends a signal, and fails if nothing of the group is left.
            unsafe { libc::kill(-self.0, signal) == 0 }
        }
    }
}

#[cfg(windows)]
mod system {
    use std::{
        io,
        mem::size_of,
        os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
        ptr::null,
    };
    use tokio::process::{Child, Command};
    use windows_sys::Win32::System::{
        JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject, TerminateJobObject,
        },
        Threading::CREATE_NO_WINDOW,
    };

    /// A job object, to which everything belongs that the program starts. The system ends them too if
    /// this process dies.
    pub struct Group(OwnedHandle);

    pub fn prepare(command: &mut Command) {
        command.creation_flags(CREATE_NO_WINDOW);
    }

    impl Group {
        pub fn of(child: &Child) -> io::Result<Self> {
            let process = child.raw_handle().ok_or(io::ErrorKind::NotFound)?;
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            // SAFETY: Both pointers may be null, and the new handle has no other owner.
            let job = unsafe {
                let job = CreateJobObjectW(null(), null());
                if job.is_null() {
                    return Err(io::Error::last_os_error());
                }
                OwnedHandle::from_raw_handle(job)
            };
            // SAFETY: Both handles are open, and the pointer and the size are those of `limits`.
            let assigned = unsafe {
                SetInformationJobObject(
                    job.as_raw_handle(),
                    JobObjectExtendedLimitInformation,
                    (&raw const limits).cast(),
                    size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                ) != 0
                    && AssignProcessToJobObject(job.as_raw_handle(), process) != 0
            };
            if assigned {
                Ok(Self(job))
            } else {
                Err(io::Error::last_os_error())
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
    }
}
