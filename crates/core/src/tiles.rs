//! Map tile proxy.
//!
//! The page asks *us* for `/tiles/{z}/{x}/{y}`; we fetch from the provider
//! with the configured User-Agent and API key. The key therefore never reaches
//! the webview or browser, and we can satisfy a key's User-Agent restriction
//! (which a page can't, since browsers won't let it set User-Agent).
//!
//! Provider: MapTiler when a key is configured (see `.env.example`), otherwise
//! OpenStreetMap's public tiles.

use std::collections::HashMap;
use std::sync::Mutex;

use anyhow::{Context, Result, bail};
use axum::body::Bytes;
use serde::Serialize;

/// Built-in configuration from `.env` / CI at build time (see build.rs).
const BUILD_KEY: Option<&str> = option_env!("IMHP_BUILD_MAPTILER_KEY");
const BUILD_USER_AGENT: Option<&str> = option_env!("IMHP_BUILD_MAPTILER_USER_AGENT");
const BUILD_MAP: Option<&str> = option_env!("IMHP_BUILD_MAPTILER_MAP");

const DEFAULT_MAP: &str = "streets-v2";
const DEFAULT_USER_AGENT: &str = concat!("imhp/", env!("CARGO_PKG_VERSION"));

/// Tiles kept in memory (256 px PNGs are ~10-40 KB, so this is ≲ 60 MB worst case).
const CACHE_TILES: usize = 1500;

#[derive(Debug, Clone)]
enum Provider {
    MapTiler { key: String, map: String },
    Osm,
}

#[derive(Debug, Clone, Serialize)]
pub struct TileInfo {
    pub provider: &'static str,
    /// HTML attribution the provider requires on the map.
    pub attribution: &'static str,
    pub max_zoom: u8,
}

pub struct Tile {
    pub bytes: Bytes,
    pub content_type: String,
}

pub struct Tiles {
    provider: Provider,
    client: reqwest::Client,
    cache: Mutex<Cache>,
}

/// Runtime env var, else the build-time value; empty strings count as unset.
fn setting(runtime: &str, build: Option<&'static str>) -> Option<String> {
    std::env::var(runtime).ok().or(build.map(str::to_owned)).map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
}

impl Tiles {
    /// Reads configuration: `IMHP_MAPTILER_*` at run time override build-time values.
    pub fn from_env() -> Result<Self> {
        let key = setting("IMHP_MAPTILER_KEY", BUILD_KEY);
        let user_agent = setting("IMHP_MAPTILER_USER_AGENT", BUILD_USER_AGENT).unwrap_or(DEFAULT_USER_AGENT.into());
        let map = setting("IMHP_MAPTILER_MAP", BUILD_MAP).unwrap_or(DEFAULT_MAP.into());
        Self::new(key, &user_agent, &map)
    }

    fn new(key: Option<String>, user_agent: &str, map: &str) -> Result<Self> {
        let provider = match key {
            Some(key) => {
                if !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
                    bail!("IMHP_MAPTILER_KEY contains unexpected characters");
                }
                if !(map.len() <= 64 && map.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')) {
                    bail!("IMHP_MAPTILER_MAP must be a style id like `streets-v2`");
                }
                Provider::MapTiler { key, map: map.to_owned() }
            }
            None => Provider::Osm,
        };
        let client = reqwest::Client::builder()
            .https_only(true)
            .user_agent(user_agent)
            .timeout(std::time::Duration::from_secs(15))
            .build()
            .context("building tile HTTP client (is IMHP_MAPTILER_USER_AGENT a valid header value?)")?;
        Ok(Self { provider, client, cache: Mutex::new(Cache::default()) })
    }

    pub fn provider_name(&self) -> &'static str {
        match self.provider {
            Provider::MapTiler { .. } => "MapTiler",
            Provider::Osm => "OpenStreetMap (no MapTiler key configured)",
        }
    }

    pub fn info(&self) -> TileInfo {
        match self.provider {
            Provider::MapTiler { .. } => TileInfo {
                provider: "maptiler",
                attribution: r#"<a href="https://www.maptiler.com/copyright/" target="_blank" rel="noopener">&copy; MapTiler</a> <a href="https://www.openstreetmap.org/copyright" target="_blank" rel="noopener">&copy; OpenStreetMap contributors</a>"#,
                max_zoom: 20,
            },
            Provider::Osm => TileInfo {
                provider: "osm",
                attribution: r#"&copy; <a href="https://www.openstreetmap.org/copyright" target="_blank" rel="noopener">OpenStreetMap</a> contributors"#,
                max_zoom: 19,
            },
        }
    }

    pub async fn get(&self, z: u8, x: u32, y: u32) -> Result<Tile> {
        validate(z, x, y, self.info().max_zoom)?;
        if let Some(t) = self.cache.lock().unwrap_or_else(|e| e.into_inner()).get(z, x, y) {
            return Ok(t);
        }
        let mut url = match &self.provider {
            Provider::MapTiler { map, .. } => {
                reqwest::Url::parse(&format!("https://api.maptiler.com/maps/{map}/256/{z}/{x}/{y}.png"))?
            }
            Provider::Osm => reqwest::Url::parse(&format!("https://tile.openstreetmap.org/{z}/{x}/{y}.png"))?,
        };
        if let Provider::MapTiler { key, .. } = &self.provider {
            url.query_pairs_mut().append_pair("key", key);
        }
        // `without_url` keeps the key out of error messages and logs.
        let res = self.client.get(url).send().await.map_err(|e| e.without_url())?;
        let status = res.status();
        if !status.is_success() {
            bail!("tile provider returned {status}");
        }
        let content_type = res
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .filter(|ct| ct.starts_with("image/"))
            .unwrap_or("image/png")
            .to_owned();
        let bytes = res.bytes().await.map_err(|e| e.without_url())?;
        let tile = Tile { bytes, content_type };
        self.cache.lock().unwrap_or_else(|e| e.into_inner()).put(z, x, y, &tile);
        Ok(tile)
    }
}

pub(crate) fn validate(z: u8, x: u32, y: u32, max_zoom: u8) -> Result<()> {
    if z > max_zoom {
        bail!("zoom {z} out of range");
    }
    let n = 1u64 << z;
    if u64::from(x) >= n || u64::from(y) >= n {
        bail!("tile {z}/{x}/{y} out of range");
    }
    Ok(())
}

/// Small LRU keyed by tile coordinate.
#[derive(Default)]
struct Cache {
    map: HashMap<(u8, u32, u32), (Bytes, String, u64)>,
    clock: u64,
}

impl Cache {
    fn get(&mut self, z: u8, x: u32, y: u32) -> Option<Tile> {
        self.clock += 1;
        let clock = self.clock;
        self.map.get_mut(&(z, x, y)).map(|(b, ct, used)| {
            *used = clock;
            Tile { bytes: b.clone(), content_type: ct.clone() }
        })
    }

    fn put(&mut self, z: u8, x: u32, y: u32, t: &Tile) {
        if self.map.len() >= CACHE_TILES
            && let Some(oldest) = self.map.iter().min_by_key(|(_, (_, _, used))| *used).map(|(k, _)| *k)
        {
            self.map.remove(&oldest);
        }
        self.clock += 1;
        self.map.insert((z, x, y), (t.bytes.clone(), t.content_type.clone(), self.clock));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_tile_coordinates() {
        assert!(validate(0, 0, 0, 19).is_ok());
        assert!(validate(2, 3, 3, 19).is_ok());
        assert!(validate(2, 4, 0, 19).is_err());
        assert!(validate(20, 0, 0, 19).is_err());
    }

    #[test]
    fn rejects_suspicious_config() {
        assert!(Tiles::new(Some("abc&x=1".into()), "ua", "streets-v2").is_err());
        assert!(Tiles::new(Some("abc".into()), "ua", "../evil").is_err());
        assert!(Tiles::new(Some("abc".into()), "bad\nua", "streets-v2").is_err());
        assert!(matches!(Tiles::new(None, "ua", "x").unwrap().provider, Provider::Osm));
    }

    #[test]
    fn cache_evicts_least_recently_used() {
        let mut c = Cache::default();
        let t = Tile { bytes: Bytes::from_static(b"x"), content_type: "image/png".into() };
        for i in 0..CACHE_TILES as u32 {
            c.put(19, i, 0, &t);
        }
        assert!(c.get(19, 0, 0).is_some()); // touch the oldest
        c.put(19, 999_999, 0, &t); // evicts (19, 1, 0) instead
        assert!(c.get(19, 0, 0).is_some());
        assert!(c.get(19, 1, 0).is_none());
        assert_eq!(c.map.len(), CACHE_TILES);
    }
}
