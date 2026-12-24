//! Right-click orders: lets one mod turn a right click on the battlefield into
//! a movement order, using the engine's own waypoint functions.
//!
//! The engine looks up the map under the cursor only while a command is being
//! placed. An order therefore starts the command, waits for the next frame's
//! lookup with the cursor held at the click, and then places the waypoint.

use crate::*;
use coke_host::OrderHookFn;
use core::cell::{Cell, RefCell};
use core::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::collections::VecDeque;
use std::sync::OnceLock;

const COMMAND_STATE: usize = 0x38;
const CURSOR_ON_MAP: usize = 0xe2;
const SELECTION: usize = 0x8a0;
const SELECTED_WAYPOINT: usize = 0x8b8;
const GAME_TYPE: usize = 0x8c4;
const UNIT_PATH: usize = 0xf8;
const WAYPOINT_BYTES: usize = 0x48;
const OWNER_VIEW: usize = 0x28;
const OWNER_MODAL: usize = 0x44;
const VIEW_COMMAND: usize = 0x54;
const PHASE_STRIDE: usize = 0x44;
/// `REAL_TIME` here is what makes the game's big red button pause.
const PHASE_PACE: usize = 0x0c;
const REAL_TIME: u32 = 2;
/// The panel button that deletes every waypoint of the selected units.
const CLEAR_ORDERS_BUTTON: i32 = 0x41;
const IDLE: u32 = 0;
const PLACING_MOVEMENT: u32 = 1;
/// Bounds the delete loop; the engine stops at an undeletable waypoint itself.
const MAX_WAYPOINTS: usize = 512;
const DRAG_PIXELS: i32 = 4;
/// Frames to wait for a lookup; there is none when the click hit the sky.
const LOOKUP_FRAMES: u32 = 4;
const MAX_QUEUED: usize = 8;

static HOOK: OnceLock<OrderHookFn> = OnceLock::new();
static KEYS: OnceLock<Vec<(i32, u32)>> = OnceLock::new();
/// The bound key whose press was used up, or 0.
static TAKEN_KEY: AtomicI32 = AtomicI32::new(0);
static SWALLOW_UP: AtomicBool = AtomicBool::new(false);
static SWALLOW_MENU_KEY: AtomicBool = AtomicBool::new(false);

thread_local! {
    static IN_HOOK: Cell<bool> = const { Cell::new(false) };
    static HELD: Cell<Option<(usize, isize)>> = const { Cell::new(None) };
    static CLICKED_AT: Cell<isize> = const { Cell::new(0) };
    static QUEUE: RefCell<VecDeque<Order>> = const { RefCell::new(VecDeque::new()) };
}

type Method = unsafe extern "thiscall" fn(usize) -> usize;
type MethodWithArg = unsafe extern "thiscall" fn(usize, i32) -> usize;

#[derive(Clone, Copy)]
struct Order {
    command: u32,
    append: bool,
    /// Click position in the engine's client coordinates.
    at: isize,
    /// Frames since the command was started, once it was.
    waited: Option<u32>,
}

struct Battle {
    anchors: profile::Orders,
    world: usize,
    owner: usize,
}

fn method(rva: u32) -> Option<Method> {
    let address = profile::profile_addr(rva)?;
    Some(unsafe { core::mem::transmute::<usize, Method>(address) })
}

fn method_with_arg(rva: u32) -> Option<MethodWithArg> {
    let address = profile::profile_addr(rva)?;
    Some(unsafe { core::mem::transmute::<usize, MethodWithArg>(address) })
}

/// The engine's `bool` results leave the upper bytes of EAX undefined.
fn truthy(value: usize) -> bool {
    value as u8 != 0
}

unsafe fn write_u32(address: usize, value: u32) {
    unsafe { (address as *mut u32).write_unaligned(value) }
}

impl Battle {
    unsafe fn current() -> Option<Self> {
        unsafe {
            let p = profile::profile()?;
            let pointer = |rva: u32| {
                los::rd_u32(profile::profile_addr(rva)?)
                    .map(|v| v as usize)
                    .filter(|v| *v > 0x10000)
            };
            Some(Self {
                anchors: p.orders?,
                world: pointer(p.los.as_ref()?.world_ptr)?,
                owner: pointer(p.scene.as_ref()?.owner_ptr)?,
            })
        }
    }

    unsafe fn field(&self, offset: usize) -> Option<u32> {
        unsafe { los::rd_u32(self.world + offset) }
    }

    /// The player's own selected unit, when it can take orders.
    unsafe fn unit(&self) -> Option<usize> {
        unsafe {
            let unit = method(self.anchors.selected_unit)?(self.world);
            (unit > 0x10000).then_some(unit)
        }
    }

    unsafe fn accepts_orders(&self) -> bool {
        unsafe {
            (self.field(COMMAND_STATE) == Some(IDLE) || pending())
                && self.unit().is_some()
                && method(self.anchors.orders_allowed).is_some_and(|f| truthy(f(self.owner)))
        }
    }

    unsafe fn phase_row(&self) -> Option<usize> {
        unsafe {
            let phase = los::rd_u32(self.owner + self.anchors.phase_off as usize)? as usize;
            Some(profile::profile_addr(self.anchors.phase_table)? + phase * PHASE_STRIDE)
        }
    }

    /// Step through the unit's waypoints. The unit itself, with no waypoint
    /// selected, is the stop between the last one and the first.
    unsafe fn step_waypoint(&self, forward: bool) -> Option<()> {
        unsafe {
            if pending() || !self.accepts_orders() {
                return None;
            }
            let path = self.unit()? + UNIT_PATH;
            let bytes = los::rd_u32(path + 4)?.checked_sub(los::rd_u32(path)?)?;
            let count = (bytes as usize / WAYPOINT_BYTES) as i32;
            let selected = self.field(SELECTED_WAYPOINT)? as i32;
            let next = next_waypoint(selected, count, forward);
            if next != selected {
                method_with_arg(self.anchors.select_waypoint)?(self.world, next);
            }
            Some(())
        }
    }

    unsafe fn clear_orders(&self) -> Option<()> {
        unsafe {
            self.unit()?;
            let view = los::rd_u32(self.owner + OWNER_VIEW)? as usize;
            let allowed = truthy(method(self.anchors.orders_allowed)?(self.owner));
            if pending() || !allowed || view < 0x10000 {
                return None;
            }
            method_with_arg(self.anchors.view_command)?(view, CLEAR_ORDERS_BUTTON);
            Some(())
        }
    }

    unsafe fn toggle_pause(&self) -> Option<()> {
        unsafe {
            // Network games ask the opponent, who answers with Space.
            let network = matches!(self.field(GAME_TYPE)?, 4 | 6);
            let real_time = los::rd_u32(self.phase_row()? + PHASE_PACE)? == REAL_TIME;
            if network || !real_time || los::rd_u32(self.owner + OWNER_MODAL)? != 0 {
                return None;
            }
            method(self.anchors.toggle_pause)?(self.owner);
            Some(())
        }
    }

    unsafe fn delete_path(&self, unit: usize) -> Option<()> {
        unsafe {
            let delete = method_with_arg(self.anchors.delete_waypoint)?;
            for _ in 0..MAX_WAYPOINTS {
                if !truthy(delete(unit, 0)) {
                    break;
                }
            }
            method(self.anchors.delete_group_paths)?(self.world + SELECTION);
            Some(())
        }
    }

    unsafe fn begin(&self, command: u32) -> Option<()> {
        unsafe {
            self.unit()?;
            let view = los::rd_u32(self.owner + OWNER_VIEW)? as usize;
            if view < 0x10000 || self.field(COMMAND_STATE)? != IDLE {
                return None;
            }
            if self.field(SELECTED_WAYPOINT)? as i32 >= 0 {
                method_with_arg(self.anchors.select_waypoint)?(self.world, -1);
            }
            ((self.world + CURSOR_ON_MAP) as *mut u8).write(0);
            write_u32(view + VIEW_COMMAND, command);
            write_u32(self.world + COMMAND_STATE, PLACING_MOVEMENT);
            Some(())
        }
    }

    unsafe fn place(&self, append: bool) -> Option<()> {
        unsafe {
            let a = &self.anchors;
            let unit = self.unit()?;
            let place = method(match los::rd_u32(self.phase_row()?)? {
                1 => a.place_setup,
                2 => a.place_deploy,
                _ => a.place_battle,
            })?;
            // Keep the old path when the unit cannot go to the new spot.
            if method_with_arg(a.destination)?(self.world, 0) != 0 {
                if !append {
                    self.delete_path(unit);
                }
                place(self.world);
            }
            Some(())
        }
    }

    /// Advance the front order. Returns true once it is finished.
    unsafe fn step(&self, order: &mut Order) -> bool {
        unsafe {
            let Some(waited) = order.waited.as_mut() else {
                order.waited = Some(0);
                return self.begin(order.command).is_none();
            };
            // Something else, such as a hotkey, took over the command.
            if self.field(COMMAND_STATE) != Some(PLACING_MOVEMENT) {
                return true;
            }
            *waited += 1;
            let found = self.field(CURSOR_ON_MAP).is_some_and(|v| v & 0xff != 0);
            if !found && *waited < LOOKUP_FRAMES {
                return false;
            }
            if found {
                self.place(order.append);
            }
            write_u32(self.world + COMMAND_STATE, IDLE);
            true
        }
    }
}

fn next_waypoint(selected: i32, count: i32, forward: bool) -> i32 {
    let stops = count + 1;
    let step = if forward { 1 } else { -1 };
    (selected.clamp(-1, count - 1) + 1 + step).rem_euclid(stops) - 1
}

fn pending() -> bool {
    QUEUE.with_borrow(|q| !q.is_empty())
}

/// Where the engine must see the cursor while an order waits for its lookup.
pub fn held_cursor() -> Option<(i32, i32)> {
    QUEUE.with_borrow(|q| q.front().map(|o| unpack_point(o.at)))
}

/// Run once per presented frame on the game thread.
pub unsafe fn frame() {
    let Some(mut order) = QUEUE.with_borrow(|q| q.front().copied()) else {
        return;
    };
    let finished = unsafe { Battle::current().is_none_or(|b| b.step(&mut order)) };
    QUEUE.with_borrow_mut(|q| {
        if finished {
            q.pop_front();
        } else if let Some(front) = q.front_mut() {
            *front = order;
        }
    });
}

pub fn publish_keys(keys: Vec<(i32, u32)>) {
    let _ = KEYS.set(keys);
}

unsafe fn press(vk: i32) -> bool {
    let Some(&(_, action)) = KEYS
        .get()
        .and_then(|keys| keys.iter().find(|(key, _)| *key == vk))
    else {
        return false;
    };
    // With a modifier the key stays the game's; side buttons are never its own.
    let mouse = vk < 0x08;
    if !mouse && [0x10, 0x11, 0x12].into_iter().any(range::key_down) {
        return false;
    }
    unsafe {
        if wtree::dialog_open() {
            return false;
        }
        Battle::current()
            .and_then(|b| match action {
                coke_host::ORDER_KEY_PREVIOUS_WAYPOINT => b.step_waypoint(false),
                coke_host::ORDER_KEY_NEXT_WAYPOINT => b.step_waypoint(true),
                coke_host::ORDER_KEY_CLEAR => b.clear_orders(),
                coke_host::ORDER_KEY_PAUSE => b.toggle_pause(),
                _ => None,
            })
            .is_some()
    }
}

unsafe fn handle_key(msg: u32, wparam: usize, lparam: isize) -> bool {
    let taken = TAKEN_KEY.load(Ordering::Relaxed);
    match msg {
        WM_KEYDOWN => {
            let vk = wparam as i32;
            let repeat = lparam & (1 << 30) != 0;
            let take = if repeat {
                taken == vk
            } else {
                unsafe { press(vk) }
            };
            TAKEN_KEY.store(if take { vk } else { 0 }, Ordering::Relaxed);
            take
        }
        // Follows the key press it was translated from.
        WM_CHAR => taken != 0,
        WM_XBUTTONDOWN | WM_XBUTTONDBLCLK => unsafe {
            press(0x04 + ((wparam >> 16) & 0xffff) as i32)
        },
        _ => false,
    }
}

/// Whether the game must not see `vk` as held.
pub fn withholds(vk: i32) -> bool {
    vk != 0 && TAKEN_KEY.load(Ordering::Relaxed) == vk
}

pub fn supported() -> bool {
    HOOK.get().is_none()
        && profile::profile()
            .is_some_and(|p| p.orders.is_some() && p.los.is_some() && p.scene.is_some())
}

pub fn publish(hook: OrderHookFn) {
    let _ = HOOK.set(hook);
}

/// `CokeHost::order_move`.
pub unsafe extern "system" fn order_move(command: u32, append: i32) -> i32 {
    if !IN_HOOK.get() || !(coke_host::ORDER_FIRST..=coke_host::ORDER_LAST).contains(&command) {
        return 0;
    }
    let order = Order {
        command,
        append: append != 0,
        at: CLICKED_AT.get(),
        waited: None,
    };
    QUEUE.with_borrow_mut(|q| {
        if q.len() >= MAX_QUEUED {
            return 0;
        }
        q.push_back(order);
        1
    })
}

unsafe fn can_order(lparam: isize) -> bool {
    unsafe {
        let (x, y) = unpack_point(lparam);
        los::scene_rect().is_some_and(|[l, t, w, h]| x >= l && x < l + w && y >= t && y < t + h)
            && !wtree::dialog_open()
            && !range::previewing()
            && Battle::current().is_some_and(|b| b.accepts_orders())
    }
}

unsafe fn order(hook: OrderHookFn, lparam: isize) -> bool {
    let accepted = unsafe {
        CLICKED_AT.set(transform_client_lparam(lparam));
        IN_HOOK.set(true);
        let accepted = hook() != 0;
        IN_HOOK.set(false);
        accepted
    };
    if accepted && unsafe { GetKeyState(0x12) } < 0 {
        SWALLOW_MENU_KEY.store(true, Ordering::Relaxed);
    }
    accepted
}

/// Releasing Alt after an Alt+right click must not open the window menu.
pub fn swallow_menu_key() -> bool {
    SWALLOW_MENU_KEY.swap(false, Ordering::Relaxed)
}

/// Returns true when the message is used up. `replay` hands a message that was
/// held back to the engine.
pub unsafe fn handle_message(
    msg: u32,
    wparam: usize,
    lparam: isize,
    replay: impl Fn(u32, usize, isize),
) -> bool {
    if unsafe { handle_key(msg, wparam, lparam) } {
        return true;
    }
    let Some(&hook) = HOOK.get() else {
        return false;
    };
    match msg {
        WM_RBUTTONDOWN | WM_RBUTTONDBLCLK => {
            SWALLOW_UP.store(false, Ordering::Relaxed);
            HELD.set(None);
            if !unsafe { can_order(lparam) } {
                return false;
            }
            if camera_input_capture() {
                let accepted = unsafe { order(hook, lparam) };
                SWALLOW_UP.store(accepted, Ordering::Relaxed);
                return accepted;
            }
            // The engine turns a right drag into a camera move, so wait.
            HELD.set(Some((wparam, lparam)));
            true
        }
        WM_MOUSEMOVE => {
            if let Some((down, at)) = HELD.get() {
                let ((x0, y0), (x, y)) = (unpack_point(at), unpack_point(lparam));
                if (x - x0).abs() >= DRAG_PIXELS || (y - y0).abs() >= DRAG_PIXELS {
                    HELD.set(None);
                    replay(WM_RBUTTONDOWN, down, at);
                }
            }
            pending()
        }
        // A left click now would place the waypoint a second time.
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => pending(),
        WM_RBUTTONUP => {
            if SWALLOW_UP.swap(false, Ordering::Relaxed) {
                return true;
            }
            let Some((down, at)) = HELD.take() else {
                return false;
            };
            if unsafe { can_order(lparam) && order(hook, lparam) } {
                return true;
            }
            replay(WM_RBUTTONDOWN, down, at);
            false
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::next_waypoint;

    #[test]
    fn waypoints_cycle_through_the_unit() {
        let walk = |forward| {
            let mut at = -1;
            [(); 4].map(|_| {
                at = next_waypoint(at, 3, forward);
                at
            })
        };
        assert_eq!(walk(true), [0, 1, 2, -1]);
        assert_eq!(walk(false), [2, 1, 0, -1]);
        assert_eq!(next_waypoint(-1, 0, true), -1);
        assert_eq!(next_waypoint(5, 2, true), -1);
    }
}
