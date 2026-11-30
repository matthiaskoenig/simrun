//! `simrun`: the command line of simrun (`simrun_cli`).

fn main() {
    let code = simrun_cli::main(std::env::args_os().collect(), env!("CARGO_PKG_VERSION"));
    std::process::exit(code);
}
