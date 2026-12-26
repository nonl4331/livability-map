//! Matching place names between publishers.

use livability_engine::suburbs::SuburbLayer;
use std::collections::HashMap;

/// Same for `St Kilda East`, `EAST ST KILDA` and `St. Kilda (East)`.
pub fn key(name: &str) -> String {
    let name = name.to_lowercase();
    let mut words: Vec<&str> = name
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(|w| match w {
            "mt" => "mount",
            "saint" => "st",
            "pt" => "point",
            "cbd" => "melbourne",
            w => w,
        })
        .collect();
    words.sort_unstable();
    words.dedup();
    words.concat()
}

/// Suburb indices by [`key`].
pub fn index(suburbs: &SuburbLayer) -> HashMap<String, usize> {
    suburbs.suburbs.iter().enumerate().map(|(i, s)| (key(&s.name), i)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publishers_spell_suburbs_differently() {
        assert_eq!(key("St Kilda East"), key("EAST ST KILDA"));
        assert_eq!(key("Mt Waverley"), key("Mount Waverley"));
        assert_eq!(key("Melbourne CBD"), key("Melbourne"));
        assert_ne!(key("Brunswick East"), key("Brunswick West"));
    }
}
