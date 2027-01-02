//! `agy` from Google's releases, installed into hoshi's home: each release in its own folder
//! under `tools/antigravity`, the one in use named by `active.json`. It never updates itself:
//! hoshi installs the next release beside it.

use crate::release::{download, failure, get_json, hex, rename_with_retries, unique, write_failed};
use crate::updater::{UpdateFailure, UpdateOptions};
use crate::version::{Version, parse_version};
use flate2::read::GzDecoder;
use hoshi_core::{ProviderUpdateFailure, UpdateStep};
use serde_json::{Value, json};
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const MANIFESTS: &str =
    "https://antigravity-cli-auto-updater-974169037036.us-central1.run.app/manifests";
const DOWNLOADS: &str = "https://storage.googleapis.com/antigravity-public/antigravity-cli/";
const ACTIVE_FILE: &str = "active.json";
const COMPLETE_FILE: &str = ".install-complete.json";
const STAGING_PREFIX: &str = ".install-";
const POINTER_PREFIX: &str = ".active-";
/// Where an install sets aside the release it replaces, inside its staging folder.
const DISPLACED: &str = "displaced";
/// How old what an install left behind must be before another removes it: by then no install
/// still runs on it.
const STAGING_STALE_AFTER: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_EXECUTABLE_BYTES: u64 = 512 * 1024 * 1024;
/// How long a release just unpacked may take to say its version: the first run unpacks it.
const VERIFY_TIMEOUT: Duration = Duration::from_secs(90);

/// A platform Google builds `agy` for, as its manifests and downloads name it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Platform {
    /// The manifest's name: `windows_amd64`.
    target: &'static str,
    /// The download's folder: `windows-x64`.
    folder: &'static str,
    /// The download's file: `cli_windows_x64.exe`.
    file: &'static str,
}

impl Platform {
    fn archived(&self) -> bool {
        self.file.ends_with(".tar.gz")
    }

    fn executable(&self) -> &'static str {
        if self.archived() {
            "antigravity"
        } else {
            "agy.exe"
        }
    }
}

/// Each platform by system, processor and whether its C library is musl.
const PLATFORMS: [(&str, &str, bool, Platform); 8] = [
    platform(
        "windows",
        "x86_64",
        false,
        "windows_amd64",
        "windows-x64",
        "cli_windows_x64.exe",
    ),
    platform(
        "windows",
        "aarch64",
        false,
        "windows_arm64",
        "windows-arm",
        "cli_windows_arm64.exe",
    ),
    platform(
        "linux",
        "x86_64",
        false,
        "linux_amd64",
        "linux-x64",
        "cli_linux_x64.tar.gz",
    ),
    platform(
        "linux",
        "aarch64",
        false,
        "linux_arm64",
        "linux-arm",
        "cli_linux_arm64.tar.gz",
    ),
    platform(
        "linux",
        "x86_64",
        true,
        "linux_amd64_musl",
        "linux-x64-musl",
        "cli_linux_x64_musl.tar.gz",
    ),
    platform(
        "linux",
        "aarch64",
        true,
        "linux_arm64_musl",
        "linux-arm-musl",
        "cli_linux_arm64_musl.tar.gz",
    ),
    platform(
        "macos",
        "x86_64",
        false,
        "darwin_amd64",
        "darwin-x64",
        "cli_mac_x64.tar.gz",
    ),
    platform(
        "macos",
        "aarch64",
        false,
        "darwin_arm64",
        "darwin-arm",
        "cli_mac_arm64.tar.gz",
    ),
];

const fn platform(
    os: &'static str,
    arch: &'static str,
    musl: bool,
    target: &'static str,
    folder: &'static str,
    file: &'static str,
) -> (&'static str, &'static str, bool, Platform) {
    (
        os,
        arch,
        musl,
        Platform {
            target,
            folder,
            file,
        },
    )
}

fn platform_for(os: &str, arch: &str, musl: bool) -> Option<Platform> {
    PLATFORMS
        .iter()
        .find(|(each_os, each_arch, each_musl, _)| {
            *each_os == os && *each_arch == arch && *each_musl == musl
        })
        .map(|(_, _, _, platform)| *platform)
}

fn current_platform() -> Option<Platform> {
    let (os, arch) = (std::env::consts::OS, std::env::consts::ARCH);
    platform_for(os, arch, os == "linux" && musl_libc(arch))
}

/// Whether this Linux runs on musl, as Alpine does, by the loader it keeps.
fn musl_libc(arch: &str) -> bool {
    Path::new(&format!("/lib/ld-musl-{arch}.so.1")).exists()
        || Path::new(&format!("/lib/libc.musl-{arch}.so.1")).exists()
}

/// A release the manifest names.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Release {
    version: String,
    url: String,
    sha512: Vec<u8>,
}

/// `1.2.3` and nothing else: it names a folder.
fn is_version(text: &str) -> bool {
    let parts: Vec<&str> = text.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()))
}

/// The release a manifest names, when its download is Google's own file for `platform`.
fn release_of(manifest: &Value, platform: &Platform) -> Option<Release> {
    let version = manifest["version"]
        .as_str()
        .filter(|version| is_version(version))?;
    let url = manifest["url"].as_str()?;
    let build = url.strip_prefix(&format!("{DOWNLOADS}{version}-"))?;
    let (build, path) = build.split_once('/')?;
    let expected = format!("{}/{}", platform.folder, platform.file);
    if build.is_empty() || !build.chars().all(|c| c.is_ascii_digit()) || path != expected {
        return None;
    }
    let sha512 = manifest["sha512"].as_str()?;
    if sha512.len() != 128 || !sha512.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let sha512 = (0..sha512.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&sha512[at..at + 2], 16).ok())
        .collect::<Option<Vec<u8>>>()?;
    Some(Release {
        version: version.to_owned(),
        url: url.to_owned(),
        sha512,
    })
}

fn latest_release(platform: &Platform) -> Option<Release> {
    release_of(
        &get_json(&format!("{MANIFESTS}/{}.json", platform.target))?,
        platform,
    )
}

/// The latest release of `agy` for this system; reaches the network.
pub(super) fn latest_version() -> Option<String> {
    Some(latest_release(&current_platform()?)?.version)
}

/// hoshi's own installs of `agy`, under `<hoshi home>/tools/antigravity`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AntigravityInstall {
    dir: PathBuf,
}

impl AntigravityInstall {
    pub fn new(hoshi_home: &Path) -> Self {
        Self {
            dir: hoshi_home.join("tools").join("antigravity"),
        }
    }

    /// Whether Google builds `agy` for this system.
    pub(super) fn supported() -> bool {
        current_platform().is_some()
    }

    /// The executable of the release in use; `None` until one was installed.
    pub fn binary(&self) -> Option<PathBuf> {
        whole(&self.dir.join(self.active()?))
    }

    /// The version of the release in use, when `binary` is its executable. It ran and said so
    /// before it was put in use.
    pub(super) fn version_of(&self, binary: &Path) -> Option<Version> {
        let version = self.active()?;
        (whole(&self.dir.join(&version))? == binary)
            .then(|| parse_version(&version))
            .flatten()
    }

    fn active(&self) -> Option<String> {
        let text = fs::read_to_string(self.dir.join(ACTIVE_FILE)).ok()?;
        let active: Value = serde_json::from_str(&text).ok()?;
        let version = active["version"].as_str()?;
        is_version(version).then(|| version.to_owned())
    }

    /// Installs the latest release unless it is the one in use, and switches to it once it is
    /// whole and starts. Returns the version now in use. Reaches the network.
    pub fn install(&self, step: impl FnMut(UpdateStep)) -> Result<String, UpdateFailure> {
        self.install_with(&UpdateOptions::default(), step)
    }

    /// [`AntigravityInstall::install`], downloading the release in use again to repair it
    /// when `options` reinstall, and stopping the download once they cancel.
    pub fn install_with(
        &self,
        options: &UpdateOptions,
        mut step: impl FnMut(UpdateStep),
    ) -> Result<String, UpdateFailure> {
        let platform =
            current_platform().ok_or_else(|| failure(ProviderUpdateFailure::Unsupported))?;
        step(UpdateStep::Downloading { percent: None });
        cancelled(&options.cancel)?;
        let release = latest_release(&platform)
            .ok_or_else(|| failure(ProviderUpdateFailure::DownloadFailed))?;
        cancelled(&options.cancel)?;
        fs::create_dir_all(&self.dir).map_err(write_failed)?;
        self.sweep_staging();
        let destination = self.dir.join(&release.version);
        if !options.reinstall && completed(&destination, &release) {
            step(UpdateStep::Verifying);
            if verify(&destination.join(platform.executable()), &release.version) {
                cancelled(&options.cancel)?;
                return self.activate(&release.version).map(|()| release.version);
            }
        }
        let staging = self.dir.join(format!("{STAGING_PREFIX}{}", unique()));
        fs::create_dir(&staging).map_err(write_failed)?;
        let installed =
            stage(&platform, &release, &staging, &options.cancel, &mut step).and_then(|runtime| {
                cancelled(&options.cancel)?;
                self.place(&runtime, &destination, &staging, &release.version)
            });
        if installed.is_ok() || !staging.join(DISPLACED).exists() {
            let _ = fs::remove_dir_all(&staging);
        }
        installed?;
        Ok(release.version)
    }

    /// Puts the release staged in `runtime` at `destination` and switches to it. The release
    /// there until then stays in `staging` until the switch is made, and goes back when it
    /// fails; left there when it can't go back either.
    fn place(
        &self,
        runtime: &Path,
        destination: &Path,
        staging: &Path,
        version: &str,
    ) -> Result<(), UpdateFailure> {
        replace(runtime, destination, staging)?;
        let activated = self.activate(version);
        let displaced = staging.join(DISPLACED);
        if activated.is_err()
            && displaced.exists()
            && rename_with_retries(destination, &staging.join("failed")).is_ok()
        {
            let _ = rename_with_retries(&displaced, destination);
        }
        activated
    }

    /// Removes every release hoshi installed, the pointer to the one in use first, so what a
    /// failure leaves behind is never taken for an install.
    pub fn remove(&self) -> Result<(), UpdateFailure> {
        match fs::remove_file(self.dir.join(ACTIVE_FILE)) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(write_failed(error)),
        }
        match fs::remove_dir_all(&self.dir) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(write_failed(error)),
        }
    }

    /// Points `active.json` at `version` in one rename, then drops the releases no longer in
    /// use, as far as nothing holds them.
    fn activate(&self, version: &str) -> Result<(), UpdateFailure> {
        let pointer = self.dir.join(format!("{POINTER_PREFIX}{}.json", unique()));
        fs::write(&pointer, json!({ "version": version }).to_string()).map_err(write_failed)?;
        if let Err(error) = rename_with_retries(&pointer, &self.dir.join(ACTIVE_FILE)) {
            let _ = fs::remove_file(&pointer);
            return Err(write_failed(error));
        }
        if let Ok(entries) = fs::read_dir(&self.dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if is_version(&name) && name != version {
                    let _ = remove_release(&entry.path());
                }
            }
        }
        Ok(())
    }

    /// Removes what installs that never ended left behind, once it is old enough that none of
    /// them still runs.
    fn sweep_staging(&self) {
        self.sweep_older_than(STAGING_STALE_AFTER);
    }

    fn sweep_older_than(&self, cutoff: Duration) {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with(STAGING_PREFIX) && !name.starts_with(POINTER_PREFIX) {
                continue;
            }
            let stale = entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .is_none_or(|age| age >= cutoff);
            if stale && self.restore_displaced(&entry.path()) {
                let path = entry.path();
                let _ = fs::remove_dir_all(&path).or_else(|_| fs::remove_file(&path));
            }
        }
    }

    /// Puts back the release an install set aside in `staging` and couldn't restore, unless a
    /// whole release took its place since; false when it is still there. One that never got
    /// its completion record was never used, so it isn't kept.
    fn restore_displaced(&self, staging: &Path) -> bool {
        let displaced = staging.join(DISPLACED);
        if !displaced.is_dir() {
            return true;
        }
        let record = match fs::read_to_string(displaced.join(COMPLETE_FILE)) {
            Ok(record) => record,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return true,
            Err(_) => return false,
        };
        let version = serde_json::from_str::<Value>(&record)
            .ok()
            .and_then(|record| record["version"].as_str().map(str::to_owned))
            .filter(|version| is_version(version));
        let Some(version) = version else {
            return false;
        };
        let destination = self.dir.join(version);
        if whole(&destination).is_some() {
            return true;
        }
        (!destination.exists() || remove_release(&destination).is_ok())
            && rename_with_retries(&displaced, &destination).is_ok()
    }
}

/// The executable of the release in `dir`, when it is whole.
fn whole(dir: &Path) -> Option<PathBuf> {
    dir.join(COMPLETE_FILE).is_file().then_some(())?;
    let binary = dir.join(current_platform()?.executable());
    binary.is_file().then_some(binary)
}

fn cancelled(cancel: &AtomicBool) -> Result<(), UpdateFailure> {
    if cancel.load(Ordering::SeqCst) {
        Err(failure(ProviderUpdateFailure::Cancelled))
    } else {
        Ok(())
    }
}

/// Downloads, unpacks and checks `release` in `staging`; the folder it is whole in.
fn stage(
    platform: &Platform,
    release: &Release,
    staging: &Path,
    cancel: &AtomicBool,
    step: &mut impl FnMut(UpdateStep),
) -> Result<PathBuf, UpdateFailure> {
    let runtime = staging.join("runtime");
    fs::create_dir(&runtime).map_err(write_failed)?;
    let executable = runtime.join(platform.executable());
    if platform.archived() {
        let archive = staging.join("download.tar.gz");
        download(&release.url, &release.sha512, &archive, cancel, step)?;
        cancelled(cancel)?;
        step(UpdateStep::Extracting);
        extract(&archive, platform.executable(), &executable)?;
        let _ = fs::remove_file(&archive);
    } else {
        download(&release.url, &release.sha512, &executable, cancel, step)?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o555))
            .map_err(write_failed)?;
    }
    cancelled(cancel)?;
    step(UpdateStep::Verifying);
    if !verify(&executable, &release.version) {
        return Err(failure(ProviderUpdateFailure::VerifyFailed));
    }
    let record = json!({ "version": release.version, "sha512": hex(&release.sha512) });
    fs::write(runtime.join(COMPLETE_FILE), record.to_string()).map_err(write_failed)?;
    Ok(runtime)
}

/// Puts the release staged in `runtime` at `destination`, the one there until then set aside
/// in `staging` and put back when the new one can't take its place; left there when it can't
/// be put back either.
fn replace(runtime: &Path, destination: &Path, staging: &Path) -> Result<(), UpdateFailure> {
    let displaced = staging.join(DISPLACED);
    let held = destination.exists();
    if held {
        rename_with_retries(destination, &displaced).map_err(write_failed)?;
    }
    rename_with_retries(runtime, destination).map_err(|error| {
        if held {
            let _ = rename_with_retries(&displaced, destination);
        }
        write_failed(error)
    })
}

/// Writes the archive's one entry, the executable named `name`, to `to`. Headers that only
/// describe the archive, as a pax global header does, are no entries.
fn extract(archive: &Path, name: &str, to: &Path) -> Result<(), UpdateFailure> {
    let unpack_failed = || failure(ProviderUpdateFailure::VerifyFailed);
    let file = fs::File::open(archive).map_err(write_failed)?;
    let mut entries = tar::Archive::new(GzDecoder::new(file));
    let mut entries = entries
        .entries()
        .map_err(|_| unpack_failed())?
        .filter(|entry| {
            !entry
                .as_ref()
                .is_ok_and(|entry| entry.header().entry_type().is_pax_global_extensions())
        });
    let mut entry = entries
        .next()
        .ok_or_else(unpack_failed)?
        .map_err(|_| unpack_failed())?;
    let path = entry.path().map_err(|_| unpack_failed())?;
    if path != Path::new(name) || !entry.header().entry_type().is_file() {
        return Err(unpack_failed());
    }
    let mut output = fs::File::create(to).map_err(write_failed)?;
    let copied = io::copy(
        &mut (&mut entry).take(MAX_EXECUTABLE_BYTES + 1),
        &mut output,
    )
    .map_err(write_failed)?;
    if copied == 0 || copied > MAX_EXECUTABLE_BYTES || entries.next().is_some() {
        return Err(unpack_failed());
    }
    Ok(())
}

/// Whether `binary` runs and says it is `version`.
fn verify(binary: &Path, version: &str) -> bool {
    super::version_output(binary, VERIFY_TIMEOUT).is_some_and(|output| {
        output
            .split_whitespace()
            .any(|word| word.trim_start_matches('v') == version)
    })
}

fn completed(dir: &Path, release: &Release) -> bool {
    let Ok(text) = fs::read_to_string(dir.join(COMPLETE_FILE)) else {
        return false;
    };
    serde_json::from_str::<Value>(&text).is_ok_and(|record| {
        record["version"] == release.version.as_str()
            && record["sha512"] == hex(&release.sha512).as_str()
    })
}

/// Removes the completion record first, so a release only partly removed is never taken
/// for whole.
fn remove_release(dir: &Path) -> io::Result<()> {
    match fs::remove_file(dir.join(COMPLETE_FILE)) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    fs::remove_dir_all(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn windows() -> Platform {
        PLATFORMS[0].3
    }

    fn manifest(url: &str) -> Value {
        json!({ "version": "1.5.23", "url": url, "sha512": "ab".repeat(64) })
    }

    #[test]
    fn only_googles_own_file_for_this_system_is_a_release() {
        let url = format!("{DOWNLOADS}1.5.23-4790387785728000/windows-x64/cli_windows_x64.exe");
        assert_eq!(
            release_of(&manifest(&url), &windows()),
            Some(Release {
                version: "1.5.23".into(),
                url: url.clone(),
                sha512: vec![0xab; 64],
            })
        );
        for other in [
            format!("{DOWNLOADS}1.5.23-4790387785728000/linux-x64/cli_linux_x64.tar.gz"),
            format!("{DOWNLOADS}1.5.22-4790387785728000/windows-x64/cli_windows_x64.exe"),
            "https://example.com/1.5.23-1/windows-x64/cli_windows_x64.exe".to_owned(),
            format!("{DOWNLOADS}1.5.23-12/../windows-x64/cli_windows_x64.exe"),
        ] {
            assert_eq!(release_of(&manifest(&other), &windows()), None, "{other}");
        }
        let mut short = manifest(&url);
        short["sha512"] = json!("abc");
        assert_eq!(release_of(&short, &windows()), None);
        for digest in [
            format!("a{}b", "é".repeat(63)),
            format!("+a{}", "b".repeat(126)),
        ] {
            let mut odd = manifest(&url);
            odd["sha512"] = json!(digest);
            assert_eq!(release_of(&odd, &windows()), None, "{digest}");
        }
    }

    #[test]
    fn a_release_that_cant_take_the_place_of_the_one_in_use_leaves_it_there() {
        let dir = std::env::temp_dir().join(format!("hoshi-agy-replace-{}", unique()));
        let (destination, staging) = (dir.join("1.5.23"), dir.join(".install-1"));
        fs::create_dir_all(&destination).unwrap();
        fs::create_dir_all(&staging).unwrap();
        fs::write(destination.join("agy"), b"old").unwrap();

        assert!(replace(&staging.join("missing"), &destination, &staging).is_err());
        assert_eq!(fs::read(destination.join("agy")).unwrap(), b"old");

        let runtime = staging.join("runtime");
        fs::create_dir(&runtime).unwrap();
        fs::write(runtime.join("agy"), b"new").unwrap();
        replace(&runtime, &destination, &staging).unwrap();
        assert_eq!(fs::read(destination.join("agy")).unwrap(), b"new");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn an_archive_gives_up_only_its_one_executable() {
        let dir = std::env::temp_dir().join(format!("hoshi-agy-extract-{}", unique()));
        fs::create_dir_all(&dir).unwrap();
        let pack = |entries: &[(&str, &[u8])]| {
            let archive = dir.join("cli.tar.gz");
            let file = fs::File::create(&archive).unwrap();
            let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(
                file,
                flate2::Compression::fast(),
            ));
            for (name, data) in entries {
                let mut header = tar::Header::new_gnu();
                header.set_size(data.len() as u64);
                header.set_mode(0o755);
                header.set_cksum();
                builder.append_data(&mut header, name, *data).unwrap();
            }
            builder.into_inner().unwrap().finish().unwrap();
            archive
        };
        let to = dir.join("antigravity");
        let archive = pack(&[("antigravity", b"binary")]);
        extract(&archive, "antigravity", &to).unwrap();
        assert_eq!(fs::read(&to).unwrap(), b"binary");
        let archive = pack(&[("antigravity", b"binary"), ("extra", b"x")]);
        assert!(extract(&archive, "antigravity", &to).is_err());
        let archive = pack(&[("other", b"binary")]);
        assert!(extract(&archive, "antigravity", &to).is_err());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_musl_linux_takes_googles_musl_release() {
        let musl = platform_for("linux", "x86_64", true).unwrap();
        assert_eq!(musl.target, "linux_amd64_musl");
        let url = format!("{DOWNLOADS}1.5.23-12/linux-x64-musl/cli_linux_x64_musl.tar.gz");
        assert!(release_of(&manifest(&url), &musl).is_some());
        let glibc = platform_for("linux", "x86_64", false).unwrap();
        assert_eq!(release_of(&manifest(&url), &glibc), None);
        assert_eq!(
            platform_for("linux", "aarch64", true).map(|platform| platform.file),
            Some("cli_linux_arm64_musl.tar.gz")
        );
        assert_eq!(platform_for("windows", "x86_64", true), None);
    }

    #[test]
    fn a_pax_global_header_is_no_entry_of_the_archive() {
        let dir = std::env::temp_dir().join(format!("hoshi-agy-pax-{}", unique()));
        fs::create_dir_all(&dir).unwrap();
        let archive = dir.join("cli.tar.gz");
        let file = fs::File::create(&archive).unwrap();
        let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(
            file,
            flate2::Compression::fast(),
        ));
        let global = b"52 comment=0123456789abcdef0123456789abcdef01234567\n";
        let mut header = tar::Header::new_ustar();
        header.set_entry_type(tar::EntryType::XGlobalHeader);
        header.set_size(global.len() as u64);
        header.set_cksum();
        builder
            .append_data(&mut header, "pax_global_header", &global[..])
            .unwrap();
        let mut header = tar::Header::new_ustar();
        header.set_size(6);
        header.set_mode(0o755);
        header.set_cksum();
        builder
            .append_data(&mut header, "antigravity", &b"binary"[..])
            .unwrap();
        builder.into_inner().unwrap().finish().unwrap();

        let to = dir.join("antigravity");
        extract(&archive, "antigravity", &to).unwrap();
        assert_eq!(fs::read(&to).unwrap(), b"binary");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn only_what_an_install_left_long_ago_is_swept() {
        let home = std::env::temp_dir().join(format!("hoshi-agy-sweep-{}", unique()));
        let install = AntigravityInstall::new(&home);
        let running = install.dir.join(format!("{STAGING_PREFIX}running"));
        fs::create_dir_all(&running).unwrap();
        let (fresh, old) = (
            install.dir.join(format!("{POINTER_PREFIX}fresh.json")),
            install.dir.join(format!("{POINTER_PREFIX}old.json")),
        );
        fs::write(&fresh, "{}").unwrap();
        fs::write(&old, "{}").unwrap();
        let long_ago = std::time::SystemTime::now() - 2 * STAGING_STALE_AFTER;
        fs::File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(long_ago)
            .unwrap();

        install.sweep_staging();

        assert!(running.is_dir());
        assert!(fresh.is_file());
        assert!(!old.exists());
        let _ = fs::remove_dir_all(home);
    }

    #[test]
    fn a_release_an_install_could_not_put_back_is_restored_not_swept() {
        let home = std::env::temp_dir().join(format!("hoshi-agy-displaced-{}", unique()));
        let install = AntigravityInstall::new(&home);
        let failed = |name: &str, record: Option<String>| {
            let staging = install.dir.join(format!("{STAGING_PREFIX}{name}"));
            let displaced = staging.join(DISPLACED);
            fs::create_dir_all(&displaced).unwrap();
            if let Some(record) = record {
                fs::write(displaced.join(COMPLETE_FILE), record).unwrap();
            }
            staging
        };
        let record = |version: &str| Some(json!({ "version": version }).to_string());
        let lost = failed("lost", record("1.5.23"));
        let replaced = failed("replaced", record("1.6.0"));
        let executable = current_platform().unwrap().executable();
        let release = |version: &str, files: &[&str]| {
            let dir = install.dir.join(version);
            fs::create_dir_all(&dir).unwrap();
            for file in files {
                fs::write(dir.join(file), "{}").unwrap();
            }
        };
        release("1.6.0", &[COMPLETE_FILE, executable]);
        let over_partial = failed("over-partial", record("1.7.0"));
        release("1.7.0", &[]);
        let over_no_executable = failed("over-no-executable", record("1.8.0"));
        release("1.8.0", &[COMPLETE_FILE]);
        let never_whole = failed("never-whole", None);
        let unreadable = failed("unreadable", Some("not json".into()));

        install.sweep_older_than(Duration::ZERO);

        assert!(install.dir.join("1.5.23").join(COMPLETE_FILE).is_file());
        assert!(install.dir.join("1.7.0").join(COMPLETE_FILE).is_file());
        assert!(install.dir.join("1.6.0").join(executable).is_file());
        assert_eq!(
            fs::read_to_string(install.dir.join("1.8.0").join(COMPLETE_FILE)).unwrap(),
            record("1.8.0").unwrap()
        );
        for swept in [
            lost,
            replaced,
            over_partial,
            over_no_executable,
            never_whole,
        ] {
            assert!(!swept.exists(), "{}", swept.display());
        }
        assert!(unreadable.join(DISPLACED).join(COMPLETE_FILE).is_file());
        let _ = fs::remove_dir_all(home);
    }

    #[test]
    fn a_release_is_put_back_when_the_switch_to_its_replacement_fails() {
        let home = std::env::temp_dir().join(format!("hoshi-agy-place-{}", unique()));
        let install = AntigravityInstall::new(&home);
        let staging = install.dir.join(format!("{STAGING_PREFIX}place"));
        let runtime = staging.join("runtime");
        let destination = install.dir.join("1.5.23");
        fs::create_dir_all(&runtime).unwrap();
        fs::create_dir_all(&destination).unwrap();
        fs::write(runtime.join("new"), "").unwrap();
        fs::write(destination.join("old"), "").unwrap();
        let pointer = install.dir.join(ACTIVE_FILE);
        fs::create_dir_all(&pointer).unwrap();
        fs::write(pointer.join("blocker"), "").unwrap();

        let placed = install.place(&runtime, &destination, &staging, "1.5.23");

        assert!(placed.is_err());
        assert!(destination.join("old").is_file());
        assert!(!destination.join("new").exists());
        assert!(!staging.join(DISPLACED).exists());
        let _ = fs::remove_dir_all(home);
    }

    #[test]
    fn the_release_in_use_is_the_whole_one_active_names() {
        let home = std::env::temp_dir().join(format!("hoshi-agy-install-{}", unique()));
        let install = AntigravityInstall::new(&home);
        assert_eq!(install.binary(), None);
        let platform = current_platform().unwrap();
        let release = install.dir.join("1.5.23");
        fs::create_dir_all(&release).unwrap();
        fs::write(release.join(platform.executable()), b"").unwrap();
        install.activate("1.5.23").unwrap();
        assert_eq!(install.binary(), None, "not whole yet");
        fs::write(release.join(COMPLETE_FILE), "{}").unwrap();
        assert_eq!(install.binary(), Some(release.join(platform.executable())));
        let _ = fs::remove_dir_all(home);
    }

    #[test]
    fn removing_drops_every_release_and_is_done_once_gone() {
        let home = std::env::temp_dir().join(format!("hoshi-agy-remove-{}", unique()));
        let install = AntigravityInstall::new(&home);
        let platform = current_platform().unwrap();
        let release = install.dir.join("1.5.23");
        fs::create_dir_all(&release).unwrap();
        fs::write(release.join(platform.executable()), b"").unwrap();
        fs::write(release.join(COMPLETE_FILE), "{}").unwrap();
        install.activate("1.5.23").unwrap();
        assert!(install.binary().is_some());

        install.remove().unwrap();
        assert_eq!(install.binary(), None);
        assert!(!install.dir.exists());
        install.remove().unwrap();
        let _ = fs::remove_dir_all(home);
    }
}
