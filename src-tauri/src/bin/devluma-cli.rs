//! The `devluma` command and the MCP server for AI tools (ADR 0034). A thin client: all work
//! happens in the running app.

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    std::process::exit(devluma_lib::remote::cli::main(&args));
}
