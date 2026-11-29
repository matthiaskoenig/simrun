//! `simrun-mcp-server`: the MCP server of simrun on stdio in Rust (`simrun_mcp`),
//! which the console script `simrun-mcp` of the python package runs when it is
//! installed. Its client is the one of the environment: `SIMRUN_URL`,
//! `SIMRUN_TOKEN`, `SIMRUN_STORE`, and `SIMRUN_PYTHON` for the python plugins
//! which plan tasks.

use simrun_client::Client;

fn main() {
    let python = std::env::var("SIMRUN_PYTHON")
        .ok()
        .filter(|p| !p.is_empty())
        .or_else(|| {
            let bin = std::env::current_exe().ok()?.parent()?.to_path_buf();
            ["python", "python3"]
                .iter()
                .map(|name| bin.join(name))
                .find(|p| p.is_file())
                .map(|p| p.display().to_string())
        });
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
