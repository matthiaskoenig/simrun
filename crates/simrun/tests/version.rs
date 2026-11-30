//! Every binary of the wheel answers `--version` with the version of simrun.

use std::process::Command;

#[test]
fn every_binary_answers_its_version() {
    let binaries = [
        ("simrun", env!("CARGO_BIN_EXE_simrun")),
        ("simrun-mcp", env!("CARGO_BIN_EXE_simrun-mcp")),
        ("simrun-serve", env!("CARGO_BIN_EXE_simrun-serve")),
        ("simrun-local", env!("CARGO_BIN_EXE_simrun-local")),
        ("simrun-worker", env!("CARGO_BIN_EXE_simrun-worker")),
        ("simrun-merge", env!("CARGO_BIN_EXE_simrun-merge")),
        ("simrun-exec", env!("CARGO_BIN_EXE_simrun-exec")),
        ("simrun-abi", env!("CARGO_BIN_EXE_simrun-abi")),
    ];
    for (name, path) in binaries {
        let output = Command::new(path)
            .arg("--version")
            // the MCP server must not need a service to answer it
            .env_remove("SIMRUN_URL")
            .output()
            .expect("the binary runs");
        assert!(output.status.success(), "{name}: {output:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            format!("{name} {}\n", env!("CARGO_PKG_VERSION")),
            "{name}"
        );
    }
}
