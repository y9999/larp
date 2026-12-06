//! Live switches for two of the title's post effects: the screen-edge
//! **vignette** (`vignette`, `LARP_VIGNETTE`) and **depth of field**
//! (`depth_of_field`, `LARP_DOF`), both on by default.
//!
//! Ported from ReVIctory by ReTerryDavis (`crates/victory-loader/src/postfx.rs`,
//! GPL-3.0-or-later, https://github.com/ReTerryDavis/ReVIctory): the sites, the
//! title's own "off" state written at each, and the reasons are his. Here the
//! entries are detoured with `larp_loader::detour` (which checks the bytes
//! first, so another build is left alone) and each hook is a short naked
//! stub: with the effect on it jumps to the function as it was with every
//! register untouched, so nothing changes until the switch is turned off.
//!
//! Build 1.0.2.1 of the title (image offsets):
//!
//! - Vignette (2 sites):
//!   1. `+0x67e110` `Vignette::UploadCbv(slot_info, out_cbv, in)`, called at
//!      every PostFX constant-buffer site: off, it writes the title's clean
//!      64-byte "off" constants (intensity 0, colour 0, no extra HDR term) to
//!      `out_cbv` and returns without binding the vignette texture.
//!   2. `+0x67e270` `Vignette::PackParams(out, in)` (also the UI/overlay
//!      vignette): off, it tail-jumps to the title's own off initialiser
//!      `+0x67e3d0` (`texture = NULL`, `intensity = 0`, `scale = 2`).
//! - Depth of field (5 sites):
//!   1. `+0x983660` `DoF::Update(dof, ctx)`: off, the active mode `+0x1b8` and
//!      the per-frame prepared flag `+0x278` are cleared; on, the active mode
//!      is put back from the configured one `+0xa4`.
//!   2. `+0x1fb3ee0` `DoF::ComputeFocusRange(in, ctx, near, far, active)`: off,
//!      the three outputs are zeroed and it returns.
//!   3. `+0x9d8300` `DoF::PushFocusPlanes(in, ...)`: off, `in` is made NULL so
//!      the title takes its own reset-and-return path.
//!   4. `+0x1fb3dd0` `DoF::IsBokehEnabled()` and 5. `+0x9d8420`
//!      `DoF::IsFocusPlanesEnabled()`: off, they return 0.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

/// The vignette is drawn (read by the hooks' code as a byte).
pub static VIGNETTE: AtomicBool = AtomicBool::new(true);
/// Depth of field is drawn (read by the hooks' code as a byte).
pub static DOF: AtomicBool = AtomicBool::new(true);

/// The option's value (`crate::settings`); takes effect at the next frame.
pub fn set_vignette(on: bool) {
    let was = VIGNETTE.swap(on, Ordering::Relaxed);
    tracing::info!(enabled = on, was, calls = %counts(), "postfx: vignette");
    println!("settings       postfx: vignette {} (was {}); hook calls/with it off: {}", on, was, counts());
}

/// The option's value (`crate::settings`); takes effect at the next frame.
pub fn set_dof(on: bool) {
    let was = DOF.swap(on, Ordering::Relaxed);
    tracing::info!(enabled = on, was, calls = %counts(), "postfx: depth of field");
    println!("settings       postfx: depth of field {} (was {}); hook calls/with it off: {}", on, was, counts());
}

/// How often each hooked function ran, and how often with its effect off
/// (in the order of [`SITES`]); counted by the hooks' code, reported at each
/// switch.
static CALLS: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];
static OFFS: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];
const SITES: [&str; 7] = ["cbv", "pack", "dof", "range", "focus", "bokeh?", "planes?"];

/// The hooks' counts as one line.
fn counts() -> String {
    SITES
        .iter()
        .enumerate()
        .map(|(i, n)| format!("{n} {}/{}", CALLS[i].load(Ordering::Relaxed), OFFS[i].load(Ordering::Relaxed)))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The title's clean "off" vignette constants (`FUN_14067e3d0` then
/// `FUN_14067e110` with intensity 0, colour 0 and `cbv[0x38] = 0`).
#[repr(C, align(16))]
struct OffVignetteCbv([u32; 16]);

static OFF_VIGNETTE_CBV: OffVignetteCbv = OffVignetteCbv([
    // center.xy = (0.5, 0.5), scale.xy = (2.0, 2.0)
    0x3f00_0000, 0x3f00_0000, 0x4000_0000, 0x4000_0000,
    // color.rgb = (0, 0, 0), intensity = 0.0
    0x0000_0000, 0x0000_0000, 0x0000_0000, 0x0000_0000,
    // 2x2 rotation = identity
    0x3f80_0000, 0x0000_0000, 0x0000_0000, 0x3f80_0000,
    // r_in^2 = 1e-10, r_out^2 - r_in^2 = 1.0, extra = 0.0, inv_span = 1.0
    0x2edb_e6ff, 0x3f80_0000, 0x0000_0000, 0x3f80_0000,
]);

const UPLOAD_CBV_AT: usize = 0x67_e110;
const UPLOAD_CBV_ENTRY: [u8; 10] = [0x56, 0x57, 0x53, 0x48, 0x81, 0xec, 0xa0, 0x00, 0x00, 0x00];
const PACK_PARAMS_AT: usize = 0x67_e270;
const PACK_PARAMS_ENTRY: [u8; 7] = [0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x60];
const VIGNETTE_OFF_INIT_AT: usize = 0x67_e3d0;
const DOF_UPDATE_AT: usize = 0x98_3660;
const DOF_UPDATE_ENTRY: [u8; 7] = [0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x20];
const DOF_RANGE_AT: usize = 0x1fb_3ee0;
const DOF_RANGE_ENTRY: [u8; 7] = [0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x53];
const DOF_FOCUS_AT: usize = 0x9d_8300;
const DOF_FOCUS_ENTRY: [u8; 5] = [0x41, 0x56, 0x56, 0x57, 0x53];
/// `mov rax, [rip + disp32]` to the depth-of-field renderer singleton.
const DOF_BOKEH_GATE_AT: usize = 0x1fb_3dd0;
const DOF_BOKEH_GATE_ENTRY: [u8; 7] = [0x48, 0x8b, 0x05, 0xf1, 0x05, 0xbe, 0x05];
const DOF_FOCUS_GATE_AT: usize = 0x9d_8420;
const DOF_FOCUS_GATE_ENTRY: [u8; 7] = [0x48, 0x8b, 0x05, 0xa1, 0xbf, 0x1b, 0x07];

/// The functions as they were (`larp_loader::detour`), and the title's own
/// vignette "off" initialiser.
static UPLOAD_CBV: AtomicUsize = AtomicUsize::new(0);
static PACK_PARAMS: AtomicUsize = AtomicUsize::new(0);
static VIGNETTE_OFF_INIT: AtomicUsize = AtomicUsize::new(0);
static DOF_UPDATE: AtomicUsize = AtomicUsize::new(0);
static DOF_RANGE: AtomicUsize = AtomicUsize::new(0);
static DOF_FOCUS: AtomicUsize = AtomicUsize::new(0);
static DOF_BOKEH_GATE: AtomicUsize = AtomicUsize::new(0);
static DOF_FOCUS_GATE: AtomicUsize = AtomicUsize::new(0);

/// `Vignette::UploadCbv(slot_info, out_cbv, in)`: off, the "off" constants go
/// to `out_cbv` (rdx) and it returns.
#[unsafe(naked)]
extern "C" fn upload_cbv_hook() {
    core::arch::naked_asm!(
        "lock inc qword ptr [rip + {calls} + 0]",
        "cmp byte ptr [rip + {on}], 0",
        "jne 2f",
        "lock inc qword ptr [rip + {offs} + 0]",
        "lea r10, [rip + {off}]",
        "mov rax, [r10]",
        "mov [rdx], rax",
        "mov rax, [r10 + 8]",
        "mov [rdx + 8], rax",
        "mov rax, [r10 + 16]",
        "mov [rdx + 16], rax",
        "mov rax, [r10 + 24]",
        "mov [rdx + 24], rax",
        "mov rax, [r10 + 32]",
        "mov [rdx + 32], rax",
        "mov rax, [r10 + 40]",
        "mov [rdx + 40], rax",
        "mov rax, [r10 + 48]",
        "mov [rdx + 48], rax",
        "mov rax, [r10 + 56]",
        "mov [rdx + 56], rax",
        "ret",
        "2:",
        "jmp qword ptr [rip + {original}]",
        on = sym VIGNETTE,
        off = sym OFF_VIGNETTE_CBV,
        original = sym UPLOAD_CBV,
        calls = sym CALLS,
        offs = sym OFFS,
    )
}

/// `Vignette::PackParams(out, in)`: off, the title's own "off" initialiser
/// runs on `out` (rcx) in its place.
#[unsafe(naked)]
extern "C" fn pack_params_hook() {
    core::arch::naked_asm!(
        "lock inc qword ptr [rip + {calls} + 8]",
        "cmp byte ptr [rip + {on}], 0",
        "jne 2f",
        "lock inc qword ptr [rip + {offs} + 8]",
        "jmp qword ptr [rip + {off_init}]",
        "2:",
        "jmp qword ptr [rip + {original}]",
        on = sym VIGNETTE,
        off_init = sym VIGNETTE_OFF_INIT,
        original = sym PACK_PARAMS,
        calls = sym CALLS,
        offs = sym OFFS,
    )
}

/// `DoF::Update(dof, ctx)`: off, the active mode and the prepared flag of
/// `dof` (rcx) are cleared; on, the active mode is the configured one again.
#[unsafe(naked)]
extern "C" fn dof_update_hook() {
    core::arch::naked_asm!(
        "lock inc qword ptr [rip + {calls} + 16]",
        "cmp byte ptr [rip + {on}], 0",
        "jne 2f",
        "lock inc qword ptr [rip + {offs} + 16]",
        "mov byte ptr [rcx + 0x278], 0",
        "mov dword ptr [rcx + 0x1b8], 0",
        "jmp 3f",
        "2:",
        "mov r10d, dword ptr [rcx + 0xa4]",
        "mov dword ptr [rcx + 0x1b8], r10d",
        "3:",
        "jmp qword ptr [rip + {original}]",
        on = sym DOF,
        original = sym DOF_UPDATE,
        calls = sym CALLS,
        offs = sym OFFS,
    )
}

/// `DoF::ComputeFocusRange(in, ctx, near, far, active)`: off, `*near`
/// (r8), `*far` (r9) and `*active` (the fifth argument, on the stack) are
/// zeroed and it returns.
#[unsafe(naked)]
extern "C" fn dof_range_hook() {
    core::arch::naked_asm!(
        "lock inc qword ptr [rip + {calls} + 24]",
        "cmp byte ptr [rip + {on}], 0",
        "jne 2f",
        "lock inc qword ptr [rip + {offs} + 24]",
        "test r8, r8",
        "jz 3f",
        "mov dword ptr [r8], 0",
        "3:",
        "test r9, r9",
        "jz 4f",
        "mov dword ptr [r9], 0",
        "4:",
        "mov rax, qword ptr [rsp + 0x28]",
        "test rax, rax",
        "jz 5f",
        "mov byte ptr [rax], 0",
        "5:",
        "xor eax, eax",
        "ret",
        "2:",
        "jmp qword ptr [rip + {original}]",
        on = sym DOF,
        original = sym DOF_RANGE,
        calls = sym CALLS,
        offs = sym OFFS,
    )
}

/// `DoF::PushFocusPlanes(in, ...)`: off, `in` (rcx) is NULL, so the title
/// resets and returns on its own.
#[unsafe(naked)]
extern "C" fn dof_focus_hook() {
    core::arch::naked_asm!(
        "lock inc qword ptr [rip + {calls} + 32]",
        "cmp byte ptr [rip + {on}], 0",
        "jne 2f",
        "lock inc qword ptr [rip + {offs} + 32]",
        "xor ecx, ecx",
        "2:",
        "jmp qword ptr [rip + {original}]",
        on = sym DOF,
        original = sym DOF_FOCUS,
        calls = sym CALLS,
        offs = sym OFFS,
    )
}

/// `DoF::IsBokehEnabled()`: off, 0.
#[unsafe(naked)]
extern "C" fn dof_bokeh_gate_hook() {
    core::arch::naked_asm!(
        "lock inc qword ptr [rip + {calls} + 40]",
        "cmp byte ptr [rip + {on}], 0",
        "jne 2f",
        "lock inc qword ptr [rip + {offs} + 40]",
        "xor eax, eax",
        "ret",
        "2:",
        "jmp qword ptr [rip + {original}]",
        on = sym DOF,
        original = sym DOF_BOKEH_GATE,
        calls = sym CALLS,
        offs = sym OFFS,
    )
}

/// `DoF::IsFocusPlanesEnabled()`: off, 0.
#[unsafe(naked)]
extern "C" fn dof_focus_gate_hook() {
    core::arch::naked_asm!(
        "lock inc qword ptr [rip + {calls} + 48]",
        "cmp byte ptr [rip + {on}], 0",
        "jne 2f",
        "lock inc qword ptr [rip + {offs} + 48]",
        "xor eax, eax",
        "ret",
        "2:",
        "jmp qword ptr [rip + {original}]",
        on = sym DOF,
        original = sym DOF_FOCUS_GATE,
        calls = sym CALLS,
        offs = sym OFFS,
    )
}

/// Detours the vignette and depth-of-field sites of build 1.0.2.1 in the image
/// at `base`. Each site's bytes are checked first; another build is left as it
/// was and the switches do nothing.
///
/// # Safety
/// The title image is mapped at `base` and no title thread runs yet.
pub unsafe fn install(base: usize) {
    if std::env::var("LARP_POSTFX_HOOKS").as_deref() == Ok("0") {
        tracing::info!("postfx: vignette and depth-of-field switches not placed (LARP_POSTFX_HOOKS=0)");
        return;
    }
    VIGNETTE_OFF_INIT.store(base + VIGNETTE_OFF_INIT_AT, Ordering::Release);
    let place = |what: &str, at: usize, entry: &[u8], rip_relative: &[usize], hook: usize, original: &AtomicUsize| -> bool {
        // SAFETY: the caller's promise; `detour` compares `entry` with the image first.
        match unsafe { larp_loader::detour(base + at, entry, rip_relative, hook, original) } {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!("postfx: {what} at title+{at:#x} not placed: {e}");
                false
            }
        }
    };
    let vignette = [
        place("Vignette::UploadCbv", UPLOAD_CBV_AT, &UPLOAD_CBV_ENTRY, &[], upload_cbv_hook as *const () as usize, &UPLOAD_CBV),
        place("Vignette::PackParams", PACK_PARAMS_AT, &PACK_PARAMS_ENTRY, &[], pack_params_hook as *const () as usize, &PACK_PARAMS),
    ];
    let dof = [
        place("DoF::Update", DOF_UPDATE_AT, &DOF_UPDATE_ENTRY, &[], dof_update_hook as *const () as usize, &DOF_UPDATE),
        place("DoF::ComputeFocusRange", DOF_RANGE_AT, &DOF_RANGE_ENTRY, &[], dof_range_hook as *const () as usize, &DOF_RANGE),
        place("DoF::PushFocusPlanes", DOF_FOCUS_AT, &DOF_FOCUS_ENTRY, &[], dof_focus_hook as *const () as usize, &DOF_FOCUS),
        place("DoF::IsBokehEnabled", DOF_BOKEH_GATE_AT, &DOF_BOKEH_GATE_ENTRY, &[3], dof_bokeh_gate_hook as *const () as usize, &DOF_BOKEH_GATE),
        place(
            "DoF::IsFocusPlanesEnabled",
            DOF_FOCUS_GATE_AT,
            &DOF_FOCUS_GATE_ENTRY,
            &[3],
            dof_focus_gate_hook as *const () as usize,
            &DOF_FOCUS_GATE,
        ),
    ];
    tracing::info!(
        vignette = format_args!("{}/2", vignette.iter().filter(|&&b| b).count()),
        depth_of_field = format_args!("{}/5", dof.iter().filter(|&&b| b).count()),
        vignette_on = VIGNETTE.load(Ordering::Relaxed),
        dof_on = DOF.load(Ordering::Relaxed),
        "postfx: vignette and depth-of-field switches (by ReTerryDavis, ReVIctory)"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn off_constants_are_64_aligned_bytes() {
        assert_eq!(std::mem::size_of::<OffVignetteCbv>(), 64);
        assert_eq!((&OFF_VIGNETTE_CBV as *const OffVignetteCbv as usize) % 16, 0);
    }

    #[test]
    fn gate_loads_aim_at_the_same_singleton() {
        let aim = |at: usize, entry: &[u8]| (at + 7) as i64 + i64::from(i32::from_le_bytes(entry[3..7].try_into().unwrap()));
        assert_eq!(aim(DOF_BOKEH_GATE_AT, &DOF_BOKEH_GATE_ENTRY), 0x7b9_43c8);
        assert_eq!(aim(DOF_FOCUS_GATE_AT, &DOF_FOCUS_GATE_ENTRY), 0x7b9_43c8);
    }
}
