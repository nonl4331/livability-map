use crate::geo::{LatLon, haversine_km, initial_bearing_deg};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TravelMode {
    Transit,
    Walk,
    Cycle,
    Drive,
}

impl TravelMode {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Transit => "Transit",
            Self::Walk => "Walk",
            Self::Cycle => "Cycle",
            Self::Drive => "Drive",
        }
    }

    pub fn all() -> [Self; 4] {
        [Self::Transit, Self::Walk, Self::Cycle, Self::Drive]
    }
}

/// User-defined personal destination (Work, University, Family, Gym, Partner's work).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PersonalAnchor {
    pub id: String,
    pub name: String,
    pub coord: LatLon,
    pub mode: TravelMode,
    /// Optional hard dealbreaker ceiling in minutes (e.g., `Some(35.0)`).
    pub max_minutes: Option<f32>,
    /// Ideal commute ceiling (utility = 1.0 below `ideal_minutes`).
    pub ideal_minutes: f32,
    /// Relative weight in composite scoring (`0.0..=1.0`).
    pub weight: f32,
    pub enabled: bool,
}

impl PersonalAnchor {
    pub fn default_melbourne_work() -> Self {
        Self {
            id: "work_cbd".into(),
            name: "Work (Collins St CBD)".into(),
            coord: LatLon::new(-37.8165, 144.9665),
            mode: TravelMode::Transit,
            max_minutes: Some(40.0),
            ideal_minutes: 15.0,
            weight: 0.28,
            enabled: true,
        }
    }

    /// Evaluate normalized utility `[0, 1]` from travel minutes.
    pub fn utility_for_minutes(&self, minutes: f32) -> f32 {
        let excess = (minutes - self.ideal_minutes).max(0.0);
        let scale = self
            .max_minutes
            .map(|m| (m - self.ideal_minutes).max(10.0))
            .unwrap_or(25.0);
        (-(excess / scale).powf(1.35)).exp().clamp(0.0, 1.0)
    }

    pub fn violates_max(&self, minutes: f32) -> bool {
        self.enabled && self.max_minutes.is_some_and(|m| minutes > m)
    }
}

/// Composable spatial relationship relative to any regional landmark.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum LandmarkRelationKind {
    /// Closer is better (free zone `0..ideal_km`, decays beyond).
    Proximity { ideal_km: f32, decay_km: f32 },
    /// Farther than `min_km` is better (e.g. avoid airport noise).
    AvoidanceBuffer { min_km: f32, clear_km: f32 },
    /// Sweet-spot ring: ideal inside `[low_km, high_km]`, penalized inside and outside.
    SweetSpotBand {
        low_km: f32,
        high_km: f32,
        falloff_km: f32,
    },
    /// Preferred compass sector from landmark (0°=N, 90°=E, 180°=S, 270°=W).
    BearingSector {
        center_deg: f32,
        half_width_deg: f32,
    },
}

impl LandmarkRelationKind {
    pub fn short_label(&self) -> String {
        match *self {
            Self::Proximity { ideal_km, .. } => format!("≤ {ideal_km:.0} km"),
            Self::AvoidanceBuffer { min_km, .. } => format!("> {min_km:.0} km away"),
            Self::SweetSpotBand {
                low_km, high_km, ..
            } => format!("{low_km}–{high_km} km band"),
            Self::BearingSector {
                center_deg,
                half_width_deg,
            } => format!("{center_deg:.0}° ±{half_width_deg:.0}°"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LandmarkRelation {
    pub id: String,
    pub label: String,
    pub landmark_id: String,
    pub landmark_name: String,
    pub landmark_coord: LatLon,
    pub kind: LandmarkRelationKind,
    pub weight: f32,
    pub enabled: bool,
    pub hard_dealbreaker: bool,
    /// Render dotted distance band / sector rings on the map when Landmark Distance Band overlay is active.
    pub show_on_map: bool,
}

impl LandmarkRelation {
    pub fn default_melbourne_relations() -> Vec<Self> {
        vec![
            Self {
                id: "cbd_band".into(),
                label: "CBD Sweet Spot (1.5–10 km)".into(),
                landmark_id: "melb_cbd".into(),
                landmark_name: "Melbourne CBD".into(),
                landmark_coord: LatLon::new(-37.8183, 144.9671),
                kind: LandmarkRelationKind::SweetSpotBand {
                    low_km: 1.5,
                    high_km: 10.0,
                    falloff_km: 6.0,
                },
                weight: 0.14,
                enabled: true,
                hard_dealbreaker: false,
                show_on_map: true,
            },
            Self {
                id: "airport_avoid".into(),
                label: "Avoid Airport Noise (> 6 km)".into(),
                landmark_id: "mel_airport".into(),
                landmark_name: "Melbourne Airport".into(),
                landmark_coord: LatLon::new(-37.6690, 144.8410),
                kind: LandmarkRelationKind::AvoidanceBuffer {
                    min_km: 6.0,
                    clear_km: 14.0,
                },
                weight: 0.08,
                enabled: true,
                hard_dealbreaker: true,
                show_on_map: false,
            },
            Self {
                id: "bay_proximity".into(),
                label: "Port Phillip Bay Proximity".into(),
                landmark_id: "port_phillip_st_kilda".into(),
                landmark_name: "St Kilda Beach".into(),
                landmark_coord: LatLon::new(-37.8640, 144.9729),
                kind: LandmarkRelationKind::Proximity {
                    ideal_km: 2.0,
                    decay_km: 8.5,
                },
                weight: 0.06,
                enabled: false,
                hard_dealbreaker: false,
                show_on_map: false,
            },
        ]
    }

    /// Returns `(utility_0_to_1, raw_metric_value, failed_hard_constraint)`.
    pub fn evaluate(&self, pt: LatLon) -> (f32, f32, bool) {
        let dist_km = haversine_km(self.landmark_coord, pt) as f32;
        match self.kind {
            LandmarkRelationKind::Proximity { ideal_km, decay_km } => {
                let excess = (dist_km - ideal_km).max(0.0);
                let u = (-(excess / decay_km.max(0.5)).powf(1.3)).exp().clamp(0.0, 1.0);
                let failed = self.hard_dealbreaker && dist_km > ideal_km + decay_km * 1.5;
                (u, dist_km, failed)
            }
            LandmarkRelationKind::AvoidanceBuffer { min_km, clear_km } => {
                let span = (clear_km - min_km).max(0.5);
                let u = ((dist_km - min_km) / span).clamp(0.0, 1.0);
                let failed = self.hard_dealbreaker && dist_km < min_km;
                (u, dist_km, failed)
            }
            LandmarkRelationKind::SweetSpotBand {
                low_km,
                high_km,
                falloff_km,
            } => {
                let u = if dist_km >= low_km && dist_km <= high_km {
                    1.0
                } else {
                    let d = if dist_km < low_km {
                        low_km - dist_km
                    } else {
                        dist_km - high_km
                    };
                    (-((d / falloff_km.max(0.5)).powi(2))).exp().clamp(0.0, 1.0)
                };
                let failed = self.hard_dealbreaker && (dist_km < low_km * 0.5 || dist_km > high_km + falloff_km * 2.0);
                (u, dist_km, failed)
            }
            LandmarkRelationKind::BearingSector {
                center_deg,
                half_width_deg,
            } => {
                let bearing = initial_bearing_deg(self.landmark_coord, pt) as f32;
                let diff = ((bearing - center_deg + 540.0) % 360.0 - 180.0).abs();
                let u = if diff <= half_width_deg {
                    1.0
                } else {
                    let over = diff - half_width_deg;
                    (1.0 - (over / 90.0).clamp(0.0, 1.0)).powi(2)
                };
                let failed = self.hard_dealbreaker && diff > half_width_deg * 1.5;
                (u, bearing, failed)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn landmark_relations_evaluate_correctly() {
        let rels = LandmarkRelation::default_melbourne_relations();
        let fitzroy = LatLon::new(-37.8005, 144.9785);
        // Fitzroy is ~2.2 km from CBD -> inside 1.5..10 km sweet spot.
        let (u_cbd, dist, failed) = rels[0].evaluate(fitzroy);
        assert!((u_cbd - 1.0).abs() < 1e-4, "u_cbd={u_cbd}, dist={dist}");
        assert!(!failed);

        // Near airport (< 6 km) should fail AvoidanceBuffer hard dealbreaker.
        let near_airport = LatLon::new(-37.6800, 144.8500);
        let (u_air, _, failed_air) = rels[1].evaluate(near_airport);
        assert!(u_air < 0.05);
        assert!(failed_air);
    }
}
