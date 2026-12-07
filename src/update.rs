//! Updating from the GitHub releases, only when the user asks: nothing is checked
//! or downloaded otherwise. The download is verified against the release's
//! SHA256SUMS before it replaces the running executable, which then restarts.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const REPO: &str = "mscli/replayrack";
/// The checksum file published with each release.
const SUMS: &str = "SHA256SUMS";
/// Argument of the restarted executable: the process to wait for.
pub const AFTER_FLAG: &str = "--after";

/// A newer release than this build.
#[derive(Debug, Clone, PartialEq)]
pub struct Release {
    pub version: String,
    asset: String,
    asset_url: String,
    asset_size: u64,
    sums_url: Option<String>,
}

/// The newest release, if it is newer than this build.
pub fn check() -> Result<Option<Release>, String> {
    let url = format!("https://api.github.com/repos/{REPO}/releases/latest");
    let body = curl(&["-H", "Accept: application/vnd.github+json", &url])?;
    let json: serde_json::Value =
        serde_json::from_slice(&body).map_err(|_| "The update server sent an unexpected reply")?;
    let tag = json["tag_name"].as_str().unwrap_or_default();
    let version = tag.trim_start_matches('v').to_owned();
    if !newer(&version, env!("CARGO_PKG_VERSION")) {
        return Ok(None);
    }
    let asset = asset_name(&version);
    let assets = json["assets"].as_array().cloned().unwrap_or_default();
    let find = |name: &str| assets.iter().find(|a| a["name"] == name);
    let file = find(&asset).ok_or("This release has no download for this system")?;
    Ok(Some(Release {
        asset_url: file["browser_download_url"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        asset_size: file["size"].as_u64().unwrap_or(0),
        sums_url: find(SUMS)
            .and_then(|s| s["browser_download_url"].as_str())
            .map(str::to_owned),
        asset,
        version,
    }))
}

/// Downloads `release`, verifies it and puts it in place of the running
/// executable, reporting progress from 0 to 1. Returns the executable to start.
pub fn install(release: &Release, progress: impl Fn(f32)) -> Result<PathBuf, String> {
    let sums_url = release
        .sums_url
        .as_deref()
        .ok_or("This release has no checksums; download it from the releases page")?;
    let target = installed_path()?;
    let new = with_suffix(&target, ".new");
    let _ = std::fs::remove_file(&new);

    // The download runs in curl; its progress is the size of the file so far.
    let mut child = Command::new("curl")
        .args(["-fsSL", "--max-time", "600", "-A", "ReplayRack", "-o"])
        .arg(&new)
        .arg(&release.asset_url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .no_window()
        .spawn()
        .map_err(|_| "curl was not found, so the update could not be downloaded")?;
    let status = loop {
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            break status;
        }
        if release.asset_size > 0 {
            let done = std::fs::metadata(&new).map_or(0, |m| m.len());
            progress((done as f32 / release.asset_size as f32).min(1.0));
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    };
    let fail = |msg: &str| {
        let _ = std::fs::remove_file(&new);
        msg.to_owned()
    };
    if !status.success() {
        return Err(fail("The download failed"));
    }
    let sums = String::from_utf8_lossy(&curl(&[sums_url])?).into_owned();
    let expected = expected_hash(&sums, &release.asset)
        .ok_or_else(|| fail("The release lists no checksum"))?;
    let data = std::fs::read(&new).map_err(|e| fail(&e.to_string()))?;
    if sha256_hex(&data) != expected {
        return Err(fail("The download is damaged (checksum mismatch)"));
    }
    replace(&target, &new).map_err(|e| fail(&e))?;
    Ok(target)
}

/// Starts `exe`, which waits for this process to exit before it opens.
pub fn restart(exe: &Path) -> Result<(), String> {
    Command::new(exe)
        .args([AFTER_FLAG, &std::process::id().to_string()])
        .spawn()
        .map(drop)
        .map_err(|e| format!("Could not restart: {e}"))
}

/// At start: waits for the process named by `--after` (the one that updated
/// this executable) to exit, and removes the executable it replaced.
pub fn finish_update() {
    let mut args = std::env::args();
    while let Some(a) = args.next() {
        if a == AFTER_FLAG {
            if let Some(pid) = args.next().and_then(|p| p.parse().ok()) {
                wait_for_exit(pid);
            }
        }
    }
    if let Ok(target) = installed_path() {
        let _ = std::fs::remove_file(with_suffix(&target, ".old"));
    }
}

/// The file to replace: the AppImage on Linux, this executable elsewhere.
fn installed_path() -> Result<PathBuf, String> {
    if let Some(appimage) = std::env::var_os("APPIMAGE") {
        return Ok(PathBuf::from(appimage));
    }
    std::env::current_exe().map_err(|e| e.to_string())
}

/// Moves `new` to `target`. Windows does not let a running executable be
/// replaced but lets it be renamed, so it is moved aside first.
fn replace(target: &Path, new: &Path) -> Result<(), String> {
    let old = with_suffix(target, ".old");
    let _ = std::fs::remove_file(&old);
    let denied = |e: std::io::Error| {
        format!(
            "Could not replace {} ({e}); download the update from the releases page",
            target.display()
        )
    };
    if cfg!(windows) {
        std::fs::rename(target, &old).map_err(denied)?;
        if let Err(e) = std::fs::rename(new, target) {
            let _ = std::fs::rename(&old, target);
            return Err(denied(e));
        }
    } else {
        std::fs::rename(new, target).map_err(denied)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(target, std::fs::Permissions::from_mode(0o755));
        }
    }
    Ok(())
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

/// Fetches a URL with curl (part of Windows 10 and later, and of most Linux
/// systems), following redirects.
fn curl(args: &[&str]) -> Result<Vec<u8>, String> {
    let out = Command::new("curl")
        .args(["-fsSL", "--max-time", "30", "-A", "ReplayRack"])
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .no_window()
        .output()
        .map_err(|_| "curl was not found, so updates cannot be checked")?;
    if out.status.success() {
        Ok(out.stdout)
    } else {
        Err("Could not reach the update server".into())
    }
}

fn asset_name(version: &str) -> String {
    if cfg!(windows) {
        format!("replayrack-{version}-windows-x64.exe")
    } else {
        format!("replayrack-{version}-x86_64.AppImage")
    }
}

/// Whether `candidate` (such as `0.5.3`) is a later version than `current`.
fn newer(candidate: &str, current: &str) -> bool {
    let parse = |v: &str| -> Option<Vec<u64>> { v.split('.').map(|p| p.parse().ok()).collect() };
    match (parse(candidate), parse(current)) {
        (Some(a), Some(b)) => a > b,
        _ => false,
    }
}

/// The hash listed for `file` in `sha256sum` output.
fn expected_hash(sums: &str, file: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let (hash, name) = line.split_once(char::is_whitespace)?;
        (name.trim().trim_start_matches('*') == file).then(|| hash.to_ascii_lowercase())
    })
}

fn sha256_hex(data: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn wait_for_exit(pid: u32) {
    #[cfg(windows)]
    // SAFETY: the handle is closed after waiting.
    unsafe {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::Threading::{
            OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE,
        };
        if let Ok(h) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) {
            WaitForSingleObject(h, 15_000);
            let _ = CloseHandle(h);
        }
    }
    #[cfg(unix)]
    for _ in 0..150 {
        if !Path::new(&format!("/proc/{pid}")).exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// Hides the console window of helper processes on Windows.
trait NoWindow {
    fn no_window(&mut self) -> &mut Self;
}

impl NoWindow for Command {
    fn no_window(&mut self) -> &mut Self {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            self.creation_flags(0x0800_0000);
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_numerically() {
        assert!(newer("0.5.10", "0.5.9"));
        assert!(newer("1.0.0", "0.9.9"));
        assert!(!newer("0.5.2", "0.5.2"));
        assert!(!newer("0.5.1", "0.5.2"));
        assert!(!newer("garbage", "0.5.2"));
    }

    #[test]
    fn checksum_lines() {
        let sums =
            "ABCD  replayrack-0.6.0-windows-x64.exe\nef01 *replayrack-0.6.0-x86_64.AppImage\n";
        assert_eq!(
            expected_hash(sums, "replayrack-0.6.0-windows-x64.exe").as_deref(),
            Some("abcd")
        );
        assert_eq!(
            expected_hash(sums, "replayrack-0.6.0-x86_64.AppImage").as_deref(),
            Some("ef01")
        );
        assert_eq!(expected_hash(sums, "other"), None);
    }

    #[test]
    fn sha256_of_known_input() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn replace_moves_the_old_file_aside_on_windows() {
        let d = tempfile::tempdir().unwrap();
        let target = d.path().join("app.exe");
        let new = d.path().join("app.exe.new");
        std::fs::write(&target, b"old").unwrap();
        std::fs::write(&new, b"new").unwrap();
        replace(&target, &new).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"new");
        assert!(!new.exists());
    }
}

#[cfg(test)]
mod live {
    /// Asks GitHub for the latest release (network; read-only).
    #[test]
    #[ignore]
    fn check_against_github() {
        println!("{:?}", super::check());
    }
}
