//! Contains the main geolocalization service.
//!
//! To geolocate a request `beacondb` first tries to locate based on the
//! surrounding WiFi networks.
//! A weight is determined by the WiFi signal strength reported by the client.
//! The center of the bounding boxes of the networks are queried and the
//! center position is averaged based on the weight.
//!
//! At least two WiFi networks have to been known to accurately determine the
//! position.
//! If this is not the case the position of the current cell tower is returned.
//!
//! If the cell tower is not known to `beacondb` the location is estimated
//! using the client's ip.
//!
//! WiFi networks are ignored if the bounding box if spans more less than 1m or
//! more than 500m to filter out moving access points.

use std::collections::HashMap;
use std::net::IpAddr;
use std::{collections::BTreeSet, str::FromStr};

use actix_web::http::header;
use actix_web::http::header::HeaderValue;
use actix_web::{Error, HttpRequest, HttpResponse, error::ErrorInternalServerError, post, web};
use anyhow::Context;
use geo::{Centroid, MultiPoint};
use geo::{Distance, Haversine, Point, point, algorithm::dbscan::Dbscan};
use mac_address::MacAddress;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::{PgPool, query, query_as};

use crate::bounds::TransmitterLocationWithMac;
use crate::geoip::MMDB;
use crate::{
    bounds::Bounds,
    model::CellRadio,
};

const SIGNAL_DROP_COEFFICIENT: f64 = 3.0;
const MAX_GEOLOCATE_AP: usize = 250;
const MAX_AP_DISTANCE: f64 = 500.0;

/// Serde representation of the client's request
#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct LocationRequest {
    /// List of cell towers around the client
    #[serde(default)]
    cell_towers: Vec<CellTower>,

    /// List of access points around the client
    #[serde(default)]
    wifi_access_points: Vec<AccessPoint>,

    /// Whether using the client's ip address to locate is allowed
    consider_ip: Option<bool>,
    fallbacks: Option<FallbackOptions>,
}

#[derive(Debug, Deserialize, Default)]
struct FallbackOptions {
    ipf: Option<bool>,
}

// Serde representation of cell towers in the client's request
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CellTower {
    radio_type: CellRadio,
    mobile_country_code: i16,
    mobile_network_code: i16,
    location_area_code: i32,
    cell_id: i64,
    psc: Option<i16>,
}

// Serde representation of access points in the client's request
#[derive(Debug, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct AccessPoint {
    mac_address: MacAddress,
    signal_strength: Option<i8>,
}

/// Struct for representing the server's response
#[derive(Debug, Serialize)]
struct LocationResponse {
    location: Location,
    accuracy: i64,
}

impl LocationResponse {
    /// Create a new location response from a position and an accuracy.
    fn new(lat: f64, lon: f64, acc: f64) -> Self {
        // round to 6 decimal places
        let lat = (lat * 1_000_000.0).round() / 1_000_000.0;
        let lon = (lon * 1_000_000.0).round() / 1_000_000.0;

        LocationResponse {
            location: Location { lat, lng: lon },
            accuracy: (acc.round() as i64),
        }
    }

    /// Convert the response into a HTTP response
    fn respond(self) -> actix_web::Result<HttpResponse> {
        if self.location.lat.is_nan() || self.location.lng.is_nan() {
            Ok(HttpResponse::InternalServerError().finish())
        } else {
            Ok(HttpResponse::Ok().json(self))
        }
    }
}

impl From<Bounds> for LocationResponse {
    fn from(value: Bounds) -> Self {
        let (min, max) = value.points();
        let center = (min + max) / 2.0;
        let acc = Haversine.distance(min, center);
        let (lon, lat) = center.x_y();
        Self::new(lat, lon, acc.max(50.0))
    }
}

/// Serde representation of a location
#[derive(Debug, Serialize)]
pub struct Location {
    pub lat: f64,
    pub lng: f64,
}

async fn geolocate_wifi(
    wifi_access_points: Vec<AccessPoint>,
    pool: std::sync::Arc<sqlx::Pool<sqlx::Postgres>>,
) -> Result<Option<LocationResponse>, actix_web::Error> {
    // Avoid requesting database if we don't have enough APs to locate anyway
    if wifi_access_points.len() < 2 {
        return Ok(None);
    }

    // We cap the AP count to prevent Denial of Service
    let wifi_access_points_truncated = &wifi_access_points[..wifi_access_points.len().min(MAX_GEOLOCATE_AP)];

    let mut seen = BTreeSet::new();

    let macs: Vec<MacAddress> = wifi_access_points_truncated
        .iter()
        .filter_map(|x| {
            // Deduplicate MAC addresses
            seen.insert(x.mac_address)
                .then(|| x.mac_address)
        })
        .collect();

    // Batch request
    let transmitter_locations = query_as!(
        TransmitterLocationWithMac,
        "select mac, min_lat, min_lon, max_lat, max_lon, lat, lon, accuracy from wifi where mac = ANY($1)",
        &macs
    ).fetch_all(&*pool)
    .await
    .map_err(ErrorInternalServerError)?;

    // We will need two APs at least to geolocate
    if transmitter_locations.len() < 2 {
        return Ok(None);
    }

    // Dbscan is intended to be used with meters, not coordinates, so we project
    // our points using Mercator
    // NOTE: Should we rewrite the dbscan algorithm from `geo` using Haversine
    // to use coordinates, to avoid the current Mercator projection errors?
    // Approximations in this code aren't necessarily an issue, because this is
    // primarily an heuristic to filter moving AP which haven't been updated in
    // the DB yet.
    // We're projecting by hand as the `proj` crate is terribly slow (500ms/req
    // instead of less than 1ms/req with our custom functions)
    let points_xy: Vec<Point> = transmitter_locations.clone().into_iter()
        .map(|row| {
            let coordinates = point!(
                x: geo::HaversineMeasure::GRS80_MEAN_RADIUS.radius() * row.lon.to_radians(),
                y: ((row.lat.to_radians() / 2. + std::f64::consts::PI / 4.).tan()).log(std::f64::consts::E)
                    * geo::HaversineMeasure::GRS80_MEAN_RADIUS.radius(),
            );
            Ok(coordinates)
        })
        .collect::<Result<Vec<Point>, actix_web::Error>>()?;


    // Compute the Mercator distance distortion at the centroid, to correct the
    // error.
    let points_latlon = MultiPoint::new(
        transmitter_locations.clone().into_iter()
            .map(|row| point!(x: row.lon, y: row.lat))
            .collect()
    );
    let max_ap_distance_corrected = MAX_AP_DISTANCE / (points_latlon.centroid().expect("No point found while computing centroid").y()).to_radians().cos();

    // Cluster the APs
    let labels = points_xy.dbscan(max_ap_distance_corrected, 2);

    let mut counts = HashMap::new();
    for label in labels.iter().flatten() {
        *counts.entry(label).or_insert(0) += 1;
    }

    // Find the largest cluster, and abort Wi-Fi geolocation if no cluster was
    // found (i.e. less than 2 APs nearby)
    let Some((largest_cluster_label, _)) = counts
        .iter()
        .max_by_key(|(_, count)| *count) else {
        return Ok(None);
    };

    // Only keep transmitters from the main cluster
    let used_transmitters: Vec<TransmitterLocationWithMac> = transmitter_locations
        .into_iter()
        .zip(labels.iter())
        .filter_map(|(transmitter, label)| {
            if *label != Some(**largest_cluster_label) {
                return None;
            }
            Some(transmitter)
        }).collect();

    // Create an hash table to link MAC addresses with signal strength (ordering
    // is lost in the DB request)
    let signal_strengths: HashMap<MacAddress, Option<i8>> = wifi_access_points_truncated
        .iter()
        .map(|ap| (ap.mac_address.clone(), ap.signal_strength))
        .collect();

    let mut latw = 0.0;
    let mut lonw = 0.0;
    let mut rw = 0.0;
    let mut ww = 0.0;
    let mut c = 0;
    for row in used_transmitters {
        let (min, max) = row.points();
        let center = (min + max) / 2.0;
        let r = Haversine.distance(min, center);

        // Based on old accuracy algorithm (bounding box) as weighted
        // average "accuracy" data can't detect moving AP
        if (1.0..=500.0).contains(&r) {
            // At this point, we can use the real coordinates
            let weight = 10_f64.powf(
                signal_strengths[&row.mac].unwrap_or_default() as f64 / (10.0 * SIGNAL_DROP_COEFFICIENT),
            );

            latw += row.lat * weight;
            lonw += row.lon * weight;
            rw += row.accuracy * weight;
            ww += weight;
            c += 1;
        }
    }

    if c >= 2 {
        latw /= ww;
        lonw /= ww;
        rw /= ww;

        if latw.is_nan() || lonw.is_nan() {
            dbg!(rw, ww);
        } else {
            return Ok(Some(LocationResponse::new(latw, lonw, rw)));
        }
    }

    Ok(None)
}

/// Main entrypoint to geolocate a client.
#[post("/v1/geolocate")]
pub async fn service(
    data: Result<web::Json<LocationRequest>, Error>,
    pool: web::Data<PgPool>,
    mmdb: web::Data<Option<MMDB>>,
    req: HttpRequest,
) -> actix_web::Result<HttpResponse> {
    let data = match data {
        Ok(v) => v.into_inner(),
        // Firefox sends `Content-Type: application/json` with an empty body
        Err(_)
            if req.headers().get(header::CONTENT_LENGTH)
                == Some(&HeaderValue::from_static("0")) =>
        {
            LocationRequest::default()
        }
        Err(e) => return Err(e),
    };
    let pool = pool.into_inner();

    if let Some(location_response) = geolocate_wifi(data.wifi_access_points.clone(), pool.clone()).await? {
        return location_response.respond();
    }

    // todo: this is awful
    for x in data.cell_towers {
        if let Some(unit) = x.psc {
            let row = query_as!(Bounds,"select min_lat, min_lon, max_lat, max_lon from cell where radio = $1 and country = $2 and network = $3 and area = $4 and cell = $5 and unit = $6",
                x.radio_type as i16, x.mobile_country_code, x.mobile_network_code, x.location_area_code, x.cell_id, unit
            ).fetch_optional(&*pool).await.map_err(ErrorInternalServerError)?;
            if let Some(row) = row {
                return LocationResponse::from(row).respond();
            }

            let row = query!("select lat, lon, radius from mls_cell where radio = $1 and country = $2 and network = $3 and area = $4 and cell = $5 and unit = $6",
                x.radio_type as i16, x.mobile_country_code, x.mobile_network_code, x.location_area_code, x.cell_id, unit
            ).fetch_optional(&*pool).await.map_err(ErrorInternalServerError)?;
            if let Some(row) = row {
                return LocationResponse::new(row.lat, row.lon, row.radius.max(50.0)).respond();
            }
        } else {
            let row = query_as!(Bounds,"select min_lat, min_lon, max_lat, max_lon from cell where radio = $1 and country = $2 and network = $3 and area = $4 and cell = $5",
                x.radio_type as i16, x.mobile_country_code, x.mobile_network_code, x.location_area_code, x.cell_id
            ).fetch_optional(&*pool).await.map_err(ErrorInternalServerError)?;
            if let Some(row) = row {
                return LocationResponse::from(row).respond();
            }

            let row = query!("select lat, lon, radius from mls_cell where radio = $1 and country = $2 and network = $3 and area = $4 and cell = $5",
                x.radio_type as i16, x.mobile_country_code, x.mobile_network_code, x.location_area_code, x.cell_id
            ).fetch_optional(&*pool).await.map_err(ErrorInternalServerError)?;
            if let Some(row) = row {
                return LocationResponse::new(row.lat, row.lon, row.radius.max(50.0)).respond();
            }
        }
    }

    let consider_ip =
        data.consider_ip.unwrap_or(true) && data.fallbacks.unwrap_or_default().ipf.unwrap_or(true);
    if consider_ip {
        let ip = req
            .headers()
            .get("X-Forwarded-For")
            .and_then(|x| x.to_str().ok())
            .and_then(|x| IpAddr::from_str(x).ok())
            .context("failed to get client ip address")
            .map_err(ErrorInternalServerError)?;

        if let Some(mmdb) = mmdb.get_ref() {
            if let Some(location) =
                crate::geoip::lookup(mmdb, ip).map_err(ErrorInternalServerError)?
            {
                return Ok(HttpResponse::Ok().json(json!({
                    "license": crate::geoip::LICENSE,
                    "location": location,
                    "accuracy": crate::geoip::LOCATION_ACCURACY,
                    "fallback": "ipf"
                })));
            }
        }
    }

    Ok(HttpResponse::NotFound().json(json!(
        {
            "error": {
                "errors": [{
                    "domain": "geolocation",
                    "reason": "notFound",
                    "message": "No location could be estimated based on the data provided",
                }],
                "code": 404,
                "message": "Not found",
            }
        }
    )))
}
