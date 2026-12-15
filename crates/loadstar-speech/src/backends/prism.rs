//! Prism as a backend (speech-spec §4): `prism.dll` loaded at runtime with `libloading`, every
//! symbol resolved by name, each reader it reports available becoming a leaf under
//! `screen_readers`. Prism's synthesizer backends never become leaves on Windows or macOS (the
//! native paths are faster and would duplicate them). Declarations mirror `external/prism/include/prism.h`
//! at the pinned tag; a signature there changing means this file changes with it.

#![allow(unsafe_code)]

use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::path::{Path, PathBuf};
use std::time::Duration;

use libloading::Library;

use crate::backend::{Backend, BackendError, LeafSpec, Params, Pcm, RenderBackend, Slot};
use crate::features::{self, prism as pf};
use crate::tree;

/// The Prism release this file was written and validated against.
pub const PINNED_TAG: &str = "v0.18.3";

type Ctx = *mut c_void;
type Be = *mut c_void;

#[repr(C)]
#[derive(Clone, Copy)]
#[allow(dead_code)]
struct PrismConfig {
    version: u8,
}

const PRISM_OK: c_int = 0;
const PRISM_ERROR_ALREADY_INITIALIZED: c_int = 15;

type FnConfigInit = unsafe extern "C" fn() -> PrismConfig;
type FnInit = unsafe extern "C" fn(*mut PrismConfig) -> Ctx;
type FnShutdown = unsafe extern "C" fn(Ctx);
type FnRegistryCount = unsafe extern "C" fn(Ctx) -> usize;
type FnRegistryIdAt = unsafe extern "C" fn(Ctx, usize) -> u64;
type FnRegistryName = unsafe extern "C" fn(Ctx, u64) -> *const c_char;
type FnRegistryCreate = unsafe extern "C" fn(Ctx, u64) -> Be;
type FnBackendFree = unsafe extern "C" fn(Be);
type FnBackendFeatures = unsafe extern "C" fn(Be) -> u64;
type FnBackendInit = unsafe extern "C" fn(Be) -> c_int;
type FnBackendText = unsafe extern "C" fn(Be, *const c_char, bool) -> c_int;
type FnBackendBraille = unsafe extern "C" fn(Be, *const c_char) -> c_int;
type FnBackendVoid = unsafe extern "C" fn(Be) -> c_int;
type FnBackendOutBool = unsafe extern "C" fn(Be, *mut bool) -> c_int;
type FnBackendF32 = unsafe extern "C" fn(Be, f32) -> c_int;
type AudioCallback = unsafe extern "C" fn(*mut c_void, *const f32, usize, usize, usize);
type FnSpeakToMemory = unsafe extern "C" fn(Be, *const c_char, AudioCallback, *mut c_void) -> c_int;
type FnErrorString = unsafe extern "C" fn(c_int) -> *const c_char;

/// `PrismConfig` as of config version 3, the first with a registry field, for the macOS path that
/// hands Prism a registry. The one-byte `PrismConfig` above is what Windows has always passed (as
/// null). Later versions only append fields, and `prism_init` reads them only when `version` says
/// they are there, so a v3 config is accepted by every Prism since 0.18.2. It is filled here rather
/// than by `prism_config_init`, whose by-value return is the struct of the Prism actually loaded
/// (v4 in 0.18.4 is a pointer longer): copying that into this one would overrun it.
#[cfg(target_os = "macos")]
#[repr(C)]
struct PrismConfigV3 {
    version: u8,
    registry: *mut c_void,
    availability_callback: *mut c_void,
    availability_userdata: *mut c_void,
    availability_poll_interval_ms: u32,
    availability_debounce_samples: u32,
    availability_backoff_max_ms: u32,
    availability_auto_power_manage: bool,
}

#[cfg(target_os = "macos")]
const PRISM_CONFIG_V3: u8 = 3;
#[cfg(target_os = "macos")]
type FnInitV3 = unsafe extern "C" fn(*mut PrismConfigV3) -> Ctx;
#[cfg(target_os = "macos")]
type FnBuilderNew = unsafe extern "C" fn() -> *mut c_void;
#[cfg(target_os = "macos")]
type FnBuilderAddLibrary =
    unsafe extern "C" fn(*mut c_void, *const c_char, c_int, *mut usize) -> c_int;
#[cfg(target_os = "macos")]
type FnBuilderFreeze = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
#[cfg(target_os = "macos")]
type FnBuilderFree = unsafe extern "C" fn(*mut c_void);
type FnRegistryRelease = unsafe extern "C" fn(*mut c_void);

/// Every `*.dylib` under `~/Library/Application Support/*/prism/`, sorted. Screen readers on macOS
/// link their Prism plugin into a `prism` folder of their own Application Support folder; a reader
/// that is not installed has no such folder, which adds nothing.
#[cfg(target_os = "macos")]
fn plugin_paths() -> Vec<PathBuf> {
    let Some(home) = std::env::var_os("HOME") else {
        return Vec::new();
    };
    let support = PathBuf::from(home).join("Library/Application Support");
    let Ok(apps) = std::fs::read_dir(&support) else {
        return Vec::new();
    };
    let mut paths = Vec::new();
    for app in apps.flatten() {
        let Ok(files) = std::fs::read_dir(app.path().join("prism")) else {
            continue;
        };
        for file in files.flatten() {
            let path = file.path();
            if path.extension().is_some_and(|e| e == "dylib") {
                paths.push(path);
            }
        }
    }
    paths.sort();
    paths
}

/// Function pointers resolved from the library. Load-bearing ones are plain; optional ones are
/// `Option` and mask off the feature they serve when absent.
struct Api {
    _lib: Library,
    #[allow(dead_code)]
    config_init: Option<FnConfigInit>,
    init: FnInit,
    shutdown: FnShutdown,
    registry_count: FnRegistryCount,
    registry_id_at: FnRegistryIdAt,
    registry_name: FnRegistryName,
    registry_create: FnRegistryCreate,
    backend_free: FnBackendFree,
    backend_features: FnBackendFeatures,
    backend_init: FnBackendInit,
    speak: FnBackendText,
    output: Option<FnBackendText>,
    braille: Option<FnBackendBraille>,
    stop: FnBackendVoid,
    pause: Option<FnBackendVoid>,
    resume: Option<FnBackendVoid>,
    is_speaking: Option<FnBackendOutBool>,
    set_volume: Option<FnBackendF32>,
    set_rate: Option<FnBackendF32>,
    set_pitch: Option<FnBackendF32>,
    speak_to_memory: Option<FnSpeakToMemory>,
    error_string: Option<FnErrorString>,
    #[cfg(target_os = "macos")]
    builder_new: Option<FnBuilderNew>,
    #[cfg(target_os = "macos")]
    builder_add_library: Option<FnBuilderAddLibrary>,
    #[cfg(target_os = "macos")]
    builder_freeze: Option<FnBuilderFreeze>,
    #[cfg(target_os = "macos")]
    builder_free: Option<FnBuilderFree>,
    registry_release: Option<FnRegistryRelease>,
}

macro_rules! required {
    ($lib:expr, $name:literal, $t:ty) => {
        // SAFETY: the symbol's type is the header's declaration for this name.
        match unsafe { $lib.get::<$t>(concat!($name, "\0").as_bytes()) } {
            Ok(s) => *s,
            Err(_) => return Err(format!("prism: missing export {}", $name)),
        }
    };
}

macro_rules! optional {
    ($lib:expr, $name:literal, $t:ty) => {
        // SAFETY: as above; absence only masks a feature.
        unsafe { $lib.get::<$t>(concat!($name, "\0").as_bytes()) }
            .ok()
            .map(|s| *s)
    };
}

impl Api {
    fn load(path: &Path) -> Result<Api, String> {
        // SAFETY: loading a library runs its initializers; Prism's are the C++ runtime's.
        let lib = unsafe { Library::new(path) }.map_err(|e| format!("prism: {e}"))?;
        Ok(Api {
            config_init: optional!(lib, "prism_config_init", FnConfigInit),
            init: required!(lib, "prism_init", FnInit),
            shutdown: required!(lib, "prism_shutdown", FnShutdown),
            registry_count: required!(lib, "prism_registry_count", FnRegistryCount),
            registry_id_at: required!(lib, "prism_registry_id_at", FnRegistryIdAt),
            registry_name: required!(lib, "prism_registry_name", FnRegistryName),
            registry_create: required!(lib, "prism_registry_create", FnRegistryCreate),
            backend_free: required!(lib, "prism_backend_free", FnBackendFree),
            backend_features: required!(lib, "prism_backend_get_features", FnBackendFeatures),
            backend_init: required!(lib, "prism_backend_initialize", FnBackendInit),
            speak: required!(lib, "prism_backend_speak", FnBackendText),
            output: optional!(lib, "prism_backend_output", FnBackendText),
            braille: optional!(lib, "prism_backend_braille", FnBackendBraille),
            stop: required!(lib, "prism_backend_stop", FnBackendVoid),
            pause: optional!(lib, "prism_backend_pause", FnBackendVoid),
            resume: optional!(lib, "prism_backend_resume", FnBackendVoid),
            is_speaking: optional!(lib, "prism_backend_is_speaking", FnBackendOutBool),
            set_volume: optional!(lib, "prism_backend_set_volume", FnBackendF32),
            set_rate: optional!(lib, "prism_backend_set_rate", FnBackendF32),
            set_pitch: optional!(lib, "prism_backend_set_pitch", FnBackendF32),
            speak_to_memory: optional!(lib, "prism_backend_speak_to_memory", FnSpeakToMemory),
            error_string: optional!(lib, "prism_error_string", FnErrorString),
            #[cfg(target_os = "macos")]
            builder_new: optional!(lib, "prism_registry_builder_new", FnBuilderNew),
            #[cfg(target_os = "macos")]
            builder_add_library: optional!(
                lib,
                "prism_registry_builder_add_library",
                FnBuilderAddLibrary
            ),
            #[cfg(target_os = "macos")]
            builder_freeze: optional!(lib, "prism_registry_freeze", FnBuilderFreeze),
            #[cfg(target_os = "macos")]
            builder_free: optional!(lib, "prism_registry_builder_free", FnBuilderFree),
            registry_release: optional!(lib, "prism_registry_release", FnRegistryRelease),
            _lib: lib,
        })
    }

    fn describe(&self, err: c_int) -> String {
        match self.error_string {
            // SAFETY: Prism returns a static string for every code.
            Some(f) => unsafe { CStr::from_ptr(f(err)) }
                .to_string_lossy()
                .into_owned(),
            None => format!("prism error {err}"),
        }
    }
}

/// Prism backend ids (prism.h) that are screen readers / assistive outputs rather than synthesizers.
const READERS: &[u64] = &[
    0x89CC19C5C4AC1A56, // NVDA
    0xAC3D60E9BD84B53E, // JAWS
    0x10AA1FC05A17F96C, // Orca
    0x6238F019DB678F8E, // UIA (Narrator)
    0x3D93C56C9E7F2A2E, // ZDSR
    0xAE439D62DC7B1479, // ZoomText
    0x285aba1c16f3300f, // Boy PC Reader
    0x344B951962E3B835, // PC-Talker
    0xED4760890B55C2F2, // SenseReader
    0x8380F2A37B2C3EB6, // System Access
    0x9120D89908785C13, // Window-Eyes
    0xD199C175AEEC494B, // Android screen reader
];

/// Prism backend ids that never become leaves. VoiceOver (v0.18.3, macOS) proved too unreliable
/// in Blindfold to offer; AVSpeech is the macOS default instead.
const EXCLUDED: &[u64] = &[
    0xCB4897961A754BCB, // VoiceOver
];

const AV_SPEECH: u64 = 0x28E3429577805C24;

/// Prism synthesizers that belong in a built-in category rather than the catch-all "prism" one.
/// Prism's AVSpeech is only a leaf when the native backend (backends/avspeech.rs) is compiled out:
/// it runs every call on the main thread, which stalls the worker behind the host's main loop.
fn builtin_category(id: u64) -> Option<&'static str> {
    match id {
        AV_SPEECH => Some(tree::AVSPEECH),
        _ => None,
    }
}

/// Where to look for the library (speech-spec §4.3).
pub fn candidates(explicit: Option<&Path>) -> Vec<PathBuf> {
    let name = if cfg!(windows) {
        "prism.dll"
    } else if cfg!(target_os = "macos") {
        "libprism.dylib"
    } else {
        "libprism.so"
    };
    let mut out = Vec::new();
    if let Some(p) = explicit {
        out.push(p.to_path_buf());
    }
    if let Some(dir) = own_module_dir() {
        out.push(dir.join(name));
    }
    if let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
    {
        out.push(dir.join(name));
    }
    out.push(PathBuf::from(name)); // the platform loader's default search
    out.dedup();
    out
}

#[cfg(windows)]
fn own_module_dir() -> Option<PathBuf> {
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::System::LibraryLoader::{
        GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
        GetModuleFileNameW, GetModuleHandleExW,
    };
    use windows::core::PCWSTR;
    let mut module = HMODULE::default();
    // SAFETY: a function address inside this module identifies it; the buffer is sized by MAX_PATH.
    unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            PCWSTR(own_module_dir as *const u16),
            &mut module,
        )
        .ok()?;
        let mut buf = [0u16; 1024];
        let n = GetModuleFileNameW(Some(module), &mut buf) as usize;
        if n == 0 {
            return None;
        }
        PathBuf::from(String::from_utf16_lossy(&buf[..n]))
            .parent()
            .map(Path::to_path_buf)
    }
}

#[cfg(target_os = "macos")]
fn own_module_dir() -> Option<PathBuf> {
    #[repr(C)]
    struct DlInfo {
        dli_fname: *const c_char,
        dli_fbase: *mut c_void,
        dli_sname: *const c_char,
        dli_saddr: *mut c_void,
    }
    unsafe extern "C" {
        fn dladdr(addr: *const c_void, info: *mut DlInfo) -> c_int;
    }
    let mut info = DlInfo {
        dli_fname: std::ptr::null(),
        dli_fbase: std::ptr::null_mut(),
        dli_sname: std::ptr::null(),
        dli_saddr: std::ptr::null_mut(),
    };
    // SAFETY: a function address inside this image identifies it; dladdr fills `info` or fails.
    unsafe {
        if dladdr(own_module_dir as *const c_void, &mut info) == 0 || info.dli_fname.is_null() {
            return None;
        }
        PathBuf::from(
            CStr::from_ptr(info.dli_fname)
                .to_string_lossy()
                .into_owned(),
        )
        .parent()
        .map(Path::to_path_buf)
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
fn own_module_dir() -> Option<PathBuf> {
    None
}

/// macOS: start Prism over a registry of its own backends plus every screen reader plugin found
/// (see [`plugin_paths`]). `None` when this
/// Prism lacks the registry-builder exports or any step fails; the caller then starts it plain.
#[cfg(target_os = "macos")]
fn init_with_plugins(api: &Api) -> Option<(Ctx, *mut c_void)> {
    let (new, add, freeze, free) = (
        api.builder_new?,
        api.builder_add_library?,
        api.builder_freeze?,
        api.builder_free?,
    );
    // SAFETY: prism_init takes a PrismConfig*; this is the same symbol with the v3 struct type.
    let init: FnInitV3 = unsafe { std::mem::transmute::<FnInit, FnInitV3>(api.init) };
    // SAFETY: builder calls per prism.h; the builder is freed on every path once frozen or abandoned.
    unsafe {
        let builder = new();
        if builder.is_null() {
            return None;
        }
        for path in plugin_paths() {
            if let Ok(c) = CString::new(path.to_string_lossy().into_owned()) {
                let mut added = 0usize;
                // A library that is not a Prism plugin is an error that leaves the builder
                // unchanged; ignored by design.
                let _ = add(builder, c.as_ptr(), -1, &mut added);
            }
        }
        let registry = freeze(builder);
        free(builder);
        if registry.is_null() {
            return None;
        }
        // What prism_config_init returns (all zero: no availability callback) at version 3.
        let mut cfg = PrismConfigV3 {
            version: PRISM_CONFIG_V3,
            registry,
            availability_callback: std::ptr::null_mut(),
            availability_userdata: std::ptr::null_mut(),
            availability_poll_interval_ms: 0,
            availability_debounce_samples: 0,
            availability_backoff_max_ms: 0,
            availability_auto_power_manage: false,
        };
        let ctx = init(&mut cfg);
        if ctx.is_null() {
            if let Some(release) = api.registry_release {
                release(registry);
            }
            return None;
        }
        Some((ctx, registry))
    }
}

struct Instance {
    be: Be,
    features: u64,
    rate: Option<f32>,
    volume: Option<f32>,
    pitch: Option<f32>,
}

/// The Prism backend. Absent library = no leaves, never an error.
pub struct PrismBackend {
    api: Option<Api>,
    ctx: Ctx,
    /// The registry handed to `prism_init` (macOS: Prism's own backends plus the plugins found);
    /// null when Prism built its default one. Released after the context shuts down.
    registry: *mut c_void,
    loaded_from: Option<PathBuf>,
    instances: HashMap<u64, Instance>,
    /// Prism's own feature bits per backend id, from the last probe.
    raw_features: HashMap<u64, u64>,
    /// Ids of backends that came from a plugin rather than Prism itself. Every one is a screen
    /// reader: plugins are how screen readers join Prism on macOS.
    plugin_ids: HashSet<u64>,
}

unsafe impl Send for PrismBackend {}

impl PrismBackend {
    pub fn load(explicit: Option<&Path>) -> PrismBackend {
        let mut api = None;
        let mut loaded_from = None;
        for c in candidates(explicit) {
            if let Ok(a) = Api::load(&c) {
                loaded_from = Some(c);
                api = Some(a);
                break;
            }
        }
        let mut registry: *mut c_void = std::ptr::null_mut();
        let ctx = match &api {
            #[cfg(target_os = "macos")]
            Some(a) => match init_with_plugins(a) {
                Some((ctx, reg)) => {
                    registry = reg;
                    ctx
                }
                // SAFETY: as below.
                None => unsafe { (a.init)(std::ptr::null_mut()) },
            },
            // A null config means "defaults" and is what every consumer of Prism has shipped with.
            // `prism_config_init` is deliberately NOT called: in the v0.18.3 Windows x64 release
            // the call itself faults (the by-value 1-byte struct return does not match the binary),
            // and the header promises nothing a null config does not already give.
            // SAFETY: Prism's documented init entry with its documented null-config meaning.
            #[cfg(not(target_os = "macos"))]
            Some(a) => unsafe { (a.init)(std::ptr::null_mut()) },
            None => std::ptr::null_mut(),
        };
        if ctx.is_null() {
            if let (Some(a), false) = (&api, registry.is_null()) {
                // SAFETY: the registry came from prism_registry_freeze and nothing else holds it.
                if let Some(release) = a.registry_release {
                    unsafe { release(registry) };
                }
            }
            registry = std::ptr::null_mut();
            api = None;
        }
        let mut backend = PrismBackend {
            api,
            ctx,
            registry,
            loaded_from,
            instances: HashMap::new(),
            raw_features: HashMap::new(),
            plugin_ids: HashSet::new(),
        };
        backend.plugin_ids = backend.find_plugin_ids();
        backend
    }

    /// The ids in this context's registry that Prism's own registry lacks: the plugin backends.
    /// Empty when no registry was built (Windows, or a Prism without the builder).
    fn find_plugin_ids(&self) -> HashSet<u64> {
        let mut ids = HashSet::new();
        let Some(api) = self.api.as_ref() else {
            return ids;
        };
        if self.registry.is_null() {
            return ids;
        }
        // SAFETY: a second, plain context only enumerates Prism's own registry and is shut down
        // before returning; registry enumeration per the header.
        unsafe {
            let plain = (api.init)(std::ptr::null_mut());
            if plain.is_null() {
                return ids;
            }
            let own: HashSet<u64> = (0..(api.registry_count)(plain))
                .map(|i| (api.registry_id_at)(plain, i))
                .collect();
            (api.shutdown)(plain);
            for i in 0..(api.registry_count)(self.ctx) {
                let id = (api.registry_id_at)(self.ctx, i);
                if !own.contains(&id) {
                    ids.insert(id);
                }
            }
        }
        ids
    }

    pub fn is_loaded(&self) -> bool {
        self.api.is_some()
    }

    pub fn loaded_from(&self) -> Option<&Path> {
        self.loaded_from.as_deref()
    }

    /// Create (and initialize) the instance for a backend id if it does not exist yet.
    fn ensure_instance(&mut self, id: u64) -> Result<(), BackendError> {
        if !self.instances.contains_key(&id) {
            let api = self.api.as_ref().ok_or(BackendError::Unavailable)?;
            // SAFETY: create + initialize per Prism's contract; freed in Drop.
            let (be, features) = unsafe {
                let be = (api.registry_create)(self.ctx, id);
                if be.is_null() {
                    return Err(BackendError::Unavailable);
                }
                let r = (api.backend_init)(be);
                if r != PRISM_OK && r != PRISM_ERROR_ALREADY_INITIALIZED {
                    let msg = api.describe(r);
                    (api.backend_free)(be);
                    return Err(BackendError::Failed(msg));
                }
                (be, (api.backend_features)(be))
            };
            self.instances.insert(
                id,
                Instance {
                    be,
                    features,
                    rate: None,
                    volume: None,
                    pitch: None,
                },
            );
        }
        Ok(())
    }

    /// `(api, instance)` for a backend id, borrowing the two fields disjointly.
    fn parts(&mut self, id: u64) -> Result<(&Api, &mut Instance), BackendError> {
        self.ensure_instance(id)?;
        let api = self.api.as_ref().ok_or(BackendError::Unavailable)?;
        let inst = self
            .instances
            .get_mut(&id)
            .ok_or(BackendError::Unavailable)?;
        Ok((api, inst))
    }

    fn apply(api: &Api, inst: &mut Instance, params: &Params) {
        // SAFETY: optional setters on a live backend; failures are ignored (the text still speaks).
        unsafe {
            if let (Some(f), true) = (api.set_rate, inst.features & pf::SUPPORTS_SET_RATE != 0)
                && inst.rate != Some(params.rate)
            {
                let _ = f(inst.be, params.rate.clamp(0.0, 1.0));
                inst.rate = Some(params.rate);
            }
            if let (Some(f), true) = (api.set_volume, inst.features & pf::SUPPORTS_SET_VOLUME != 0)
                && inst.volume != Some(params.volume)
            {
                let _ = f(inst.be, params.volume.clamp(0.0, 1.0));
                inst.volume = Some(params.volume);
            }
            if let (Some(f), true) = (api.set_pitch, inst.features & pf::SUPPORTS_SET_PITCH != 0)
                && inst.pitch != Some(params.pitch)
            {
                let _ = f(inst.be, params.pitch.clamp(0.0, 1.0));
                inst.pitch = Some(params.pitch);
            }
        }
    }
}

impl Drop for PrismBackend {
    fn drop(&mut self) {
        if let Some(api) = &self.api {
            // SAFETY: every instance came from registry_create; the context from init.
            unsafe {
                for (_, inst) in self.instances.drain() {
                    (api.backend_free)(inst.be);
                }
                if !self.ctx.is_null() {
                    (api.shutdown)(self.ctx);
                }
                if let (false, Some(release)) = (self.registry.is_null(), api.registry_release) {
                    release(self.registry);
                }
            }
        }
    }
}

fn cstring(text: &str) -> Result<CString, BackendError> {
    CString::new(text).map_err(|_| BackendError::Failed("text contains NUL".into()))
}

impl Backend for PrismBackend {
    fn name(&self) -> &'static str {
        "prism"
    }

    fn probe(&mut self) -> Vec<LeafSpec> {
        let Some(api) = self.api.as_ref() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        self.raw_features.clear();
        // SAFETY: registry enumeration per the header; probe instances are freed immediately.
        unsafe {
            let n = (api.registry_count)(self.ctx);
            for i in 0..n {
                let id = (api.registry_id_at)(self.ctx, i);
                let name_ptr = (api.registry_name)(self.ctx, id);
                let name = if name_ptr.is_null() {
                    format!("{id:016x}")
                } else {
                    CStr::from_ptr(name_ptr).to_string_lossy().into_owned()
                };
                let is_reader = READERS.contains(&id) || self.plugin_ids.contains(&id);
                // Where a native synthesizer backend exists (SAPI, AVSpeech) Prism contributes
                // only its screen readers; its synthesizers, Clipboard and No Speech would
                // duplicate those leaves or fill a "Prism" group with nothing a player wants.
                let synth_allowed =
                    !cfg!(windows) && !cfg!(all(feature = "avspeech", target_os = "macos"));
                if EXCLUDED.contains(&id) || (!is_reader && !synth_allowed) {
                    continue;
                }
                let be = (api.registry_create)(self.ctx, id);
                if be.is_null() {
                    continue;
                }
                let raw = (api.backend_features)(be);
                (api.backend_free)(be);
                self.raw_features.insert(id, raw);
                let mut f = features::from_prism(raw);
                if is_reader {
                    f |= features::SCREEN_READER;
                    f &= !features::RENDER; // a reader never renders, whatever its bits say
                }
                let builtin = if is_reader {
                    Some(tree::SCREEN_READERS)
                } else {
                    builtin_category(id)
                };
                out.push(LeafSpec {
                    category: builtin.unwrap_or("prism").into(),
                    category_name: if builtin.is_some() {
                        None
                    } else {
                        Some("Prism".into())
                    },
                    category_rank: if builtin.is_some() { None } else { Some(600) },
                    name: name.clone(),
                    language: String::new(),
                    native_id: format!("{id:016x}"),
                    dedupe: Some(format!("reader:{}", name.to_lowercase())),
                    features: f,
                    selector: id,
                    is_default: false,
                    available: raw & pf::IS_SUPPORTED_AT_RUNTIME != 0,
                    novelty: false,
                    language_default: false,
                });
            }
        }
        out
    }

    fn reprobe_every(&self) -> Option<Duration> {
        if self.api.is_some() {
            Some(Duration::from_secs(10))
        } else {
            None
        }
    }

    fn speak(
        &mut self,
        selector: u64,
        text: &str,
        params: &Params,
        interrupt: bool,
        output: bool,
        _ssml: bool,
    ) -> Result<Slot, BackendError> {
        let c = cstring(text)?;
        let (api, inst) = self.parts(selector)?;
        Self::apply(api, inst, params);
        // SAFETY: live backend, NUL-terminated text.
        let r = unsafe {
            match (output, api.output) {
                (true, Some(f)) if inst.features & pf::SUPPORTS_OUTPUT != 0 => {
                    f(inst.be, c.as_ptr(), interrupt)
                }
                _ => (api.speak)(inst.be, c.as_ptr(), interrupt),
            }
        };
        if r == PRISM_OK {
            Ok(0)
        } else {
            Err(BackendError::Failed(api.describe(r)))
        }
    }

    fn braille(&mut self, selector: u64, text: &str) -> Result<(), BackendError> {
        let c = cstring(text)?;
        let (api, inst) = self.parts(selector)?;
        let Some(f) = api.braille else {
            return Err(BackendError::NotSupported);
        };
        // SAFETY: live backend, NUL-terminated text.
        let r = unsafe { f(inst.be, c.as_ptr()) };
        if r == PRISM_OK {
            Ok(())
        } else {
            Err(BackendError::Failed(api.describe(r)))
        }
    }

    fn stop(&mut self, _slot: Option<Slot>) {
        if let Some(api) = &self.api {
            for inst in self.instances.values() {
                // SAFETY: live backend.
                let _ = unsafe { (api.stop)(inst.be) };
            }
        }
    }

    fn pause(&mut self, _slot: Slot) -> Result<(), BackendError> {
        let api = self.api.as_ref().ok_or(BackendError::Unavailable)?;
        let f = api.pause.ok_or(BackendError::NotSupported)?;
        for inst in self.instances.values() {
            // SAFETY: live backend.
            let _ = unsafe { f(inst.be) };
        }
        Ok(())
    }

    fn resume(&mut self, _slot: Slot) -> Result<(), BackendError> {
        let api = self.api.as_ref().ok_or(BackendError::Unavailable)?;
        let f = api.resume.ok_or(BackendError::NotSupported)?;
        for inst in self.instances.values() {
            // SAFETY: live backend.
            let _ = unsafe { f(inst.be) };
        }
        Ok(())
    }

    fn speaking(&mut self, _slot: Slot) -> Option<bool> {
        let api = self.api.as_ref()?;
        let f = api.is_speaking?;
        let mut any = false;
        let mut known = false;
        for inst in self.instances.values() {
            if inst.features & pf::SUPPORTS_IS_SPEAKING == 0 {
                continue;
            }
            let mut b = false;
            // SAFETY: live backend, valid out pointer.
            if unsafe { f(inst.be, &mut b) } == PRISM_OK {
                known = true;
                any |= b;
            }
        }
        if known { Some(any) } else { None }
    }

    fn poll_interval(&self) -> Option<Duration> {
        if self.api.as_ref()?.is_speaking.is_some() {
            Some(Duration::from_millis(20))
        } else {
            None
        }
    }
}

/// Speak-to-memory through Prism, for platforms where a Prism synthesizer is the only one.
pub struct PrismRender {
    inner: PrismBackend,
}

impl PrismRender {
    pub fn load(explicit: Option<&Path>) -> PrismRender {
        PrismRender {
            inner: PrismBackend::load(explicit),
        }
    }
}

struct Sink {
    pcm: Pcm,
}

unsafe extern "C" fn on_audio(
    user: *mut c_void,
    samples: *const f32,
    count: usize,
    channels: usize,
    rate: usize,
) {
    // SAFETY: `user` is the Sink for this call; Prism hands `count` valid floats.
    let sink = unsafe { &mut *(user as *mut Sink) };
    if samples.is_null() || count == 0 {
        return;
    }
    sink.pcm.channels = channels.max(1) as u32;
    sink.pcm.rate = rate as u32;
    sink.pcm
        .samples
        .extend_from_slice(unsafe { std::slice::from_raw_parts(samples, count) });
}

impl RenderBackend for PrismRender {
    fn name(&self) -> &'static str {
        "prism"
    }

    fn render(
        &mut self,
        selector: u64,
        text: &str,
        params: &Params,
        _ssml: bool,
    ) -> Result<Pcm, BackendError> {
        let c = cstring(text)?;
        let (api, inst) = self.inner.parts(selector)?;
        let f = api.speak_to_memory.ok_or(BackendError::NotSupported)?;
        if inst.features & pf::SUPPORTS_SPEAK_TO_MEMORY == 0 {
            return Err(BackendError::NotSupported);
        }
        PrismBackend::apply(api, inst, params);
        let mut sink = Sink {
            pcm: Pcm::default(),
        };
        // SAFETY: the callback only touches `sink`, which outlives the synchronous call.
        let r = unsafe {
            f(
                inst.be,
                c.as_ptr(),
                on_audio,
                &mut sink as *mut Sink as *mut c_void,
            )
        };
        if r != PRISM_OK {
            return Err(BackendError::Failed(api.describe(r)));
        }
        Ok(sink.pcm)
    }
}
