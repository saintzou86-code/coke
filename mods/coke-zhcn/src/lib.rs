//! Replaces engine text runs with Simplified Chinese from `coke-zhcn.tsv`.

#![allow(non_snake_case, clippy::missing_safety_doc)]

use coke_host::{COKE_HOST_V8_SIZE, CokeHost, CokeTextRun};
use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::{CString, c_void};
use std::sync::OnceLock;

const FONT_NAME: &str = "Microsoft YaHei UI";
/// The engine places text 0.375 px off the pixel grid.
const PIXEL_OFFSET: f32 = 0.375;
const TEXTURE_2D: u32 = 0x0de1;

struct Entry {
    text: Vec<u16>,
    center: bool,
}

static ENTRIES: OnceLock<HashMap<Vec<u8>, Entry>> = OnceLock::new();

thread_local! {
    static CACHE: RefCell<Cache> = RefCell::new(Cache::default());
}

#[derive(Default)]
struct Cache {
    context: usize,
    labels: HashMap<(u32, Vec<u8>), Option<Label>>,
}

#[derive(Clone, Copy)]
struct Label {
    texture: u32,
    width: i32,
    height: i32,
    rgb: u32,
}

#[repr(C)]
#[derive(Default)]
struct Size {
    cx: i32,
    cy: i32,
}

#[repr(C)]
#[derive(Default)]
struct BitmapInfo {
    size: u32,
    width: i32,
    height: i32,
    planes: u16,
    bits: u16,
    compression: u32,
    image_size: u32,
    x_per_meter: i32,
    y_per_meter: i32,
    used: u32,
    important: u32,
    colors: [u32; 1],
}

#[link(name = "gdi32")]
unsafe extern "system" {
    fn CreateCompatibleDC(dc: usize) -> usize;
    fn DeleteDC(dc: usize) -> i32;
    fn CreateFontW(
        height: i32,
        width: i32,
        escapement: i32,
        orientation: i32,
        weight: i32,
        italic: u32,
        underline: u32,
        strike_out: u32,
        charset: u32,
        out_precision: u32,
        clip_precision: u32,
        quality: u32,
        pitch: u32,
        face: *const u16,
    ) -> usize;
    fn CreateDIBSection(
        dc: usize,
        info: *const BitmapInfo,
        usage: u32,
        bits: *mut *mut u8,
        section: usize,
        offset: u32,
    ) -> usize;
    fn SelectObject(dc: usize, object: usize) -> usize;
    fn DeleteObject(object: usize) -> i32;
    fn SetTextColor(dc: usize, color: u32) -> u32;
    fn SetBkMode(dc: usize, mode: i32) -> i32;
    fn GetTextExtentPoint32W(dc: usize, text: *const u16, len: i32, size: *mut Size) -> i32;
    fn TextOutW(dc: usize, x: i32, y: i32, text: *const u16, len: i32) -> i32;
    fn GdiFlush() -> i32;
}

#[link(name = "opengl32")]
unsafe extern "system" {
    fn wglGetCurrentContext() -> usize;
    fn glGenTextures(count: i32, textures: *mut u32);
    fn glBindTexture(target: u32, texture: u32);
    fn glTexParameteri(target: u32, name: u32, value: i32);
    fn glTexImage2D(
        target: u32,
        level: i32,
        internal: i32,
        width: i32,
        height: i32,
        border: i32,
        format: u32,
        kind: u32,
        pixels: *const c_void,
    );
    fn glPixelStorei(name: u32, value: i32);
    fn glPushAttrib(mask: u32);
    fn glPopAttrib();
    fn glPushClientAttrib(mask: u32);
    fn glPopClientAttrib();
    fn glBegin(mode: u32);
    fn glEnd();
    fn glTexCoord2f(s: f32, t: f32);
    fn glVertex2f(x: f32, y: f32);
}

fn parse(text: &str) -> HashMap<Vec<u8>, Entry> {
    let mut entries = HashMap::new();
    for line in text.trim_start_matches('\u{feff}').lines() {
        if line.starts_with('#') {
            continue;
        }
        let mut fields = line.split('\t');
        let (Some(source), Some(target)) = (fields.next(), fields.next()) else {
            continue;
        };
        let source: Option<Vec<u8>> = source
            .trim_end()
            .chars()
            .map(|c| u8::try_from(u32::from(c)).ok())
            .collect();
        let Some(source) = source.filter(|s| !s.is_empty() && !target.is_empty()) else {
            continue;
        };
        entries.insert(
            source,
            Entry {
                text: target.trim_end().encode_utf16().collect(),
                center: fields.next().is_some_and(|f| f.trim() == "center"),
            },
        );
    }
    entries
}

/// White-on-black coverage, top row first.
unsafe fn rasterize(text: &[u16], em: i32) -> Option<(Vec<u8>, i32, i32)> {
    let face: Vec<u16> = FONT_NAME.encode_utf16().chain([0]).collect();
    unsafe {
        let dc = CreateCompatibleDC(0);
        if dc == 0 {
            return None;
        }
        // DEFAULT_CHARSET and ANTIALIASED_QUALITY: gray levels, no color fringes.
        let font = CreateFontW(-em, 0, 0, 0, 400, 0, 0, 0, 1, 0, 0, 4, 0, face.as_ptr());
        let old_font = SelectObject(dc, font);
        let mut size = Size::default();
        GetTextExtentPoint32W(dc, text.as_ptr(), text.len() as i32, &mut size);
        let mut result = None;
        if (1..=4096).contains(&size.cx) && (1..=512).contains(&size.cy) {
            let info = BitmapInfo {
                size: 40,
                width: size.cx,
                height: -size.cy,
                planes: 1,
                bits: 32,
                ..BitmapInfo::default()
            };
            let mut bits = core::ptr::null_mut();
            let bitmap = CreateDIBSection(dc, &info, 0, &mut bits, 0, 0);
            if bitmap != 0 && !bits.is_null() {
                let old_bitmap = SelectObject(dc, bitmap);
                SetTextColor(dc, 0x00ff_ffff);
                SetBkMode(dc, 1);
                TextOutW(dc, 0, 0, text.as_ptr(), text.len() as i32);
                GdiFlush();
                let pixels = core::slice::from_raw_parts(bits, (size.cx * size.cy * 4) as usize);
                let coverage = pixels.iter().skip(1).step_by(4).copied().collect();
                result = Some((coverage, size.cx, size.cy));
                SelectObject(dc, old_bitmap);
            }
            if bitmap != 0 {
                DeleteObject(bitmap);
            }
        }
        SelectObject(dc, old_font);
        DeleteObject(font);
        DeleteDC(dc);
        result
    }
}

unsafe fn upload(entry: &Entry, run: &CokeTextRun) -> Option<Label> {
    let em = (run.height * 9 / 10).max(10);
    let (coverage, width, height) = unsafe { rasterize(&entry.text, em) }?;
    let [_, r, g, b] = run.rgb.to_be_bytes();
    let pixels: Vec<u8> = coverage
        .chunks_exact(width as usize)
        .rev()
        .flatten()
        .flat_map(|&alpha| [r, g, b, alpha])
        .collect();
    let mut texture = 0;
    unsafe {
        glGenTextures(1, &mut texture);
        if texture == 0 {
            return None;
        }
        glPushClientAttrib(1); // GL_CLIENT_PIXEL_STORE_BIT
        for name in 0x0cf0..=0x0cf4 {
            glPixelStorei(name, 0);
        }
        glPixelStorei(0x0cf5, 4); // GL_UNPACK_ALIGNMENT
        glBindTexture(TEXTURE_2D, texture);
        glTexParameteri(TEXTURE_2D, 0x2800, 0x2601); // MAG_FILTER, LINEAR
        glTexParameteri(TEXTURE_2D, 0x2801, 0x2601); // MIN_FILTER, LINEAR
        glTexParameteri(TEXTURE_2D, 0x2802, 0x812f); // WRAP_S, CLAMP_TO_EDGE
        glTexParameteri(TEXTURE_2D, 0x2803, 0x812f); // WRAP_T, CLAMP_TO_EDGE
        glTexImage2D(
            TEXTURE_2D,
            0,
            0x8058, // GL_RGBA8
            width,
            height,
            0,
            0x1908, // GL_RGBA
            0x1401, // GL_UNSIGNED_BYTE
            pixels.as_ptr().cast(),
        );
        glPopClientAttrib();
    }
    Some(Label {
        texture,
        width,
        height,
        rgb: run.rgb,
    })
}

unsafe extern "system" fn draw_run(run: *const CokeTextRun) -> i32 {
    let run = unsafe { &*run };
    let text = unsafe { core::slice::from_raw_parts(run.text, run.len as usize) }.trim_ascii_end();
    let Some(entry) = ENTRIES.get().and_then(|entries| entries.get(text)) else {
        return 0;
    };
    let context = unsafe { wglGetCurrentContext() };
    CACHE.with_borrow_mut(|cache| unsafe {
        if cache.context != context {
            cache.labels.clear();
            cache.context = context;
        }
        glPushAttrib(0x0004_0000); // GL_TEXTURE_BIT
        let key = (run.font, text.to_vec());
        let label = match cache.labels.get(&key) {
            Some(label) if label.is_none_or(|l| l.rgb == run.rgb) => *label,
            _ => {
                let label = upload(entry, run);
                cache.labels.insert(key, label);
                label
            }
        };
        if let Some(label) = label {
            let x = if entry.center {
                (run.width - label.width) / 2
            } else {
                0
            };
            let left = x as f32 + PIXEL_OFFSET;
            let bottom = ((run.height - label.height) / 2) as f32 + PIXEL_OFFSET;
            let right = left + label.width as f32;
            let top = bottom + label.height as f32;
            glBindTexture(TEXTURE_2D, label.texture);
            glBegin(7); // GL_QUADS
            for (s, t, x, y) in [
                (0.0, 0.0, left, bottom),
                (1.0, 0.0, right, bottom),
                (1.0, 1.0, right, top),
                (0.0, 1.0, left, top),
            ] {
                glTexCoord2f(s, t);
                glVertex2f(x, y);
            }
            glEnd();
        }
        glPopAttrib();
        i32::from(label.is_some())
    })
}

fn log(host: &CokeHost, message: &str) {
    if let (Some(log), Ok(text)) = (host.log, CString::new(message)) {
        unsafe { log(text.as_ptr()) };
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn coke_init(host: *const CokeHost) -> i32 {
    let Some(host) = (unsafe { CokeHost::copy_from_raw(host) }) else {
        return 0;
    };
    let Some(set_hook) = host
        .set_text_hook
        .filter(|_| host.api_version >= 9 && host.size as usize > COKE_HOST_V8_SIZE)
    else {
        log(&host, "zhcn: needs a Coke host with API v9");
        return 0;
    };
    let path = std::env::current_exe()
        .ok()
        .and_then(|exe| Some(exe.parent()?.join("coke").join("coke-zhcn.tsv")));
    let entries = match path.map(std::fs::read_to_string) {
        Some(Ok(text)) => parse(&text),
        _ => {
            log(&host, "zhcn: cannot read coke-zhcn.tsv as UTF-8");
            return 0;
        }
    };
    let count = entries.len();
    let _ = ENTRIES.set(entries);
    if unsafe { set_hook(Some(draw_run)) } == 0 {
        log(&host, "zhcn: text replacement is unavailable on this build");
        return 0;
    }
    log(&host, &format!("zhcn: {count} translations loaded"));
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_entries_comments_and_alignment() {
        let entries = parse("\u{feff}# note\nEnd\t退出\tcenter\r\nCrête\t山脊\nBroken\n\t空\n");
        assert_eq!(entries.len(), 2);
        assert!(entries[b"End".as_slice()].center);
        let ridge = &entries[b"Cr\xeate".as_slice()];
        assert!(!ridge.center);
        assert_eq!(String::from_utf16(&ridge.text).unwrap(), "山脊");
    }
}
