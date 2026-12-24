//! Right click on the map sends the selected units there, as in an RTS.
//! The host owns the click and the engine calls; this mod only picks the order.

#![allow(clippy::missing_safety_doc)]

use coke_host::{
    COKE_HOST_V9_SIZE, CokeHost, ORDER_FIRST, ORDER_KEY_CLEAR, ORDER_KEY_NEXT_WAYPOINT,
    ORDER_KEY_PAUSE, ORDER_KEY_PREVIOUS_WAYPOINT,
};
use std::ffi::CString;
use std::path::PathBuf;
use std::sync::OnceLock;

const FILE: &str = "coke-rts.ini";
const VK_SHIFT: i32 = 0x10;
const VK_CONTROL: i32 = 0x11;
const VK_ALT: i32 = 0x12;

/// In the engine's numbering, starting at `ORDER_FIRST`.
const COMMANDS: [&str; 11] = [
    "fast",
    "quick",
    "move",
    "slow",
    "hunt",
    "assault",
    "reverse",
    "blast",
    "mark mines",
    "clear mines",
    "hull down",
];

static HOST: OnceLock<CokeHost> = OnceLock::new();
static CONFIG: OnceLock<Config> = OnceLock::new();

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Config {
    enabled: bool,
    /// `None` leaves the click to the game.
    plain: Option<u32>,
    ctrl: Option<u32>,
    alt: Option<u32>,
    shift_appends: bool,
    /// Virtual keys; `None` is off.
    previous_waypoint: Option<i32>,
    next_waypoint: Option<i32>,
    clear_orders: Option<i32>,
    pause: Option<i32>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: true,
            plain: command("quick"),
            ctrl: command("hunt"),
            alt: command("move"),
            shift_appends: true,
            previous_waypoint: key("mouse4"),
            next_waypoint: key("mouse5"),
            clear_orders: key("v"),
            pause: key("space"),
        }
    }
}

fn command(name: &str) -> Option<u32> {
    COMMANDS
        .iter()
        .position(|c| *c == name)
        .map(|i| ORDER_FIRST + i as u32)
}

fn order(value: &str) -> Option<Option<u32>> {
    if value == "off" {
        return Some(None);
    }
    command(&value.replace(['_', '-'], " ")).map(Some)
}

/// F9 to F11 are the host's or a system key.
fn key(name: &str) -> Option<i32> {
    match name.as_bytes() {
        b"mouse4" => Some(0x05),
        b"mouse5" => Some(0x06),
        b"space" => Some(0x20),
        [c] if c.is_ascii_alphanumeric() => Some(c.to_ascii_uppercase().into()),
        [b'f', n @ b'1'..=b'8'] => Some(0x70 + i32::from(n - b'1')),
        b"f12" => Some(0x7b),
        _ => None,
    }
}

fn binding(value: &str) -> Option<Option<i32>> {
    if value == "off" {
        return Some(None);
    }
    key(value).map(Some)
}

fn flag(value: &str) -> Option<bool> {
    match value {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// Returns the settings and the lines that were not understood.
fn parse(text: &str) -> (Config, Vec<String>) {
    let mut config = Config::default();
    let mut rejected = Vec::new();
    for raw in text.lines() {
        let line = raw
            .trim_start_matches('\u{feff}')
            .split([';', '#'])
            .next()
            .unwrap_or_default()
            .trim();
        if line.is_empty() {
            continue;
        }
        let (key, value) = line.split_once('=').unwrap_or((line, ""));
        let value = value.trim().to_ascii_lowercase();
        let applied = match key.trim().to_ascii_lowercase().as_str() {
            "enabled" => flag(&value).map(|v| config.enabled = v),
            "right_click" => order(&value).map(|v| config.plain = v),
            "ctrl_right_click" => order(&value).map(|v| config.ctrl = v),
            "alt_right_click" => order(&value).map(|v| config.alt = v),
            "shift_adds_waypoint" => flag(&value).map(|v| config.shift_appends = v),
            "previous_waypoint" => binding(&value).map(|v| config.previous_waypoint = v),
            "next_waypoint" => binding(&value).map(|v| config.next_waypoint = v),
            "clear_orders" => binding(&value).map(|v| config.clear_orders = v),
            "pause" => binding(&value).map(|v| config.pause = v),
            _ => None,
        };
        if applied.is_none() {
            rejected.push(line.to_string());
        }
    }
    (config, rejected)
}

fn log(text: &str) {
    if let Some(f) = HOST.get().and_then(|h| h.log)
        && let Ok(text) = CString::new(text)
    {
        unsafe { f(text.as_ptr()) };
    }
}

fn config_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    Some(exe.parent()?.join("coke").join(FILE))
}

fn load_config() -> Config {
    let Some(text) = config_path().and_then(|p| std::fs::read_to_string(p).ok()) else {
        log(&format!("coke-rts: no {FILE}, using the defaults"));
        return Config::default();
    };
    let (config, rejected) = parse(&text);
    for line in rejected {
        log(&format!("coke-rts: {FILE}: ignored `{line}`"));
    }
    config
}

fn key_down(vk: i32) -> bool {
    HOST.get()
        .and_then(|h| h.key_down)
        .is_some_and(|f| unsafe { f(vk) } != 0)
}

unsafe extern "system" fn right_click() -> i32 {
    let (Some(config), Some(order_move)) = (CONFIG.get(), HOST.get().and_then(|h| h.order_move))
    else {
        return 0;
    };
    let command = if key_down(VK_CONTROL) {
        config.ctrl
    } else if key_down(VK_ALT) {
        config.alt
    } else {
        config.plain
    };
    let Some(command) = command else {
        return 0;
    };
    let append = config.shift_appends && key_down(VK_SHIFT);
    unsafe { order_move(command, i32::from(append)) };
    // Used up even when out of reach: the engine would drop the selection.
    1
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn coke_init(host: *const CokeHost) -> i32 {
    let Some(host) = (unsafe { CokeHost::copy_from_raw(host) }) else {
        return 0;
    };
    if host.api_version < 10 || host.size as usize <= COKE_HOST_V9_SIZE {
        return 0;
    }
    let set_order_hook = host.set_order_hook;
    let bind_order_key = host.bind_order_key;
    let _ = HOST.set(host);
    let config = *CONFIG.get_or_init(load_config);
    if !config.enabled {
        log("coke-rts: disabled in the settings");
        return 0;
    }
    if !set_order_hook.is_some_and(|f| unsafe { f(Some(right_click)) } != 0) {
        log("coke-rts: this game build has no [orders] profile block");
        return 0;
    }
    for (name, vk, action) in [
        (
            "previous_waypoint",
            config.previous_waypoint,
            ORDER_KEY_PREVIOUS_WAYPOINT,
        ),
        (
            "next_waypoint",
            config.next_waypoint,
            ORDER_KEY_NEXT_WAYPOINT,
        ),
        ("clear_orders", config.clear_orders, ORDER_KEY_CLEAR),
        ("pause", config.pause, ORDER_KEY_PAUSE),
    ] {
        if let Some(vk) = vk
            && !bind_order_key.is_some_and(|f| unsafe { f(vk, action) } != 0)
        {
            log(&format!(
                "coke-rts: {FILE}: the key for {name} is already used"
            ));
        }
    }
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shipped_file_matches_the_defaults() {
        let (config, rejected) = parse(include_str!("../coke-rts.ini"));
        assert_eq!(config, Config::default());
        assert!(rejected.is_empty(), "{rejected:?}");
    }

    #[test]
    fn reads_orders_and_reports_mistakes() {
        let (config, rejected) = parse("right_click = Mark_Mines\nalt_right_click=off\nctrl=1\n");
        assert_eq!(config.plain, Some(9));
        assert_eq!(config.alt, None);
        assert_eq!(config.ctrl, Some(5));
        assert_eq!(rejected, ["ctrl=1"]);

        let (config, rejected) = parse("pause=F3\nclear_orders=off\nnext_waypoint=x\npause=f9\n");
        assert_eq!(config.pause, Some(0x72));
        assert_eq!(config.clear_orders, None);
        assert_eq!(config.next_waypoint, Some(0x58));
        assert_eq!(rejected, ["pause=f9"]);
    }
}
