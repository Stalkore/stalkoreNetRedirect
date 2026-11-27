#![cfg(all(windows, feature = "redirect"))]

use std::os::windows::process::CommandExt;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

fn check(config: &str, transport_only: bool) -> Output {
    check_mode(config, transport_only, false)
}

fn check_mode(config: &str, transport_only: bool, passthrough: bool) -> Output {
    let folder = tempfile::tempdir().unwrap();
    let executable = folder.path().join("probe.exe");
    std::fs::copy(env!("CARGO_BIN_EXE_stalkore-net-redirect"), &executable).unwrap();
    let ini = folder.path().join("koreBridge.ini");
    std::fs::write(&ini, config).unwrap();
    let mut command = Command::new(executable);
    if transport_only {
        command.arg("--transport-only");
    }
    if passthrough {
        command.arg("--passthrough");
    }
    let mut child = command
        .args(["--check-config", "--config"])
        .arg(ini)
        .current_dir(folder.path())
        .creation_flags(0x0800_0000)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            child.kill().unwrap();
            let _ = child.wait();
            panic!("configuration check must finish without waiting for network peers");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    child.wait_with_output().unwrap()
}

#[test]
fn passthrough_is_an_explicit_transport_only_comparison() {
    let output = check_mode("native_movement = true\n", true, true);
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("native_movement=false"));
    assert!(text.contains("passthrough=true"));
    assert!(!check_mode("", false, true).status.success());
}

#[test]
fn config_check_runs_without_windivert_or_openkore() {
    let output = check(
        "kore_direct = true\nnative_movement = true\nmap_port = 7300\n",
        true,
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("native_movement=false"));
    assert!(text.contains("map: target=7300 proxy=34012 alternate=43012"));
}

#[test]
fn config_check_preserves_native_selection_without_the_override() {
    let output = check("native_movement = true\n", false);
    assert!(output.status.success());
    assert!(String::from_utf8(output.stdout)
        .unwrap()
        .contains("native_movement=true"));
}

#[test]
fn config_check_refuses_invalid_routes_without_echoing_values() {
    for config in [
        "map_port = 6900",
        "map_port = 34012",
        "map_port = 65536",
        "map_port = private-fixture-value",
        "map_port = 7300\nmap_port = 7400",
    ] {
        let output = check(config, true);
        assert!(!output.status.success());
        let text = String::from_utf8(output.stderr).unwrap();
        assert!(!text.contains("WinDivert"));
        assert!(!text.contains("private-fixture-value"));
    }
}
