//! `simrun-mcp`: the MCP server of simrun on stdio (`simrun_mcp`). Its client is
//! the one of the environment: `SIMRUN_URL`, `SIMRUN_TOKEN`, `SIMRUN_STORE`, and
//! the python of the python plugins which plan tasks (`SIMRUN_PYTHON`, else the
//! one beside the binary, else `python3` of `PATH`).

use simrun_client::Client;

/// The name of the binary, which `--version` prints with the version.
const NAME: &str = "simrun-mcp";

fn main() {
    if std::env::args().skip(1).eq(["--version"]) {
        println!("{NAME} {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    let bin = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(std::path::Path::to_path_buf));
    let python = simrun_client::local::find_python(bin.as_deref());
    let client = match Client::from_env(python.clone()) {
        Ok(client) => client,
        Err(error) => {
            eprintln!("{error}");
            std::process::exit(1);
        }
    };
    drop(client);
    let make =
        move || Client::from_env(python.clone()).expect("the environment was checked at the start");
    simrun_mcp::serve(
        Box::new(make),
        env!("CARGO_PKG_VERSION"),
        std::io::stdin().lock(),
        Box::new(std::io::stdout()),
    );
}
