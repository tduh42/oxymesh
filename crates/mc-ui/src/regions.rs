//! Region presets from `config/regions.toml` (the source of truth), read through
//! `mc_core::regions`, the one reader of that file.

use alloc::string::String;
use alloc::vec::Vec;

use mc_core::regions::{REGIONS, field, ids, preset};
const EU868: &str = include_str!("../../../config/eu868.toml");

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Region {
    pub id: String,
    pub name: String,
    pub freq_khz: u32,
    pub bw_hz: u32,
    pub sf: u8,
    pub cr: u8,
    /// The flood scope the region names (`scope`), empty if none.
    pub scope: String,
}

pub fn presets() -> Vec<Region> {
    parse(REGIONS)
}

/// Every complete region of `src`, in file order; one without a valid preset is left out.
fn parse(src: &str) -> Vec<Region> {
    ids(src)
        .filter_map(|id| {
            let p = preset(src, id)?;
            Some(Region {
                id: String::from(id),
                name: String::from(field(src, id, "name").unwrap_or(id)),
                freq_khz: p.freq_khz,
                bw_hz: p.bw_hz,
                sf: p.sf,
                cr: p.cr,
                scope: String::from(field(src, id, "scope").unwrap_or("")),
            })
        })
        .collect()
}

/// The regulatory sub-band a frequency falls in (`config/eu868.toml`): its name and its duty
/// cycle in hundredths of a percent (1000 = 10 %).
pub fn duty_rule(freq_khz: u32) -> Option<(String, u32)> {
    let hz = u64::from(freq_khz) * 1000;
    let mut name = String::new();
    let (mut low, mut high, mut duty) = (0u64, 0u64, 0u32);
    let mut found = None;
    let mut close = |name: &str, low: u64, high: u64, duty: u32| {
        if found.is_none() && low <= hz && hz <= high && high > 0 {
            found = Some((String::from(name), duty));
        }
    };
    for line in EU868.lines().map(str::trim) {
        if line == "[[rule]]" {
            close(&name, low, high, duty);
            (low, high, duty) = (0, 0, 0);
            name.clear();
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let v = v.trim().trim_matches('"');
        match k.trim() {
            "name" => name = String::from(v),
            "low_hz" => low = v.parse().unwrap_or(0),
            "high_hz" => high = v.parse().unwrap_or(0),
            "duty_percent" => duty = centi(v),
            _ => {}
        }
    }
    close(&name, low, high, duty);
    found
}

/// "10.0" → 1000, "0.1" → 10.
fn centi(v: &str) -> u32 {
    let (i, f) = v.split_once('.').unwrap_or((v, ""));
    let f2: String = f.chars().chain(core::iter::repeat('0')).take(2).collect();
    i.parse::<u32>().unwrap_or(0) * 100 + f2.parse::<u32>().unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Names and scopes of the config's regions; their radio values are pinned in
    /// `mc_core::regions`.
    #[test]
    fn regions_of_the_config_with_their_names_and_scopes() {
        let p = presets();
        let got: Vec<_> = p
            .iter()
            .map(|r| (r.id.as_str(), r.name.as_str(), r.scope.as_str()))
            .collect();
        assert_eq!(got, [("fr", "France", "fr"), ("us", "USA", "")]);
    }

    #[test]
    fn a_region_without_a_valid_preset_is_left_out() {
        let src =
            "[a]\nname = \"A\"\nfreq_khz = 910525\nbw_hz = 62500\nsf = 7\ncr = 5\n[b]\nsf = 7\n";
        let got: Vec<_> = parse(src).into_iter().map(|r| r.id).collect();
        assert_eq!(got, ["a"]);
    }

    #[test]
    fn duty_rule_of_the_french_frequency() {
        assert_eq!(duty_rule(869_618), Some((String::from("g3"), 1000)));
        assert_eq!(duty_rule(868_100), Some((String::from("g1"), 100)));
        assert_eq!(duty_rule(915_000), None);
    }
}
