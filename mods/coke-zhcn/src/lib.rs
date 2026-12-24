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
/// Width of a briefing text column.
const COLUMN_WIDTH: i32 = 400;
/// Shorter runs are only matched as the next line of the current paragraph.
const MIN_SEARCH: usize = 16;
const MAX_SEEN: usize = 4096;

struct Entry {
    source: Vec<u8>,
    text: Vec<u16>,
    center: bool,
}

#[derive(Default)]
struct Book {
    entries: Vec<Entry>,
    exact: HashMap<Vec<u8>, usize>,
}

/// One engine line inside a wrapped paragraph.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Place {
    entry: usize,
    start: usize,
    line: usize,
}

/// Follows the paragraph being drawn, line by line.
#[derive(Default)]
struct Flow {
    next: Option<Place>,
    seen: HashMap<Vec<u8>, Option<Place>>,
}

static BOOK: OnceLock<Book> = OnceLock::new();
static HOST: OnceLock<CokeHost> = OnceLock::new();

thread_local! {
    static CACHE: RefCell<Cache> = RefCell::new(Cache::default());
}

#[derive(Default)]
struct Cache {
    context: usize,
    flow: Flow,
    /// Keyed by font, color, entry and paragraph line. No line: the whole entry.
    labels: HashMap<(u32, u32, usize, Option<usize>), Option<Label>>,
}

#[derive(Clone, Copy)]
struct Label {
    texture: u32,
    width: i32,
    height: i32,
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
    fn GetTextExtentExPointW(
        dc: usize,
        text: *const u16,
        len: i32,
        max_width: i32,
        fit: *mut i32,
        widths: *mut i32,
        size: *mut Size,
    ) -> i32;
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

fn parse(text: &str) -> Book {
    let mut book = Book::default();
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
        book.exact.insert(source.clone(), book.entries.len());
        book.entries.push(Entry {
            source,
            text: target.trim_end().encode_utf16().collect(),
            center: fields.next().is_some_and(|f| f.trim() == "center"),
        });
    }
    book
}

impl Entry {
    /// Offset of the next line if `text` is a line of this paragraph at `start`.
    fn line_end(&self, start: usize, text: &[u8]) -> Option<usize> {
        let rest = self.source.get(start..)?.strip_prefix(text)?;
        let spaces = rest.iter().take_while(|&&b| b == b' ').count();
        let starts_word = start == 0 || matches!(self.source[start - 1], b' ' | b'-');
        let ends_word = rest.is_empty() || spaces > 0 || text.ends_with(b"-");
        (starts_word && ends_word).then_some(start + text.len() + spaces)
    }

    /// Whether `text`, `width` pixels wide, can be a wrapped line at `start`:
    /// the last one, or one the next word does not fit on. Names in lists are not.
    fn wraps_at(&self, start: usize, text: &[u8], width: i32) -> bool {
        let Some(end) = self.line_end(start, text).filter(|_| !self.center) else {
            return false;
        };
        let word = self.source[end..].iter().take_while(|&&b| b != b' ');
        let len = text.len() as i32;
        // A quarter more, because letters differ in width.
        end == self.source.len()
            || width * (len + 1 + word.count() as i32) * 5 / (len * 4) > COLUMN_WIDTH
    }
}

impl Flow {
    fn locate(&mut self, book: &Book, text: &[u8], width: i32) -> Option<Place> {
        let follows = self
            .next
            .filter(|p| book.entries[p.entry].line_end(p.start, text).is_some())
            .or_else(|| self.switch_variant(book, text));
        let known = self.seen.get(text).copied();
        let place = match (follows, known) {
            (Some(place), _) => Some(place),
            (None, Some(known)) => known,
            (None, None) if text.len() >= MIN_SEARCH => search(book, text, width),
            (None, None) => return None,
        };
        if known != Some(place) {
            if self.seen.len() >= MAX_SEEN {
                self.seen.clear();
            }
            self.seen.insert(text.to_vec(), place);
        }
        let place = place?;
        self.next = book.entries[place.entry]
            .line_end(place.start, text)
            .map(|start| Place {
                start,
                line: place.line + 1,
                ..place
            });
        Some(place)
    }

    /// Campaign branches reuse paragraph openings. When the text leaves the
    /// current paragraph for one with the same opening, move the opening too.
    fn switch_variant(&mut self, book: &Book, text: &[u8]) -> Option<Place> {
        let old = self.next?;
        let source = &book.entries[old.entry].source;
        let opening = source.get(..old.start).filter(|o| o.len() < source.len())?;
        let entry = book
            .entries
            .iter()
            .position(|e| e.source.starts_with(opening) && e.line_end(old.start, text).is_some())?;
        for place in self.seen.values_mut().flatten() {
            if place.entry == old.entry && place.start < old.start {
                place.entry = entry;
            }
        }
        Some(Place { entry, ..old })
    }
}

/// A paragraph start if there is one, else a line whose number is estimated.
fn search(book: &Book, text: &[u8], width: i32) -> Option<Place> {
    let mut inside = None;
    for (entry, e) in book.entries.iter().enumerate() {
        if e.wraps_at(0, text, width) {
            return Some(Place {
                entry,
                start: 0,
                line: 0,
            });
        }
        if inside.is_none() {
            inside = e
                .source
                .windows(text.len())
                .enumerate()
                .find(|&(start, window)| window == text && e.wraps_at(start, text, width))
                .map(|(start, _)| Place {
                    entry,
                    start,
                    line: (start + text.len() / 2) / text.len(),
                });
        }
    }
    inside
}

/// Chinese line breaking: keep Latin words whole and punctuation attached.
fn can_break(before: u16, after: u16) -> bool {
    let is = |c: u16, set: &str| set.encode_utf16().any(|s| s == c);
    let word = |c: u16| (0x21..0x250).contains(&c);
    !(word(before) && word(after)
        || is(after, "，。、；：！？）》」』”’…·%")
        || is(before, "（《「『“‘"))
}

/// Split `text` into lines, where `fit` tells how many units fit on one line.
fn wrap(mut text: &[u16], mut fit: impl FnMut(&[u16]) -> usize) -> Vec<Vec<u16>> {
    const SPACE: u16 = b' ' as u16;
    let mut lines = Vec::new();
    while !text.is_empty() {
        let most = fit(text).clamp(1, text.len());
        let cut = if most == text.len() {
            most
        } else {
            (1..=most)
                .rev()
                .find(|&i| can_break(text[i - 1], text[i]))
                .unwrap_or(most)
        };
        lines.push(text[..cut].to_vec());
        text = &text[cut..];
        while let Some((&SPACE, rest)) = text.split_first() {
            text = rest;
        }
    }
    lines
}

/// White-on-black coverage, top row first. `line` picks one wrapped line; an
/// empty result means the translation has fewer lines than the original.
unsafe fn rasterize(
    text: &[u16],
    em: i32,
    line: Option<usize>,
) -> Option<(Vec<u8>, i32, i32, usize)> {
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
        let lines = match line {
            None => vec![text.to_vec()],
            Some(_) => wrap(text, |rest| {
                let (mut fit, mut size) = (0, Size::default());
                GetTextExtentExPointW(
                    dc,
                    rest.as_ptr(),
                    rest.len() as i32,
                    COLUMN_WIDTH,
                    &mut fit,
                    core::ptr::null_mut(),
                    &mut size,
                );
                fit as usize
            }),
        };
        let text = lines.get(line.unwrap_or(0)).map_or(&[][..], |l| l);
        GetTextExtentPoint32W(dc, text.as_ptr(), text.len() as i32, &mut size);
        let mut result = text.is_empty().then(|| (Vec::new(), 0, 0, lines.len()));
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
                result = Some((coverage, size.cx, size.cy, lines.len()));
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

unsafe fn upload(entry: &Entry, run: &CokeTextRun, place: Option<Place>) -> Option<Label> {
    let em = (run.height * 9 / 10).max((run.height - 1).min(14)).max(10);
    let (coverage, width, height, lines) =
        unsafe { rasterize(&entry.text, em, place.map(|p| p.line)) }?;
    if let Some(place) = place {
        let text = unsafe { core::slice::from_raw_parts(run.text, run.len as usize) };
        let last = entry.line_end(place.start, text.trim_ascii_end()) == Some(entry.source.len());
        if last && lines > place.line + 1 {
            let source = String::from_utf8_lossy(&entry.source[..entry.source.len().min(40)]);
            log(&format!(
                "zhcn: {lines} lines do not fit in {}: {source}",
                place.line + 1
            ));
        }
    }
    if width == 0 {
        return Some(Label {
            texture: 0,
            width,
            height,
        });
    }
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
    })
}

unsafe extern "system" fn draw_run(run: *const CokeTextRun) -> i32 {
    let run = unsafe { &*run };
    let text = unsafe { core::slice::from_raw_parts(run.text, run.len as usize) }.trim_ascii_end();
    let Some(book) = BOOK.get().filter(|_| !text.is_empty()) else {
        return 0;
    };
    CACHE.with_borrow_mut(|cache| unsafe {
        let (index, place) = match book.exact.get(text) {
            Some(&index) => (index, None),
            None => match cache.flow.locate(book, text, run.width) {
                Some(place) => (place.entry, Some(place)),
                None => return 0,
            },
        };
        let entry = &book.entries[index];
        let context = wglGetCurrentContext();
        if cache.context != context {
            cache.labels.clear();
            cache.context = context;
        }
        glPushAttrib(0x0004_0000); // GL_TEXTURE_BIT
        let key = (run.font, run.rgb, index, place.map(|p| p.line));
        let label = match cache.labels.get(&key) {
            Some(label) => *label,
            None => {
                let label = upload(entry, run, place);
                cache.labels.insert(key, label);
                label
            }
        };
        if let Some(label) = label.filter(|l| l.texture != 0) {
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

fn log(message: &str) {
    if let (Some(log), Ok(text)) = (HOST.get().and_then(|h| h.log), CString::new(message)) {
        unsafe { log(text.as_ptr()) };
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn coke_init(host: *const CokeHost) -> i32 {
    let Some(host) = (unsafe { CokeHost::copy_from_raw(host) }) else {
        return 0;
    };
    let host = HOST.get_or_init(|| host);
    let Some(set_hook) = host
        .set_text_hook
        .filter(|_| host.api_version >= 9 && host.size as usize > COKE_HOST_V8_SIZE)
    else {
        log("zhcn: needs a Coke host with API v9");
        return 0;
    };
    let path = std::env::current_exe()
        .ok()
        .and_then(|exe| Some(exe.parent()?.join("coke").join("coke-zhcn.tsv")));
    let book = match path.map(std::fs::read_to_string) {
        Some(Ok(text)) => parse(&text),
        _ => {
            log("zhcn: cannot read coke-zhcn.tsv as UTF-8");
            return 0;
        }
    };
    let count = book.entries.len();
    let _ = BOOK.set(book);
    if unsafe { set_hook(Some(draw_run)) } == 0 {
        log("zhcn: text replacement is unavailable on this build");
        return 0;
    }
    log(&format!("zhcn: {count} translations loaded"));
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_entries_comments_and_alignment() {
        let book = parse("\u{feff}# note\nEnd\t退出\tcenter\r\nCrête\t山脊\nBroken\n\t空\n");
        assert_eq!(book.entries.len(), 2);
        assert!(book.entries[book.exact[b"End".as_slice()]].center);
        let ridge = &book.entries[book.exact[b"Cr\xeate".as_slice()]];
        assert!(!ridge.center);
        assert_eq!(String::from_utf16(&ridge.text).unwrap(), "山脊");
    }

    #[test]
    fn leaves_names_in_lists_alone() {
        let book = parse(
            "Briefing:  Courage Conquers\t甲\tcenter\nKampfgruppe Peiper must reach the Meuse.\t乙\n",
        );
        let mut flow = Flow::default();
        assert_eq!(flow.locate(&book, b"Courage Conquers", 130), None);
        assert_eq!(flow.locate(&book, b"Kampfgruppe Peiper", 140), None);
    }

    #[test]
    fn learns_which_branch_of_a_shared_opening_is_shown() {
        let book = parse(
            "The road ahead is clear and we move on at dawn.\t甲\nThe road ahead is clear but the bridge is gone.\t乙\n",
        );
        let mut flow = Flow::default();
        let mut at = |text: &str| {
            flow.locate(&book, text.as_bytes(), COLUMN_WIDTH)
                .map(|p| (p.entry, p.line))
        };
        assert_eq!(at("The road ahead is clear"), Some((0, 0)));
        assert_eq!(at("but the bridge is gone."), Some((1, 1)));
        assert_eq!(at("The road ahead is clear"), Some((1, 0)));
        assert_eq!(at("and we move on at dawn."), Some((0, 1)));
        assert_eq!(at("The road ahead is clear"), Some((0, 0)));
    }

    #[test]
    fn follows_wrapped_paragraphs_line_by_line() {
        let book = parse(
            "One battery is ready and one more in ten minutes.\t甲\nThe limit is one hour and ten minutes.\t乙\n",
        );
        let mut flow = Flow::default();
        let mut at = |text: &str| {
            flow.locate(&book, text.as_bytes(), COLUMN_WIDTH)
                .map(|p| (p.entry, p.line))
        };
        assert_eq!(at("minutes."), None);
        assert_eq!(at("One battery is ready"), Some((0, 0)));
        assert_eq!(at("and one more in ten"), Some((0, 1)));
        assert_eq!(at("minutes."), Some((0, 2)));
        assert_eq!(at("The limit is one hour and ten"), Some((1, 0)));
        assert_eq!(at("minutes."), Some((1, 1)));
        assert_eq!(at("and one more in ten"), Some((0, 1)));
        assert_eq!(at("The limit is one ho"), None);
    }

    #[test]
    fn wraps_chinese_without_stranding_punctuation_or_splitting_words() {
        let text: Vec<u16> = "预备战斗群（CCR）奉命北上，掩护 M7 火炮。"
            .encode_utf16()
            .collect();
        let lines: Vec<String> = wrap(&text, |_| 7)
            .iter()
            .map(|l| String::from_utf16(l).unwrap())
            .collect();
        assert_eq!(
            lines,
            ["预备战斗群", "（CCR）奉命", "北上，掩护 ", "M7 火炮。"]
        );
    }
}
