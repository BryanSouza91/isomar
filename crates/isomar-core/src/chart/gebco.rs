//! Global bathymetry from NOAA NCEI's GEBCO/SRTM15+ global DEM mosaic,
//! fetched in half-degree float32 GeoTIFF tiles and kept on disk for good.
//!
//! Each tile covers 0.5 degrees square at roughly 15 arc-seconds (~450 m,
//! 124×124 pixels, ~65 KB uncompressed). Uses the same [`TileKey`] system as
//! [`emodnet`] so `DepthLayer`, `autoroute`, and weather routing share one
//! unified tile cache. In Europe and the North Atlantic, [`load_best`] prefers
//! higher-resolution EMODnet tiles and falls back to GEBCO/NCEI elsewhere
//! (including Pacific Mexico and the rest of the world). For planning only,
//! not for navigation.

use super::emodnet::{self, TileKey};
use super::grid::Grid;
use super::vtile::TileError;
use crate::vector::Bounds;
use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;

const ENDPOINT: &str = "https://gis.ngdc.noaa.gov/arcgis/rest/services/DEM_mosaics/DEM_global_mosaic/ImageServer/exportImage";

/// Global coverage of the mosaic (clamped away from the poles).
pub const COVERAGE: Bounds = Bounds { min_lon: -180.0, min_lat: -85.0, max_lon: 180.0, max_lat: 85.0 };

/// Tiles per degree, in each direction (matches `emodnet`).
const PER_DEGREE: f64 = 2.0;

/// Overlap past each edge in degrees (~2 cells at 15 arc-seconds).
const MARGIN: f64 = 0.008;

/// Pixel dimensions per tile (0.516° / 124 ≈ 15 arc-seconds ≈ 450 m).
const SIZE: u32 = 124;

/// Largest response accepted: a 124×124 float32 GeoTIFF is ~65 KB.
const MAX_BYTES: u64 = 4 * 1024 * 1024;

/// Build the NOAA NCEI ImageServer `exportImage` URL for `key`.
pub fn url(key: &TileKey) -> String {
    let b = key.bounds().expanded(MARGIN);
    format!(
        "{ENDPOINT}?bbox={:.4},{:.4},{:.4},{:.4}&bboxSR=4326&imageSR=4326&size={SIZE},{SIZE}&format=tiff&pixelType=F32&noData=-99999&f=image",
        b.min_lon, b.min_lat, b.max_lon, b.max_lat
    )
}

/// Half-degree tiles under `view` within global [`COVERAGE`], nearest the
/// centre of `view` first, at most `max` of them.
pub fn tiles_for(view: &Bounds, max: usize) -> Vec<TileKey> {
    let (lo_x, hi_x) = (view.min_lon.max(COVERAGE.min_lon), view.max_lon.min(COVERAGE.max_lon));
    let (lo_y, hi_y) = (view.min_lat.max(COVERAGE.min_lat), view.max_lat.min(COVERAGE.max_lat));
    if lo_x >= hi_x || lo_y >= hi_y {
        return Vec::new();
    }
    let mut keys = Vec::new();
    let range = |lo: f64, hi: f64| {
        let first = (lo * PER_DEGREE).floor() as i32;
        first..=(((hi * PER_DEGREE).ceil() as i32) - 1).max(first)
    };
    for iy in range(lo_y, hi_y) {
        for ix in range(lo_x, hi_x) {
            keys.push(TileKey { iy, ix });
        }
    }
    let (cx, cy) = ((view.min_lon + view.max_lon) / 2.0, (view.min_lat + view.max_lat) / 2.0);
    let dist = |k: &TileKey| {
        let b = k.bounds();
        ((b.min_lon + b.max_lon) / 2.0 - cx).powi(2) + ((b.min_lat + b.max_lat) / 2.0 - cy).powi(2)
    };
    keys.sort_by(|a, b| dist(a).total_cmp(&dist(b)));
    keys.truncate(max);
    keys
}

fn agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(60)))
            .user_agent("isomar/0.1 (open-source chart plotter)")
            .http_status_as_error(false)
            .build()
            .into()
    })
}

fn is_tiff(bytes: &[u8]) -> bool {
    bytes.starts_with(b"II*\0") || bytes.starts_with(b"MM\0*")
}

fn store(dir: &Path, key: &TileKey, bytes: &[u8]) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let path = key.file(dir);
    let tmp = path.with_extension("part");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(tmp, path)
}

fn fetch(dir: &Path, key: &TileKey) -> Result<bool, TileError> {
    let net = TileError::from_net;
    let mut res = agent().get(url(key)).call().map_err(net)?;
    match res.status().as_u16() {
        200 => {
            let bytes = res.body_mut().with_config().limit(MAX_BYTES).read_to_vec().map_err(net)?;
            if !is_tiff(&bytes) {
                return Err(TileError::Format("the global depth service did not answer with a GeoTIFF".into()));
            }
            store(dir, key, &bytes).map_err(|e| TileError::Format(e.to_string()))?;
            Ok(true)
        }
        404 => {
            store(dir, key, b"").map_err(|e| TileError::Format(e.to_string()))?;
            Ok(false)
        }
        s => Err(TileError::Network(format!("the global depth service answered {s}"))),
    }
}

/// Reads a global bathymetry tile from `dir`, downloading it first when missing
/// and `download` allows. `Ok(None)` means no data (empty sentinel file).
/// Corrupt files are deleted so the next try refetches them.
pub fn load(dir: &Path, key: &TileKey, download: bool) -> Result<Option<Grid>, TileError> {
    let path = key.file(dir);
    let kept = std::fs::metadata(&path).ok().map(|m| m.len());
    match kept {
        Some(0) => return Ok(None),
        Some(_) => {}
        None if download => {
            if !fetch(dir, key)? {
                return Ok(None);
            }
        }
        None => return Err(TileError::Offline),
    }
    Grid::from_geotiff(&path).map(Some).map_err(|e| {
        let _ = std::fs::remove_file(&path);
        TileError::Format(e.to_string())
    })
}

/// Loads the best available bathymetry tile for `key`: prefers higher-resolution
/// EMODnet inside [`emodnet::COVERAGE`], falling back to global GEBCO/NCEI.
pub fn load_best(emodnet_dir: &Path, gebco_dir: &Path, key: &TileKey, download: bool) -> Result<Option<Grid>, TileError> {
    if key.bounds().intersects(&emodnet::COVERAGE) {
        match emodnet::load(emodnet_dir, key, download) {
            Ok(Some(g)) => return Ok(Some(g)),
            Ok(None) | Err(_) => {
                return load(gebco_dir, key, download);
            }
        }
    }
    load(gebco_dir, key, download)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(min_lon: f64, min_lat: f64, max_lon: f64, max_lat: f64) -> Bounds {
        Bounds { min_lon, min_lat, max_lon, max_lat }
    }

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("isomar_gebco_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn tiles_for_covers_pacific_mexico_and_formats_url() {
        let b = view(-110.5, 24.0, -110.0, 24.5);
        let keys = tiles_for(&b, 10);
        assert_eq!(keys.len(), 1);
        let k = keys[0];
        assert_eq!(k.bounds(), b);
        let u = url(&k);
        assert!(u.starts_with(ENDPOINT), "{u}");
        assert!(u.contains("bbox=-110.5080,23.9920,-109.9920,24.5080"), "{u}");
        assert!(u.contains("size=124,124&format=tiff&pixelType=F32&noData=-99999&f=image"), "{u}");
    }

    #[test]
    fn load_handles_offline_empty_and_corrupt_tiles() {
        let dir = temp_dir("states");
        let k = TileKey { iy: 48, ix: -221 };
        assert_eq!(load(&dir, &k, false).unwrap_err(), TileError::Offline);

        store(&dir, &k, b"").unwrap();
        assert!(load(&dir, &k, false).unwrap().is_none());

        store(&dir, &k, b"not a valid tiff").unwrap();
        assert!(matches!(load(&dir, &k, false), Err(TileError::Format(_))));
        assert!(!k.file(&dir).exists(), "corrupt tile should be deleted");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_best_routes_europe_and_pacific_mexico() {
        let ed = temp_dir("best_emod");
        let gd = temp_dir("best_gebco");
        // Pacific Mexico (outside EMODnet coverage): reads straight from GEBCO dir.
        let pac = TileKey { iy: 48, ix: -221 };
        assert!(!pac.bounds().intersects(&emodnet::COVERAGE));
        assert_eq!(load_best(&ed, &gd, &pac, false).unwrap_err(), TileError::Offline);
        store(&gd, &pac, b"").unwrap();
        assert!(load_best(&ed, &gd, &pac, false).unwrap().is_none());

        // Europe (inside EMODnet coverage): falls back to GEBCO when EMODnet is offline.
        let eur = TileKey { iy: 95, ix: -6 };
        assert!(eur.bounds().intersects(&emodnet::COVERAGE));
        assert_eq!(load_best(&ed, &gd, &eur, false).unwrap_err(), TileError::Offline);
        store(&gd, &eur, b"").unwrap();
        assert!(load_best(&ed, &gd, &eur, false).unwrap().is_none());

        let _ = std::fs::remove_dir_all(&ed);
        let _ = std::fs::remove_dir_all(&gd);
    }
}
