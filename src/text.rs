//! Groups the engine's one-display-list-per-glyph text into runs, so a mod can
//! draw a translation instead. Untranslated runs are replayed unchanged.

use crate::*;
use coke_host::{CokeTextRun, TextHookFn};
use core::cell::{Cell, RefCell};
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::ffi::c_void;
use std::sync::OnceLock;

const GLYPHS: usize = 224;
const HEIGHT: usize = 0x04;
const WIDTHS: usize = 0x14;
const LISTS: usize = 0xf4;
const TEXTURES: usize = 0x474;
const FONT_BYTES: usize = TEXTURES + GLYPHS * 4;
/// Font kind drawn as textured quads, one matrix step per glyph.
const TEXTURED: u32 = 2;
/// Font kind drawn with glBitmap, which advances the raster position.
const BITMAP: u32 = 0;
const REFRESH_MS: u32 = 500;
const MAX_RUN: usize = 512;

static HOOK: OnceLock<TextHookFn> = OnceLock::new();
static FIRST_LIST: AtomicU32 = AtomicU32::new(0);
static LIST_SPAN: AtomicU32 = AtomicU32::new(0);
static PENDING: AtomicBool = AtomicBool::new(false);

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
    bitmap: bool,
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

macro_rules! gl_table {
    ($($field:ident $name:literal ($($arg:ty),*);)*) => {
        struct Gl {
            $($field: unsafe extern "system" fn($($arg),*),)*
        }

        fn gl() -> &'static Gl {
            static GL: OnceLock<Gl> = OnceLock::new();
            GL.get_or_init(|| unsafe {
                let module = REAL_MODULE.load(Ordering::Acquire) as Hmodule;
                Gl {
                    $($field: core::mem::transmute::<
                        *mut c_void,
                        unsafe extern "system" fn($($arg),*),
                    >(resolve(module, $name)),)*
                }
            })
        }
    };
}

gl_table! {
    translate "glTranslatef" (f32, f32, f32);
    push "glPushMatrix" ();
    pop "glPopMatrix" ();
    call_list "glCallList" (u32);
    bind_texture "glBindTexture" (u32, u32);
    level_parameter "glGetTexLevelParameteriv" (u32, i32, u32, *mut i32);
    tex_image "glGetTexImage" (u32, i32, u32, u32, *mut u8);
    get_floats "glGetFloatv" (u32, *mut f32);
    get_integers "glGetIntegerv" (u32, *mut i32);
    enable "glEnable" (u32);
    disable "glDisable" (u32);
    blend_func "glBlendFunc" (u32, u32);
    color "glColor4f" (f32, f32, f32, f32);
    tex_env "glTexEnvi" (u32, u32, i32);
    matrix_mode "glMatrixMode" (u32);
    load_identity "glLoadIdentity" ();
    ortho "glOrtho" (f64, f64, f64, f64, f64, f64);
    bitmap "glBitmap" (i32, i32, f32, f32, f32, f32, *const u8);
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
    PENDING.store(true, Ordering::Relaxed);
    true
}

/// Draw the pending run. The engine has already advanced the matrix past a
/// textured run; a bitmap run starts at the current raster position.
pub fn flush() {
    if !PENDING.load(Ordering::Relaxed) || DRAWING.get() {
        return;
    }
    PENDING.store(false, Ordering::Relaxed);
    let Some(run) = STATE.with_borrow_mut(|state| state.run.take()) else {
        return;
    };
    let gl = gl();
    DRAWING.set(true);
    let bitmap = STATE.with_borrow(|state| state.fonts[run.font].bitmap);
    let rgb = if bitmap {
        raster_color(gl)
    } else {
        run_color(gl, &run)
    };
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
    let draw = || HOOK.get().is_some_and(|hook| unsafe { hook(&info) } != 0);
    unsafe {
        if bitmap {
            if at_raster_position(gl, draw) {
                (gl.bitmap)(0, 0, 0.0, 0.0, run.width as f32, 0.0, core::ptr::null());
            } else {
                for byte in &run.text {
                    (gl.call_list)(first_list + u32::from(byte - b' '));
                }
            }
            DRAWING.set(false);
            return;
        }
        (gl.translate)(-(run.width as f32), 0.0, 0.0);
        (gl.push)();
        let drawn = draw();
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

/// Run `draw` with one unit per pixel, the raster position as origin and the
/// state the engine uses for textured fonts.
unsafe fn at_raster_position(gl: &Gl, draw: impl FnOnce() -> bool) -> bool {
    // GL_CURRENT_RASTER_POSITION_VALID
    if gl_integer(0x0b08) == 0 {
        return false;
    }
    let mut position = [0.0f32; 4];
    let mut blend_color = [1.0f32; 4];
    let mut viewport = [0i32; 4];
    // The engine fades bitmap text with a constant blend color.
    let faded = gl_integer(0x0be2) != 0 && gl_integer(0x0be1) == 0x8001;
    unsafe {
        (gl.get_floats)(0x0b07, position.as_mut_ptr()); // GL_CURRENT_RASTER_POSITION
        (gl.get_integers)(0x0ba2, viewport.as_mut_ptr()); // GL_VIEWPORT
        if faded {
            (gl.get_floats)(0x8005, blend_color.as_mut_ptr()); // GL_BLEND_COLOR
        }
        let Some(_server) = overlay::save_server_attributes() else {
            return false;
        };
        // Depth, alpha, lighting, fog, logic op, cull face, texgen S and T.
        for state in [
            0x0b71, 0x0bc0, 0x0b50, 0x0b60, 0x0bf1, 0x0b44, 0x0c60, 0x0c61,
        ] {
            (gl.disable)(state);
        }
        (gl.enable)(0x0de1); // GL_TEXTURE_2D
        (gl.enable)(0x0be2); // GL_BLEND
        (gl.blend_func)(0x0302, 0x0303); // SRC_ALPHA, ONE_MINUS_SRC_ALPHA
        (gl.tex_env)(0x2300, 0x2200, 0x2100); // GL_MODULATE
        (gl.color)(1.0, 1.0, 1.0, blend_color[3]);
        let [x, y, width, height] = viewport.map(f64::from);
        (gl.matrix_mode)(0x1701); // GL_PROJECTION
        (gl.push)();
        (gl.load_identity)();
        (gl.ortho)(x, x + width, y, y + height, -1.0, 1.0);
        (gl.matrix_mode)(0x1700); // GL_MODELVIEW
        (gl.push)();
        (gl.load_identity)();
        // Textured runs sit 0.375 px below the pixel grid.
        (gl.translate)(
            position[0].floor() - 0.375,
            position[1].floor() - 0.375,
            0.0,
        );
        let drawn = draw();
        (gl.pop)();
        (gl.matrix_mode)(0x1701);
        (gl.pop)();
        drawn
    }
}

fn raster_color(gl: &Gl) -> u32 {
    let mut color = [0.0f32; 4];
    unsafe { (gl.get_floats)(0x0b04, color.as_mut_ptr()) }; // GL_CURRENT_RASTER_COLOR
    let [r, g, b, _] = color.map(|c| (c.clamp(0.0, 1.0) * 255.0).round() as u32);
    r << 16 | g << 8 | b
}

/// Each textured font bakes its color into the glyph textures.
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
    let kind = word(0);
    if !matches!(kind, TEXTURED | BITMAP)
        || first_list == 0
        || !contiguous
        || !(4..=128).contains(&height)
    {
        return None;
    }
    let bitmap = kind == BITMAP;
    Some(Font {
        index,
        bitmap,
        first_list,
        height,
        widths: bytes[WIDTHS..WIDTHS + GLYPHS].try_into().unwrap(),
        textures: (0..GLYPHS)
            .filter(|_| !bitmap)
            .map(|i| word(TEXTURES + i * 4))
            .collect(),
        rgb: None,
    })
}

/// Forget the fonts when their lists or context go away.
pub fn reset() {
    LIST_SPAN.store(0, Ordering::Relaxed);
    PENDING.store(false, Ordering::Relaxed);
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
    fn only_known_fonts_with_contiguous_lists_are_taken() {
        let good = font_bytes();
        let font = parse_font(24, &good).unwrap();
        assert_eq!((font.first_list, font.bitmap), (5377, false));
        let mut bitmap = good;
        bitmap[0] = BITMAP as u8;
        let font = parse_font(0, &bitmap).unwrap();
        assert!(font.bitmap && font.textures.is_empty());
        let mut unknown = good;
        unknown[0] = 1;
        assert!(parse_font(0, &unknown).is_none());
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
