#[cfg(target_os = "linux")]
use ashpd::flatpak::{self, Flatpak};
use futures::StreamExt as _;
use launcher_bridge::{FrontendSender, MessageToFrontend, NotificationLevel, UpdateStatusView};
use launcher_build_config::UpdateSource;
use reqwest::{
    Client,
    header::{ACCEPT, USER_AGENT},
};
use std::{env, fs, process::Command, sync::Arc};

use serde::Deserialize;

/// A package manager owns the installed binary, so the launcher must not
/// replace it and can only tell the user that an update is available.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Packaging {
    Direct,
    #[cfg(target_os = "linux")]
    Flatpak,
    Nix,
}

fn get_packaging_type() -> Packaging {
    #[cfg(target_os = "linux")]
    if env::var_os("FLATPAK_ID").is_some() || std::path::Path::new("/.flatpak-info").exists() {
        return Packaging::Flatpak;
    }
    if env::current_exe().is_ok_and(|exe| exe.starts_with("/nix/store")) {
        return Packaging::Nix;
    }
    Packaging::Direct
}

fn os_dir() -> &'static str {
    #[cfg(target_os = "windows")]
    return "windows";
    #[cfg(target_os = "linux")]
    return "linux";
    #[cfg(target_os = "macos")]
    return "macos";
}

fn release_file() -> String {
    #[cfg(target_os = "windows")]
    return format!("{}.exe", launcher_build_config::launcher_name());
    #[cfg(target_os = "linux")]
    return launcher_build_config::release_lower_name();
    #[cfg(target_os = "macos")]
    return format!(
        "{}_macos.tar.gz",
        launcher_build_config::release_lower_name()
    );
}

/// The name `potato publish-launcher` stores the file under on the site.
fn site_file() -> &'static str {
    #[cfg(target_os = "windows")]
    return "launcher.exe";
    #[cfg(target_os = "linux")]
    return "launcher";
    #[cfg(target_os = "macos")]
    return "launcher_macos.tar.gz";
}

struct Release {
    version: String,
    download_url: Option<String>,
}

#[derive(Deserialize)]
struct GitHubRelease {
    tag_name: String,
    assets: Vec<GitHubAsset>,
}

#[derive(Deserialize)]
struct GitHubAsset {
    name: String,
    browser_download_url: String,
}

/// GitHub renames uploaded files, e.g. `Potato Launcher.exe` -> `Potato.Launcher.exe
fn same_asset_name(asset: &str, file: &str) -> bool {
    let letters = |name: &str| name.replace(|c: char| !c.is_ascii_alphanumeric(), "");
    letters(asset) == letters(file)
}

async fn fetch_release(client: &Client) -> anyhow::Result<Release> {
    match launcher_build_config::update_source() {
        None => Err(anyhow::anyhow!("No update source configured")),
        Some(UpdateSource::Static(base)) => {
            let dir = format!("{base}/{}", os_dir());
            let version = client
                .get(format!("{dir}/version.txt"))
                .send()
                .await?
                .error_for_status()?
                .text()
                .await?;
            Ok(Release {
                version: version.trim().to_string(),
                download_url: Some(format!("{dir}/{}", site_file())),
            })
        }
        Some(UpdateSource::GitHub(repo)) => {
            let file = release_file();
            let release: GitHubRelease = client
                .get(format!(
                    "https://api.github.com/repos/{repo}/releases/latest"
                ))
                .header(USER_AGENT, "potato-launcher")
                .header(ACCEPT, "application/vnd.github+json")
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            let download_url = release
                .assets
                .into_iter()
                .find(|asset| same_asset_name(&asset.name, &file))
                .map(|asset| asset.browser_download_url);
            Ok(Release {
                version: release.tag_name,
                download_url,
            })
        }
    }
}

fn should_check_updates() -> bool {
    if env::var("CARGO").is_ok() {
        log::info!("Running from cargo, skipping auto-update");
        return false;
    }
    if launcher_build_config::version().is_none() {
        log::info!("Version not set, skipping auto-update");
        return false;
    }
    if launcher_build_config::update_source().is_none() {
        log::info!("Update source not set, skipping auto-update");
        return false;
    }
    true
}

fn is_connect_error(e: &anyhow::Error) -> bool {
    if let Some(e) = e.downcast_ref::<reqwest::Error>() {
        return e.is_connect() || e.status().is_some_and(|s| s.as_u16() == 523);
    }
    false
}

fn is_read_only_error(e: &anyhow::Error) -> bool {
    if let Some(e) = e.downcast_ref::<std::io::Error>() {
        return matches!(
            e.kind(),
            std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
        ) || e.raw_os_error() == Some(18);
    }
    false
}

async fn newer_release(client: &Client) -> anyhow::Result<Option<Release>> {
    let release = fetch_release(client).await?;
    let local = launcher_build_config::version().expect("version checked in should_check_updates");
    Ok(is_newer(&release.version, local).then_some(release))
}

/// Semver when both parse (`v` prefix allowed), otherwise any difference.
fn is_newer(remote: &str, local: &str) -> bool {
    let parse =
        |version: &str| semver::Version::parse(version.strip_prefix('v').unwrap_or(version)).ok();
    match (parse(remote), parse(local)) {
        (Some(remote), Some(local)) => remote > local,
        _ => remote != local,
    }
}

async fn download(
    client: &Client,
    frontend: &FrontendSender,
    release: &Release,
) -> anyhow::Result<Vec<u8>> {
    let url = release
        .download_url
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("Release {} has no file for this OS", release.version))?;
    let response = client.get(url).send().await?.error_for_status()?;
    let total = response.content_length().unwrap_or(0);
    let mut bytes = Vec::with_capacity(total as usize);
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        bytes.extend_from_slice(&chunk);
        frontend.send(MessageToFrontend::UpdateStatus(
            UpdateStatusView::Downloading {
                current: bytes.len() as u64,
                total,
                percentage_only: false,
            },
        ));
    }
    Ok(bytes)
}

/// Starts a fresh launcher process with the same arguments and exits this one.
pub async fn restart_launcher() -> anyhow::Result<()> {
    #[cfg(target_os = "linux")]
    if get_packaging_type() == Packaging::Flatpak {
        use std::{collections::HashMap, os::fd::OwnedFd};

        let proxy = Flatpak::new().await?;
        let mut argv = vec![env::current_exe()?.into_string().unwrap()];
        argv.extend(env::args().skip(1));
        proxy
            .spawn(
                env::current_dir()?,
                &argv,
                HashMap::<u32, OwnedFd>::new(),
                HashMap::new(),
                flatpak::SpawnFlags::LATEST_VERSION,
                flatpak::SpawnOptions::default(),
            )
            .await?;
        std::process::exit(0);
    }
    Command::new(&env::current_exe()?)
        .args(env::args().skip(1))
        .spawn()?;
    std::process::exit(0);
}

#[cfg(not(target_os = "macos"))]
fn replace_and_restart(new_binary: &[u8]) -> anyhow::Result<()> {
    // on linux, current_exe() returns the deleted binary after the replacement
    let current_exe = env::current_exe()?;
    let temp_exe = env::temp_dir().join("new_launcher_update");
    fs::write(&temp_exe, new_binary)?;
    self_replace::self_replace(&temp_exe)?;
    fs::remove_file(&temp_exe).ok();
    Command::new(&current_exe)
        .args(env::args().skip(1))
        .spawn()?;
    std::process::exit(0);
}

#[cfg(target_os = "macos")]
fn replace_and_restart(new_archive: &[u8]) -> anyhow::Result<()> {
    use flate2::read::GzDecoder;
    use tar::Archive;

    let current_exe = env::current_exe()?;
    let contents_dir = current_exe
        .parent()
        .ok_or_else(|| anyhow::anyhow!("No parent dir for executable"))?;
    let bundle_dir = contents_dir
        .parent()
        .ok_or_else(|| anyhow::anyhow!("No Contents dir"))?
        .parent()
        .ok_or_else(|| anyhow::anyhow!("No bundle dir"))?;

    let app_name = bundle_dir
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| anyhow::anyhow!("Bundle dir has no name"))?;

    if !app_name.ends_with(".app") {
        return Err(anyhow::anyhow!(
            "Not running inside a .app bundle: {bundle_dir:?}"
        ));
    }

    let temp_dir = env::temp_dir().join("launcher_update_extract");
    let backup_dir = env::temp_dir().join("launcher_update_backup");

    if temp_dir.exists() {
        fs::remove_dir_all(&temp_dir)?;
    }
    fs::create_dir_all(&temp_dir)?;

    let gz = GzDecoder::new(new_archive);
    let mut archive = Archive::new(gz);
    archive.unpack(&temp_dir)?;

    if backup_dir.exists() {
        fs::remove_dir_all(&backup_dir)?;
    }
    fs::rename(bundle_dir, &backup_dir)?;
    fs::rename(temp_dir.join("update.app"), bundle_dir)?;
    fs::remove_dir_all(&backup_dir).ok();

    Command::new(&current_exe)
        .args(env::args().skip(1))
        .spawn()?;
    std::process::exit(0);
}

/// Starts the update check. Self-updating installs block on the update screen
/// until it finishes; package-managed installs only get a notification.
pub fn start(client: Client, frontend: FrontendSender) {
    if !should_check_updates() {
        frontend.send(MessageToFrontend::UpdateStatus(
            UpdateStatusView::NotApplicable,
        ));
        return;
    }
    let packaging = get_packaging_type();
    frontend.send(MessageToFrontend::UpdateStatus(
        if packaging == Packaging::Nix {
            log::info!("Installed via nix, only checking for update notifications");
            UpdateStatusView::NotApplicable
        } else {
            UpdateStatusView::Checking
        },
    ));
    tokio::spawn(check(client, frontend, packaging));
}

async fn check(client: Client, frontend: FrontendSender, packaging: Packaging) {
    let release = match newer_release(&client).await {
        Ok(None) => {
            frontend.send(MessageToFrontend::UpdateStatus(UpdateStatusView::UpToDate));
            return;
        }
        Ok(Some(release)) => release,
        Err(e) => {
            log::error!("Failed to check for updates: {e:#}");
            if packaging == Packaging::Nix {
                return;
            }
            frontend.send(MessageToFrontend::UpdateStatus(UpdateStatusView::Error {
                message: Arc::from(e.to_string()),
                offline: is_connect_error(&e),
            }));
            return;
        }
    };
    match packaging {
        Packaging::Nix => {
            frontend.send(MessageToFrontend::Notification {
                level: NotificationLevel::Warning,
                message: Arc::from(launcher_i18n::update::available_nix()),
            });
        }
        #[cfg(target_os = "linux")]
        Packaging::Flatpak => do_update_flatpak(frontend).await,
        Packaging::Direct => do_update_direct(client, frontend, release).await,
    }
}

async fn do_update_direct(client: Client, frontend: FrontendSender, release: Release) {
    match download(&client, &frontend, &release).await {
        Ok(bytes) => {
            frontend.send(MessageToFrontend::UpdateStatus(UpdateStatusView::Replacing));
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            if let Err(e) = replace_and_restart(&bytes) {
                log::error!("Failed to apply update: {e:#}");
                let status = if is_read_only_error(&e) {
                    UpdateStatusView::ReadOnly
                } else {
                    UpdateStatusView::Error {
                        message: Arc::from(e.to_string()),
                        offline: false,
                    }
                };
                frontend.send(MessageToFrontend::UpdateStatus(status));
            }
        }
        Err(e) => {
            log::error!("Failed to download update: {e:#}");
            let status = if is_read_only_error(&e) {
                UpdateStatusView::ReadOnly
            } else {
                UpdateStatusView::Error {
                    message: Arc::from(e.to_string()),
                    offline: is_connect_error(&e),
                }
            };
            frontend.send(MessageToFrontend::UpdateStatus(status));
        }
    }
}

#[cfg(target_os = "linux")]
enum FlatpakUpdateResult {
    Done,
    AccessDenied,
    NotSupported,
}

#[cfg(target_os = "linux")]
async fn _do_update_flatpak(frontend: &FrontendSender) -> anyhow::Result<FlatpakUpdateResult> {
    use anyhow::bail;
    use ashpd::flatpak::{
        CreateUpdateMonitorOptions,
        update_monitor::{UpdateOptions, UpdateStatus},
    };

    let proxy = Flatpak::new().await?;
    let monitor = proxy
        .create_update_monitor(CreateUpdateMonitorOptions::default())
        .await?;
    let mut progress_stream = monitor.receive_progress().await?;
    monitor.update(None, UpdateOptions::default()).await?;
    while let Some(progress) = progress_stream.next().await {
        match progress.status() {
            None | Some(UpdateStatus::Running) => {
                frontend.send(MessageToFrontend::UpdateStatus(
                    UpdateStatusView::Downloading {
                        current: (progress.op().unwrap_or(0) * 100
                            + progress.progress().unwrap_or(0))
                            as u64,
                        total: (progress.n_ops().unwrap_or(1) * 100) as u64,
                        percentage_only: true,
                    },
                ));
            }
            Some(UpdateStatus::Done) => return Ok(FlatpakUpdateResult::Done),
            Some(UpdateStatus::Failed) => {
                let message = progress
                    .error()
                    .map(|x| format!("{x}: {}", progress.error_message().unwrap_or("")))
                    .unwrap_or(
                        progress
                            .error_message()
                            .unwrap_or("Failed to update via Flatpak")
                            .to_string(),
                    );
                log::warn!("Flatpak portal failed to update: {message}");
                match progress.error() {
                    Some("org.freedesktop.DBus.Error.AccessDenied") => {
                        return Ok(FlatpakUpdateResult::AccessDenied);
                    }
                    Some("org.freedesktop.DBus.Error.NotSupported") => {
                        return Ok(FlatpakUpdateResult::NotSupported);
                    }
                    _ => bail!(message),
                }
            }
            Some(UpdateStatus::Empty) => bail!("No update found by Flatpak"),
        }
    }
    bail!("Progress stream ended unexpectedly")
}

#[cfg(target_os = "linux")]
async fn do_update_flatpak(frontend: FrontendSender) {
    let app_id = env::var("FLATPAK_ID").unwrap_or_default();
    let message = match _do_update_flatpak(&frontend).await {
        Ok(FlatpakUpdateResult::Done) => {
            frontend.send(MessageToFrontend::UpdateStatus(UpdateStatusView::Replacing));
            if let Err(e) = restart_launcher().await {
                log::error!("Failed to restart after updating: {e:#}");
                frontend.send(MessageToFrontend::UpdateStatus(UpdateStatusView::Error {
                    message: Arc::from(e.to_string()),
                    offline: false,
                }));
            }
            return;
        }
        Ok(FlatpakUpdateResult::AccessDenied) => MessageToFrontend::Notification {
            level: NotificationLevel::Warning,
            message: Arc::from(launcher_i18n::update::flatpak_update_rejected_auto()),
        },
        Ok(FlatpakUpdateResult::NotSupported) => MessageToFrontend::NotificationWithCommand {
            level: NotificationLevel::Warning,
            message: Arc::from(launcher_i18n::update::flatpak_update_cant_update()),
            command_suggestion: Arc::from(format!(
                "flatpak permission-set flatpak updates {app_id} yes && flatpak update {app_id}"
            )),
        },
        Err(e) => {
            log::error!("Failed to update via Flatpak: {e:#}");
            frontend.send(MessageToFrontend::UpdateStatus(UpdateStatusView::Error {
                message: Arc::from(e.to_string()),
                offline: false,
            }));
            return;
        }
    };
    frontend.send(MessageToFrontend::UpdateStatus(
        UpdateStatusView::NotApplicable,
    ));
    frontend.send(message);
}

#[cfg(test)]
mod tests {
    use super::is_newer;

    #[test]
    fn compares_release_tags() {
        assert!(is_newer("v1.2.0", "v1.1.9"));
        assert!(!is_newer("v1.1.0", "v1.2.0"));
        assert!(!is_newer("v1.2.0", "v1.2.0"));
        assert!(is_newer("v1.2.0", "v1.2.0-rc1"));
        assert!(is_newer("v0.0.1-dev2", "v0.0.1-dev1"));
        assert!(is_newer("v1.0.0", "3f2a9c1"));
    }
}
