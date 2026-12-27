//! Auto-updater — S9 (#56). Ports the Go updater: the GitHub `releases/latest`
//! check (`app.go: CheckForUpdates` + `isNewerVersion`), the per-OS/flavor asset
//! pick (`selectUpdateAsset` / `installFlavor`), the streamed installer download
//! with progress (`InstallUpdate` + `progressWriter`), and the detached install +
//! relaunch (`runSilentInstaller` / `updateAppImage` / `spawnPackageInstall` /
//! `spawnDetached`).
//!
//! This module is UI-free: the check/download are plain async fns over `reqwest`,
//! and progress is pushed through a caller-supplied `FnMut` callback (the app
//! routes it onto a Slint property, replacing Go's `update:progress` event). The
//! `is_newer_version` / `select_update_asset_for` logic is pure + unit-tested
//! (the acceptance gate), with no network.

use std::path::{Path, PathBuf};
use std::time::Duration;

/// GitHub API + human releases page (verbatim from `app.go`).
const RELEASES_API_URL: &str = "https://api.github.com/repos/Eyalm321/clawdpanel/releases/latest";
pub const RELEASES_PAGE_URL: &str = "https://github.com/Eyalm321/clawdpanel/releases/latest";

/// The app is started with this after an update that did not go in.
pub const UPDATE_FAILED: &str = "--update-failed";

/// One downloadable file of a GitHub release (Go `releaseAsset`).
#[derive(Debug, Clone, serde::Deserialize)]
pub struct ReleaseAsset {
    pub name: String,
    #[serde(rename = "browser_download_url")]
    pub browser_download_url: String,
    /// GitHub's checksum of the file, `sha256:<hex>`.
    #[serde(default)]
    pub digest: Option<String>,
}

impl ReleaseAsset {
    /// The file's SHA-256 in lower-case hex, when the release gives a valid one.
    fn sha256(&self) -> Option<String> {
        let hex = self.digest.as_deref()?.strip_prefix("sha256:")?;
        (hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit())).then(|| hex.to_ascii_lowercase())
    }
}

/// The check outcome handed to the update window (Go `UpdateCheckResult`). On
/// failure `error` carries a short message; otherwise the UI compares
/// `current`/`latest` and opens `url` when `update_available`.
#[derive(Debug, Clone, Default)]
pub struct UpdateCheckResult {
    pub current: String,
    pub latest: String,
    pub update_available: bool,
    pub url: String,
    pub changelog: String,
    /// Set only together with `download_sha256`; empty means the update window
    /// opens the releases page.
    pub download_url: String,
    pub download_sha256: String,
    pub error: String,
}

/// The GitHub `releases/latest` payload subset we read.
#[derive(serde::Deserialize)]
struct ReleasePayload {
    #[serde(default)]
    tag_name: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    assets: Vec<ReleaseAsset>,
}

/// Trim surrounding whitespace + a leading `v` (Go's
/// `strings.TrimPrefix(strings.TrimSpace(v), "v")`).
pub fn trim_version(v: &str) -> String {
    v.trim().strip_prefix('v').unwrap_or(v.trim()).to_string()
}

/// Leading signed-integer scan, matching Go's `fmt.Sscanf(part, "%d", &n)`:
/// reads an optional sign then a digit run from the start, ignoring any trailing
/// text; `None` when no integer is present.
fn leading_int(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    let mut i = 0;
    if i < b.len() && (b[i] == b'-' || b[i] == b'+') {
        i += 1;
    }
    let digits_start = i;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    if i == digits_start {
        return None;
    }
    s[..i].parse::<i64>().ok()
}

/// Verbatim port of `app.go: isNewerVersion` — the custom dotted comparator with
/// an `rc` sub-comparator and the `dev` "always newer" rule. `latest`/`current`
/// are bare version strings (the leading `v` is tolerated). The acceptance gate.
pub fn is_newer_version(latest: &str, current: &str) -> bool {
    if current == "dev" {
        return true;
    }
    if latest.is_empty() {
        return false;
    }
    if latest == current {
        return false;
    }

    // `v` strip → `-`→`.` → split on `.` (so `2.0.0-rc1` → ["2","0","0","rc1"]).
    let parse = |v: &str| -> Vec<String> {
        let v = trim_version(v);
        v.replace('-', ".").split('.').map(str::to_string).collect()
    };
    let latest_parts = parse(latest);
    let current_parts = parse(current);

    let n = latest_parts.len().min(current_parts.len());
    for i in 0..n {
        let l = &latest_parts[i];
        let c = &current_parts[i];
        if l == c {
            continue;
        }
        match (leading_int(l), leading_int(c)) {
            (Some(ln), Some(cn)) => {
                if ln != cn {
                    return ln > cn;
                }
                // equal numbers, differing strings (e.g. "01" vs "1") → keep going
            }
            _ => {
                // at least one non-numeric component: try the `rc<N>` comparator,
                // else fall back to a lexicographic string compare.
                let lrc = leading_int(l.strip_prefix("rc").unwrap_or(l));
                let crc = leading_int(c.strip_prefix("rc").unwrap_or(c));
                match (lrc, crc) {
                    (Some(lr), Some(cr)) => {
                        if lr != cr {
                            return lr > cr;
                        }
                    }
                    _ => return l > c,
                }
            }
        }
    }

    latest_parts.len() > current_parts.len()
}

/// Linux asset pick keyed on the install flavor (Go `selectUpdateAssetFor`).
/// Pure + testable; `select_update_asset` supplies the live flavor.
pub fn select_update_asset_for<'a>(flavor: &str, assets: &'a [ReleaseAsset]) -> Option<&'a ReleaseAsset> {
    let suffix = match flavor {
        "appimage" => ".appimage",
        "rpm" => ".rpm",
        "deb" => ".deb",
        _ => return None,
    };
    assets.iter().find(|a| a.name.to_lowercase().ends_with(suffix))
}

// ── Linux install flavors (port of updater_linux.go) ─────────────────────────

/// Reports how this binary was installed — decides the asset and the install
/// mechanism: `"appimage"` ($APPIMAGE set), `"rpm"`/`"deb"` (package-owned exe),
/// or `""` (manual copy / dev build → no in-place update). Port of `installFlavor`.
#[cfg(target_os = "linux")]
pub fn install_flavor() -> String {
    if std::env::var_os("APPIMAGE").is_some_and(|v| !v.is_empty()) {
        return "appimage".into();
    }
    let Ok(exe) = std::env::current_exe() else {
        return String::new();
    };
    if command_succeeds("rpm", &["-qf", &exe.to_string_lossy()]) {
        return "rpm".into();
    }
    if command_succeeds("dpkg", &["-S", &exe.to_string_lossy()]) {
        return "deb".into();
    }
    String::new()
}

/// Runs `cmd args...` discarding output, reporting whether it both spawned and
/// exited 0 (the `exec.Command(...).Run() == nil` check; a missing binary, the
/// `exec.LookPath` failure, counts as false).
#[cfg(target_os = "linux")]
fn command_succeeds(cmd: &str, args: &[&str]) -> bool {
    use std::process::{Command, Stdio};
    Command::new(cmd)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[cfg(target_os = "linux")]
pub fn select_update_asset(assets: &[ReleaseAsset]) -> Option<&ReleaseAsset> {
    let flavor = install_flavor();
    if flavor.is_empty() {
        select_update_asset_for("appimage", assets)
    } else {
        select_update_asset_for(&flavor, assets)
    }
}

/// For an AppImage the running exe is the mounted squashfs payload; the
/// relaunchable file is the `.AppImage` itself ($APPIMAGE). Port of
/// `resolveRelaunchPath`.
#[cfg(target_os = "linux")]
pub fn resolve_relaunch_path(current: &Path) -> PathBuf {
    if let Some(ai) = std::env::var_os("APPIMAGE") {
        if !ai.is_empty() {
            return PathBuf::from(ai);
        }
    }
    current.to_path_buf()
}

/// Detached, in-place install + relaunch for the live flavor. Port of
/// `runSilentInstaller`.
#[cfg(target_os = "linux")]
pub fn run_silent_installer(installer_path: &Path, app_path: &Path) -> Result<(), String> {
    let flavor = install_flavor();
    let flavor_str = if flavor.is_empty() { "appimage" } else { flavor.as_str() };
    match flavor_str {
        "appimage" => update_app_image(installer_path, app_path),
        "rpm" => spawn_package_install("pkexec rpm -U --replacepkgs", installer_path, app_path),
        "deb" => spawn_package_install("pkexec dpkg -i", installer_path, app_path),
        _ => Err("self-update is not supported for this install (use the releases page)".into()),
    }
}

/// Swaps the new image over the running one and relaunches it. Write-to-sibling +
/// rename keeps the replacement atomic; the squashfs mount of the running
/// instance stays valid until exit. Port of `updateAppImage`.
#[cfg(target_os = "linux")]
fn update_app_image(installer_path: &Path, app_image_path: &Path) -> Result<(), String> {
    let new_path = {
        let mut p = app_image_path.as_os_str().to_os_string();
        p.push(".new");
        PathBuf::from(p)
    };
    std::fs::copy(installer_path, &new_path).map_err(|e| format!("write replacement image: {e}"))?;
    // 0o755 so the swapped-in image stays executable.
    set_executable(&new_path)?;
    std::fs::rename(&new_path, app_image_path).map_err(|e| {
        let _ = std::fs::remove_file(&new_path);
        format!("replace AppImage: {e}")
    })?;
    remove_download(installer_path);
    spawn_detached(&format!("sleep 1; exec {}", shell_quote(app_image_path)))
}

/// Removes the installer and the folder it was downloaded into.
#[cfg(target_os = "linux")]
fn remove_download(installer_path: &Path) {
    let _ = std::fs::remove_file(installer_path);
    if let Some(dir) = installer_path.parent() {
        let _ = std::fs::remove_dir(dir);
    }
}

#[cfg(target_os = "linux")]
fn set_executable(p: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let perms = std::fs::Permissions::from_mode(0o755);
    std::fs::set_permissions(p, perms).map_err(|e| format!("chmod replacement image: {e}"))
}

/// Runs the package manager (behind a polkit auth dialog) after the app exits,
/// then relaunches. If the user cancels auth the old version simply relaunches.
/// Port of `spawnPackageInstall`.
#[cfg(target_os = "linux")]
fn spawn_package_install(install_cmd: &str, installer_path: &Path, app_path: &Path) -> Result<(), String> {
    let installer = shell_quote(installer_path);
    let dir = shell_quote(installer_path.parent().unwrap_or(installer_path));
    let script = format!(
        "sleep 1; {install_cmd} {installer}; rm -f {installer}; rmdir {dir}; exec {}",
        shell_quote(app_path)
    );
    spawn_detached(&script)
}

/// Starts `script` in its own session so it survives the app's imminent exit
/// (the Rust analogue of Go's `SysProcAttr{Setsid: true}` — `setsid` runs in the
/// child via `pre_exec` before `exec`). Port of `spawnDetached`.
#[cfg(target_os = "linux")]
fn spawn_detached(script: &str) -> Result<(), String> {
    use std::os::unix::process::CommandExt;
    use std::process::Command;
    let mut cmd = Command::new("sh");
    cmd.arg("-c").arg(script);
    // SAFETY: setsid is async-signal-safe and the only thing we do in the child
    // before exec; it detaches the installer into a new session.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    cmd.spawn().map(|_| ()).map_err(|e| format!("spawn updater: {e}"))
}

/// Single-quote a path for `sh -c`, escaping embedded single quotes (Go relied on
/// `%q`; this is the POSIX-shell equivalent for the install scripts).
#[cfg(target_os = "linux")]
fn shell_quote(p: &Path) -> String {
    format!("'{}'", p.to_string_lossy().replace('\'', "'\\''"))
}

// ── Windows / macOS flavor stubs (S10 / S11) ─────────────────────────────────

#[cfg(target_os = "windows")]
pub fn select_update_asset(assets: &[ReleaseAsset]) -> Option<&ReleaseAsset> {
    // Windows NSIS installer (Go updater_windows.go); full silent `/S` install
    // lands with S10.
    let is_exe = |a: &&ReleaseAsset| a.name.to_lowercase().ends_with(".exe");
    assets
        .iter()
        .find(|a| is_exe(a) && a.name.to_lowercase().contains("windows"))
        .or_else(|| assets.iter().find(is_exe))
}

#[cfg(target_os = "windows")]
pub fn resolve_relaunch_path(current: &Path) -> PathBuf {
    let current_str = current.to_string_lossy().to_lowercase();
    let version = match option_env!("CLAWDPANEL_VERSION") {
        Some(v) => v,
        None => "dev",
    };
    let is_dev = version == "dev" || current_str.contains("claudebar");

    if is_dev {
        let mut candidates = Vec::new();
        if let Some(pf) = std::env::var_os("ProgramFiles") {
            candidates.push(PathBuf::from(pf).join("ClawdPanel").join("clawdpanel.exe"));
        }
        if let Some(pf86) = std::env::var_os("ProgramFiles(x86)") {
            candidates.push(PathBuf::from(pf86).join("ClawdPanel").join("clawdpanel.exe"));
        }
        if let Some(la) = std::env::var_os("LOCALAPPDATA") {
            candidates.push(PathBuf::from(la).join("Programs").join("ClawdPanel").join("clawdpanel.exe"));
        }

        for candidate in candidates {
            if candidate.exists() {
                return candidate;
            }
        }
    }

    current.to_path_buf()
}

/// The PowerShell line that installs with admin rights after the app has quit,
/// removes the download and starts the app again. If the user refuses the admin
/// prompt, the old version starts again. If the installer ends with an error, it
/// starts with [`UPDATE_FAILED`].
///
/// An installed app names its own folder, so with two copies on the PC the one
/// that runs is updated. `/THISFOLDER` is our installer's own: without it the
/// default folder counts as not named. NSIS wants `/D=` last and without quotes,
/// also around spaces.
#[cfg(target_os = "windows")]
fn install_script(installer_path: &Path, app_path: &Path) -> String {
    let args = match app_path.parent() {
        Some(folder) if folder.join("uninstall.exe").exists() => format!("/S /THISFOLDER /D={}", folder.display()),
        _ => "/S".to_string(),
    };
    format!(
        "Start-Sleep -Seconds 1; \
         Stop-Process -Name 'clawdpanel' -Force -ErrorAction SilentlyContinue; \
         $setup = Start-Process -FilePath {} -ArgumentList {} -Verb RunAs -Wait -PassThru; \
         Remove-Item -LiteralPath {} -Recurse -Force -ErrorAction SilentlyContinue; \
         $app = @{{ FilePath = {} }}; \
         if ($setup -and $setup.ExitCode) {{ $app.ArgumentList = '{UPDATE_FAILED}' }}; \
         Start-Process @app",
        powershell_quote(&installer_path.to_string_lossy()),
        powershell_quote(&args),
        powershell_quote(&installer_path.parent().unwrap_or(installer_path).to_string_lossy()),
        powershell_quote(&app_path.to_string_lossy())
    )
}

/// Single-quotes a text for PowerShell, which also ends such a text at a
/// typographic single quote. Doubling the quote keeps it part of the text.
#[cfg(target_os = "windows")]
fn powershell_quote(text: &str) -> String {
    let mut quoted = String::from("'");
    for c in text.chars() {
        if matches!(c, '\'' | '\u{2018}'..='\u{201b}') {
            quoted.push(c);
        }
        quoted.push(c);
    }
    quoted.push('\'');
    quoted
}

#[cfg(target_os = "windows")]
pub fn run_silent_installer(installer_path: &Path, app_path: &Path) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    let mut cmd = Command::new("powershell");
    cmd.args(["-NoProfile", "-Command", &install_script(installer_path, app_path)]);

    // 0x08000000 = CREATE_NO_WINDOW
    cmd.creation_flags(0x08000000);

    cmd.spawn()
        .map(|_| ())
        .map_err(|e| format!("spawn updater: {e}"))
}

#[cfg(target_os = "macos")]
pub fn select_update_asset(_assets: &[ReleaseAsset]) -> Option<&ReleaseAsset> {
    // macOS: no silent .pkg install yet (needs admin elevation), so the update
    // window offers the releases page. Port of updater_darwin.go.
    None
}

#[cfg(target_os = "macos")]
pub fn resolve_relaunch_path(current: &Path) -> PathBuf {
    current.to_path_buf()
}

#[cfg(target_os = "macos")]
pub fn run_silent_installer(_installer_path: &Path, _app_path: &Path) -> Result<(), String> {
    Err("self-update is not supported on this platform".into())
}

// ── Network: check + streamed download ───────────────────────────────────────

/// Queries the latest GitHub release and compares its tag to `current`. Network /
/// parse failures land in `error` (not an `Err`) so the UI can always show a
/// friendly line. Port of `app.go: CheckForUpdates` (minus the auto-open, which
/// the app does on the result).
pub async fn check_for_updates(current: &str) -> UpdateCheckResult {
    let mut res = UpdateCheckResult {
        current: trim_version(current),
        url: RELEASES_PAGE_URL.to_string(),
        ..Default::default()
    };

    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
    {
        Ok(c) => c,
        Err(_) => {
            res.error = "could not build request".into();
            return res;
        }
    };

    let resp = match client
        .get(RELEASES_API_URL)
        .header("Accept", "application/vnd.github+json")
        .header("User-Agent", "clawdpanel")
        .send()
        .await
    {
        Ok(r) => r,
        Err(_) => {
            res.error = "network unavailable".into();
            return res;
        }
    };

    if !resp.status().is_success() {
        res.error = format!("server returned status: {}", resp.status().as_u16());
        return res;
    }

    let bytes = match resp.bytes().await {
        Ok(b) => b,
        Err(_) => {
            res.error = "failed to read server response".into();
            return res;
        }
    };
    let payload: ReleasePayload = match serde_json::from_slice(&bytes) {
        Ok(p) => p,
        Err(_) => {
            res.error = "failed to parse server response".into();
            return res;
        }
    };

    res.changelog = payload.body;
    if let Some((asset, sha256)) = select_update_asset(&payload.assets).and_then(|a| Some((a, a.sha256()?))) {
        res.download_url = asset.browser_download_url.clone();
        res.download_sha256 = sha256;
    }
    res.latest = trim_version(&payload.tag_name);
    res.update_available = is_newer_version(&res.latest, &res.current);
    res
}

/// Downloads the installer, then starts the detached installer + relaunch. On
/// success the caller must end the app within a second: the installer waits that
/// long before it replaces the program. Port of `InstallUpdate`.
pub async fn install_update<F>(download_url: &str, sha256: &str, on_progress: F) -> Result<(), String>
where
    F: FnMut(f64, f64, f64),
{
    let (dir, installer) = download_installer(download_url, sha256, on_progress).await?;

    let app_path = std::env::current_exe().map_err(|e| format!("failed to get executable path: {e}"))?;
    let app_path = resolve_relaunch_path(&app_path);

    run_silent_installer(&installer, &app_path).map_err(|e| format!("failed to run silent installer: {e}"))?;
    // The detached installer still needs the folder, and removes it.
    let _ = dir.keep();
    Ok(())
}

/// Streams the installer into a new folder of its own (pushing percent +
/// downloaded/total MB to `on_progress`, replacing Go's `update:progress` event)
/// and returns it once its SHA-256 is the release's. On a failure the folder is
/// removed again.
async fn download_installer<F>(
    download_url: &str,
    sha256: &str,
    mut on_progress: F,
) -> Result<(tempfile::TempDir, PathBuf), String>
where
    F: FnMut(f64, f64, f64),
{
    use std::io::Write;

    // Keep the asset's own name (the installer dispatches on the extension).
    let base = download_url.split('?').next().unwrap_or(download_url);
    let asset_name = base.rsplit('/').next().unwrap_or("");
    if asset_name.is_empty() || asset_name == "." {
        return Err("cannot derive installer name from URL".into());
    }
    let dir = tempfile::Builder::new()
        .prefix("clawdpanel-update-")
        .tempdir()
        .map_err(|e| format!("failed to create temp folder: {e}"))?;
    let installer = dir.path().join(asset_name);

    let mut resp = reqwest::get(download_url)
        .await
        .map_err(|e| format!("download failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("server returned status: {}", resp.status().as_u16()));
    }

    let total = resp.content_length().unwrap_or(0);
    let mut out = std::fs::File::create_new(&installer).map_err(|e| format!("failed to create temp file: {e}"))?;
    let mut downloaded: u64 = 0;
    const MB: f64 = 1024.0 * 1024.0;

    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("failed to read download: {e}"))?
    {
        out.write_all(&chunk).map_err(|e| format!("failed to save download: {e}"))?;
        downloaded += chunk.len() as u64;
        let pct = if total > 0 {
            downloaded as f64 / total as f64 * 100.0
        } else {
            0.0
        };
        on_progress(pct, downloaded as f64 / MB, total as f64 / MB);
    }
    drop(out);

    let got = file_sha256(&installer).map_err(|e| format!("failed to check download: {e}"))?;
    if got != sha256 {
        return Err("the download does not match the release's checksum".into());
    }
    Ok((dir, installer))
}

/// The SHA-256 of a file in lower-case hex.
fn file_sha256(path: &Path) -> std::io::Result<String> {
    use std::io::Read;

    let mut file = std::fs::File::open(path)?;
    let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buf = vec![0; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    Ok(hash.finish().as_ref().iter().map(|b| format!("{b:02x}")).collect())
}

/// Opens `url` in the user's browser (the releases-page handoff for installs with
/// no in-place flavor). Replaces Go's `Browser.OpenURL`.
pub fn open_url(url: &str) {
    #[cfg(target_os = "linux")]
    let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(url).spawn();
    #[cfg(target_os = "windows")]
    let _ = std::process::Command::new("cmd").args(["/C", "start", "", url]).spawn();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asset(name: &str, url: &str) -> ReleaseAsset {
        ReleaseAsset {
            name: name.into(),
            browser_download_url: url.into(),
            digest: None,
        }
    }

    // v2.2.1's actual asset list (ported from updater_linux_test.go).
    fn release_assets() -> Vec<ReleaseAsset> {
        vec![
            asset("clawdpanel-2.2.1-1.x86_64.rpm", "https://example/rpm"),
            asset("ClawdPanel-2.2.1-macos-universal.pkg", "https://example/pkg"),
            asset("ClawdPanel-2.2.1-windows-amd64-setup.exe", "https://example/exe"),
            asset("ClawdPanel-x86_64.AppImage", "https://example/appimage"),
            asset("clawdpanel_2.2.1_amd64.deb", "https://example/deb"),
        ]
    }

    // Port of TestSelectUpdateAssetFor.
    #[test]
    fn select_update_asset_for_each_flavor() {
        let assets = release_assets();
        let cases = [
            ("appimage", "https://example/appimage"),
            ("rpm", "https://example/rpm"),
            ("deb", "https://example/deb"),
            ("", ""), // manual install / dev build: no in-place update
        ];
        for (flavor, want) in cases {
            let got = select_update_asset_for(flavor, &assets).map_or("", |a| a.browser_download_url.as_str());
            assert_eq!(got, want, "flavor {flavor:?}");
        }
    }

    #[test]
    fn asset_sha256_only_when_valid() {
        let hex = "Ab".repeat(32);
        let cases = [
            (Some(format!("sha256:{hex}")), Some("ab".repeat(32))),
            (None, None),
            (Some(String::new()), None),
            (Some(hex.clone()), None),
            (Some(format!("sha512:{hex}")), None),
            (Some(format!("sha256:{}", &hex[1..])), None),
            (Some(format!("sha256:{}", "g".repeat(64))), None),
        ];
        for (digest, want) in cases {
            let a = ReleaseAsset { digest: digest.clone(), ..asset("a", "b") };
            assert_eq!(a.sha256(), want, "{digest:?}");
        }
        // As the release API sends it, with and without the field.
        let a: ReleaseAsset =
            serde_json::from_str(r#"{"name":"a","browser_download_url":"b","digest":null}"#).unwrap();
        assert_eq!(a.sha256(), None);
        let a: ReleaseAsset = serde_json::from_str(r#"{"name":"a","browser_download_url":"b"}"#).unwrap();
        assert_eq!(a.sha256(), None);
    }

    /// Serves `body` once on a local port and returns the URL of `name` there.
    fn serve_once(name: &str, body: &'static [u8]) -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/{name}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut req = Vec::new();
            let mut buf = [0; 1024];
            while !req.ends_with(b"\r\n\r\n") {
                let n = s.read(&mut buf).unwrap();
                req.extend_from_slice(&buf[..n]);
            }
            write!(s, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).unwrap();
            s.write_all(body).unwrap();
        });
        url
    }

    fn download(body: &'static [u8], sha256: &str) -> Result<(tempfile::TempDir, PathBuf), String> {
        let url = serve_once("setup.exe", body);
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(download_installer(&url, sha256, |_, _, _| {}))
    }

    // The SHA-256 of "abc" (FIPS 180-2, appendix B.1).
    const ABC_SHA256: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    #[test]
    fn download_matching_the_checksum_is_kept() {
        let (dir, installer) = download(b"abc", ABC_SHA256).unwrap();
        assert_eq!(installer, dir.path().join("setup.exe"));
        assert_eq!(std::fs::read(&installer).unwrap(), b"abc");
        let (other, _) = download(b"abc", ABC_SHA256).unwrap();
        assert_ne!(dir.path(), other.path(), "each download gets its own folder");
    }

    #[test]
    fn download_with_another_checksum_is_refused() {
        for (body, sha256) in [(&b"abd"[..], ABC_SHA256), (b"abc", ""), (b"", ABC_SHA256)] {
            let err = download(body, sha256).unwrap_err();
            assert!(err.contains("checksum"), "{err}");
        }
    }

    /// Runs the real install line with stand-ins for the installer and the app, in
    /// a folder whose name PowerShell could misread. Only on CI: elsewhere Windows
    /// would ask for admin rights.
    #[cfg(target_os = "windows")]
    #[test]
    fn windows_install_line_installs_then_starts_the_app() {
        if std::env::var_os("CI").is_none() {
            eprintln!("skipped: needs CI, where no admin prompt comes up");
            return;
        }
        // A copy without an uninstaller beside it was not installed: no /D= there.
        install_line_case(false, 0);
        install_line_case(true, 0);
        install_line_case(true, 2);
    }

    #[cfg(target_os = "windows")]
    fn install_line_case(has_uninstaller: bool, exit_code: i32) {
        let base = tempfile::Builder::new().prefix("it's $home \u{2019}x ").tempdir().unwrap();
        let download = base.path().join("download");
        std::fs::create_dir(&download).unwrap();
        let installer = download.join("setup.cmd");
        std::fs::write(
            &installer,
            format!("@chcp 65001 >nul\r\n@>\"%~dp0..\\installed.txt\" echo %*\r\n@exit {exit_code}\r\n"),
        )
        .unwrap();
        if has_uninstaller {
            std::fs::write(base.path().join("uninstall.exe"), "").unwrap();
        }
        let app = base.path().join("app.cmd");
        std::fs::write(
            &app,
            "@if exist \"%~dp0installed.txt\" >\"%~dp0started.tmp\" echo [%*]\r\n\
             @move \"%~dp0started.tmp\" \"%~dp0started.txt\"\r\n",
        )
        .unwrap();

        run_silent_installer(&installer, &app).unwrap();

        let started = base.path().join("started.txt");
        let end = std::time::Instant::now() + Duration::from_secs(60);
        while !started.exists() && std::time::Instant::now() < end {
            std::thread::sleep(Duration::from_millis(200));
        }
        assert!(started.exists(), "the app was not started after the installer");
        let app_args = std::fs::read_to_string(&started).unwrap();
        let expected = if exit_code == 0 { "[]".to_string() } else { format!("[{UPDATE_FAILED}]") };
        assert_eq!(app_args.trim(), expected, "installer exit code {exit_code}");
        let args = std::fs::read_to_string(base.path().join("installed.txt")).unwrap();
        let expected = if has_uninstaller {
            format!("/S /THISFOLDER /D={}", base.path().display())
        } else {
            "/S".to_string()
        };
        assert_eq!(args.trim(), expected);
        assert!(!download.exists(), "the download was not removed");
    }

    // Port of TestInstallFlavorManualBinary + TestInstallFlavorAppImage. Kept in
    // one test (env vars are process-global in Rust) so the two cases run
    // sequentially without a cross-test race on $APPIMAGE.
    #[cfg(target_os = "linux")]
    #[test]
    fn install_flavor_manual_and_appimage() {
        // A test binary is neither an AppImage nor package-owned → "" (the
        // regression behind "self-update is not supported" on hand-installed
        // binaries).
        std::env::remove_var("APPIMAGE");
        assert_eq!(install_flavor(), "", "non-packaged binary must be manual");

        std::env::set_var("APPIMAGE", "/home/user/Apps/ClawdPanel.AppImage");
        assert_eq!(install_flavor(), "appimage");
        std::env::remove_var("APPIMAGE");
    }

    // The acceptance gate: isNewerVersion parity, incl. the dev + rc cases the
    // issue calls out. Cases trace the Go algorithm verbatim.
    #[test]
    fn is_newer_version_parity() {
        // dev is always newer (even with an empty latest — the dev check is first).
        assert!(is_newer_version("2.0.0", "dev"));
        assert!(is_newer_version("", "dev"));

        // empty latest (non-dev current) is never newer; equal is never newer.
        assert!(!is_newer_version("", "1.0.0"));
        assert!(!is_newer_version("1.2.3", "1.2.3"));

        // leading `v` is tolerated on both sides.
        assert!(is_newer_version("v1.2.4", "v1.2.3"));
        assert!(!is_newer_version("v1.2.3", "v1.2.4"));

        // dotted major/minor/patch.
        assert!(is_newer_version("1.3.0", "1.2.9"));
        assert!(is_newer_version("2.0.0", "1.9.9"));
        assert!(!is_newer_version("1.2.9", "1.3.0"));

        // numeric (not lexicographic) component compare: 10 > 9.
        assert!(is_newer_version("1.10.0", "1.9.0"));
        assert!(!is_newer_version("1.9.0", "1.10.0"));

        // rc sub-comparator: rc2 > rc1, numeric so rc10 > rc9.
        assert!(is_newer_version("2.0.0-rc2", "2.0.0-rc1"));
        assert!(!is_newer_version("2.0.0-rc1", "2.0.0-rc2"));
        assert!(is_newer_version("2.0.0-rc10", "2.0.0-rc9"));

        // length tie-breaker (verbatim quirk): a 4-part rc tag outranks the bare
        // 3-part release and vice-versa.
        assert!(is_newer_version("2.0.0-rc1", "2.0.0"));
        assert!(!is_newer_version("2.0.0", "2.0.0-rc1"));
        assert!(is_newer_version("1.2.3.1", "1.2.3"));
    }
}
