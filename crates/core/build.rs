//! Bakes the (optional) MapTiler configuration into the binary at build time.
//!
//! Values come from, in priority order:
//!   1. environment variables (e.g. CI secrets), then
//!   2. a git-ignored `.env` file at the workspace root.
//!
//! Nothing here is ever printed. If no key is configured the app still builds
//! and falls back to OpenStreetMap tiles.

use std::collections::HashMap;
use std::path::PathBuf;

const KEYS: &[&str] = &["IMHP_MAPTILER_KEY", "IMHP_MAPTILER_USER_AGENT", "IMHP_MAPTILER_MAP"];

fn main() {
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("cargo sets this"));
    let dotenv = manifest.join("../../.env");
    println!("cargo:rerun-if-changed={}", dotenv.display());

    let file_vars = std::fs::read_to_string(&dotenv).map(|s| parse_dotenv(&s)).unwrap_or_default();

    for key in KEYS {
        println!("cargo:rerun-if-env-changed={key}");
        let value = std::env::var(key).ok().filter(|v| !v.is_empty()).or_else(|| file_vars.get(*key).cloned());
        if let Some(v) = value {
            // Exposed to the crate as `option_env!("IMHP_BUILD_...")`.
            println!("cargo:rustc-env=IMHP_BUILD_{}={v}", key.trim_start_matches("IMHP_"));
        }
    }
}

/// Minimal `.env` parser: `KEY=value` lines, `#` comments, optional quotes.
fn parse_dotenv(s: &str) -> HashMap<String, String> {
    s.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| {
            let l = l.strip_prefix("export ").unwrap_or(l);
            let (k, v) = l.split_once('=')?;
            let v = v.trim();
            let v = v
                .strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
                .or_else(|| v.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
                .unwrap_or(v);
            Some((k.trim().to_owned(), v.to_owned()))
        })
        .collect()
}
