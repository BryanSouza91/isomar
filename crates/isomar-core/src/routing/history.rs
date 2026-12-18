//! Persistent routing run history: compact gzip-compressed snapshots of weather-route and
//! best-departure runs, kept in SQLite (`nav::store`) for instant offline reload and comparison.

use super::alternatives::Alternative;
use super::isochrone::Node;
use super::stats::Stats;
use crate::geo::LatLon;
use crate::weather::source::Source;
use chrono::{DateTime, TimeZone, Utc};
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};

/// Maximum number of cached routing runs retained per base route.
pub const MAX_RUNS_PER_ROUTE: usize = 10;

const VERSION: u32 = 1;

/// Lightweight summary stored beside the compressed blob for fast listing.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RunSummary {
    pub arrives: bool,
    pub end_ts: i64,
    pub hours: f64,
    pub distance_nm: f64,
    pub max_tws_kn: f64,
    pub motor_hours: f64,
    pub model_count: usize,
    pub spread_hours: Option<f64>,
}

/// Metadata header for one cached routing run.
#[derive(Clone, Debug, PartialEq)]
pub struct RoutingRunHeader {
    pub id: i64,
    pub source_route_id: i64,
    pub created_at: DateTime<Utc>,
    pub kind: String,
    pub depart: DateTime<Utc>,
    pub models: String,
    pub polar: String,
    pub summary: RunSummary,
}

/// One forecast model's best track inside a cached run.
#[derive(Clone, Debug)]
pub struct HistoryModelTrack {
    pub source: Source,
    pub forecast_run: Option<DateTime<Utc>>,
    pub arrives: bool,
    pub nodes: Vec<Node>,
}

/// Full compressed payload for one cached routing run.
#[derive(Clone, Debug)]
pub struct RoutingRunData {
    pub depart: DateTime<Utc>,
    pub dest: LatLon,
    pub polar: String,
    pub currents: Option<String>,
    pub tracks: Vec<HistoryModelTrack>,
}

#[derive(Serialize, Deserialize)]
struct WireTrack {
    model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    forecast_run: Option<i64>,
    arrives: bool,
    nodes: Vec<Vec<f64>>,
}

#[derive(Serialize, Deserialize)]
struct Wire {
    version: u32,
    depart: i64,
    dest: [f64; 2],
    polar: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    currents: Option<String>,
    tracks: Vec<WireTrack>,
}

fn ms(t: DateTime<Utc>) -> f64 {
    t.timestamp_millis() as f64
}

fn from_ms(v: f64) -> DateTime<Utc> {
    Utc.timestamp_millis_opt(v as i64).single().unwrap_or_default()
}

impl RoutingRunData {
    /// Gzip-compressed JSON representation for SQLite BLOB storage.
    pub fn encode(&self) -> Vec<u8> {
        let wire = Wire {
            version: VERSION,
            depart: self.depart.timestamp(),
            dest: [self.dest.lat, self.dest.lon],
            polar: self.polar.clone(),
            currents: self.currents.clone(),
            tracks: self
                .tracks
                .iter()
                .map(|t| WireTrack {
                    model: t.source.id().to_string(),
                    forecast_run: t.forecast_run.map(|r| r.timestamp()),
                    arrives: t.arrives,
                    nodes: t
                        .nodes
                        .iter()
                        .map(|n| {
                            let mut v = vec![n.pos.lat, n.pos.lon, ms(n.time), n.cog, n.sog_kn, n.heading, n.tws_kn, n.twd, n.motoring as u8 as f64];
                            if n.current != (0.0, 0.0) {
                                v.extend([n.current.0, n.current.1]);
                            }
                            v
                        })
                        .collect(),
                })
                .collect(),
        };
        let raw = serde_json::to_vec(&wire).unwrap_or_default();
        let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
        let _ = gz.write_all(&raw);
        gz.finish().unwrap_or_default()
    }

    /// Decodes a blob previously produced by [`Self::encode`].
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let mut raw = Vec::new();
        GzDecoder::new(bytes).read_to_end(&mut raw).ok()?;
        let wire: Wire = serde_json::from_slice(&raw).ok()?;
        if wire.version != VERSION {
            return None;
        }
        let tracks = wire
            .tracks
            .into_iter()
            .filter_map(|t| {
                let source = Source::from_id(&t.model)?;
                let forecast_run = t.forecast_run.and_then(|s| Utc.timestamp_opt(s, 0).single());
                let nodes: Vec<Node> = t
                    .nodes
                    .into_iter()
                    .filter(|v| v.len() >= 9)
                    .map(|v| Node {
                        pos: LatLon::new(v[0], v[1]),
                        time: from_ms(v[2]),
                        cog: v[3],
                        sog_kn: v[4],
                        heading: v[5],
                        tws_kn: v[6],
                        twd: v[7],
                        motoring: v[8] != 0.0,
                        current: if v.len() >= 11 { (v[9], v[10]) } else { (0.0, 0.0) },
                    })
                    .collect();
                Some(HistoryModelTrack { source, forecast_run, arrives: t.arrives, nodes })
            })
            .collect();
        Some(RoutingRunData {
            depart: Utc.timestamp_opt(wire.depart, 0).single()?,
            dest: LatLon::new(wire.dest[0], wire.dest[1]),
            polar: wire.polar,
            currents: wire.currents,
            tracks,
        })
    }

    /// All non-empty model tracks reconstructed as [`Alternative`]s.
    pub fn alternatives(&self) -> Vec<(Source, Option<DateTime<Utc>>, Alternative)> {
        self.tracks
            .iter()
            .filter(|t| !t.nodes.is_empty())
            .map(|t| (t.source, t.forecast_run, Alternative::new(t.nodes.clone(), self.dest, t.arrives)))
            .collect()
    }

    /// The primary (first) track as an [`Alternative`].
    pub fn primary_alternative(&self) -> Option<Alternative> {
        let t = self.tracks.iter().find(|t| !t.nodes.is_empty())?;
        Some(Alternative::new(t.nodes.clone(), self.dest, t.arrives))
    }

    /// Compact label of models and forecast run hours (e.g. `"GFS 12Z, ECMWF IFS 00Z"`).
    pub fn models_label(&self) -> String {
        self.tracks
            .iter()
            .map(|t| match t.forecast_run {
                Some(r) => format!("{} {}", t.source.label(), r.format("%HZ")),
                None => t.source.label().to_string(),
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Lightweight summary computed from the primary track and arrival spread across models.
    pub fn summary(&self) -> RunSummary {
        let Some(first) = self.tracks.iter().find(|t| !t.nodes.is_empty()) else {
            return RunSummary { end_ts: self.depart.timestamp(), model_count: self.tracks.len(), ..Default::default() };
        };
        let stats = Stats::of(&first.nodes);
        let end = first.nodes.last().map_or(self.depart, |n| n.time);
        let arriving_ends: Vec<DateTime<Utc>> = self
            .tracks
            .iter()
            .filter(|t| t.arrives && !t.nodes.is_empty())
            .filter_map(|t| t.nodes.last().map(|n| n.time))
            .collect();
        let spread_hours = if arriving_ends.len() >= 2 {
            let min = *arriving_ends.iter().min().unwrap();
            let max = *arriving_ends.iter().max().unwrap();
            Some((max - min).num_seconds() as f64 / 3600.0)
        } else {
            None
        };
        RunSummary {
            arrives: first.arrives,
            end_ts: end.timestamp(),
            hours: stats.hours,
            distance_nm: stats.distance_nm,
            max_tws_kn: stats.max_tws_kn,
            motor_hours: stats.motor_hours,
            model_count: self.tracks.len(),
            spread_hours,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    fn node(h: i64, lat: f64, lon: f64, tws: f64, motoring: bool, current: (f64, f64)) -> Node {
        Node {
            pos: LatLon::new(lat, lon),
            time: Utc.with_ymd_and_hms(2026, 11, 1, 12, 0, 0).unwrap() + Duration::hours(h),
            cog: 120.0,
            sog_kn: 6.0,
            heading: 118.0,
            tws_kn: tws,
            twd: 300.0,
            motoring,
            current,
        }
    }

    #[test]
    fn encode_decode_roundtrips_with_currents_and_summary() {
        let depart = Utc.with_ymd_and_hms(2026, 11, 1, 12, 0, 0).unwrap();
        let run_gfs = Utc.with_ymd_and_hms(2026, 11, 1, 12, 0, 0).unwrap();
        let run_ifs = Utc.with_ymd_and_hms(2026, 11, 1, 0, 0, 0).unwrap();
        let data = RoutingRunData {
            depart,
            dest: LatLon::new(23.0, -109.0),
            polar: "Medium cruiser".into(),
            currents: Some("Copernicus Global".into()),
            tracks: vec![
                HistoryModelTrack {
                    source: Source::Gfs,
                    forecast_run: Some(run_gfs),
                    arrives: true,
                    nodes: vec![node(0, 24.0, -110.0, 12.0, false, (0.0, 0.0)), node(10, 23.0, -109.0, 18.0, true, (0.5, -0.3))],
                },
                HistoryModelTrack {
                    source: Source::Ifs,
                    forecast_run: Some(run_ifs),
                    arrives: true,
                    nodes: vec![node(0, 24.0, -110.0, 10.0, false, (0.0, 0.0)), node(13, 23.0, -109.0, 20.0, false, (0.0, 0.0))],
                },
            ],
        };
        let bytes = data.encode();
        let back = RoutingRunData::decode(&bytes).unwrap();
        assert_eq!(back.depart, depart);
        assert_eq!(back.polar, "Medium cruiser");
        assert_eq!(back.currents.as_deref(), Some("Copernicus Global"));
        assert_eq!(back.tracks.len(), 2);
        assert_eq!(back.tracks[0].nodes[1].current, (0.5, -0.3));
        assert!(back.tracks[0].nodes[1].motoring);
        assert_eq!(back.models_label(), "GFS 12Z, ECMWF IFS 00Z");

        let s = back.summary();
        assert!(s.arrives);
        assert_eq!(s.model_count, 2);
        assert!((s.hours - 10.0).abs() < 1e-6);
        assert!((s.spread_hours.unwrap() - 3.0).abs() < 1e-6);
        assert!((s.max_tws_kn - 18.0).abs() < 1e-6);
    }
}
