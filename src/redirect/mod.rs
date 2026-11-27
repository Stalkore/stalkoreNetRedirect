//! Windows WinDivert redirection and the external X-Kore relay.

mod divert;
mod owner;
mod ports;
mod relay;

pub use owner::owner as connection_owner;

use std::env;
use std::fs;
use std::io;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::bridge::Bridge;
use divert::Divert;

/// Run the standalone redirector without process supervision or screen capture.
pub fn run() -> io::Result<()> {
    run_with_silence_handler(|_, _| {})
}

/// Run the redirector with the host's incident policy for a silent map stream.
/// The callback receives the client and target TCP ports; it runs after timeout.
pub fn run_with_silence_handler(on_silence: fn(u16, u16)) -> io::Result<()> {
    let arguments = Arguments::parse()?;
    let config = fs::read_to_string(&arguments.config)?;
    let ports = ports::parse(&config)?;
    let mut settings = relay_settings(&config, arguments.transport_only);
    settings.passthrough = arguments.passthrough;
    settings.on_silence = on_silence;
    if arguments.check_config {
        println!(
            "Routing valid: direct_kore={} native_movement={} passthrough={}",
            settings.direct_kore, settings.native_movement, settings.passthrough
        );
        for port in ports {
            println!(
                "{}: target={} proxy={} alternate={}",
                port.role.label(),
                port.target,
                port.proxy,
                port.alternate
            );
        }
        return Ok(());
    }
    let direct_kore = enabled(&config, "kore_direct");
    let executable = env::current_exe()?;
    let directory = executable.parent().unwrap_or_else(|| Path::new("."));

    let mut bridge = Bridge {
        name: arguments.name,
        status,
        ..Bridge::new(kore_address(&config))
    };
    if arguments.wait_kore {
        if direct_kore {
            bridge.name = None;
        }
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(bridge.wait_ready(Duration::from_secs(60)))?;
        println!("OpenKore endpoint {} is reachable.", bridge.kore);
        return Ok(());
    }
    if arguments.transport_only {
        eprintln!("Transport-only mode: native movement disabled");
    }
    if arguments.passthrough {
        eprintln!("Passthrough mode: OpenKore forwarding disabled");
    }
    let folders = relay::Folders {
        records: directory.join("clients"),
        settings: arguments
            .config
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("koreBridge"),
    };
    relay::start_listeners(&ports, bridge, settings, folders)?;

    let divert = Divert::open(directory, &ports)?;
    eprintln!("WinDivert is active; Ragexe memory remains untouched");
    divert.run(&ports)
}

fn relay_settings(config: &str, transport_only: bool) -> relay::Settings {
    relay::Settings {
        direct_kore: enabled(config, "kore_direct"),
        trace: enabled(config, "trace_map"),
        diagnostics: enabled(config, "transport_diagnostics"),
        passthrough: false,
        native_movement: !transport_only && enabled(config, "native_movement"),
        on_silence: |_, _| {},
        drain: Duration::from_secs(seconds(config, "drain_seconds", 1..=30, 5)),
        silence: match seconds(config, "client_silence_seconds", 0..=600, 60) {
            0 => None,
            seconds => Some(Duration::from_secs(seconds.max(15))),
        },
    }
}

fn status(message: &str) {
    eprintln!("{message}");
}

struct Arguments {
    config: PathBuf,
    name: Option<String>,
    /// Exit once OpenKore listens instead of proxying; the launcher runs this
    /// before the game.
    wait_kore: bool,
    transport_only: bool,
    check_config: bool,
    passthrough: bool,
}

impl Arguments {
    fn parse() -> io::Result<Self> {
        Self::parse_from(env::args_os().skip(1))
    }

    fn parse_from(mut arguments: impl Iterator<Item = std::ffi::OsString>) -> io::Result<Self> {
        let mut config = None;
        let mut name = None;
        let mut wait_kore = false;
        let mut transport_only = false;
        let mut check_config = false;
        let mut passthrough = false;
        while let Some(argument) = arguments.next() {
            match argument.to_str() {
                Some("--config") => config = arguments.next().map(PathBuf::from),
                Some("--wait-kore") => wait_kore = true,
                Some("--transport-only") => transport_only = true,
                Some("--check-config") => check_config = true,
                Some("--passthrough") => passthrough = true,
                Some("--name") => {
                    name = arguments
                        .next()
                        .and_then(|value| value.into_string().ok())
                        .filter(|value| !value.is_empty())
                }
                _ => return Err(invalid_arguments()),
            }
        }
        let config = config.ok_or_else(invalid_arguments)?;
        if wait_kore && check_config {
            return Err(invalid_arguments());
        }
        if passthrough && (!transport_only || wait_kore || name.is_some()) {
            return Err(invalid_arguments());
        }
        Ok(Self {
            config,
            name,
            wait_kore,
            transport_only,
            check_config,
            passthrough,
        })
    }
}

fn invalid_arguments() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "usage: stalkore-net-redirect.exe --config <koreBridge.ini> [--name <client>] [--wait-kore | --check-config] [--transport-only [--passthrough]]",
    )
}

fn setting<'a>(config: &'a str, key: &str) -> Option<&'a str> {
    config
        .lines()
        .filter_map(|line| line.split('#').next()?.split_once('='))
        .find(|(name, _)| name.trim() == key)
        .map(|(_, value)| value.trim())
}

fn kore_address(config: &str) -> String {
    setting(config, "kore")
        .unwrap_or("127.0.0.1:2350")
        .to_owned()
}

fn enabled(config: &str, key: &str) -> bool {
    matches!(setting(config, key), Some("true" | "1"))
}

/// Outside `range` the default stands, as for the DLL's settings.
fn seconds(config: &str, key: &str, range: RangeInclusive<u64>, default: u64) -> u64 {
    setting(config, key)
        .and_then(|value| value.parse().ok())
        .filter(|seconds| range.contains(seconds))
        .unwrap_or(default)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seconds_reads_the_value_and_keeps_the_default_otherwise() {
        let drain = |config| seconds(config, "drain_seconds", 1..=30, 5);
        assert_eq!(drain("drain_seconds = 7 # slow OpenKore"), 7);
        for config in [
            "",
            "drain_seconds = 0",
            "drain_seconds = 31",
            "drain_seconds = soon",
        ] {
            assert_eq!(drain(config), 5, "{config:?}");
        }
    }
}
