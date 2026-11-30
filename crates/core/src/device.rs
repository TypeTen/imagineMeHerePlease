//! Device discovery and connection providers (USB and Wi-Fi).
//!
//! * **usbmuxd** (Apple's daemon on macOS, `usbmuxd`/`netmuxd` on Linux) lists
//!   both USB-attached devices *and* Wi-Fi-synced devices on the local network.
//!   This covers USB and Wi-Fi with the pairing records the OS already holds.
//! * **Direct TCP** (`--host` + `--pairing-file`) talks to a device's lockdownd
//!   over the network without usbmuxd, e.g. across subnets / VPN.

use std::net::IpAddr;
use std::path::Path;

use anyhow::{Context, Result, bail};
use idevice::IdeviceService;
use idevice::lockdown::LockdownClient;
use idevice::pairing_file::PairingFile;
use idevice::provider::{IdeviceProvider, TcpProvider};
use idevice::usbmuxd::{Connection, UsbmuxdAddr, UsbmuxdConnection, UsbmuxdDevice};

pub const LABEL: &str = "imhp";

/// How the user asked us to pick a device.
#[derive(Debug, Clone, Default)]
pub struct Selector {
    pub udid: Option<String>,
    pub host: Option<IpAddr>,
    pub pairing_file: Option<std::path::PathBuf>,
    /// Restrict usbmuxd discovery to one transport.
    pub transport: Option<Transport>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Transport {
    Usb,
    Wifi,
}

/// A device we can connect to.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Target {
    pub udid: String,
    pub transport: Transport,
    #[serde(skip)]
    source: Source,
}

#[derive(Debug, Clone)]
enum Source {
    Usbmuxd(UsbmuxdDevice),
    Tcp { addr: IpAddr, pairing_file: std::path::PathBuf },
}

impl Target {
    pub fn provider(&self) -> Result<Box<dyn IdeviceProvider>> {
        Ok(match &self.source {
            Source::Usbmuxd(dev) => Box::new(dev.to_provider(UsbmuxdAddr::from_env_var()?, LABEL)),
            Source::Tcp { addr, pairing_file } => Box::new(TcpProvider {
                addr: *addr,
                scope_id: None,
                pairing_file: read_pairing_file(pairing_file)?,
                label: LABEL.to_owned(),
            }),
        })
    }
}

fn read_pairing_file(path: &Path) -> Result<PairingFile> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::metadata(path)
            && meta.permissions().mode() & 0o077 != 0
        {
            tracing::warn!(
                "pairing file {} is readable by other users; it grants full device access - consider `chmod 600`",
                path.display()
            );
        }
    }
    PairingFile::read_from_file(path).with_context(|| format!("reading pairing file {}", path.display()))
}

fn transport_of(c: &Connection) -> Option<Transport> {
    match c {
        Connection::Usb => Some(Transport::Usb),
        Connection::Network(_) => Some(Transport::Wifi),
        Connection::Unknown(_) => None,
    }
}

/// Lists every device usbmuxd knows about, USB entries first.
pub async fn list() -> Result<Vec<Target>> {
    // Honour USBMUXD_SOCKET_ADDRESS (e.g. a host socket mounted into a container).
    let socket = UsbmuxdAddr::from_env_var()?.to_socket().await.context(
        "could not reach usbmuxd - on macOS it's built in; on Linux install/start `usbmuxd`; \
         on Windows install Apple Devices (or iTunes)",
    )?;
    let mut mux = UsbmuxdConnection::new(socket, 0);
    let mut targets: Vec<Target> = mux
        .get_devices()
        .await?
        .into_iter()
        .filter_map(|d| {
            Some(Target {
                udid: d.udid.clone(),
                transport: transport_of(&d.connection_type)?,
                source: Source::Usbmuxd(d),
            })
        })
        .collect();
    targets.sort_by_key(|t| (t.transport != Transport::Usb, t.udid.clone()));
    Ok(targets)
}

/// Resolves the selector to exactly one device, refusing to guess when more
/// than one physical device is attached.
pub async fn resolve(sel: &Selector) -> Result<Target> {
    if let Some(addr) = sel.host {
        let Some(pf) = &sel.pairing_file else {
            bail!("--host requires --pairing-file");
        };
        let pairing = read_pairing_file(pf)?;
        return Ok(Target {
            udid: sel.udid.clone().unwrap_or(pairing.udid.clone().unwrap_or_else(|| addr.to_string())),
            transport: Transport::Wifi,
            source: Source::Tcp { addr, pairing_file: pf.clone() },
        });
    }

    let all = list().await?;
    let candidates: Vec<Target> = all
        .into_iter()
        .filter(|t| sel.udid.as_deref().is_none_or(|u| t.udid.eq_ignore_ascii_case(u)))
        .filter(|t| sel.transport.is_none_or(|tr| t.transport == tr))
        .collect();

    // The same phone can appear twice (USB + Wi-Fi); `list` sorts USB first.
    let mut udids: Vec<&str> = candidates.iter().map(|t| t.udid.as_str()).collect();
    udids.dedup();
    match udids.len() {
        0 if sel.udid.is_some() => {
            bail!("device {} not found (run `imhp devices`)", sel.udid.as_deref().unwrap_or_default())
        }
        0 => bail!(
            "no iOS devices found. Plug one in via USB, or enable Wi-Fi sync and make sure it's on the same network"
        ),
        1 => Ok(candidates.into_iter().next().expect("non-empty")),
        _ => bail!("multiple devices connected ({}); pick one with --udid", udids.join(", ")),
    }
}

/// Basic facts read from lockdownd.
#[derive(Debug, Clone, serde::Serialize)]
pub struct DeviceInfo {
    pub name: Option<String>,
    pub product_type: Option<String>,
    pub ios_version: Option<String>,
}

impl DeviceInfo {
    pub fn ios_major(&self) -> Option<u32> {
        self.ios_version.as_deref()?.split('.').next()?.parse().ok()
    }
}

pub async fn info(provider: &dyn IdeviceProvider) -> Result<DeviceInfo> {
    let mut lockdown = LockdownClient::connect(provider).await.context("connecting to lockdownd")?;
    // Some keys need a TLS session; it's cheap and the pairing record is available.
    if let Ok(pf) = provider.get_pairing_file().await {
        let _ = lockdown.start_session(&pf).await;
    }
    let mut get = async |key: &str| -> Option<String> {
        lockdown.get_value(Some(key), None).await.ok()?.as_string().map(str::to_owned)
    };
    Ok(DeviceInfo {
        name: get("DeviceName").await,
        product_type: get("ProductType").await,
        ios_version: get("ProductVersion").await,
    })
}

pub async fn unique_chip_id(provider: &dyn IdeviceProvider) -> Result<u64> {
    let mut lockdown = LockdownClient::connect(provider).await?;
    let pf = provider.get_pairing_file().await?;
    lockdown.start_session(&pf).await?;
    lockdown
        .get_value(Some("UniqueChipID"), None)
        .await?
        .as_unsigned_integer()
        .context("UniqueChipID was not an integer")
}

#[derive(Debug, Clone, Copy)]
pub enum DevmodeAction {
    /// Returns whether Developer Mode is on.
    Status,
    /// Makes the Developer Mode switch appear in Settings → Privacy & Security.
    Reveal,
    /// Enables it directly (restarts the phone; only works without a passcode).
    Enable,
}

/// Developer Mode helpers via AMFI. Returns the status for `Status`, `true` otherwise.
pub async fn devmode(provider: &dyn IdeviceProvider, action: DevmodeAction) -> Result<bool> {
    let mut amfi = idevice::amfi::AmfiClient::connect(provider).await.context("connecting to AMFI")?;
    Ok(match action {
        DevmodeAction::Status => amfi.get_developer_mode_status().await?,
        DevmodeAction::Reveal => {
            amfi.reveal_developer_mode_option_in_ui().await?;
            true
        }
        DevmodeAction::Enable => {
            amfi.enable_developer_mode().await?;
            true
        }
    })
}

/// Bails with a helpful message unless the device runs iOS 17+.
pub fn require_ios17(info: &DeviceInfo) -> Result<()> {
    match info.ios_major() {
        Some(v) if v >= 17 => Ok(()),
        Some(_) => {
            bail!("device runs iOS {}; imhp supports iOS 17 and later only", info.ios_version.as_deref().unwrap_or("?"))
        }
        None => {
            tracing::warn!("could not determine iOS version; assuming 17+");
            Ok(())
        }
    }
}
