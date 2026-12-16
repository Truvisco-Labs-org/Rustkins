use std::net::SocketAddr;
use std::path::PathBuf;

use clap::{Parser, Subcommand};
use rustkins::{Config, serve};

#[derive(Debug, Parser)]
#[command(
    name = "rustkins",
    version,
    about = "A small, fast, Jenkins-inspired CI server written in Rust"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Start the Rustkins controller and HTTP API
    Serve {
        /// Directory for jobs, builds, logs and workspaces
        #[arg(long, default_value = "./rustkins-data")]
        data_dir: PathBuf,
        /// Address to listen on
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        /// Port to listen on
        #[arg(long, default_value_t = 8080)]
        port: u16,
        /// Number of builds that can run at the same time
        #[arg(long, default_value_t = 2)]
        executors: usize,
    },
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    match cli.command {
        Command::Serve {
            data_dir,
            host,
            port,
            executors,
        } => {
            let addr: SocketAddr = match format!("{host}:{port}").parse() {
                Ok(addr) => addr,
                Err(error) => {
                    eprintln!("rustkins: invalid listen address '{host}:{port}': {error}");
                    std::process::exit(2);
                }
            };
            println!(
                "Rustkins starting on http://{addr} (data dir: {})",
                data_dir.display()
            );
            let config = Config::new(data_dir).with_executors(executors);
            if let Err(error) = serve(config, addr).await {
                eprintln!("rustkins: {error}");
                std::process::exit(1);
            }
        }
    }
}
