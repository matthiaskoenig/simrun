//! `simrun-worker`, see [`simrun_exec::harness::worker_main`].

/// The name of the binary, which `--version` prints with the version.
const NAME: &str = "simrun-worker";

fn main() {
    if std::env::args().skip(1).eq(["--version"]) {
        println!("{NAME} {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    let stop = simrun_exec::harness::stop_on_sigterm();
    let code = simrun_exec::harness::worker_main(simrun_exec::env::Env::process(), &stop);
    std::process::exit(code);
}
