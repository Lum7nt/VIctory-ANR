//! Apex Neural Rendering frame generation, loaded from a user-supplied DLL.
//!
//! Switches:
//! - `VICTORY_ANR_FG=1`: enables frame generation (off by default; A/B-able
//!   with `VICTORY_AB=<secs>,VICTORY_ANR_FG`).
//! - `VICTORY_ANR_FG_DLL=<path>`: path to `nvngx_dlssg.dll` (or `anr_fg_dll` in
//!   `victory.toml`). Loaded with `LOAD_WITH_ALTERED_SEARCH_PATH` so sibling
//!   assets (`kernels/`, `programs/`, `adapters/`) are found beside it.
//! - `VICTORY_ANR_FG_SHOW=0`: evaluates `EvaluateFeature` without presenting
//!   generated frames (raw GPU/CPU cost measurement).
//! - `VICTORY_ANR_FG_PACE=0`: disables half-interval async pacing of the real
//!   frame (presents generated and real frames back-to-back instead).
//! - `VICTORY_ANR_FG_MULTIPLIER=<2..=4>`: total frames per real frame (default 2).
//! - `VICTORY_ANR_FG_HDR=1`: forces `DLSSG.ColorBuffersHDR=1` (auto for FP16).
//! - `VICTORY_ANR_FG_MVECS=<shader>@<slot>,<dword>`: explicit motion-vector
//!   descriptor override (auto-detected from temporal/upscaler passes by default).
//! - `VICTORY_ANR_FG_DEPTH=<shader>@<slot>,<dword>`: explicit depth descriptor
//!   override (defaults to `CS_ScreenProbes_TemporalResolve` `(0, 464)`).
//! - `VICTORY_ANR_FG_MVEC_SCALE=<x>,<y>`: multiplier from stored motion-vector
//!   values to motion-texture pixels (defaults to `1,1`).
//! - `VICTORY_ANR_PROBE=1`: logs candidate temporal/motion/depth shaders and
//!   their 2D texture slots once per unique binding.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::cell::UnsafeCell;
use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, c_char, c_void};
use std::os::windows::ffi::OsStrExt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::{DXGI_PRESENT, IDXGISwapChain3};
use windows::core::Interface;

use crate::host::{self, Host, HostList};

// ---------------------------------------------------------------------------
// NGX constants (from NVIDIA's nvsdk_ngx_defs.h, nvsdk_ngx_defs_dlssg.h).
// ---------------------------------------------------------------------------

const NGX_SUCCESS: u32 = 1;
const NGX_FAIL: u32 = 0xBAD0_0000;
const NGX_VERSION_API: u32 = 0x15;
const NGX_FEATURE_FG: u32 = 11;

fn ngx_ok(r: u32) -> bool {
    r == NGX_SUCCESS
}

const P_WIDTH: &CStr = c"Width";
const P_HEIGHT: &CStr = c"Height";
const P_NODE: &CStr = c"CreationNodeMask";
const P_VIS: &CStr = c"VisibilityNodeMask";
const D_WIDTH: &CStr = c"DLSSG.Width";
const D_HEIGHT: &CStr = c"DLSSG.Height";
const D_FMT: &CStr = c"DLSSG.BackbufferFormat";
const D_IWIDTH: &CStr = c"DLSSG.InternalWidth";
const D_IHEIGHT: &CStr = c"DLSSG.InternalHeight";
const D_DYNRES: &CStr = c"DLSSG.DynamicResolution";
const D_BACK: &CStr = c"DLSSG.Backbuffer";
const D_HUDLESS: &CStr = c"DLSSG.HUDLess";
const D_UI: &CStr = c"DLSSG.UI";
const D_DEPTH: &CStr = c"DLSSG.Depth";
const D_MVECS: &CStr = c"DLSSG.MVecs";
const D_RESET: &CStr = c"DLSSG.Reset";
const D_COUNT: &CStr = c"DLSSG.MultiFrameCount";
const D_INDEX: &CStr = c"DLSSG.MultiFrameIndex";
const D_FRAME_ID: &CStr = c"DLSSG.BackbufferFrameID";
const D_NOT_RENDERING: &CStr = c"DLSSG.NotRenderingGameFrames";
const D_EVAL_FLAGS: &CStr = c"DLSSG.EvalFlags";
const D_UI_RECOMPOSITION: &CStr = c"DLSSG.UserInterfaceRecompositionEnabled";
const D_MENU_DETECTION: &CStr = c"DLSSG.MenuDetectionEnabled";
const D_COLOR_HDR: &CStr = c"DLSSG.ColorBuffersHDR";
const D_CAMERA_MOTION: &CStr = c"DLSSG.CameraMotionIncluded";
const D_ORTHO: &CStr = c"DLSSG.OrthoProjection";
const D_MVEC_DILATED: &CStr = c"DLSSG.MvecDilated";
const D_MVEC_JITTERED: &CStr = c"DLSSG.MvecJittered";
const D_MVEC_INVALID: &CStr = c"DLSSG.MvecInvalidValue";
const D_JITTER_X: &CStr = c"DLSSG.JitterOffsetX";
const D_JITTER_Y: &CStr = c"DLSSG.JitterOffsetY";
const D_MAX: &CStr = c"DLSSG.MultiFrameCountMax";
const D_OUT_INTERP: &CStr = c"DLSSG.OutputInterpolated";
const D_OUT_REAL: &CStr = c"DLSSG.OutputReal";
const D_MVSCALEX: &CStr = c"DLSSG.MvecScaleX";
const D_MVSCALEY: &CStr = c"DLSSG.MvecScaleY";
const D_DEPINV: &CStr = c"DLSSG.DepthInverted";
const D_NEAR: &CStr = c"DLSSG.CameraNear";
const D_FAR: &CStr = c"DLSSG.CameraFar";
const D_FOV: &CStr = c"DLSSG.CameraFOV";
const D_ASPECT: &CStr = c"DLSSG.CameraAspectRatio";

// ---------------------------------------------------------------------------
// Configuration & switches.
// ---------------------------------------------------------------------------

/// Whether ANR FG is asked for (`VICTORY_ANR_FG=1`, or its phase of `VICTORY_AB`).
pub(crate) fn on() -> bool {
    #[cfg(feature = "diagnostics")]
    if let Some(on) = crate::ab::pick("VICTORY_ANR_FG") {
        return on;
    }
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_ANR_FG"))
}

/// Whether the shader probe (`VICTORY_ANR_PROBE=1`) is active.
pub(crate) fn probe_on() -> bool {
    static PROBE: OnceLock<bool> = OnceLock::new();
    *PROBE.get_or_init(|| crate::switch::on("VICTORY_ANR_PROBE"))
}

/// Whether per-frame depth/motion capture hooks should run in `draw.rs`.
pub(crate) fn capture_active() -> bool {
    on() || probe_on()
}

/// Whether the interpolated frame is shown (`VICTORY_ANR_FG_SHOW`; on by
/// default when FG is on, `=0` only measures GPU time).
fn show() -> bool {
    static SHOW: OnceLock<bool> = OnceLock::new();
    *SHOW.get_or_init(|| std::env::var_os("VICTORY_ANR_FG_SHOW").is_none_or(|v| v != "0"))
}

/// Whether the real frame is paced halfway to the next real frame on a
/// background thread (`VICTORY_ANR_FG_PACE`; on by default, `=0` disables).
pub(crate) fn pace_on() -> bool {
    static PACE: OnceLock<bool> = OnceLock::new();
    *PACE.get_or_init(|| std::env::var_os("VICTORY_ANR_FG_PACE").is_none_or(|v| v != "0"))
}

fn multiplier() -> u32 {
    static MULT: OnceLock<u32> = OnceLock::new();
    *MULT.get_or_init(|| {
        std::env::var("VICTORY_ANR_FG_MULTIPLIER")
            .ok()
            .and_then(|v| v.trim().parse::<u32>().ok())
            .map_or(2, |m| m.clamp(2, 4))
    })
}

fn force_hdr() -> Option<bool> {
    static HDR: OnceLock<Option<bool>> = OnceLock::new();
    *HDR.get_or_init(|| match std::env::var("VICTORY_ANR_FG_HDR").as_deref() {
        Ok("1") => Some(true),
        Ok("0") => Some(false),
        _ => None,
    })
}

fn mvec_scale_override() -> Option<[f32; 2]> {
    static SCALE: OnceLock<Option<[f32; 2]>> = OnceLock::new();
    *SCALE.get_or_init(|| {
        let s = std::env::var("VICTORY_ANR_FG_MVEC_SCALE").ok()?;
        let (x, y) = s.split_once(',')?;
        let x = x.trim().parse::<f32>().ok().filter(|v| v.is_finite())?;
        let y = y.trim().parse::<f32>().ok().filter(|v| v.is_finite())?;
        Some([x, y])
    })
}

#[derive(Clone, Debug)]
struct SlotOverride {
    shader_substr: String,
    slot: u8,
    dword: u32,
}

fn parse_slot_override(var: &str) -> Option<SlotOverride> {
    let spec = std::env::var(var).ok()?;
    let (shader, coords) = spec.trim().split_once('@')?;
    let (slot, dword) = coords.split_once(',')?;
    Some(SlotOverride {
        shader_substr: shader.trim().to_owned(),
        slot: slot.trim().parse().ok()?,
        dword: dword.trim().parse().ok()?,
    })
}

fn mvec_override() -> Option<&'static SlotOverride> {
    static OV: OnceLock<Option<SlotOverride>> = OnceLock::new();
    OV.get_or_init(|| parse_slot_override("VICTORY_ANR_FG_MVECS"))
        .as_ref()
}

fn depth_override() -> Option<&'static SlotOverride> {
    static OV: OnceLock<Option<SlotOverride>> = OnceLock::new();
    OV.get_or_init(|| parse_slot_override("VICTORY_ANR_FG_DEPTH"))
        .as_ref()
}

fn dll_path() -> Option<String> {
    std::env::var("VICTORY_ANR_FG_DLL")
        .ok()
        .filter(|p| !p.is_empty())
        .or_else(|| {
            victory_core::Config::load()
                .ok()?
                .anr_fg_dll
                .map(|path| path.to_string_lossy().into_owned())
        })
}

/// The number of swap chain buffers (4 when ANR FG may run so async pacing +
/// `late_free_present()` never stall on buffer acquisition, 2 otherwise).
pub(crate) fn buffers() -> u32 {
    #[cfg(feature = "diagnostics")]
    if crate::ab::bit("VICTORY_ANR_FG").is_some() {
        return 4;
    }
    if on() { 4 } else { 2 }
}

// ---------------------------------------------------------------------------
// Shader classification & input texture capture (Depth / MVecs).
// ---------------------------------------------------------------------------

/// Metadata extracted once per `Shader` container to quickly identify
/// temporal / upscaling / velocity / depth passes during `draw.rs`.
#[derive(Clone, Debug)]
pub(crate) struct ShaderRole {
    pub(crate) name: String,
    pub(crate) temporal_hint: bool,
}

/// Scans a shader container for embedded `CS_` / `PS_` / `VS_` symbol names.
fn extract_shader_name(bytes: &[u8]) -> Option<String> {
    for prefix in [b"CS_".as_slice(), b"PS_".as_slice(), b"VS_".as_slice()] {
        if let Some(pos) = bytes.windows(prefix.len()).position(|w| w == prefix) {
            let tail = &bytes[pos..];
            let len = tail
                .iter()
                .take(96)
                .take_while(|b| b.is_ascii_alphanumeric() || **b == b'_')
                .count();
            if len > prefix.len() {
                return std::str::from_utf8(&tail[..len]).ok().map(str::to_owned);
            }
        }
    }
    // FidelityFX containers carry "FSPX" markers even if debug names are stripped.
    if bytes.windows(4).any(|w| w == b"FSPX") {
        return Some("FSPX".to_owned());
    }
    None
}

fn is_temporal_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [
        "taa",
        "temporal",
        "motion",
        "velocity",
        "mvec",
        "fsr",
        "fspx",
        "upscal",
        "reproject",
        "resolve",
        "post",
        "tonemap",
        "history",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
}

/// Called once when a shader container is registered in `pipeline.rs`.
pub(crate) fn shader_role(bytes: &[u8]) -> Option<ShaderRole> {
    let name = extract_shader_name(bytes)?;
    let temporal_hint = is_temporal_name(&name);
    let custom_match = mvec_override().is_some_and(|ov| name.contains(&ov.shader_substr))
        || depth_override().is_some_and(|ov| name.contains(&ov.shader_substr));
    (temporal_hint || custom_match).then_some(ShaderRole {
        name,
        temporal_hint,
    })
}

/// Returns whether a DXGI_FORMAT is a 2-channel velocity/motion format.
pub(crate) fn is_mvec_format(fmt: i32) -> bool {
    // R16G16_FLOAT (34), R16G16_SNORM (37), R16G16_TYPELESS (33),
    // R32G32_FLOAT (16), R16G16B16A16_FLOAT (10) (some passes pack velocity).
    matches!(fmt, 34 | 37 | 16)
}

/// Returns whether a DXGI_FORMAT is a depth/single-float depth format.
pub(crate) fn is_depth_format(fmt: i32) -> bool {
    // R32_TYPELESS (39), D32_FLOAT (40), R32_FLOAT (41),
    // R24G8_TYPELESS (44), D24_UNORM_S8_UINT (45), R24_UNORM_X8_TYPELESS (46),
    // R16_TYPELESS (53), D16_UNORM (55), R16_UNORM (56).
    matches!(fmt, 39 | 40 | 41 | 44 | 45 | 46 | 53 | 55 | 56)
}

fn copy_compatible_depth_format(fmt: DXGI_FORMAT) -> DXGI_FORMAT {
    match fmt.0 {
        39..=41 => DXGI_FORMAT_R32_FLOAT,
        19..=22 => DXGI_FORMAT_R32G8X24_TYPELESS,
        44..=47 => DXGI_FORMAT_R24G8_TYPELESS,
        53 | 55 | 56 => DXGI_FORMAT_R16_UNORM,
        _ => fmt,
    }
}

fn copy_compatible_mvec_format(fmt: DXGI_FORMAT) -> DXGI_FORMAT {
    match fmt.0 {
        33 | 34 => DXGI_FORMAT_R16G16_FLOAT,
        37 => DXGI_FORMAT_R16G16_SNORM,
        15 | 16 => DXGI_FORMAT_R32G32_FLOAT,
        _ => fmt,
    }
}

struct CapturedSlot {
    tex: Option<ID3D12Resource>,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    frame_captured: u64,
    source_name: String,
}

struct CaptureBank {
    depth: CapturedSlot,
    mvecs: CapturedSlot,
    logged_probes: HashSet<(String, u8, u32, u32, u32, i32)>,
}

impl CaptureBank {
    fn new() -> Self {
        let empty = || CapturedSlot {
            tex: None,
            width: 0,
            height: 0,
            format: DXGI_FORMAT_UNKNOWN,
            frame_captured: 0,
            source_name: String::new(),
        };
        Self {
            depth: empty(),
            mvecs: empty(),
            logged_probes: HashSet::new(),
        }
    }
}

static PRESENT_EPOCH: AtomicU64 = AtomicU64::new(0);

/// Advances the capture freshness epoch once per presented real frame.
pub(crate) fn note_present_epoch() {
    PRESENT_EPOCH.fetch_add(1, Ordering::Relaxed);
}

static CAPTURE: OnceLock<Mutex<CaptureBank>> = OnceLock::new();

fn capture_bank() -> &'static Mutex<CaptureBank> {
    CAPTURE.get_or_init(|| Mutex::new(CaptureBank::new()))
}

/// Logs candidate 2D texture bindings once when `VICTORY_ANR_PROBE=1`.
pub(crate) fn log_probe_binding(
    shader_name: &str,
    is_uav: bool,
    slot: u8,
    dword: u32,
    desc: &D3D12_RESOURCE_DESC,
) {
    if !probe_on() {
        return;
    }
    if desc.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D || desc.Width < 320 {
        return;
    }
    let key = (
        shader_name.to_owned(),
        slot,
        dword,
        desc.Width as u32,
        desc.Height,
        desc.Format.0,
    );
    let mut bank = capture_bank().lock().unwrap_or_else(|e| e.into_inner());
    if bank.logged_probes.insert(key) {
        tracing::info!(
            shader = shader_name,
            kind = if is_uav { "UAV" } else { "SRV" },
            slot,
            dword,
            width = desc.Width,
            height = desc.Height,
            format = desc.Format.0,
            "ANR probe: candidate texture binding"
        );
    }
}

/// Returns whether a shader matches the explicit override (if set) or an
/// automatic candidate heuristic.
pub(crate) fn matches_mvec_override(shader_name: &str, slot: u8, dword: u32) -> Option<bool> {
    let ov = mvec_override()?;
    Some(shader_name.contains(&ov.shader_substr) && slot == ov.slot && dword == ov.dword)
}

pub(crate) fn matches_depth_override(shader_name: &str, slot: u8, dword: u32) -> Option<bool> {
    let ov = depth_override()?;
    Some(shader_name.contains(&ov.shader_substr) && slot == ov.slot && dword == ov.dword)
}

/// Returns whether a real depth texture was captured in the current epoch.
pub(crate) fn has_depth_this_epoch() -> bool {
    let epoch = PRESENT_EPOCH.load(Ordering::Relaxed);
    let bank = capture_bank().lock().unwrap_or_else(|e| e.into_inner());
    bank.depth.tex.is_some() && epoch.saturating_sub(bank.depth.frame_captured) == 0
}

/// Snapshots `console_res` (plane 0 / subresource 0) into a persistent
/// `COPY_DEST` staging texture on the title's open `HostList` `list`.
fn snapshot_texture(
    slot: &mut CapturedSlot,
    list: &HostList,
    src: (usize, &ID3D12Resource, &D3D12_RESOURCE_DESC),
    dst_format: DXGI_FORMAT,
    tag: &str,
    source_name: &str,
) {
    let (console_res, src_host, desc) = src;
    let w = desc.Width as u32;
    let h = desc.Height;
    if w < 320 || h < 180 {
        return;
    }
    if slot.tex.is_none() || (slot.width, slot.height, slot.format) != (w, h, dst_format) {
        let Some(host) = host::host() else {
            return;
        };
        match committed_texture(
            &host.device,
            w,
            h,
            dst_format,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_COPY_DEST,
        ) {
            Ok(tex) => {
                tracing::info!(
                    kind = tag,
                    source = source_name,
                    width = w,
                    height = h,
                    src_format = desc.Format.0,
                    dst_format = dst_format.0,
                    "ANR FG: locked onto game texture"
                );
                slot.tex = Some(tex);
                slot.width = w;
                slot.height = h;
                slot.format = dst_format;
                slot.source_name = source_name.to_owned();
            }
            Err(e) => {
                tracing::warn!(kind = tag, error = %e, "ANR FG: failed creating capture texture");
                return;
            }
        }
    }
    let Some(dst) = slot.tex.as_ref() else {
        return;
    };
    slot.frame_captured = PRESENT_EPOCH.load(Ordering::Relaxed);

    // Transition source to COPY_SOURCE through HostList state tracking so all
    // later title passes stay consistent, and keep `dst` alive for this list.
    crate::list::ensure_state(list, console_res as crate::object::This, 0x800);
    list.keep(dst);

    let dst_loc = D3D12_TEXTURE_COPY_LOCATION {
        pResource: unsafe { std::mem::transmute_copy(dst) },
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            SubresourceIndex: 0,
        },
    };
    let src_loc = D3D12_TEXTURE_COPY_LOCATION {
        pResource: unsafe { std::mem::transmute_copy(src_host) },
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            SubresourceIndex: 0,
        },
    };
    // SAFETY: open command list, live src and dst resources, subresource 0 valid.
    unsafe {
        list.list.CopyTextureRegion(&dst_loc, 0, 0, 0, &src_loc, None);
    }
}

/// Captures the title's scene depth texture into ANR FG's `depth` slot.
pub(crate) fn capture_depth(
    list: &HostList,
    console_res: usize,
    src_host: &ID3D12Resource,
    desc: &D3D12_RESOURCE_DESC,
    source_name: &str,
) {
    if !on() {
        return;
    }
    let dst_format = copy_compatible_depth_format(desc.Format);
    let mut bank = capture_bank().lock().unwrap_or_else(|e| e.into_inner());
    snapshot_texture(
        &mut bank.depth,
        list,
        (console_res, src_host, desc),
        dst_format,
        "depth",
        source_name,
    );
}

/// Captures the title's motion-vector texture into ANR FG's `mvecs` slot.
pub(crate) fn capture_mvecs(
    list: &HostList,
    console_res: usize,
    src_host: &ID3D12Resource,
    desc: &D3D12_RESOURCE_DESC,
    source_name: &str,
) {
    if !on() {
        return;
    }
    let dst_format = copy_compatible_mvec_format(desc.Format);
    let mut bank = capture_bank().lock().unwrap_or_else(|e| e.into_inner());
    snapshot_texture(
        &mut bank.mvecs,
        list,
        (console_res, src_host, desc),
        dst_format,
        "mvecs",
        source_name,
    );
}

// ---------------------------------------------------------------------------
// NVSDK_NGX_Parameter — a C++ vtable the DLL calls through.
// ---------------------------------------------------------------------------

#[derive(Clone)]
enum Val {
    Num(f64),
    Ptr(*mut c_void, PtrKind),
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum PtrKind {
    Any,
    D3d11,
    D3d12,
}
// SAFETY: pointers stored are GPU-object raw pointers the host keeps alive.
unsafe impl Send for Val {}
// SAFETY: only accessed under the STATE mutex.
unsafe impl Sync for Val {}

#[repr(transparent)]
struct Vtable([*const (); 17]);
// SAFETY: all entries are static function pointers.
unsafe impl Sync for Vtable {}

#[repr(C)]
struct ParamMap {
    vtable: *const Vtable,
    store: UnsafeCell<HashMap<Vec<u8>, Val>>,
}
// SAFETY: only accessed under the STATE mutex.
unsafe impl Send for ParamMap {}
// SAFETY: only accessed under the STATE mutex.
unsafe impl Sync for ParamMap {}

impl ParamMap {
    fn new() -> Box<Self> {
        Box::new(ParamMap {
            vtable: &VTABLE,
            store: UnsafeCell::new(HashMap::new()),
        })
    }
    fn set_num(&self, name: *const c_char, v: f64) {
        if name.is_null() {
            return;
        }
        // SAFETY: NGX passes valid NUL-terminated ASCII keys.
        let key = unsafe { CStr::from_ptr(name) }.to_bytes().to_vec();
        // SAFETY: exclusive access under STATE mutex.
        unsafe { &mut *self.store.get() }.insert(key, Val::Num(v));
    }
    fn set_ptr(&self, name: *const c_char, p: *mut c_void) {
        self.set_typed_ptr(name, p, PtrKind::Any);
    }
    fn set_typed_ptr(&self, name: *const c_char, p: *mut c_void, kind: PtrKind) {
        if name.is_null() {
            return;
        }
        // SAFETY: NGX passes valid NUL-terminated ASCII keys.
        let key = unsafe { CStr::from_ptr(name) }.to_bytes().to_vec();
        // SAFETY: exclusive access under STATE mutex.
        unsafe { &mut *self.store.get() }.insert(key, Val::Ptr(p, kind));
    }
    fn get_num(&self, name: *const c_char) -> Option<f64> {
        if name.is_null() {
            return None;
        }
        // SAFETY: NGX passes valid NUL-terminated ASCII keys.
        let key = unsafe { CStr::from_ptr(name) }.to_bytes();
        // SAFETY: exclusive access under STATE mutex.
        match unsafe { &*self.store.get() }.get(key)? {
            Val::Num(v) => Some(*v),
            Val::Ptr(_, _) => None,
        }
    }
    fn get_ull_value(&self, name: *const c_char) -> Option<u64> {
        if name.is_null() {
            return None;
        }
        // The V.B20 ANR provider reads D3D12 resource entries through Get(ULL)
        // and treats the result as the interface pointer.
        // SAFETY: NGX passes valid NUL-terminated ASCII keys.
        let key = unsafe { CStr::from_ptr(name) }.to_bytes();
        // SAFETY: exclusive access under STATE mutex.
        match unsafe { &*self.store.get() }.get(key)? {
            Val::Num(v) => Some(*v as u64),
            Val::Ptr(p, _) => Some(*p as usize as u64),
        }
    }
    fn get_ptr(&self, name: *const c_char, kind: PtrKind) -> Option<*mut c_void> {
        if name.is_null() {
            return None;
        }
        // SAFETY: NGX passes valid NUL-terminated ASCII keys.
        let key = unsafe { CStr::from_ptr(name) }.to_bytes();
        // SAFETY: exclusive access under STATE mutex.
        match unsafe { &*self.store.get() }.get(key)? {
            Val::Ptr(p, stored)
                if kind == PtrKind::Any || *stored == PtrKind::Any || *stored == kind =>
            {
                Some(*p)
            }
            Val::Ptr(_, _) | Val::Num(_) => None,
        }
    }
}

unsafe extern "C" fn set_ull(this: *mut ParamMap, n: *const c_char, v: u64) {
    // SAFETY: `this` is our ParamMap passed to NGX.
    unsafe { (*this).set_num(n, v as f64) };
}
unsafe extern "C" fn set_float(this: *mut ParamMap, n: *const c_char, v: f32) {
    // SAFETY: `this` is our ParamMap passed to NGX.
    unsafe { (*this).set_num(n, f64::from(v)) };
}
unsafe extern "C" fn set_double(this: *mut ParamMap, n: *const c_char, v: f64) {
    // SAFETY: `this` is our ParamMap passed to NGX.
    unsafe { (*this).set_num(n, v) };
}
unsafe extern "C" fn set_uint(this: *mut ParamMap, n: *const c_char, v: u32) {
    // SAFETY: `this` is our ParamMap passed to NGX.
    unsafe { (*this).set_num(n, f64::from(v)) };
}
unsafe extern "C" fn set_int(this: *mut ParamMap, n: *const c_char, v: i32) {
    // SAFETY: `this` is our ParamMap passed to NGX.
    unsafe { (*this).set_num(n, f64::from(v)) };
}
unsafe extern "C" fn set_d3d11(this: *mut ParamMap, n: *const c_char, v: *mut c_void) {
    // SAFETY: `this` is our ParamMap passed to NGX.
    unsafe { (*this).set_typed_ptr(n, v, PtrKind::D3d11) };
}
unsafe extern "C" fn set_d3d12(this: *mut ParamMap, n: *const c_char, v: *mut c_void) {
    // SAFETY: `this` is our ParamMap passed to NGX.
    unsafe { (*this).set_typed_ptr(n, v, PtrKind::D3d12) };
}
unsafe extern "C" fn set_void(this: *mut ParamMap, n: *const c_char, v: *mut c_void) {
    // SAFETY: `this` is our ParamMap passed to NGX.
    unsafe { (*this).set_ptr(n, v) };
}
unsafe extern "C" fn get_ull(this: *mut ParamMap, n: *const c_char, out: *mut u64) -> u32 {
    if out.is_null() {
        return NGX_FAIL;
    }
    // SAFETY: `this` is our ParamMap and `out` is writable.
    unsafe {
        match (*this).get_ull_value(n) {
            Some(v) => {
                *out = v;
                NGX_SUCCESS
            }
            None => NGX_FAIL,
        }
    }
}
unsafe extern "C" fn get_float(this: *mut ParamMap, n: *const c_char, out: *mut f32) -> u32 {
    if out.is_null() {
        return NGX_FAIL;
    }
    // SAFETY: `this` is our ParamMap and `out` is writable.
    unsafe {
        match (*this).get_num(n) {
            Some(v) => {
                *out = v as f32;
                NGX_SUCCESS
            }
            None => NGX_FAIL,
        }
    }
}
unsafe extern "C" fn get_double(this: *mut ParamMap, n: *const c_char, out: *mut f64) -> u32 {
    if out.is_null() {
        return NGX_FAIL;
    }
    // SAFETY: `this` is our ParamMap and `out` is writable.
    unsafe {
        match (*this).get_num(n) {
            Some(v) => {
                *out = v;
                NGX_SUCCESS
            }
            None => NGX_FAIL,
        }
    }
}
unsafe extern "C" fn get_uint(this: *mut ParamMap, n: *const c_char, out: *mut u32) -> u32 {
    if out.is_null() {
        return NGX_FAIL;
    }
    // SAFETY: `this` is our ParamMap and `out` is writable.
    unsafe {
        match (*this).get_num(n) {
            Some(v) => {
                *out = v as u32;
                NGX_SUCCESS
            }
            None => NGX_FAIL,
        }
    }
}
unsafe extern "C" fn get_int(this: *mut ParamMap, n: *const c_char, out: *mut i32) -> u32 {
    if out.is_null() {
        return NGX_FAIL;
    }
    // SAFETY: `this` is our ParamMap and `out` is writable.
    unsafe {
        match (*this).get_num(n) {
            Some(v) => {
                *out = v as i32;
                NGX_SUCCESS
            }
            None => NGX_FAIL,
        }
    }
}
unsafe extern "C" fn get_d3d11(
    this: *mut ParamMap,
    n: *const c_char,
    out: *mut *mut c_void,
) -> u32 {
    if out.is_null() {
        return NGX_FAIL;
    }
    // SAFETY: `this` is our ParamMap and `out` is writable.
    unsafe {
        match (*this).get_ptr(n, PtrKind::D3d11) {
            Some(p) => {
                *out = p;
                NGX_SUCCESS
            }
            None => NGX_FAIL,
        }
    }
}
unsafe extern "C" fn get_d3d12(
    this: *mut ParamMap,
    n: *const c_char,
    out: *mut *mut c_void,
) -> u32 {
    if out.is_null() {
        return NGX_FAIL;
    }
    // SAFETY: `this` is our ParamMap and `out` is writable.
    unsafe {
        match (*this).get_ptr(n, PtrKind::D3d12) {
            Some(p) => {
                *out = p;
                NGX_SUCCESS
            }
            None => NGX_FAIL,
        }
    }
}
unsafe extern "C" fn get_void_fn(
    this: *mut ParamMap,
    n: *const c_char,
    out: *mut *mut c_void,
) -> u32 {
    if out.is_null() {
        return NGX_FAIL;
    }
    // SAFETY: `this` is our ParamMap and `out` is writable.
    unsafe {
        match (*this).get_ptr(n, PtrKind::Any) {
            Some(p) => {
                *out = p;
                NGX_SUCCESS
            }
            None => NGX_FAIL,
        }
    }
}
unsafe extern "C" fn reset(this: *mut ParamMap) {
    // SAFETY: `this` is our ParamMap, exclusive under STATE mutex.
    unsafe { (&mut *(*this).store.get()).clear() };
}

static VTABLE: Vtable = Vtable([
    set_ull as *const (),
    set_float as *const (),
    set_double as *const (),
    set_uint as *const (),
    set_int as *const (),
    set_d3d11 as *const (),
    set_d3d12 as *const (),
    set_void as *const (),
    get_ull as *const (),
    get_float as *const (),
    get_double as *const (),
    get_uint as *const (),
    get_int as *const (),
    get_d3d11 as *const (),
    get_d3d12 as *const (),
    get_void_fn as *const (),
    reset as *const (),
]);

struct Params {
    raw: *mut c_void,
    _local: Option<Box<ParamMap>>,
    destroy_fn: Option<PfnDestroy>,
}
// SAFETY: the NGX object is only used under the global STATE mutex.
unsafe impl Send for Params {}

impl Params {
    fn local() -> Self {
        let mut local = ParamMap::new();
        let raw = (&mut *local as *mut ParamMap).cast();
        Self {
            raw,
            _local: Some(local),
            destroy_fn: None,
        }
    }

    fn sdk(raw: *mut c_void, destroy_fn: Option<PfnDestroy>) -> Self {
        Self {
            raw,
            _local: None,
            destroy_fn,
        }
    }

    fn as_raw(&self) -> *mut c_void {
        self.raw
    }

    fn method(&self, index: usize) -> *const () {
        // SAFETY: NVSDK_NGX_Parameter starts with a pointer to its 17-entry vtable.
        unsafe {
            let vtable = *(self.raw as *const *const *const ());
            *vtable.add(index)
        }
    }

    fn set_u(&self, key: &CStr, value: u32) {
        let f: unsafe extern "C" fn(*mut c_void, *const c_char, u32) =
            unsafe { std::mem::transmute(self.method(3)) };
        unsafe { f(self.raw, key.as_ptr(), value) };
    }

    fn set_u64(&self, key: &CStr, value: u64) {
        let f: unsafe extern "C" fn(*mut c_void, *const c_char, u64) =
            unsafe { std::mem::transmute(self.method(0)) };
        unsafe { f(self.raw, key.as_ptr(), value) };
    }

    fn set_f(&self, key: &CStr, value: f32) {
        let f: unsafe extern "C" fn(*mut c_void, *const c_char, f32) =
            unsafe { std::mem::transmute(self.method(1)) };
        unsafe { f(self.raw, key.as_ptr(), value) };
    }

    fn set_ptr(&self, key: &CStr, value: *mut c_void) {
        let f: unsafe extern "C" fn(*mut c_void, *const c_char, *mut c_void) =
            unsafe { std::mem::transmute(self.method(7)) };
        unsafe { f(self.raw, key.as_ptr(), value) };
    }

    fn set_res(&self, key: &CStr, value: &ID3D12Resource) {
        let f: unsafe extern "C" fn(*mut c_void, *const c_char, *mut c_void) =
            unsafe { std::mem::transmute(self.method(6)) };
        unsafe { f(self.raw, key.as_ptr(), value.as_raw()) };
    }

    fn get_u(&self, key: &CStr) -> Option<u32> {
        let f: unsafe extern "C" fn(*mut c_void, *const c_char, *mut u32) -> u32 =
            unsafe { std::mem::transmute(self.method(11)) };
        let mut value = 0;
        (unsafe { f(self.raw, key.as_ptr(), &mut value) } == NGX_SUCCESS).then_some(value)
    }
}

impl Drop for Params {
    fn drop(&mut self) {
        if let Some(destroy) = self.destroy_fn.take()
            && !self.raw.is_null()
        {
            // SAFETY: pointer returned by an NGX allocating API.
            let _ = unsafe { destroy(self.raw) };
        }
    }
}

// ---------------------------------------------------------------------------
// DLL function-pointer types (all __cdecl / standard x64).
// ---------------------------------------------------------------------------

type PfnInit = unsafe extern "C" fn(u64, *const u16, *mut c_void, u32, *const c_void) -> u32;
type PfnPopulate = unsafe extern "C" fn(*mut c_void) -> u32;
type PfnGetParams = unsafe extern "C" fn(*mut *mut c_void) -> u32;
type PfnDestroy = unsafe extern "C" fn(*mut c_void) -> u32;
type PfnCreate = unsafe extern "C" fn(*mut c_void, u32, *mut c_void, *mut *mut c_void) -> u32;
type PfnEvaluate =
    unsafe extern "C" fn(*mut c_void, *const c_void, *mut c_void, *const c_void) -> u32;
type PfnRelease = unsafe extern "C" fn(*mut c_void) -> u32;

// ---------------------------------------------------------------------------
// AnrFg — loaded DLL, output buffers, and reusable command lists.
// ---------------------------------------------------------------------------

struct AnrFg {
    _module: windows_sys::Win32::Foundation::HMODULE,
    evaluate_fn: PfnEvaluate,
    release_fn: PfnRelease,
    params: Params,
    handle: *mut c_void,
    /// Up to 3 generated frames per real frame (multiplier 2..=4).
    out_interps: Vec<ID3D12Resource>,
    out_real: ID3D12Resource,
    fallback_depth: ID3D12Resource,
    fallback_motion: ID3D12Resource,
    lists: Vec<(HostList, u64)>,
    width: u32,
    height: u32,
    scene_format: DXGI_FORMAT,
    swap_format: DXGI_FORMAT,
    last_frame: Option<u64>,
    last_present_at: Option<Instant>,
    ema_interval: Duration,
    fg_count: u32,
}

// SAFETY: D3D12 objects are free-threaded; raw pointers are GPU handles.
unsafe impl Send for AnrFg {}

impl Drop for AnrFg {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            // SAFETY: valid NGX feature handle from CreateFeature.
            let _ = unsafe { (self.release_fn)(self.handle) };
            self.handle = std::ptr::null_mut();
        }
    }
}

enum State {
    Uninit,
    Ready(Box<AnrFg>),
    Failed,
}

static STATE: OnceLock<Mutex<State>> = OnceLock::new();

// Telemetry counters for logs / meter.
static FG_PRESENTED: AtomicU64 = AtomicU64::new(0);
static FG_EVAL_US: AtomicU64 = AtomicU64::new(0);
static FG_DEPTH_REAL: AtomicBool = AtomicBool::new(false);
static FG_MVEC_REAL: AtomicBool = AtomicBool::new(false);

pub(crate) fn status_summary() -> Option<String> {
    if !on() {
        return None;
    }
    let fg = FG_PRESENTED.load(Ordering::Relaxed);
    let depth = if FG_DEPTH_REAL.load(Ordering::Relaxed) {
        "real"
    } else {
        "fallback"
    };
    let mvec = if FG_MVEC_REAL.load(Ordering::Relaxed) {
        "real"
    } else {
        "fallback"
    };
    let us = FG_EVAL_US.load(Ordering::Relaxed);
    Some(format!(
        "ANR FG: {fg} generated, depth={depth}, mvecs={mvec}, last_record={:.2} ms",
        us as f64 / 1000.0
    ))
}

// ---------------------------------------------------------------------------
// Texture helpers.
// ---------------------------------------------------------------------------

fn committed_texture(
    device: &ID3D12Device,
    w: u32,
    h: u32,
    format: DXGI_FORMAT,
    flags: D3D12_RESOURCE_FLAGS,
    state: D3D12_RESOURCE_STATES,
) -> windows::core::Result<ID3D12Resource> {
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Alignment: 0,
        Width: u64::from(w),
        Height: h,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
        Flags: flags,
    };
    let heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    let mut out: Option<ID3D12Resource> = None;
    // SAFETY: valid device and resource description.
    unsafe {
        device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut out)?;
    }
    out.ok_or_else(windows::core::Error::empty)
}

fn is_hdr_format(format: DXGI_FORMAT) -> bool {
    if let Some(forced) = force_hdr() {
        return forced;
    }
    // R16G16B16A16_FLOAT (10) is scRGB HDR (explicitly supported by V.B20).
    // R10G10B10A2_UNORM (24) can be SDR 10-bit or HDR PQ10; default off unless VICTORY_ANR_FG_HDR=1.
    format == DXGI_FORMAT_R16G16B16A16_FLOAT
}

// ---------------------------------------------------------------------------
// Loading and initialisation.
// ---------------------------------------------------------------------------

fn load_and_init(
    host: &Host,
    w: u32,
    h: u32,
    scene_format: DXGI_FORMAT,
    swap_format: DXGI_FORMAT,
) -> Result<AnrFg, String> {
    let path = dll_path().ok_or("VICTORY_ANR_FG_DLL not set")?;
    let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();

    // SAFETY: NUL-terminated path, LOAD_WITH_ALTERED_SEARCH_PATH (0x8).
    let module = unsafe {
        windows_sys::Win32::System::LibraryLoader::LoadLibraryExW(
            wide.as_ptr(),
            std::ptr::null_mut(),
            0x0000_0008,
        )
    };
    if module.is_null() {
        // SAFETY: plain error query.
        let err = unsafe { windows_sys::Win32::Foundation::GetLastError() };
        return Err(format!("cannot load {path} (Win32 error {err})"));
    }

    let get_sym = |name: &CStr| -> Result<*const (), String> {
        // SAFETY: valid module handle and NUL-terminated symbol name.
        let p = unsafe {
            windows_sys::Win32::System::LibraryLoader::GetProcAddress(module, name.as_ptr().cast())
        };
        p.map(|f| f as *const ())
            .ok_or_else(|| format!("{path} has no export {}", name.to_string_lossy()))
    };
    let get_optional_sym = |name: &CStr| -> Option<*const ()> {
        // SAFETY: valid module handle and NUL-terminated symbol name.
        unsafe {
            windows_sys::Win32::System::LibraryLoader::GetProcAddress(module, name.as_ptr().cast())
        }
        .map(|f| f as *const ())
    };

    // SAFETY: signatures match NGX D3D12 exports.
    let init_fn: PfnInit = unsafe { std::mem::transmute(get_sym(c"NVSDK_NGX_D3D12_Init_Ext")?) };
    let populate: Option<PfnPopulate> =
        get_optional_sym(c"NVSDK_NGX_D3D12_PopulateParameters_Impl")
            .map(|p| unsafe { std::mem::transmute(p) });
    let create_fn: PfnCreate =
        unsafe { std::mem::transmute(get_sym(c"NVSDK_NGX_D3D12_CreateFeature")?) };
    let evaluate_fn: PfnEvaluate =
        unsafe { std::mem::transmute(get_sym(c"NVSDK_NGX_D3D12_EvaluateFeature")?) };
    let release_fn: PfnRelease =
        unsafe { std::mem::transmute(get_sym(c"NVSDK_NGX_D3D12_ReleaseFeature")?) };

    tracing::info!(%path, "ANR FG: DLL loaded");

    let tmp: Vec<u16> = std::env::temp_dir()
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    // SAFETY: valid device pointer and temp path.
    let r = unsafe {
        init_fn(
            1,
            tmp.as_ptr(),
            host.device.as_raw(),
            NGX_VERSION_API,
            std::ptr::null(),
        )
    };
    if !ngx_ok(r) {
        return Err(format!("ANR FG Init_Ext failed: 0x{r:08x}"));
    }

    let destroy: Option<PfnDestroy> = get_optional_sym(c"NVSDK_NGX_D3D12_DestroyParameters")
        .map(|p| unsafe { std::mem::transmute(p) });
    let mut params = None;
    for (sym, use_destroy) in [
        (c"NVSDK_NGX_D3D12_GetCapabilityParameters", true),
        (c"NVSDK_NGX_D3D12_AllocateParameters", true),
        (c"NVSDK_NGX_D3D12_GetParameters", false),
    ] {
        if params.is_some() {
            break;
        }
        if let Some(get) = get_optional_sym(sym) {
            let get: PfnGetParams = unsafe { std::mem::transmute(get) };
            let mut raw = std::ptr::null_mut();
            // SAFETY: NGX initialized, `raw` is writable.
            let r = unsafe { get(&mut raw) };
            if ngx_ok(r) && !raw.is_null() {
                params = Some(Params::sdk(raw, if use_destroy { destroy } else { None }));
            }
        }
    }
    let params = params.unwrap_or_else(Params::local);
    if let Some(pop) = populate {
        // SAFETY: valid NVSDK_NGX_Parameter interface.
        let _ = unsafe { pop(params.as_raw()) };
    }
    let max_count = params.get_u(D_MAX).unwrap_or(1).max(1);
    let wanted_fg = (multiplier() - 1).min(max_count);
    tracing::info!(max_count, fg_count = wanted_fg, "ANR FG: populated parameters");

    let device = &host.device;
    let mut out_interps = Vec::with_capacity(wanted_fg as usize);
    for idx in 0..wanted_fg {
        let tex = committed_texture(
            device,
            w,
            h,
            scene_format,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        )
        .map_err(|e| format!("output interp {idx}: {e}"))?;
        out_interps.push(tex);
    }
    let out_real = committed_texture(
        device,
        w,
        h,
        scene_format,
        D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
    )
    .map_err(|e| format!("output real: {e}"))?;
    let fallback_depth = committed_texture(
        device,
        w,
        h,
        DXGI_FORMAT_R32_FLOAT,
        D3D12_RESOURCE_FLAG_NONE,
        D3D12_RESOURCE_STATE_COPY_DEST,
    )
    .map_err(|e| format!("fallback depth: {e}"))?;
    let fallback_motion = committed_texture(
        device,
        w,
        h,
        DXGI_FORMAT_R16G16_FLOAT,
        D3D12_RESOURCE_FLAG_NONE,
        D3D12_RESOURCE_STATE_COPY_DEST,
    )
    .map_err(|e| format!("fallback motion: {e}"))?;

    params.set_u(P_NODE, 1);
    params.set_u(P_VIS, 1);
    params.set_u(P_WIDTH, w);
    params.set_u(P_HEIGHT, h);
    params.set_u(D_WIDTH, w);
    params.set_u(D_HEIGHT, h);
    params.set_u(D_FMT, scene_format.0 as u32);
    params.set_u(D_IWIDTH, w);
    params.set_u(D_IHEIGHT, h);
    params.set_u(D_DYNRES, 0);

    let list = host.new_list().map_err(|e| format!("list for create: {e}"))?;
    let mut handle: *mut c_void = std::ptr::null_mut();
    // SAFETY: open command list and initialized NGX parameter map.
    let r = unsafe {
        create_fn(
            list.list.as_raw(),
            NGX_FEATURE_FG,
            params.as_raw(),
            &mut handle,
        )
    };
    list.close();
    host.execute(&[&list]);

    if !ngx_ok(r) || handle.is_null() {
        return Err(format!("ANR FG CreateFeature failed: 0x{r:08x}"));
    }
    tracing::info!(
        w,
        h,
        scene_format = scene_format.0,
        swap_format = swap_format.0,
        pace = pace_on(),
        multiplier = wanted_fg + 1,
        "ANR FG: feature created"
    );

    Ok(AnrFg {
        _module: module,
        evaluate_fn,
        release_fn,
        params,
        handle,
        out_interps,
        out_real,
        fallback_depth,
        fallback_motion,
        lists: Vec::new(),
        width: w,
        height: h,
        scene_format,
        swap_format,
        last_frame: None,
        last_present_at: None,
        ema_interval: Duration::from_millis(33),
        fg_count: wanted_fg,
    })
}

// ---------------------------------------------------------------------------
// Async half-interval frame pacer (zero CPU wait on the title's thread).
// ---------------------------------------------------------------------------

struct PacedReal {
    tex: ID3D12Resource,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    due_at: Instant,
    ticket: u64,
    list: Option<HostList>,
}
// SAFETY: D3D12 objects are free-threaded; HostList is Send.
unsafe impl Send for PacedReal {}

struct PacerState {
    pending: Option<PacedReal>,
    next_ticket: u64,
    staged_pool: Vec<ID3D12Resource>,
    lists: Vec<(HostList, u64)>,
}
// SAFETY: D3D12 resources and HostList COM handles are free-threaded.
unsafe impl Send for PacerState {}

static PACER: OnceLock<(Mutex<PacerState>, Condvar)> = OnceLock::new();

fn pacer() -> &'static (Mutex<PacerState>, Condvar) {
    PACER.get_or_init(|| {
        let pair = (
            Mutex::new(PacerState {
                pending: None,
                next_ticket: 1,
                staged_pool: Vec::new(),
                lists: Vec::new(),
            }),
            Condvar::new(),
        );
        std::thread::Builder::new()
            .name("anr-fg-pace".into())
            .spawn(pacer_thread)
            .expect("spawn anr-fg-pace");
        pair
    })
}

fn pacer_thread() {
    let (lock, cv) = pacer();
    loop {
        let (ticket, wait) = {
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            while st.pending.is_none() {
                st = cv.wait(st).unwrap_or_else(|e| e.into_inner());
            }
            let due = st.pending.as_ref().unwrap().due_at;
            let now = Instant::now();
            if now < due {
                let ticket = st.pending.as_ref().unwrap().ticket;
                let (new_st, _) = cv
                    .wait_timeout(st, due - now)
                    .unwrap_or_else(|e| e.into_inner());
                st = new_st;
                if st.pending.as_ref().is_none_or(|p| p.ticket != ticket) {
                    continue;
                }
                if Instant::now() < st.pending.as_ref().unwrap().due_at {
                    continue;
                }
            }
            let p = st.pending.take().unwrap();
            (p, 0u64)
        };
        let _ = wait;
        if let Some(host) = host::host() {
            present_staged_real(host, ticket);
        }
    }
}

fn present_staged_real(host: &Host, mut paced: PacedReal) {
    let Some(mut presenter) = host.lock_presenter() else {
        return;
    };
    let Some(p) = presenter.as_mut() else {
        return;
    };
    if (p.width, p.height, p.format) != (paced.width, paced.height, paced.format) {
        return;
    }
    let copy = match paced.list.take() {
        Some(l) => l,
        None => match host.new_list() {
            Ok(l) => {
                l.close();
                l
            }
            Err(_) => return,
        },
    };
    // SAFETY: valid swap chain and live staged texture.
    unsafe {
        let index = p.swap_chain.GetCurrentBackBufferIndex();
        let Ok(back) = p.swap_chain.GetBuffer::<ID3D12Resource>(index) else {
            return;
        };
        copy.reset();
        copy.keep(&paced.tex);
        copy.keep(&back);
        copy.list.ResourceBarrier(&[host::transition(
            &back,
            D3D12_RESOURCE_STATE_PRESENT,
            D3D12_RESOURCE_STATE_COPY_DEST,
        )]);
        copy.list.CopyResource(&back, &paced.tex);
        copy.list.ResourceBarrier(&[host::transition(
            &back,
            D3D12_RESOURCE_STATE_COPY_DEST,
            D3D12_RESOURCE_STATE_PRESENT,
        )]);
        copy.close();
        let flown = if host::late_free_present() {
            host.execute_own(&copy)
        } else {
            host.execute(&[&copy]);
            0
        };
        let _ = p.swap_chain.Present(0, DXGI_PRESENT(0));
        drop(presenter);

        // Return staged texture and command list to the pacer pool for reuse.
        let (lock, _) = pacer();
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        if st.staged_pool.len() < 4 {
            st.staged_pool.push(paced.tex);
        }
        st.lists.push((copy, flown));
    }
}

/// Flushes any previously scheduled real frame BEFORE `Host::present_planes`
/// locks the presenter for the next frame. Guarantees strict chronological
/// order (`interp(N-1,N)` -> `real(N)` -> `interp(N,N+1)`) and zero deadlock.
pub(crate) fn flush_paced_real(host: &Host) {
    if !on() || !pace_on() {
        return;
    }
    let pending = {
        let (lock, cv) = pacer();
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        let taken = st.pending.take();
        if taken.is_some() {
            cv.notify_one();
        }
        taken
    };
    if let Some(paced) = pending {
        present_staged_real(host, paced);
    }
}

/// Acquires a reusable `COPY_DEST` staging texture of `(w, h, format)` for
/// handing off the real frame to `anr-fg-pace`.
pub(crate) fn acquire_staged_real(
    host: &Host,
    w: u32,
    h: u32,
    format: DXGI_FORMAT,
) -> Option<ID3D12Resource> {
    let (lock, _) = pacer();
    let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
    let pos = st.staged_pool.iter().position(|tex| {
        // SAFETY: live resource.
        let d = unsafe { tex.GetDesc() };
        d.Width as u32 == w && d.Height == h && d.Format == format
    });
    if let Some(idx) = pos {
        return Some(st.staged_pool.swap_remove(idx));
    }
    committed_texture(
        &host.device,
        w,
        h,
        format,
        D3D12_RESOURCE_FLAG_NONE,
        D3D12_RESOURCE_STATE_COMMON,
    )
    .ok()
}

/// Schedules `staged` (already in `COPY_SOURCE` state on the GPU queue) to be
/// presented by `anr-fg-pace` at `due_at`.
pub(crate) fn schedule_paced_real(
    host: &Host,
    tex: ID3D12Resource,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    due_at: Instant,
) {
    let (lock, cv) = pacer();
    let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
    let finished = host::finished();
    let list = st
        .lists
        .iter()
        .position(|(_, flown)| *flown <= finished)
        .map(|i| st.lists.swap_remove(i).0)
        .or_else(|| {
            let l = host.new_list().ok()?;
            l.close();
            Some(l)
        });
    let ticket = st.next_ticket;
    st.next_ticket += 1;
    st.pending = Some(PacedReal {
        tex,
        width,
        height,
        format,
        due_at,
        ticket,
        list,
    });
    cv.notify_one();
}

// ---------------------------------------------------------------------------
// Per-frame evaluation + interpolated present.
// ---------------------------------------------------------------------------

/// What `present_before` tells `Host::present_planes` to do with the real frame.
pub(crate) enum FgOutcome {
    /// FG did not run or `VICTORY_ANR_FG_SHOW=0`; present the real frame normally.
    Normal,
    /// FG presented an interpolated frame now; `pace_due` is `Some(Instant)` if
    /// `Host::present_planes` should stage the real frame for async presentation
    /// at `due` instead of calling `Present(0, 0)` synchronously back-to-back.
    Presented { pace_due: Option<Instant> },
}

/// Input arguments for `present_before`.
pub(crate) struct PresentArgs<'a> {
    pub(crate) host: &'a Host,
    pub(crate) swap_chain: &'a IDXGISwapChain3,
    pub(crate) composer: Option<&'a mut crate::compose::Composer>,
    pub(crate) texture: &'a ID3D12Resource,
    pub(crate) state: u32,
    pub(crate) overlay: Option<(&'a ID3D12Resource, D3D12_RESOURCE_STATES, DXGI_FORMAT, DXGI_FORMAT)>,
    pub(crate) size: (u32, u32),
    pub(crate) scene_format: DXGI_FORMAT,
    pub(crate) swap_format: DXGI_FORMAT,
    pub(crate) frame: u64,
    pub(crate) can_pace: bool,
}

impl AnrFg {
    fn acquire_list(&mut self, host: &Host) -> Option<usize> {
        let finished = host::finished();
        if let Some(i) = self.lists.iter().position(|(_, flown)| *flown <= finished) {
            return Some(i);
        }
        let list = host.new_list().ok()?;
        list.close();
        self.lists.push((list, 0));
        Some(self.lists.len() - 1)
    }

    fn run_and_present(&mut self, mut args: PresentArgs<'_>) -> FgOutcome {
        let _span = crate::timeline::span("ANR FG");
        let t0 = Instant::now();

        let real_dt = self
            .last_present_at
            .map(|prev| t0.saturating_duration_since(prev))
            .filter(|dt| *dt >= Duration::from_millis(4) && *dt <= Duration::from_millis(250));
        self.last_present_at = Some(t0);
        if let Some(dt) = real_dt {
            // Smooth EMA of real frame interval for half-interval pacing.
            let ema_us =
                (self.ema_interval.as_micros() as f64 * 0.8) + (dt.as_micros() as f64 * 0.2);
            self.ema_interval = Duration::from_micros(ema_us.round() as u64);
        }

        let is_reset = self.last_frame.is_none_or(|prev| args.frame != prev + 1);
        self.last_frame = Some(args.frame);

        // Snapshot latest captured real Depth & Motion Vectors (if recent).
        let epoch = PRESENT_EPOCH.load(Ordering::Relaxed);
        let (depth_res, depth_size, has_real_depth, mvec_res, mvec_size, has_real_mvecs) = {
            let bank = capture_bank().lock().unwrap_or_else(|e| e.into_inner());
            let d = bank
                .depth
                .tex
                .as_ref()
                .filter(|_| epoch.saturating_sub(bank.depth.frame_captured) <= 2)
                .cloned();
            let m = bank
                .mvecs
                .tex
                .as_ref()
                .filter(|_| epoch.saturating_sub(bank.mvecs.frame_captured) <= 2)
                .cloned();
            (
                d.clone().unwrap_or_else(|| self.fallback_depth.clone()),
                if d.is_some() {
                    (bank.depth.width, bank.depth.height)
                } else {
                    (self.width, self.height)
                },
                d.is_some(),
                m.clone().unwrap_or_else(|| self.fallback_motion.clone()),
                if m.is_some() {
                    (bank.mvecs.width, bank.mvecs.height)
                } else {
                    (self.width, self.height)
                },
                m.is_some(),
            )
        };
        FG_DEPTH_REAL.store(has_real_depth, Ordering::Relaxed);
        FG_MVEC_REAL.store(has_real_mvecs, Ordering::Relaxed);

        let w = self.width;
        let h = self.height;
        let internal_size = if has_real_mvecs {
            mvec_size
        } else if has_real_depth {
            depth_size
        } else {
            (w, h)
        };
        let mv_scale = mvec_scale_override()
            .unwrap_or([internal_size.0 as f32, internal_size.1 as f32]);
        let hdr = is_hdr_format(self.scene_format);

        let state = D3D12_RESOURCE_STATES(args.state as i32);
        let back_target = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;
        let show_frame = show();
        let fg_count = self.fg_count;

        for idx in 1..=fg_count {
            let out_interp = self.out_interps[(idx - 1) as usize].clone();
            {
                let p = &self.params;
                p.set_u(P_WIDTH, w);
                p.set_u(P_HEIGHT, h);
                p.set_u(D_WIDTH, w);
                p.set_u(D_HEIGHT, h);
                p.set_u(D_IWIDTH, internal_size.0);
                p.set_u(D_IHEIGHT, internal_size.1);
                p.set_u(D_FMT, self.scene_format.0 as u32);
                p.set_u(D_RESET, u32::from(is_reset && idx == 1));
                p.set_u(D_COUNT, fg_count);
                p.set_u(D_INDEX, idx);
                p.set_u64(D_FRAME_ID, args.frame);
                p.set_u(D_NOT_RENDERING, 0);
                p.set_u(D_EVAL_FLAGS, 0);
                p.set_u(D_UI_RECOMPOSITION, 0);
                p.set_u(D_MENU_DETECTION, 0);
                p.set_u(D_COLOR_HDR, u32::from(hdr));
                p.set_u(D_CAMERA_MOTION, u32::from(has_real_mvecs));
                p.set_u(D_ORTHO, 0);
                p.set_u(D_MVEC_DILATED, 0);
                p.set_u(D_MVEC_JITTERED, 0);
                p.set_f(D_MVEC_INVALID, f32::MAX);
                p.set_f(D_JITTER_X, 0.0);
                p.set_f(D_JITTER_Y, 0.0);

                // Verified from `ambient.rs`: near=0.1, tan_y=0.45 => FOV ≈ 0.846 rad, reversed-Z.
                p.set_f(D_NEAR, 0.1);
                p.set_f(D_FAR, 1000.0);
                p.set_f(D_FOV, 2.0 * 0.45f32.atan());
                p.set_f(D_ASPECT, w as f32 / h as f32);
                p.set_u(D_DEPINV, u32::from(has_real_depth));
                p.set_f(D_MVSCALEX, mv_scale[0]);
                p.set_f(D_MVSCALEY, mv_scale[1]);

                p.set_res(D_BACK, args.texture);
                p.set_res(D_DEPTH, &depth_res);
                p.set_res(D_MVECS, &mvec_res);
                p.set_res(D_OUT_INTERP, &out_interp);
                p.set_res(D_OUT_REAL, &self.out_real);
                if args.overlay.is_some() {
                    // Series S two-plane mode: `args.texture` IS the HUD-less scene!
                    p.set_res(D_HUDLESS, args.texture);
                } else {
                    p.set_ptr(D_HUDLESS, std::ptr::null_mut());
                }
                p.set_ptr(D_UI, std::ptr::null_mut());
            }

            let Some(slot) = self.acquire_list(args.host) else {
                return FgOutcome::Normal;
            };

            let back = if show_frame {
                // SAFETY: valid swap chain.
                unsafe {
                    let index = args.swap_chain.GetCurrentBackBufferIndex();
                    args.swap_chain.GetBuffer::<ID3D12Resource>(index).ok()
                }
            } else {
                None
            };

            let list = &self.lists[slot].0;
            list.reset();
            list.keep(args.texture);
            list.keep(&depth_res);
            list.keep(&mvec_res);
            list.keep(&out_interp);
            if let Some(ref b) = back {
                list.keep(b);
            }
            if let Some((over, _, _, _)) = args.overlay {
                list.keep(over);
            }

            if state != back_target {
                // SAFETY: open command list, live texture.
                unsafe {
                    list.list
                        .ResourceBarrier(&[host::transition(args.texture, state, back_target)]);
                }
            }

            // SAFETY: open command list, valid NGX handle and parameter map.
            let r = unsafe {
                (self.evaluate_fn)(
                    list.list.as_raw(),
                    self.handle,
                    self.params.as_raw(),
                    std::ptr::null(),
                )
            };

            if !ngx_ok(r) {
                tracing::warn!(
                    result = format_args!("0x{r:08x}"),
                    "ANR FG EvaluateFeature failed"
                );
                if state != back_target {
                    // SAFETY: open command list, live texture.
                    unsafe {
                        list.list
                            .ResourceBarrier(&[host::transition(args.texture, back_target, state)]);
                    }
                }
                list.close();
                if host::late_free_present() {
                    self.lists[slot].1 = args.host.execute_own(list);
                } else {
                    args.host.execute(&[list]);
                    self.lists[slot].1 = 0;
                }
                return FgOutcome::Normal;
            }

            if let Some(ref b) = back {
                let mut composed = false;
                if let (Some((over, over_state, base_fmt, over_fmt)), Some(composer)) =
                    (args.overlay, args.composer.as_deref_mut())
                {
                    // Series S two-plane mode: composite crisp UI `over` on top
                    // of `out_interp` directly into the swapchain backbuffer.
                    // SAFETY: open command list, live resources.
                    unsafe {
                        let mut pre = Vec::with_capacity(4);
                        if state != back_target {
                            pre.push(host::transition(args.texture, back_target, state));
                        }
                        pre.push(host::transition(
                            &out_interp,
                            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                            D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                        ));
                        if over_state != D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE {
                            pre.push(host::transition(
                                over,
                                over_state,
                                D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                            ));
                        }
                        pre.push(host::transition(
                            b,
                            D3D12_RESOURCE_STATE_PRESENT,
                            D3D12_RESOURCE_STATE_RENDER_TARGET,
                        ));
                        list.list.ResourceBarrier(&pre);
                    }
                    if composer
                        .record(
                            args.host,
                            slot + 8,
                            &list.list,
                            [(&out_interp, base_fmt), (over, over_fmt)],
                            b,
                            (w, h),
                        )
                        .is_ok()
                    {
                        composed = true;
                        // SAFETY: open command list, live resources.
                        unsafe {
                            let mut post = Vec::with_capacity(3);
                            post.push(host::transition(
                                &out_interp,
                                D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                            ));
                            if over_state != D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE {
                                post.push(host::transition(
                                    over,
                                    D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                                    over_state,
                                ));
                            }
                            post.push(host::transition(
                                b,
                                D3D12_RESOURCE_STATE_RENDER_TARGET,
                                D3D12_RESOURCE_STATE_PRESENT,
                            ));
                            list.list.ResourceBarrier(&post);
                        }
                    } else {
                        // Fallback if composer fails: return out_interp & over to UAV / over_state.
                        // SAFETY: open command list, live resources.
                        unsafe {
                            let mut fix = Vec::with_capacity(3);
                            fix.push(host::transition(
                                &out_interp,
                                D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                            ));
                            if over_state != D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE {
                                fix.push(host::transition(
                                    over,
                                    D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                                    over_state,
                                ));
                            }
                            fix.push(host::transition(
                                b,
                                D3D12_RESOURCE_STATE_RENDER_TARGET,
                                D3D12_RESOURCE_STATE_PRESENT,
                            ));
                            list.list.ResourceBarrier(&fix);
                        }
                    }
                }
                if !composed {
                    // 1-plane path (or composer fallback): straight CopyResource.
                    // SAFETY: open command list, live resources.
                    unsafe {
                        let mut pre = Vec::with_capacity(3);
                        if state != back_target && args.overlay.is_none() {
                            pre.push(host::transition(args.texture, back_target, state));
                        }
                        pre.push(host::transition(
                            &out_interp,
                            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                            D3D12_RESOURCE_STATE_COPY_SOURCE,
                        ));
                        pre.push(host::transition(
                            b,
                            D3D12_RESOURCE_STATE_PRESENT,
                            D3D12_RESOURCE_STATE_COPY_DEST,
                        ));
                        list.list.ResourceBarrier(&pre);
                        list.list.CopyResource(b, &out_interp);
                        list.list.ResourceBarrier(&[
                            host::transition(
                                &out_interp,
                                D3D12_RESOURCE_STATE_COPY_SOURCE,
                                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                            ),
                            host::transition(
                                b,
                                D3D12_RESOURCE_STATE_COPY_DEST,
                                D3D12_RESOURCE_STATE_PRESENT,
                            ),
                        ]);
                    }
                }
            } else if state != back_target {
                // Measure-only path (`SHOW=0`).
                // SAFETY: open command list, live texture.
                unsafe {
                    list.list
                        .ResourceBarrier(&[host::transition(args.texture, back_target, state)]);
                }
            }

            list.close();
            if host::late_free_present() {
                self.lists[slot].1 = args.host.execute_own(list);
            } else {
                args.host.execute(&[list]);
                self.lists[slot].1 = 0;
            }

            if back.is_some() {
                // SAFETY: swap_chain is valid and the copy was submitted on host.queue.
                let status = unsafe { args.swap_chain.Present(0, DXGI_PRESENT(0)) };
                if status.is_ok() {
                    FG_PRESENTED.fetch_add(1, Ordering::Relaxed);
                }
            }
        }

        FG_EVAL_US.store(t0.elapsed().as_micros() as u64, Ordering::Relaxed);

        if !show_frame {
            return FgOutcome::Normal;
        }

        let delay = self.ema_interval.mul_f64(0.48);
        note_present_epoch();
        let pace_due = (args.can_pace && pace_on()).then_some(t0 + delay);
        FgOutcome::Presented { pace_due }
    }
}

// ---------------------------------------------------------------------------
// Public entry point, called from Host::present_planes.
// ---------------------------------------------------------------------------

pub(crate) fn present_before(args: PresentArgs<'_>) -> FgOutcome {
    if !on() {
        return FgOutcome::Normal;
    }
    let guard = STATE.get_or_init(|| Mutex::new(State::Uninit));
    let mut lock = guard.lock().unwrap_or_else(|e| e.into_inner());

    let (width, height) = args.size;
    let needs_init = match &*lock {
        State::Uninit => true,
        State::Failed => return FgOutcome::Normal,
        State::Ready(fg) => {
            fg.width != width
                || fg.height != height
                || fg.scene_format != args.scene_format
                || fg.swap_format != args.swap_format
        }
    };

    if needs_init {
        *lock = State::Uninit;
        match load_and_init(args.host, width, height, args.scene_format, args.swap_format) {
            Ok(fg) => *lock = State::Ready(Box::new(fg)),
            Err(e) => {
                tracing::warn!(error = %e, "ANR FG not available; disabled for this run");
                *lock = State::Failed;
                return FgOutcome::Normal;
            }
        }
    }

    let State::Ready(fg) = &mut *lock else {
        return FgOutcome::Normal;
    };

    fg.run_and_present(args)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn param_map_vtable_round_trips() {
        let mut p = ParamMap::new();
        let raw: *mut ParamMap = &mut *p;
        unsafe {
            let vt = &(*(*raw).vtable).0;
            let set_uint_fn: unsafe extern "C" fn(*mut ParamMap, *const c_char, u32) =
                std::mem::transmute(vt[3]);
            let set_float_fn: unsafe extern "C" fn(*mut ParamMap, *const c_char, f32) =
                std::mem::transmute(vt[1]);
            let set_void_fn: unsafe extern "C" fn(*mut ParamMap, *const c_char, *mut c_void) =
                std::mem::transmute(vt[7]);
            let get_uint_fn: unsafe extern "C" fn(*mut ParamMap, *const c_char, *mut u32) -> u32 =
                std::mem::transmute(vt[11]);
            let get_float_fn: unsafe extern "C" fn(*mut ParamMap, *const c_char, *mut f32) -> u32 =
                std::mem::transmute(vt[9]);
            let get_void_fn_ptr: unsafe extern "C" fn(
                *mut ParamMap,
                *const c_char,
                *mut *mut c_void,
            ) -> u32 = std::mem::transmute(vt[15]);
            let get_ull_fn: unsafe extern "C" fn(*mut ParamMap, *const c_char, *mut u64) -> u32 =
                std::mem::transmute(vt[8]);
            let reset_fn: unsafe extern "C" fn(*mut ParamMap) = std::mem::transmute(vt[16]);

            set_uint_fn(raw, D_WIDTH.as_ptr(), 1920);
            set_float_fn(raw, D_FOV.as_ptr(), 1.25);
            let sentinel = 0x1234_5678usize as *mut c_void;
            set_void_fn(raw, D_BACK.as_ptr(), sentinel);

            let mut u = 0u32;
            let mut f = 0.0f32;
            let mut ptr: *mut c_void = std::ptr::null_mut();
            let mut ull = 0u64;
            assert_eq!(get_uint_fn(raw, D_WIDTH.as_ptr(), &mut u), NGX_SUCCESS);
            assert_eq!(u, 1920);
            assert_eq!(get_float_fn(raw, D_FOV.as_ptr(), &mut f), NGX_SUCCESS);
            assert!((f - 1.25).abs() < 1e-6);
            assert_eq!(
                get_void_fn_ptr(raw, D_BACK.as_ptr(), &mut ptr),
                NGX_SUCCESS
            );
            assert_eq!(ptr, sentinel);
            assert_eq!(get_ull_fn(raw, D_BACK.as_ptr(), &mut ull), NGX_SUCCESS);
            assert_eq!(ull, 0x1234_5678);
            assert_eq!(get_uint_fn(raw, c"Missing".as_ptr(), &mut u), NGX_FAIL);

            reset_fn(raw);
            assert_eq!(get_uint_fn(raw, D_WIDTH.as_ptr(), &mut u), NGX_FAIL);
        }
    }

    #[test]
    fn shader_role_recognizes_temporal_and_fspx_names() {
        let taa = shader_role(b"\x00\x01CS_TAA_Resolve_abc123\x00").unwrap();
        assert!(taa.temporal_hint);
        assert_eq!(taa.name, "CS_TAA_Resolve_abc123");

        let fspx = shader_role(b"1234FSPX5678").unwrap();
        assert!(fspx.temporal_hint);
        assert_eq!(fspx.name, "FSPX");

        assert!(shader_role(b"CS_ShadowBlur_1234").is_none());
    }
}
