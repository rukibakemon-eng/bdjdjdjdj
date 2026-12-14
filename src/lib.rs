#![feature(proc_macro_hygiene)]
#![allow(clippy::missing_safety_doc)]

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};

use skyline::hooks::{getRegionAddress, Region};
use skyline::nn::ro::LookupSymbol;
use smash::app::{lua_bind::*, sv_battle_object, BattleObjectModuleAccessor, FighterEntryID};
use smash::lib::lua_const::*;

// ===== 調整値 =====
const LOCAL_PLAYER_IDX: i32 = 0;    // 0 = P1, 1 = P2
const RELEASE_HOLD_FRAMES: u32 = 5; // ガードを離しておくフレーム数
const REACH: f32 = 18.0;            // この距離以内に攻撃判定が出たら離す
const MAX_HITBOX_ID: i32 = 8;

// ===== ゲーム側の構造体 =====
#[repr(C)]
pub struct MappedInputs {
    pub buttons: u32,
    pub lstick_x: i8,
    pub lstick_y: i8,
    pub rstick_x: i8,
    pub rstick_y: i8,
}

#[repr(C)]
pub struct SomeControllerStruct {
    padding: [u8; 0x10],
    pub controller: *mut u8,
}

const BUTTON_GUARD: u32 = 0x8;
const BUTTON_GUARD_HOLD: u32 = 0x10000;

// ===== 状態管理 =====
static FIGHTER_MANAGER_ADDR: AtomicUsize = AtomicUsize::new(0);
static FIM_ADDR: AtomicUsize = AtomicUsize::new(0);
static RELEASE_COUNTER: AtomicU32 = AtomicU32::new(0);
static IS_RELEASING: AtomicBool = AtomicBool::new(false);

static NEEDLE_FIM_1301: &[u8] = &[
    0xff, 0x03, 0x02, 0xd1,
    0xf7, 0x23, 0x00, 0xf9,
    0xf6, 0x57, 0x05, 0xa9,
    0xf4, 0x4f, 0x06, 0xa9,
    0xfd, 0x7b, 0x07, 0xa9,
    0xfd, 0xc3, 0x01, 0x91,
    0x3f, 0x04, 0x00, 0x31,
    0xe0, 0x77, 0x00, 0x54,
];

static NEEDLE_FIM_1302_PLUS: &[u8] = &[
    0xff, 0x03, 0x02, 0xd1,
    0xf8, 0x5f, 0x04, 0xa9,
    0xf6, 0x57, 0x05, 0xa9,
    0xf4, 0x4f, 0x06, 0xa9,
    0xfd, 0x7b, 0x07, 0xa9,
    0xfd, 0xc3, 0x01, 0x91,
    0x3f, 0x04, 0x00, 0x31,
];

static NEEDLE_FIM_FALLBACK: &[u8] = &[
    0x3f, 0x04, 0x00, 0x31,
    0xe0, 0x77, 0x00, 0x54,
    0xf3, 0x03, 0x02, 0xaa,
    0xf4, 0x03, 0x01, 0x2a,
    0xf5, 0x03, 0x00, 0xaa,
];

unsafe fn find_fim_address() -> Option<usize> {
    let start = getRegionAddress(Region::Text) as *const u8;
    let end = getRegionAddress(Region::Rodata) as *const u8;
    let len = end.offset_from(start) as usize;
    let hay = std::slice::from_raw_parts(start, len);

    if let Some(off) = memchr::memmem::find(hay, NEEDLE_FIM_1302_PLUS) {
        return Some(start as usize + off);
    }
    if let Some(off) = memchr::memmem::find(hay, NEEDLE_FIM_1301) {
        return Some(start as usize + off);
    }
    if let Some(off) = memchr::memmem::find(hay, NEEDLE_FIM_FALLBACK) {
        let search_start = off.saturating_sub(0x40);
        if let Some(head_rel) = memchr::memmem::rfind(&hay[search_start..off], &[0xff, 0x03, 0x02, 0xd1]) {
            return Some(start as usize + search_start + head_rel);
        }
    }
    None
}

unsafe fn my_fighter() -> Option<*mut BattleObjectModuleAccessor> {
    let mgr_ptr = FIGHTER_MANAGER_ADDR.load(Ordering::Relaxed);
    if mgr_ptr == 0 {
        return None;
    }
    let mgr = *(mgr_ptr as *mut *mut smash::app::FighterManager);
    if mgr.is_null() {
        return None;
    }
    let entry = FighterManager::get_fighter_entry(mgr, FighterEntryID(LOCAL_PLAYER_IDX));
    if entry.is_null() {
        return None;
    }
    let id = FighterEntry::current_fighter_id(entry);
    let boma = sv_battle_object::module_accessor(id as u32);
    if boma.is_null() {
        None
    } else {
        Some(boma)
    }
}

unsafe fn incoming_hit(boma: *mut BattleObjectModuleAccessor) -> bool {
    let my_id = (*boma).battle_object_id;
    let my_pos = *PostureModule::pos(boma);

    let mgr_ptr = FIGHTER_MANAGER_ADDR.load(Ordering::Relaxed);
    if mgr_ptr == 0 {
        return false;
    }
    let mgr = *(mgr_ptr as *mut *mut smash::app::FighterManager);
    if mgr.is_null() {
        return false;
    }

    let count = FighterManager::entry_count(mgr);
    for i in 0..count {
        let entry = FighterManager::get_fighter_entry(mgr, FighterEntryID(i));
        if entry.is_null() {
            continue;
        }
        let id = FighterEntry::current_fighter_id(entry);
        if id == my_id {
            continue;
        }
        let other = sv_battle_object::module_accessor(id as u32);
        if other.is_null() || (*other).battle_object_id == my_id {
            continue;
        }

        let opp_pos = *PostureModule::pos(other);
        let dx = opp_pos.x - my_pos.x;
        let dy = opp_pos.y - my_pos.y;
        let dz = opp_pos.z - my_pos.z;
        let dist = (dx * dx + dy * dy + dz * dz).sqrt();

        for h in 0..MAX_HITBOX_ID {
            if !AttackModule::is_attack(other, h, false) {
                continue;
            }
            let data = *AttackModule::attack_data(other, h, false);
            if dist - data.size < REACH {
                return true;
            }
        }
    }
    false
}

unsafe fn on_input(player_idx: i32, out: *mut MappedInputs) {
    if player_idx != LOCAL_PLAYER_IDX || out.is_null() {
        return;
    }

    let held = ((*out).buttons & (BUTTON_GUARD | BUTTON_GUARD_HOLD)) != 0;
    if !held {
        IS_RELEASING.store(false, Ordering::Relaxed);
        RELEASE_COUNTER.store(0, Ordering::Relaxed);
        return;
    }

    if IS_RELEASING.load(Ordering::Relaxed) {
        let rem = RELEASE_COUNTER.load(Ordering::Relaxed);
        if rem > 0 {
            RELEASE_COUNTER.store(rem - 1, Ordering::Relaxed);
            (*out).buttons &= !(BUTTON_GUARD | BUTTON_GUARD_HOLD);
            return;
        } else {
            IS_RELEASING.store(false, Ordering::Relaxed);
        }
    }

    let boma = match my_fighter() {
        Some(b) => b,
        None => return,
    };

    let status = StatusModule::status_kind(boma);
    if status == *FIGHTER_STATUS_KIND_GUARD_DAMAGE {
        return;
    }
    if !(*FIGHTER_STATUS_KIND_GUARD_ON..=*FIGHTER_STATUS_KIND_GUARD).contains(&status) {
        return;
    }

    if incoming_hit(boma) {
        IS_RELEASING.store(true, Ordering::Relaxed);
        RELEASE_COUNTER.store(RELEASE_HOLD_FRAMES, Ordering::Relaxed);
        (*out).buttons &= !(BUTTON_GUARD | BUTTON_GUARD_HOLD);
    }
}

#[skyline::hook(replace = FIM_ADDR)]
unsafe fn handle_final_input_mapping(
    mappings: *mut u8,
    player_idx: i32,
    out: *mut MappedInputs,
    controller_struct: &mut SomeControllerStruct,
    arg: bool,
) {
    original!()(mappings, player_idx, out, controller_struct, arg);
    on_input(player_idx, out);
}

#[skyline::main(name = "auto_parry")]
pub fn main() {
    unsafe {
        let mut addr: usize = 0;
        LookupSymbol(
            &mut addr as *mut usize,
            b"_ZN3lib9SingletonIN3app14FighterManagerEE9instance_E\0".as_ptr(),
        );
        FIGHTER_MANAGER_ADDR.store(addr, Ordering::Relaxed);

        if let Some(fim) = find_fim_address() {
            FIM_ADDR.store(fim, Ordering::Relaxed);
            skyline::install_hook!(handle_final_input_mapping);
            println!("[auto_parry] Hooked FinalInputMapping at {:#x}", fim);
        } else {
            println!("[auto_parry] FinalInputMapping not found.");
        }
    }
}
