//! Replacing a running service with a newer version. A Flatpak update leaves
//! the old service running, so the service watches for updates itself and a
//! newer window asks an older service to step down. Either way the switch
//! waits for a moment when nothing would be interrupted or forgotten.
//!
//! Flatpak creates /app/.updated in the running version's /app once a newer
//! version is installed. The portal's update monitor isn't used: it checks
//! the network every 30 minutes, reacts late and skips metered connections.
//!
//! The successor starts with `--replace`, queues for the bus name and calls
//! `HandOver`; the old service then quits as it would for Quit, and the bus
//! passes the name straight to the queued successor, so it is never unowned.

use super::{Hub, MainEvent};
use crate::player::PlayerCore;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use zbus::zvariant::Value;

const FLATPAK_PORTAL: &str = "org.freedesktop.portal.Flatpak";
const FLATPAK_PATH: &str = "/org/freedesktop/portal/Flatpak";
const UPDATED_FILE: &str = "/app/.updated";
/// Flatpak is still finishing the update when the file appears.
const UPDATE_SETTLE: Duration = Duration::from_secs(5);
/// How long after a failed handover an installed update is tried again;
/// the file staying in place sends no new event.
const RETRY_AFTER: Duration = Duration::from_secs(600);
/// Starts the newest installed version, which an update leaves this
/// process without.
const SPAWN_LATEST_VERSION: u32 = 2;

/// How often a pending replacement checks whether the service is idle.
const IDLE_CHECK_INTERVAL: Duration = Duration::from_secs(30);
/// Idle checks in a row before replacing. One isn't enough: playback stops
/// briefly between one episode ending and the next loading.
const IDLE_CHECKS_NEEDED: u32 = 2;
/// How long a started successor has to ask for the handover.
const SUCCESSOR_TIMEOUT: Duration = Duration::from_secs(30);

/// Long jobs the busy check can't see otherwise, such as a gPodder sync or a
/// backup restore.
static WORK_RUNNING: AtomicUsize = AtomicUsize::new(0);

/// Held for the length of a job that a restart would cut short.
pub(crate) struct Work;

impl Work {
    pub(crate) fn start() -> Self {
        WORK_RUNNING.fetch_add(1, Ordering::SeqCst);
        Self
    }
}

impl Drop for Work {
    fn drop(&mut self) {
        WORK_RUNNING.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Default)]
pub(super) struct Handover {
    runtime: OnceLock<tokio::runtime::Handle>,
    core: OnceLock<Arc<PlayerCore>>,
    hub: OnceLock<Arc<Hub>>,
    main_tx: OnceLock<async_channel::Sender<MainEvent>>,
    /// A replacement is wanted and its wait has started.
    pending: AtomicBool,
    /// A successor was started and may ask for the handover.
    expecting_successor: AtomicBool,
}

impl Handover {
    pub(super) fn set_runtime(&self, runtime: tokio::runtime::Handle) {
        let _ = self.runtime.set(runtime);
    }

    pub(super) fn ready(&self, core: Arc<PlayerCore>, hub: Arc<Hub>, main_tx: async_channel::Sender<MainEvent>) {
        let _ = self.core.set(core);
        let _ = self.hub.set(hub);
        let _ = self.main_tx.set(main_tx);
    }

    /// Replaces this service once it is idle. Repeated requests share one
    /// wait.
    pub(super) fn request(self: &Arc<Self>, reason: &str) {
        if self.pending.swap(true, Ordering::SeqCst) {
            return;
        }
        tracing::info!("{reason}; replacing the service once it is idle");
        if let Some(runtime) = self.runtime.get() {
            runtime.spawn(self.clone().replace_when_idle());
        }
    }

    async fn replace_when_idle(self: Arc<Self>) {
        loop {
            self.wait_until_idle().await;
            self.expecting_successor.store(true, Ordering::SeqCst);
            if let Err(e) = start_successor().await {
                tracing::warn!("couldn't start the newer service: {e:#}");
            } else {
                tokio::time::sleep(SUCCESSOR_TIMEOUT).await;
                tracing::warn!("the newer service didn't take over; carrying on");
            }
            // Reached only when no handover happened.
            self.expecting_successor.store(false, Ordering::SeqCst);
            if !std::path::Path::new(UPDATED_FILE).exists() {
                break;
            }
            tokio::time::sleep(RETRY_AFTER).await;
        }
        self.pending.store(false, Ordering::SeqCst);
    }

    async fn wait_until_idle(&self) {
        let mut idle_checks = 0;
        while idle_checks < IDLE_CHECKS_NEEDED {
            tokio::time::sleep(IDLE_CHECK_INTERVAL).await;
            match self.busy_with().await {
                Some(reason) => {
                    if idle_checks > 0 {
                        tracing::info!("waiting to replace the service: {reason}");
                    }
                    idle_checks = 0;
                }
                None => idle_checks += 1,
            }
        }
    }

    /// What a restart now would interrupt or lose, if anything.
    async fn busy_with(&self) -> Option<&'static str> {
        let (Some(core), Some(hub)) = (self.core.get(), self.hub.get()) else {
            return Some("still starting");
        };
        let snapshot = core.player.snapshot();
        if snapshot.status == phodder_playback::Status::Playing || snapshot.loading {
            return Some(if snapshot.preview { "playing a preview" } else { "playing" });
        }
        if snapshot.sleep_deadline.is_some() || snapshot.sleep_at_episode_end {
            return Some("a sleep timer is set");
        }
        if crate::call_watch::waiting_to_resume() {
            return Some("waiting to resume after a call");
        }
        if crate::bluetooth_watch::waiting_to_resume() {
            return Some("waiting to resume when a Bluetooth device reconnects");
        }
        if crate::downloader::downloads_running() || crate::downloader::active_download_count() > 0 {
            return Some("downloading");
        }
        if crate::downloader::refresh_running() {
            return Some("refreshing feeds");
        }
        if WORK_RUNNING.load(Ordering::SeqCst) > 0 {
            return Some("syncing or restoring a backup");
        }
        if !hub.held_errors.lock().await.is_empty() {
            return Some("holding errors for the next window");
        }
        None
    }

    /// Called by a successor that queued for the bus name. Quits so the name
    /// passes to it, unless this service didn't start one.
    pub(super) async fn hand_over(&self) -> bool {
        if !self.expecting_successor.swap(false, Ordering::SeqCst) {
            tracing::info!("refusing a handover this service didn't ask for");
            return false;
        }
        tracing::info!("handing over to the newer service");
        if let Some(main_tx) = self.main_tx.get() {
            let _ = main_tx.send(MainEvent::Quit).await;
        }
        true
    }
}

/// Under Flatpak only the portal can start the newer version; a child of
/// this process would also die with its sandbox.
async fn start_successor() -> anyhow::Result<()> {
    if !crate::background_portal::is_flatpak() {
        super::spawn_self(&["--service", "--replace"])?;
        return Ok(());
    }
    let connection = zbus::Connection::session().await?;
    let arg = |s: &str| {
        let mut bytes = s.as_bytes().to_vec();
        bytes.push(0);
        bytes
    };
    let argv = vec![arg("phodder"), arg("--service"), arg("--replace")];
    let fds: HashMap<u32, zbus::zvariant::Fd<'_>> = HashMap::new();
    let envs: HashMap<&str, &str> = HashMap::new();
    let options: HashMap<&str, Value<'_>> = HashMap::new();
    connection
        .call_method(Some(FLATPAK_PORTAL), FLATPAK_PATH, Some(FLATPAK_PORTAL), "Spawn", &(arg("/"), argv, fds, envs, SPAWN_LATEST_VERSION, options))
        .await?;
    Ok(())
}

/// Asks for a replacement once Flatpak installs a newer version. Runs on the
/// GLib main thread, which must keep the returned monitor alive.
pub(super) fn watch_for_update(handover: Arc<Handover>) -> Option<gtk4::gio::FileMonitor> {
    use gtk4::gio::prelude::*;
    if !crate::background_portal::is_flatpak() {
        return None;
    }
    let file = gtk4::gio::File::for_path(UPDATED_FILE);
    let monitor = match file.monitor_file(gtk4::gio::FileMonitorFlags::NONE, gtk4::gio::Cancellable::NONE) {
        Ok(monitor) => monitor,
        Err(e) => {
            tracing::info!("not watching for updates: {e}");
            return None;
        }
    };
    let noticed = Arc::new(AtomicBool::new(false));
    let check = {
        let handover = handover.clone();
        move || {
            if !std::path::Path::new(UPDATED_FILE).exists() || noticed.swap(true, Ordering::SeqCst) {
                return;
            }
            let handover = handover.clone();
            gtk4::glib::timeout_add_local_once(UPDATE_SETTLE, move || {
                if std::path::Path::new(UPDATED_FILE).exists() {
                    handover.request("a newer version is installed");
                }
            });
        }
    };
    let on_event = check.clone();
    monitor.connect_changed(move |_, _, _, _| on_event());
    // After the watch starts, so an update landing in between isn't missed.
    check();
    Some(monitor)
}

/// For a service started with `--replace`: waits in the queue for the bus
/// name while the running service hands it over. False if it wouldn't, or
/// didn't in time.
pub(super) async fn take_over(connection: &zbus::Connection) -> anyhow::Result<bool> {
    use futures_util::StreamExt;
    let dbus = zbus::fdo::DBusProxy::new(connection).await?;
    // Subscribed before asking, so the name arriving at once isn't missed.
    let mut acquired = dbus.receive_name_acquired().await?;
    let reply = connection.call_method(Some(super::BUS_NAME), super::OBJECT_PATH, Some(super::CALLS_INTERFACE), "HandOver", &()).await;
    let agreed = match reply {
        Ok(reply) => reply.body().deserialize::<bool>().unwrap_or(false),
        Err(e) => {
            tracing::warn!("the running service wouldn't hand over: {e}");
            false
        }
    };
    if !agreed {
        return Ok(false);
    }
    let wait = async {
        while let Some(signal) = acquired.next().await {
            if signal.args().is_ok_and(|args| args.name() == super::BUS_NAME) {
                return true;
            }
        }
        false
    };
    Ok(tokio::time::timeout(SUCCESSOR_TIMEOUT, wait).await.unwrap_or(false))
}
