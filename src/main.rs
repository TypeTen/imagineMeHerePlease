//! imhp - Imagine Me Here Please.
//! Spoof GPS on iOS 17+ devices over USB or Wi-Fi for testing location-aware apps.

#![forbid(unsafe_code)]

mod ddi;
mod device;
mod geo;
mod library;
mod potter;
mod route;
mod server;
mod session;

use std::net::IpAddr;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};

use crate::geo::Coord;
use crate::library::{Library, SavedRoute};
use crate::session::Session;

#[derive(Parser)]
#[command(name = "imhp", version, about = "Spoof GPS on iOS 17+ devices over USB or Wi-Fi")]
struct Cli {
    #[command(flatten)]
    target: TargetArgs,

    /// Developer Disk Image directory (defaults: Xcode's copy, then `imhp ddi fetch` cache).
    #[arg(long, global = true, env = "IMHP_DDI", value_name = "DIR")]
    ddi: Option<PathBuf>,

    /// Library file of saved presets and routes (default: platform config dir/imhp/library.toml).
    #[arg(long, global = true, env = "IMHP_LIBRARY", value_name = "FILE", alias = "presets")]
    library: Option<PathBuf>,

    /// More logging (-v, -vv).
    #[arg(short, long, global = true, action = clap::ArgAction::Count)]
    verbose: u8,

    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Args)]
struct TargetArgs {
    /// Device UDID (required when more than one device is connected).
    #[arg(short, long, global = true, env = "IMHP_UDID")]
    udid: Option<String>,

    /// Only consider devices on this transport.
    #[arg(long, global = true, value_enum)]
    via: Option<device::Transport>,

    /// Connect directly to a device's IP over Wi-Fi, bypassing usbmuxd.
    #[arg(long, global = true, requires = "pairing_file")]
    host: Option<IpAddr>,

    /// Pairing record for --host (e.g. /var/db/lockdown/<UDID>.plist).
    #[arg(long, global = true, value_name = "FILE")]
    pairing_file: Option<PathBuf>,
}

#[derive(Subcommand)]
enum Cmd {
    /// List connected devices (USB and Wi-Fi).
    Devices,

    /// Set a location and hold it until Ctrl-C.
    ///
    /// Accepts `LAT LON`, `LAT,LON`, or a preset name.
    #[command(allow_negative_numbers = true)]
    Set {
        #[arg(required = true, num_args = 1..=2, value_name = "LAT LON | PRESET")]
        location: Vec<String>,
    },

    /// Stop spoofing and return the device to real GPS.
    Clear,

    /// Play a GPX file or saved route at a constant speed.
    Route {
        /// Path to a .gpx file, or the name of a saved route.
        #[arg(value_name = "FILE | NAME")]
        source: String,
        /// Speed in metres per second (1.4 ≈ walking, 5 ≈ cycling, 13 ≈ city driving).
        #[arg(short, long, default_value_t = 1.4)]
        speed: f64,
        /// Keep going: start the route again each time it finishes.
        #[arg(long = "repeat", alias = "loop")]
        repeat: bool,
        /// Seconds between position updates (0.1–60; 1 matches real iPhone GPS).
        #[arg(long, default_value_t = route::DEFAULT_INTERVAL_S)]
        interval: f64,
    },

    /// Wander aimlessly from a starting point until Ctrl-C ("potter about").
    ///
    /// Moves at a constant speed, picking a random turn of up to ±MAX_TURN
    /// degrees every TURN_EVERY seconds and easing into it.
    #[command(allow_negative_numbers = true)]
    Potter {
        #[arg(required = true, num_args = 1..=2, value_name = "LAT LON | PRESET")]
        location: Vec<String>,
        /// Speed in metres per second (1.4 ≈ walking).
        #[arg(short, long, default_value_t = 1.4)]
        speed: f64,
        /// Seconds between direction changes.
        #[arg(long, default_value_t = potter::DEFAULT_TURN_EVERY_S)]
        turn_every: f64,
        /// Largest direction change, in degrees either way.
        #[arg(long, default_value_t = potter::DEFAULT_MAX_TURN_DEG)]
        max_turn: f64,
        /// Seconds between position updates (0.1–60; 1 matches real iPhone GPS).
        #[arg(long, default_value_t = route::DEFAULT_INTERVAL_S)]
        interval: f64,
    },

    /// Run the local map UI (pin dropping, route planner, playback).
    Serve {
        /// Port on 127.0.0.1 (0 = pick a free one).
        #[arg(short, long, default_value_t = 0)]
        port: u16,
        /// Don't open a browser automatically.
        #[arg(long)]
        no_open: bool,
    },

    /// Manage saved locations.
    Preset {
        #[command(subcommand)]
        cmd: PresetCmd,
    },

    /// Manage saved routes.
    Routes {
        #[command(subcommand)]
        cmd: RoutesCmd,
    },

    /// Developer Disk Image helpers.
    Ddi {
        #[command(subcommand)]
        cmd: DdiCmd,
    },

    /// Developer Mode helpers (required for spoofing; no Xcode needed).
    Devmode {
        #[command(subcommand)]
        cmd: DevmodeCmd,
    },
}

#[derive(Subcommand)]
enum DevmodeCmd {
    /// Show whether Developer Mode is enabled.
    Status,
    /// Make the Developer Mode switch appear in Settings → Privacy & Security.
    Reveal,
    /// Enable Developer Mode directly. The phone restarts; confirm after unlocking.
    /// Only works on phones without a passcode - otherwise use `reveal` and the Settings switch.
    Enable,
}

#[derive(Subcommand)]
enum PresetCmd {
    /// List presets.
    List,
    /// Add or overwrite a preset.
    #[command(allow_negative_numbers = true)]
    Add {
        name: String,
        #[arg(required = true, num_args = 1..=2, value_name = "LAT LON")]
        location: Vec<String>,
    },
    /// Remove a preset.
    Remove { name: String },
    /// Print the library file path.
    Path,
}

#[derive(Subcommand)]
enum RoutesCmd {
    /// List saved routes.
    List,
    /// Save a GPX file as a named route.
    Import { file: PathBuf, name: String },
    /// Write a saved route out as GPX (stdout if no file given).
    Export {
        name: String,
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    /// Remove a saved route.
    Remove { name: String },
}

#[derive(Subcommand)]
enum DdiCmd {
    /// Download the pinned, SHA-256-verified personalised DDI into the cache.
    Fetch,
    /// Show whether the DDI is mounted on the device.
    Status,
    /// Mount the DDI on the device now.
    Mount,
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    init_logging(cli.verbose);
    if let Err(e) = run(cli).await {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

fn init_logging(verbose: u8) {
    let default = match verbose {
        0 => "warn",
        1 => "imhp=debug,info",
        _ => "debug",
    };
    let filter = tracing_subscriber::EnvFilter::try_from_env("IMHP_LOG").unwrap_or_else(|_| default.into());
    tracing_subscriber::fmt().with_env_filter(filter).with_writer(std::io::stderr).with_target(false).init();
}

fn parse_location(args: &[String], lib: &Library) -> Result<Coord> {
    match args {
        [a, b] => Coord::new(a.parse().context("bad latitude")?, b.parse().context("bad longitude")?),
        [one] => match lib.preset(one) {
            Some(c) => Ok(c),
            None => one.parse().with_context(|| format!("{one:?} is neither a preset nor \"LAT,LON\"")),
        },
        _ => bail!("expected LAT LON, LAT,LON or a preset name"),
    }
}

/// A route source is an existing file path, otherwise a saved route name.
fn resolve_route(source: &str, lib: &Library) -> Result<Vec<Coord>> {
    let path = std::path::Path::new(source);
    if path.is_file() {
        return route::load_gpx(path);
    }
    match lib.routes.get(source) {
        Some(r) => Ok(r.path()),
        None => bail!("{source:?} is neither a GPX file nor a saved route (see `imhp routes list`)"),
    }
}

async fn run(cli: Cli) -> Result<()> {
    let selector = device::Selector {
        udid: cli.target.udid,
        host: cli.target.host,
        pairing_file: cli.target.pairing_file,
        transport: cli.target.via,
    };
    let library_path = match cli.library {
        Some(p) => p,
        None => library::default_path()?,
    };
    let opts = session::Options { ddi_dir: cli.ddi.clone(), skip_ddi: false };

    match cli.cmd {
        Cmd::Devices => {
            let targets =
                if selector.host.is_some() { vec![device::resolve(&selector).await?] } else { device::list().await? };
            if targets.is_empty() {
                println!("No devices found.");
            }
            for t in targets {
                let info = match t.provider() {
                    Ok(p) => device::info(&*p).await.ok(),
                    Err(_) => None,
                };
                let (name, ver, model) = info
                    .map(|i| {
                        (
                            i.name.unwrap_or_default(),
                            i.ios_version.unwrap_or_default(),
                            i.product_type.unwrap_or_default(),
                        )
                    })
                    .unwrap_or_default();
                let via = match t.transport {
                    device::Transport::Usb => "usb ",
                    device::Transport::Wifi => "wifi",
                };
                println!("{}  {via}  iOS {:<7} {model:<12} {name}", t.udid, ver);
            }
        }

        Cmd::Set { location } => {
            let coord = parse_location(&location, &Library::load(&library_path)?)?;
            let s = open(&selector, &opts).await?;
            s.set(coord).await?;
            println!("📍 {} is now at {coord}. Press Ctrl-C to stop.", label(&s));
            tokio::signal::ctrl_c().await?;
            s.shutdown().await;
            println!("\nCleared - back to real GPS.");
        }

        Cmd::Clear => {
            let s = open(&selector, &opts).await?;
            s.clear().await?;
            s.shutdown().await;
            println!("Cleared - {} is back on real GPS.", label(&s));
        }

        Cmd::Route { source, speed, repeat, interval } => {
            let tick = route::update_interval(interval)?;
            let points = resolve_route(&source, &Library::load(&library_path)?)?;
            let mut player = route::RoutePlayer::new(points, speed, tick)?;
            let metres = player.total_distance_m();
            let s = open(&selector, &opts).await?;
            println!(
                "▶ Playing {:.2} km at {speed} m/s (~{:.0} min) on {}. Ctrl-C to stop.",
                metres / 1000.0,
                metres / speed / 60.0,
                label(&s)
            );

            let play = async {
                let mut ticker = tokio::time::interval(tick);
                loop {
                    for c in player.by_ref() {
                        ticker.tick().await;
                        s.set(c).await?;
                    }
                    if !repeat {
                        break;
                    }
                    player.reset();
                }
                anyhow::Ok(())
            };
            tokio::select! {
                r = play => {
                    r?;
                    println!("Route finished; holding final position. Ctrl-C to stop.");
                    tokio::signal::ctrl_c().await?;
                }
                _ = tokio::signal::ctrl_c() => {}
            }
            s.shutdown().await;
            println!("\nCleared - back to real GPS.");
        }

        Cmd::Potter { location, speed, turn_every, max_turn, interval } => {
            let tick = route::update_interval(interval)?;
            let start = parse_location(&location, &Library::load(&library_path)?)?;
            let mut walker = potter::Potter::new_random(start, speed, turn_every, max_turn)?;
            let s = open(&selector, &opts).await?;
            s.set(start).await?;
            println!(
                "🚶 Pottering about from {start} at {speed} m/s (turning up to ±{max_turn}° every {turn_every} s) on {}. Ctrl-C to stop.",
                label(&s)
            );
            let wander = async {
                let mut ticker = tokio::time::interval(tick);
                ticker.tick().await;
                loop {
                    ticker.tick().await;
                    s.set(walker.step(tick.as_secs_f64())).await?;
                }
                #[allow(unreachable_code)]
                anyhow::Ok(())
            };
            tokio::select! {
                r = wander => r?,
                _ = tokio::signal::ctrl_c() => {}
            }
            s.shutdown().await;
            println!("\nCleared - back to real GPS.");
        }

        Cmd::Serve { port, no_open } => {
            server::serve(port, !no_open, selector, opts, library_path).await?;
        }

        Cmd::Preset { cmd } => {
            let mut lib = Library::load(&library_path)?;
            match cmd {
                PresetCmd::List => {
                    if lib.presets.is_empty() {
                        println!("No presets yet. Add one: imhp preset add home 51.5074 -0.1278");
                    }
                    for (name, c) in &lib.presets {
                        println!("{name:<20} {c}");
                    }
                }
                PresetCmd::Add { name, location } => {
                    let c = parse_location(&location, &Library::default())?;
                    lib.add_preset(&name, c)?;
                    lib.save(&library_path)?;
                    println!("Saved {name} = {c}");
                }
                PresetCmd::Remove { name } => {
                    if !lib.remove_preset(&name) {
                        bail!("no preset named {name:?}");
                    }
                    lib.save(&library_path)?;
                    println!("Removed {name}");
                }
                PresetCmd::Path => println!("{}", library_path.display()),
            }
        }

        Cmd::Routes { cmd } => {
            let mut lib = Library::load(&library_path)?;
            match cmd {
                RoutesCmd::List => {
                    if lib.routes.is_empty() {
                        println!("No saved routes. Plan one in `imhp serve`, or `imhp routes import trip.gpx trip`.");
                    }
                    for (name, r) in &lib.routes {
                        let p = r.path();
                        let km = p.windows(2).map(|w| w[0].distance_m(&w[1])).sum::<f64>() / 1000.0;
                        let kind = if r.closed { "loop" } else { "open" };
                        println!("{name:<20} {:>5} pts  {km:>8.2} km  {kind}", r.points.len());
                    }
                }
                RoutesCmd::Import { file, name } => {
                    let points = route::load_gpx(&file)?;
                    let n = points.len();
                    lib.add_route(&name, SavedRoute::new(points, false)?)?;
                    lib.save(&library_path)?;
                    println!("Saved route {name} ({n} points)");
                }
                RoutesCmd::Export { name, output } => {
                    let r = lib.routes.get(&name).with_context(|| format!("no route named {name:?}"))?;
                    let gpx = route::to_gpx(&name, &r.path())?;
                    match output {
                        Some(path) => {
                            std::fs::write(&path, gpx)?;
                            println!("Wrote {}", path.display());
                        }
                        None => {
                            use std::io::Write;
                            std::io::stdout().write_all(&gpx)?;
                        }
                    }
                }
                RoutesCmd::Remove { name } => {
                    if !lib.remove_route(&name) {
                        bail!("no route named {name:?}");
                    }
                    lib.save(&library_path)?;
                    println!("Removed {name}");
                }
            }
        }

        Cmd::Ddi { cmd } => match cmd {
            DdiCmd::Fetch => {
                let dir = ddi::fetch().await?;
                println!("DDI ready at {}", dir.display());
            }
            DdiCmd::Status => {
                let t = device::resolve(&selector).await?;
                let mounted = ddi::is_mounted(&*t.provider()?).await?;
                println!("{}: Developer Disk Image {}", t.udid, if mounted { "mounted" } else { "NOT mounted" });
            }
            DdiCmd::Mount => {
                let t = device::resolve(&selector).await?;
                ddi::ensure_mounted(&*t.provider()?, cli.ddi.as_deref()).await?;
                println!("{}: Developer Disk Image mounted", t.udid);
            }
        },

        Cmd::Devmode { cmd } => {
            use idevice::IdeviceService;
            let t = device::resolve(&selector).await?;
            let provider = t.provider()?;
            let mut amfi = idevice::amfi::AmfiClient::connect(&*provider).await.context("connecting to AMFI")?;
            match cmd {
                DevmodeCmd::Status => {
                    let on = amfi.get_developer_mode_status().await?;
                    println!("{}: Developer Mode {}", t.udid, if on { "ON" } else { "off" });
                }
                DevmodeCmd::Reveal => {
                    amfi.reveal_developer_mode_option_in_ui().await?;
                    println!(
                        "Done. On the phone: Settings → Privacy & Security → Developer Mode → On.\n\
                         The phone restarts; after unlocking, tap Turn On to confirm."
                    );
                }
                DevmodeCmd::Enable => {
                    amfi.enable_developer_mode().await.context(
                        "enabling Developer Mode (phones with a passcode must use `imhp devmode reveal` + Settings)",
                    )?;
                    println!("Developer Mode enabled - the phone will restart. Confirm the prompt after unlocking.");
                }
            }
        }
    }
    Ok(())
}

async fn open(selector: &device::Selector, opts: &session::Options) -> Result<Session> {
    let target = device::resolve(selector).await?;
    Session::open(target, opts).await
}

fn label(s: &Session) -> String {
    s.info.name.clone().unwrap_or_else(|| s.target.udid.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_location_forms() {
        let mut lib = Library::default();
        lib.add_preset("home", Coord::new(1.0, 2.0).unwrap()).unwrap();
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(parse_location(&s(&["home"]), &lib).unwrap(), Coord::new(1.0, 2.0).unwrap());
        assert_eq!(parse_location(&s(&["3", "-4"]), &lib).unwrap(), Coord::new(3.0, -4.0).unwrap());
        assert_eq!(parse_location(&s(&["3,-4"]), &lib).unwrap(), Coord::new(3.0, -4.0).unwrap());
        assert!(parse_location(&s(&["nowhere"]), &lib).is_err());
    }

    #[test]
    fn resolve_route_prefers_saved_name_when_no_file() {
        let mut lib = Library::default();
        let pts = vec![Coord::new(0.0, 0.0).unwrap(), Coord::new(0.0, 1.0).unwrap()];
        lib.add_route("loop", SavedRoute::new(pts, true).unwrap()).unwrap();
        assert_eq!(resolve_route("loop", &lib).unwrap().len(), 3);
        assert!(resolve_route("missing", &lib).is_err());
    }

    #[test]
    fn cli_is_well_formed() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
    }
}
