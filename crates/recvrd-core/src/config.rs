use serde::{Deserialize, Serialize};
use std::{
    fs,
    net::IpAddr,
    path::{Path, PathBuf},
};
use thiserror::Error;

use common_structs::SampleFormat;

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Downloader {
    #[default]
    Ytdlp,
    RustyYtdl,
}

/// Podverse provider configuration.
#[derive(Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct PodverseConfig {
    /// The Podverse API base URL, including the API version.
    pub base_url: Option<String>,
    /// An optional bearer token for the API.
    pub token: Option<String>,
    /// Sync per-track positions with the Podverse queue. The
    /// default is off. Sync also needs a token and a membership.
    pub sync: bool,
}

impl std::fmt::Debug for PodverseConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PodverseConfig")
            .field("base_url", &self.base_url)
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .field("sync", &self.sync)
            .finish()
    }
}

/// Last.fm scrobbling configuration.
#[derive(Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct LastfmConfig {
    /// Send music plays to Last.fm. The default is off.
    pub enabled: bool,
    /// The Last.fm API key.
    pub api_key: Option<String>,
    /// The Last.fm API secret.
    pub api_secret: Option<String>,
    /// The per-user session key from the Last.fm web auth flow.
    pub session_key: Option<String>,
}

impl std::fmt::Debug for LastfmConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LastfmConfig")
            .field("enabled", &self.enabled)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field(
                "api_secret",
                &self.api_secret.as_ref().map(|_| "<redacted>"),
            )
            .field(
                "session_key",
                &self.session_key.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

/// ListenBrainz scrobbling configuration.
#[derive(Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct ListenBrainzConfig {
    /// Send music plays to ListenBrainz. The default is off.
    pub enabled: bool,
    /// The ListenBrainz user token.
    pub token: Option<String>,
}

impl std::fmt::Debug for ListenBrainzConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ListenBrainzConfig")
            .field("enabled", &self.enabled)
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

/// Local-files provider configuration.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct LocalConfig {
    /// The directory to scan for audio files. The provider is hidden
    /// when the directory is empty.
    pub music_dir: Option<PathBuf>,
}

/// The TIDAL audio quality to request. The MVP caps quality at
/// lossless. Hi-res needs segmented DASH playback, which is later
/// work.
#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
pub enum TidalQuality {
    /// AAC at 96 kbit/s.
    #[serde(rename = "LOW", alias = "low")]
    Low,
    /// AAC at 320 kbit/s.
    #[serde(rename = "HIGH", alias = "high")]
    High,
    /// FLAC at CD quality. The default.
    #[default]
    #[serde(rename = "LOSSLESS", alias = "lossless")]
    Lossless,
}

impl TidalQuality {
    /// The quality name the TIDAL API expects.
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Low => "LOW",
            Self::High => "HIGH",
            Self::Lossless => "LOSSLESS",
        }
    }

    /// The next lower quality, for fallback. `None` at the bottom.
    pub const fn lower(&self) -> Option<Self> {
        match self {
            Self::Lossless => Some(Self::High),
            Self::High => Some(Self::Low),
            Self::Low => None,
        }
    }

    /// Parse a quality name. The parse accepts any letter case.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_uppercase().as_str() {
            "LOW" => Some(Self::Low),
            "HIGH" => Some(Self::High),
            "LOSSLESS" => Some(Self::Lossless),
            _ => None,
        }
    }
}

/// TIDAL provider configuration. The user supplies the client
/// credentials. Recvrd ships no default pair. The provider is
/// hidden until both values are set.
#[derive(Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct TidalConfig {
    /// The client ID the user supplies.
    pub client_id: Option<String>,
    /// The client secret the user supplies.
    pub client_secret: Option<String>,
    /// The audio quality to request. The default is lossless.
    pub quality: TidalQuality,
}

impl TidalConfig {
    /// True when the user set both credential values.
    pub fn is_configured(&self) -> bool {
        self.client_id
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty())
            && self
                .client_secret
                .as_deref()
                .is_some_and(|value| !value.trim().is_empty())
    }
}

impl std::fmt::Debug for TidalConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TidalConfig")
            .field("client_id", &self.client_id.as_ref().map(|_| "<redacted>"))
            .field(
                "client_secret",
                &self.client_secret.as_ref().map(|_| "<redacted>"),
            )
            .field("quality", &self.quality)
            .finish()
    }
}

/// Audio output configuration.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct AudioConfig {
    /// The output sample rate in Hz. The default is 48000.
    pub sample_rate: u32,
    /// The output sample format. The default is f32.
    pub format: SampleFormat,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            sample_rate: 48_000,
            format: SampleFormat::F32,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct DaemonConfig {
    /// Bind address for the HTTP API. CLI/env override this.
    pub bind: Option<String>,
    /// Port for the HTTP API. CLI/env override this.
    pub port: Option<u16>,
    /// Explicit headers file. CLI/env override this.
    pub headers: Option<PathBuf>,
    /// Maximum number of parallel downloads.
    pub parallel_downloads: u16,
    pub downloader: Downloader,
    /// Enable MPRIS/D-Bus media controls.
    pub dbus: bool,
    /// Initial volume, 0-100.
    pub initial_volume: u8,
    /// Maximum size of the cover cache in MiB. 0 disables the limit.
    pub cover_cache_mb: u64,
    /// Maximum size of the download cache in MiB. 0 disables the limit.
    pub cache_limit_mb: u64,
    /// Podverse provider configuration.
    pub podverse: PodverseConfig,
    /// Last.fm scrobbling configuration.
    pub lastfm: LastfmConfig,
    /// ListenBrainz scrobbling configuration.
    pub listenbrainz: ListenBrainzConfig,
    /// Audio output configuration.
    pub audio: AudioConfig,
    /// Local-files provider configuration.
    pub local: LocalConfig,
    /// TIDAL provider configuration.
    pub tidal: TidalConfig,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            bind: None,
            port: None,
            headers: None,
            parallel_downloads: 4,
            downloader: Downloader::Ytdlp,
            dbus: true,
            initial_volume: 50,
            cover_cache_mb: 100,
            cache_limit_mb: 10240,
            podverse: PodverseConfig::default(),
            lastfm: LastfmConfig::default(),
            listenbrainz: ListenBrainzConfig::default(),
            audio: AudioConfig::default(),
            local: LocalConfig::default(),
            tidal: TidalConfig::default(),
        }
    }
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed to read config {}: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to parse config {}: {source}", path.display())]
    Parse {
        path: PathBuf,
        #[source]
        source: toml::de::Error,
    },
    #[error("invalid config {}: {message}", path.display())]
    Invalid { path: PathBuf, message: String },
}

/// Check whether a bind address stays on loopback.
///
/// The daemon API has no authentication, so only a loopback bind keeps
/// control of playback and playlists local. `localhost` counts as loopback.
/// Any other value, including a value that is not an IP address, does not.
pub fn is_loopback_bind(bind: &str) -> bool {
    if bind == "localhost" {
        return true;
    }
    bind.parse::<IpAddr>()
        .map(|address| address.is_loopback())
        .unwrap_or(false)
}

impl DaemonConfig {
    /// Load and validate a config file. Parse and validation errors are fatal.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = fs::read_to_string(path).map_err(|source| ConfigError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        let config: Self = toml::from_str(&text).map_err(|source| ConfigError::Parse {
            path: path.to_path_buf(),
            source,
        })?;
        config.validate(path)?;
        Ok(config)
    }

    /// Load a config file, using defaults only when the file does not exist.
    pub fn load_or_default(path: &Path) -> Result<Self, ConfigError> {
        match fs::metadata(path) {
            Ok(_) => Self::load(path),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(source) => Err(ConfigError::Io {
                path: path.to_path_buf(),
                source,
            }),
        }
    }

    fn validate(&self, path: &Path) -> Result<(), ConfigError> {
        if let Some(bind) = &self.bind
            && bind.parse::<IpAddr>().is_err()
        {
            return Err(ConfigError::Invalid {
                path: path.to_path_buf(),
                message: format!("bind must be a valid IP address, got {bind:?}"),
            });
        }
        if self.parallel_downloads == 0 {
            return Err(ConfigError::Invalid {
                path: path.to_path_buf(),
                message: "parallel_downloads must be at least 1".to_string(),
            });
        }
        if self.initial_volume > 100 {
            return Err(ConfigError::Invalid {
                path: path.to_path_buf(),
                message: "initial_volume must be between 0 and 100".to_string(),
            });
        }
        if !(8_000..=384_000).contains(&self.audio.sample_rate) {
            return Err(ConfigError::Invalid {
                path: path.to_path_buf(),
                message: format!(
                    "audio.sample_rate must be between 8000 and 384000, got {}",
                    self.audio.sample_rate
                ),
            });
        }
        if let Some(base_url) = &self.podverse.base_url
            && base_url.trim().is_empty()
        {
            return Err(ConfigError::Invalid {
                path: path.to_path_buf(),
                message: "podverse.base_url must not be empty".to_string(),
            });
        }
        let tidal_id = self
            .tidal
            .client_id
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty());
        let tidal_secret = self
            .tidal
            .client_secret
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty());
        if tidal_id != tidal_secret {
            return Err(ConfigError::Invalid {
                path: path.to_path_buf(),
                message: "tidal.client_id and tidal.client_secret must both be set".to_string(),
            });
        }
        if self
            .local
            .music_dir
            .as_ref()
            .is_some_and(|dir| dir.as_os_str().is_empty())
        {
            return Err(ConfigError::Invalid {
                path: path.to_path_buf(),
                message: "local.music_dir must not be empty".to_string(),
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn defaults_are_sane() {
        let config = DaemonConfig::default();
        assert_eq!(config.parallel_downloads, 4);
        assert_eq!(config.downloader, Downloader::Ytdlp);
        assert!(config.dbus);
        assert_eq!(config.initial_volume, 50);
        assert_eq!(config.cover_cache_mb, 100);
        assert_eq!(config.cache_limit_mb, 10240);
        assert_eq!(config.bind, None);
        assert_eq!(config.port, None);
        assert_eq!(config.headers, None);
        assert_eq!(config.podverse, PodverseConfig::default());
        assert_eq!(config.lastfm, LastfmConfig::default());
        assert_eq!(config.listenbrainz, ListenBrainzConfig::default());
        assert_eq!(config.audio, AudioConfig::default());
    }

    #[test]
    fn loads_valid_config() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            r#"
bind = "0.0.0.0"
port = 9000
headers = "/tmp/headers.txt"
parallel_downloads = 2
downloader = "rusty_ytdl"
dbus = false
initial_volume = 75
cover_cache_mb = 25
cache_limit_mb = 2048

[podverse]
base_url = "https://podverse.example.com/api/v2"
token = "secret"
"#,
        )
        .unwrap();

        let config = DaemonConfig::load(&path).unwrap();
        assert_eq!(config.bind.as_deref(), Some("0.0.0.0"));
        assert_eq!(config.port, Some(9000));
        assert_eq!(config.headers, Some(PathBuf::from("/tmp/headers.txt")));
        assert_eq!(config.parallel_downloads, 2);
        assert_eq!(config.downloader, Downloader::RustyYtdl);
        assert!(!config.dbus);
        assert_eq!(config.initial_volume, 75);
        assert_eq!(config.cover_cache_mb, 25);
        assert_eq!(config.cache_limit_mb, 2048);
        assert_eq!(
            config.podverse.base_url.as_deref(),
            Some("https://podverse.example.com/api/v2")
        );
        assert_eq!(config.podverse.token.as_deref(), Some("secret"));
        assert!(!config.podverse.sync);
        assert!(!format!("{:?}", config.podverse).contains("secret"));
    }

    #[test]
    fn podverse_sync_is_opt_in() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            "[podverse]\nbase_url = \"https://podverse.example.com/api/v2\"\ntoken = \"secret\"\nsync = true\n",
        )
        .unwrap();

        let config = DaemonConfig::load(&path).unwrap();
        assert!(config.podverse.sync);
    }

    #[test]
    fn tidal_needs_both_credentials_and_redacts_them() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            "[tidal]\nclient_id = \"id-value\"\nclient_secret = \"secret-value\"\n",
        )
        .unwrap();
        let config = DaemonConfig::load(&path).unwrap();
        assert!(config.tidal.is_configured());
        assert_eq!(config.tidal.quality, TidalQuality::Lossless);
        let debug = format!("{:?}", config.tidal);
        assert!(!debug.contains("id-value"));
        assert!(!debug.contains("secret-value"));

        fs::write(&path, "[tidal]\nclient_id = \"id-value\"\n").unwrap();
        let error = DaemonConfig::load(&path).unwrap_err();
        assert!(error.to_string().contains("must both be set"), "{error}");

        fs::write(
            &path,
            "[tidal]\nclient_id = \"id\"\nclient_secret = \"secret\"\nquality = \"HIGH\"\n",
        )
        .unwrap();
        let config = DaemonConfig::load(&path).unwrap();
        assert_eq!(config.tidal.quality, TidalQuality::High);
        assert_eq!(
            TidalQuality::parse("lossless"),
            Some(TidalQuality::Lossless)
        );
        assert_eq!(TidalQuality::parse("HI_RES_LOSSLESS"), None);
        assert_eq!(TidalQuality::Lossless.lower(), Some(TidalQuality::High));
        assert_eq!(TidalQuality::Low.lower(), None);
    }

    #[test]
    fn lastfm_is_opt_in_and_redacts_secrets() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            "[lastfm]\nenabled = true\napi_key = \"key-value\"\napi_secret = \"secret-value\"\nsession_key = \"session-value\"\n",
        )
        .unwrap();

        let config = DaemonConfig::load(&path).unwrap();
        assert!(config.lastfm.enabled);
        assert_eq!(config.lastfm.api_key.as_deref(), Some("key-value"));
        let debug = format!("{:?}", config.lastfm);
        assert!(!debug.contains("secret-value"));
        assert!(!debug.contains("session-value"));
        assert!(!debug.contains("key-value"));
    }

    #[test]
    fn listenbrainz_is_opt_in_and_redacts_the_token() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            "[listenbrainz]\nenabled = true\ntoken = \"token-value\"\n",
        )
        .unwrap();

        let config = DaemonConfig::load(&path).unwrap();
        assert!(config.listenbrainz.enabled);
        assert_eq!(config.listenbrainz.token.as_deref(), Some("token-value"));
        assert!(!format!("{:?}", config.listenbrainz).contains("token-value"));
    }

    #[test]
    fn audio_accepts_a_rate_and_format() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "[audio]\nsample_rate = 96000\nformat = \"s24\"\n").unwrap();

        let config = DaemonConfig::load(&path).unwrap();
        assert_eq!(config.audio.sample_rate, 96_000);
        assert_eq!(config.audio.format, SampleFormat::S24);
    }

    #[test]
    fn rejects_an_audio_rate_out_of_range() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "[audio]\nsample_rate = 1000\n").unwrap();

        let error = DaemonConfig::load(&path).unwrap_err();
        assert!(error.to_string().contains("audio.sample_rate"));
    }

    #[test]
    fn local_music_dir_is_optional() {
        let config = DaemonConfig::default();
        assert_eq!(config.local.music_dir, None);

        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "[local]\nmusic_dir = \"/music\"\n").unwrap();
        let config = DaemonConfig::load(&path).unwrap();
        assert_eq!(config.local.music_dir, Some(PathBuf::from("/music")));
    }

    #[test]
    fn missing_file_uses_defaults() {
        let dir = tempdir().unwrap();
        let config = DaemonConfig::load_or_default(&dir.path().join("missing.toml")).unwrap();
        assert_eq!(config, DaemonConfig::default());
    }

    #[test]
    fn parse_errors_include_the_path() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "port = [").unwrap();

        let error = DaemonConfig::load(&path).unwrap_err().to_string();
        assert!(error.contains("config.toml"), "{error}");
        assert!(error.contains("failed to parse"), "{error}");
    }

    #[test]
    fn rejects_invalid_parallel_downloads() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "parallel_downloads = 0").unwrap();

        let error = DaemonConfig::load(&path).unwrap_err().to_string();
        assert!(error.contains("parallel_downloads"), "{error}");
    }

    #[test]
    fn rejects_invalid_volume() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "initial_volume = 101").unwrap();

        let error = DaemonConfig::load(&path).unwrap_err().to_string();
        assert!(error.contains("initial_volume"), "{error}");
    }

    #[test]
    fn rejects_an_empty_podverse_base_url() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "[podverse]\nbase_url = \"  \"").unwrap();

        let error = DaemonConfig::load(&path).unwrap_err().to_string();
        assert!(error.contains("podverse.base_url"), "{error}");
    }

    #[test]
    fn rejects_invalid_bind() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "bind = \"not-an-ip\"").unwrap();

        let error = DaemonConfig::load(&path).unwrap_err().to_string();
        assert!(error.contains("bind"), "{error}");
    }

    #[test]
    fn accepts_ip_binds() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "bind = \"0.0.0.0\"").unwrap();

        let config = DaemonConfig::load(&path).unwrap();
        assert_eq!(config.bind.as_deref(), Some("0.0.0.0"));
    }

    #[test]
    fn loopback_bind_check() {
        assert!(is_loopback_bind("127.0.0.1"));
        assert!(is_loopback_bind("::1"));
        assert!(is_loopback_bind("localhost"));
        assert!(!is_loopback_bind("0.0.0.0"));
        assert!(!is_loopback_bind("192.168.1.2"));
        assert!(!is_loopback_bind("not-an-ip"));
    }
}
