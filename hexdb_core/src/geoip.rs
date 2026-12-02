// HexDB Core IP to location: where a client address is, looked up on this hex
//
// Two databases in MaxMind's `.mmdb` format: a city database (country, region, city,
// coordinates) and an ASN database (the network: an ISP, a cloud provider, a VPN). By
// default each hex downloads DB-IP's free "IP to City Lite" and "IP to ASN Lite" (CC BY
// 4.0, https://db-ip.com) into `<data>/geoip/` and again each month; `geoip.city_database`
// and `geoip.asn_database` name files to use instead (MaxMind GeoLite2 works too), for
// hexes without internet access. Lookups never leave the hex, so no third party sees the
// addresses. Private, loopback and link-local addresses are `local`.
//
// The files are memory-mapped, so a 130 MB city database costs page cache, not heap.

use crate::config::GeoipConfig;
use anyhow::{anyhow, Context, Result};
use maxminddb::{Mmap, Reader};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime};

/// How old a downloaded database may get before a newer one is fetched.
const MAX_AGE: Duration = Duration::from_secs(32 * 86_400);
/// How often the age is checked.
pub const CHECK_EVERY: Duration = Duration::from_secs(86_400);

/// Where an address is. Empty fields aren't known.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Location {
    /// ISO 3166 code, e.g. `US`; `local` for a private or loopback address.
    #[serde(default)]
    pub country: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub country_name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub region: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub city: String,
    /// Rounded to 0.1 degree (about 10 km): enough for a map, not a street.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latitude: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub longitude: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asn: Option<u32>,
    /// The network's owner: an ISP, a cloud provider, a VPN.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub org: String,
}

#[derive(Deserialize)]
struct Named {
    iso_code: Option<String>,
    names: Option<BTreeMap<String, String>>,
}

impl Named {
    fn english(&self) -> String {
        self.names.as_ref().and_then(|n| n.get("en").cloned()).unwrap_or_default()
    }
}

#[derive(Deserialize)]
struct Coordinates {
    latitude: Option<f64>,
    longitude: Option<f64>,
}

#[derive(Deserialize)]
struct CityRecord {
    country: Option<Named>,
    subdivisions: Option<Vec<Named>>,
    city: Option<Named>,
    location: Option<Coordinates>,
}

#[derive(Deserialize)]
struct AsnRecord {
    autonomous_system_number: Option<u32>,
    autonomous_system_organization: Option<String>,
}

#[derive(Default)]
pub struct GeoIp {
    city: RwLock<Option<Arc<Reader<Mmap>>>>,
    asn: RwLock<Option<Arc<Reader<Mmap>>>>,
}

/// True for addresses that don't say where anyone is.
pub fn is_local(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_private() || v4.is_loopback() || v4.is_link_local() || v4.is_unspecified() || v4.octets()[0] == 100 && (v4.octets()[1] & 0xc0) == 64,
        IpAddr::V6(v6) => v6.is_loopback() || v6.is_unspecified() || (v6.segments()[0] & 0xfe00) == 0xfc00 || (v6.segments()[0] & 0xffc0) == 0xfe80,
    }
}

fn round(v: Option<f64>) -> Option<f64> {
    v.map(|x| (x * 10.0).round() / 10.0)
}

fn open(path: &Path) -> Result<Arc<Reader<Mmap>>> {
    // SAFETY: the file is only ever replaced by renaming a new one over it, never written in
    // place, so the mapped bytes don't change while they're read.
    let reader = unsafe { Reader::open_mmap(path) }.with_context(|| format!("can't read {}", path.display()))?;
    Ok(Arc::new(reader))
}

impl GeoIp {
    /// Where `client` (an address, maybe with a port) is. None when it isn't an address, or
    /// no database knows it.
    pub fn lookup(&self, client: &str) -> Option<Location> {
        let ip = parse_ip(client)?;
        if is_local(ip) {
            return Some(Location { country: "local".into(), ..Default::default() });
        }
        let mut location = Location::default();
        if let Some(reader) = self.city.read().unwrap().clone() {
            if let Ok(Some(record)) = reader.lookup(ip).and_then(|r| r.decode::<CityRecord>()) {
                if let Some(country) = &record.country {
                    location.country = country.iso_code.clone().unwrap_or_default();
                    location.country_name = country.english();
                }
                location.region = record.subdivisions.as_ref().and_then(|s| s.first()).map(Named::english).unwrap_or_default();
                location.city = record.city.as_ref().map(Named::english).unwrap_or_default();
                if let Some(c) = &record.location {
                    location.latitude = round(c.latitude);
                    location.longitude = round(c.longitude);
                }
            }
        }
        if let Some(reader) = self.asn.read().unwrap().clone() {
            if let Ok(Some(record)) = reader.lookup(ip).and_then(|r| r.decode::<AsnRecord>()) {
                location.asn = record.autonomous_system_number;
                location.org = record.autonomous_system_organization.unwrap_or_default();
            }
        }
        (location != Location::default()).then_some(location)
    }

    /// True once a city database is loaded.
    pub fn ready(&self) -> bool {
        self.city.read().unwrap().is_some()
    }

    /// Load the configured files, or the downloaded ones if there are any.
    pub fn load(&self, config: &GeoipConfig, data_dir: &Path) {
        let (city, asn) = paths(config, data_dir);
        for (path, slot) in [(city, &self.city), (asn, &self.asn)] {
            if !path.exists() {
                continue;
            }
            match open(&path) {
                Ok(reader) => *slot.write().unwrap() = Some(reader),
                Err(e) => tracing::warn!("⚠️ IP to location: {:#}", e),
            }
        }
    }

    /// Download the free databases if they're missing or older than a month, then load
    /// them. Does nothing when `geoip.update` is off or files are configured.
    pub async fn update(&self, config: &GeoipConfig, data_dir: &Path) -> Result<()> {
        if !config.update || !config.city_database.trim().is_empty() || !config.asn_database.trim().is_empty() {
            return Ok(());
        }
        let (city, asn) = paths(config, data_dir);
        std::fs::create_dir_all(city.parent().unwrap_or(data_dir))?;
        for (kind, path) in [("city", &city), ("asn", &asn)] {
            let fresh = std::fs::metadata(path).and_then(|m| m.modified()).ok().and_then(|t| SystemTime::now().duration_since(t).ok()).is_some_and(|age| age < MAX_AGE);
            if !fresh {
                download(kind, path).await?;
            }
        }
        self.load(config, data_dir);
        Ok(())
    }
}

fn paths(config: &GeoipConfig, data_dir: &Path) -> (PathBuf, PathBuf) {
    let pick = |given: &str, name: &str| if given.trim().is_empty() { data_dir.join("geoip").join(name) } else { PathBuf::from(given.trim()) };
    (pick(&config.city_database, "dbip-city-lite.mmdb"), pick(&config.asn_database, "dbip-asn-lite.mmdb"))
}

/// An address from a client string: `1.2.3.4`, `1.2.3.4:5678`, `[::1]:80` or `::1`.
pub fn parse_ip(client: &str) -> Option<IpAddr> {
    let client = client.trim();
    if let Ok(ip) = client.parse() {
        return Some(ip);
    }
    if let Ok(addr) = client.parse::<std::net::SocketAddr>() {
        return Some(addr.ip());
    }
    None
}

/// Fetch this month's DB-IP Lite database (or last month's, early in a month before the
/// new one is out), gunzip it and put it in place by renaming.
async fn download(kind: &str, path: &Path) -> Result<()> {
    use std::io::Read;
    let client = crate::crypt::http_client().timeout(Duration::from_secs(600)).build()?;
    let this = crate::clock::format(jiff::Timestamp::now(), "%Y-%m");
    let (year, month): (i32, u32) = (this[..4].parse().unwrap_or(2026), this[5..].parse().unwrap_or(1));
    let last = if month == 1 { format!("{}-12", year - 1) } else { format!("{}-{:02}", year, month - 1) };
    let mut problem = anyhow!("no month to try");
    for month in [this, last] {
        let url = format!("https://download.db-ip.com/free/dbip-{}-lite-{}.mmdb.gz", kind, month);
        let response = match client.get(&url).send().await {
            Ok(r) if r.status().is_success() => r,
            Ok(r) => {
                problem = anyhow!("{} answered {}", url, r.status());
                continue;
            }
            Err(e) => {
                problem = anyhow!("{}: {}", url, e);
                continue;
            }
        };
        let gz = response.bytes().await?;
        let tmp = path.with_extension("download");
        let mut plain = Vec::new();
        flate2::read::GzDecoder::new(&gz[..]).read_to_end(&mut plain).with_context(|| format!("{} isn't a gzip file", url))?;
        std::fs::write(&tmp, &plain)?;
        // Check it opens before it replaces the one in use.
        open(&tmp)?;
        std::fs::rename(&tmp, path)?;
        tracing::info!("🌍 IP to location: downloaded DB-IP's {} database for {} ({} MB).", kind, month, plain.len() / (1 << 20));
        return Ok(());
    }
    Err(problem)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_addresses_and_parsing() {
        let geo = GeoIp::default();
        for local in ["127.0.0.1", "10.1.2.3:443", "192.168.0.9", "172.16.5.5", "100.64.0.1", "[::1]:80", "fd00::1", "fe80::1"] {
            assert_eq!(geo.lookup(local).map(|l| l.country), Some("local".to_string()), "{}", local);
        }
        // Without a database, a public address isn't known.
        assert_eq!(geo.lookup("8.8.8.8"), None);
        assert_eq!(geo.lookup("not an address"), None);
        assert_eq!(parse_ip("[2001:db8::1]:8080"), Some("2001:db8::1".parse().unwrap()));
        assert_eq!(round(Some(51.5072)), Some(51.5));
    }

    /// Against real databases, when HEXDB_TEST_GEOIP_DIR names a folder holding
    /// geoip/dbip-city-lite.mmdb and geoip/dbip-asn-lite.mmdb (skipped otherwise).
    #[test]
    fn real_databases_answer() {
        let Ok(dir) = std::env::var("HEXDB_TEST_GEOIP_DIR") else { return };
        let geo = GeoIp::default();
        geo.load(&GeoipConfig::default(), Path::new(&dir));
        assert!(geo.ready());
        let google = geo.lookup("8.8.8.8").expect("8.8.8.8 is known");
        assert_eq!(google.country, "US");
        assert_eq!(google.asn, Some(15169));
        assert!(google.org.to_lowercase().contains("google"), "{:?}", google);
        assert!(google.latitude.is_some());
    }
}
