//! `simrun-exec <command...>`, see [`simrun_exec::harness::exec_main`].

/// The name of the binary, which `--version` prints with the version.
const NAME: &str = "simrun-exec";

fn main() {
    if std::env::args().skip(1).eq(["--version"]) {
        println!("{NAME} {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    let stop = simrun_exec::harness::stop_on_sigterm();
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let code = simrun_exec::harness::exec_main(simrun_exec::env::Env::process(), &argv, &stop);
    std::process::exit(code);
}
