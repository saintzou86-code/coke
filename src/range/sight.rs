//! Live line-of-sight tool: shades what an observer at the cursor cannot see.
//!
//! A worker thread copies the engine's occluders once and recomputes the
//! viewshed as the observer moves. The battle pass then tints the finished
//! scene from its own depth buffer, so the engine's terrain is never rebuilt.

use super::sight_settings::{CELLS, settings};
use super::{
    CokeRangePoint, KEYS, Native, SCENE_TIMEOUT_MS, SOURCE_HEIGHTS, Scene, Stance, focused,
    in_terrain, trace, trace_context,
};
use crate::overlay::{
    Restore, bind_zero, buffer_binding_proc, save_server_attributes, tight_pixel_store,
};
use crate::*;
use coke_sight::{Eye, Field, Foliage, Grid, Model, Object, Slab, Verdict};
use core::ffi::{c_char, c_void};
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::collections::HashSet;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

// TerrainMap fields, identical in every verified build.
const TILES: usize = 0x11_7018;
const TILE_HEIGHTS: usize = 0x11_7024;
const TILE_COLUMNS: usize = 0x11_702c;
const TILE_ROWS: usize = 0x11_7030;
const WALL_TREE: usize = 0x11_70bc;
const TILE_SIZE: usize = 0x170;
const TILE_METRES: f32 = 8.0;
const GROUND_TYPE_SIZE: u32 = 0xa8;
const WALL_TYPE_SIZE: u32 = 0x6c;

/// The engine's eye heights for its postures 1 to 3.
const EYES: [f32; 3] = [1.25, 1.6, 2.1];
/// Height of the target posture the engine's own answer is asked for.
const CHECK_TARGET: f32 = 2.55;
const MODEL_AGE: Duration = Duration::from_secs(15);
/// Longest pass that still follows a moving cursor smoothly.
const MOVING: Duration = Duration::from_millis(40);
const RESTING: Duration = Duration::from_millis(600);

/// Tick of the last battle frame, so the key is only taken inside a battle.
static SEEN_AT: AtomicU32 = AtomicU32::new(0);
static HELD: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy)]
struct Spot {
    at: CokeRangePoint,
    height: f32,
}

#[derive(Clone, Copy)]
struct Request {
    scene: Scene,
    terrain: Terrain,
    spot: Spot,
}

struct Update {
    scene: Scene,
    spot: Spot,
    eye: Eye,
    model: Arc<Model>,
    field: Field,
    percent: i32,
}

#[derive(Default)]
struct Shared {
    request: Mutex<Option<Request>>,
    wake: Condvar,
    /// Raised when a newer request makes the refining pass pointless.
    stale: AtomicBool,
    update: Mutex<Option<Update>>,
    failed: AtomicBool,
}

static SHARED: OnceLock<Option<Arc<Shared>>> = OnceLock::new();

fn shared() -> Option<&'static Arc<Shared>> {
    SHARED
        .get_or_init(|| {
            let shared = Arc::new(Shared::default());
            let worker = Arc::clone(&shared);
            std::thread::Builder::new()
                .name("coke-sight".into())
                .spawn(move || work(&worker))
                .map_err(|e| log(&format!("cokesight: cannot start the worker: {e}")))
                .ok()
                .map(|_| shared)
        })
        .as_ref()
}

fn work(shared: &Shared) {
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
    let cores = std::thread::available_parallelism().map_or(2, |n| n.get());
    let threads = match settings().threads {
        0 => (cores / 2).clamp(1, 6),
        chosen => chosen,
    };
    let mut cached: Option<(Scene, Instant, Arc<Model>)> = None;
    let mut cost = Duration::from_micros(2);
    loop {
        let request = {
            let mut slot = shared.request.lock().unwrap();
            loop {
                if let Some(request) = slot.take() {
                    shared.stale.store(false, Ordering::Relaxed);
                    break request;
                }
                slot = shared.wake.wait(slot).unwrap();
            }
        };
        let current = cached.as_ref().is_some_and(|(scene, built, _)| {
            *scene == request.scene && built.elapsed() < MODEL_AGE
        });
        if !current {
            cached = None;
            let started = Instant::now();
            let Some(model) = (unsafe { snapshot(&request) }) else {
                log("cokesight: cannot read this map's occluders");
                shared.failed.store(true, Ordering::Release);
                continue;
            };
            static LOGGED: AtomicU32 = AtomicU32::new(0);
            if LOGGED.fetch_add(1, Ordering::Relaxed) < 4 {
                let (w, h) = model.size();
                log(&format!(
                    "cokesight: {w:.0}x{h:.0} m, {} occluders read in {} ms",
                    model.objects(),
                    started.elapsed().as_millis()
                ));
            }
            cached = Some((request.scene, Instant::now(), Arc::new(model)));
        }
        let Some((_, _, model)) = &cached else {
            continue;
        };
        let spot = request.spot;
        let eye = model.eye(spot.at.x, spot.at.y, spot.at.z, spot.height);
        let (width, height) = model.size();
        let estimate = |cell: f32, cost: Duration| cost.mul_f32(width * height / (cell * cell));
        let pick = |limit, cost| {
            CELLS
                .into_iter()
                .find(|&c| c >= settings().finest_cell && estimate(c, cost) <= limit)
        };
        let never = AtomicBool::new(false);

        let coarse = pick(MOVING, cost).unwrap_or(16.0).max(4.0);
        let mut done = f32::INFINITY;
        for refine in [false, true] {
            let cell = if refine {
                match pick(RESTING, cost) {
                    Some(cell) if cell < done => cell,
                    _ => break,
                }
            } else {
                coarse
            };
            let stop = if refine { &shared.stale } else { &never };
            let started = Instant::now();
            let Some(field) = model.field(&eye, cell, settings().targets, threads, stop) else {
                break;
            };
            let spent = started.elapsed();
            cost = spent.div_f32((field.columns * field.rows) as f32);
            done = cell;
            static LOGGED: AtomicU32 = AtomicU32::new(0);
            if LOGGED.fetch_add(1, Ordering::Relaxed) < 12 {
                log(&format!(
                    "cokesight: {}x{} cells at {cell} m in {:.1} ms",
                    field.columns,
                    field.rows,
                    spent.as_secs_f32() * 1000.0
                ));
            }
            let seen = field.seen.iter().filter(|s| s[1] != 0).count();
            *shared.update.lock().unwrap() = Some(Update {
                scene: request.scene,
                spot,
                eye,
                model: Arc::clone(model),
                percent: (seen * 100 / field.seen.len().max(1)) as i32,
                field,
            });
        }
    }
}

// ---------------------------------------------------------------- snapshot

fn word(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
}

fn float(bytes: &[u8], at: usize) -> f32 {
    f32::from_bits(word(bytes, at))
}

fn point(bytes: &[u8], at: usize) -> [f32; 3] {
    [float(bytes, at), float(bytes, at + 4), float(bytes, at + 8)]
}

/// The engine's oriented box: a normal, minus the low extent and the high
/// extent for each of three axes.
fn slab(bytes: &[u8]) -> Option<Slab> {
    let axis = |i: usize| 0x0c + 0x30 * i;
    let slab = Slab {
        axes: [0, 1, 2].map(|i| point(bytes, axis(i))),
        low: [0, 1, 2].map(|i| -float(bytes, axis(i) + 0x0c)),
        high: [0, 1, 2].map(|i| float(bytes, axis(i) + 0x24)),
    };
    let sound = (0..3).all(|i| {
        let length: f32 = slab.axes[i].iter().map(|v| v * v).sum();
        (0.9..1.1).contains(&length)
            && slab.low[i].is_finite()
            && slab.high[i].is_finite()
            && (0.0..2000.0).contains(&(slab.high[i] - slab.low[i]))
    });
    sound.then_some(slab)
}

unsafe fn pointers(begin: usize, end: usize, limit: usize) -> Option<Vec<u32>> {
    let bytes = end.checked_sub(begin)?;
    if bytes % 4 != 0 || bytes / 4 > limit {
        return None;
    }
    let mut raw = vec![0u8; bytes];
    if bytes != 0 && !unsafe { rd_bytes(begin, &mut raw) } {
        return None;
    }
    Some(raw.as_chunks::<4>().0.iter().map(|p| word(p, 0)).collect())
}

/// Copy everything that blocks sight. All reads go through the kernel, so a
/// battle that ends halfway through cannot fault the game.
unsafe fn snapshot(request: &Request) -> Option<Model> {
    let anchors = profile::profile()?.range?.sight?;
    let t = &request.terrain;
    let table = |rva: u32, kind: u32, size: u32| profile::profile_addr(rva + kind * size);
    let mut objects = Vec::new();

    let columns = unsafe { rd_u32(t.map + TILE_COLUMNS) }? as usize;
    let rows = unsafe { rd_u32(t.map + TILE_ROWS) }? as usize;
    let fits = |n: usize, metres: f32| (n as f32 * TILE_METRES - metres).abs() <= TILE_METRES;
    if !fits(columns, t.world_w) || !fits(rows, t.world_h) {
        return None;
    }
    let tiles = unsafe { rd_u32(t.map + TILES) }? as usize;
    let tops = unsafe { rd_u32(t.map + TILE_HEIGHTS) }? as usize;
    let mut kinds: Vec<Option<(f32, f32)>> = vec![None; 256];
    let mut foliage = Vec::with_capacity(columns * rows);
    let mut line = vec![0u8; columns * TILE_SIZE];
    let mut heights = vec![0u8; columns * 4];
    let mut tree = [0u8; 0xf4];
    for row in 0..rows {
        if !unsafe {
            rd_bytes(tiles + row * line.len(), &mut line)
                && rd_bytes(tops + row * heights.len(), &mut heights)
        } {
            return None;
        }
        for (column, tile) in line.as_chunks::<TILE_SIZE>().0.iter().enumerate() {
            let kind = word(tile, 0x10);
            let (height, light) = match kinds.get_mut(kind as usize) {
                None => (0.0, 1.0),
                Some(Some(known)) => *known,
                Some(slot) => {
                    let mut raw = [0u8; 12];
                    let at = table(anchors.foliage_table, kind, GROUND_TYPE_SIZE)?;
                    if !unsafe { rd_bytes(at, &mut raw) } {
                        return None;
                    }
                    let (height, light) = (float(&raw, 0), float(&raw, 8));
                    if !(0.0..50.0).contains(&height) || !(0.0..=1.0).contains(&light) {
                        return None;
                    }
                    *slot.insert((height, light))
                }
            };
            foliage.push(Foliage {
                top: float(&heights, column * 4) + height,
                light: if height > 0.0 { light } else { 1.0 },
            });
            for i in 0..(tile[0x159] as usize).min(3) {
                let at = word(tile, 0x160 + 4 * i) as usize;
                if !unsafe { rd_bytes(at, &mut tree) } {
                    continue;
                }
                let (base, bare) = (float(&tree, 0xe4), float(&tree, 0xf0));
                let (foot, height) = (point(&tree, 0xc4), float(&tree, 0xdc));
                let radius = float(&tree, 0xe0);
                let (middle, reach) = (point(&tree, 0x64), float(&tree, 0x70));
                let light = 0.75 * bare * (1.0 - base) + base;
                if bare == 1.0
                    || !foot.iter().chain(&middle).all(|v| v.is_finite())
                    || !(0.0..200.0).contains(&reach)
                    || !(0.0..100.0).contains(&height)
                    || !(0.0..100.0).contains(&radius)
                    || !(0.0..=1.0).contains(&light)
                {
                    continue;
                }
                objects.push(Object::Tree {
                    foot,
                    height,
                    radius,
                    light,
                    middle,
                    reach,
                });
            }
        }
    }

    let mut kinds: Vec<Option<(f32, bool)>> = vec![None; 256];
    let mut seen = HashSet::new();
    let mut nodes = vec![unsafe { rd_u32(t.map + WALL_TREE) }?];
    let mut wall = [0u8; 0x134];
    while let Some(node) = nodes.pop() {
        if seen.len() > 400_000 || nodes.len() > 100_000 {
            return None;
        }
        let mut raw = [0u8; 0x4c];
        if !seen.insert(node) || !unsafe { rd_bytes(node as usize, &mut raw) } {
            continue;
        }
        let at = |offset| word(&raw, offset) as usize;
        let children = unsafe { pointers(at(0x44), at(0x48), 64) }?;
        if !children.is_empty() {
            nodes.extend(children);
            continue;
        }
        for item in unsafe { pointers(at(0x38), at(0x3c), 100_000) }? {
            if !seen.insert(item)
                || !unsafe { rd_bytes(item as usize, &mut wall) }
                || wall[0x9d] == 0
            {
                continue;
            }
            let kind = word(&wall, 0x8c);
            let (light, peek) = match kinds.get_mut(kind as usize) {
                None => continue,
                Some(Some(known)) => *known,
                Some(slot) => {
                    let mut raw = [0u8; 0x24];
                    let at = table(anchors.wall_table, kind, WALL_TYPE_SIZE)?;
                    if !unsafe { rd_bytes(at, &mut raw) } {
                        return None;
                    }
                    let light = float(&raw, 0);
                    if !(0.0..=1.0).contains(&light) {
                        return None;
                    }
                    *slot.insert((light, raw[0x22] != 0))
                }
            };
            let Some(slab) = slab(&wall[0xa0..]) else {
                continue;
            };
            objects.push(Object::Wall {
                slab,
                at: point(&wall, 0x30),
                light,
                peek,
            });
        }
    }

    let list = request.scene.owner + anchors.buildings_off as usize;
    let (begin, end) = unsafe { (rd_u32(list)?, rd_u32(list + 4)?) };
    let mut raw = [0u8; 0x94];
    for building in unsafe { pointers(begin as usize, end as usize, 20_000) }? {
        if unsafe { rd_bytes(building as usize + 0x320, &mut raw) }
            && let Some(slab) = slab(&raw)
        {
            objects.push(Object::Building(slab));
        }
    }

    let grid = Grid {
        width: t.grid_w as usize,
        height: t.grid_h as usize,
        step: t.world_w / (t.grid_w - 1) as f32,
    };
    let read = |row: usize, out: &mut [f32]| {
        let bytes =
            unsafe { core::slice::from_raw_parts_mut(out.as_mut_ptr().cast(), out.len() * 4) };
        unsafe { rd_bytes(t.height_ptr + row * grid.width * 4, bytes) }
    };
    Model::new(grid, read, TILE_METRES, columns, rows, foliage, objects)
}

// -------------------------------------------------------------- battle side

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Off,
    Follow,
    Pinned,
}

pub(super) struct Sight {
    mode: Mode,
    held: bool,
    shift: bool,
    sent: Option<(Scene, Spot)>,
    sent_at: u32,
    shown: Option<Update>,
    fresh: bool,
    checked: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Status {
    held: bool,
    pinned: bool,
    working: bool,
    failed: bool,
    stance: Stance,
    eye_cm: i32,
    percent: i32,
}

impl Status {
    pub(super) fn text(self) -> String {
        if self.failed {
            return "LOS tool: this map cannot be read".into();
        }
        let mode = if self.held {
            ""
        } else if self.pinned {
            " pinned (Ctrl+Shift+T: off)"
        } else {
            " follows cursor (Ctrl+Shift+T: pin)"
        };
        let keys = if self.held { "Shift" } else { "P/H" };
        let stance = self.stance.label();
        let eye = self.eye_cm as f32 / 100.0;
        let sees = if self.working {
            "...".into()
        } else {
            format!("sees {}%", self.percent)
        };
        format!("LOS{mode}  {stance}, eye {eye:.2}m [{keys}]  {sees}")
    }
}

pub(super) fn available() -> bool {
    settings().enabled
        && profile::profile()
            .and_then(|p| p.range)
            .is_some_and(|r| r.sight.is_some())
}

pub(crate) fn key_down(vk: i32) -> bool {
    let get = REAL_ASYNC_KEY_STATE.load(Ordering::Acquire);
    if get == 0 {
        return false;
    }
    let get: unsafe extern "system" fn(i32) -> i16 = unsafe { core::mem::transmute(get) };
    unsafe { get(vk) < 0 }
}

/// Whether `vk` belongs to the tool right now and must not reach the game.
/// With Shift, Ctrl or Alt the key stays the game's.
pub(crate) fn withholds(vk: i32) -> bool {
    let flight = camera_freecam_active() && matches!(vk, 0x52 | 0x46);
    vk != 0
        && vk == settings().hold_key
        && KEYS.load(Ordering::Acquire)
        && unsafe { GetTickCount() }.wrapping_sub(SEEN_AT.load(Ordering::Relaxed))
            <= SCENE_TIMEOUT_MS
        && !flight
        && focused()
        && (HELD.load(Ordering::Relaxed) || ![0x10, 0x11, 0x12].into_iter().any(key_down))
        && !unsafe { crate::wtree::dialog_open() }
}

fn eye_height(source_height: f32, stance: Stance) -> f32 {
    EYES[stance.native_value() as usize - 1] + source_height - SOURCE_HEIGHTS[0]
}

impl Sight {
    pub(super) const fn new() -> Self {
        Self {
            mode: Mode::Off,
            held: false,
            shift: false,
            sent: None,
            sent_at: 0,
            shown: None,
            fresh: false,
            checked: false,
        }
    }

    pub(super) fn on(&self) -> bool {
        self.mode != Mode::Off || self.held
    }

    pub(super) fn off(&mut self) {
        self.mode = Mode::Off;
        self.held = false;
        HELD.store(false, Ordering::Relaxed);
        self.drop_view();
    }

    fn drop_view(&mut self) {
        self.sent = None;
        self.shown = None;
        self.fresh = false;
        self.checked = false;
    }

    /// Follow the cursor, then hold the spot, then switch off.
    pub(super) fn cycle(&mut self) {
        self.mode = match self.mode {
            Mode::Off => Mode::Follow,
            Mode::Follow if self.sent.is_some() => Mode::Pinned,
            _ => Mode::Off,
        };
        if self.mode == Mode::Off {
            self.off();
        } else if let Some(shared) = shared() {
            shared.failed.store(false, Ordering::Release);
        }
    }

    /// Returns true when Shift was pressed during the hold, to change the stance.
    pub(super) fn poll_key(&mut self, now: u32) -> bool {
        SEEN_AT.store(now, Ordering::Relaxed);
        let key = settings().hold_key;
        self.hold(withholds(key) && key_down(key));
        let shift = self.held && key_down(0x10);
        let pressed = shift && !self.shift;
        self.shift = shift;
        pressed
    }

    fn hold(&mut self, down: bool) {
        if self.held == down {
            return;
        }
        self.held = down;
        HELD.store(down, Ordering::Relaxed);
        if down {
            if let Some(shared) = shared() {
                shared.failed.store(false, Ordering::Release);
            }
        } else if self.mode == Mode::Off {
            self.drop_view();
        }
    }

    pub(super) fn status(&self, source_height: f32, stance: Stance) -> Option<Status> {
        self.on().then(|| Status {
            held: self.held,
            pinned: self.mode == Mode::Pinned,
            working: self.shown.is_none(),
            failed: shared().is_none_or(|s| s.failed.load(Ordering::Acquire)),
            stance,
            eye_cm: (eye_height(source_height, stance) * 100.0).round() as i32,
            percent: self.shown.as_ref().map_or(0, |u| u.percent),
        })
    }

    /// Whether the observer should move to the surface under the cursor.
    pub(super) fn follows(&self) -> bool {
        self.held || self.mode == Mode::Follow
    }

    pub(super) unsafe fn frame(
        &mut self,
        scene: Scene,
        terrain: &Terrain,
        cursor: Option<CokeRangePoint>,
        source_height: f32,
        stance: Stance,
        now: u32,
    ) {
        if !self.on() {
            return;
        }
        let Some(shared) = shared() else { return };
        if self.sent.is_some_and(|(sent, _)| sent != scene) {
            self.off();
            return;
        }
        let height = eye_height(source_height, stance);
        let last = self.sent.map(|(_, spot)| spot);
        let at = cursor
            .filter(|&at| in_terrain(at, terrain))
            .or(last.map(|spot| spot.at));
        if let Some(at) = at {
            let moved = last.is_none_or(|spot| {
                (spot.at.x - at.x).hypot(spot.at.y - at.y) >= 0.5
                    || (spot.at.z - at.z).abs() >= 0.5
                    || spot.height != height
            });
            // An unchanged spot is still redone now and then: walls fall.
            if moved || now.wrapping_sub(self.sent_at) >= MODEL_AGE.as_millis() as u32 {
                let spot = Spot { at, height };
                if let Ok(mut request) = shared.request.try_lock() {
                    *request = Some(Request {
                        scene,
                        terrain: *terrain,
                        spot,
                    });
                    shared.stale.store(true, Ordering::Relaxed);
                    shared.wake.notify_one();
                    self.sent = Some((scene, spot));
                    self.sent_at = now;
                }
            }
        }
        if let Ok(mut update) = shared.update.try_lock()
            && let Some(update) = update.take()
            && update.scene == scene
        {
            self.shown = Some(update);
            self.fresh = true;
        }
    }

    /// Compare the model with the engine's own answer at random points, once
    /// per activation. Both work on the engine's 8 m lattice here.
    pub(super) unsafe fn check(&mut self, native: Native, owner: usize, stance: Stance) {
        let Some(update) = self.shown.as_ref().filter(|_| !self.checked) else {
            return;
        };
        let Some(context) = (unsafe { trace_context(owner) }) else {
            return;
        };
        self.checked = true;
        let model = &update.model;
        let (width, height) = model.size();
        let snap = |v: f32, limit: f32| ((v / 8.0).round() * 8.0).clamp(8.0, limit - 8.0);
        let (ex, ey) = (
            snap(update.eye.at[0], width),
            snap(update.eye.at[1], height),
        );
        let eye = model.eye(ex, ey, 0.0, EYES[stance.native_value() as usize - 1]);
        let mut seed = 0x2545_f491u32;
        let mut random = |limit: f32| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            (seed >> 8) as f32 / 16_777_216.0 * limit
        };
        let mut table = [[0u32; 2]; 2];
        let mut blamed = [0u32; 5];
        let mut examples = String::new();
        let (mut native_time, mut model_time) = (Duration::ZERO, Duration::ZERO);
        let from = CokeRangePoint {
            x: ex,
            y: ey,
            z: model.ground(ex, ey),
        };
        for i in 0..1500 {
            // Half of the samples stay close, where most of the detail is.
            let (x, y) = if i % 2 == 0 {
                (random(width), random(height))
            } else {
                (ex - 200.0 + random(400.0), ey - 200.0 + random(400.0))
            };
            let (x, y) = (snap(x, width), snap(y, height));
            let z = model.ground(x, y);
            let started = Instant::now();
            let theirs =
                unsafe { trace(native, context, from, stance, CokeRangePoint { x, y, z }) };
            native_time += started.elapsed();
            let started = Instant::now();
            let ours = model.verdict(&eye, [x, y, z + CHECK_TARGET]);
            model_time += started.elapsed();
            table[theirs as usize][(ours == Verdict::Clear) as usize] += 1;
            if theirs != (ours == Verdict::Clear) {
                blamed[ours as usize] += 1;
                if examples.len() < 400 {
                    examples += &format!(" ({x:.0},{y:.0} {ours:?})");
                }
            }
        }
        let [[both_blocked, only_ours], [only_theirs, both_clear]] = table;
        log(&format!(
            "cokesight: check at ({ex:.0},{ey:.0}): {:.1}% agree, both clear {both_clear}, both blocked {both_blocked}, only model clear {only_ours}, only engine clear {only_theirs}; engine {:.1} ms, model {:.1} ms",
            (both_clear + both_blocked) as f32 / 15.0,
            native_time.as_secs_f32() * 1000.0,
            model_time.as_secs_f32() * 1000.0
        ));
        log(&format!(
            "cokesight: disagreements by model verdict (clear, ground, cover, wall, building) {blamed:?}:{examples}"
        ));
    }

    /// Tint the scene. Runs inside the battle pass with its matrices current.
    pub(super) unsafe fn draw(&mut self) {
        let Some(update) = self.shown.as_ref() else {
            return;
        };
        let Ok(mut painter) = PAINTER.try_lock() else {
            return;
        };
        let context = wglGetCurrentContext() as usize;
        if painter.as_ref().is_none_or(|(owner, _)| *owner != context) {
            *painter = Some((context, unsafe { Painter::new() }));
            self.fresh = true;
        }
        let Some((_, Some(painter))) = painter.as_mut() else {
            return;
        };
        if unsafe { painter.draw(update, self.fresh) } {
            self.fresh = false;
        }
    }
}

// ----------------------------------------------------------------- painting

static PAINTER: Mutex<Option<(usize, Option<Painter>)>> = Mutex::new(None);

pub(super) fn release(context: usize) {
    if let Ok(mut painter) = PAINTER.lock()
        && painter.as_ref().is_some_and(|(owner, _)| *owner == context)
    {
        *painter = None;
    }
}

const VERTEX: &str = "#version 120
void main() { gl_Position = vec4(gl_Vertex.xy, 0.0, 1.0); }
";

const FRAGMENT: &str = "#version 120
uniform sampler2D depth;
uniform sampler2D seen;
uniform vec4 frame;
uniform vec2 window;
uniform vec2 lens;
uniform vec3 eye;
uniform vec3 ahead;
uniform vec3 across;
uniform vec3 upward;
uniform vec2 world;
uniform vec2 extent;
uniform vec3 spot;
uniform vec4 hidden;
uniform vec4 tall;
uniform vec4 clear;
void main() {
    vec2 uv = (gl_FragCoord.xy - frame.xy) / frame.zw;
    float d = texture2D(depth, uv).r;
    if (d >= 1.0) discard;
    vec2 ndc = uv * 2.0 - 1.0;
    float z = (d - window.x) / window.y * 2.0 - 1.0;
    float far = lens.x / (z + lens.y);
    vec3 at = eye + (ahead + across * ndc.x + upward * ndc.y) * far;
    if (at.x < 0.0 || at.y < 0.0 || at.x > world.x || at.y > world.y) discard;
    vec2 sight = smoothstep(0.35, 0.65, texture2D(seen, at.xy / extent).ra);
    vec4 tint = mix(hidden, mix(tall, clear, sight.x), sight.y);
    float ring = abs(distance(at.xy, spot.xy) - 1.8);
    float width = clamp(far * 0.0016, 0.1, 1.0);
    if (ring < width && abs(at.z - spot.z) < 0.7) tint = vec4(1.0, 1.0, 1.0, 0.8);
    gl_FragColor = tint;
}
";

const UNIFORMS: [&core::ffi::CStr; 15] = [
    c"depth", c"seen", c"frame", c"window", c"lens", c"eye", c"ahead", c"across", c"upward",
    c"world", c"extent", c"spot", c"hidden", c"tall", c"clear",
];

type Gl1<A> = unsafe extern "system" fn(A);
type Gl2<A, B> = unsafe extern "system" fn(A, B);
type Gl4<A, B, C, D> = unsafe extern "system" fn(A, B, C, D);
type Info = unsafe extern "system" fn(u32, i32, *mut i32, *mut u8);

struct Painter {
    program: u32,
    /// The scene's depth, then the visibility grid.
    textures: [u32; 2],
    locations: [i32; 15],
    depth_size: [i32; 2],
    grid_size: [usize; 2],
    use_program: Gl1<u32>,
    active_texture: Gl1<u32>,
    uniform_int: Gl2<i32, i32>,
    uniform_four: unsafe extern "system" fn(i32, f32, f32, f32, f32),
    uniform_three: Gl4<i32, f32, f32, f32>,
    uniform_two: unsafe extern "system" fn(i32, f32, f32),
    parameter: unsafe extern "system" fn(u32, u32, i32),
    rectangle: Gl4<f32, f32, f32, f32>,
    colour_mask: Gl4<u8, u8, u8, u8>,
    error: unsafe extern "system" fn() -> u32,
}

fn core_proc(name: &str) -> usize {
    let module = REAL_MODULE.load(Ordering::Acquire) as Hmodule;
    if module.is_null() {
        return 0;
    }
    unsafe { resolve(module, name) as usize }
}

/// Bind an entry point to the type the assignment asks for.
macro_rules! entry {
    ($address:expr) => {{
        let address: usize = $address;
        if address == 0 {
            log(concat!("cokesight: missing ", stringify!($address)));
            return None;
        }
        #[allow(clippy::missing_transmute_annotations)]
        unsafe {
            core::mem::transmute(address)
        }
    }};
}

macro_rules! real {
    ($slot:expr) => {
        core::mem::transmute($slot.load(Ordering::Relaxed))
    };
}

impl Painter {
    unsafe fn new() -> Option<Self> {
        let create_shader: unsafe extern "system" fn(u32) -> u32 =
            entry!(gl_proc(b"glCreateShader\0"));
        let source: Gl4<u32, i32, *const *const u8, *const i32> =
            entry!(gl_proc(b"glShaderSource\0"));
        let compile: Gl1<u32> = entry!(gl_proc(b"glCompileShader\0"));
        let shader_value: unsafe extern "system" fn(u32, u32, *mut i32) =
            entry!(gl_proc(b"glGetShaderiv\0"));
        let shader_info: Info = entry!(gl_proc(b"glGetShaderInfoLog\0"));
        let delete_shader: Gl1<u32> = entry!(gl_proc(b"glDeleteShader\0"));
        let create_program: unsafe extern "system" fn() -> u32 =
            entry!(gl_proc(b"glCreateProgram\0"));
        let attach: Gl2<u32, u32> = entry!(gl_proc(b"glAttachShader\0"));
        let link: Gl1<u32> = entry!(gl_proc(b"glLinkProgram\0"));
        let program_value: unsafe extern "system" fn(u32, u32, *mut i32) =
            entry!(gl_proc(b"glGetProgramiv\0"));
        let locate: unsafe extern "system" fn(u32, *const c_char) -> i32 =
            entry!(gl_proc(b"glGetUniformLocation\0"));
        let generate: Gl2<i32, *mut u32> = entry!(core_proc("glGenTextures"));

        let program = unsafe { create_program() };
        for (kind, text) in [(0x8b31, VERTEX), (0x8b30, FRAGMENT)] {
            let shader = unsafe { create_shader(kind) };
            let mut good = 0;
            unsafe {
                source(shader, 1, &text.as_ptr(), &(text.len() as i32));
                compile(shader);
                shader_value(shader, 0x8b81, &mut good); // GL_COMPILE_STATUS
            }
            if good == 0 {
                let (mut info, mut length) = ([0u8; 512], 0);
                unsafe { shader_info(shader, info.len() as i32, &mut length, info.as_mut_ptr()) };
                let info = &info[..(length.max(0) as usize).min(info.len())];
                log(&format!(
                    "cokesight: shader rejected: {}",
                    String::from_utf8_lossy(info)
                ));
                return None;
            }
            unsafe {
                attach(program, shader);
                delete_shader(shader);
            }
        }
        let mut good = 0;
        unsafe {
            link(program);
            program_value(program, 0x8b82, &mut good); // GL_LINK_STATUS
        }
        if good == 0 {
            log("cokesight: shader program does not link");
            return None;
        }
        let mut textures = [0u32; 2];
        unsafe { generate(2, textures.as_mut_ptr()) };
        let mut locations = [0i32; 15];
        for (location, name) in locations.iter_mut().zip(UNIFORMS) {
            *location = unsafe { locate(program, name.as_ptr()) };
        }
        Some(Self {
            program,
            textures,
            locations,
            depth_size: [0; 2],
            grid_size: [0; 2],
            use_program: entry!(gl_proc(b"glUseProgram\0")),
            active_texture: entry!(gl_proc(b"glActiveTexture\0")),
            uniform_int: entry!(gl_proc(b"glUniform1i\0")),
            uniform_four: entry!(gl_proc(b"glUniform4f\0")),
            uniform_three: entry!(gl_proc(b"glUniform3f\0")),
            uniform_two: entry!(gl_proc(b"glUniform2f\0")),
            parameter: entry!(core_proc("glTexParameteri")),
            rectangle: entry!(core_proc("glRectf")),
            colour_mask: entry!(core_proc("glColorMask")),
            error: entry!(core_proc("glGetError")),
        })
    }

    /// Returns whether the grid texture now holds `update`.
    unsafe fn draw(&mut self, update: &Update, fresh: bool) -> bool {
        const TEXTURE: u32 = 0x0de1;
        let get_float: Gl2<u32, *mut f32> = unsafe { real!(REAL_GL_GET_FLOATV) };
        let get_int: Gl2<u32, *mut i32> = unsafe { real!(REAL_GL_GET_INTEGERV) };
        let bind: Gl2<u32, u32> = unsafe { real!(REAL_GL_BIND_TEXTURE) };
        let enable: Gl1<u32> = unsafe { real!(REAL_GL_ENABLE) };
        let disable: Gl1<u32> = unsafe { real!(REAL_GL_DISABLE) };

        let mut view = [0f32; 16];
        let mut projection = [0f32; 16];
        let mut window = [0f32, 1.0];
        let mut port = [0i32; 4];
        unsafe {
            get_float(0x0ba6, view.as_mut_ptr()); // GL_MODELVIEW_MATRIX
            get_float(0x0ba7, projection.as_mut_ptr()); // GL_PROJECTION_MATRIX
            get_float(0x0b70, window.as_mut_ptr()); // GL_DEPTH_RANGE
            get_int(0x0ba2, port.as_mut_ptr()); // GL_VIEWPORT
        }
        let [left, bottom, width, height] = port;
        let ray = |x, y| super::unproject_ray(&view, &projection, x, y);
        let (Some((eye, middle)), Some((_, right)), Some((_, top))) =
            (ray(0.0, 0.0), ray(1.0, 0.0), ray(0.0, 1.0))
        else {
            return false;
        };
        if width <= 0 || height <= 0 || window[0] == window[1] {
            return false;
        }

        let previous = gl_integer(0x8b8d) as u32; // GL_CURRENT_PROGRAM
        let Some(_attributes) = (unsafe { save_server_attributes() }) else {
            return false;
        };
        let smooth = |filter: i32| unsafe {
            (self.parameter)(TEXTURE, 0x2801, filter); // GL_TEXTURE_MIN_FILTER
            (self.parameter)(TEXTURE, 0x2800, filter); // GL_TEXTURE_MAG_FILTER
            (self.parameter)(TEXTURE, 0x2802, 0x812f); // GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE
            (self.parameter)(TEXTURE, 0x2803, 0x812f); // GL_TEXTURE_WRAP_T
        };

        unsafe {
            while (self.error)() != 0 {}
            (self.active_texture)(0x84c1);
            bind(TEXTURE, self.textures[1]);
        }
        let field = &update.field;
        if fresh {
            let _buffer = unsafe { bind_zero(buffer_binding_proc(), 0x88ec, 0x88ef) };
            let Some(_store) = (unsafe { tight_pixel_store(false) }) else {
                return false;
            };
            let size = [field.columns, field.rows];
            let pixels = field.seen.as_ptr().cast::<c_void>();
            let (w, h) = (size[0] as i32, size[1] as i32);
            if size == self.grid_size {
                let replace: unsafe extern "system" fn(
                    u32,
                    i32,
                    i32,
                    i32,
                    i32,
                    i32,
                    u32,
                    u32,
                    *const c_void,
                ) = unsafe { real!(REAL_GL_TEX_SUB_IMAGE2D) };
                // GL_LUMINANCE_ALPHA, GL_UNSIGNED_BYTE
                unsafe { replace(TEXTURE, 0, 0, 0, w, h, 0x190a, 0x1401, pixels) };
            } else {
                let create: unsafe extern "system" fn(
                    u32,
                    i32,
                    i32,
                    i32,
                    i32,
                    i32,
                    u32,
                    u32,
                    *const c_void,
                ) = unsafe { real!(REAL_GL_TEX_IMAGE2D) };
                // GL_LUMINANCE8_ALPHA8
                unsafe { create(TEXTURE, 0, 0x8045, w, h, 0, 0x190a, 0x1401, pixels) };
                self.grid_size = size;
                smooth(0x2601); // GL_LINEAR
            }
        }

        unsafe {
            (self.active_texture)(0x84c0);
            bind(TEXTURE, self.textures[0]);
        }
        // The copy reads the read framebuffer; the battle is in the draw one.
        let _source = crate::opengl::framebuffer_proc()
            .filter(|&(_, target)| target == GL_DRAW_FRAMEBUFFER)
            .and_then(|(bind_framebuffer, _)| {
                let draw = gl_integer(0x8ca6) as u32; // GL_DRAW_FRAMEBUFFER_BINDING
                let read = gl_integer(0x8caa) as u32; // GL_READ_FRAMEBUFFER_BINDING
                (draw != read).then(|| {
                    unsafe { bind_framebuffer(GL_READ_FRAMEBUFFER, draw) };
                    Restore::new(move || unsafe { bind_framebuffer(GL_READ_FRAMEBUFFER, read) })
                })
            });
        if self.depth_size == [width, height] {
            let copy: unsafe extern "system" fn(u32, i32, i32, i32, i32, i32, i32, i32) =
                unsafe { real!(REAL_GL_COPY_TEX_SUB_IMAGE2D) };
            unsafe { copy(TEXTURE, 0, 0, 0, left, bottom, width, height) };
        } else {
            let copy: unsafe extern "system" fn(u32, i32, u32, i32, i32, i32, i32, i32) =
                unsafe { real!(REAL_GL_COPY_TEX_IMAGE2D) };
            // GL_DEPTH_COMPONENT24
            unsafe { copy(TEXTURE, 0, 0x81a6, left, bottom, width, height, 0) };
            smooth(0x2600); // GL_NEAREST
            self.depth_size = [width, height];
        }
        let error = unsafe { (self.error)() };
        if error != 0 {
            static LOGGED: AtomicBool = AtomicBool::new(false);
            if !LOGGED.swap(true, Ordering::Relaxed) {
                log(&format!(
                    "cokesight: cannot copy the scene depth (GL error 0x{error:x})"
                ));
            }
            self.depth_size = [0; 2];
            return true;
        }

        let (map_w, map_h) = update.model.size();
        let extent = [
            field.columns as f32 * field.cell,
            field.rows as f32 * field.cell,
        ];
        let three = |slot: usize, p: CokeRangePoint| unsafe {
            (self.uniform_three)(self.locations[slot], p.x, p.y, p.z);
        };
        let minus = |a: CokeRangePoint, b: CokeRangePoint| CokeRangePoint {
            x: a.x - b.x,
            y: a.y - b.y,
            z: a.z - b.z,
        };
        let blend: Gl2<u32, u32> = unsafe { real!(REAL_GL_BLEND_FUNC) };
        let depth_mask: Gl1<u8> = unsafe { real!(REAL_GL_DEPTH_MASK) };
        unsafe {
            // Depth, stencil and alpha tests, scissor and culling.
            for state in [0x0b71, 0x0b90, 0x0bc0, 0x0c11, 0x0b44] {
                disable(state);
            }
            enable(0x0be2); // GL_BLEND
            blend(0x0302, 0x0303); // GL_SRC_ALPHA, GL_ONE_MINUS_SRC_ALPHA
            depth_mask(0);
            (self.colour_mask)(1, 1, 1, 0);
            (self.use_program)(self.program);
            let at = &self.locations;
            (self.uniform_int)(at[0], 0);
            (self.uniform_int)(at[1], 1);
            (self.uniform_four)(
                at[2],
                left as f32,
                bottom as f32,
                width as f32,
                height as f32,
            );
            (self.uniform_two)(at[3], window[0], window[1] - window[0]);
            (self.uniform_two)(at[4], projection[14], projection[10]);
            three(5, eye);
            three(6, middle);
            three(7, minus(right, middle));
            three(8, minus(top, middle));
            (self.uniform_two)(at[9], map_w, map_h);
            (self.uniform_two)(at[10], extent[0], extent[1]);
            let floor = update.eye.at[2] - update.spot.height;
            (self.uniform_three)(at[11], update.eye.at[0], update.eye.at[1], floor);
            for (&slot, [r, g, b, a]) in at[12..].iter().zip(settings().colours) {
                (self.uniform_four)(slot, r, g, b, a);
            }
            (self.rectangle)(-1.0, -1.0, 1.0, 1.0);
            (self.use_program)(previous);
        }
        true
    }
}
