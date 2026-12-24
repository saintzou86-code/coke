//! `coke\coke-range.ini`: keys, colours and precision of the line-of-sight tool.

use super::Stance;
use crate::config::{ini_content, parse_hotkey};
use crate::*;
use std::sync::OnceLock;

const FILE: &str = "coke-range.ini";
pub(super) const CELLS: [f32; 4] = [2.0, 4.0, 8.0, 16.0];

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Settings {
    pub(super) enabled: bool,
    /// Virtual key that shows the view while held; 0 is off.
    pub(super) hold_key: i32,
    pub(super) toggle: bool,
    pub(super) stance: Stance,
    /// Heights of the low and the tall target in metres.
    pub(super) targets: [f32; 2],
    /// Red, green, blue and opacity for hidden, tall-only and visible ground.
    pub(super) colours: [[f32; 4]; 3],
    pub(super) finest_cell: f32,
    /// 0 picks a number from the processor.
    pub(super) threads: usize,
    pub(super) check: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: true,
            hold_key: i32::from(b'C'),
            toggle: true,
            stance: Stance::Kneeling,
            targets: [1.25, 2.55],
            colours: [
                [0.10, 0.01, 0.02, 0.58],
                [0.80, 0.42, 0.04, 0.30],
                [0.30, 0.90, 0.35, 0.13],
            ],
            finest_cell: 2.0,
            threads: 0,
            check: false,
        }
    }
}

pub(super) fn settings() -> &'static Settings {
    static SETTINGS: OnceLock<Settings> = OnceLock::new();
    SETTINGS.get_or_init(|| {
        let path = exe_dir().join(MOD_DIR).join(FILE);
        let Ok(text) = std::fs::read_to_string(&path) else {
            log(&format!("cokesight: no {FILE}, using the defaults"));
            return Settings::default();
        };
        let (settings, rejected) = parse(&text);
        for line in rejected {
            log(&format!("cokesight: {FILE}: ignored `{line}`"));
        }
        settings
    })
}

fn parse(text: &str) -> (Settings, Vec<String>) {
    let mut settings = Settings::default();
    let mut rejected = Vec::new();
    for raw in text.lines() {
        let line = ini_content(raw);
        if line.is_empty() || line.starts_with('[') {
            continue;
        }
        let applied = line
            .split_once('=')
            .and_then(|(key, value)| apply(&mut settings, key.trim(), value.trim()));
        if applied.is_none() {
            rejected.push(line.to_string());
        }
    }
    let [low, tall] = &mut settings.targets;
    *tall = tall.max(*low);
    (settings, rejected)
}

fn apply(settings: &mut Settings, key: &str, value: &str) -> Option<()> {
    let key = key.to_ascii_lowercase();
    if let Some((shade, part)) = key.split_once('_')
        && let Some(index) = ["hidden", "tall", "visible"]
            .iter()
            .position(|s| *s == shade)
        && matches!(part, "color" | "opacity")
    {
        let colour = &mut settings.colours[index];
        if part == "opacity" {
            colour[3] = number(value, 0.0, 100.0)? / 100.0;
        } else {
            colour[..3].copy_from_slice(&rgb(value)?);
        }
        return Some(());
    }
    match key.as_str() {
        "enabled" => settings.enabled = switch(value)?,
        "hold_key" => settings.hold_key = virtual_key(value)?,
        "ctrl_shift_t" => settings.toggle = switch(value)?,
        "stance" => {
            settings.stance = match value.to_ascii_lowercase().as_str() {
                "prone" => Stance::Prone,
                "kneeling" => Stance::Kneeling,
                "standing" => Stance::Standing,
                _ => return None,
            }
        }
        "low_target" => settings.targets[0] = number(value, 0.1, 20.0)?,
        "tall_target" => settings.targets[1] = number(value, 0.1, 20.0)?,
        "finest_cell" => {
            let cell = number(value, 2.0, 16.0)?;
            settings.finest_cell = CELLS.into_iter().find(|c| *c == cell)?;
        }
        "threads" => settings.threads = value.parse().ok().filter(|n| *n <= 32)?,
        "check" => settings.check = switch(value)?,
        _ => return None,
    }
    Some(())
}

fn switch(value: &str) -> Option<bool> {
    match value.to_ascii_lowercase().as_str() {
        "1" | "on" | "yes" | "true" => Some(true),
        "0" | "off" | "no" | "false" => Some(false),
        _ => None,
    }
}

fn number(value: &str, low: f32, high: f32) -> Option<f32> {
    value
        .trim_end_matches('%')
        .parse()
        .ok()
        .filter(|v| (low..=high).contains(v))
}

fn rgb(value: &str) -> Option<[f32; 3]> {
    if value.len() != 6 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let bits = u32::from_str_radix(value, 16).ok()?;
    Some([16, 8, 0].map(|shift| (bits >> shift & 0xff) as f32 / 255.0))
}

/// `C`, `7`, `F5` or `off`. A lone digit is the digit key, not an F-key.
fn virtual_key(value: &str) -> Option<i32> {
    if let [key] = value.as_bytes()
        && key.is_ascii_alphanumeric()
    {
        return Some(i32::from(key.to_ascii_uppercase()));
    }
    let off = matches!(value.to_ascii_lowercase().as_str(), "off" | "none");
    if !off && !value.starts_with(['f', 'F']) {
        return None;
    }
    parse_hotkey(value).map(|n| if n == 0 { 0 } else { 0x6f + i32::from(n) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shipped_file_matches_the_defaults() {
        let text = include_str!("../../mods/coke-range/coke-range.ini");
        let (settings, rejected) = parse(text);
        assert_eq!(rejected, Vec::<String>::new());
        let defaults = Settings::default();
        for (shipped, default) in settings.colours.iter().zip(defaults.colours) {
            for (a, b) in shipped.iter().zip(default) {
                assert!((a - b).abs() < 0.003, "{a} {b}");
            }
        }
        let colours = defaults.colours;
        assert_eq!(
            Settings {
                colours,
                ..settings
            },
            defaults
        );
    }

    #[test]
    fn keys_can_be_letters_digits_or_function_keys() {
        assert_eq!(virtual_key("c"), Some(0x43));
        assert_eq!(virtual_key("7"), Some(0x37));
        assert_eq!(virtual_key("f"), Some(0x46));
        assert_eq!(virtual_key("F5"), Some(0x74));
        assert_eq!(virtual_key("off"), Some(0));
        assert_eq!(virtual_key("F13"), None);
        assert_eq!(virtual_key("12"), None);
        assert_eq!(virtual_key("ctrl"), None);
    }

    #[test]
    fn bad_values_are_reported_and_keep_the_default() {
        let (settings, rejected) =
            parse("hold_key=ctrl\nfinest_cell=3\nhidden_color=red\nnonsense\nthreads=4 ; four\n");
        assert_eq!(rejected.len(), 4);
        assert_eq!(settings.hold_key, 0x43);
        assert_eq!(settings.threads, 4);
    }

    #[test]
    fn the_tall_target_is_never_below_the_low_one() {
        let (settings, _) = parse("low_target=3\ntall_target=2");
        assert_eq!(settings.targets, [3.0, 3.0]);
    }
}
