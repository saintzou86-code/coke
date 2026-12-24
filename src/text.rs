//! Groups the engine's one-display-list-per-glyph text into runs, so a mod can
//! draw a translation instead. Untranslated runs are replayed unchanged.

use crate::*;
use coke_host::{CokeTextRun, TextHookFn};
use core::cell::{Cell, RefCell};
use core::sync::atomic::{AtomicU32, Ordering};
use std::ffi::c_void;
use std::sync::OnceLock;

const GLYPHS: usize = 224;
const HEIGHT: usize = 0x04;
const WIDTHS: usize = 0x14;
const LISTS: usize = 0xf4;
const TEXTURES: usize = 0x474;
const FONT_BYTES: usize = TEXTURES + GLYPHS * 4;
/// Font kind drawn as textured quads. The other kinds use glBitmap.
const TEXTURED: u32 = 2;
const REFRESH_MS: u32 = 500;
const MAX_RUN: usize = 512;

static HOOK: OnceLock<TextHookFn> = OnceLock::new();
static FIRST_LIST: AtomicU32 = AtomicU32::new(0);
static LIST_SPAN: AtomicU32 = AtomicU32::new(0);

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
    static COMPILING: Cell<bool> = const { Cell::new(false) };
    static DRAWING: Cell<bool> = const { Cell::new(false) };
}

#[derive(Default)]
struct State {
    table: Vec<u8>,
    refreshed_at: u32,
    fonts: Vec<Font>,
    run: Option<Run>,
}

struct Font {
    index: u32,
    first_list: u32,
    height: i32,
    widths: [u8; GLYPHS],
    textures: Vec<u32>,
    rgb: Option<u32>,
}

struct Run {
    font: usize,
    text: Vec<u8>,
    width: i32,
}

struct Gl {
    translate: unsafe extern "system" fn(f32, f32, f32),
    push: unsafe extern "system" fn(),
    pop: unsafe extern "system" fn(),
    call_list: unsafe extern "system" fn(u32),
    bind_texture: unsafe extern "system" fn(u32, u32),
    level_parameter: unsafe extern "system" fn(u32, i32, u32, *mut i32),
    tex_image: unsafe extern "system" fn(u32, i32, u32, u32, *mut u8),
}

fn gl() -> &'static Gl {
    static GL: OnceLock<Gl> = OnceLock::new();
    GL.get_or_init(|| unsafe {
        let module = REAL_MODULE.load(Ordering::Acquire) as Hmodule;
        Gl {
            translate: core::mem::transmute::<*mut c_void, unsafe extern "system" fn(f32, f32, f32)>(
                resolve(module, "glTranslatef"),
            ),
            push: core::mem::transmute::<*mut c_void, unsafe extern "system" fn()>(resolve(
                module,
                "glPushMatrix",
            )),
            pop: core::mem::transmute::<*mut c_void, unsafe extern "system" fn()>(resolve(
                module,
                "glPopMatrix",
            )),
            call_list: core::mem::transmute::<*mut c_void, unsafe extern "system" fn(u32)>(
                resolve(module, "glCallList"),
            ),
            bind_texture: core::mem::transmute::<*mut c_void, unsafe extern "system" fn(u32, u32)>(
                resolve(module, "glBindTexture"),
            ),
            level_parameter: core::mem::transmute::<
                *mut c_void,
                unsafe extern "system" fn(u32, i32, u32, *mut i32),
            >(resolve(module, "glGetTexLevelParameteriv")),
            tex_image: core::mem::transmute::<
                *mut c_void,
                unsafe extern "system" fn(u32, i32, u32, u32, *mut u8),
            >(resolve(module, "glGetTexImage")),
        }
    })
}

pub fn supported() -> bool {
    profile::text_fonts().is_some() && HOOK.get().is_none()
}

pub fn publish(hook: TextHookFn) {
    let _ = HOOK.set(hook);
}

/// Take one glyph draw. Returns false when the caller must draw it itself.
pub fn glyph(list: u32) -> bool {
    let offset = list.wrapping_sub(FIRST_LIST.load(Ordering::Relaxed));
    if offset >= LIST_SPAN.load(Ordering::Relaxed) || COMPILING.get() || DRAWING.get() {
        return false;
    }
    let owns = |font: &Font| list.wrapping_sub(font.first_list) < GLYPHS as u32;
    let found = STATE.with_borrow(|state| {
        let current = state.run.as_ref().map(|run| run.font);
        let font = current
            .filter(|&font| owns(&state.fonts[font]))
            .or_else(|| state.fonts.iter().position(owns))?;
        let full = state.run.as_ref().is_some_and(|r| r.text.len() >= MAX_RUN);
        Some((font, current.is_some_and(|c| c != font) || full))
    });
    let Some((font, ends_run)) = found else {
        return false;
    };
    if ends_run {
        flush();
    }
    STATE.with_borrow_mut(|state| {
        let glyph = (list - state.fonts[font].first_list) as usize;
        let width = i32::from(state.fonts[font].widths[glyph]);
        let run = state.run.get_or_insert_with(|| Run {
            font,
            text: Vec::with_capacity(32),
            width: 0,
        });
        run.text.push(b' ' + glyph as u8);
        run.width += width;
    });
    true
}

/// Draw the pending run. The engine has already advanced the matrix past it.
pub fn flush() {
    if LIST_SPAN.load(Ordering::Relaxed) == 0 || DRAWING.get() {
        return;
    }
    let Some(run) = STATE.with_borrow_mut(|state| state.run.take()) else {
        return;
    };
    let gl = gl();
    DRAWING.set(true);
    let rgb = run_color(gl, &run);
    let (info, first_list, widths) = STATE.with_borrow(|state| {
        let font = &state.fonts[run.font];
        let info = CokeTextRun {
            text: run.text.as_ptr(),
            len: run.text.len() as u32,
            font: font.index,
            width: run.width,
            height: font.height,
            rgb,
        };
        (info, font.first_list, font.widths)
    });
    unsafe {
        (gl.translate)(-(run.width as f32), 0.0, 0.0);
        (gl.push)();
        let drawn = HOOK.get().is_some_and(|hook| hook(&info) != 0);
        (gl.pop)();
        if drawn {
            (gl.translate)(run.width as f32, 0.0, 0.0);
        } else {
            for byte in &run.text {
                let glyph = byte - b' ';
                (gl.call_list)(first_list + u32::from(glyph));
                (gl.translate)(f32::from(widths[glyph as usize]), 0.0, 0.0);
            }
        }
    }
    DRAWING.set(false);
}

/// Each engine font bakes its color into the glyph textures.
fn run_color(gl: &Gl, run: &Run) -> u32 {
    let (known, texture) = STATE.with_borrow(|state| {
        let font = &state.fonts[run.font];
        let glyph = run.text.iter().find(|&&byte| byte > b' ');
        (
            font.rgb,
            glyph.map(|byte| font.textures[usize::from(byte - b' ')]),
        )
    });
    if let Some(rgb) = known {
        return rgb;
    }
    let Some(rgb) = texture.and_then(|texture| unsafe { texture_color(gl, texture) }) else {
        return 0x00ff_ffff;
    };
    STATE.with_borrow_mut(|state| state.fonts[run.font].rgb = Some(rgb));
    rgb
}

unsafe fn texture_color(gl: &Gl, texture: u32) -> Option<u32> {
    const TEXTURE_2D: u32 = 0x0de1;
    let previous = gl_integer(0x8069) as u32; // GL_TEXTURE_BINDING_2D
    unsafe { (gl.bind_texture)(TEXTURE_2D, texture) };
    let (mut width, mut height) = (0, 0);
    unsafe {
        (gl.level_parameter)(TEXTURE_2D, 0, 0x1000, &mut width); // GL_TEXTURE_WIDTH
        (gl.level_parameter)(TEXTURE_2D, 0, 0x1001, &mut height); // GL_TEXTURE_HEIGHT
    }
    let mut color = None;
    if (1..=256).contains(&width)
        && (1..=256).contains(&height)
        && let Some(_pack) = unsafe { tight_pixel_store(true) }
    {
        let mut pixels = vec![0u8; (width * height * 4) as usize];
        unsafe { (gl.tex_image)(TEXTURE_2D, 0, 0x1908, 0x1401, pixels.as_mut_ptr()) };
        color = weighted_color(&pixels);
    }
    unsafe { (gl.bind_texture)(TEXTURE_2D, previous) };
    color
}

fn weighted_color(rgba: &[u8]) -> Option<u32> {
    let mut sum = [0u32; 3];
    let mut weight = 0u32;
    for pixel in rgba.as_chunks::<4>().0 {
        let alpha = u32::from(pixel[3]);
        weight += alpha;
        for (total, &channel) in sum.iter_mut().zip(pixel) {
            *total += u32::from(channel) * alpha;
        }
    }
    (weight != 0).then(|| {
        let [r, g, b] = sum.map(|total| (total + weight / 2) / weight);
        r << 16 | g << 8 | b
    })
}

/// Once per presented frame, on the GL thread.
pub fn frame() {
    if HOOK.get().is_none() {
        return;
    }
    flush();
    let table = unsafe { font_table() }.unwrap_or_default();
    let now = unsafe { GetTickCount() };
    STATE.with_borrow_mut(|state| {
        if state.table == table && now.wrapping_sub(state.refreshed_at) < REFRESH_MS {
            return;
        }
        let mut old = core::mem::take(&mut state.fonts);
        for (index, pointer) in table.as_chunks::<4>().0.iter().enumerate() {
            let address = u32::from_le_bytes(*pointer) as usize;
            let Some(mut font) = (unsafe { read_font(index as u32, address) }) else {
                continue;
            };
            if let Some(same) = old
                .iter_mut()
                .find(|f| f.first_list == font.first_list && f.textures == font.textures)
            {
                font.rgb = same.rgb;
            }
            state.fonts.push(font);
        }
        if state.table != table {
            log(&format!("text: {} engine fonts", state.fonts.len()));
        }
        state.table = table;
        state.refreshed_at = now;
        let first = state.fonts.iter().map(|f| f.first_list).min();
        let last = state.fonts.iter().map(|f| f.first_list).max();
        let span = first
            .zip(last)
            .map_or(0, |(first, last)| last - first + GLYPHS as u32);
        FIRST_LIST.store(first.unwrap_or(0), Ordering::Relaxed);
        LIST_SPAN.store(span, Ordering::Relaxed);
    });
}

unsafe fn font_table() -> Option<Vec<u8>> {
    let anchor = profile::text_fonts()?;
    let owner = unsafe { rd_u32(profile_addr(anchor.owner_ptr)?) }? as usize;
    let mut table = vec![0; anchor.font_count as usize * 4];
    unsafe { rd_bytes(owner + anchor.fonts_off as usize, &mut table) }.then_some(table)
}

unsafe fn read_font(index: u32, address: usize) -> Option<Font> {
    let mut bytes = [0u8; FONT_BYTES];
    if !unsafe { rd_bytes(address, &mut bytes) } {
        return None;
    }
    parse_font(index, &bytes)
}

fn parse_font(index: u32, bytes: &[u8; FONT_BYTES]) -> Option<Font> {
    let word = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
    let first_list = word(LISTS);
    let height = word(HEIGHT) as i32;
    let contiguous =
        (0..GLYPHS).all(|i| Some(word(LISTS + i * 4)) == first_list.checked_add(i as u32));
    if word(0) != TEXTURED || first_list == 0 || !contiguous || !(4..=128).contains(&height) {
        return None;
    }
    Some(Font {
        index,
        first_list,
        height,
        widths: bytes[WIDTHS..WIDTHS + GLYPHS].try_into().unwrap(),
        textures: (0..GLYPHS).map(|i| word(TEXTURES + i * 4)).collect(),
        rgb: None,
    })
}

/// Forget the fonts when their lists or context go away.
pub fn reset() {
    LIST_SPAN.store(0, Ordering::Relaxed);
    STATE.with_borrow_mut(|state| *state = State::default());
}

pub fn lists_deleted(first: u32, count: i32) {
    let low = u64::from(FIRST_LIST.load(Ordering::Relaxed));
    let span = u64::from(LIST_SPAN.load(Ordering::Relaxed));
    let first = u64::from(first);
    if span != 0 && first < low + span && first + count.max(0) as u64 > low {
        reset();
    }
}

pub fn set_compiling(compiling: bool) {
    COMPILING.set(compiling);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn font_bytes() -> [u8; FONT_BYTES] {
        let mut bytes = [0u8; FONT_BYTES];
        let mut put = |at: usize, value: u32| {
            bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
        };
        put(0, TEXTURED);
        put(HEIGHT, 20);
        for i in 0..GLYPHS {
            put(LISTS + i * 4, 5377 + i as u32);
        }
        bytes
    }

    #[test]
    fn only_textured_fonts_with_contiguous_lists_are_taken() {
        let good = font_bytes();
        assert_eq!(parse_font(24, &good).unwrap().first_list, 5377);
        let mut bitmap = good;
        bitmap[0] = 0;
        assert!(parse_font(0, &bitmap).is_none());
        let mut gap = good;
        gap[LISTS + 40] ^= 1;
        assert!(parse_font(0, &gap).is_none());
    }

    #[test]
    fn color_ignores_transparent_pixels() {
        let pixels = [
            0x10, 0x20, 0xf0, 0xff, 0xff, 0xff, 0xff, 0, 0x10, 0x20, 0xf0, 0x40,
        ];
        assert_eq!(weighted_color(&pixels), Some(0x0010_20f0));
        assert_eq!(weighted_color(&[9, 9, 9, 0]), None);
    }
}
