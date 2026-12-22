//! The settings: one struct, built once in `main` from the file, the environment and the flags,
//! and passed down.
//!
//! Nothing else reads the config file or the environment (the logging filter's `RUST_LOG`
//! excepted, see `telemetry.rs`).

use std::fmt;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::ValueEnum;
use figment::Figment;
use figment::providers::{Env, Format, Serialized, Toml};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// The prefix of every setting's environment variable: `CHOREOGRAPHY_LIMITS__SHORT_CHARS`.
const ENV_PREFIX: &str = "CHOREOGRAPHY_";

/// `CHOREOGRAPHY_*` variables that aren't settings: the file's path, which clap reads, and what
/// the ground control hook reads from the agent's environment.
const NOT_SETTINGS: [&str; 4] = ["config", "token", "url", "urgent_tags"];

/// The database's file name, and the path of one in the working directory.
const DB_FILE: &str = "choreography.db";

/// Where the database is when nothing names one and the working directory has none: the same file
/// for `serve` and every `mcp`, wherever each is started. `choreography.db` when the user has no
/// home directory.
pub(crate) fn default_db() -> PathBuf {
    data_dir().map_or_else(|| PathBuf::from(DB_FILE), |data| data.join(DB_FILE))
}

/// choreography's directory among the user's data; `None` without a home directory.
pub(crate) fn data_dir() -> Option<PathBuf> {
    let absolute = |name| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    };
    let home = || std::env::home_dir().filter(|path| path.is_absolute());
    let data = if cfg!(target_os = "macos") {
        home().map(|home| home.join("Library/Application Support"))
    } else if cfg!(windows) {
        absolute("LOCALAPPDATA")
    } else {
        absolute("XDG_DATA_HOME").or_else(|| home().map(|home| home.join(".local/share")))
    };
    data.map(|data| data.join("choreography"))
}

/// A commented `choreography.toml` of every default, written by `config init`. A test keeps it in
/// step with [`Config::default`].
pub(crate) const TEMPLATE: &str = r#"# choreography.toml: every key is optional; these are defaults.
# Uncomment a line to change it. The environment (CHOREOGRAPHY_RETENTION,
# CHOREOGRAPHY_LIMITS__SHORT_CHARS) and the flags of `choreography serve` override this file.

# addr = "127.0.0.1:4790"
# The default db is ./choreography.db when there is one, else choreography/choreography.db in your
# data directory (`choreography config show` prints it).
# db = "board.db"
# retention = "7d"            # "1h", "30d", or "forever"
# log_format = "pretty"       # or "json"

# [limits]
# short_chars = 280
# full_bytes = 65536
# tags_per_message = 8
# tag_chars = 32
# recipients = 32
# status_entries = 10
# status_entry_chars = 200
# followed_tags = 64

# [rate_limit]
# per_member_per_second = 10
# per_member_burst = 50
"#;

/// Everything `choreography serve` is set by. Each field has a default, so a key left out of
/// every layer keeps it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Config {
    /// Where to listen.
    pub(crate) addr: SocketAddr,
    /// The SQLite file.
    pub(crate) db: PathBuf,
    /// How long messages are kept.
    pub(crate) retention: Retention,
    /// How the activity log is written to stdout.
    pub(crate) log_format: LogFormat,
    pub(crate) limits: Limits,
    pub(crate) rate_limit: RateLimit,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 4790)),
            db: default_db(),
            retention: Retention::default(),
            log_format: LogFormat::default(),
            limits: Limits::default(),
            rate_limit: RateLimit::default(),
        }
    }
}

/// Size limits, from spec section 13.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Limits {
    pub(crate) short_chars: usize,
    pub(crate) full_bytes: usize,
    pub(crate) tags_per_message: usize,
    pub(crate) tag_chars: usize,
    pub(crate) recipients: usize,
    pub(crate) status_entries: usize,
    pub(crate) status_entry_chars: usize,
    pub(crate) followed_tags: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            short_chars: 280,
            full_bytes: 64 * 1024,
            tags_per_message: 8,
            tag_chars: 32,
            recipients: 32,
            status_entries: 10,
            status_entry_chars: 200,
            followed_tags: 64,
        }
    }
}

/// Requests per member.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct RateLimit {
    pub(crate) per_member_per_second: u32,
    pub(crate) per_member_burst: u32,
}

impl Default for RateLimit {
    fn default() -> Self {
        Self {
            per_member_per_second: 10,
            per_member_burst: 50,
        }
    }
}

/// How the activity log looks.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub(crate) enum LogFormat {
    /// Readable lines, in colour on a terminal.
    #[default]
    Pretty,
    /// One JSON object per line.
    Json,
}

/// How long messages are kept: `forever`, or a duration written as a number and a unit
/// (`s`, `m`, `h` or `d`), such as `1h`, `7d` or `30d`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Retention {
    Forever,
    For(Duration),
}

impl Default for Retention {
    fn default() -> Self {
        Self::For(Duration::from_hours(7 * 24))
    }
}

/// The units a retention can be written in, largest first, and their length in seconds.
const UNITS: [(char, u64); 4] = [('d', 86_400), ('h', 3_600), ('m', 60), ('s', 1)];

impl FromStr for Retention {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        if text == "forever" {
            return Ok(Self::Forever);
        }
        let bad = || format!("`{text}` isn't `forever` or a duration like `1h`, `7d` or `30d`");
        let unit = text.chars().last().ok_or_else(bad)?;
        let (_, seconds) = UNITS
            .iter()
            .find(|(name, _)| *name == unit)
            .ok_or_else(bad)?;
        let count = &text[..text.len() - unit.len_utf8()];
        // Only digits: no sign, no spaces, no `1_0`.
        if count.is_empty() || !count.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(bad());
        }
        let count: u64 = count.parse().map_err(|_| bad())?;
        let seconds = count.checked_mul(*seconds).ok_or_else(bad)?;
        if seconds == 0 {
            return Err(format!(
                "`{text}` would keep nothing; use a duration above zero"
            ));
        }
        Ok(Self::For(Duration::from_secs(seconds)))
    }
}

impl fmt::Display for Retention {
    /// The text it parses from, in the largest unit that divides it evenly.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self::For(duration) = self else {
            return f.write_str("forever");
        };
        let seconds = duration.as_secs();
        let (name, unit) = UNITS
            .iter()
            .find(|(_, unit)| seconds % unit == 0)
            .expect("every whole number of seconds divides by one");
        write!(f, "{}{name}", seconds / unit)
    }
}

impl Serialize for Retention {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Retention {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

impl Config {
    /// The settings `serve` runs with: the defaults, then the file at `path` (a missing file is
    /// fine), then `CHOREOGRAPHY_*` variables, then the flags that were given. When none of them
    /// names a database, `./choreography.db` is used if it is there, else [`default_db`].
    pub(crate) fn load(path: &Path, flags: &impl Serialize) -> Result<Self> {
        let figment = layers(Some(path), flags);
        let named = figment.find_value("db").is_ok();
        let mut config: Self = figment.extract().context("reading the configuration")?;
        if !named && Path::new(DB_FILE).exists() {
            config.db = PathBuf::from(DB_FILE);
        }
        Ok(config)
    }

    /// The settings of `mcp`, which starts in whatever project an agent works on and so takes
    /// nothing from there: the file at `path` only when one was named, else the one in
    /// [`data_dir`]. Also the database the environment or a flag asks for.
    pub(crate) fn load_for_mcp(
        path: Option<&Path>,
        flags: &impl Serialize,
    ) -> Result<(Self, Option<PathBuf>)> {
        let own = data_dir().map(|data| data.join("choreography.toml"));
        let config = layers(path.or(own.as_deref()), flags)
            .extract()
            .context("reading the configuration")?;
        let asked = layers(None, flags).extract_inner::<PathBuf>("db").ok();
        Ok((config, asked))
    }
}

/// The file, the environment and the flags, later ones winning. The defaults are `Config`'s own.
fn layers(path: Option<&Path>, flags: &impl Serialize) -> Figment {
    let mut figment = Figment::new();
    // figment 0.10.19's `file_exact` fails on a missing file, so a file that isn't there is left
    // out here instead. Not `Toml::file`: for a relative path it also searches every parent
    // directory, which could read another file than the one `config path` prints.
    if let Some(path) = path
        && path.exists()
    {
        figment = figment.merge(Toml::file_exact(path));
    }
    figment
        .merge(Env::prefixed(ENV_PREFIX).split("__").ignore(&NOT_SETTINGS))
        .merge(Serialized::defaults(flags))
}

#[cfg(test)]
#[expect(
    clippy::result_large_err,
    reason = "figment's `Jail` closures return its own large error type"
)]
mod tests {
    use std::collections::BTreeSet;

    use figment::Jail;

    use super::{Config, LogFormat, Retention, TEMPLATE};
    use crate::cli::ServeFlags;

    fn retention(text: &str) -> Result<Retention, String> {
        text.parse()
    }

    fn load() -> anyhow::Result<Config> {
        Config::load("choreography.toml".as_ref(), &ServeFlags::default())
    }

    #[test]
    fn retention_reads_forever_and_durations_in_each_unit() {
        assert_eq!(retention("forever"), Ok(Retention::Forever));
        for (text, seconds) in [("90s", 90), ("5m", 300), ("1h", 3_600), ("30d", 2_592_000)] {
            let expected = Retention::For(std::time::Duration::from_secs(seconds));
            assert_eq!(retention(text), Ok(expected), "{text}");
        }
    }

    #[test]
    fn retention_refuses_what_is_not_a_duration() {
        for text in [
            "", "d", "7", "7 d", "-7d", "+7d", "7w", "1.5h", "0d", "Forever", "1_0d",
        ] {
            assert!(retention(text).is_err(), "`{text}` should be refused");
        }
        let overflow = format!("{}d", u64::MAX);
        assert!(retention(&overflow).is_err());
    }

    #[test]
    fn retention_is_written_back_as_the_text_it_came_from() {
        for text in ["forever", "1h", "7d", "30d", "5m", "90s"] {
            assert_eq!(retention(text).unwrap().to_string(), text);
        }
        // Written in a smaller unit, it comes back in the largest one that divides it.
        assert_eq!(retention("168h").unwrap().to_string(), "7d");
        assert_eq!(retention("60m").unwrap().to_string(), "1h");
    }

    /// The template with every setting uncommented, its prose dropped.
    fn uncommented() -> String {
        TEMPLATE
            .lines()
            .filter_map(|line| line.strip_prefix("# "))
            .filter(|line| {
                let key = line.split(" = ").next().unwrap_or_default();
                line.starts_with('[')
                    || (line.contains(" = ")
                        && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
            })
            .map(|line| line.split("  #").next().unwrap_or(line))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn keys(table: &toml::Table, prefix: &str, into: &mut BTreeSet<String>) {
        for (key, value) in table {
            match value {
                toml::Value::Table(inner) => keys(inner, &format!("{prefix}{key}."), into),
                _ => {
                    into.insert(format!("{prefix}{key}"));
                }
            }
        }
    }

    #[test]
    fn the_template_holds_every_default_and_nothing_else() {
        let mut from_template: toml::Table = toml::from_str(&uncommented()).unwrap();
        let from_defaults = toml::Table::try_from(Config::default()).unwrap();
        let (mut template_keys, mut default_keys) = (BTreeSet::new(), BTreeSet::new());
        keys(&from_template, "", &mut template_keys);
        keys(&from_defaults, "", &mut default_keys);
        assert_eq!(template_keys, default_keys);
        // `db`'s default depends on the machine, so the template shows an example.
        from_template.remove("db");
        let mut from_defaults = from_defaults;
        from_defaults.remove("db");
        assert_eq!(from_template, from_defaults);
    }

    #[test]
    fn with_nothing_set_the_defaults_apply() {
        Jail::expect_with(|_| {
            assert_eq!(load().unwrap(), Config::default());
            Ok(())
        });
    }

    #[test]
    fn the_file_beats_the_default() {
        Jail::expect_with(|jail| {
            jail.create_file(
                "choreography.toml",
                "retention = \"30d\"\n[limits]\nshort_chars = 100\n",
            )?;
            let config = load().unwrap();
            assert_eq!(config.retention.to_string(), "30d");
            assert_eq!(config.limits.short_chars, 100);
            // A key the file leaves out keeps its default, even inside the same table.
            assert_eq!(
                config.limits.full_bytes,
                Config::default().limits.full_bytes
            );
            Ok(())
        });
    }

    #[test]
    fn a_file_in_a_parent_directory_is_not_read() {
        Jail::expect_with(|jail| {
            jail.create_file("choreography.toml", "retention = \"30d\"\n")?;
            jail.create_dir("board")?;
            std::env::set_current_dir(jail.directory().join("board")).map_err(|e| e.to_string())?;
            assert_eq!(load().unwrap(), Config::default());
            Ok(())
        });
    }

    #[test]
    fn an_environment_variable_beats_the_file() {
        Jail::expect_with(|jail| {
            jail.create_file("choreography.toml", "retention = \"30d\"\n")?;
            jail.set_env("CHOREOGRAPHY_RETENTION", "1h");
            assert_eq!(load().unwrap().retention.to_string(), "1h");
            Ok(())
        });
    }

    #[test]
    fn a_flag_beats_an_environment_variable() {
        Jail::expect_with(|jail| {
            jail.set_env("CHOREOGRAPHY_RETENTION", "1h");
            jail.set_env("CHOREOGRAPHY_LOG_FORMAT", "json");
            let flags = ServeFlags {
                retention: Some(Retention::Forever),
                ..ServeFlags::default()
            };
            let config = Config::load("choreography.toml".as_ref(), &flags).unwrap();
            assert_eq!(config.retention, Retention::Forever);
            // A flag that wasn't given leaves the layer below alone.
            assert_eq!(config.log_format, LogFormat::Json);
            Ok(())
        });
    }

    #[test]
    fn a_nested_environment_variable_lands_on_its_own_key() {
        Jail::expect_with(|jail| {
            jail.set_env("CHOREOGRAPHY_LIMITS__SHORT_CHARS", "99");
            let config = load().unwrap();
            assert_eq!(config.limits.short_chars, 99);
            assert_eq!(config.limits.tag_chars, 32);
            Ok(())
        });
    }

    #[test]
    fn a_database_in_the_working_directory_is_used_only_when_none_is_named() {
        Jail::expect_with(|jail| {
            assert_eq!(load().unwrap().db, super::default_db());
            jail.create_file("choreography.db", "")?;
            assert_eq!(load().unwrap().db.as_os_str(), "choreography.db");
            jail.set_env("CHOREOGRAPHY_DB", "other.db");
            assert_eq!(load().unwrap().db.as_os_str(), "other.db");
            Ok(())
        });
    }

    #[test]
    fn the_hooks_variables_are_not_settings() {
        Jail::expect_with(|jail| {
            jail.set_env("CHOREOGRAPHY_TOKEN", "chg_x");
            jail.set_env("CHOREOGRAPHY_URL", "http://127.0.0.1:1/mcp");
            jail.set_env("CHOREOGRAPHY_URGENT_TAGS", "urgent");
            assert!(load().is_ok());
            Ok(())
        });
    }

    #[test]
    fn the_config_variable_names_the_file_and_is_not_a_setting() {
        Jail::expect_with(|jail| {
            jail.set_env("CHOREOGRAPHY_CONFIG", "elsewhere.toml");
            assert!(load().is_ok());
            Ok(())
        });
    }

    #[test]
    fn an_unknown_key_in_the_file_is_refused_and_named() {
        Jail::expect_with(|jail| {
            jail.create_file(
                "choreography.toml",
                "retention = \"7d\"\nretenshun = \"1h\"\n",
            )?;
            let message = format!("{:#}", load().unwrap_err());
            assert!(message.contains("retenshun"), "{message}");
            assert!(message.contains("choreography.toml"), "{message}");
            Ok(())
        });
    }

    #[test]
    fn a_bad_value_names_its_key_and_its_source() {
        Jail::expect_with(|jail| {
            jail.set_env("CHOREOGRAPHY_RETENTION", "soon");
            let message = format!("{:#}", load().unwrap_err());
            assert!(message.contains("RETENTION"), "{message}");
            assert!(message.contains("environment variable"), "{message}");
            Ok(())
        });
    }
}
