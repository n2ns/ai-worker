//! The worker as the user runs it: with the models, the tools and the helpers of his settings.
mod release;
mod update;

use nexus_worker::{Helpers, Work, leave, run, start_log, supervised};
use std::{
    env,
    ffi::OsString,
    path::{Path, PathBuf},
    process,
    sync::Arc,
};

const HOST: &str = "127.0.0.1:5799";
const USAGE: &str = "Usage: nexus-worker --root <directory> [--host <address:port>] [--leave]
       nexus-worker version
       nexus-worker auto-update check|run|on|off|status [--root <directory>]
--leave tells the Host that the worker is being uninstalled, and ends.";

fn main() {
    start_log();
    if let Err(why) = execute() {
        log::error!("{why}");
        process::exit(1);
    }
}

fn execute() -> release::Result<()> {
    let mut args = env::args_os().skip(1).peekable();
    let count = args.len();
    let first = args.peek().and_then(|s| s.to_str());
    match first {
        Some("version" | "--version") if count == 1 => {
            println!("{}", release::VERSION);
            return Ok(());
        }
        Some("auto-update") => {
            args.next();
            let action = args.next().ok_or(USAGE)?;
            let root = match args.next() {
                Some(flag) if flag == "--root" && args.len() == 1 => {
                    PathBuf::from(args.next().unwrap())
                }
                None => dirs::config_dir()
                    .ok_or("no configuration directory")?
                    .join("nexus/worker"),
                _ => return Err(USAGE.into()),
            };
            return update::command(action.to_str().ok_or(USAGE)?, &root);
        }
        _ => {}
    }
    let child = args.next_if(|s| s == "--supervised").is_some();
    let (host, root) = arguments(args).unwrap_or_else(|why| {
        eprintln!("{why}\n{USAGE}");
        process::exit(2);
    });
    let Some(root) = root else {
        leave(&host)
            .map_err(|why| format!("the Host does not know that the worker is gone: {why}"))?;
        return Ok(());
    };
    let helpers =
        |root: &Path| -> Result<Arc<dyn Work>, String> { Ok(Arc::new(Helpers::new(root)?)) };
    if child {
        if supervised(host, &root, helpers, release::VERSION)? {
            process::exit(update::DRAINED);
        }
    } else if release::address().is_some() {
        update::supervise(&host, &root)?;
    } else {
        run(host, &root, helpers)?;
    }
    Ok(())
}

/// Without a root, the worker only has to leave.
fn arguments(
    mut arguments: impl Iterator<Item = OsString>,
) -> Result<(String, Option<PathBuf>), String> {
    let (mut host, mut root, mut leaves) = (HOST.to_string(), None, false);
    while let Some(name) = arguments.next() {
        let name = name.to_string_lossy();
        if name == "--leave" {
            leaves = true;
            continue;
        }
        let value = arguments.next().ok_or(format!("{name} needs a value"));
        match &*name {
            "--host" => host = value?.to_string_lossy().into(),
            "--root" => root = Some(PathBuf::from(value?)),
            _ => return Err(format!("unknown argument {name}")),
        }
    }
    // The installer gives both. Nothing in the root is needed or changed then.
    if leaves {
        return Ok((host, None));
    }
    Ok((host, Some(root.ok_or("--root is missing")?)))
}
