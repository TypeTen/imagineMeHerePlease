//! A live location-simulation session with one device.
//!
//! iOS 17+ path: lockdown -> CoreDeviceProxy (CDTunnel) -> userspace TCP stack ->
//! RemoteServiceDiscovery -> DVT instruments -> LocationSimulation channel.
//!
//! iOS only keeps the simulated location while this connection is open, so
//! each session is an actor task that owns the tunnel, re-asserts the last
//! position periodically, and clears the simulation when it shuts down.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use idevice::core_device_proxy::CoreDeviceProxy;
use idevice::dvt::location_simulation::LocationSimulationClient;
use idevice::dvt::remote_server::RemoteServerClient;
use idevice::rsd::RsdHandshake;
use idevice::{IdeviceService, RsdService};
use tokio::sync::{mpsc, oneshot};

use crate::device::{self, DeviceInfo, Target};
use crate::geo::Coord;

/// Re-send the current position this often so the device never drops it.
const KEEPALIVE: Duration = Duration::from_secs(5);

enum Cmd {
    Set(Coord, oneshot::Sender<Result<()>>),
    Clear(oneshot::Sender<Result<()>>),
    Shutdown(oneshot::Sender<()>),
}

/// Cheap, cloneable handle to a running session.
#[derive(Clone)]
pub struct Session {
    tx: mpsc::Sender<Cmd>,
    pub target: Target,
    pub info: DeviceInfo,
}

#[derive(Debug, Clone, Default)]
pub struct Options {
    pub ddi_dir: Option<PathBuf>,
    /// Skip DDI checks (e.g. you know it's mounted).
    pub skip_ddi: bool,
}

impl Session {
    /// Connects to the device, mounts the DDI if needed and starts the actor.
    pub async fn open(target: Target, opts: &Options) -> Result<Self> {
        let provider = target.provider()?;
        let info = device::info(&*provider).await?;
        device::require_ios17(&info)?;
        if !opts.skip_ddi {
            crate::ddi::ensure_mounted(&*provider, opts.ddi_dir.as_deref()).await?;
        }

        let (tx, rx) = mpsc::channel(32);
        let (ready_tx, ready_rx) = oneshot::channel();
        let udid = target.udid.clone();
        // idevice's RSD futures aren't `Send`-friendly (higher-ranked lifetime
        // limitation), so each device gets its own lightweight single-threaded
        // runtime. This also isolates devices from each other.
        std::thread::Builder::new().name(format!("imhp-{udid}")).spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(rt) => rt,
                Err(e) => {
                    let _ = ready_tx.send(Err(e.into()));
                    return;
                }
            };
            if let Err(e) = rt.block_on(run(provider, rx, ready_tx)) {
                tracing::warn!("session for {udid} ended: {e:#}");
            }
        })?;
        ready_rx.await.map_err(|_| anyhow!("session task exited during startup"))??;
        Ok(Self { tx, target, info })
    }

    pub async fn set(&self, c: Coord) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.send(Cmd::Set(c, tx)).await?;
        rx.await.map_err(|_| anyhow!("device disconnected"))?
    }

    pub async fn clear(&self) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.send(Cmd::Clear(tx)).await?;
        rx.await.map_err(|_| anyhow!("device disconnected"))?
    }

    /// Clears the simulated location and closes the tunnel.
    pub async fn shutdown(&self) {
        let (tx, rx) = oneshot::channel();
        if self.tx.send(Cmd::Shutdown(tx)).await.is_ok() {
            let _ = tokio::time::timeout(Duration::from_secs(5), rx).await;
        }
    }

    pub fn is_alive(&self) -> bool {
        !self.tx.is_closed()
    }

    async fn send(&self, cmd: Cmd) -> Result<()> {
        self.tx.send(cmd).await.map_err(|_| anyhow!("device session is closed (disconnected?)"))
    }
}

async fn run(
    provider: Box<dyn idevice::provider::IdeviceProvider>,
    mut rx: mpsc::Receiver<Cmd>,
    ready: oneshot::Sender<Result<()>>,
) -> Result<()> {
    // Everything below borrows from the tunnel, so it all lives in this task.
    let setup = async {
        let proxy = CoreDeviceProxy::connect(&*provider)
            .await
            .context("starting CoreDeviceProxy tunnel (iOS 17.4+ required over Wi-Fi)")?;
        let rsd_port = proxy.tunnel_info().server_rsd_port;
        let mut adapter = proxy.create_software_tunnel()?.to_async_handle();
        let stream = adapter.connect(rsd_port).await.context("connecting to RSD")?;
        let mut handshake = RsdHandshake::new(stream).await.context("RSD handshake")?;
        let mut remote = RemoteServerClient::connect_rsd(&mut adapter, &mut handshake)
            .await
            .context("connecting to instruments (is the Developer Disk Image mounted?)")?;
        remote.read_message(0).await?;
        anyhow::Ok((adapter, remote))
    };
    let (_adapter, mut remote) = match setup.await {
        Ok(v) => v,
        Err(e) => {
            let _ = ready.send(Err(e));
            return Ok(());
        }
    };
    let mut loc = match LocationSimulationClient::new(&mut remote).await {
        Ok(l) => l,
        Err(e) => {
            let _ = ready.send(Err(anyhow::Error::from(e).context("opening LocationSimulation channel")));
            return Ok(());
        }
    };
    let _ = ready.send(Ok(()));

    let mut current: Option<Coord> = None;
    let mut keepalive = tokio::time::interval(KEEPALIVE);
    keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            cmd = rx.recv() => match cmd {
                Some(Cmd::Set(c, reply)) => {
                    let r = loc.set(c.lat, c.lon).await.map_err(anyhow::Error::from);
                    if r.is_ok() {
                        current = Some(c);
                        keepalive.reset();
                    }
                    let failed = r.is_err();
                    let _ = reply.send(r);
                    if failed { break; }
                }
                Some(Cmd::Clear(reply)) => {
                    current = None;
                    let r = loc.clear().await.map_err(anyhow::Error::from);
                    let failed = r.is_err();
                    let _ = reply.send(r);
                    if failed { break; }
                }
                Some(Cmd::Shutdown(done)) => {
                    let _ = loc.clear().await;
                    let _ = done.send(());
                    return Ok(());
                }
                None => {
                    let _ = loc.clear().await;
                    return Ok(());
                }
            },
            _ = keepalive.tick() => {
                if let Some(c) = current {
                    loc.set(c.lat, c.lon).await.context("keepalive failed")?;
                }
            }
        }
    }
    Err(anyhow!("device stopped responding"))
}
