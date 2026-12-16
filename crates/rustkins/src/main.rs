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
    /// Start the Rustkins controller, API, and web frontend
    Serve {
        /// Directory for jobs, builds, logs and workspaces
        #[arg(long, default_value = "./rustkins-data")]
        data_dir: PathBuf,
        /// Address for the web frontend (use 0.0.0.0 to allow remote access, for example over Tailscale)
        #[arg(long, default_value = "0.0.0.0")]
        web_host: String,
        /// Port for the web frontend
        #[arg(long, default_value_t = 18020)]
        web_port: u16,
        /// Address for the API server (the web frontend proxies /api and /healthz to it)
        #[arg(long, default_value = "127.0.0.1", alias = "host")]
        api_host: String,
        /// Port for the API server
        #[arg(long, default_value_t = 18021, alias = "port")]
        api_port: u16,
        /// Number of builds that can run at the same time
        #[arg(long, default_value_t = 2)]
        executors: usize,
    },
}

fn parse_addr(host: &str, port: u16, label: &str) -> SocketAddr {
    let text = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    match text.parse() {
        Ok(addr) => addr,
        Err(error) => {
            eprintln!("rustkins: invalid {label} address '{text}': {error}");
            std::process::exit(2);
        }
    }
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    match cli.command {
        Command::Serve {
            data_dir,
            web_host,
            web_port,
            api_host,
            api_port,
            executors,
        } => {
            let web_addr = parse_addr(&web_host, web_port, "web");
            let api_addr = parse_addr(&api_host, api_port, "api");
            let config = Config::new(data_dir).with_executors(executors);
            if let Err(error) = serve(config, web_addr, api_addr).await {
                eprintln!("rustkins: {error}");
                std::process::exit(1);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serve_defaults_use_web_18020_and_api_18021() {
        let cli = Cli::try_parse_from(["rustkins", "serve"]).expect("parse default serve args");
        match cli.command {
            Command::Serve {
                data_dir,
                web_host,
                web_port,
                api_host,
                api_port,
                executors,
            } => {
                assert_eq!(data_dir, PathBuf::from("./rustkins-data"));
                assert_eq!(web_host, "0.0.0.0");
                assert_eq!(web_port, 18020);
                assert_eq!(api_host, "127.0.0.1");
                assert_eq!(api_port, 18021);
                assert_eq!(executors, 2);
            }
        }
    }

    #[test]
    fn legacy_host_and_port_flags_map_to_the_api_listener() {
        let cli = Cli::try_parse_from(["rustkins", "serve", "--host", "0.0.0.0", "--port", "8080"])
            .expect("parse legacy flags");
        match cli.command {
            Command::Serve {
                web_host,
                web_port,
                api_host,
                api_port,
                ..
            } => {
                assert_eq!(web_host, "0.0.0.0");
                assert_eq!(web_port, 18020);
                assert_eq!(api_host, "0.0.0.0");
                assert_eq!(api_port, 8080);
            }
        }
    }
}
