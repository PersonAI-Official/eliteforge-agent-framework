//! CLI: `eliteforge-capability-wasm-scaffold --id <pack.id> --name <Name> --dir <path>`.
//!
//! Writes a ready-to-build Tier 2b (`platform: "any"`, `runtime: "wasm"`)
//! capability package using `eliteforge-agent-capability-wasm-sdk`.

use std::path::PathBuf;

use eliteforge_agent_capability_wasm_sdk::scaffold::{ScaffoldOptions, scaffold_capability_pack};

const USAGE: &str = "\
eliteforge-capability-wasm-scaffold — scaffold a Tier 2b WASI Preview 2 capability package

USAGE:
    eliteforge-capability-wasm-scaffold --id <pack.id> --name <Display Name> --dir <path> [OPTIONS]

OPTIONS:
    --id <id>            Capability pack id (required), e.g. tron.example.notes
    --name <name>        Display name (required)
    --dir <path>         Target directory (required); must be empty unless --force
    --sdk-path <path>    Path to the wasm SDK crate for the generated Cargo.toml
    --api-host <host>    Example allowed host placed in manifest.permissions
    --force              Overwrite generated files in an existing directory
    -h, --help           Print this help

The generated pack lives under platform: \"any\" and runtime: \"wasm\". Build once:
    cargo build --target wasm32-wasip2 --release
and copy target/wasm32-wasip2/release/<crate>.wasm into wasm/.
";

fn main() {
    let mut args = std::env::args().skip(1);
    let mut id: Option<String> = None;
    let mut name: Option<String> = None;
    let mut dir: Option<PathBuf> = None;
    let mut sdk_path: Option<String> = None;
    let mut api_host: Option<String> = None;
    let mut force = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                print!("{USAGE}");
                return;
            }
            "--id" => id = args.next(),
            "--name" => name = args.next(),
            "--dir" => dir = args.next().map(PathBuf::from),
            "--sdk-path" => sdk_path = args.next(),
            "--api-host" => api_host = args.next(),
            "--force" => force = true,
            other => {
                eprintln!("unknown argument: {other}\n\n{USAGE}");
                std::process::exit(2);
            }
        }
    }
    let (Some(id), Some(name), Some(dir)) = (id, name, dir) else {
        eprintln!("--id, --name and --dir are required\n\n{USAGE}");
        std::process::exit(2);
    };
    let mut options = ScaffoldOptions::new(id, name, dir).force(force);
    if let Some(path) = sdk_path {
        options = options.with_sdk_path(path);
    }
    if let Some(host) = api_host {
        options = options.with_api_host(host);
    }
    match scaffold_capability_pack(&options) {
        Ok(paths) => {
            println!("scaffolded {} files:", paths.len());
            for path in paths {
                println!("  {}", path.display());
            }
            println!(
                "\nnext: cd {} && cargo build --target wasm32-wasip2 --release",
                options.directory.display()
            );
        }
        Err(error) => {
            eprintln!("scaffold failed: {error}");
            std::process::exit(1);
        }
    }
}
