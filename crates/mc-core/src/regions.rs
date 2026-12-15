//! Region presets (`config/regions.toml`), read without allocating. The one reader of the file:
//! the device's region list (`mc_ui::regions`) and the firmware's build-time region
//! (`OXYMESH_REGION`, `docs/spec/air.md` §6) both go through it.

/// The region presets.
pub const REGIONS: &str = include_str!("../../../config/regions.toml");

/// A region's radio: frequency, bandwidth, spreading factor, coding rate (5 to 8 for 4/5 to 4/8).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Preset {
    pub freq_khz: u32,
    pub bw_hz: u32,
    pub sf: u8,
    pub cr: u8,
}

impl Preset {
    /// Within what the companion protocol's `SET_RADIO_PARAMS` accepts
    /// (`docs/spec/companion.md`): 150 to 2500 MHz, 7 to 500 kHz, SF 5 to 12, CR 5 to 8.
    pub fn is_valid(&self) -> bool {
        (150_000..=2_500_000).contains(&self.freq_khz)
            && (7_000..=500_000).contains(&self.bw_hz)
            && (5..=12).contains(&self.sf)
            && (5..=8).contains(&self.cr)
    }
}

/// The ids of the `[id]` sections of `src`, in file order.
pub fn ids(src: &str) -> impl Iterator<Item = &str> {
    src.lines().filter_map(section)
}

/// The value of `key` in section `[id]` of `src`. A quoted value is taken between its quotes
/// (it may hold `#`); otherwise a `#` starts a comment.
pub fn field<'a>(src: &'a str, id: &str, key: &str) -> Option<&'a str> {
    let mut inside = false;
    for line in src.lines() {
        if let Some(s) = section(line) {
            if inside {
                return None;
            }
            inside = s == id;
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        if !inside || k.trim() != key {
            continue;
        }
        let v = v.trim_start();
        return Some(match v.strip_prefix('"') {
            Some(q) => q.split('"').next().unwrap_or(""),
            None => v.split('#').next().unwrap_or("").trim(),
        });
    }
    None
}

/// The preset of region `id` in `src`. `None` if the region is missing, a value is absent or
/// unreadable, or the preset is not [valid](Preset::is_valid).
pub fn preset(src: &str, id: &str) -> Option<Preset> {
    let num = |key| field(src, id, key).and_then(|v| v.parse::<u32>().ok());
    let p = Preset {
        freq_khz: num("freq_khz")?,
        bw_hz: num("bw_hz")?,
        sf: u8::try_from(num("sf")?).ok()?,
        cr: u8::try_from(num("cr")?).ok()?,
    };
    p.is_valid().then_some(p)
}

/// `[id]`, with an optional comment after it.
fn section(line: &str) -> Option<&str> {
    let line = line.split('#').next().unwrap_or("").trim();
    line.strip_prefix('[').and_then(|l| l.strip_suffix(']'))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The values of `config/regions.toml` (pinned here only; other tests read them).
    #[test]
    fn the_config_presets() {
        let p = |freq_khz, bw_hz, sf, cr| {
            Some(Preset {
                freq_khz,
                bw_hz,
                sf,
                cr,
            })
        };
        assert!(ids(REGIONS).eq(["fr", "us"]));
        assert_eq!(preset(REGIONS, "fr"), p(869_618, 62_500, 8, 8));
        assert_eq!(preset(REGIONS, "us"), p(910_525, 62_500, 7, 5));
        assert_eq!(field(REGIONS, "fr", "scope"), Some("fr"));
        assert_eq!(field(REGIONS, "us", "scope"), None);
        assert_eq!(field(REGIONS, "us", "name"), Some("USA"));
    }

    #[test]
    fn an_unknown_region_has_no_preset() {
        assert_eq!(preset(REGIONS, "xx"), None);
        assert_eq!(preset(REGIONS, ""), None);
        assert_eq!(preset(REGIONS, "u"), None);
    }

    #[test]
    fn an_incomplete_or_unreadable_region_has_no_preset() {
        for src in [
            "[a]\nfreq_khz = 910525\nbw_hz = 62500\nsf = 7\n\n[b]\ncr = 5\n",
            "[a]\nfreq_khz = 910.525\nbw_hz = 62500\nsf = 7\ncr = 5\n",
            "[a]\nfreq_khz = 0\nbw_hz = 62500\nsf = 7\ncr = 5\n",
            "[a]\nfreq_khz = 910525\nbw_hz = 62500\nsf = 13\ncr = 5\n",
            "[a]\nfreq_khz = 910525\nbw_hz = 62500\nsf = 300\ncr = 5\n",
            "[a]\nfreq_khz = 910525\nbw_hz = 1\nsf = 7\ncr = 5\n",
        ] {
            assert_eq!(preset(src, "a"), None, "{src}");
        }
    }

    #[test]
    fn comments_quotes_and_the_next_section() {
        let src = "[a] # first\nfreq_khz = 910525 # kHz\nbw_hz = 62500\nsf = 7\ncr = 5\nname = \"A # 1\" # n\n[b]\nscope = \"#b\"\ncr = 9\n";
        assert_eq!(
            preset(src, "a"),
            Some(Preset {
                freq_khz: 910_525,
                bw_hz: 62_500,
                sf: 7,
                cr: 5
            })
        );
        assert_eq!(field(src, "a", "name"), Some("A # 1"));
        assert_eq!(field(src, "a", "scope"), None);
        assert_eq!(field(src, "b", "scope"), Some("#b"));
    }
}
