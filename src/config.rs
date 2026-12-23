use std::{env, fmt, path::PathBuf};

use config::{Config, ConfigError, Environment, File};
use serde::Deserialize;

const fn default_accept_invalid_certs() -> bool {
    true
}

#[derive(Deserialize, Clone)]
pub struct AppConfig {
    pub username: String,
    pub password: String,
    pub baseurl: String,
    pub urlget: Option<String>,
    pub urlfilter: Option<Vec<(String, Vec<String>)>>,
    pub entries: u32,
    pub filter1: String,
    pub filter2: String,
    pub urlput: String,
    pub checkmode: bool,
    pub filelist: String,
    pub timeout: u64,
    pub sleep: u64,
    #[serde(default = "default_accept_invalid_certs")]
    pub accept_invalid_certs: bool,
}

impl fmt::Debug for AppConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AppConfig")
            .field("username", &self.username)
            .field("password", &"[REDACTED]")
            .field("baseurl", &self.baseurl)
            .field("urlget", &self.urlget)
            .field("urlfilter", &self.urlfilter)
            .field("entries", &self.entries)
            .field("filter1", &self.filter1)
            .field("filter2", &self.filter2)
            .field("urlput", &self.urlput)
            .field("checkmode", &self.checkmode)
            .field("filelist", &self.filelist)
            .field("timeout", &self.timeout)
            .field("sleep", &self.sleep)
            .field("accept_invalid_certs", &self.accept_invalid_certs)
            .finish()
    }
}

#[derive(Debug, Deserialize, Clone)]
pub struct GrpcServer {
    pub port: String,
    pub host: String,
}

#[derive(Deserialize, Clone)]
pub struct Database {
    pub url: String,
    pub user: String,
    pub password: String,
    pub namespace: String,
    #[serde(rename = "database")]
    pub name: String,
}

impl fmt::Debug for Database {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Database")
            .field("url", &self.url)
            .field("user", &self.user)
            .field("password", &"[REDACTED]")
            .field("namespace", &self.namespace)
            .field("name", &self.name)
            .finish()
    }
}

#[derive(Debug, Deserialize, Clone)]
pub struct Settings {
    pub grpc: AppConfig,
    pub grpc_server: GrpcServer,
    pub database: Database,
    pub db: bool,
    pub loglevel: String,
}

fn env_source() -> Environment {
    Environment::with_prefix("app")
        .prefix_separator("_")
        .separator("__")
}

impl Settings {
    /// Loads layered configuration from `config/default.toml`, `config/<RUN_MODE>.toml`,
    /// optional `config/local.toml`, and `APP_`-prefixed environment variables
    /// (using `__` to separate nested sections from keys, e.g., `APP_GRPC__PASSWORD`).
    ///
    /// # Errors
    ///
    /// Returns a [`ConfigError`] if the configuration files cannot be read or deserialized.
    pub fn new() -> Result<Self, ConfigError> {
        Self::build_with_env(env_source())
    }

    fn build_with_env(env: Environment) -> Result<Self, ConfigError> {
        let current_dir = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let config_dir = current_dir.join("config");
        let run_mode = env::var("RUN_MODE").unwrap_or_else(|_| "development".into());

        let default_file = config_dir.join("default");
        let mode_file = config_dir.join(&run_mode);
        let local_file = config_dir.join("local");

        let s = Config::builder()
            .add_source(File::with_name(
                default_file.to_str().unwrap_or("config/default"),
            ))
            .add_source(
                File::with_name(mode_file.to_str().unwrap_or("config/development")).required(false),
            )
            .add_source(
                File::with_name(local_file.to_str().unwrap_or("config/local")).required(false),
            )
            .add_source(env)
            .build()?;

        s.try_deserialize()
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use super::*;

    #[test]
    fn config_parse_test() {
        let settings = Settings::new();
        assert!(settings.is_ok(), "Failed to parse settings: {settings:?}");
    }

    #[test]
    fn url_converter() {
        let settg = Settings::new().expect("settings should parse").grpc_server;
        let addr: Result<SocketAddr, _> = format!("{}:{}", settg.host, settg.port).parse();
        assert!(addr.is_ok(), "Failed to parse address");
    }

    #[test]
    fn debug_redacts_passwords() {
        let settings = Settings::new().expect("settings should parse");
        let formatted = format!("{settings:?}");
        assert!(formatted.contains("[REDACTED]"));
        if !settings.grpc.password.is_empty() {
            assert!(!formatted.contains(&settings.grpc.password));
        }
        if !settings.database.password.is_empty() {
            assert!(!formatted.contains(&settings.database.password));
        }
    }

    #[test]
    fn accept_invalid_certs_defaults_to_true() {
        let settings = Settings::new().expect("settings should parse");
        assert!(settings.grpc.accept_invalid_certs);
    }

    #[test]
    fn env_overrides_nested_and_snake_case_fields() {
        let vars = std::collections::HashMap::from([
            ("APP_DB".to_string(), "true".to_string()),
            ("APP_LOGLEVEL".to_string(), "WARN".to_string()),
            ("APP_GRPC__USERNAME".to_string(), "k8suser".to_string()),
            ("APP_GRPC__PASSWORD".to_string(), "001234".to_string()),
            ("APP_GRPC__TIMEOUT".to_string(), "45".to_string()),
            (
                "APP_GRPC__ACCEPT_INVALID_CERTS".to_string(),
                "false".to_string(),
            ),
            ("APP_GRPC_SERVER__PORT".to_string(), "50052".to_string()),
            ("APP_DATABASE__PASSWORD".to_string(), "dbsecret".to_string()),
            ("APP_DATABASE__DATABASE".to_string(), "prod_db".to_string()),
        ]);

        let settings =
            Settings::build_with_env(env_source().source(Some(vars))).expect("env override parses");

        assert!(settings.db);
        assert_eq!(settings.loglevel, "WARN");
        assert_eq!(settings.grpc.username, "k8suser");
        assert_eq!(settings.grpc.password, "001234");
        assert_eq!(settings.grpc.timeout, 45);
        assert!(!settings.grpc.accept_invalid_certs);
        assert_eq!(settings.grpc_server.port, "50052");
        assert_eq!(settings.database.password, "dbsecret");
        assert_eq!(settings.database.name, "prod_db");
    }
}
