//! Settings, all from `BLOODBOX_*` environment variables.

use std::env;
use std::fmt::Display;
use std::fs;
use std::num::NonZeroU16;
use std::path::PathBuf;
use std::str::FromStr;
use std::thread::available_parallelism;

use crate::api::ApiKey;
use crate::public_url::PublicUrl;
use crate::sandboxes::Limits;

pub struct Config {
    pub key: ApiKey,
    pub port: u16,
    pub db_path: PathBuf,
    pub backend: String,
    /// The static agent binary that is mounted into Docker sandboxes.
    pub agent_path: PathBuf,
    /// Holds the kernel, the images and the disks of running microVMs.
    pub data_dir: PathBuf,
    pub limits: Limits,
    /// Where the website is opened from other machines.
    pub public_url: Option<PublicUrl>,
    /// Shared ports get addresses below this one.
    pub preview_url: PublicUrl,
}

impl Config {
    /// # Errors
    /// Fails with a readable message if a setting is missing or invalid.
    pub fn from_env() -> Result<Self, String> {
        let key = env::var("BLOODBOX_API_KEY")
            .ok()
            .and_then(|key| ApiKey::new(&key))
            .ok_or("set BLOODBOX_API_KEY to at least 32 visible ASCII characters, with no spaces or line breaks")?;
        let host_cpus =
            available_parallelism().map_or(1, |count| u32::try_from(count.get()).unwrap_or(1));
        let port = setting("BLOODBOX_PORT", NonZeroU16::MIN.saturating_add(8079))?.get();
        let public_url = url("BLOODBOX_PUBLIC_URL")?;
        let preview_url = match url("BLOODBOX_PREVIEW_URL")? {
            Some(url) => url,
            // Browsers send all names below `localhost` to this machine.
            None => format!("http://preview.localhost:{port}").parse()?,
        };
        if !preview_url.is_private() {
            return Err("BLOODBOX_PREVIEW_URL: must start with https://, or the secret links could be read \
                        on the way"
                .into());
        }
        if public_url
            .as_ref()
            .is_some_and(|panel| panel.is_below(&preview_url))
        {
            return Err(
                "BLOODBOX_PREVIEW_URL: must not contain BLOODBOX_PUBLIC_URL, because sandboxes \
                        could then pretend to be the control panel"
                    .into(),
            );
        }
        let cpus = setting("BLOODBOX_CPUS", host_cpus)?;
        let memory_mb = setting("BLOODBOX_MEMORY_MB", memory_mb("MemTotal").unwrap_or(8192))?;
        Ok(Self {
            key,
            public_url,
            preview_url,
            port,
            db_path: env::var_os("BLOODBOX_DB").map_or_else(|| "bloodbox.db".into(), PathBuf::from),
            backend: setting("BLOODBOX_BACKEND", "fake".to_owned())?,
            agent_path: setting(
                "BLOODBOX_AGENT",
                PathBuf::from("/usr/local/bin/bloodbox-agent"),
            )?,
            data_dir: setting("BLOODBOX_DATA", PathBuf::from("/var/lib/bloodbox"))?,
            limits: Limits {
                max_sandboxes: setting("BLOODBOX_MAX_SANDBOXES", 5)?,
                cpus: oversold(cpus, ratio("BLOODBOX_CPU_OVERSELL", 4.0)?),
                memory_mb: oversold(memory_mb, ratio("BLOODBOX_MEMORY_OVERSELL", 1.5)?),
                min_free_memory_mb: setting("BLOODBOX_MIN_FREE_MEMORY_MB", 512)?,
                max_saved: setting("BLOODBOX_MAX_SAVED", 10)?,
            },
        })
    }
}

fn url(name: &str) -> Result<Option<PublicUrl>, String> {
    match env::var(name) {
        Ok(url) if url.is_empty() => Ok(None),
        Ok(url) => {
            let parsed = url.parse().map_err(|error| format!("{name}: {error}"))?;
            Ok(Some(parsed))
        }
        Err(env::VarError::NotPresent) => Ok(None),
        Err(error) => Err(format!("{name}: {error}")),
    }
}

fn setting<T: FromStr<Err: Display>>(name: &str, default: T) -> Result<T, String> {
    match env::var(name) {
        Ok(value) => value.parse().map_err(|error| format!("{name}: {error}")),
        Err(env::VarError::NotPresent) => Ok(default),
        Err(error) => Err(format!("{name}: {error}")),
    }
}

fn ratio(name: &str, default: f64) -> Result<f64, String> {
    let ratio = setting(name, default)?;
    if (1.0..=100.0).contains(&ratio) {
        Ok(ratio)
    } else {
        Err(format!("{name}: must be from 1 (no overselling) to 100"))
    }
}

/// How much can be promised to sandboxes when the server really has `amount`.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // The cast stops at the limits of u32.
fn oversold(amount: u32, ratio: f64) -> u32 {
    (f64::from(amount) * ratio) as u32
}

/// Reads a line of `/proc/meminfo`. Returns `None` on systems without it.
pub(crate) fn memory_mb(field: &str) -> Option<u32> {
    parse_memory_mb(&fs::read_to_string("/proc/meminfo").ok()?, field)
}

fn parse_memory_mb(meminfo: &str, field: &str) -> Option<u32> {
    let line = meminfo
        .lines()
        .find_map(|line| line.strip_prefix(field)?.strip_prefix(':'))?;
    let kilobytes: u64 = line.trim().strip_suffix(" kB")?.parse().ok()?;
    u32::try_from(kilobytes / 1024).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overselling_multiplies_and_rounds_down() {
        assert_eq!(oversold(4, 4.0), 16);
        assert_eq!(oversold(7, 1.5), 10);
        assert_eq!(oversold(u32::MAX, 100.0), u32::MAX);
    }

    #[test]
    fn memory_is_read_from_the_right_line() {
        let meminfo =
            "MemTotal:       16384000 kB\nMemFree:  1024 kB\nMemAvailable:    2048000 kB\n";
        assert_eq!(parse_memory_mb(meminfo, "MemAvailable"), Some(2000));
        assert_eq!(parse_memory_mb(meminfo, "MemTotal"), Some(16000));
        assert_eq!(parse_memory_mb(meminfo, "Mem"), None);
    }
}
