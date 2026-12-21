use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use clap::{Parser, Subcommand};
use rustkins::{
    Config, CredentialKind, CredentialStore, CredentialValue, GoogleOAuthConfig, Role,
    SecretStore, TokenStore, clear_webhook_secret, scan_job_credentials, serve_with_google_oauth,
    set_webhook_secret,
};
use serde::Deserialize;

/// Default listen port matches the book16 homelab proxy upstream `api_rustkins`.
const DEFAULT_PORT: u16 = 18021;

#[derive(Debug, Parser)]
#[command(
    name = "rustkins",
    version,
    about = "A small, fast CI server written in Rust"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Start the Rustkins controller and HTTP API
    Serve {
        /// Path to a JSON config file (command-line flags override it)
        #[arg(long)]
        config: Option<PathBuf>,
        /// Directory for jobs, builds, logs and workspaces
        #[arg(long)]
        data_dir: Option<PathBuf>,
        /// Address to listen on
        #[arg(long)]
        host: Option<String>,
        /// Port to listen on (default 18021)
        #[arg(long)]
        port: Option<u16>,
        /// Number of builds that can run at the same time
        #[arg(long)]
        executors: Option<usize>,
        /// Allow a non-local listen address when no API tokens exist (true/false)
        #[arg(long, num_args = 0..=1, default_missing_value = "true", value_name = "BOOL")]
        allow_anonymous: Option<bool>,
        /// Number of finished builds to keep per job
        #[arg(long)]
        keep_builds: Option<usize>,
        /// Maximum console log size per build in bytes
        #[arg(long)]
        max_log_bytes: Option<u64>,
        /// Google OAuth client ID (needs the secret and redirect URL too)
        #[arg(long)]
        google_client_id: Option<String>,
        /// Google OAuth client secret
        #[arg(long)]
        google_client_secret: Option<String>,
        /// Google OAuth callback URL ending in /auth/google/callback
        #[arg(long)]
        google_redirect_url: Option<String>,
        /// Google account email allowed to sign in (default mauriciootta@gmail.com)
        #[arg(long)]
        google_allowed_email: Option<String>,
    },
    /// Manage API tokens in a data directory
    Token {
        #[command(subcommand)]
        command: TokenCommand,
    },
    /// Manage the shared secret used by Git webhooks
    WebhookSecret {
        #[command(subcommand)]
        command: WebhookSecretCommand,
    },
    /// Manage build secrets injected into pipelines
    Secret {
        #[command(subcommand)]
        command: SecretCommand,
    },
    /// Manage stored credentials for pipelines
    Credential {
        #[command(subcommand)]
        command: CredentialCommand,
    },
}

#[derive(Debug, Subcommand)]
enum CredentialCommand {
    /// Set a credential. Read the secret value from standard input.
    Set {
        /// Directory for jobs, builds, logs and workspaces
        #[arg(long, default_value = "./rustkins-data")]
        data_dir: PathBuf,
        /// Credential id used by pipelines
        #[arg(long)]
        id: String,
        /// Credential type: secret-text, secret-file, username-password or ssh-private-key
        #[arg(long = "type")]
        kind: String,
        /// Username for username-password and ssh-private-key credentials
        #[arg(long)]
        username: Option<String>,
        /// Optional description shown in listings
        #[arg(long)]
        description: Option<String>,
    },
    /// List credential ids, types and descriptions (never values)
    List {
        /// Directory for jobs, builds, logs and workspaces
        #[arg(long, default_value = "./rustkins-data")]
        data_dir: PathBuf,
    },
    /// Scan jobs and report every required credential id, expected type and jobs
    Scan {
        /// Directory for jobs, builds, logs and workspaces
        #[arg(long, default_value = "./rustkins-data")]
        data_dir: PathBuf,
    },
    /// Delete a credential by id
    Delete {
        /// Directory for jobs, builds, logs and workspaces
        #[arg(long, default_value = "./rustkins-data")]
        data_dir: PathBuf,
        /// Credential id to delete
        #[arg(long)]
        id: String,
    },
}

#[derive(Debug, Subcommand)]
enum SecretCommand {
    /// Set a secret. Read its value from standard input.
    Set {
        /// Directory for jobs, builds, logs and workspaces
        #[arg(long, default_value = "./rustkins-data")]
        data_dir: PathBuf,
        /// Environment variable name of the secret
        #[arg(long)]
        name: String,
    },
    /// List secret names (never values)
    List {
        /// Directory for jobs, builds, logs and workspaces
        #[arg(long, default_value = "./rustkins-data")]
        data_dir: PathBuf,
    },
    /// Delete a secret by name
    Delete {
        /// Directory for jobs, builds, logs and workspaces
        #[arg(long, default_value = "./rustkins-data")]
        data_dir: PathBuf,
        /// Environment variable name of the secret
        #[arg(long)]
        name: String,
    },
}

#[derive(Debug, Subcommand)]
enum WebhookSecretCommand {
    /// Set the webhook secret. Read it from standard input.
    Set {
        /// Directory for jobs, builds, logs and workspaces
        #[arg(long, default_value = "./rustkins-data")]
        data_dir: PathBuf,
    },
    /// Remove the webhook secret
    Clear {
        /// Directory for jobs, builds, logs and workspaces
        #[arg(long, default_value = "./rustkins-data")]
        data_dir: PathBuf,
    },
}

#[derive(Debug, Subcommand)]
enum TokenCommand {
    /// Create a token and print it once
    Create {
        /// Directory for jobs, builds, logs and workspaces
        #[arg(long, default_value = "./rustkins-data")]
        data_dir: PathBuf,
        /// Name used to identify the token
        #[arg(long)]
        name: String,
        /// Access role: read or write
        #[arg(long, default_value = "write", value_parser = parse_role)]
        role: Role,
    },
    /// List token names and roles
    List {
        /// Directory for jobs, builds, logs and workspaces
        #[arg(long, default_value = "./rustkins-data")]
        data_dir: PathBuf,
    },
    /// Revoke a token by name
    Revoke {
        /// Directory for jobs, builds, logs and workspaces
        #[arg(long, default_value = "./rustkins-data")]
        data_dir: PathBuf,
        /// Name of the token to revoke
        #[arg(long)]
        name: String,
    },
}

fn parse_role(value: &str) -> Result<Role, String> {
    value.parse()
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    #[serde(default)]
    data_dir: Option<PathBuf>,
    #[serde(default)]
    host: Option<String>,
    #[serde(default)]
    port: Option<u16>,
    #[serde(default)]
    executors: Option<usize>,
    #[serde(default)]
    allow_anonymous: Option<bool>,
    #[serde(default)]
    keep_builds: Option<usize>,
    #[serde(default)]
    max_log_bytes: Option<u64>,
    #[serde(default)]
    google_client_id: Option<String>,
    #[serde(default)]
    google_client_secret: Option<String>,
    #[serde(default)]
    google_redirect_url: Option<String>,
    #[serde(default)]
    google_allowed_email: Option<String>,
}

#[derive(Debug, Default)]
struct CliOverrides {
    data_dir: Option<PathBuf>,
    host: Option<String>,
    port: Option<u16>,
    executors: Option<usize>,
    allow_anonymous: Option<bool>,
    keep_builds: Option<usize>,
    max_log_bytes: Option<u64>,
    google_client_id: Option<String>,
    google_client_secret: Option<String>,
    google_redirect_url: Option<String>,
    google_allowed_email: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
struct ServeSettings {
    data_dir: PathBuf,
    host: String,
    port: u16,
    executors: usize,
    allow_anonymous: bool,
    keep_builds: usize,
    max_log_bytes: u64,
    google: Option<GoogleOAuthConfig>,
}

fn load_file_config(path: &Path) -> Result<FileConfig, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|error| format!("could not read config file '{}': {error}", path.display()))?;
    serde_json::from_str(&raw)
        .map_err(|error| format!("invalid config file '{}': {error}", path.display()))
}

fn nonempty(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn resolve_google_oauth(
    client_id: Option<String>,
    client_secret: Option<String>,
    redirect_url: Option<String>,
    allowed_email: Option<String>,
) -> Result<Option<GoogleOAuthConfig>, String> {
    let client_id = nonempty(client_id);
    let client_secret = nonempty(client_secret);
    let redirect_url = nonempty(redirect_url);
    let allowed_email = nonempty(allowed_email);
    match (client_id, client_secret, redirect_url, allowed_email) {
        (None, None, None, None) => Ok(None),
        (Some(client_id), Some(client_secret), Some(redirect_url), allowed_email) => {
            let config = GoogleOAuthConfig::new(client_id, client_secret, redirect_url)?;
            let config = match allowed_email {
                Some(email) => config.with_allowed_email(email)?,
                None => config,
            };
            Ok(Some(config))
        }
        _ => Err(
            "Google OAuth needs --google-client-id, --google-client-secret and --google-redirect-url"
                .to_owned(),
        ),
    }
}

fn resolve_settings(file: FileConfig, cli: CliOverrides) -> Result<ServeSettings, String> {
    let settings = ServeSettings {
        data_dir: cli
            .data_dir
            .or(file.data_dir)
            .unwrap_or_else(|| PathBuf::from("./rustkins-data")),
        host: cli
            .host
            .or(file.host)
            .unwrap_or_else(|| "127.0.0.1".to_owned()),
        port: cli.port.or(file.port).unwrap_or(DEFAULT_PORT),
        executors: cli.executors.or(file.executors).unwrap_or(2),
        allow_anonymous: cli
            .allow_anonymous
            .or(file.allow_anonymous)
            .unwrap_or(false),
        keep_builds: cli.keep_builds.or(file.keep_builds).unwrap_or(20),
        max_log_bytes: cli
            .max_log_bytes
            .or(file.max_log_bytes)
            .unwrap_or(10 * 1024 * 1024),
        google: resolve_google_oauth(
            cli.google_client_id.or(file.google_client_id),
            cli.google_client_secret.or(file.google_client_secret),
            cli.google_redirect_url.or(file.google_redirect_url),
            cli.google_allowed_email.or(file.google_allowed_email),
        )?,
    };
    if settings.executors == 0 {
        return Err("--executors must be at least 1".to_owned());
    }
    if settings.keep_builds == 0 {
        return Err("--keep-builds must be at least 1".to_owned());
    }
    if settings.max_log_bytes == 0 {
        return Err("--max-log-bytes must be at least 1".to_owned());
    }
    Ok(settings)
}

fn google_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
}

fn fill_google_from_env(file: &mut FileConfig) {
    if nonempty(file.google_client_id.clone()).is_none() {
        file.google_client_id = google_env("RUSTKINS_GOOGLE_CLIENT_ID");
    }
    if nonempty(file.google_client_secret.clone()).is_none() {
        file.google_client_secret = google_env("RUSTKINS_GOOGLE_CLIENT_SECRET");
    }
    if nonempty(file.google_redirect_url.clone()).is_none() {
        file.google_redirect_url = google_env("RUSTKINS_GOOGLE_REDIRECT_URL");
    }
    if nonempty(file.google_allowed_email.clone()).is_none() {
        file.google_allowed_email = google_env("RUSTKINS_GOOGLE_ALLOWED_EMAIL");
    }
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    match cli.command {
        Command::Serve {
            config: config_path,
            data_dir,
            host,
            port,
            executors,
            allow_anonymous,
            keep_builds,
            max_log_bytes,
            google_client_id,
            google_client_secret,
            google_redirect_url,
            google_allowed_email,
        } => {
            let mut file = match config_path {
                Some(path) => match load_file_config(&path) {
                    Ok(file) => file,
                    Err(message) => {
                        eprintln!("rustkins: {message}");
                        std::process::exit(2);
                    }
                },
                None => FileConfig::default(),
            };
            fill_google_from_env(&mut file);
            let settings = match resolve_settings(
                file,
                CliOverrides {
                    data_dir,
                    host,
                    port,
                    executors,
                    allow_anonymous,
                    keep_builds,
                    max_log_bytes,
                    google_client_id,
                    google_client_secret,
                    google_redirect_url,
                    google_allowed_email,
                },
            ) {
                Ok(settings) => settings,
                Err(message) => {
                    eprintln!("rustkins: {message}");
                    std::process::exit(2);
                }
            };
            let listen = format!("{}:{}", settings.host, settings.port);
            let addr: SocketAddr = match listen.parse() {
                Ok(addr) => addr,
                Err(error) => {
                    eprintln!("rustkins: invalid listen address '{listen}': {error}");
                    std::process::exit(2);
                }
            };
            println!(
                "Rustkins starting on http://{addr} (data dir: {})",
                settings.data_dir.display()
            );
            let config = Config::new(settings.data_dir)
                .with_executors(settings.executors)
                .with_allow_anonymous(settings.allow_anonymous)
                .with_keep_builds(settings.keep_builds)
                .with_max_log_bytes(settings.max_log_bytes);
            if let Err(error) = serve_with_google_oauth(config, addr, settings.google).await {
                eprintln!("rustkins: {error}");
                std::process::exit(1);
            }
        }
        Command::Token { command } => match command {
            TokenCommand::Create {
                data_dir,
                name,
                role,
            } => {
                let store = TokenStore::new(&data_dir);
                match store.create(&name, role) {
                    Ok(created) => {
                        println!(
                            "Created {} token '{}'.\n\n{}\n\nStore this token now. It will not be shown again.",
                            created.role, created.name, created.token
                        );
                    }
                    Err(error) => {
                        eprintln!("rustkins: {error}");
                        std::process::exit(1);
                    }
                }
            }
            TokenCommand::List { data_dir } => {
                let store = TokenStore::new(&data_dir);
                match store.list() {
                    Ok(tokens) => {
                        for token in tokens {
                            println!("{}\t{}", token.name, token.role);
                        }
                    }
                    Err(error) => {
                        eprintln!("rustkins: {error}");
                        std::process::exit(1);
                    }
                }
            }
            TokenCommand::Revoke { data_dir, name } => {
                let store = TokenStore::new(&data_dir);
                match store.revoke(&name) {
                    Ok(true) => println!("Revoked token '{name}'."),
                    Ok(false) => {
                        eprintln!("rustkins: token '{name}' not found");
                        std::process::exit(1);
                    }
                    Err(error) => {
                        eprintln!("rustkins: {error}");
                        std::process::exit(1);
                    }
                }
            }
        },
        Command::WebhookSecret { command } => match command {
            WebhookSecretCommand::Set { data_dir } => {
                let mut secret = String::new();
                if let Err(error) =
                    std::io::Read::read_to_string(&mut std::io::stdin(), &mut secret)
                {
                    eprintln!("rustkins: could not read webhook secret: {error}");
                    std::process::exit(1);
                }
                match set_webhook_secret(&data_dir, &secret) {
                    Ok(()) => println!("Webhook secret saved."),
                    Err(error) => {
                        eprintln!("rustkins: {error}");
                        std::process::exit(1);
                    }
                }
            }
            WebhookSecretCommand::Clear { data_dir } => match clear_webhook_secret(&data_dir) {
                Ok(true) => println!("Webhook secret cleared."),
                Ok(false) => println!("No webhook secret was set."),
                Err(error) => {
                    eprintln!("rustkins: {error}");
                    std::process::exit(1);
                }
            },
        },
        Command::Credential { command } => match command {
            CredentialCommand::Set {
                data_dir,
                id,
                kind,
                username,
                description,
            } => {
                let kind: CredentialKind = match kind.parse() {
                    Ok(kind) => kind,
                    Err(error) => {
                        eprintln!("rustkins: {error}");
                        std::process::exit(1);
                    }
                };
                let mut value = String::new();
                if let Err(error) = std::io::Read::read_to_string(&mut std::io::stdin(), &mut value)
                {
                    eprintln!("rustkins: could not read credential value: {error}");
                    std::process::exit(1);
                }
                let store = CredentialStore::new(&data_dir);
                let credential = match kind {
                    CredentialKind::SecretText => CredentialValue::SecretText(value),
                    CredentialKind::SecretFile => CredentialValue::SecretFile(value),
                    CredentialKind::UsernamePassword => {
                        let Some(username) = username else {
                            eprintln!("rustkins: --username is required for username-password credentials");
                            std::process::exit(1);
                        };
                        CredentialValue::UsernamePassword {
                            username,
                            password: value,
                        }
                    }
                    CredentialKind::SshPrivateKey => CredentialValue::SshPrivateKey {
                        username,
                        private_key: value,
                    },
                };
                match store.set(&id, description.as_deref(), credential) {
                    Ok(()) => println!("Credential '{id}' saved."),
                    Err(error) => {
                        eprintln!("rustkins: {error}");
                        std::process::exit(1);
                    }
                }
            }
            CredentialCommand::List { data_dir } => match CredentialStore::new(&data_dir).list() {
                Ok(list) => {
                    for meta in list {
                        println!(
                            "{}\t{}\t{}",
                            meta.id,
                            meta.kind.as_str(),
                            meta.description.unwrap_or_default()
                        );
                    }
                }
                Err(error) => {
                    eprintln!("rustkins: {error}");
                    std::process::exit(1);
                }
            },
            CredentialCommand::Scan { data_dir } => {
                let stored = match CredentialStore::new(&data_dir).list() {
                    Ok(list) => list
                        .into_iter()
                        .map(|meta| (meta.id, meta.kind))
                        .collect::<BTreeMap<String, CredentialKind>>(),
                    Err(error) => {
                        eprintln!("rustkins: {error}");
                        std::process::exit(1);
                    }
                };
                let scan = match scan_job_credentials(&data_dir) {
                    Ok(scan) => scan,
                    Err(error) => {
                        eprintln!("rustkins: {error}");
                        std::process::exit(1);
                    }
                };
                println!("ID\tTYPE\tSTATUS\tJOBS");
                let mut set = 0usize;
                let mut missing = 0usize;
                let mut mismatch = 0usize;
                for required in &scan.required {
                    let types = if required.types.len() == 1 {
                        required.types[0].json_name().to_owned()
                    } else {
                        format!(
                            "conflict:{}",
                            required
                                .types
                                .iter()
                                .map(|kind| kind.json_name())
                                .collect::<Vec<_>>()
                                .join(",")
                        )
                    };
                    let status = match stored.get(&required.id) {
                        None => {
                            missing += 1;
                            "missing".to_owned()
                        }
                        Some(kind) if required.types.contains(kind) => {
                            set += 1;
                            "set".to_owned()
                        }
                        Some(kind) => {
                            mismatch += 1;
                            format!("type-mismatch:{}", kind.json_name())
                        }
                    };
                    println!(
                        "{}\t{}\t{}\t{}",
                        required.id,
                        types,
                        status,
                        required.jobs.join(",")
                    );
                }
                if !scan.dynamic.is_empty() {
                    println!();
                    println!("Dynamic credential references (resolved at build time, not listed as ids):");
                    for item in &scan.dynamic {
                        println!("\t{}\t{}", item.reference, item.jobs.join(","));
                    }
                }
                println!();
                println!(
                    "{} required credentials: {} set, {} missing, {} wrong type.",
                    scan.required.len(),
                    set,
                    missing,
                    mismatch
                );
            }
            CredentialCommand::Delete { data_dir, id } => {
                match CredentialStore::new(&data_dir).remove(&id) {
                    Ok(true) => println!("Credential '{id}' deleted."),
                    Ok(false) => {
                        eprintln!("rustkins: credential '{id}' not found");
                        std::process::exit(1);
                    }
                    Err(error) => {
                        eprintln!("rustkins: {error}");
                        std::process::exit(1);
                    }
                }
            }
        },
        Command::Secret { command } => match command {
            SecretCommand::Set { data_dir, name } => {
                let mut value = String::new();
                if let Err(error) = std::io::Read::read_to_string(&mut std::io::stdin(), &mut value)
                {
                    eprintln!("rustkins: could not read secret value: {error}");
                    std::process::exit(1);
                }
                match SecretStore::new(&data_dir).set(&name, &value) {
                    Ok(()) => println!("Secret '{name}' saved."),
                    Err(error) => {
                        eprintln!("rustkins: {error}");
                        std::process::exit(1);
                    }
                }
            }
            SecretCommand::List { data_dir } => match SecretStore::new(&data_dir).list() {
                Ok(names) => {
                    for name in names {
                        println!("{name}");
                    }
                }
                Err(error) => {
                    eprintln!("rustkins: {error}");
                    std::process::exit(1);
                }
            },
            SecretCommand::Delete { data_dir, name } => {
                match SecretStore::new(&data_dir).remove(&name) {
                    Ok(true) => println!("Secret '{name}' deleted."),
                    Ok(false) => {
                        eprintln!("rustkins: secret '{name}' not found");
                        std::process::exit(1);
                    }
                    Err(error) => {
                        eprintln!("rustkins: {error}");
                        std::process::exit(1);
                    }
                }
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_file() -> FileConfig {
        FileConfig {
            data_dir: Some(PathBuf::from("/data/from-file")),
            host: Some("0.0.0.0".to_owned()),
            port: Some(9000),
            executors: Some(3),
            allow_anonymous: Some(false),
            keep_builds: Some(5),
            max_log_bytes: Some(1234),
            google_client_id: Some("file-client-id".to_owned()),
            google_client_secret: Some("file-client-secret".to_owned()),
            google_redirect_url: Some("https://ci.example.test/auth/google/callback".to_owned()),
            google_allowed_email: Some("mauricio@portnumber53.com".to_owned()),
        }
    }

    #[test]
    fn resolves_file_values_and_cli_overrides() {
        let settings = resolve_settings(
            sample_file(),
            CliOverrides {
                data_dir: None,
                host: None,
                port: Some(19000),
                executors: Some(1),
                allow_anonymous: Some(true),
                keep_builds: None,
                max_log_bytes: Some(99),
                google_client_id: None,
                google_client_secret: None,
                google_redirect_url: None,
                google_allowed_email: None,
            },
        )
        .unwrap();
        assert_eq!(settings.data_dir, PathBuf::from("/data/from-file"));
        assert_eq!(settings.host, "0.0.0.0");
        assert_eq!(settings.port, 19000);
        assert_eq!(settings.executors, 1);
        assert!(settings.allow_anonymous);
        assert_eq!(settings.keep_builds, 5);
        assert_eq!(settings.max_log_bytes, 99);
        let google = settings.google.expect("google config from file");
        assert_eq!(google.client_id(), "file-client-id");
        assert_eq!(google.allowed_email(), "mauricio@portnumber53.com");
        let debug = format!("{google:?}");
        assert!(!debug.contains("file-client-secret"));
    }

    #[test]
    fn defaults_apply_and_zero_values_fail() {
        let settings = resolve_settings(FileConfig::default(), CliOverrides::default()).unwrap();
        assert_eq!(settings.data_dir, PathBuf::from("./rustkins-data"));
        assert_eq!(settings.host, "127.0.0.1");
        assert_eq!(DEFAULT_PORT, 18021);
        assert_eq!(settings.port, 18021);
        assert_eq!(settings.executors, 2);
        assert!(!settings.allow_anonymous);
        assert_eq!(settings.keep_builds, 20);
        assert_eq!(settings.max_log_bytes, 10 * 1024 * 1024);
        assert!(settings.google.is_none());

        for cli in [
            CliOverrides {
                executors: Some(0),
                ..Default::default()
            },
            CliOverrides {
                keep_builds: Some(0),
                ..Default::default()
            },
            CliOverrides {
                max_log_bytes: Some(0),
                ..Default::default()
            },
        ] {
            assert!(resolve_settings(FileConfig::default(), cli).is_err());
        }
    }

    #[test]
    fn loads_config_file_and_rejects_invalid_json() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(
            &path,
            serde_json::json!({
                "executors": 4,
                "keep_builds": 7,
                "max_log_bytes": 2048,
                "port": 9090
            })
            .to_string(),
        )
        .unwrap();
        let file = load_file_config(&path).unwrap();
        assert_eq!(file.executors, Some(4));
        assert_eq!(file.keep_builds, Some(7));
        assert_eq!(file.max_log_bytes, Some(2048));
        assert_eq!(file.port, Some(9090));

        std::fs::write(&path, "{ broken").unwrap();
        let error = load_file_config(&path).unwrap_err();
        assert!(error.contains("invalid config file"), "{error}");

        std::fs::write(&path, "{\"unknown_key\": 1}").unwrap();
        assert!(load_file_config(&path).is_err());

        assert!(load_file_config(&dir.path().join("missing.json")).is_err());
    }

    #[test]
    fn google_oauth_config_requires_all_fields_and_valid_redirect_url() {
        let partial = FileConfig {
            google_client_id: Some("client-id".to_owned()),
            ..Default::default()
        };
        let error = resolve_settings(partial, CliOverrides::default()).unwrap_err();
        assert!(error.contains("Google OAuth"), "{error}");

        let base = |redirect: &str| FileConfig {
            google_client_id: Some("client-id".to_owned()),
            google_client_secret: Some("client-secret".to_owned()),
            google_redirect_url: Some(redirect.to_owned()),
            ..Default::default()
        };
        assert!(resolve_settings(base("ftp://ci.example/auth/google/callback"), CliOverrides::default()).is_err());
        assert!(resolve_settings(base("https://ci.example/other"), CliOverrides::default()).is_err());
        assert!(resolve_settings(base("https:///auth/google/callback"), CliOverrides::default()).is_err());
        assert!(resolve_settings(base("https://ci.example/auth/google/callback?x=1"), CliOverrides::default()).is_err());

        let cli = CliOverrides {
            google_client_id: Some("cli-client".to_owned()),
            google_client_secret: Some("cli-secret".to_owned()),
            google_redirect_url: Some("https://ci.example/auth/google/callback".to_owned()),
            ..Default::default()
        };
        let settings = resolve_settings(FileConfig::default(), cli).unwrap();
        let google = settings.google.expect("google config");
        assert_eq!(google.client_id(), "cli-client");
        assert_eq!(google.redirect_url(), "https://ci.example/auth/google/callback");
        let debug = format!("{google:?}");
        assert!(debug.contains("<redacted>"));
        assert!(!debug.contains("cli-secret"));
    }

    #[test]
    fn google_allowed_email_requires_oauth_credentials_and_accepts_override() {
        let only_email = FileConfig {
            google_allowed_email: Some("mauricio@portnumber53.com".to_owned()),
            ..Default::default()
        };
        assert!(resolve_settings(only_email, CliOverrides::default()).is_err());

        let file = FileConfig {
            google_client_id: Some("client-id".to_owned()),
            google_client_secret: Some("client-secret".to_owned()),
            google_redirect_url: Some("https://ci.example/auth/google/callback".to_owned()),
            google_allowed_email: Some("bad email".to_owned()),
            ..Default::default()
        };
        assert!(resolve_settings(file, CliOverrides::default()).is_err());

        let cli = CliOverrides {
            google_client_id: Some("client-id".to_owned()),
            google_client_secret: Some("client-secret".to_owned()),
            google_redirect_url: Some("https://ci.example/auth/google/callback".to_owned()),
            google_allowed_email: Some("mauricio@portnumber53.com".to_owned()),
            ..Default::default()
        };
        let settings = resolve_settings(FileConfig::default(), cli).unwrap();
        let google = settings.google.expect("google config");
        assert_eq!(google.allowed_email(), "mauricio@portnumber53.com");
    }
}
