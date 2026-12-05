use std::path::Path;

use anyhow::{Context, Result};
use serde::Deserialize;

/// Top-level `config.yaml`. Keys match the Go version so existing files keep working;
/// the old `ext` fields are ignored.
#[derive(Deserialize)]
pub struct Config {
    #[serde(default)]
    pub icann: IcannConfig,
    #[serde(default)]
    pub nrdlist: NrdList,
    pub database: DatabaseConfig,
    #[serde(default)]
    pub api: ApiConfig,
}

#[derive(Default, Deserialize)]
pub struct IcannConfig {
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
}

#[derive(Default, Deserialize)]
pub struct NrdList {
    #[serde(default)]
    pub phase1: SourceConfig,
    #[serde(default)]
    pub phase2: SourceConfig,
    #[serde(default)]
    pub phase3: SourceConfig,
    #[serde(default)]
    pub phase4: SourceConfig,
}

#[derive(Default, Deserialize)]
pub struct SourceConfig {
    /// URL template; `{args}` is replaced by the per-file argument, otherwise the argument is appended.
    #[serde(default)]
    url: Option<String>,
}

impl SourceConfig {
    /// The configured URL, or `None` when the source is left blank.
    pub fn url(&self) -> Option<&str> {
        self.url.as_deref().map(str::trim).filter(|u| !u.is_empty())
    }
}

#[derive(Deserialize)]
pub struct DatabaseConfig {
    pub host: String,
    pub port: u16,
    pub user: String,
    #[serde(default)]
    pub password: String,
    pub dbname: String,
    #[serde(default = "default_sslmode")]
    pub sslmode: String,
}

fn default_sslmode() -> String {
    "prefer".to_owned()
}

#[derive(Default, Deserialize)]
pub struct ApiConfig {
    /// When set, `/api/*` requires `Authorization: Bearer <token>`.
    #[serde(default)]
    token: Option<String>,
}

impl ApiConfig {
    pub fn token(&self) -> Option<&str> {
        self.token.as_deref().filter(|t| !t.is_empty())
    }
}

pub fn load(path: &Path) -> Result<Config> {
    let data = std::fs::read_to_string(path)
        .with_context(|| format!("reading config {}", path.display()))?;
    serde_yaml::from_str(&data).with_context(|| format!("parsing config {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_go_era_config_with_blank_urls_and_ext() {
        let cfg: Config = serde_yaml::from_str(
            r#"
icann:
  username: "u@example.com"
  password: "p"
nrdlist:
  phase1:
    url:
    ext: ".zip"
  phase4:
    url: "https://example.com/{args}"
    ext: ".txt"
database:
  host: localhost
  port: 5432
  user: postgres
  password: pw
  dbname: nrd
  sslmode: disable
"#,
        )
        .unwrap();
        assert_eq!(cfg.nrdlist.phase1.url(), None);
        assert_eq!(cfg.nrdlist.phase2.url(), None);
        assert_eq!(cfg.nrdlist.phase4.url(), Some("https://example.com/{args}"));
        assert_eq!(cfg.database.sslmode, "disable");
        assert_eq!(cfg.api.token(), None);
    }
}
