//! Offline IP geolocation and the latency lower bound implied by geography.
//!
//! # Geolocation
//!
//! Lookups use a local MMDB file read by the `maxminddb` crate: DB-IP "IP
//! to City Lite" (CC BY 4.0) by default; MaxMind GeoLite2 City is an
//! optional download (see [`DEFAULT_CITY`]).
//! Because the file is on disk, peer IPs are never sent
//! to a web service. IP geolocation is approximate (often city-level, sometimes
//! only the ISP's hub city), so these values are always labelled *estimated*.
//!
//! # The speed-of-light bound
//!
//! Light in optical fiber travels at roughly 2/3 of c (glass has a refractive
//! index of about 1.47–1.5). A round trip over a great-circle path of `d` km
//! therefore takes at least `2d / (2/3 · c)`, which is about **10 ms per
//! 1000 km**.
//!
//! Real paths are longer than great circles and add queuing and processing
//! delay. So `observed RTT / bound` (the *inflation ratio*) is always ≥ 1 when
//! the location is right. Typical values are around 2–4. A ratio below 1 means
//! the location estimate is wrong; a much higher one hints at a detour (bad
//! route, relay, VPN).

use crate::paths;
use anyhow::{Context, Result};
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};

// `const` items are compile-time constants. The convention is UPPER_SNAKE_CASE.
// Underscores in numbers are only for readability.

/// Speed of light in vacuum, km/s (exact, by definition of the metre).
pub const C_KM_S: f64 = 299_792.458;
/// Assumed fraction of c for light in fiber.
pub const FIBER_FRACTION: f64 = 2.0 / 3.0;
/// Mean Earth radius, km (IUGG value).
pub const EARTH_RADIUS_KM: f64 = 6_371.008_8;

/// A point on Earth in decimal degrees (north and east are positive).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LatLon {
    pub lat: f64,
    pub lon: f64,
}

/// Great-circle ("as the crow flies") distance in km, using the haversine
/// formula on a spherical Earth (error ≲ 0.5%, which is plenty here).
pub fn great_circle_km(a: LatLon, b: LatLon) -> f64 {
    // Step 1: trig functions work in radians, so convert from degrees.
    // `let (x, y) = (..., ...)` destructures a tuple into two variables.
    let (p1, p2) = (a.lat.to_radians(), b.lat.to_radians());
    let dp = p2 - p1;
    let dl = (b.lon - a.lon).to_radians();

    // Step 2: the haversine of the central angle.
    let h = (dp / 2.0).sin().powi(2) + p1.cos() * p2.cos() * (dl / 2.0).sin().powi(2);

    // Step 3: central angle × radius = arc length. `.min(1.0)` guards against
    // floating-point rounding pushing the value just above 1, which would
    // make `asin` return NaN.
    2.0 * EARTH_RADIUS_KM * h.sqrt().min(1.0).asin()
}

/// Minimum possible RTT in milliseconds over fiber along the great circle:
/// there and back (`2 ×`), at 2/3 c, seconds → ms (`× 1000`).
pub fn fiber_rtt_lower_bound_ms(distance_km: f64) -> f64 {
    2.0 * distance_km / (C_KM_S * FIBER_FRACTION) * 1000.0
}

/// What the database knows about one IP. Every field is `Option` because any
/// of them can be missing for a given address range.
#[derive(Clone, Debug, PartialEq)]
pub struct GeoInfo {
    /// ISO country code, e.g. "CA".
    pub country: Option<String>,
    /// City name in English.
    pub city: Option<String>,
    /// First-level region (province or state): its ISO 3166-2 code if the
    /// database has one (GeoLite2 does), else its English name (DB-IP Lite).
    pub region: Option<String>,
    /// The country's English name, e.g. "France", when the database has it.
    pub country_name: Option<String>,
    /// The first-level region's English name, e.g. "Île-de-France".
    pub region_name: Option<String>,
    pub location: Option<LatLon>,
    /// The database's own uncertainty radius, when it provides one.
    pub accuracy_km: Option<u16>,
}

/// An open GeoIP database.
///
/// The file is memory-mapped: Windows loads only the pages lookups touch,
/// instead of the whole file (E8: reading DB-IP City Lite whole cost about
/// 127 MB of a 177 MB working set). Don't replace a database file while
/// ds3sm runs.
pub struct GeoDb {
    reader: maxminddb::Reader<maxminddb::Mmap>,
}

/// Map a database file. Kept in one place for the safety note.
fn open_mapped(
    path: &Path,
) -> Result<maxminddb::Reader<maxminddb::Mmap>, maxminddb::MaxMindDbError> {
    // SAFETY: the mapping is read-only and lives as long as the reader. The
    // database files are only replaced by the user while ds3sm is closed
    // (documented above); changing the file under a live mapping would be
    // undefined behaviour.
    unsafe { maxminddb::Reader::open_mmap(path) }
}

/// The City database the monitor and probe use by default: DB-IP City Lite
/// (CC BY 4.0), which the user downloads into `geo/`. MaxMind GeoLite2 City
/// is optional (users fetch it with their own free MaxMind account).
pub const DEFAULT_CITY: &str = "geo/dbip-city-lite.mmdb";
/// The database used when the default isn't there.
pub const FALLBACK_CITY: &str = "geo/dbip-city-lite.mmdb";
/// The optional, usually more accurate database (see [`DEFAULT_CITY`]).
pub const GEOLITE_CITY: &str = "geo/GeoLite2-City.mmdb";

/// The other City database, for a second opinion: DB-IP when GeoLite2 is
/// in use and the reverse, if that file is there (in the data folder, see
/// `paths.rs`).
pub fn second_city(used: &Path) -> Option<PathBuf> {
    let other = if used == paths::data_path(GEOLITE_CITY) {
        FALLBACK_CITY
    } else {
        GEOLITE_CITY
    };
    let p = paths::data_path(other);
    (p != used && p.exists()).then_some(p)
}

/// A short name for a City database file, for the table.
pub fn db_label(path: &Path) -> &'static str {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if name.contains("geolite") {
        "GeoLite2"
    } else if name.contains("dbip") {
        "DB-IP"
    } else {
        "GeoIP"
    }
}

/// Two databases disagree enough to matter: a different country, or places
/// more than [`DISAGREE_KM`] apart.
pub const DISAGREE_KM: f64 = 500.0;

pub fn disagree(a: &GeoInfo, b: &GeoInfo) -> bool {
    match (&a.country, &b.country) {
        (Some(x), Some(y)) if x != y => return true,
        _ => {}
    }
    disagreement_km(a, b).is_some_and(|d| d > DISAGREE_KM)
}

/// The place to show when the database in use knows only the country of an
/// address and the other database names the same country and more (a
/// region or a city): the other's answer, so the row has a full place.
/// `None` when the first already has a region or a city, or the countries
/// differ: the database in use is then shown as it is.
pub fn fill_in(main: &GeoInfo, other: &GeoInfo) -> Option<GeoInfo> {
    let bare = main.country.is_some() && main.region.is_none() && main.city.is_none();
    let more = other.region.is_some() || other.city.is_some();
    (bare && more && main.country == other.country).then(|| GeoInfo {
        country_name: other.country_name.clone().or(main.country_name.clone()),
        ..other.clone()
    })
}

impl GeoDb {
    /// Open `path`; if that fails and `path` is the default, open the
    /// fallback instead (both in the data folder, see `paths.rs`). Returns
    /// the database and the path actually used.
    pub fn open_default_or(path: &Path) -> Result<(Self, PathBuf)> {
        match Self::open(path) {
            Ok(g) => Ok((g, path.to_path_buf())),
            Err(e) if path == paths::data_path(DEFAULT_CITY) && DEFAULT_CITY != FALLBACK_CITY => {
                let fb = paths::data_path(FALLBACK_CITY);
                Self::open(&fb)
                    .map(|g| (g, fb.to_path_buf()))
                    .map_err(|e2| e.context(format!("fallback also failed: {e2:#}")))
            }
            Err(e) => Err(e),
        }
    }

    /// Load the database file.
    ///
    /// `.with_context(|| ...)` attaches a human explanation to any error. The
    /// closure only runs if there *is* an error, so the `format!` costs
    /// nothing on success. `?` then returns the error to the caller.
    pub fn open(path: &Path) -> Result<Self> {
        let reader = open_mapped(path)
            .with_context(|| format!("opening GeoIP database {}", path.display()))?;
        Ok(Self { reader })
    }

    /// Look up one IP. Returns `None` if the IP isn't in the database or the
    /// record can't be decoded.
    pub fn lookup(&self, ip: IpAddr) -> Option<GeoInfo> {
        // `.ok()` turns `Result<T, E>` into `Option<T>`, discarding the error;
        // `?` on an `Option` returns `None` from this function early.
        let res = self.reader.lookup(ip).ok()?;

        // `decode()` returns `Result<Option<City>, Error>`: two layers.
        // `.ok()??` peels both: an error becomes `None`, "no record" becomes
        // `None`.
        let city: maxminddb::geoip2::City = res.decode().ok()??;

        // Only build a location if *both* coordinates are present.
        // Matching on a tuple of Options is a neat way to require both.
        let location = match (city.location.latitude, city.location.longitude) {
            (Some(lat), Some(lon)) => Some(LatLon { lat, lon }),
            _ => None,
        };

        // The decoded record borrows strings from the database (`&str`);
        // `.map(str::to_owned)` copies them into owned `String`s so `GeoInfo`
        // doesn't depend on the reader's lifetime.
        // The first subdivision is the largest (province or state).
        let first = city.subdivisions.first();
        let region = first
            .and_then(|s| s.iso_code.or(s.names.english))
            .map(str::to_owned);
        Some(GeoInfo {
            country: city.country.iso_code.map(str::to_owned),
            city: city.city.names.english.map(str::to_owned),
            region,
            country_name: city.country.names.english.map(str::to_owned),
            region_name: first.and_then(|s| s.names.english).map(str::to_owned),
            location,
            accuracy_km: city.location.accuracy_radius,
        })
    }
}

/// An open ASN database (DB-IP "IP to ASN Lite", CC BY 4.0): which network
/// (autonomous system) an address belongs to. Optional; ds3sm uses it to
/// recognise Valve relays (detector **A** in `relay.rs`) and to name the
/// owners of other endpoints the game talks to.
pub struct AsnDb {
    reader: maxminddb::Reader<maxminddb::Mmap>,
}

impl AsnDb {
    pub fn open(path: &Path) -> Result<Self> {
        let reader = open_mapped(path)
            .with_context(|| format!("opening ASN database {}", path.display()))?;
        Ok(Self { reader })
    }

    /// The AS number for `ip` alone ([`AsnDb::lookup`] without building
    /// the organisation's name).
    pub fn number(&self, ip: IpAddr) -> Option<u32> {
        let res = self.reader.lookup(ip).ok()?;
        let asn: maxminddb::geoip2::Asn = res.decode().ok()??;
        asn.autonomous_system_number
    }

    /// The AS number and organisation name for `ip`, if the database has it.
    pub fn lookup(&self, ip: IpAddr) -> Option<(u32, Option<String>)> {
        let res = self.reader.lookup(ip).ok()?;
        let asn: maxminddb::geoip2::Asn = res.decode().ok()??;
        Some((
            asn.autonomous_system_number?,
            asn.autonomous_system_organization.map(str::to_owned),
        ))
    }
}

/// A short place label: `FR-IDF`, or with `precise` (used for Valve's relay
/// servers) `NL-NH Amsterdam`. Missing parts are left out; `?` if nothing is
/// known.
pub fn place_label(g: &GeoInfo, precise: bool) -> String {
    let mut s = g.country.clone().unwrap_or_default();
    if let Some(r) = &g.region {
        if !s.is_empty() {
            s.push('-');
        }
        s.push_str(r);
    }
    if precise && let Some(c) = &g.city {
        if !s.is_empty() {
            s.push(' ');
        }
        s.push_str(c);
    }
    if s.is_empty() { "?".into() } else { s }
}

/// A place in full: `France, Île-de-France`. The codes stand in where the
/// database has no name; a part that repeats the one before it is left
/// out; `?` if nothing is known. `precise` adds the city.
pub fn place_name(g: &GeoInfo, precise: bool) -> String {
    let mut parts: Vec<&str> = Vec::new();
    let city = g.city.as_deref().filter(|_| precise);
    for part in [
        g.country_name.as_deref().or(g.country.as_deref()),
        g.region_name.as_deref().or(g.region.as_deref()),
        city,
    ]
    .into_iter()
    .flatten()
    {
        if !part.is_empty() && parts.last() != Some(&part) {
            parts.push(part);
        }
    }
    if parts.is_empty() {
        "?".into()
    } else {
        parts.join(", ")
    }
}

/// Great-circle distance between two databases' answers for the same IP, in
/// km: a simple, honest measure of how uncertain the location is.
pub fn disagreement_km(a: &GeoInfo, b: &GeoInfo) -> Option<f64> {
    Some(great_circle_km(a.location?, b.location?))
}

/// An address whose GeoIP location is a network's, not the player's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetKind {
    /// A listed VPN network: the player can be anywhere.
    Vpn,
    /// A datacenter (cloud, hosting, gaming accelerator, or a VPN on rented
    /// servers): never a home connection, so the player is somewhere behind
    /// it, often far away (several "Hong Kong" players in one run).
    Datacenter,
    /// A satellite ISP: located at the ground station, not the dish.
    Satellite,
}

impl NetKind {
    pub fn label(self) -> &'static str {
        match self {
            NetKind::Vpn => "vpn",
            NetKind::Datacenter => "dc/vpn",
            NetKind::Satellite => "sat",
        }
    }

    /// The name used in the run log (`player_network` events).
    pub fn log_name(self) -> &'static str {
        match self {
            NetKind::Vpn => "vpn",
            NetKind::Datacenter => "datacenter",
            NetKind::Satellite => "sat",
        }
    }
}

/// Classify an address from every listed source: the published VPN and
/// datacenter ranges (`netclass::NetLists`) and the ASN database
/// (`net_kind`). A listed VPN wins over a satellite ISP, which wins over a
/// datacenter. `None` means no list knows it: most likely a home connection.
pub fn classify(
    ip: Ipv4Addr,
    asn: Option<(u32, Option<&str>)>,
    lists: &crate::netclass::NetLists,
) -> Option<NetKind> {
    let by_asn = asn.and_then(|(n, org)| net_kind(n, org));
    if lists.in_vpn(ip) || by_asn == Some(NetKind::Vpn) {
        Some(NetKind::Vpn)
    } else if by_asn == Some(NetKind::Satellite) {
        Some(NetKind::Satellite)
    } else if lists.in_datacenter(ip) || by_asn == Some(NetKind::Datacenter) {
        Some(NetKind::Datacenter)
    } else {
        None
    }
}

/// Networks seen carrying players in the runs or widely used for VPNs and
/// accelerators, by ASN. Checked first; the name keywords below catch others.
const VPN_ASNS: &[u32] = &[
    13335,  // Cloudflare (WARP)
    9009,   // M247
    60068,  // Datacamp / CDN77
    212238, // Datacamp
    136787, // TEFINCOM (NordVPN)
    147049, // PacketHub
    209854, // Cyberzone S.A. (Surfshark), E6
    62240,  // Clouvider (hosting used for VPN exits), E6
    203020, // HostRoyale (Surfshark Marseille exit)
    11831,  // eSecureData (a VPN exit)
];
const CLOUD_ASNS: &[u32] = &[
    137263, // NetEase Hong Kong (UU accelerator)
    136897, // Enjoyvc Cloud
    21859,  // Zenlayer
    45102,  // Alibaba (US)
    37963,  // Alibaba (China)
    132203, // Tencent
    16509, 14618, // Amazon
    15169, 396982, // Google
    8075,   // Microsoft
    16276,  // OVH
    24940,  // Hetzner
    14061,  // DigitalOcean
    63949,  // Akamai (Linode)
    20473,  // Vultr
];
const SATELLITE_ASNS: &[u32] = &[14593]; // SpaceX (Starlink)

/// Classify a network from the ASN database (`AsnDb::lookup`). `None` for an
/// ordinary ISP (or unknown), where GeoIP's location is the best estimate.
pub fn net_kind(asn: u32, org: Option<&str>) -> Option<NetKind> {
    if VPN_ASNS.contains(&asn) {
        return Some(NetKind::Vpn);
    }
    if SATELLITE_ASNS.contains(&asn) {
        return Some(NetKind::Satellite);
    }
    if CLOUD_ASNS.contains(&asn) {
        return Some(NetKind::Datacenter);
    }
    let org = org?.to_ascii_lowercase();
    if org.contains("vpn") {
        Some(NetKind::Vpn)
    } else if [
        "hosting",
        "datacenter",
        "data center",
        "cloud",
        "server",
        "vps",
        "colocation",
    ]
    .iter()
    .any(|k| org.contains(k))
    {
        Some(NetKind::Datacenter)
    } else {
        None
    }
}

/// The farthest a player can be, from the round trip alone: light in fiber
/// can't cover more than `rtt / 2` each way. Holds whatever the path (relay,
/// VPN), so it's a hard limit; GeoIP saying farther means GeoIP is wrong for
/// this player (a VPN or cloud exit, say).
pub fn max_distance_km(min_rtt_ms: f64) -> f64 {
    min_rtt_ms / 2.0 / 1000.0 * C_KM_S * FIBER_FRACTION
}

/// Half the Earth's circumference: no two places are farther apart over the
/// surface.
pub const HALF_EARTH_KM: f64 = 20_015.0;

/// The ping's distance cap, or `None` when it says nothing (at or above
/// [`HALF_EARTH_KM`], from about 200 ms on, any place on Earth fits).
pub fn useful_distance_cap_km(min_rtt_ms: f64) -> Option<f64> {
    let km = max_distance_km(min_rtt_ms);
    (km < HALF_EARTH_KM).then_some(km)
}

/// True for addresses GeoIP can't place: private LAN ranges, loopback,
/// link-local, carrier-grade NAT, and so on. Your own PCs on the same home
/// network fall in here.
pub fn is_non_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_private() // 10/8, 172.16/12, 192.168/16
                || v4.is_loopback() // 127/8
                || v4.is_link_local() // 169.254/16
                || v4.is_unspecified() // 0.0.0.0
                || v4.is_broadcast() // 255.255.255.255
                // 100.64.0.0/10: carrier-grade NAT. Check the first 10 bits:
                // first byte 100, top two bits of the second byte = 01.
                || (o[0] == 100 && (o[1] & 0xC0) == 64)
                || is_virtual_lan(v4)
        }
        IpAddr::V6(v6) => v6.is_loopback() || v6.is_unspecified(),
    }
}

/// Virtual-LAN adapter ranges: 25.0.0.0/8 (LogMeIn Hamachi) and 26.0.0.0/8
/// (Radmin VPN). Both blocks belong to defence ministries that don't route
/// them on the internet, so a player "at" such an address is really behind a
/// virtual adapter: Steam offers it as a local candidate (seen in a block
/// bypass test), and GeoIP placed it in London, the registrant's city.
pub fn is_virtual_lan(ip: Ipv4Addr) -> bool {
    matches!(ip.octets()[0], 25 | 26)
}

// ---------------------------------------------------------------------------
// Unit tests. Distances are checked against well-known values.
// ---------------------------------------------------------------------------
#[cfg(test)]
mod second_opinion_tests {
    use super::*;

    fn g(country: &str, lat: f64, lon: f64) -> GeoInfo {
        GeoInfo {
            country: Some(country.into()),
            city: None,
            region: None,
            country_name: None,
            region_name: None,
            location: Some(LatLon { lat, lon }),
            accuracy_km: None,
        }
    }

    #[test]
    fn disagreement_is_another_country_or_far_apart() {
        // Salvador vs Buenos Aires: another country.
        assert!(disagree(&g("BR", -12.97, -38.5), &g("AR", -34.6, -58.4)));
        // Skopje vs Kichevo: same country, ~80 km.
        assert!(!disagree(&g("MK", 42.0, 21.43), &g("MK", 41.51, 20.96)));
        // Paris vs Marseille: same country, ~660 km apart.
        assert!(disagree(&g("FR", 48.86, 2.35), &g("FR", 43.3, 5.37)));
    }

    #[test]
    fn labels() {
        assert_eq!(db_label(Path::new(GEOLITE_CITY)), "GeoLite2");
        assert_eq!(db_label(Path::new(FALLBACK_CITY)), "DB-IP");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distance_new_york_london() {
        // Commonly cited great-circle distance: ~5570 km.
        let nyc = LatLon {
            lat: 40.7128,
            lon: -74.0060,
        };
        let lon = LatLon {
            lat: 51.5074,
            lon: -0.1278,
        };
        let d = great_circle_km(nyc, lon);
        assert!((d - 5570.0).abs() < 15.0, "{d}");
    }

    #[test]
    fn zero_distance() {
        let p = LatLon {
            lat: 35.6762,
            lon: 139.6503,
        };
        assert!(great_circle_km(p, p) < 1e-9);
    }

    #[test]
    fn fiber_bound() {
        // 1000 km one way at 2/3 c: about 10.0 ms round trip.
        let b = fiber_rtt_lower_bound_ms(1000.0);
        assert!((b - 10.007).abs() < 0.01, "{b}");
    }

    fn info(country: &str, region: Option<&str>, city: Option<&str>) -> GeoInfo {
        GeoInfo {
            country: Some(country.into()),
            city: city.map(Into::into),
            region: region.map(Into::into),
            country_name: None,
            region_name: None,
            location: None,
            accuracy_km: None,
        }
    }

    #[test]
    fn place_labels() {
        let g = info("FR", Some("IDF"), Some("Paris"));
        assert_eq!(place_label(&g, false), "FR-IDF");
        assert_eq!(place_label(&g, true), "FR-IDF Paris");
        assert_eq!(place_label(&info("US", None, None), true), "US");
        let empty = GeoInfo {
            country: None,
            city: None,
            region: None,
            country_name: None,
            region_name: None,
            location: None,
            accuracy_km: None,
        };
        assert_eq!(place_label(&empty, false), "?");
    }

    #[test]
    fn a_country_alone_is_filled_in_from_the_other_database() {
        let bare = GeoInfo {
            country: Some("CN".into()),
            city: None,
            region: None,
            country_name: Some("China".into()),
            region_name: None,
            location: Some(LatLon {
                lat: 34.77,
                lon: 113.72,
            }),
            accuracy_km: Some(1000),
        };
        let full = GeoInfo {
            country: Some("CN".into()),
            city: Some("Guangzhou".into()),
            region: Some("Guangdong".into()),
            country_name: None,
            region_name: Some("Guangdong".into()),
            location: Some(LatLon {
                lat: 23.13,
                lon: 113.26,
            }),
            accuracy_km: None,
        };
        let shown = fill_in(&bare, &full).unwrap();
        assert_eq!(place_name(&shown, true), "China, Guangdong, Guangzhou");
        assert_eq!(shown.location, full.location);
        // A database that names a region is shown as it is.
        assert_eq!(fill_in(&full, &bare), None);
        assert_eq!(fill_in(&full, &full), None);
        // Another country is a disagreement, not more detail.
        let other = GeoInfo {
            country: Some("HK".into()),
            ..full.clone()
        };
        assert_eq!(fill_in(&bare, &other), None);
        assert_eq!(fill_in(&bare, &bare), None);
    }

    #[test]
    fn place_names() {
        let mut g = info("KR", Some("30"), Some("Yuseong-gu"));
        // No names in the database: the codes stand in.
        assert_eq!(place_name(&g, false), "KR, 30");
        g.country_name = Some("South Korea".into());
        g.region_name = Some("Daejeon".into());
        assert_eq!(place_name(&g, false), "South Korea, Daejeon");
        assert_eq!(place_name(&g, true), "South Korea, Daejeon, Yuseong-gu");
        // A city state is said once.
        let mut sg = info("SG", Some("Singapore"), Some("Singapore"));
        sg.country_name = Some("Singapore".into());
        assert_eq!(place_name(&sg, true), "Singapore");
        let mut none = info("", None, None);
        none.country = None;
        assert_eq!(place_name(&none, true), "?");
    }

    #[test]
    fn disagreement_needs_both_locations() {
        let mut a = info("CA", None, None);
        let mut b = info("CA", None, None);
        assert_eq!(disagreement_km(&a, &b), None);
        a.location = Some(LatLon { lat: 0.0, lon: 0.0 });
        b.location = Some(LatLon { lat: 0.0, lon: 1.0 });
        let d = disagreement_km(&a, &b).unwrap();
        assert!((d - 111.2).abs() < 0.5, "{d}");
    }

    #[test]
    fn classify_combines_lists_and_asn() {
        use crate::netclass::{NetLists, Ranges};
        let lists = NetLists {
            vpn: Some(Ranges::parse("203.0.113.0/24")),
            datacenter: Some(Ranges::parse("198.51.100.0/24\n203.0.113.0/24")),
        };
        let ip = |s: &str| s.parse::<Ipv4Addr>().unwrap();
        let home = Some((10796, Some("Charter Communications Inc")));
        // On the VPN list: vpn, even if the ASN looks like a home ISP.
        assert_eq!(
            classify(ip("203.0.113.5"), home, &lists),
            Some(NetKind::Vpn)
        );
        // On the datacenter list only.
        assert_eq!(
            classify(ip("198.51.100.5"), home, &lists),
            Some(NetKind::Datacenter)
        );
        // Listed by ASN alone (E6's Surfshark exit), with no list files.
        let none = NetLists::default();
        assert_eq!(
            classify(
                ip("192.0.2.1"),
                Some((209854, Some("Cyberzone S.A."))),
                &none
            ),
            Some(NetKind::Vpn)
        );
        assert_eq!(
            classify(ip("192.0.2.1"), Some((14593, None)), &lists),
            Some(NetKind::Satellite)
        );
        // Nothing knows it: a home connection.
        assert_eq!(classify(ip("192.0.2.1"), home, &lists), None);
        assert_eq!(classify(ip("192.0.2.1"), None, &none), None);
    }

    /// The networks of unusual players seen in a run, by the names DB-IP gives.
    #[test]
    fn vpn_cloud_and_satellite_networks_are_recognised() {
        assert_eq!(
            net_kind(13335, Some("Cloudflare, Inc.")),
            Some(NetKind::Vpn)
        );
        assert_eq!(
            net_kind(212238, Some("Datacamp Limited")),
            Some(NetKind::Vpn)
        );
        assert_eq!(
            net_kind(137263, Some("NETEASE (HONG KONG) LIMITED")),
            Some(NetKind::Datacenter)
        );
        assert_eq!(
            net_kind(14593, Some("Space Exploration Technologies Corporation")),
            Some(NetKind::Satellite)
        );
        // E6: the three Surfshark exits, of which only Datacamp was known.
        assert_eq!(net_kind(209854, Some("Cyberzone S.A.")), Some(NetKind::Vpn));
        // The Surfshark Marseille exit and a VPN exit.
        assert_eq!(
            net_kind(203020, Some("HostRoyale Technologies Pvt Ltd")),
            Some(NetKind::Vpn)
        );
        assert_eq!(net_kind(11831, Some("eSecureData")), Some(NetKind::Vpn));
        // A mobile carrier stays a home connection.
        assert_eq!(net_kind(39891, Some("Saudi Telecom Company JSC")), None);
        assert_eq!(
            net_kind(62240, Some("Clouvider Limited")),
            Some(NetKind::Vpn)
        );
        assert_eq!(net_kind(1, Some("Example VPN Ltd")), Some(NetKind::Vpn));
        assert_eq!(
            net_kind(1, Some("Some Hosting GmbH")),
            Some(NetKind::Datacenter)
        );
        // Home ISPs from the same run: no flag.
        for (n, org) in [
            (10796, "Charter Communications Inc"),
            (4766, "Korea Telecom"),
            (22047, "VTR BANDA ANCHA S.A."),
            (4134, "Chinanet"),
        ] {
            assert_eq!(net_kind(n, Some(org)), None, "{org}");
        }
        assert_eq!(net_kind(1, None), None);
    }

    /// Seen in a session: a "Hong Kong" cloud address (10,303 km) answered
    /// in 57.8 ms, which allows at most ~5,800 km: that location can't be the
    /// player's.
    #[test]
    fn round_trip_caps_the_distance() {
        let d = max_distance_km(57.8);
        assert!((5_700.0..5_900.0).contains(&d), "{d}");
        assert!((max_distance_km(fiber_rtt_lower_bound_ms(10_303.0)) - 10_303.0).abs() < 1e-6);
    }

    /// Seen in a session: a VPN exit at 266.6 ms gave "within 27,110 km",
    /// more than any distance on Earth, so it's hidden.
    #[test]
    fn caps_beyond_half_the_earth_are_hidden() {
        assert!(useful_distance_cap_km(57.8).is_some());
        assert!(useful_distance_cap_km(266.6).is_none());
        assert!(useful_distance_cap_km(fiber_rtt_lower_bound_ms(HALF_EARTH_KM)).is_none());
    }

    #[test]
    fn non_public_ranges() {
        for s in [
            "10.1.2.3",
            "192.168.0.5",
            "127.0.0.1",
            "100.64.1.1",
            "169.254.3.3",
            // Hamachi and Radmin VPN adapters.
            "25.16.1.2",
            "26.5.6.7",
        ] {
            assert!(is_non_public(s.parse().unwrap()), "{s}");
        }
        assert!(!is_non_public("8.8.8.8".parse().unwrap()));
    }
}
