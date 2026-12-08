use crate::auditor::AuditorHandle;
use crate::commander::{CommanderHandle, Handles};
use crate::control::ControlHandle;
use crate::downloader::DownloaderHandle;
use crate::filebrowser::FileBrowserHandle;
use crate::filemanager::FileManagerHandle;
use crate::link_health::LinkHealthHandle;
use crate::logstream::LogStreamHandle;
use crate::magic::MagicHandle;
use crate::nm_watcher::NMWatcherHandle;
use crate::police::PoliceHandle;
use crate::postman::PostmanHandle;
use crate::session::SessionHandle;
use crate::settings::SettingsHandle;
use crate::shutdown::ShutdownHandler;
use crate::tunnel::TunnelHandle;
use crate::updater::UpdaterHandle;
use crate::utils::net_guard::NetGuard;
use crate::utils::system::SystemInfo;
use tokio::sync::watch;
use tracing::info;

pub async fn run() {
    SystemInfo::new().await.print();

    let shutdown = ShutdownHandler::new();

    let configuration = MagicHandle::new(shutdown.signals());

    configuration.load(None).await;

    let session = SessionHandle::new(shutdown.signals(), configuration.clone());

    // Kill shared-password SSH logins on every boot (self-heals if the config
    // gets reset by an OS update or someone flips it back). A failure here must
    // not stop the daemon from starting.
    if let Err(err) = crate::utils::files::disable_ssh_password_auth().await {
        tracing::error!("Failed to disable SSH password auth: {err:#}");
    }

    let tunnel = TunnelHandle::new(shutdown.signals(), configuration.clone());

    let police = PoliceHandle::new(shutdown.signals());

    // The postman owns the sender, but is created after the downloader.
    let (link_delay_tx, link_delay) = watch::channel(None);

    let downloader = DownloaderHandle::new(
        shutdown.signals(),
        configuration.clone(),
        session.clone(),
        link_delay,
    );

    let updater = UpdaterHandle::new(
        shutdown.signals(),
        configuration.clone(),
        downloader.clone(),
        session.clone(),
    );

    let filemanager = FileManagerHandle::new(shutdown.signals(), configuration.clone());

    let logstream =
        LogStreamHandle::new(shutdown.signals(), configuration.clone(), session.clone());

    let filebrowser =
        FileBrowserHandle::new(shutdown.signals(), configuration.clone(), session.clone());

    // Shared by the writers that change networks (the commander, the settings
    // actor) and link health's recoveries, so neither runs during the other.
    let net_guard = NetGuard::new();

    // The actor queues its reports on the commander, so it starts after it.
    let (settings, settings_inbox) = SettingsHandle::new();

    let commander = CommanderHandle::new(
        shutdown.signals(),
        Handles {
            magic: configuration.clone(),
            tunnel: tunnel.clone(),
            updater: updater.clone(),
            downloader: downloader.clone(),
            filemanager: filemanager.clone(),
            logstream: logstream.clone(),
            filebrowser: filebrowser.clone(),
            net_guard: net_guard.clone(),
            settings: settings.clone(),
        },
    );

    // The auditor stages its results on the commander, so it must be created
    // after it. Audit on boot, once SSH hardening has been (re)applied above.
    let auditor = AuditorHandle::new(shutdown.signals(), commander.clone());
    auditor.run_audit().await;

    // Created before the postman, which needs the receiver; the NM watcher takes the sender.
    let (reconnected_tx, reconnected) = watch::channel(());

    let postman = PostmanHandle::new(
        shutdown.signals(),
        police.clone(),
        commander.clone(),
        configuration.clone(),
        session.clone(),
        link_delay_tx,
        downloader.downloading(),
        reconnected,
    );

    // Follows the postman's polls to revert an apply that lost the api.
    settings_inbox.spawn(
        shutdown.signals(),
        commander.clone(),
        net_guard.clone(),
        postman.last_poll(),
        configuration.clone(),
    );

    let link_health = LinkHealthHandle::new(shutdown.signals(), net_guard.clone(), police.clone());

    let _nm_watcher = NMWatcherHandle::new(
        shutdown.signals(),
        commander.clone(),
        settings.clone(),
        link_health.device_events(),
        reconnected_tx,
    );

    let _control = ControlHandle::new(
        shutdown.signals(),
        updater.clone(),
        downloader.clone(),
        tunnel.clone(),
        filemanager.clone(),
        police.clone(),
        postman.link_up(),
    );

    // this will ensure we have a token
    configuration.wait_while_not_registered().await;

    // wait for the sweet release of death
    shutdown.wait().await;

    info!("Agent is shutting down");
}
