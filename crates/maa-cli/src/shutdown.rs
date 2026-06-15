use std::{
    collections::HashSet,
    ffi::OsString,
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, bail};
use log::{debug, info, warn};

const SHUTDOWN_DELAY_SECONDS: u16 = 60;

/// Environment variable pointing to a directory shared by all MAA instances,
/// where each running instance drops a marker file. When unset, a per-machine
/// path under the system temp directory is used so instances launched by the
/// same user still find each other.
const MARKER_DIR_ENV: &str = "MAA_RUN_MARKER_DIR";

fn marker_dir() -> PathBuf {
    resolve_marker_dir(std::env::var_os(MARKER_DIR_ENV))
}

fn resolve_marker_dir(configured: Option<OsString>) -> PathBuf {
    configured
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("maa-cli").join("run"))
}

fn marker_path(dir: &Path, pid: u32) -> PathBuf {
    dir.join(format!("maa-cli-{pid}.running"))
}

/// RAII guard that marks this instance as running for the lifetime of a task run.
///
/// It is created (when `behavior.shutdown_when_idle` is enabled) at the very
/// beginning of a run so the marker also covers emulator startup, and removed on
/// drop so it is cleaned up on normal completion, early return, or panic. Because
/// each instance removes its own marker (drop) strictly before scanning others,
/// two instances finishing simultaneously can never both skip shutdown.
pub struct RunMarker {
    path: PathBuf,
}

impl RunMarker {
    pub fn acquire() -> Result<Self> {
        let dir = marker_dir();
        fs::create_dir_all(&dir)
            .with_context(|| format!("Failed to create run marker dir {}", dir.display()))?;

        let path = marker_path(&dir, std::process::id());
        fs::write(&path, std::process::id().to_string())
            .with_context(|| format!("Failed to write run marker {}", path.display()))?;

        debug!("Created run marker {}", path.display());
        Ok(Self { path })
    }
}

impl Drop for RunMarker {
    fn drop(&mut self) {
        match fs::remove_file(&self.path) {
            Ok(()) => debug!("Removed run marker {}", self.path.display()),
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => warn!("Failed to remove run marker {}: {e}", self.path.display()),
        }
    }
}

pub fn shutdown_when_idle() -> Result<()> {
    if other_maa_instance_running()? {
        debug!("Other MAA instance is still running, skipping shutdown");
        return Ok(());
    }

    info!(
        "No other MAA instance is running, scheduling system shutdown in {SHUTDOWN_DELAY_SECONDS} seconds"
    );
    schedule_shutdown()
}

fn other_maa_instance_running() -> Result<bool> {
    let dir = marker_dir();
    let live_pids = live_maa_pids()?;
    Ok(scan_other_running(&dir, &live_pids, std::process::id()))
}

/// Returns `true` if any marker other than `current_pid` belongs to a still-live
/// MAA instance. Markers whose owner is no longer running (crashed without
/// cleanup) are treated as stale and removed.
fn scan_other_running(dir: &Path, live_pids: &HashSet<u32>, current_pid: u32) -> bool {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        // No marker directory means nothing is running.
        Err(e) if e.kind() == ErrorKind::NotFound => return false,
        Err(e) => {
            warn!("Failed to read run marker dir {}: {e}", dir.display());
            return false;
        }
    };

    let mut other_running = false;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(pid) = parse_marker_pid(&path) else {
            continue;
        };

        if pid == current_pid {
            continue;
        }

        if live_pids.contains(&pid) {
            debug!(
                "Live MAA instance pid={pid} found via marker {}",
                path.display()
            );
            other_running = true;
        } else if let Err(e) = fs::remove_file(&path) {
            debug!("Failed to remove stale run marker {}: {e}", path.display());
        } else {
            debug!(
                "Removed stale run marker {} (pid {pid} not running)",
                path.display()
            );
        }
    }

    other_running
}

fn parse_marker_pid(path: &Path) -> Option<u32> {
    path.file_name()?
        .to_str()?
        .strip_prefix("maa-cli-")?
        .strip_suffix(".running")?
        .parse()
        .ok()
}

#[cfg(windows)]
fn live_maa_pids() -> Result<HashSet<u32>> {
    let output = Command::new("tasklist")
        .args(["/fo", "csv", "/nh"])
        .output()
        .context("Failed to list processes with tasklist")?;

    if !output.status.success() {
        bail!("tasklist exited with {}", output.status);
    }

    Ok(windows_tasklist_maa_pids(&String::from_utf8_lossy(
        &output.stdout,
    )))
}

#[cfg(not(windows))]
fn live_maa_pids() -> Result<HashSet<u32>> {
    let output = Command::new("ps")
        .args(["-eo", "pid=,comm="])
        .output()
        .context("Failed to list processes with ps")?;

    if !output.status.success() {
        bail!("ps exited with {}", output.status);
    }

    Ok(ps_maa_pids(&String::from_utf8_lossy(&output.stdout)))
}

#[cfg(windows)]
fn windows_tasklist_maa_pids(output: &str) -> HashSet<u32> {
    output
        .lines()
        .filter_map(parse_tasklist_csv_line)
        .filter(|(image_name, _)| image_name.eq_ignore_ascii_case("maa.exe"))
        .map(|(_, pid)| pid)
        .collect()
}

#[cfg(windows)]
fn parse_tasklist_csv_line(line: &str) -> Option<(&str, u32)> {
    let mut fields = line.split("\",\"");
    let image_name = fields.next()?.strip_prefix('"')?;
    let pid = fields.next()?.parse().ok()?;

    Some((image_name, pid))
}

#[cfg(not(windows))]
fn ps_maa_pids(output: &str) -> HashSet<u32> {
    output
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let pid = fields.next()?.parse::<u32>().ok()?;
            let command = fields.next()?;
            command.eq_ignore_ascii_case("maa").then_some(pid)
        })
        .collect()
}

#[cfg(windows)]
fn schedule_shutdown() -> Result<()> {
    let delay = SHUTDOWN_DELAY_SECONDS.to_string();
    let status = Command::new("shutdown")
        .args(["/s", "/t", delay.as_str(), "/c", "MAA tasks finished"])
        .status()
        .context("Failed to schedule shutdown")?;

    if status.success() {
        Ok(())
    } else {
        bail!("shutdown exited with {status}")
    }
}

#[cfg(not(windows))]
fn schedule_shutdown() -> Result<()> {
    warn!("shutdown_when_idle is currently only supported on Windows");
    Ok(())
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn resolve_marker_dir_prefers_configured() {
        assert_eq!(
            resolve_marker_dir(Some(OsString::from("/tmp/custom-markers"))),
            PathBuf::from("/tmp/custom-markers")
        );
        assert_eq!(
            resolve_marker_dir(None),
            std::env::temp_dir().join("maa-cli").join("run")
        );
    }

    #[test]
    fn parse_marker_pid_only_matches_marker_files() {
        let dir = Path::new("/some/dir");
        assert_eq!(parse_marker_pid(&marker_path(dir, 1234)), Some(1234));
        assert_eq!(parse_marker_pid(&dir.join("maa-cli-.running")), None);
        assert_eq!(parse_marker_pid(&dir.join("maa-cli-12ab.running")), None);
        assert_eq!(parse_marker_pid(&dir.join("other.txt")), None);
    }

    #[test]
    fn scan_detects_live_others_and_cleans_stale() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();

        let current = 100;
        let live_other = 200;
        let stale = 300;

        for pid in [current, live_other, stale] {
            fs::write(marker_path(path, pid), pid.to_string()).unwrap();
        }

        let live_pids = HashSet::from([current, live_other]);

        // A live instance other than ourselves keeps the machine busy.
        assert!(scan_other_running(path, &live_pids, current));
        // The stale marker (owner not running) is cleaned up.
        assert!(!marker_path(path, stale).exists());
        // Our own and the still-live marker are left untouched.
        assert!(marker_path(path, current).exists());
        assert!(marker_path(path, live_other).exists());
    }

    #[test]
    fn scan_ignores_only_self_and_missing_dir() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();

        // Only our own marker present -> idle.
        fs::write(marker_path(path, 100), "100").unwrap();
        assert!(!scan_other_running(path, &HashSet::from([100]), 100));

        // Missing marker directory is treated as idle, not an error.
        assert!(!scan_other_running(
            &path.join("does-not-exist"),
            &HashSet::new(),
            100
        ));
    }

    #[cfg(windows)]
    #[test]
    fn parse_tasklist_csv() {
        assert_eq!(
            parse_tasklist_csv_line(r#""maa.exe","1234","Console","1","10,000 K""#),
            Some(("maa.exe", 1234))
        );
        assert_eq!(parse_tasklist_csv_line("not a csv line"), None);
    }

    #[cfg(windows)]
    #[test]
    fn windows_tasklist_collects_maa_pids_case_insensitively() {
        let output = r#""System Idle Process","0","Services","0","8 K"
"maa.exe","100","Console","1","10,000 K"
"MAA.EXE","101","Console","1","20,000 K"
"notmaa.exe","102","Console","1","5,000 K""#;

        let pids = windows_tasklist_maa_pids(output);
        assert_eq!(pids, HashSet::from([100, 101]));
    }

    #[cfg(not(windows))]
    #[test]
    fn ps_collects_maa_pids_case_insensitively() {
        let output = "    1 init\n  100 maa\n  101 MAA\n  102 maanimal\n";
        let pids = ps_maa_pids(output);
        assert_eq!(pids, HashSet::from([100, 101]));
    }
}
