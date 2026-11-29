//! `simrun-merge`, see [`simrun_exec::harness::merge_main`].

fn main() {
    let stop = simrun_exec::harness::stop_on_sigterm();
    let code = simrun_exec::harness::merge_main(simrun_exec::env::Env::process(), &stop);
    std::process::exit(code);
}
