//! `simrun-cli`: the command line of simrun in Rust (`simrun_cli`), which the
//! console script `simrun` of the python package runs when it is installed.

fn main() {
    let code = simrun_cli::main(std::env::args_os().collect(), env!("CARGO_PKG_VERSION"));
    std::process::exit(code);
}
