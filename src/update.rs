//! Self-update through Velopack. The installed app checks the public releases repository
//! on GitHub (at startup, then every few hours), downloads a newer release in the background,
//! and offers "Restart now" in Settings › About. Velopack's `Update.exe` swaps the files once
//! this process has exited and starts the new version.
//!
//! Builds that weren't installed by `Setup.exe` (`cargo run`, a copied exe) can't update;
//! Settings says so.

use std::time::Duration;

use gpui_kit::*;
use velopack::sources::GithubSource;
use velopack::{UpdateCheck, UpdateInfo, UpdateManager, VelopackApp};

/// Where releases are published (`release.ps1` uploads here).
const RELEASES_REPO: &str = "https://github.com/thatveejaydev/folio";
/// First check after startup (lets the app settle first), then the interval.
const FIRST_CHECK: Duration = Duration::from_secs(15);
const CHECK_EVERY: Duration = Duration::from_secs(6 * 60 * 60);

/// This build's version (from Cargo.toml; `release.ps1` packs with the same number).
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Runs Velopack's install/update/uninstall hooks. Must be the first thing in `main`: on
/// those launches it does its work and exits the process.
pub fn run_hooks() {
    // A downloaded update is applied from Settings (or the next "Restart now"), never by a
    // plain launch: that launch may be a second process forwarding to a running Folio.
    VelopackApp::build()
        .set_auto_apply_on_startup(false)
        // Folders must not keep opening a Folio that's gone.
        .on_before_uninstall_fast_callback(|_| {
            crate::tray::remove_default_file_manager();
            let _ = crate::tray::set_autostart(false);
        })
        .run();
}

#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    /// Not installed with Setup.exe (a dev or copied build).
    NotInstalled,
    Idle,
    Checking,
    UpToDate,
    Downloading { version: String, percent: i16 },
    /// Downloaded; applied on "Restart now".
    Ready { version: String },
    Failed(String),
}

/// Update state shared by every window.
pub struct Updater {
    manager: Option<UpdateManager>,
    pub status: Status,
    ready: Option<UpdateInfo>,
    /// A check or download is running on a worker thread.
    busy: bool,
}

impl Global for Updater {}

enum Event {
    Status(Status),
    Ready(Box<UpdateInfo>),
}

/// Sets up the updater; `auto` (the primary instance) also checks periodically.
pub fn init(auto: bool, cx: &mut App) {
    let source = GithubSource::new(RELEASES_REPO, None, false);
    let manager = UpdateManager::new(source, None, None).ok();
    let status = match &manager {
        None => Status::NotInstalled,
        // Downloaded earlier but not applied yet.
        Some(m) => match m.get_update_pending_restart() {
            Some(asset) => Status::Ready { version: asset.Version.clone() },
            None => Status::Idle,
        },
    };
    let ready = manager
        .as_ref()
        .and_then(|m| m.get_update_pending_restart())
        .map(|asset| UpdateInfo { TargetFullRelease: asset, ..Default::default() });
    let installed = manager.is_some();
    cx.set_global(Updater { manager, status, ready, busy: false });
    if auto && installed {
        cx.spawn(async move |cx| {
            let mut wait = FIRST_CHECK;
            loop {
                cx.background_executor().timer(wait).await;
                wait = CHECK_EVERY;
                cx.update(check);
            }
        })
        .detach();
    }
}

/// Checks for a newer release and downloads it. Does nothing while a check or download is
/// running or an update is already waiting for a restart.
pub fn check(cx: &mut App) {
    let Some(u) = cx.try_global::<Updater>() else { return };
    let Some(manager) = u.manager.clone() else { return };
    if u.busy || u.ready.is_some() {
        return;
    }
    cx.global_mut::<Updater>().busy = true;
    set_status(Status::Checking, cx);
    let (tx, rx) = async_channel::unbounded::<Event>();
    std::thread::Builder::new()
        .name("folio-update".into())
        .spawn(move || work(manager, tx))
        .expect("spawn update thread");
    cx.spawn(async move |cx| {
        while let Ok(event) = rx.recv().await {
            cx.update(|cx| match event {
                Event::Status(s) => set_status(s, cx),
                Event::Ready(info) => {
                    let version = info.TargetFullRelease.Version.clone();
                    cx.global_mut::<Updater>().ready = Some(*info);
                    set_status(Status::Ready { version }, cx);
                }
            });
        }
        cx.update(|cx| cx.global_mut::<Updater>().busy = false);
    })
    .detach();
}

/// Worker thread: check, then download with progress.
fn work(manager: UpdateManager, tx: async_channel::Sender<Event>) {
    let send = |s: Status| {
        let _ = tx.send_blocking(Event::Status(s));
    };
    let info = match manager.check_for_updates() {
        Ok(UpdateCheck::UpdateAvailable(info)) => info,
        Ok(_) => return send(Status::UpToDate),
        Err(e) => return send(Status::Failed(format!("Couldn't check for updates ({e})"))),
    };
    let version = info.TargetFullRelease.Version.clone();
    send(Status::Downloading { version: version.clone(), percent: 0 });
    let (ptx, prx) = std::sync::mpsc::channel::<i16>();
    let progress_tx = tx.clone();
    let progress_version = version.clone();
    let relay = std::thread::spawn(move || {
        let mut last = -1;
        while let Ok(percent) = prx.recv() {
            if percent != last {
                last = percent;
                let s = Status::Downloading { version: progress_version.clone(), percent };
                let _ = progress_tx.send_blocking(Event::Status(s));
            }
        }
    });
    let result = manager.download_updates(&info, Some(ptx));
    let _ = relay.join();
    match result {
        Ok(()) => {
            let _ = tx.send_blocking(Event::Ready(info));
        }
        Err(e) => send(Status::Failed(format!("Couldn't download Folio {version} ({e})"))),
    }
}

fn set_status(status: Status, cx: &mut App) {
    cx.global_mut::<Updater>().status = status;
    cx.refresh_windows();
}

/// Why "Restart now" can't go ahead, if it can't. An Explorer asking about itself while it
/// is being updated (rendering) passes its own ID and count: reading it would panic.
pub fn restart_blocker(cx: &App, own: Option<(EntityId, usize)>) -> Option<String> {
    let others: usize = crate::explorer_windows(cx)
        .iter()
        .filter(|(_, e)| own.is_none_or(|(id, _)| e.entity_id() != id))
        .map(|(_, e)| e.read(cx).running_ops())
        .sum();
    let running = others + own.map_or(0, |(_, n)| n);
    (running > 0).then(|| {
        format!(
            "{running} file operation{} still running. Restart once {} finished.",
            if running == 1 { " is" } else { "s are" },
            if running == 1 { "it has" } else { "they have" }
        )
    })
}

/// Saves every window's session and placement, then exits so `Update.exe` can install the
/// downloaded release and start it. Refused while file operations are running.
pub fn restart_to_update(cx: &mut App) {
    // Settings shows the reason and disables the button.
    if restart_blocker(cx, None).is_some() {
        return;
    }
    let Some(u) = cx.try_global::<Updater>() else { return };
    let (Some(manager), Some(info)) = (u.manager.clone(), u.ready.clone()) else { return };
    // Oldest first, so the most recent window's tabs are the session that comes back.
    for (handle, entity) in crate::explorer_windows(cx) {
        let _ = handle.update(cx, |_, window, cx| entity.update(cx, |e, cx| e.prepare_for_exit(window, cx)));
    }
    crate::tray::remove_icon();
    // Exits the process on success.
    if let Err(e) = manager.apply_updates_and_restart(&info) {
        set_status(Status::Failed(format!("Couldn't start the update ({e})")), cx);
    }
}
