//! True HDR tonemapping & LUT replacement for the title (`LARP_RENODX`):
//!
//! Uses MIT-licensed tonemapping, grading, and perceptual color math from
//! `clshortfuse/renodx` (`reno_drt.hlsl`, `daniele.hlsl`, `DICE.hlsl`,
//! `hermite_spline.hlsl`, `colorgrade.hlsl` v4, and `color/oklab.hlsl`):
//!
//! 1. Intercepts `postfx_aces:CS_BakeACESWithGamutCompressTonemapOnlyLUT_QuasiLogShaper`
//!    (`#9cf35ba02ea589f6`), backs up the title's original 3D LUT so `OFF` restores it
//!    bit-for-bit, and bakes Daniele (RenoDRT) / DICE / Hermite into the 3D LUT in
//!    linear Rec.709 -> AP1 nits matching the title's Quasi-Log shaper.
//! 2. Intercepts `PS_BlitHDRACES` (`#76cf21306691cd0c`) once the world 3D LUT is active
//!    in HDR mode and renders a clean AP1 (D60) -> BT.2020 (D65) -> ST.2084 PQ (or scRGB)
//!    output pass with 10-bit triangular IGN dithering.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::Interface;

use crate::barriers::{
    ACCESS_COPY_DEST, ACCESS_COPY_SOURCE, ACCESS_UNORDERED_ACCESS, LAYOUT_SHADER_RESOURCE,
    LAYOUT_UNORDERED_ACCESS, around, record_textures, uav_texture_barrier,
};
use crate::host::{HostList, host, transition};
use crate::object::This;

/// Shaders intercepted or probed by the RenoDX HDR pipeline.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Role {
    BakeAcesLut,
    BakeHdrCustomLut,
    BlitHdrAces,
}

/// Tags known HDR shaders of the title by the debug container name.
pub(crate) fn role(stage: &str, container: &[u8]) -> Option<Role> {
    let has = |needle: &[u8]| container.windows(needle.len()).any(|w| w == needle);
    match stage {
        "compute" if has(b"CS_BakeACESWithGamutCompressTonemapOnlyLUT_QuasiLogShaper") => {
            Some(Role::BakeAcesLut)
        }
        "compute" if has(b"CS_BakeHDRColorLUT_Custom") => Some(Role::BakeHdrCustomLut),
        "pixel" if has(b"PS_BlitHDRACES") => Some(Role::BlitHdrAces),
        _ => None,
    }
}

/// Active HDR tonemapper mode.
#[repr(u32)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Mode {
    Off = 0,
    RenoDrt = 1,
    Dice = 2,
    Hermite = 3,
}

impl Mode {
    fn from_str(v: &str) -> Self {
        match v.trim().to_ascii_lowercase().as_str() {
            "renodrt" | "1" | "on" => Self::RenoDrt,
            "dice" | "2" => Self::Dice,
            "hermite" | "3" => Self::Hermite,
            _ => Self::Off,
        }
    }

    fn from_u32(v: u32) -> Self {
        match v {
            1 => Self::RenoDrt,
            2 => Self::Dice,
            3 => Self::Hermite,
            _ => Self::Off,
        }
    }
}

struct LiveConfig {
    mode: AtomicU32,
    peak: AtomicU32,
    paper_white: AtomicU32,
    exposure: AtomicU32,
    contrast: AtomicU32,
    shadows: AtomicU32,
    highlights: AtomicU32,
    saturation: AtomicU32,
    blowout: AtomicU32,
    flare: AtomicU32,
    /// 0..1: how much of the hue and colourfulness of the title's own ACES LUT the RenoDX
    /// LUT takes (the luminance stays RenoDX's).
    vanilla_color: AtomicU32,
    /// The interface's brightness against the scene (technique by moistman7, fefw-recomp
    /// `ui_nits`): the blit multiplies the whole picture by it and the LUT divides the scene
    /// by it, so only what the title draws after the LUT (HUD, menus, map) changes.
    ui_scale: AtomicU32,
}

static CONFIG: OnceLock<LiveConfig> = OnceLock::new();
static CONFIG_GEN: AtomicU64 = AtomicU64::new(1);
static PAPER_WHITE_EXPLICIT: AtomicBool = AtomicBool::new(false);
static NEEDS_RESTORE: AtomicBool = AtomicBool::new(false);

fn parse_f32(value: Option<&str>, default: f32, min: f32, max: f32) -> f32 {
    value
        .and_then(|s| s.trim().parse::<f32>().ok())
        .filter(|v| v.is_finite())
        .unwrap_or(default)
        .clamp(min, max)
}

fn parse_peak(value: Option<&str>) -> f32 {
    match value.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        None | Some("" | "auto" | "0") => 0.0,
        Some(other) => other
            .parse::<f32>()
            .ok()
            .filter(|v| v.is_finite() && *v > 0.0)
            .map_or(0.0, |v| v.clamp(200.0, 10_000.0)),
    }
}

fn env_any(larp_name: &str, darner_name: &str) -> Option<String> {
    std::env::var(larp_name)
        .ok()
        .or_else(|| std::env::var(darner_name).ok())
}

fn env_paper_white() -> Option<f32> {
    env_any("LARP_RENODX_PAPER_WHITE", "DARNER_RENODX_PAPER_WHITE")
        .and_then(|s| s.trim().parse::<f32>().ok())
        .filter(|v| v.is_finite())
        .map(|v| v.clamp(80.0, 500.0))
}

fn config() -> &'static LiveConfig {
    CONFIG.get_or_init(|| {
        let mode = env_any("LARP_RENODX", "DARNER_RENODX").map_or(Mode::Off, |v| Mode::from_str(&v));
        let env_pw = env_paper_white();
        if env_pw.is_some() {
            PAPER_WHITE_EXPLICIT.store(true, Ordering::Relaxed);
        }
        let pw = env_pw.unwrap_or(203.0);
        if mode != Mode::Off || env_pw.is_some() {
            crate::hdr::set_paper_white(pw);
        }
        LiveConfig {
            mode: AtomicU32::new(mode as u32),
            peak: AtomicU32::new(
                parse_peak(env_any("LARP_RENODX_PEAK", "DARNER_RENODX_PEAK").as_deref()).to_bits(),
            ),
            paper_white: AtomicU32::new(pw.to_bits()),
            exposure: AtomicU32::new(
                parse_f32(
                    env_any("LARP_RENODX_EXPOSURE", "DARNER_RENODX_EXPOSURE").as_deref(),
                    0.0,
                    -2.0,
                    2.0,
                )
                .to_bits(),
            ),
            contrast: AtomicU32::new(
                parse_f32(
                    env_any("LARP_RENODX_CONTRAST", "DARNER_RENODX_CONTRAST").as_deref(),
                    1.0,
                    0.7,
                    1.4,
                )
                .to_bits(),
            ),
            shadows: AtomicU32::new(
                parse_f32(
                    env_any("LARP_RENODX_SHADOWS", "DARNER_RENODX_SHADOWS").as_deref(),
                    1.0,
                    0.7,
                    1.4,
                )
                .to_bits(),
            ),
            highlights: AtomicU32::new(
                parse_f32(
                    env_any("LARP_RENODX_HIGHLIGHTS", "DARNER_RENODX_HIGHLIGHTS").as_deref(),
                    1.0,
                    0.7,
                    1.4,
                )
                .to_bits(),
            ),
            saturation: AtomicU32::new(
                parse_f32(
                    env_any("LARP_RENODX_SATURATION", "DARNER_RENODX_SATURATION").as_deref(),
                    1.0,
                    0.5,
                    1.5,
                )
                .to_bits(),
            ),
            blowout: AtomicU32::new(
                parse_f32(
                    env_any("LARP_RENODX_BLOWOUT", "DARNER_RENODX_BLOWOUT").as_deref(),
                    0.0,
                    0.0,
                    1.0,
                )
                .to_bits(),
            ),
            flare: AtomicU32::new(
                parse_f32(
                    env_any("LARP_RENODX_FLARE", "DARNER_RENODX_FLARE").as_deref(),
                    0.0,
                    0.0,
                    0.25,
                )
                .to_bits(),
            ),
            vanilla_color: AtomicU32::new(
                parse_f32(std::env::var("LARP_RENODX_VANILLA_COLOR").ok().as_deref(), 1.0, 0.0, 1.0).to_bits(),
            ),
            ui_scale: AtomicU32::new(
                parse_f32(std::env::var("LARP_RENODX_UI_SCALE").ok().as_deref(), 1.0, 0.1, 2.0).to_bits(),
            ),
        }
    })
}

pub(crate) fn mode() -> Mode {
    Mode::from_u32(config().mode.load(Ordering::Relaxed))
}

pub(crate) fn is_active() -> bool {
    mode() != Mode::Off
}

pub(crate) fn needs_blit_hook() -> bool {
    mode() != Mode::Off || NEEDS_RESTORE.load(Ordering::Relaxed)
}

fn peak_nits() -> f32 {
    let raw = f32::from_bits(config().peak.load(Ordering::Relaxed));
    if raw > 0.0 { raw } else { crate::hdr::max_nits() }
}

fn bump(cell: &AtomicU32, val: f32) {
    cell.store(val.to_bits(), Ordering::Relaxed);
    CONFIG_GEN.fetch_add(1, Ordering::Relaxed);
}

pub fn ask_mode(mode_val: Option<u32>) {
    let c = config();
    let prev = Mode::from_u32(c.mode.load(Ordering::Relaxed));
    let next = Mode::from_u32(mode_val.unwrap_or(0));
    c.mode.store(next as u32, Ordering::Relaxed);
    if prev != Mode::Off && next == Mode::Off && LUT.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
        NEEDS_RESTORE.store(true, Ordering::Relaxed);
    } else if next != Mode::Off {
        NEEDS_RESTORE.store(false, Ordering::Relaxed);
    }
    if next != Mode::Off || PAPER_WHITE_EXPLICIT.load(Ordering::Relaxed) {
        crate::hdr::set_paper_white(f32::from_bits(c.paper_white.load(Ordering::Relaxed)));
    } else {
        crate::hdr::reset_paper_white();
    }
    CONFIG_GEN.fetch_add(1, Ordering::Relaxed);
}

pub fn ask_peak(nits: f64) {
    let val = if nits.is_finite() && nits > 0.0 {
        (nits as f32).clamp(200.0, 10_000.0)
    } else {
        0.0
    };
    bump(&config().peak, val);
}

pub fn ask_paper_white(nits: Option<f64>) {
    let c = config();
    match nits {
        Some(v) if v.is_finite() => {
            let val = (v as f32).clamp(80.0, 500.0);
            PAPER_WHITE_EXPLICIT.store(true, Ordering::Relaxed);
            bump(&c.paper_white, val);
            crate::hdr::set_paper_white(val);
        }
        _ => {
            let env_pw = env_paper_white();
            PAPER_WHITE_EXPLICIT.store(env_pw.is_some(), Ordering::Relaxed);
            let val = env_pw.unwrap_or(203.0);
            bump(&c.paper_white, val);
            if mode() != Mode::Off || env_pw.is_some() {
                crate::hdr::set_paper_white(val);
            } else {
                crate::hdr::reset_paper_white();
            }
        }
    }
}

pub fn ask_vanilla_color(v: f64) {
    let val = if v.is_finite() { (v as f32).clamp(0.0, 1.0) } else { 1.0 };
    bump(&config().vanilla_color, val);
}

pub fn ask_ui_scale(v: f64) {
    let val = if v.is_finite() { (v as f32).clamp(0.1, 2.0) } else { 1.0 };
    bump(&config().ui_scale, val);
}

fn ui_scale() -> f32 {
    f32::from_bits(config().ui_scale.load(Ordering::Relaxed))
}

pub fn ask_exposure(ev: f64) {
    let val = if ev.is_finite() { (ev as f32).clamp(-2.0, 2.0) } else { 0.0 };
    bump(&config().exposure, val);
}

pub fn ask_contrast(v: f64) {
    let val = if v.is_finite() { (v as f32).clamp(0.7, 1.4) } else { 1.0 };
    bump(&config().contrast, val);
}

pub fn ask_shadows(v: f64) {
    let val = if v.is_finite() { (v as f32).clamp(0.7, 1.4) } else { 1.0 };
    bump(&config().shadows, val);
}

pub fn ask_highlights(v: f64) {
    let val = if v.is_finite() { (v as f32).clamp(0.7, 1.4) } else { 1.0 };
    bump(&config().highlights, val);
}

pub fn ask_saturation(v: f64) {
    let val = if v.is_finite() { (v as f32).clamp(0.5, 1.5) } else { 1.0 };
    bump(&config().saturation, val);
}

pub fn ask_blowout(v: f64) {
    let val = if v.is_finite() { (v as f32).clamp(0.0, 1.0) } else { 0.25 };
    bump(&config().blowout, val);
}

pub fn ask_flare(v: f64) {
    let val = if v.is_finite() { (v as f32).clamp(0.0, 0.25) } else { 0.0 };
    bump(&config().flare, val);
}

pub fn status() -> String {
    let name = match mode() {
        Mode::Off => return "Off (stock ACES LUT).".to_owned(),
        Mode::RenoDrt => "RenoDRT",
        Mode::Dice => "DICE",
        Mode::Hermite => "Hermite",
    };
    let hdr = if crate::hdr::hdr_active() { "HDR10 active" } else { "waiting for HDR10" };
    let lut = if LUT.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
        "LUT hooked"
    } else {
        "waiting for world LUT"
    };
    format!("{name}, peak {:.0} nits, {hdr}, {lut}.", peak_nits())
}

const LUT_NORM_CAP_NITS: f32 = 4000.0;

fn is_unorm_format(fmt: DXGI_FORMAT) -> bool {
    matches!(
        fmt,
        DXGI_FORMAT_R8G8B8A8_UNORM
            | DXGI_FORMAT_R8G8B8A8_UNORM_SRGB
            | DXGI_FORMAT_B8G8R8A8_UNORM
            | DXGI_FORMAT_R10G10B10A2_UNORM
            | DXGI_FORMAT_R16G16B16A16_UNORM
    )
}

const BAKE_HLSL: &str = r#"
#define RS "RootConstants(num32BitConstants=16, b0), DescriptorTable(UAV(u0), SRV(t0))"
cbuffer Params : register(b0) {
    uint width; uint height; uint depth; uint mode;
    float peak_nits; float paper_white; float exposure_ev; float contrast;
    float shadows; float highlights; float saturation; float blowout;
    float flare; float lut_scale; float vanilla_color; float ui_scale;
};
RWTexture3D<float4> lut_out : register(u0);
// The title's own ACES LUT (its backup), same size, format and coordinates as lut_out.
Texture3D<float4> lut_vanilla : register(t0);

static const float3 LUMA_709 = float3(0.2126, 0.7152, 0.0722);
static const float3x3 BT709_TO_AP1 = {
    0.6130974, 0.3395231, 0.0473795,
    0.0701937, 0.9163539, 0.0134524,
    0.0206156, 0.1095698, 0.8698146,
};
static const float3x3 AP1_TO_BT709 = {
     1.7050510, -0.6217920, -0.0832590,
    -0.1302564,  1.1408047, -0.0105483,
    -0.0240034, -0.1289690,  1.1529724,
};
static const float3x3 BT709_2_OKLABLMS = {
    0.4122214708, 0.5363325363, 0.0514459929,
    0.2119034982, 0.6806995451, 0.1073969566,
    0.0883024619, 0.2817188376, 0.6299787005,
};
static const float3x3 OKLABLMS_2_OKLAB = {
    0.2104542553,  0.7936177850, -0.0040720468,
    1.9779984951, -2.4285922050,  0.4505937099,
    0.0259040371,  0.7827717662, -0.8086757660,
};
static const float3x3 OKLAB_2_OKLABLMS = {
    1.0,  0.3963377774,  0.2158037573,
    1.0, -0.1055613458, -0.0638541728,
    1.0, -0.0894841775, -1.2914855480,
};
static const float3x3 OKLABLMS_2_BT709 = {
     4.0767416621, -3.3077115913,  0.2309699292,
    -1.2684380046,  2.6097574011, -0.3413193965,
    -0.0041960863, -0.7034186147,  1.7076147010,
};

float3 sgn_cbrt(float3 v) {
    float3 sgn = float3(v.x < 0.0 ? -1.0 : 1.0, v.y < 0.0 ? -1.0 : 1.0, v.z < 0.0 ? -1.0 : 1.0);
    return sgn * pow(abs(v), 1.0 / 3.0);
}

float3 bt709_to_oklab(float3 bt709) {
    float3 lms = sgn_cbrt(mul(BT709_2_OKLABLMS, bt709));
    return mul(OKLABLMS_2_OKLAB, lms);
}

float3 oklab_to_bt709(float3 oklab) {
    float3 lms = mul(OKLAB_2_OKLABLMS, oklab);
    lms = lms * lms * lms;
    return mul(OKLABLMS_2_BT709, lms);
}

// clshortfuse/renodx colorgrade.hlsl v4 quintic-log2 Highlights & Shadows
float grade_highlights(float x, float h, float mid_gray) {
    if (x <= 0.0 || h == 1.0) return max(x, 0.0);
    float t = (x > mid_gray) ? saturate(log2(x / mid_gray) / log2(1.0 / mid_gray)) : 0.0;
    t = t * t * t * (t * (t * 6.0 - 15.0) + 10.0);
    if (h > 1.0) {
        return lerp(x, mid_gray * pow(x / mid_gray, h), t);
    }
    float b = mid_gray * pow(x / mid_gray, 2.0 - h);
    float den = lerp(x, b, t);
    return (den > 1e-6) ? (x * x) / den : x;
}

float grade_shadows(float x, float s, float mid_gray) {
    if (x <= 0.0 || s == 1.0) return max(x, 0.0);
    float ratio = max(x / mid_gray, 1e-6);
    float base_term = x * mid_gray;
    float base_scale = base_term / ratio;
    float shadow_floor = mid_gray / 16.0;
    float t = (x > shadow_floor) ? saturate(log2(x / mid_gray) / log2(shadow_floor / mid_gray)) : 1.0;
    t = t * t * t * (t * (t * 6.0 - 15.0) + 10.0);
    if (s > 1.0) {
        float raised = x * (1.0 + base_term / max(pow(ratio, s), 1e-6));
        float reference = x * (1.0 + base_scale);
        return x + (raised - reference) * t;
    }
    float lowered = x * (1.0 - base_term / max(pow(ratio, 2.0 - s), 1e-6));
    float reference = x * (1.0 - base_scale);
    return max(0.0, x + (lowered - reference) * t);
}

// clshortfuse/renodx daniele.hlsl (Daniele curve, output normalized to paper_white)
float tm_daniele(float x, float n, float g, float c, float c_d, float t_1) {
    if (x <= 0.0) return 0.0;
    float n_r = 100.0;
    float r_hit_min = 128.0;
    float r_hit_max = 256.0;
    float m_0 = max(n / n_r, 1.05);
    float m_1 = 0.5 * (m_0 + sqrt(m_0 * (m_0 + 4.0 * t_1)));
    float r_hit = r_hit_min + ((r_hit_max - r_hit_min) * (log(m_0) / log(10000.0 / 100.0)));
    float u = pow((r_hit / m_1) / ((r_hit / m_1) + 1.0), g);
    float m = m_1 / max(u, 1e-6);
    float c_t = c_d / n_r;
    float g_ip = 0.5 * (c_t + sqrt(c_t * (c_t + 4.0 * t_1)));
    float p1 = clamp(pow(max(g_ip / m, 1e-7), 1.0 / g), 1e-6, 0.9999);
    float g_ipp2 = -m_1 * p1 / (p1 - 1.0);
    float w_2 = c / max(g_ipp2, 1e-6);
    float s_2 = w_2 * m_1;
    float u_2 = pow((r_hit / m_1) / ((r_hit / m_1) + w_2), g);
    float m_2 = m_1 / max(u_2, 1e-6);
    float ts = pow(x / (x + s_2), g) * m_2;
    return clamp((ts * ts) / max(ts + t_1, 1e-6), 0.0, m_0);
}

// Filmic toe + ACES-matched midgray anchor (0.18 -> 0.10) for DICE & Hermite modes
float filmic_pre(float x, float g, float t_1) {
    if (x <= 0.0) return 0.0;
    float c_t = 0.10;
    float g_ip = 0.5 * (c_t + sqrt(c_t * (c_t + 4.0 * t_1)));
    float ts = g_ip * pow(x / 0.18, g);
    return (ts * ts) / max(ts + t_1, 1e-6);
}

// clshortfuse/renodx DICE.hlsl LuminanceCompress
float tm_dice(float y, float peak) {
    float p = max(peak, 1.05);
    float s = 0.25 * p;
    if (y <= s) return max(y, 0.0);
    float span = max(p - s, 1e-4);
    return s + span * (1.0 - exp(-(y - s) / span));
}

// clshortfuse/renodx hermite_spline.hlsl HermiteSplineRolloff (knee_start = 0.25 * peak)
float tm_hermite(float y, float peak) {
    float p = max(peak, 1.05);
    float l_w = p * 2.5;
    float max_lum = 0.4;
    float knee_start = 0.1;
    float e_1 = clamp(y / l_w, 0.0, 1.0);
    if (e_1 <= knee_start) return max(y, 0.0);
    float t_b = saturate((e_1 - knee_start) / (1.0 - knee_start));
    float t_b2 = t_b * t_b;
    float t_b3 = t_b2 * t_b;
    float p_e1 = (2.0 * t_b3 - 3.0 * t_b2 + 1.0) * knee_start
               + (t_b3 - 2.0 * t_b2 + t_b) * (1.0 - knee_start)
               + (-2.0 * t_b3 + 3.0 * t_b2) * max_lum;
    return min(l_w * p_e1, p);
}

[RootSignature(RS)]
[numthreads(8, 8, 4)]
void main(uint3 tid : SV_DispatchThreadID) {
    if (tid.x >= width || tid.y >= height || tid.z >= depth) return;
    float3 denom = float3(max(width, 2u) - 1u, max(height, 2u) - 1u, max(depth, 2u) - 1u);
    float3 u = float3(tid) / denom;
    float3 c = max(0.0, 0.18 * exp2(14.0 * (u - 0.4183773)) - 0.00310498);

    float y_original = dot(c, LUMA_709);
    float y = y_original * exp2(exposure_ev);
    y = grade_highlights(y, highlights, 0.18);
    y = grade_shadows(y, shadows, 0.18);

    float peak_ratio = max(peak_nits / max(paper_white, 1.0), 1.05);
    float g = clamp(1.15 * contrast, 0.5, 2.2);
    float t_1 = max(0.015 + flare * 0.25, 1e-4);

    float y_new = y;
    if (mode == 1u) {
        y_new = tm_daniele(y, peak_ratio * 100.0, g, 0.18, 10.0, t_1);
    } else if (mode == 2u) {
        y_new = tm_dice(filmic_pre(y, g, t_1), peak_ratio);
    } else if (mode == 3u) {
        y_new = tm_hermite(filmic_pre(y, g, t_1), peak_ratio);
    }

    float3 mapped = (y_original > 1e-6) ? c * (y_new / y_original) : 0.0;

    // clshortfuse/renodx reno_drt.hlsl OkLab hue preservation + highlight blowout + saturation
    float3 perceptual_new = bt709_to_oklab(mapped);
    float3 perceptual_old = bt709_to_oklab(c);
    float chroma_pre = length(perceptual_new.yz);
    perceptual_new.yz = lerp(perceptual_new.yz, perceptual_old.yz, 0.85);
    float chroma_post = length(perceptual_new.yz);
    if (chroma_post > 1e-6) {
        perceptual_new.yz *= chroma_pre / chroma_post;
    }
    // Vanilla colour: the hue and the colourfulness (OkLab chroma over lightness, which does
    // not depend on the brightness scale) of the title's own ACES result at this very LUT
    // texel, at RenoDX's lightness. ACES works per channel in AP1, which a luminance curve
    // does not reproduce; this keeps the title's colour and RenoDX's luminance.
    if (vanilla_color > 0.0) {
        float3 vanilla_ap1 = lut_vanilla.Load(int4(tid, 0)).rgb / max(lut_scale, 1e-9);
        float3 vanilla_lab = bt709_to_oklab(mul(AP1_TO_BT709, vanilla_ap1));
        if (vanilla_lab.x > 1e-6) {
            float2 vanilla_ab = vanilla_lab.yz * (perceptual_new.x / vanilla_lab.x);
            perceptual_new.yz = lerp(perceptual_new.yz, vanilla_ab, vanilla_color);
        }
    }
    if (blowout > 0.0) {
        float percent_max = saturate(y_original / 100.0);
        float blowout_change = pow(max(1.0 - percent_max, 0.0), 100.0 * blowout);
        float roll_w = saturate((y_new - 0.65 * peak_ratio) / max(0.35 * peak_ratio, 1e-4));
        perceptual_new.yz *= min(blowout_change, lerp(1.0, 1.0 - 0.5 * blowout, roll_w));
    }
    perceptual_new.yz *= saturation;
    float3 graded709 = oklab_to_bt709(perceptual_new);

    float3 ap1 = max(0.0, mul(BT709_TO_AP1, graded709));
    float max_c = max(ap1.r, max(ap1.g, ap1.b));
    if (max_c > peak_ratio) {
        ap1 *= peak_ratio / max_c;
    }
    lut_out[tid] = float4(ap1 * paper_white * lut_scale / max(ui_scale, 0.1), 1.0);
}
"#;

const BLIT_HLSL: &str = r#"
#define RS "RootConstants(num32BitConstants=8, b0, visibility=SHADER_VISIBILITY_PIXEL), DescriptorTable(SRV(t0), visibility=SHADER_VISIBILITY_PIXEL), StaticSampler(s0, filter=FILTER_MIN_MAG_MIP_LINEAR, addressU=TEXTURE_ADDRESS_CLAMP, addressV=TEXTURE_ADDRESS_CLAMP)"
Texture2D<float4> scene : register(t0);
SamplerState smooth_ : register(s0);
cbuffer BlitParams : register(b0) {
    float peak_nits; uint frame_idx; uint is_scrgb; float blit_scale;
    float4 pad1;
};

struct V { float4 at : SV_Position; float2 uv : TEXCOORD0; };

[RootSignature(RS)]
V vs(uint id : SV_VertexID) {
    V v;
    v.uv = float2((id << 1) & 2, id & 2);
    v.at = float4(v.uv * float2(2, -2) + float2(-1, 1), 0, 1);
    return v;
}

static const float3x3 AP1_TO_BT2020_D65 = {
     1.0258247, -0.0200532, -0.0057716,
    -0.0022344,  1.0045865, -0.0023521,
    -0.0050134, -0.0252901,  1.0303034,
};

static const float3x3 BT2020_TO_BT709 = {
     1.6604910, -0.5876411, -0.0728499,
    -0.1245505,  1.1328999, -0.0083494,
    -0.0181508, -0.1005789,  1.1187297,
};

static const float PQ_M1 = 0.1593017578125, PQ_M2 = 78.84375;
static const float PQ_C1 = 0.8359375, PQ_C2 = 18.8515625, PQ_C3 = 18.6875;

float3 linear_to_pq(float3 l) {
    float3 p = pow(saturate(l), PQ_M1);
    return pow((PQ_C1 + PQ_C2 * p) / (1.0 + PQ_C3 * p), PQ_M2);
}

float ign(float2 pos, uint frame) {
    float2 p = pos + float2((frame & 31u) * 5.588238, (frame & 63u) * 2.13191);
    float3 magic = float3(0.06711056, 0.00583715, 52.9829189);
    return frac(magic.z * frac(dot(p, magic.xy)));
}

float sanitize1(float x) {
    return (asuint(x) & 0x7FFFFFFFu) >= 0x7F800000u ? 0.0 : max(x, 0.0);
}

[RootSignature(RS)]
float4 ps(V v) : SV_Target {
    float3 raw = scene.SampleLevel(smooth_, v.uv, 0).rgb;
    float3 ap1 = float3(sanitize1(raw.r), sanitize1(raw.g), sanitize1(raw.b)) * blit_scale;
    float3 rgb2020 = max(0.0, mul(AP1_TO_BT2020_D65, ap1));
    float peak_c = max(rgb2020.r, max(rgb2020.g, rgb2020.b));
    if (peak_c > peak_nits) {
        rgb2020 *= peak_nits / peak_c;
    }
    if (is_scrgb != 0u) {
        return float4(mul(BT2020_TO_BT709, rgb2020) / 80.0, 1.0);
    }
    float3 pq = linear_to_pq(rgb2020 / 10000.0);
    float n1 = ign(v.at.xy, frame_idx);
    float n2 = ign(v.at.xy + float2(17.0, 31.0), frame_idx + 1u);
    float tri = (n1 - n2) * (0.5 / 1023.0);
    return float4(saturate(pq + tri), 1.0);
}
"#;

const SRV_SLOTS: u32 = 64;

struct LutState {
    title_res: This,
    host_res: ID3D12Resource,
    desc: D3D12_RESOURCE_DESC,
    orig_backup: ID3D12Resource,
    uav_heap: ID3D12DescriptorHeap,
    baked_gen: u64,
    lut_scale: f32,
    blit_scale: f32,
}

// SAFETY: D3D12 COM pointers are free-threaded.
unsafe impl Send for LutState {}

struct BlitPass {
    format: DXGI_FORMAT,
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
}

struct BakePass {
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
}

struct SrvRing {
    heap: ID3D12DescriptorHeap,
    cpu: usize,
    gpu: u64,
    step: u32,
    next: AtomicU32,
}

// SAFETY: D3D12 descriptor heaps are free-threaded.
unsafe impl Send for SrvRing {}

struct GpuPasses {
    bake: Option<BakePass>,
    blit: Vec<BlitPass>,
    srv_ring: Option<SrvRing>,
    failed: bool,
}

// SAFETY: D3D12 COM pointers are free-threaded.
unsafe impl Send for GpuPasses {}

static LUT: Mutex<Option<LutState>> = Mutex::new(None);
static PASSES: Mutex<GpuPasses> = Mutex::new(GpuPasses {
    bake: None,
    blit: Vec::new(),
    srv_ring: None,
    failed: false,
});
static FRAME_COUNTER: AtomicU32 = AtomicU32::new(0);

fn compile_bake(device: &ID3D12Device) -> Option<BakePass> {
    let code = crate::host::compile(BAKE_HLSL, windows::core::s!("main"), windows::core::s!("cs_5_1")).ok()?;
    // SAFETY: valid compiled DXBC blob containing the root signature.
    unsafe {
        let root: ID3D12RootSignature = device.CreateRootSignature(0, &code).ok()?;
        let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::transmute_copy(&root),
            CS: D3D12_SHADER_BYTECODE {
                pShaderBytecode: code.as_ptr().cast(),
                BytecodeLength: code.len(),
            },
            ..Default::default()
        };
        let pso = device.CreateComputePipelineState(&desc).ok()?;
        Some(BakePass { root, pso })
    }
}

fn compile_blit(device: &ID3D12Device, format: DXGI_FORMAT) -> Option<BlitPass> {
    let vs = crate::host::compile(BLIT_HLSL, windows::core::s!("vs"), windows::core::s!("vs_5_1")).ok()?;
    let ps = crate::host::compile(BLIT_HLSL, windows::core::s!("ps"), windows::core::s!("ps_5_1")).ok()?;
    // SAFETY: valid compiled shaders and live device.
    unsafe {
        let root: ID3D12RootSignature = device.CreateRootSignature(0, &vs).ok()?;
        let mut desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::transmute_copy(&root),
            VS: D3D12_SHADER_BYTECODE { pShaderBytecode: vs.as_ptr().cast(), BytecodeLength: vs.len() },
            PS: D3D12_SHADER_BYTECODE { pShaderBytecode: ps.as_ptr().cast(), BytecodeLength: ps.len() },
            SampleMask: u32::MAX,
            RasterizerState: D3D12_RASTERIZER_DESC {
                FillMode: D3D12_FILL_MODE_SOLID,
                CullMode: D3D12_CULL_MODE_NONE,
                ..Default::default()
            },
            PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
            NumRenderTargets: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        desc.RTVFormats[0] = format;
        desc.BlendState.RenderTarget[0].RenderTargetWriteMask = D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8;
        let pso = device.CreateGraphicsPipelineState(&desc).ok()?;
        Some(BlitPass { format, root, pso })
    }
}

fn create_srv_ring(device: &ID3D12Device) -> Option<SrvRing> {
    let kind = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV;
    // SAFETY: plain shader-visible heap creation.
    unsafe {
        let heap: ID3D12DescriptorHeap = device
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: kind,
                NumDescriptors: SRV_SLOTS,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })
            .ok()?;
        let cpu = heap.GetCPUDescriptorHandleForHeapStart().ptr;
        let gpu = heap.GetGPUDescriptorHandleForHeapStart().ptr;
        let step = device.GetDescriptorHandleIncrementSize(kind);
        Some(SrvRing {
            heap,
            cpu,
            gpu,
            step,
            next: AtomicU32::new(0),
        })
    }
}

fn create_lut_backup(device: &ID3D12Device, desc: &D3D12_RESOURCE_DESC) -> Option<ID3D12Resource> {
    let mut backup_desc = *desc;
    backup_desc.Flags &= !D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS;
    backup_desc.Flags &= !D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET;
    let mut out = None;
    // SAFETY: live device and valid 3D resource desc.
    unsafe {
        device
            .CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                D3D12_HEAP_FLAG_NONE,
                &backup_desc,
                D3D12_RESOURCE_STATE_COPY_DEST,
                None,
                &mut out,
            )
            .ok()?;
    }
    out
}

/// The bake's table: slot 0 the title's LUT as a UAV (written), slot 1 its backup (the
/// title's own ACES result) as an SRV (read by "Vanilla Color").
fn create_uav_heap(
    device: &ID3D12Device,
    host_res: &ID3D12Resource,
    backup: &ID3D12Resource,
    desc: &D3D12_RESOURCE_DESC,
) -> Option<ID3D12DescriptorHeap> {
    // SAFETY: live device, 3D UAV-capable resource and its same-format 3D backup.
    unsafe {
        let heap: ID3D12DescriptorHeap = device
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: 2,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                ..Default::default()
            })
            .ok()?;
        let start = heap.GetCPUDescriptorHandleForHeapStart();
        device.CreateUnorderedAccessView(host_res, None::<&ID3D12Resource>, None, start);
        let srv = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: desc.Format,
            ViewDimension: D3D12_SRV_DIMENSION_TEXTURE3D,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture3D: D3D12_TEX3D_SRV { MostDetailedMip: 0, MipLevels: 1, ..Default::default() },
            },
        };
        let step = device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
        let second = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: start.ptr + step as usize };
        device.CreateShaderResourceView(backup, Some(&srv), second);
        Some(heap)
    }
}

fn bake_constants(desc: &D3D12_RESOURCE_DESC, lut_scale: f32) -> [u32; 16] {
    let c = config();
    let f = |cell: &AtomicU32| f32::from_bits(cell.load(Ordering::Relaxed));
    [
        desc.Width as u32,
        desc.Height,
        u32::from(desc.DepthOrArraySize),
        c.mode.load(Ordering::Relaxed),
        peak_nits().to_bits(),
        f(&c.paper_white).to_bits(),
        f(&c.exposure).to_bits(),
        f(&c.contrast).to_bits(),
        f(&c.shadows).to_bits(),
        f(&c.highlights).to_bits(),
        f(&c.saturation).to_bits(),
        f(&c.blowout).to_bits(),
        f(&c.flare).to_bits(),
        lut_scale.to_bits(),
        f(&c.vanilla_color).to_bits(),
        f(&c.ui_scale).to_bits(),
    ]
}

fn dispatch_bake(
    list: &HostList,
    bake: &BakePass,
    uav_heap: &ID3D12DescriptorHeap,
    desc: &D3D12_RESOURCE_DESC,
    host_res: &ID3D12Resource,
    lut_scale: f32,
) {
    let words = bake_constants(desc, lut_scale);
    let gx = (desc.Width as u32).div_ceil(8).max(1);
    let gy = desc.Height.div_ceil(8).max(1);
    let gz = u32::from(desc.DepthOrArraySize).div_ceil(4).max(1);
    list.keep(uav_heap);
    // SAFETY: open command list, our shader-visible heap with 3D UAV at slot 0.
    unsafe {
        list.list.SetDescriptorHeaps(&[Some(uav_heap.clone())]);
        let uav_gpu = uav_heap.GetGPUDescriptorHandleForHeapStart();
        list.list.SetComputeRootSignature(&bake.root);
        list.list.SetComputeRoot32BitConstants(0, 16, words.as_ptr().cast(), 0);
        list.list.SetComputeRootDescriptorTable(1, uav_gpu);
        list.list.SetPipelineState(&bake.pso);
        list.list.Dispatch(gx, gy, gz);
        record_textures(&list.list, &[uav_texture_barrier(host_res)]);
    }
}

/// Diagnostic probe values captured once at `CS_BakeACES` dispatch.
pub(crate) struct BakeProbe<'a> {
    pub dispatch: [u32; 3],
    pub cbv0_floats: &'a [f32],
    pub cbv1_floats: &'a [f32],
    pub s28_probe: Option<f32>,
}

/// Runs after the title dispatches `CS_BakeACESWithGamutCompressTonemapOnlyLUT_QuasiLogShaper`.
/// Backs up the original ACES LUT and overwrites the LUT when RenoDX is enabled.
/// Returns `true` if compute root signature / pipeline state / heaps on `list` changed.
pub(crate) fn after_bake_lut(
    list: &HostList,
    title_res: This,
    host_res: &ID3D12Resource,
    probe: &BakeProbe<'_>,
) -> bool {
    // Only on an HDR10 output: on SDR the title's LUT and blit are left alone.
    if mode() == Mode::Off || !crate::hdr::hdr_active() {
        return false;
    }
    let Some(host_ctx) = host() else {
        return false;
    };
    // SAFETY: live D3D12 resource.
    let desc = unsafe { host_res.GetDesc() };
    static PROBED: AtomicBool = AtomicBool::new(false);
    if !PROBED.swap(true, Ordering::Relaxed) {
        tracing::info!(
            dims = ?[desc.Width, u64::from(desc.Height), u64::from(desc.DepthOrArraySize)],
            format = desc.Format.0,
            dispatch = ?probe.dispatch,
            s28_probe = ?probe.s28_probe,
            cbv0 = ?probe.cbv0_floats,
            cbv1 = ?probe.cbv1_floats,
            "renodx: bake LUT probe"
        );
    }
    if desc.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE3D
        || desc.Width == 0
        || desc.Height == 0
        || desc.DepthOrArraySize == 0
    {
        return false;
    }

    let (lut_scale, blit_scale) = if is_unorm_format(desc.Format) {
        (1.0 / LUT_NORM_CAP_NITS, LUT_NORM_CAP_NITS)
    } else {
        (1.0, 1.0)
    };

    // Reuse the backup and the bake's table of the last bake of this same LUT texture: the
    // bake can run every frame, and making a 3D texture and a descriptor heap each time
    // churns the device (thousands of objects a minute, more when RenoDX is toggled).
    let readable =
        D3D12_RESOURCE_STATE_COPY_SOURCE | D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;
    let kept = {
        let lut = LUT.lock().unwrap_or_else(|e| e.into_inner());
        lut.as_ref()
            .filter(|s| {
                s.host_res.as_raw() == host_res.as_raw()
                    && s.desc.Width == desc.Width
                    && s.desc.Height == desc.Height
                    && s.desc.DepthOrArraySize == desc.DepthOrArraySize
                    && s.desc.MipLevels == desc.MipLevels
                    && s.desc.Format == desc.Format
            })
            .map(|s| (s.orig_backup.clone(), s.uav_heap.clone()))
    };
    let (orig_backup, uav_heap, backup_before) = match kept {
        // Left readable (copy source + non-pixel SRV) by the last bake.
        Some((backup, heap)) => (backup, heap, Some(readable)),
        None => {
            let Some(backup) = create_lut_backup(&host_ctx.device, &desc) else {
                return false;
            };
            let Some(heap) = create_uav_heap(&host_ctx.device, host_res, &backup, &desc) else {
                return false;
            };
            // Made in COPY_DEST.
            (backup, heap, None)
        }
    };

    // Capture the original ACES LUT into `orig_backup` so OFF can restore it instantaneously.
    let sub_all = [u32::MAX, 0, 0, 0, 0, 0];
    let [lut_to_copy, lut_back_uav] = around(host_res, sub_all, LAYOUT_UNORDERED_ACCESS, ACCESS_COPY_SOURCE);
    list.keep(host_res);
    list.keep(&orig_backup);
    // SAFETY: live resources; orig_backup starts in COPY_DEST and host_res is transitioned around the copy.
    unsafe {
        if let Some(before) = backup_before {
            list.list.ResourceBarrier(&[transition(&orig_backup, before, D3D12_RESOURCE_STATE_COPY_DEST)]);
        }
        record_textures(&list.list, &[lut_to_copy]);
        list.list.CopyResource(&orig_backup, host_res);
        record_textures(&list.list, &[lut_back_uav]);
        // Kept readable both as a copy source (restore on Off) and by the bake ("Vanilla Color").
        list.list.ResourceBarrier(&[transition(
            &orig_backup,
            D3D12_RESOURCE_STATE_COPY_DEST,
            readable,
        )]);
    }

    let cur_mode = mode();
    let cfg_gen = CONFIG_GEN.load(Ordering::Relaxed);
    let mut touched = false;

    if cur_mode != Mode::Off {
        let mut passes = PASSES.lock().unwrap_or_else(|e| e.into_inner());
        if !passes.failed && passes.bake.is_none() {
            passes.bake = compile_bake(&host_ctx.device);
            if passes.bake.is_none() {
                passes.failed = true;
                tracing::warn!("renodx: failed to compile LUT bake shader");
            }
        }
        if let Some(bake) = &passes.bake {
            dispatch_bake(list, bake, &uav_heap, &desc, host_res, lut_scale);
            touched = true;
        }
    }

    let mut lut = LUT.lock().unwrap_or_else(|e| e.into_inner());
    *lut = Some(LutState {
        title_res,
        host_res: host_res.clone(),
        desc,
        orig_backup,
        uav_heap,
        baked_gen: cfg_gen,
        lut_scale,
        blit_scale,
    });
    touched
}

/// Optional probe metadata captured once from `PS_BlitHDRACES`.
pub(crate) struct BlitProbe<'a> {
    pub transfer_mode: Option<u32>,
    pub cbv0_floats: &'a [f32],
    pub cbv1_floats: &'a [f32],
}

/// Runs before `PS_BlitHDRACES` draws. Handles live LUT rebaking on F10 changes and
/// replaces `PS_BlitHDRACES` with a clean ST.2084 PQ / scRGB output shader when active.
/// Returns `(replaced_draw, touched_state)`.
pub(crate) fn replace_blit(
    list: &HostList,
    scene_res: &ID3D12Resource,
    scene_desc: &D3D12_RESOURCE_DESC,
    rtv_format: DXGI_FORMAT,
    probe: Option<&BlitProbe<'_>>,
) -> (bool, bool) {
    let cur_mode = mode();
    if cur_mode == Mode::Off {
        if !NEEDS_RESTORE.swap(false, Ordering::Relaxed) {
            return (false, false);
        }
        let mut lut_guard = LUT.lock().unwrap_or_else(|e| e.into_inner());
        let mut touched = false;
        if let Some(state) = lut_guard.take()
            && crate::resource::host_resource(state.title_res)
                .is_some_and(|r| r.as_raw() == state.host_res.as_raw())
        {
            let sub_all = [u32::MAX, 0, 0, 0, 0, 0];
            let [there, back] = around(
                &state.host_res,
                sub_all,
                LAYOUT_SHADER_RESOURCE,
                ACCESS_COPY_DEST,
            );
            list.keep(&state.host_res);
            list.keep(&state.orig_backup);
            // SAFETY: live resources; orig_backup stays in COPY_SOURCE.
            unsafe {
                record_textures(&list.list, &[there]);
                list.list.CopyResource(&state.host_res, &state.orig_backup);
                record_textures(&list.list, &[back]);
            }
            touched = true;
        }
        return (false, touched);
    }

    let Some(host_ctx) = host() else {
        return (false, false);
    };
    if let Some(p) = probe {
        static PROBED: AtomicBool = AtomicBool::new(false);
        if !PROBED.swap(true, Ordering::Relaxed) {
            tracing::info!(
                scene_w = scene_desc.Width,
                scene_h = scene_desc.Height,
                scene_fmt = scene_desc.Format.0,
                rtv_format = rtv_format.0,
                transfer_mode = ?p.transfer_mode,
                cbv0 = ?p.cbv0_floats,
                cbv1 = ?p.cbv1_floats,
                "renodx: blit HDR probe"
            );
        }
    }

    let mut touched = false;
    let mut blit_scale = 1.0f32;
    let has_lut;
    let cur_gen = CONFIG_GEN.load(Ordering::Relaxed);
    let sub_all = [u32::MAX, 0, 0, 0, 0, 0];

    // Rebake the 3D LUT live whenever an F10 slider changed.
    {
        let mut lut_guard = LUT.lock().unwrap_or_else(|e| e.into_inner());
        has_lut = lut_guard.is_some();
        if let Some(state) = lut_guard.as_mut() {
            blit_scale = state.blit_scale;
            if state.baked_gen != cur_gen
                && crate::resource::host_resource(state.title_res)
                    .is_some_and(|r| r.as_raw() == state.host_res.as_raw())
            {
                let mut passes = PASSES.lock().unwrap_or_else(|e| e.into_inner());
                if !passes.failed && passes.bake.is_none() {
                    passes.bake = compile_bake(&host_ctx.device);
                    if passes.bake.is_none() {
                        passes.failed = true;
                    }
                }
                if let Some(bake) = &passes.bake {
                    let [there, back] = around(
                        &state.host_res,
                        sub_all,
                        LAYOUT_SHADER_RESOURCE,
                        ACCESS_UNORDERED_ACCESS,
                    );
                    list.keep(&state.host_res);
                    record_textures(&list.list, &[there]);
                    dispatch_bake(
                        list,
                        bake,
                        &state.uav_heap,
                        &state.desc,
                        &state.host_res,
                        state.lut_scale,
                    );
                    record_textures(&list.list, &[back]);
                    state.baked_gen = cur_gen;
                    touched = true;
                }
            }
        }
    }

    if !has_lut || !crate::hdr::hdr_active() {
        return (false, touched);
    }
    let is_scrgb = match rtv_format {
        DXGI_FORMAT_R10G10B10A2_UNORM => 0u32,
        DXGI_FORMAT_R16G16B16A16_FLOAT => 1u32,
        _ => return (false, touched),
    };
    if let Some(tm) = probe.and_then(|p| p.transfer_mode)
        && tm != 2
        && tm != 3
    {
        return (false, touched);
    }

    let mut passes = PASSES.lock().unwrap_or_else(|e| e.into_inner());
    if passes.failed {
        return (false, touched);
    }
    if passes.srv_ring.is_none() {
        passes.srv_ring = create_srv_ring(&host_ctx.device);
        if passes.srv_ring.is_none() {
            passes.failed = true;
            tracing::warn!("renodx: failed to create SRV ring heap");
            return (false, touched);
        }
    }
    let idx = if let Some(i) = passes.blit.iter().position(|p| p.format == rtv_format) {
        i
    } else if let Some(p) = compile_blit(&host_ctx.device, rtv_format) {
        passes.blit.push(p);
        passes.blit.len() - 1
    } else {
        passes.failed = true;
        tracing::warn!(format = rtv_format.0, "renodx: failed to compile HDR blit shader");
        return (false, touched);
    };

    let srv_ring = passes.srv_ring.as_ref().expect("created above");
    let slot = srv_ring.next.fetch_add(1, Ordering::Relaxed) % SRV_SLOTS;
    let cpu = D3D12_CPU_DESCRIPTOR_HANDLE {
        ptr: srv_ring.cpu + (slot * srv_ring.step) as usize,
    };
    let scene_srv = D3D12_GPU_DESCRIPTOR_HANDLE {
        ptr: srv_ring.gpu + u64::from(slot * srv_ring.step),
    };
    let srv_desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: scene_desc.Format,
        ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2D: D3D12_TEX2D_SRV {
                MostDetailedMip: 0,
                MipLevels: 1,
                ..Default::default()
            },
        },
    };

    let blit = &passes.blit[idx];
    let frame = FRAME_COUNTER.fetch_add(1, Ordering::Relaxed);
    let words: [u32; 8] = [
        peak_nits().to_bits(),
        frame,
        is_scrgb,
        (blit_scale * ui_scale()).to_bits(),
        0,
        0,
        0,
        0,
    ];
    list.keep(&srv_ring.heap);
    list.keep(scene_res);
    // SAFETY: open command list, live scene texture in SHADER_RESOURCE layout, active RTV/viewport.
    unsafe {
        host_ctx.device.CreateShaderResourceView(scene_res, Some(&srv_desc), cpu);
        list.list.SetDescriptorHeaps(&[Some(srv_ring.heap.clone())]);
        list.list.SetGraphicsRootSignature(&blit.root);
        list.list.SetPipelineState(&blit.pso);
        list.list.SetGraphicsRoot32BitConstants(0, 8, words.as_ptr().cast(), 0);
        list.list.SetGraphicsRootDescriptorTable(1, scene_srv);
        list.list.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        list.list.DrawInstanced(3, 1, 0, 0);
    }
    (true, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    const BT709_TO_AP1: [[f64; 3]; 3] = [
        [0.6130974, 0.3395231, 0.0473795],
        [0.0701937, 0.9163539, 0.0134524],
        [0.0206156, 0.1095698, 0.8698146],
    ];
    const AP1_TO_BT2020_D65: [[f64; 3]; 3] = [
        [1.0258247, -0.0200532, -0.0057716],
        [-0.0022344, 1.0045865, -0.0023521],
        [-0.0050134, -0.0252901, 1.0303034],
    ];
    const P709_TO_P2020: [[f64; 3]; 3] = [
        [0.6274040, 0.3292830, 0.0433130],
        [0.0690970, 0.9195400, 0.0113620],
        [0.0163910, 0.0880130, 0.8955950],
    ];

    fn mul3(a: &[[f64; 3]; 3], b: &[[f64; 3]; 3]) -> [[f64; 3]; 3] {
        let mut out = [[0.0; 3]; 3];
        for i in 0..3 {
            for j in 0..3 {
                out[i][j] = a[i][0] * b[0][j] + a[i][1] * b[1][j] + a[i][2] * b[2][j];
            }
        }
        out
    }

    #[test]
    fn ap1_matrices_compose_to_bt709_to_bt2020() {
        let composed = mul3(&AP1_TO_BT2020_D65, &BT709_TO_AP1);
        for (row_a, row_b) in composed.iter().zip(P709_TO_P2020.iter()) {
            for (x, y) in row_a.iter().zip(row_b.iter()) {
                assert!((x - y).abs() < 1e-5, "mismatch: {x} vs {y}");
            }
        }
    }

    #[test]
    fn reno_curve_anchors_midgray_and_respects_peak() {
        let daniele = |x: f64, n: f64, g: f64, c: f64, c_d: f64, t_1: f64| -> f64 {
            let n_r = 100.0;
            let m_0 = n / n_r;
            let m_1 = 0.5 * (m_0 + (m_0 * (m_0 + 4.0 * t_1)).sqrt());
            let r_hit = 128.0 + 128.0 * (m_0.ln() / 100.0f64.ln());
            let u = ((r_hit / m_1) / ((r_hit / m_1) + 1.0)).powf(g);
            let m = m_1 / u;
            let c_t = c_d / n_r;
            let g_ip = 0.5 * (c_t + (c_t * (c_t + 4.0 * t_1)).sqrt());
            let p1 = (g_ip / m).powf(1.0 / g);
            let g_ipp2 = -m_1 * p1 / (p1 - 1.0);
            let w_2 = c / g_ipp2;
            let s_2 = w_2 * m_1;
            let u_2 = ((r_hit / m_1) / ((r_hit / m_1) + w_2)).powf(g);
            let m_2 = m_1 / u_2;
            let ts = (x / (x + s_2)).powf(g) * m_2;
            ((ts * ts) / (ts + t_1)).min(m_0)
        };
        let pw = 203.0;
        let n = (1600.0 / pw) * 100.0;
        let midgray_nits = daniele(0.18, n, 1.15, 0.18, 10.0, 0.015) * pw;
        let shadow_nits = daniele(0.00264, n, 1.15, 0.18, 10.0, 0.015) * pw;
        let peak_nits = daniele(1000.0, n, 1.15, 0.18, 10.0, 0.015) * pw;
        assert!((midgray_nits - 20.3).abs() < 0.1, "midgray_nits={midgray_nits}");
        assert!(shadow_nits < 0.05, "shadow_nits={shadow_nits}");
        assert!(peak_nits <= 1600.0 + 1e-3, "peak_nits={peak_nits}");
        assert!(daniele(50.0, n, 1.15, 0.18, 10.0, 0.015) > daniele(1.0, n, 1.15, 0.18, 10.0, 0.015));
    }

    #[test]
    fn role_tags_target_hdr_shaders() {
        assert_eq!(
            role(
                "compute",
                b"...postfx_aces:CS_BakeACESWithGamutCompressTonemapOnlyLUT_QuasiLogShaper..."
            ),
            Some(Role::BakeAcesLut)
        );
        assert_eq!(role("compute", b"...CS_BakeHDRColorLUT_Custom..."), Some(Role::BakeHdrCustomLut));
        assert_eq!(role("pixel", b"...PS_BlitHDRACES_8811c139..."), Some(Role::BlitHdrAces));
        assert_eq!(
            role(
                "pixel",
                b"...CS_BakeACESWithGamutCompressTonemapOnlyLUT_QuasiLogShaper..."
            ),
            None
        );
    }

    #[test]
    fn off_mode_gates_hooks_and_preserves_hdr_paper_white() {
        ask_mode(None);
        ask_paper_white(None);
        assert!(!is_active());
        assert!(!needs_blit_hook());
        assert!((crate::hdr::paper_white() - 150.0).abs() < 1e-4);

        ask_paper_white(Some(250.0));
        assert!((crate::hdr::paper_white() - 250.0).abs() < 1e-4);

        ask_paper_white(None);
        assert!((crate::hdr::paper_white() - 150.0).abs() < 1e-4);

        ask_mode(Some(1));
        assert!(is_active());
        assert!(needs_blit_hook());
        assert!((crate::hdr::paper_white() - 203.0).abs() < 1e-4);

        ask_mode(Some(0));
        assert!(!is_active());
        assert!((crate::hdr::paper_white() - 150.0).abs() < 1e-4);
    }
}
