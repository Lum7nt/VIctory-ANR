//! Apex Neural Rendering frame generation, loaded from a user-supplied DLL.
//!
//! `VICTORY_ANR_FG=1` with `VICTORY_ANR_FG_DLL=<path to nvngx_dlssg.dll>`
//! loads the DLL as an NGX provider and runs `EvaluateFeature` each frame,
//! presenting an interpolated frame before the real one. Off by default.
//!
//! The DLL is loaded with `LOAD_WITH_ALTERED_SEARCH_PATH` so its sibling
//! files (the model weights beside it) are found.
//!
//! For the initial test, fallback depth (zeroed R32_FLOAT) and fallback
//! motion vectors (zeroed R16G16_FLOAT) are used: the DLL interpolates
//! without motion compensation, enough to measure cost and compatibility.
//! `VICTORY_ANR_FG_SHOW=1` (on by default when FG is on) presents the
//! interpolated frame; `VICTORY_ANR_FG_SHOW=0` only measures GPU time.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::cell::UnsafeCell;
use std::collections::HashMap;
use std::ffi::{CStr, c_char, c_void};
use std::os::windows::ffi::OsStrExt;
use std::sync::{Mutex, OnceLock};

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
// NVSDK_NGX_Parameter — a C++ vtable the DLL calls through.
//
// 17 pure-virtual methods, no virtual destructor. The layout matches MSVC
// x64: the struct starts with a single pointer to a 17-entry vtable.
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
        // and treats the result as the interface pointer. Preserve ordinary
        // integer parameters, with a pointer-valued fallback for that ABI.
        let key = unsafe { CStr::from_ptr(name) }.to_bytes();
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
            Val::Ptr(p, stored) if kind == PtrKind::Any || *stored == PtrKind::Any || *stored == kind => Some(*p),
            Val::Ptr(_, _) => None,
            Val::Num(_) => None,
        }
    }
    fn set_u(&self, key: &CStr, v: u32) {
        self.set_num(key.as_ptr(), f64::from(v));
    }
    fn set_f(&self, key: &CStr, v: f32) {
        self.set_num(key.as_ptr(), f64::from(v));
    }
    fn set_res(&self, key: &CStr, r: &ID3D12Resource) {
        self.set_ptr(key.as_ptr(), r.as_raw());
    }
    fn get_u(&self, key: &CStr) -> Option<u32> {
        self.get_num(key.as_ptr()).map(|v| v as u32)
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
        let value = (*this).get_ull_value(n);
        match value {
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
        let value = (*this).get_num(n);
        match value {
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
        let value = (*this).get_num(n);
        match value {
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
        let value = (*this).get_num(n);
        match value {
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
        let value = (*this).get_num(n);
        match value {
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
        let key = if n.is_null() { "<null>".into() } else { unsafe { CStr::from_ptr(n) }.to_string_lossy().into_owned() };
        tracing::warn!(key, "ANR FG NGX D3D11 pointer lookup has null output");
        return NGX_FAIL;
    }
    // SAFETY: `this` is our ParamMap and `out` is writable.
    unsafe {
        let value = (*this).get_ptr(n, PtrKind::D3d11);
        match value {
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
        let value = (*this).get_ptr(n, PtrKind::D3d12);
        match value {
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
        let value = (*this).get_ptr(n, PtrKind::Any);
        match value {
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

/// A parameter interface returned by NGX, or the local compatibility map for
/// providers that do not expose NGX's parameter allocation exports.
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
        Self { raw, _local: Some(local), destroy_fn: None }
    }

    fn sdk(raw: *mut c_void, destroy_fn: Option<PfnDestroy>) -> Self {
        Self { raw, _local: None, destroy_fn }
    }

    fn as_raw(&self) -> *mut c_void {
        self.raw
    }

    fn method(&self, index: usize) -> *const () {
        // SAFETY: NGX parameter interfaces and our local map both start with
        // a pointer to the documented 17-entry NVSDK_NGX_Parameter vtable.
        unsafe {
            let vtable = *(self.raw as *const *const *const ());
            *vtable.add(index)
        }
    }

    fn set_u(&self, key: &CStr, value: u32) {
        let f: unsafe extern "C" fn(*mut c_void, *const c_char, u32) =
            unsafe { std::mem::transmute(self.method(3)) };
        // SAFETY: vtable slot 3 is Set(unsigned int).
        unsafe { f(self.raw, key.as_ptr(), value) };
    }

    fn set_u64(&self, key: &CStr, value: u64) {
        let f: unsafe extern "C" fn(*mut c_void, *const c_char, u64) =
            unsafe { std::mem::transmute(self.method(0)) };
        // SAFETY: vtable slot 0 is Set(unsigned long long).
        unsafe { f(self.raw, key.as_ptr(), value) };
    }

    fn set_f(&self, key: &CStr, value: f32) {
        let f: unsafe extern "C" fn(*mut c_void, *const c_char, f32) =
            unsafe { std::mem::transmute(self.method(1)) };
        // SAFETY: vtable slot 1 is Set(float).
        unsafe { f(self.raw, key.as_ptr(), value) };
    }

    fn set_ptr(&self, key: &CStr, value: *mut c_void) {
        let f: unsafe extern "C" fn(*mut c_void, *const c_char, *mut c_void) =
            unsafe { std::mem::transmute(self.method(7)) };
        // SAFETY: vtable slot 7 is Set(void*).
        unsafe { f(self.raw, key.as_ptr(), value) };
    }

    fn set_res(&self, key: &CStr, value: &ID3D12Resource) {
        let f: unsafe extern "C" fn(*mut c_void, *const c_char, *mut c_void) =
            unsafe { std::mem::transmute(self.method(6)) };
        // SAFETY: vtable slot 6 is Set(ID3D12Resource*).
        unsafe { f(self.raw, key.as_ptr(), value.as_raw()) };
    }

    fn get_u(&self, key: &CStr) -> Option<u32> {
        let f: unsafe extern "C" fn(*mut c_void, *const c_char, *mut u32) -> u32 =
            unsafe { std::mem::transmute(self.method(11)) };
        let mut value = 0;
        // SAFETY: vtable slot 11 is Get(unsigned int).
        (unsafe { f(self.raw, key.as_ptr(), &mut value) } == NGX_SUCCESS).then_some(value)
    }
}

impl Drop for Params {
    fn drop(&mut self) {
        if let Some(destroy) = self.destroy_fn.take() {
            if !self.raw.is_null() {
                // SAFETY: this pointer was returned by an NGX allocating API.
                let _ = unsafe { destroy(self.raw) };
            }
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
type PfnEvaluate = unsafe extern "C" fn(*mut c_void, *const c_void, *mut c_void, *const c_void) -> u32;
type PfnRelease = unsafe extern "C" fn(*mut c_void) -> u32;

// ---------------------------------------------------------------------------
// AnrFg — the loaded DLL and its reusable GPU resources and command lists.
// ---------------------------------------------------------------------------

struct AnrFg {
    _module: windows_sys::Win32::Foundation::HMODULE,
    evaluate_fn: PfnEvaluate,
    release_fn: PfnRelease,
    params: Params,
    handle: *mut c_void,
    out_interp: ID3D12Resource,
    out_real: ID3D12Resource,
    depth: ID3D12Resource,
    motion: ID3D12Resource,
    /// Reusable command lists paired with their last flight number (for
    /// zero-alloc async submission under `late_free_present()`).
    lists: Vec<(HostList, u64)>,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    last_frame: Option<u64>,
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

/// Whether ANR FG is asked for (`VICTORY_ANR_FG=1`, or its phase of `VICTORY_AB`).
pub(crate) fn on() -> bool {
    #[cfg(feature = "diagnostics")]
    if let Some(on) = crate::ab::pick("VICTORY_ANR_FG") {
        return on;
    }
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_ANR_FG"))
}

/// Whether the interpolated frame is shown (`VICTORY_ANR_FG_SHOW`; on by
/// default when FG is on, `=0` only measures GPU time).
fn show() -> bool {
    static SHOW: OnceLock<bool> = OnceLock::new();
    *SHOW.get_or_init(|| std::env::var_os("VICTORY_ANR_FG_SHOW").is_none_or(|v| v != "0"))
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

/// The number of swap chain buffers (3 when ANR FG may run, 2 otherwise).
pub(crate) fn buffers() -> u32 {
    #[cfg(feature = "diagnostics")]
    if crate::ab::bit("VICTORY_ANR_FG").is_some() {
        return 3;
    }
    if on() { 3 } else { 2 }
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

// ---------------------------------------------------------------------------
// Loading and initialisation.
// ---------------------------------------------------------------------------

fn load_and_init(host: &Host, w: u32, h: u32, format: DXGI_FORMAT) -> Result<AnrFg, String> {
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
            windows_sys::Win32::System::LibraryLoader::GetProcAddress(
                module,
                name.as_ptr().cast(),
            )
        }
        .map(|f| f as *const ())
    };

    // SAFETY: signatures match NGX D3D12 exports.
    let init_fn: PfnInit = unsafe { std::mem::transmute(get_sym(c"NVSDK_NGX_D3D12_Init_Ext")?) };
    // SAFETY: optional export; signature matches NGX D3D12 export.
    let populate: Option<PfnPopulate> = get_optional_sym(c"NVSDK_NGX_D3D12_PopulateParameters_Impl")
        .map(|p| unsafe { std::mem::transmute(p) });
    // SAFETY: signatures match NGX D3D12 exports.
    let create_fn: PfnCreate =
        unsafe { std::mem::transmute(get_sym(c"NVSDK_NGX_D3D12_CreateFeature")?) };
    // SAFETY: signatures match NGX D3D12 exports.
    let evaluate_fn: PfnEvaluate =
        unsafe { std::mem::transmute(get_sym(c"NVSDK_NGX_D3D12_EvaluateFeature")?) };
    // SAFETY: signatures match NGX D3D12 exports.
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
    if let Some(get) = get_optional_sym(c"NVSDK_NGX_D3D12_GetCapabilityParameters") {
        let get: PfnGetParams = unsafe { std::mem::transmute(get) };
        let mut raw = std::ptr::null_mut();
        // SAFETY: NGX has been initialized and `raw` is writable.
        let r = unsafe { get(&mut raw) };
        if ngx_ok(r) && !raw.is_null() {
            params = Some(Params::sdk(raw, destroy));
            tracing::info!("ANR FG: using NGX capability parameter interface");
        } else {
            tracing::warn!(result = format_args!("0x{r:08x}"), "ANR FG: GetCapabilityParameters failed");
        }
    }
    if params.is_none() {
        if let Some(allocate) = get_optional_sym(c"NVSDK_NGX_D3D12_AllocateParameters") {
            let allocate: PfnGetParams = unsafe { std::mem::transmute(allocate) };
            let mut raw = std::ptr::null_mut();
            // SAFETY: NGX has been initialized and `raw` is writable.
            let r = unsafe { allocate(&mut raw) };
            if ngx_ok(r) && !raw.is_null() {
                params = Some(Params::sdk(raw, destroy));
                tracing::info!("ANR FG: using NGX allocated parameter interface");
            } else {
                tracing::warn!(result = format_args!("0x{r:08x}"), "ANR FG: AllocateParameters failed");
            }
        }
    }
    if params.is_none() {
        if let Some(get) = get_optional_sym(c"NVSDK_NGX_D3D12_GetParameters") {
            let get: PfnGetParams = unsafe { std::mem::transmute(get) };
            let mut raw = std::ptr::null_mut();
            // SAFETY: NGX has been initialized and `raw` is writable.
            let r = unsafe { get(&mut raw) };
            if ngx_ok(r) && !raw.is_null() {
                params = Some(Params::sdk(raw, None));
                tracing::info!("ANR FG: using NGX managed parameter interface");
            } else {
                tracing::warn!(result = format_args!("0x{r:08x}"), "ANR FG: GetParameters failed");
            }
        }
    }
    let params = params.unwrap_or_else(|| {
        tracing::warn!("ANR FG: parameter factory unavailable; using local compatibility map");
        Params::local()
    });
    if let Some(pop) = populate {
        // SAFETY: valid NVSDK_NGX_Parameter interface.
        let _ = unsafe { pop(params.as_raw()) };
    }
    let max_count = params.get_u(D_MAX).unwrap_or(0);
    tracing::info!(max_count, "ANR FG: populated parameters");

    let device = &host.device;
    let out_interp = committed_texture(
        device,
        w,
        h,
        format,
        D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
    )
    .map_err(|e| format!("output interp: {e}"))?;
    let out_real = committed_texture(
        device,
        w,
        h,
        format,
        D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
    )
    .map_err(|e| format!("output real: {e}"))?;
    let depth = committed_texture(
        device,
        w,
        h,
        DXGI_FORMAT_R32_FLOAT,
        D3D12_RESOURCE_FLAG_NONE,
        D3D12_RESOURCE_STATE_COPY_DEST,
    )
    .map_err(|e| format!("fallback depth: {e}"))?;
    let motion = committed_texture(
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
    params.set_u(D_FMT, format.0 as u32);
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
    tracing::info!(w, h, format = format.0, "ANR FG: feature created");

    Ok(AnrFg {
        _module: module,
        evaluate_fn,
        release_fn,
        params,
        handle,
        out_interp,
        out_real,
        depth,
        motion,
        lists: Vec::new(),
        width: w,
        height: h,
        format,
        last_frame: None,
    })
}

// ---------------------------------------------------------------------------
// Per-frame evaluation + present, in a single reusable command list.
// ---------------------------------------------------------------------------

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

    fn run_and_present(
        &mut self,
        host: &Host,
        swap_chain: &IDXGISwapChain3,
        texture: &ID3D12Resource,
        state: D3D12_RESOURCE_STATES,
        frame: u64,
    ) -> bool {
        let _span = crate::timeline::span("ANR FG");

        let is_reset = self.last_frame.is_none_or(|prev| frame != prev + 1);
        self.last_frame = Some(frame);

        let w = self.width;
        let h = self.height;
        {
            let p = &self.params;
            p.set_u(P_WIDTH, w);
            p.set_u(P_HEIGHT, h);
            p.set_u(D_WIDTH, w);
            p.set_u(D_HEIGHT, h);
            p.set_u(D_FMT, self.format.0 as u32);
            p.set_u(D_RESET, u32::from(is_reset));
            p.set_u(D_COUNT, 1);
            p.set_u(D_INDEX, 1);
            p.set_u64(D_FRAME_ID, frame);
            p.set_u(D_NOT_RENDERING, 0);
            p.set_u(D_EVAL_FLAGS, 0);
            p.set_u(D_UI_RECOMPOSITION, 0);
            p.set_u(D_MENU_DETECTION, 0);
            p.set_u(D_COLOR_HDR, 0);
            p.set_u(D_CAMERA_MOTION, 1);
            p.set_u(D_ORTHO, 0);
            p.set_u(D_MVEC_DILATED, 0);
            p.set_u(D_MVEC_JITTERED, 0);
            p.set_f(D_MVEC_INVALID, f32::MAX);
            p.set_f(D_JITTER_X, 0.0);
            p.set_f(D_JITTER_Y, 0.0);

            p.set_f(D_NEAR, 0.1);
            p.set_f(D_FAR, 1000.0);
            p.set_f(D_FOV, 1.0);
            p.set_f(D_ASPECT, w as f32 / h as f32);
            p.set_u(D_DEPINV, 0);
            p.set_f(D_MVSCALEX, w as f32);
            p.set_f(D_MVSCALEY, h as f32);

            p.set_res(D_BACK, texture);
            p.set_res(D_DEPTH, &self.depth);
            p.set_res(D_MVECS, &self.motion);
            p.set_res(D_OUT_INTERP, &self.out_interp);
            p.set_res(D_OUT_REAL, &self.out_real);
            p.set_ptr(D_HUDLESS, std::ptr::null_mut());
        }

        let Some(slot) = self.acquire_list(host) else {
            return false;
        };
        let show_frame = show();
        // SAFETY: swap_chain and resources are live; backbuffer is fetched before copying.
        let back = if show_frame {
            unsafe {
                let index = swap_chain.GetCurrentBackBufferIndex();
                swap_chain.GetBuffer::<ID3D12Resource>(index).ok()
            }
        } else {
            None
        };

        let list = &self.lists[slot].0;
        list.reset();
        list.keep(texture);
        if let Some(ref b) = back {
            list.keep(b);
        }

        let back_target = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;
        if state != back_target {
            // SAFETY: open command list, live texture.
            unsafe {
                list.list
                    .ResourceBarrier(&[host::transition(texture, state, back_target)]);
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
                        .ResourceBarrier(&[host::transition(texture, back_target, state)]);
                }
            }
            list.close();
            if host::late_free_present() {
                self.lists[slot].1 = host.execute_own(list);
            } else {
                host.execute(&[list]);
                self.lists[slot].1 = 0;
            }
            return false;
        }

        // Restore title texture, and if showing, copy out_interp -> swapchain backbuffer.
        if let Some(ref b) = back {
            // SAFETY: open command list, live resources.
            unsafe {
                let mut pre = Vec::with_capacity(3);
                if state != back_target {
                    pre.push(host::transition(texture, back_target, state));
                }
                pre.push(host::transition(
                    &self.out_interp,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                ));
                pre.push(host::transition(
                    b,
                    D3D12_RESOURCE_STATE_PRESENT,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                ));
                list.list.ResourceBarrier(&pre);
                list.list.CopyResource(b, &self.out_interp);
                list.list.ResourceBarrier(&[
                    host::transition(
                        &self.out_interp,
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
        } else if state != back_target {
            // SAFETY: open command list, live texture.
            unsafe {
                list.list
                    .ResourceBarrier(&[host::transition(texture, back_target, state)]);
            }
        }

        list.close();
        if host::late_free_present() {
            self.lists[slot].1 = host.execute_own(list);
        } else {
            host.execute(&[list]);
            self.lists[slot].1 = 0;
        }

        if back.is_some() {
            // SAFETY: swap_chain is valid and the copy was submitted on host.queue.
            let status = unsafe { swap_chain.Present(0, DXGI_PRESENT(0)) };
            return status.is_ok();
        }
        false
    }
}

// ---------------------------------------------------------------------------
// Public entry point, called from Host::present_planes.
// ---------------------------------------------------------------------------

/// If ANR FG is on: generates the interpolated frame and (unless
/// `VICTORY_ANR_FG_SHOW=0`) presents it on `swap_chain` before the real
/// frame. Returns `true` if an interpolated frame was presented.
pub(crate) fn present_before(
    host: &Host,
    swap_chain: &IDXGISwapChain3,
    texture: &ID3D12Resource,
    state: u32,
    (width, height): (u32, u32),
    format: DXGI_FORMAT,
    frame: u64,
) -> bool {
    if !on() {
        return false;
    }
    let guard = STATE.get_or_init(|| Mutex::new(State::Uninit));
    let mut lock = guard.lock().unwrap_or_else(|e| e.into_inner());

    let needs_init = match &*lock {
        State::Uninit => true,
        State::Failed => return false,
        State::Ready(fg) => fg.width != width || fg.height != height || fg.format != format,
    };

    if needs_init {
        *lock = State::Uninit;
        match load_and_init(host, width, height, format) {
            Ok(fg) => *lock = State::Ready(Box::new(fg)),
            Err(e) => {
                tracing::warn!(error = %e, "ANR FG not available; disabled for this run");
                *lock = State::Failed;
                return false;
            }
        }
    }

    let State::Ready(fg) = &mut *lock else {
        return false;
    };

    fg.run_and_present(
        host,
        swap_chain,
        texture,
        D3D12_RESOURCE_STATES(state as i32),
        frame,
    )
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
            let reset_fn: unsafe extern "C" fn(*mut ParamMap) = std::mem::transmute(vt[16]);

            set_uint_fn(raw, D_WIDTH.as_ptr(), 1920);
            set_float_fn(raw, D_FOV.as_ptr(), 1.25);
            let sentinel = 0x1234_5678usize as *mut c_void;
            set_void_fn(raw, D_BACK.as_ptr(), sentinel);

            let mut u = 0u32;
            let mut f = 0.0f32;
            let mut ptr: *mut c_void = std::ptr::null_mut();
            assert_eq!(get_uint_fn(raw, D_WIDTH.as_ptr(), &mut u), NGX_SUCCESS);
            assert_eq!(u, 1920);
            assert_eq!(get_float_fn(raw, D_FOV.as_ptr(), &mut f), NGX_SUCCESS);
            assert!((f - 1.25).abs() < 1e-6);
            assert_eq!(
                get_void_fn_ptr(raw, D_BACK.as_ptr(), &mut ptr),
                NGX_SUCCESS
            );
            assert_eq!(ptr, sentinel);
            assert_eq!(
                get_uint_fn(raw, c"Missing".as_ptr(), &mut u),
                NGX_FAIL
            );

            reset_fn(raw);
            assert_eq!(get_uint_fn(raw, D_WIDTH.as_ptr(), &mut u), NGX_FAIL);
        }
    }
}
