//! Sets how often teams look for enemies, by changing the two timer periods the
//! engine gives every new or loaded team.

#![allow(clippy::missing_safety_doc)]

use coke_host::{COKE_HOST_V2_SIZE, CokeHost};
use core::ffi::c_void;
use std::ffi::CString;
use std::path::PathBuf;

const FILE: &str = "coke-spot.ini";
const PAGE_EXECUTE_READWRITE: u32 = 0x40;
const CHUNK: usize = 0x10000;

/// `push 7000; lea ecx, [esi+2E0h]; call set; push 2200; lea ecx, [esi+2F4h]; call`.
/// `None` is a call displacement, which differs per build.
const SITE: [Option<u8>; 28] = {
    const fn b(v: u8) -> Option<u8> {
        Some(v)
    }
    [
        b(0x68),
        b(0x58),
        b(0x1b),
        b(0),
        b(0),
        b(0x8d),
        b(0x8e),
        b(0xe0),
        b(0x02),
        b(0),
        b(0),
        b(0xe8),
        None,
        None,
        None,
        None,
        b(0x68),
        b(0x98),
        b(0x08),
        b(0),
        b(0),
        b(0x8d),
        b(0x8e),
        b(0xf4),
        b(0x02),
        b(0),
        b(0),
        b(0xe8),
    ]
};
const INTERVAL_AT: usize = 1;
const MOVING_AT: usize = 17;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn VirtualProtect(addr: *mut c_void, size: usize, new: u32, old: *mut u32) -> i32;
    fn GetCurrentProcess() -> *mut c_void;
    fn FlushInstructionCache(process: *mut c_void, addr: *const c_void, size: usize) -> i32;
}

/// Milliseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Config {
    interval: u32,
    moving: u32,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            interval: 3500,
            moving: 1100,
        }
    }
}

fn millis(value: &str) -> Option<u32> {
    let seconds: f32 = value.parse().ok()?;
    (0.5..=60.0)
        .contains(&seconds)
        .then(|| (seconds * 1000.0).round() as u32)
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
        let value = millis(value.trim());
        let applied = match key.trim().to_ascii_lowercase().as_str() {
            "interval" => value.map(|v| config.interval = v),
            "moving_interval" => value.map(|v| config.moving = v),
            _ => None,
        };
        if applied.is_none() {
            rejected.push(line.to_string());
        }
    }
    (config, rejected)
}

fn log(host: &CokeHost, text: &str) {
    if let Some(f) = host.log
        && let Ok(text) = CString::new(text)
    {
        unsafe { f(text.as_ptr()) };
    }
}

fn config_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    Some(exe.parent()?.join("coke").join(FILE))
}

fn load_config(host: &CokeHost) -> Config {
    let Some(text) = config_path().and_then(|p| std::fs::read_to_string(p).ok()) else {
        log(host, &format!("coke-spot: no {FILE}, using the defaults"));
        return Config::default();
    };
    let (config, rejected) = parse(&text);
    for line in rejected {
        log(host, &format!("coke-spot: {FILE}: ignored `{line}`"));
    }
    config
}

fn matches(bytes: &[u8]) -> impl Iterator<Item = usize> + '_ {
    bytes
        .windows(SITE.len())
        .enumerate()
        .filter(|(_, w)| w.iter().zip(&SITE).all(|(b, s)| s.is_none_or(|s| s == *b)))
        .map(|(at, _)| at)
}

/// The address of the only match in the game's module.
fn find_site(host: &CokeHost) -> Option<usize> {
    let read = host.read_bytes?;
    let base = unsafe { host.module_base?() } as usize;
    let size = unsafe { host.module_size?() } as usize;
    let mut buffer = vec![0u8; CHUNK + SITE.len() - 1];
    let mut found = None;
    for start in (0..size).step_by(CHUNK) {
        let len = buffer.len().min(size - start);
        let part = &mut buffer[..len];
        if unsafe { read((base + start) as u32, part.as_mut_ptr(), len as u32) } == 0 {
            continue;
        }
        for at in matches(part) {
            if found.replace(base + start + at).is_some() {
                return None;
            }
        }
    }
    found
}

unsafe fn patch(site: usize, config: Config) -> bool {
    let page = site as *mut c_void;
    let mut old = 0;
    unsafe {
        if VirtualProtect(page, SITE.len(), PAGE_EXECUTE_READWRITE, &mut old) == 0 {
            return false;
        }
        ((site + INTERVAL_AT) as *mut u32).write_unaligned(config.interval);
        ((site + MOVING_AT) as *mut u32).write_unaligned(config.moving);
        let mut unused = 0;
        VirtualProtect(page, SITE.len(), old, &mut unused);
        FlushInstructionCache(GetCurrentProcess(), page, SITE.len());
    }
    true
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn coke_init(host: *const CokeHost) -> i32 {
    let Some(host) = (unsafe { CokeHost::copy_from_raw(host) }) else {
        return 0;
    };
    if host.api_version < 2 || (host.size as usize) < COKE_HOST_V2_SIZE {
        return 0;
    }
    let config = load_config(&host);
    let Some(site) = find_site(&host) else {
        log(
            &host,
            "coke-spot: this game build is not supported, nothing changed",
        );
        return 0;
    };
    if !unsafe { patch(site, config) } {
        log(&host, "coke-spot: could not change the timers");
        return 0;
    }
    log(
        &host,
        &format!(
            "coke-spot: looking every {} ms, at moving targets every {} ms",
            config.interval, config.moving
        ),
    );
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shipped_file_matches_the_defaults() {
        let (config, rejected) = parse(include_str!("../coke-spot.ini"));
        assert_eq!(config, Config::default());
        assert!(rejected.is_empty(), "{rejected:?}");
    }

    #[test]
    fn rejects_bad_values() {
        let (config, rejected) =
            parse("\u{feff}interval = 7\nmoving_interval=0\ninterval=nan\nspeed=2\n");
        assert_eq!(config.interval, 7000);
        assert_eq!(config.moving, 1100);
        assert_eq!(rejected, ["moving_interval=0", "interval=nan", "speed=2"]);
    }

    #[test]
    fn finds_and_patches_the_periods() {
        let mut code = vec![0xccu8; 5];
        code.extend(SITE.map(|b| b.unwrap_or(0x55)));
        assert_eq!(matches(&code).collect::<Vec<_>>(), [5]);
        assert_eq!(code[5 + INTERVAL_AT..][..4], 7000u32.to_le_bytes());
        assert_eq!(code[5 + MOVING_AT..][..4], 2200u32.to_le_bytes());

        assert!(unsafe { patch(code.as_ptr() as usize + 5, Config::default()) });
        assert_eq!(code[5 + INTERVAL_AT..][..4], 3500u32.to_le_bytes());
        assert_eq!(code[5 + MOVING_AT..][..4], 1100u32.to_le_bytes());
        assert_eq!(matches(&code).count(), 0);
    }
}
