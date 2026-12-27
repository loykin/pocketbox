//! What there is to do with a box besides opening it.

use crate::args::BoxArgs;
use crate::open::ask_for_network;
use crate::terminal::Progress;
use pocketbox::boxes::{self, Open, Settings, control, session};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};
use wasmtime::{Result, bail};

/// `new`
pub fn new(file: &Path, start: BoxArgs, size: u64) -> Result<i32> {
    let settings = start.on(Settings::default());
    boxes::create(file, size << 30, &settings)?;
    let bytes = std::fs::metadata(file)?.len();
    println!("{}: {} MB", file.display(), bytes.div_ceil(1_000_000));
    Ok(0)
}

/// `pause`
pub fn pause(file: &Path) -> Result<i32> {
    let end = Instant::now() + Duration::from_secs(3);
    while !control::pause(file)? {
        if !boxes::is_busy(file)? {
            bail!("{} is not running", file.display());
        }
        if Instant::now() > end {
            bail!("{} is in use, but not by a run of yours", file.display());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(0)
}

/// Whether there is something for `resume`, or an error that says why not.
pub fn is_to_resume(file: &Path) -> Result<()> {
    if boxes::is_busy(file)? {
        bail!("{} is running already, or in use", file.display());
    }
    if boxes::paused(file)?.is_none() {
        bail!("{} is not paused", file.display());
    }
    Ok(())
}

/// `status`
pub fn status(file: &Path, json: bool) -> Result<i32> {
    let info = control::status(file)?;
    // Something else can have it: a snapshot or a backup, or another user.
    let busy = info.is_some() || boxes::is_busy(file)?;
    let paused = if busy { None } else { boxes::paused(file)? };
    if json {
        let state = match (&info, &paused) {
            (Some(_), _) => "running",
            (_, Some(_)) => "paused",
            _ if busy => "busy",
            _ => "stopped",
        };
        let mut said = serde_json::json!({ "state": state });
        if let (Some(info), Some(said)) = (info, said.as_object_mut()) {
            let since = SystemTime::UNIX_EPOCH + Duration::from_secs(info.since);
            if let serde_json::Value::Object(info) = serde_json::to_value(info)? {
                said.extend(info);
            }
            said.insert("since".into(), boxes::backup::iso(since).into());
        }
        if let Some(paused) = paused {
            let since = SystemTime::UNIX_EPOCH + Duration::from_secs(paused.since);
            said["since"] = boxes::backup::iso(since).into();
            said["command"] = paused.command.into();
        }
        println!("{said}");
    } else if let Some(paused) = paused {
        let since = SystemTime::UNIX_EPOCH + Duration::from_secs(paused.since);
        println!("paused    {}", ago(since));
        println!("command   {}", shown(&paused.command));
    } else if let Some(info) = info {
        let since = SystemTime::UNIX_EPOCH + Duration::from_secs(info.since);
        let list = |list: &[String]| match list {
            [] => "none".to_string(),
            list => list.join(", ").escape_debug().to_string(),
        };
        println!("running   started {}, process {}", ago(since), info.pid);
        println!("command   {}", shown(&info.command));
        println!(
            "/work     {}",
            info.work.map_or("none".into(), |w| w.display().to_string())
        );
        println!("ports     {}", list(&info.publish));
        println!("hosts     {}", list(&info.allow_hosts));
    } else {
        println!("{}", if busy { "busy" } else { "stopped" });
    }
    Ok(0)
}

/// `stop`
pub fn stop(file: &Path, timeout: Option<u64>) -> Result<i32> {
    let grace = timeout.map_or(session::GRACE, Duration::from_secs);
    let end = Instant::now() + Duration::from_secs(3);
    while !control::stop(file, grace)? {
        if !boxes::is_busy(file)? {
            eprintln!("{} is not running", file.display());
            break;
        }
        // It may be starting.
        if Instant::now() > end {
            bail!("{} is in use, but not by a run of yours", file.display());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(0)
}

/// `snapshot`: makes one, deletes it, or lists them
pub fn snapshot(file: &Path, name: Option<String>, delete: bool, json: bool) -> Result<i32> {
    let open = Open::new(file)?;
    match name {
        Some(name) if delete => open.delete_snapshot(&name)?,
        Some(name) => open.snapshot(&name)?,
        None if json => {
            let list = open.snapshots();
            let list = list
                .iter()
                .map(|s| serde_json::json!({ "name": s.name, "made": boxes::backup::iso(s.made) }));
            println!("{}", list.collect::<serde_json::Value>());
        }
        None => {
            for snapshot in open.snapshots() {
                // A name from elsewhere could move the cursor.
                let name = snapshot.name.escape_debug().to_string();
                println!("{name:<30} {}", ago(snapshot.made));
            }
        }
    }
    open.close()?;
    Ok(0)
}

/// `restore`
pub fn restore(file: &Path, name: &str) -> Result<i32> {
    let open = Open::new(file)?;
    open.restore(name)?;
    open.close()?;
    eprintln!(
        "What it was until now is the snapshot {}.",
        boxes::BEFORE_RESTORE
    );
    Ok(0)
}

/// `backup FILE PLACE`
pub fn backup(file: &str, place: &str, keep: Option<u32>, json: bool) -> Result<i32> {
    let keep = keep.map(|count| count as usize);
    let (to, size, sent) = {
        let progress = Progress::new();
        let watch = |done, all| progress.show(done, all);
        boxes::backup::make(file.as_ref(), place, keep, &watch)?
    };
    if json {
        println!(
            "{}",
            serde_json::json!({ "backup": to, "size": size, "sent": sent })
        );
    } else {
        eprintln!("{} MB, {} MB of it sent", mb(size), mb(sent));
        println!("{to}");
    }
    Ok(0)
}

/// `backup PLACE`: those that are there
pub fn backups(file: &str, json: bool) -> Result<i32> {
    if file.ends_with(".qcow2") {
        bail!("say where to: `pocketbox backup {file} FOLDER` or `… s3://BUCKET/PATH`");
    }
    let place = file.trim_end_matches('/');
    let list = boxes::backup::list(place)?;
    if json {
        let list = list.iter().map(|b| {
            let name = format!("{place}/{}", b.name);
            serde_json::json!({ "backup": name, "size": b.size, "made": b.made() })
        });
        println!("{}", list.collect::<serde_json::Value>());
        return Ok(0);
    }
    for backup in list {
        println!("{place}/{}  {} MB", backup.name, mb(backup.size));
    }
    Ok(0)
}

/// Megabytes, rounded up.
fn mb(bytes: u64) -> u64 {
    bytes.div_ceil(1_000_000)
}

/// `fetch`
pub fn fetch(from: &str, file: Option<PathBuf>) -> Result<i32> {
    let progress = Progress::new();
    let fetched = boxes::backup::fetch(from, file, &|done, all| progress.show(done, all))?;
    drop(progress);
    println!("{}", fetched.display());
    Ok(0)
}

/// `set`
pub fn set(
    file: &Path,
    start: BoxArgs,
    no_hosts: bool,
    no_ports: bool,
    trust: bool,
) -> Result<i32> {
    let mut open = Open::new(file)?;
    let before = open.settings.clone();
    if no_hosts {
        open.settings.allow_hosts.clear();
    }
    if no_ports {
        open.settings.publish.clear();
    }
    let settings = start.on(open.settings.clone());
    if trust || settings != before {
        if !trust {
            // What stays of a box from elsewhere.
            ask_for_network(&open, file, &open.settings)?;
        }
        open.settings = settings;
        open.save()?;
    }
    println!("{}", serde_json::to_string_pretty(&open.settings)?);
    open.close()?;
    Ok(0)
}

/// A command for the terminal, which it must not control.
fn shown(command: &[String]) -> String {
    match &command.join(" ")[..] {
        "" => "a shell".into(),
        command => command.escape_debug().to_string(),
    }
}

/// How long ago that was, in the largest unit that fits.
fn ago(time: SystemTime) -> String {
    let seconds = time.elapsed().map_or(0, |t| t.as_secs());
    for (unit, name) in [(86400, "day"), (3600, "hour"), (60, "minute")] {
        let count = seconds / unit;
        if count > 0 {
            return format!("{count} {name}{} ago", if count == 1 { "" } else { "s" });
        }
    }
    "just now".into()
}
