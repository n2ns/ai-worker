//! The scheduled process stays with launchd or Task Scheduler. Its child owns
//! the session, signals local readiness and drains one task before a handover.
use crate::release::{self, Result, Source, VERSION};
use std::{
    env,
    fs::{self, File, TryLockError},
    io::{self, BufRead, BufReader, Write},
    path::Path,
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};
use tempfile::TempPath;

pub const DRAINED: i32 = 75;
const DAY: Duration = Duration::from_secs(86400);
const START: Duration = Duration::from_secs(30);
const ENABLED: &str = "auto-update.enabled";
const REQUEST: &str = "auto-update.request";
static STOP: AtomicBool = AtomicBool::new(false);

fn lock(path: &Path) -> Result<Option<File>> {
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(e.into()),
    }
}

fn running(root: &Path) -> Result<Option<File>> {
    fs::create_dir_all(root)?;
    lock(&root.join("worker.lock"))
}

fn enabled(root: &Path) -> Result<bool> {
    Ok(root.join(ENABLED).try_exists()?)
}

fn wanted(root: &Path, manual: bool) -> bool {
    manual
        || enabled(root).unwrap_or_else(|error| {
            log::warn!("cannot read Worker update preferences: {error}");
            false
        })
}

fn remove(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

pub fn command(action: &str, root: &Path) -> Result<()> {
    match action {
        "on" | "off" | "status" => {
            if action == "on" {
                release::address().ok_or("this Worker was built without an update address")?;
                fs::create_dir_all(root)?;
                File::create(root.join(ENABLED))?;
            } else if action == "off" {
                remove(&root.join(ENABLED))?;
            }
            let active = release::address().is_some() && enabled(root)?;
            println!(
                "Worker {VERSION} auto-update {}",
                if active { "on" } else { "off" }
            );
            if release::address().is_none() {
                println!("this Worker was built without an update address");
            }
        }
        "check" => match Source::new()?.check(VERSION)? {
            Some(entry) => println!("Worker {VERSION} -> {}", entry.version),
            None => println!("Worker {VERSION} is up to date"),
        },
        "run" => {
            let source = Source::new()?;
            let Some(_running) = running(root)? else {
                File::create(root.join(REQUEST))?;
                println!("Worker update queued. The running Worker will switch between tasks.");
                return Ok(());
            };
            let exe = env::current_exe()?;
            if let Some(update) = prepare(&source, &exe, VERSION)? {
                let version = update.version.clone();
                update.install(&exe, VERSION, || probe(&exe, &version))?;
                println!("Worker updated to {version}");
            } else {
                println!("Worker {VERSION} is up to date");
            }
        }
        _ => return Err("expected auto-update check|run|on|off|status".into()),
    }
    Ok(())
}

struct Update {
    version: String,
    download: TempPath,
}

fn prepare(source: &Source, exe: &Path, installed: &str) -> Result<Option<Update>> {
    let Some(entry) = source.check(installed)? else {
        return Ok(None);
    };
    let download = source.download(&entry, exe)?;
    probe(&download, &entry.version)?;
    Ok(Some(Update {
        version: entry.version,
        download,
    }))
}

impl Update {
    fn install<T>(
        self,
        exe: &Path,
        installed: &str,
        start: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        let dir = exe.parent().ok_or("missing Worker directory")?;
        let _lock =
            lock(&dir.join(".nexus-component.lock"))?.ok_or("another update is in progress")?;
        if dir.join(".nexus-installing").try_exists()? {
            return Err("installation in progress".into());
        }
        // Another updater may have run while we were downloading or waiting for a task.
        probe(exe, installed)?;
        // Windows keeps the supervisor's image mapped through its lifetime.
        // Give subsequent replacements a separate rollback path.
        let backup = dir.join(if cfg!(windows) && installed == VERSION {
            ".nexus-worker.supervisor"
        } else {
            ".nexus-worker.previous"
        });
        remove(&backup)?;
        #[cfg(unix)]
        fs::hard_link(exe, &backup)?;
        #[cfg(windows)]
        fs::rename(exe, &backup)?;
        let result = self
            .download
            .persist(exe)
            .map_err(|error| error.error.into())
            .and_then(|_| start());
        match result {
            Ok(value) => {
                if let Err(error) = remove(&backup)
                    && !(cfg!(windows) && installed == VERSION)
                {
                    log::warn!("cannot remove old Worker: {error}");
                }
                Ok(value)
            }
            Err(error) => {
                fs::rename(&backup, exe).map_err(|why| {
                    format!(
                        "Worker upgrade failed: {error}; cannot restore {}: {why}",
                        backup.display()
                    )
                })?;
                Err(format!("Worker upgrade failed, previous version restored: {error}").into())
            }
        }
    }
}

/// Both the version probe and real startup are bounded. A failed child must
/// release the executable before it can be restored on Windows.
fn launch(mut command: Command, expected: &str, probe: bool) -> Result<Child> {
    let mut child = command.stdout(Stdio::piped()).spawn()?;
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let (send, receive) = mpsc::channel();
    thread::spawn(move || {
        let mut line = String::new();
        let _ = send.send(output.read_line(&mut line).map(|_| line));
        let _ = io::copy(&mut output, &mut io::sink());
    });
    let begin = Instant::now();
    let mut success = || -> Result<()> {
        let line = receive.recv_timeout(START)??;
        if line.trim_end() != expected {
            return Err("unexpected Worker startup response".into());
        }
        loop {
            match child.try_wait()? {
                Some(status) if probe && status.success() => return Ok(()),
                Some(status) => {
                    return Err(format!("Worker exited during startup: {status}").into());
                }
                None if !probe => return Ok(()),
                None if begin.elapsed() >= START => {
                    return Err("Worker version probe timed out".into());
                }
                None => thread::sleep(Duration::from_millis(25)),
            }
        }
    };
    if let Err(error) = success() {
        let _ = child.kill();
        let _ = child.wait();
        return Err(error);
    }
    Ok(child)
}

fn probe(exe: &Path, version: &str) -> Result<()> {
    let mut command = Command::new(exe);
    command.arg("version").stdin(Stdio::null());
    launch(command, version, true).map(drop)
}

fn start(exe: &Path, host: &str, root: &Path, version: &str) -> Result<Child> {
    let mut command = Command::new(exe);
    command
        .args(["--supervised", "--host", host, "--root"])
        .arg(root)
        .stdin(Stdio::piped());
    launch(command, &format!("ready {version}"), false)
}

fn stop(child: &mut Child) -> Result<()> {
    drop(child.stdin.take());
    let begin = Instant::now();
    while child.try_wait()?.is_none() {
        if begin.elapsed() > Duration::from_secs(15) {
            child.kill()?;
            child.wait()?;
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

fn request(root: &Path, next: &mut Option<Instant>) -> Result<Option<bool>> {
    let manual = root.join(REQUEST);
    if manual.try_exists()? {
        remove(&manual)?;
        return Ok(Some(true));
    }
    if !enabled(root)? {
        *next = None;
    } else if next.is_none_or(|when| when <= Instant::now()) {
        *next = Some(Instant::now() + DAY);
        return Ok(Some(false));
    }
    Ok(None)
}

pub fn supervise(host: &str, root: &Path) -> Result<()> {
    let _running = running(root)?.ok_or("a Worker already uses this state directory")?;
    let exe = env::current_exe()?;
    #[cfg(windows)]
    if let Some(dir) = exe.parent()
        && dir.join(".nexus-worker.supervisor").exists()
        && let Ok(Some(_guard)) = lock(&dir.join(".nexus-component.lock"))
        && !dir.join(".nexus-installing").exists()
    {
        let _ = remove(&dir.join(".nexus-worker.supervisor"));
    }
    ctrlc::set_handler(|| STOP.store(true, Ordering::Release))?;
    let mut version = VERSION.to_string();
    let mut child = start(&exe, host, root, &version)?;
    let mut next = None;
    let mut pending = None;
    let mut checking = false;
    let (send, receive) = mpsc::channel();
    loop {
        if STOP.load(Ordering::Acquire) {
            return stop(&mut child);
        }
        if let Some(status) = child.try_wait()? {
            if status.success() {
                return Ok(());
            }
            let Some((manual, update)): Option<(bool, Update)> =
                pending.take().filter(|_| status.code() == Some(DRAINED))
            else {
                return Err(format!("Worker exited: {status}").into());
            };
            // The user can turn automatic updates off during a long task.
            if !wanted(root, manual) {
                child = start(&exe, host, root, &version)?;
                continue;
            }
            let target = update.version.clone();
            child = match update.install(&exe, &version, || start(&exe, host, root, &target)) {
                Ok(new) => {
                    version = target;
                    log::info!("Worker updated to {version}");
                    new
                }
                Err(error) => {
                    log::error!("{error}");
                    start(&exe, host, root, &version)?
                }
            };
        }
        if !checking && pending.is_none() {
            match request(root, &mut next) {
                Ok(Some(manual)) => {
                    checking = true;
                    let (to, path, current) = (send.clone(), exe.clone(), version.clone());
                    thread::spawn(move || {
                        let result =
                            Source::new().and_then(|source| prepare(&source, &path, &current));
                        let _ = to.send((manual, result));
                    });
                }
                Ok(None) => {}
                Err(error) => log::warn!("cannot check Worker update preferences: {error}"),
            }
        }
        if let Ok((manual, result)) = receive.recv_timeout(Duration::from_millis(500)) {
            checking = false;
            match result {
                Ok(Some(update)) if wanted(root, manual) => {
                    log::info!(
                        "Worker {} is ready, waiting for the current task",
                        update.version
                    );
                    child.stdin.as_mut().unwrap().write_all(&[1])?;
                    pending = Some((manual, update));
                }
                Ok(Some(_)) => {}
                Ok(None) => log::info!("Worker {version} is up to date"),
                Err(error) => log::error!("cannot update Worker: {error}"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_and_daily_checks_share_the_same_worker() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut next = None;
        assert_eq!(request(root, &mut next).unwrap(), None);
        if release::address().is_some() {
            command("on", root).unwrap();
        } else {
            assert!(command("on", root).is_err());
            assert!(!enabled(root).unwrap());
            File::create(root.join(ENABLED)).unwrap();
        }
        assert_eq!(request(root, &mut next).unwrap(), Some(false));
        assert!(next.unwrap() > Instant::now() + DAY - Duration::from_secs(1));
        assert_eq!(request(root, &mut next).unwrap(), None);
        next = Some(Instant::now());
        assert_eq!(request(root, &mut next).unwrap(), Some(false));
        assert!(wanted(root, false));
        command("off", root).unwrap();
        assert!(!wanted(root, false));
        assert!(wanted(root, true));
        let _guard = running(root).unwrap().unwrap();
        assert!(running(root).unwrap().is_none());
        File::create(root.join(REQUEST)).unwrap();
        assert_eq!(request(root, &mut next).unwrap(), Some(true));
        assert_eq!(request(root, &mut next).unwrap(), None);
        assert!(next.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn installation_is_exclusive_and_failed_start_restores_the_old_executable() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let exe = root.join("worker");
        let script = |path: &Path, version: &str| {
            fs::write(
                path,
                format!("#!/bin/sh\n[ \"$1\" = version ] || exit 1\necho {version}\n"),
            )
            .unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        };
        script(&exe, "1.0.0");
        let staged = || {
            let download = tempfile::NamedTempFile::new_in(root)
                .unwrap()
                .into_temp_path();
            script(&download, "1.0.1");
            Update {
                version: "1.0.1".into(),
                download,
            }
        };
        let install = || staged().install(&exe, "1.0.0", || probe(&exe, "1.0.1"));
        let guard = lock(&root.join(".nexus-component.lock")).unwrap().unwrap();
        assert!(install().is_err());
        drop(guard);
        let setup = root.join(".nexus-installing");
        File::create(&setup).unwrap();
        assert!(install().is_err());
        remove(&setup).unwrap();
        let result = staged().install(&exe, "1.0.0", || start(&exe, "127.0.0.1:0", root, "1.0.1"));
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("previous version restored")
        );
        probe(&exe, "1.0.0").unwrap();
        install().unwrap();
        probe(&exe, "1.0.1").unwrap();
    }
}
