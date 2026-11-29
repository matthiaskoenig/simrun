//! simrun does not support Windows: a cargo build of the binaries for it stops
//! here with a message which says so (a build of the wheel stops before, in the
//! build backend `build_backend/simrun_build.py`).

fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        eprintln!(
            "error: simrun does not support Windows: it runs on linux and macOS. On \
             Windows, install it in WSL 2 (https://matthiaskoenig.github.io/simrun/installation/)."
        );
        std::process::exit(1);
    }
}
