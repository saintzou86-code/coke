//! Viewshed over a snapshot of the battle map.
//!
//! The rules follow the engine's own point-to-point check: ground blocks, each
//! crossed foliage tile, tree and see-through wall scales the light that gets
//! through, and a line is clear while more than [`CLEAR`] of it remains.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

pub const CLEAR: f32 = 0.1;
/// Reach within which a peekable wall next to either end does not block.
const PEEK: f32 = 4.9;
const NONE: u32 = u32::MAX;

pub type Point = [f32; 3];

/// Box as three face normals with the extent along each.
#[derive(Clone, Copy, Debug)]
pub struct Slab {
    pub axes: [Point; 3],
    pub low: [f32; 3],
    pub high: [f32; 3],
}

#[derive(Clone, Copy, Debug)]
pub enum Object {
    Tree {
        foot: Point,
        height: f32,
        radius: f32,
        light: f32,
        /// Bounding sphere the line has to touch as well.
        middle: Point,
        reach: f32,
    },
    Wall {
        slab: Slab,
        at: Point,
        light: f32,
        peek: bool,
    },
    Building(Slab),
}

/// Foliage of one tile: rays below `top` keep `light` of what they carry.
#[derive(Clone, Copy, Debug)]
pub struct Foliage {
    pub top: f32,
    pub light: f32,
}

/// Vertex grid of the ground, `step` metres apart.
#[derive(Clone, Copy, Debug)]
pub struct Grid {
    pub width: usize,
    pub height: usize,
    pub step: f32,
}

pub struct Model {
    width: usize,
    height: usize,
    step: f32,
    base: f32,
    scale: f32,
    heights: Vec<u16>,
    tile: f32,
    columns: usize,
    rows: usize,
    ground_max: Vec<f32>,
    foliage: Vec<Foliage>,
    objects: Vec<Object>,
    starts: Vec<u32>,
    refs: Vec<u32>,
}

#[derive(Clone, Copy, Debug)]
pub struct Eye {
    pub at: Point,
    building: u32,
}

/// Why a line of sight ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Clear,
    Ground,
    /// Foliage, trees and see-through walls together.
    Cover,
    Wall,
    Building,
}

/// Visibility of a low and a tall target per cell, 0 or 255 each.
pub struct Field {
    pub cell: f32,
    pub columns: usize,
    pub rows: usize,
    pub seen: Vec<[u8; 2]>,
}

fn dot(a: Point, b: Point) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

impl Slab {
    /// Entry parameter of the segment, clamped to its start.
    fn enter(&self, from: Point, ray: Point) -> Option<f32> {
        let (mut near, mut far) = (0.0f32, 1.0f32);
        for i in 0..3 {
            let at = dot(self.axes[i], from);
            let along = dot(self.axes[i], ray);
            if along.abs() < 1e-6 {
                if at < self.low[i] || at > self.high[i] {
                    return None;
                }
                continue;
            }
            let a = (self.low[i] - at) / along;
            let b = (self.high[i] - at) / along;
            near = near.max(a.min(b));
            far = far.min(a.max(b));
            if near > far {
                return None;
            }
        }
        Some(near)
    }

    /// Bounds as `(low, high)` corners.
    pub fn bounds(&self) -> (Point, Point) {
        let (mut low, mut high) = ([0.0; 3], [0.0; 3]);
        for i in 0..3 {
            for k in 0..3 {
                let a = self.axes[i][k] * self.low[i];
                let b = self.axes[i][k] * self.high[i];
                low[k] += a.min(b);
                high[k] += a.max(b);
            }
        }
        (low, high)
    }

    fn covers(&self, x: f32, y: f32) -> bool {
        let (low, high) = self.bounds();
        let z = (low[2] + high[2]) * 0.5;
        (0..3).all(|i| {
            let at = dot(self.axes[i], [x, y, z]);
            at >= self.low[i] && at <= self.high[i]
        })
    }
}

impl Model {
    /// `read` fills one row of ground heights and is asked for each row twice,
    /// so a large map never needs a full float copy. `foliage` holds one entry
    /// per tile, row by row.
    pub fn new(
        ground: Grid,
        mut read: impl FnMut(usize, &mut [f32]) -> bool,
        tile: f32,
        columns: usize,
        rows: usize,
        mut foliage: Vec<Foliage>,
        mut objects: Vec<Object>,
    ) -> Option<Self> {
        // Logarithms from here on, so a ray sums instead of multiplying.
        for tile in &mut foliage {
            tile.light = tile.light.ln();
        }
        for object in &mut objects {
            if let Object::Tree { light, .. } | Object::Wall { light, .. } = object {
                *light = light.ln();
            }
        }
        let count = ground.width.checked_mul(ground.height)?;
        if ground.width < 2
            || ground.height < 2
            || columns == 0
            || rows == 0
            || foliage.len() != columns.checked_mul(rows)?
            || !(tile > 0.0 && ground.step > 0.0)
        {
            return None;
        }
        let mut line = vec![0.0f32; ground.width];
        let (mut low, mut high) = (f32::MAX, f32::MIN);
        for row in 0..ground.height {
            if !read(row, &mut line) || line.iter().any(|h| !h.is_finite()) {
                return None;
            }
            for &h in &line {
                low = low.min(h);
                high = high.max(h);
            }
        }
        let scale = ((high - low) / 65535.0).max(1e-4);
        let mut heights: Vec<u16> = Vec::new();
        heights.try_reserve_exact(count).ok()?;
        for row in 0..ground.height {
            if !read(row, &mut line) {
                return None;
            }
            heights.extend(line.iter().map(|h| ((h - low) / scale + 0.5) as u16));
        }

        let per = tile / ground.step;
        let mut ground_max = Vec::with_capacity(columns * rows);
        for row in 0..rows {
            let y0 = ((row as f32 * per) as usize).saturating_sub(1);
            let y1 = ((((row + 1) as f32 * per) as usize) + 1).min(ground.height - 1);
            for column in 0..columns {
                let x0 = ((column as f32 * per) as usize).saturating_sub(1);
                let x1 = ((((column + 1) as f32 * per) as usize) + 1).min(ground.width - 1);
                let mut top = 0;
                for y in y0..=y1 {
                    for x in x0..=x1 {
                        top = heights[y * ground.width + x].max(top);
                    }
                }
                ground_max.push(low + (top as f32 + 1.0) * scale);
            }
        }

        let spans: Vec<_> = objects
            .iter()
            .map(|object| {
                let (low, high) = match object {
                    // The engine only meets a tree in the tile that owns it.
                    Object::Tree { foot, .. } => (*foot, *foot),
                    Object::Wall { slab, .. } | Object::Building(slab) => slab.bounds(),
                };
                let clamp = |v: f32, n: usize| ((v / tile).max(0.0) as usize).min(n - 1);
                [
                    clamp(low[0], columns),
                    clamp(high[0], columns),
                    clamp(low[1], rows),
                    clamp(high[1], rows),
                ]
            })
            .collect();
        let mut starts = vec![0u32; columns * rows + 1];
        for [x0, x1, y0, y1] in &spans {
            for y in *y0..=*y1 {
                for x in *x0..=*x1 {
                    starts[y * columns + x + 1] += 1;
                }
            }
        }
        for i in 1..starts.len() {
            starts[i] += starts[i - 1];
        }
        let mut refs = vec![0u32; *starts.last()? as usize];
        let mut fill = starts.clone();
        for (index, [x0, x1, y0, y1]) in spans.iter().enumerate() {
            for y in *y0..=*y1 {
                for x in *x0..=*x1 {
                    let slot = &mut fill[y * columns + x];
                    refs[*slot as usize] = index as u32;
                    *slot += 1;
                }
            }
        }
        Some(Self {
            width: ground.width,
            height: ground.height,
            step: ground.step,
            base: low,
            scale,
            heights,
            tile,
            columns,
            rows,
            ground_max,
            foliage,
            objects,
            starts,
            refs,
        })
    }

    pub fn size(&self) -> (f32, f32) {
        (
            (self.width - 1) as f32 * self.step,
            (self.height - 1) as f32 * self.step,
        )
    }

    pub fn objects(&self) -> usize {
        self.objects.len()
    }

    pub fn ground(&self, x: f32, y: f32) -> f32 {
        let fx = (x / self.step).clamp(0.0, (self.width - 1) as f32);
        let fy = (y / self.step).clamp(0.0, (self.height - 1) as f32);
        let (x0, y0) = (
            (fx as usize).min(self.width - 2),
            (fy as usize).min(self.height - 2),
        );
        let (tx, ty) = (fx - x0 as f32, fy - y0 as f32);
        let at = |x: usize, y: usize| self.heights[y * self.width + x] as f32;
        let a = at(x0, y0) * (1.0 - tx) + at(x0 + 1, y0) * tx;
        let b = at(x0, y0 + 1) * (1.0 - tx) + at(x0 + 1, y0 + 1) * tx;
        self.base + (a * (1.0 - ty) + b * ty) * self.scale
    }

    fn tile_objects(&self, tile: usize) -> &[u32] {
        &self.refs[self.starts[tile] as usize..self.starts[tile + 1] as usize]
    }

    fn building_at(&self, x: f32, y: f32) -> Option<(u32, &Slab)> {
        let column = ((x / self.tile).max(0.0) as usize).min(self.columns - 1);
        let row = ((y / self.tile).max(0.0) as usize).min(self.rows - 1);
        self.tile_objects(row * self.columns + column)
            .iter()
            .find_map(|&index| match &self.objects[index as usize] {
                Object::Building(slab) if slab.covers(x, y) => Some((index, slab)),
                _ => None,
            })
    }

    /// An observer `height` above the ground at `x`, `y`, or above `surface`
    /// when that point is up on a building.
    pub fn eye(&self, x: f32, y: f32, surface: f32, height: f32) -> Eye {
        let ground = self.ground(x, y);
        let (floor, building) = match self.building_at(x, y) {
            Some((index, _)) => (surface.max(ground), index),
            None => (ground, NONE),
        };
        Eye {
            at: [x, y, floor + height],
            building,
        }
    }

    pub fn clear(&self, eye: &Eye, target: Point) -> bool {
        self.verdict(eye, target) == Verdict::Clear
    }

    pub fn verdict(&self, eye: &Eye, target: Point) -> Verdict {
        self.trace(eye, target, NONE)
    }

    fn trace(&self, eye: &Eye, target: Point, inside: u32) -> Verdict {
        let from = eye.at;
        let ray = [
            target[0] - from[0],
            target[1] - from[1],
            target[2] - from[2],
        ];
        let reach = ray[0].abs().max(ray[1].abs());
        let steps = (reach / self.step + 0.5) as i32;
        if steps < 1 {
            return Verdict::Clear;
        }
        let marks = steps as f32;
        let major = (ray[1].abs() > ray[0].abs()) as usize;
        let minor = 1 - major;
        let slope = ray[minor] / ray[major];
        let slant = -0.5 * (1.0 + slope * slope).ln();
        let limit = CLEAR.ln();
        let last = |v: f32, n: usize| ((v / self.tile).max(0.0) as i32).min(n as i32 - 1);
        let mut cell = [last(from[0], self.columns), last(from[1], self.rows)];
        let end = [last(target[0], self.columns), last(target[1], self.rows)];
        let first = cell;
        // The engine walks from the lower end, by x and then y, and leaves out
        // one more tile next to the higher end.
        let span = (end[major] - first[major]).abs();
        let half = |v: f32| (v / self.tile + 0.5) as i32;
        let forward = (half(from[0]), half(from[1])) <= (half(target[0]), half(target[1]));
        let omitted = if forward { span - 1 } else { 1 };
        let share = ray[2] / (span + 1) as f32;
        let mut next = [f32::INFINITY; 2];
        let mut pace = [f32::INFINITY; 2];
        let mut turn = [0i32; 2];
        for i in 0..2 {
            if ray[i].abs() > 1e-6 {
                turn[i] = if ray[i] > 0.0 { 1 } else { -1 };
                let edge = (cell[i] + (ray[i] > 0.0) as i32) as f32 * self.tile;
                next[i] = (edge - from[i]) / ray[i];
                pace[i] = self.tile / ray[i].abs();
            }
        }

        let (inverse, scale) = (1.0 / marks, 1.0 / self.scale);
        let unit = 1.0 / self.step;
        let mut light = 0.0f32;
        let mut start = 0.0f32;
        loop {
            let stop = next[0].min(next[1]).min(1.0);
            let index = cell[1] as usize * self.columns + cell[0] as usize;
            let (za, zb) = (from[2] + ray[2] * start, from[2] + ray[2] * stop);
            let floor = za.min(zb);

            if floor <= self.ground_max[index] {
                let until = ((stop * marks) as i32).min(steps - 1);
                for mark in (start * marks) as i32 + 1..=until {
                    let t = mark as f32 * inverse;
                    let x = ((from[0] + ray[0] * t) * unit + 0.5) as usize;
                    let y = ((from[1] + ray[1] * t) * unit + 0.5) as usize;
                    let z = (from[2] + ray[2] * t - self.base) * scale;
                    let at = y.min(self.height - 1) * self.width + x.min(self.width - 1);
                    if self.heights[at] as f32 >= z {
                        return Verdict::Ground;
                    }
                }
            }

            // One tile counts per step along the longer axis, none at the ends.
            let walked = (cell[major] - first[major]).abs();
            let between = walked > 0 && walked < span && walked != omitted && {
                let middle = |i: usize| (cell[i] as f32 + 0.5) * self.tile;
                let across = from[minor] + (middle(major) - from[major]) * slope;
                (across - middle(minor)).abs() <= self.tile * 0.5
            };
            let foliage = self.foliage[index];
            if between && foliage.light < 0.0 {
                let steps = walked + forward as i32;
                if foliage.top >= from[2] + share * steps as f32 {
                    light += foliage.light + slant;
                }
            }

            for &object in self.tile_objects(index) {
                match &self.objects[object as usize] {
                    Object::Building(slab) => {
                        if object != eye.building
                            && object != inside
                            && slab.enter(from, ray).is_some()
                        {
                            return Verdict::Building;
                        }
                    }
                    Object::Wall {
                        slab,
                        at,
                        light: through,
                        peek,
                    } => {
                        // Walls span tiles; count each where the line enters it.
                        let Some(enter) = slab.enter(from, ray) else {
                            continue;
                        };
                        if enter < start || (enter >= stop && stop < 1.0) {
                            continue;
                        }
                        if *peek {
                            let near = |p: Point| {
                                let d = [p[0] - at[0], p[1] - at[1], p[2] - at[2]];
                                dot(d, d) <= PEEK * PEEK
                            };
                            if !near(from) && !near(target) {
                                return Verdict::Wall;
                            }
                        } else {
                            light += through;
                        }
                    }
                    Object::Tree {
                        foot,
                        height,
                        radius,
                        light: through,
                        middle,
                        reach,
                    } => {
                        if !between {
                            continue;
                        }
                        let m = [
                            middle[0] - from[0],
                            middle[1] - from[1],
                            middle[2] - from[2],
                        ];
                        let along = dot(m, ray);
                        if dot(m, m) - along * along / dot(ray, ray) > reach * reach {
                            continue;
                        }
                        let d = [foot[0] - from[0], foot[1] - from[1]];
                        let flat = ray[0] * ray[0] + ray[1] * ray[1];
                        let t = ((d[0] * ray[0] + d[1] * ray[1]) / flat).clamp(0.0, 1.0);
                        let (dx, dy) = (ray[0] * t - d[0], ray[1] * t - d[1]);
                        let z = from[2] + ray[2] * t;
                        let dz = z - z.clamp(foot[2], foot[2] + height);
                        if dx * dx + dy * dy + dz * dz <= radius * radius {
                            light += through;
                        }
                    }
                }
            }
            if light <= limit {
                return Verdict::Cover;
            }
            if stop >= 1.0 || cell == end {
                return Verdict::Clear;
            }
            let axis = (next[1] < next[0]) as usize;
            cell[axis] += turn[axis];
            next[axis] += pace[axis];
            start = stop;
            let count = [self.columns as i32, self.rows as i32][axis];
            if cell[axis] < 0 || cell[axis] >= count {
                return Verdict::Clear;
            }
        }
    }

    fn cell(&self, eye: &Eye, x: f32, y: f32, targets: [f32; 2]) -> [u8; 2] {
        let ground = self.ground(x, y);
        let (inside, tall) = match self.building_at(x, y) {
            Some((index, _)) if index == eye.building => return [255; 2],
            // Seeing any storey of a building counts for the tall target.
            Some((index, slab)) => (index, slab.bounds().1[2] - 0.5),
            None => (NONE, ground + targets[1]),
        };
        if self.trace(eye, [x, y, tall], inside) != Verdict::Clear {
            return [0; 2];
        }
        let low = self.trace(eye, [x, y, ground + targets[0]], inside) == Verdict::Clear;
        [if low { 255 } else { 0 }, 255]
    }

    /// Visibility of the whole map. `targets` are the low and tall target
    /// heights. Returns `None` once `stop` is raised.
    pub fn field(
        &self,
        eye: &Eye,
        cell: f32,
        targets: [f32; 2],
        threads: usize,
        stop: &AtomicBool,
    ) -> Option<Field> {
        let (width, height) = self.size();
        let columns = (width / cell).ceil().max(1.0) as usize;
        let rows = (height / cell).ceil().max(1.0) as usize;
        let mut seen = Vec::new();
        seen.try_reserve_exact(columns.checked_mul(rows)?).ok()?;
        seen.resize(columns * rows, [0u8; 2]);
        let next = AtomicUsize::new(0);
        let lines: Vec<_> = seen
            .chunks_mut(columns)
            .map(|line| std::sync::Mutex::new(Some(line)))
            .collect();
        let work = || {
            while !stop.load(Ordering::Relaxed) {
                let row = next.fetch_add(1, Ordering::Relaxed);
                let Some(line) = lines.get(row).and_then(|l| l.lock().ok()?.take()) else {
                    return;
                };
                let y = ((row as f32 + 0.5) * cell).min(height);
                for (column, out) in line.iter_mut().enumerate() {
                    let x = ((column as f32 + 0.5) * cell).min(width);
                    *out = self.cell(eye, x, y, targets);
                }
            }
        };
        std::thread::scope(|scope| {
            for _ in 1..threads.max(1) {
                // Losing a helper only slows the pass down.
                let _ = std::thread::Builder::new()
                    .stack_size(128 * 1024)
                    .spawn_scoped(scope, work);
            }
            work();
        });
        drop(lines);
        (!stop.load(Ordering::Relaxed)).then_some(Field {
            cell,
            columns,
            rows,
            seen,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TILES: usize = 32;

    fn model(
        height: impl Fn(usize, usize) -> f32,
        foliage: impl Fn(usize, usize) -> Foliage,
        objects: Vec<Object>,
    ) -> Model {
        let side = TILES * 8 + 1;
        let ground = Grid {
            width: side,
            height: side,
            step: 1.0,
        };
        let read = |y: usize, line: &mut [f32]| {
            for (x, h) in line.iter_mut().enumerate() {
                *h = height(x, y);
            }
            true
        };
        let tiles = (0..TILES * TILES)
            .map(|i| foliage(i % TILES, i / TILES))
            .collect();
        Model::new(ground, read, 8.0, TILES, TILES, tiles, objects).unwrap()
    }

    fn bare(_: usize, _: usize) -> Foliage {
        Foliage {
            top: 0.0,
            light: 1.0,
        }
    }

    fn slab(low: Point, high: Point) -> Slab {
        Slab {
            axes: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
            low,
            high,
        }
    }

    fn sees(m: &Model, x: f32, y: f32) -> bool {
        m.clear(&m.eye(20.0, 100.0, 0.0, 1.6), [x, y, m.ground(x, y) + 1.25])
    }

    #[test]
    fn flat_ground_is_all_visible() {
        let m = model(|_, _| 5.0, bare, vec![]);
        let eye = m.eye(128.0, 128.0, 0.0, 1.6);
        let field = m
            .field(&eye, 4.0, [1.25, 2.55], 4, &AtomicBool::new(false))
            .unwrap();
        assert_eq!((field.columns, field.rows), (64, 64));
        assert!(field.seen.iter().all(|s| *s == [255, 255]));
    }

    #[test]
    fn a_ridge_hides_the_ground_behind_it() {
        let m = model(|x, _| if x == 100 { 6.0 } else { 0.0 }, bare, vec![]);
        assert!(sees(&m, 90.0, 100.0));
        assert!(!sees(&m, 140.0, 100.0));
        assert!(!sees(&m, 140.0, 160.0));
    }

    #[test]
    fn foliage_adds_up_with_depth() {
        let leaves = |x: usize, _: usize| Foliage {
            top: 3.0,
            light: if (5..25).contains(&x) { 0.69 } else { 1.0 },
        };
        let m = model(|_, _| 0.0, leaves, vec![]);
        assert!(sees(&m, 70.0, 100.0));
        assert!(!sees(&m, 190.0, 100.0));
    }

    #[test]
    fn buildings_block_except_the_one_observed_from() {
        let block = Object::Building(slab([60.0, 90.0, 0.0], [70.0, 110.0, 8.0]));
        let m = model(|_, _| 0.0, bare, vec![block]);
        assert!(!sees(&m, 120.0, 100.0));
        assert!(sees(&m, 120.0, 200.0));
        let roof = m.eye(65.0, 100.0, 8.0, 1.6);
        assert!((roof.at[2] - 9.6).abs() < 0.01);
        assert!(m.clear(&roof, [120.0, 100.0, 1.25]));
        assert_eq!(
            m.cell(&m.eye(20.0, 100.0, 0.0, 1.6), 65.0, 100.0, [1.25, 2.55]),
            [255, 255]
        );
    }

    #[test]
    fn hedges_open_up_for_whoever_stands_next_to_them() {
        let hedge = |x: f32| Object::Wall {
            slab: slab([x, 99.0, 0.0], [x + 0.5, 102.0, 3.0]),
            at: [x, 100.5, 0.0],
            light: 0.3,
            peek: true,
        };
        assert!(!sees(
            &model(|_, _| 0.0, bare, vec![hedge(60.0)]),
            120.0,
            100.0
        ));
        assert!(sees(
            &model(|_, _| 0.0, bare, vec![hedge(23.0)]),
            120.0,
            100.0
        ));
    }

    #[test]
    fn a_wall_on_a_tile_edge_counts_once() {
        let fence = |x: f32| Object::Wall {
            slab: slab([x - 0.3, 90.0, 0.0], [x + 0.3, 110.0, 3.0]),
            at: [x, 100.0, 0.0],
            light: 0.3,
            peek: false,
        };
        assert!(sees(
            &model(|_, _| 0.0, bare, vec![fence(64.0)]),
            120.0,
            100.0
        ));
        let two = vec![fence(64.0), fence(80.0)];
        assert!(!sees(&model(|_, _| 0.0, bare, two), 120.0, 100.0));
    }

    #[test]
    fn a_tree_line_thins_the_view() {
        let tree = |x: f32| Object::Tree {
            foot: [x, 100.0, 0.0],
            height: 6.0,
            radius: 3.0,
            light: 0.4,
            middle: [x, 100.0, 4.0],
            reach: 6.0,
        };
        let m = |n: usize| {
            let trees = (0..n).map(|i| tree(50.0 + 10.0 * i as f32)).collect();
            model(|_, _| 0.0, bare, trees)
        };
        assert!(sees(&m(2), 150.0, 100.0));
        assert!(!sees(&m(3), 150.0, 100.0));
        assert!(sees(&m(3), 150.0, 180.0));
    }

    #[test]
    fn raising_the_flag_abandons_the_pass() {
        let m = model(|_, _| 0.0, bare, vec![]);
        let eye = m.eye(10.0, 10.0, 0.0, 1.6);
        assert!(
            m.field(&eye, 4.0, [1.0, 2.0], 2, &AtomicBool::new(true))
                .is_none()
        );
    }
}
