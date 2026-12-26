//! Are two factors measuring the same thing twice?

use super::Feature;
use crate::state::AppState;
use crate::theme::{SwissPalette, section_header};
use eframe::egui;
use livability_engine::scoring::{FactorConfig, FactorMetric, Place, ScoreInputs};

pub static FEATURE: Feature = Feature {
    id: "overlap",
    name: "Factor overlap check",
    about: "Warns when factors of your profile rise and fall together, so that one quality is counted twice.",
    window: Some(("Factor overlap check", draw)),
    ..Feature::NONE
};

fn ranks(v: &[f32]) -> Vec<f32> {
    let mut order: Vec<usize> = (0..v.len()).collect();
    order.sort_by(|&a, &b| v[a].total_cmp(&v[b]));
    let mut out = vec![0.0; v.len()];
    let mut i = 0;
    while i < order.len() {
        // Equal values share the middle rank.
        let end = (i..order.len()).take_while(|&j| v[order[j]] == v[order[i]]).last().unwrap_or(i);
        order[i..=end].iter().for_each(|&k| out[k] = (i + end) as f32 / 2.0);
        i = end + 1;
    }
    out
}

/// Spearman's rank correlation, −1 to 1. `None` with too few places or no variation.
fn correlation(pairs: &[(f32, f32)]) -> Option<f32> {
    if pairs.len() < 20 {
        return None;
    }
    let (a, b): (Vec<f32>, Vec<f32>) = pairs.iter().copied().unzip();
    let (a, b) = (ranks(&a), ranks(&b));
    let mean = (a.len() - 1) as f32 / 2.0;
    let (mut ab, mut aa, mut bb) = (0.0f32, 0.0f32, 0.0f32);
    for (x, y) in a.iter().zip(&b) {
        let (x, y) = (x - mean, y - mean);
        (ab, aa, bb) = (ab + x * y, aa + x * x, bb + y * y);
    }
    (aa > 0.0 && bb > 0.0).then(|| ab / (aa * bb).sqrt())
}

fn compare(inputs: &ScoreInputs, a: &FactorConfig, b: &FactorConfig) -> Option<f32> {
    let mark = |f, i| inputs.factor_mark(f, Place::Suburb(i));
    let pairs: Vec<(f32, f32)> = (0..inputs.suburbs.len()).filter_map(|i| Some((mark(a, i)?, mark(b, i)?))).collect();
    correlation(&pairs)
}

fn draw(ui: &mut egui::Ui, state: &mut AppState, p: &SwissPalette) {
    let small = |t: String| egui::RichText::new(t).size(10.0).color(p.ink_muted);
    let inputs = state.inputs();
    let profile = state.active_profile();
    let on: Vec<&FactorConfig> = profile
        .factors
        .iter()
        .filter(|f| f.enabled && f.weight > 0.0 && f.metric != FactorMetric::TransitStopWalk && inputs.has_data(f))
        .collect();
    let name = |f: &FactorConfig| inputs.metrics.for_factor(f.metric).map_or(f.name.clone(), |c| c.spec.name.to_owned());
    let mut pairs = Vec::new();
    for (i, a) in on.iter().enumerate() {
        for b in &on[i + 1..] {
            pairs.extend(compare(&inputs, a, b).map(|r| (r, *a, *b)));
        }
    }
    pairs.sort_by(|x, y| y.0.abs().total_cmp(&x.0.abs()));

    ui.label(small(format!("Profile \"{}\", compared over {} suburbs. 1.00 means two factors always rise together, −1.00 that one always falls as the other rises.", profile.name, inputs.suburbs.len())));
    section_header(ui, p, "SAME THING TWICE", Some("0.70 or more"));
    let twins: Vec<_> = pairs.iter().filter(|x| x.0 >= 0.7).collect();
    if twins.is_empty() {
        ui.label("None. Every factor adds something of its own.");
    }
    for (r, a, b) in &twins {
        let weight = 100.0 * (a.weight + b.weight);
        ui.label(format!("{r:.2}  {} and {}: together {weight:.0}% of weight. Consider dropping one or halving both.", name(a), name(b)));
    }
    section_header(ui, p, "PULLING APART", Some("−0.50 or less"));
    let rivals: Vec<_> = pairs.iter().filter(|x| x.0 <= -0.5).collect();
    if rivals.is_empty() {
        ui.label("None. No two factors rule each other out.");
    }
    for (r, a, b) in &rivals {
        ui.label(format!("{r:.2}  {} and {}: few suburbs are good at both.", name(a), name(b)));
    }
    section_header(ui, p, "ALL PAIRS", None);
    egui::ScrollArea::vertical().max_height(220.0).auto_shrink([false, true]).show(ui, |ui| {
        for (r, a, b) in &pairs {
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(format!("{r:+.2}")).size(10.0).monospace());
                ui.label(small(format!("{} · {}", name(a), name(b))));
            });
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn correlation_sees_order_not_scale() {
        let up: Vec<(f32, f32)> = (0..30).map(|i| (i as f32, (i as f32).exp())).collect();
        assert!((correlation(&up).unwrap() - 1.0).abs() < 1e-4);
        let down: Vec<(f32, f32)> = up.iter().map(|&(a, b)| (a, -b)).collect();
        assert!((correlation(&down).unwrap() + 1.0).abs() < 1e-4);
        assert_eq!(correlation(&up[..5]), None);
        assert_eq!(correlation(&[(1.0, 2.0); 30]), None, "no variation");
        assert_eq!(ranks(&[5.0, 1.0, 5.0]), [1.5, 0.0, 1.5]);
    }
}
