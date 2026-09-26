//! An NVIDIA GPU's utilization and clock, from NVML — the library
//! `nvidia-smi` itself reads.
//!
//! Loaded with `dlopen` rather than linked, the pattern the codec host
//! already uses for plugins: the driver ships `libnvidia-ml.so.1`, a
//! machine without an NVIDIA driver simply does not have it, and a binary
//! linked against it would not start there at all. Five entry points, all
//! plain C, all documented as thread-safe; nothing here is kept beyond the
//! handles NVML hands out.

use std::ffi::{c_char, c_int, c_uint, c_void, CStr};

use super::GpuReading;

type NvmlReturn = c_int;
type NvmlDevice = *mut c_void;
const NVML_SUCCESS: NvmlReturn = 0;
const NVML_CLOCK_GRAPHICS: c_int = 0;

#[repr(C)]
#[derive(Default)]
struct NvmlUtilization {
    gpu: c_uint,
    memory: c_uint,
}

type Init = unsafe extern "C" fn() -> NvmlReturn;
type Count = unsafe extern "C" fn(*mut c_uint) -> NvmlReturn;
type ByIndex = unsafe extern "C" fn(c_uint, *mut NvmlDevice) -> NvmlReturn;
type Utilization = unsafe extern "C" fn(NvmlDevice, *mut NvmlUtilization) -> NvmlReturn;
type Clock = unsafe extern "C" fn(NvmlDevice, c_int, *mut c_uint) -> NvmlReturn;
type Name = unsafe extern "C" fn(NvmlDevice, *mut c_char, c_uint) -> NvmlReturn;

/// The loaded library and the functions read from it.
pub struct Nvml {
    count: Count,
    by_index: ByIndex,
    utilization: Utilization,
    clock: Clock,
    name: Name,
}

impl Nvml {
    /// NVML, initialised, or `None` on a machine without the NVIDIA
    /// driver — which is not an error, just a machine whose GPU reads
    /// "unknown".
    pub fn open() -> Option<Nvml> {
        // SAFETY: `dlopen` takes a NUL-terminated name and has no other
        // precondition; the handle is kept (never `dlclose`d) for the life
        // of the process, so every function pointer read from it below
        // stays valid for as long as `Nvml` can be used.
        let library = unsafe { libc::dlopen(c"libnvidia-ml.so.1".as_ptr(), libc::RTLD_NOW) };
        if library.is_null() {
            return None;
        }
        let symbol = |name: &CStr| {
            // SAFETY: `library` is a live handle and `name` is
            // NUL-terminated.
            let address = unsafe { libc::dlsym(library, name.as_ptr()) };
            (!address.is_null()).then_some(address)
        };
        // SAFETY (all six transmutes): each symbol is the NVML entry point
        // of that name, whose C signature is the one its type alias above
        // spells (nvml.h, stable since NVML 5 for the `_v2` names).
        let init: Init = unsafe { std::mem::transmute(symbol(c"nvmlInit_v2")?) };
        let nvml = unsafe {
            Nvml {
                count: std::mem::transmute::<*mut c_void, Count>(symbol(c"nvmlDeviceGetCount_v2")?),
                by_index: std::mem::transmute::<*mut c_void, ByIndex>(symbol(
                    c"nvmlDeviceGetHandleByIndex_v2",
                )?),
                utilization: std::mem::transmute::<*mut c_void, Utilization>(symbol(
                    c"nvmlDeviceGetUtilizationRates",
                )?),
                clock: std::mem::transmute::<*mut c_void, Clock>(symbol(
                    c"nvmlDeviceGetClockInfo",
                )?),
                name: std::mem::transmute::<*mut c_void, Name>(symbol(c"nvmlDeviceGetName")?),
            }
        };
        // SAFETY: `nvmlInit_v2` takes no arguments; calling it again later
        // would only bump NVML's own reference count.
        (unsafe { init() } == NVML_SUCCESS).then_some(nvml)
    }

    /// Every NVIDIA GPU in the machine, now.
    pub fn read(&self) -> Vec<GpuReading> {
        let mut count: c_uint = 0;
        // SAFETY: `count` is a valid out-pointer for the call's duration.
        if unsafe { (self.count)(&mut count) } != NVML_SUCCESS {
            return Vec::new();
        }
        (0..count)
            .filter_map(|index| {
                let mut device: NvmlDevice = std::ptr::null_mut();
                // SAFETY: `device` is a valid out-pointer; NVML fills it
                // with an opaque handle owned by the library.
                if unsafe { (self.by_index)(index, &mut device) } != NVML_SUCCESS {
                    return None;
                }
                let mut name = [0 as c_char; 96];
                // SAFETY: `name` is a writable buffer of the length passed,
                // and NVML NUL-terminates what it writes into it.
                let named = unsafe { (self.name)(device, name.as_mut_ptr(), name.len() as c_uint) }
                    == NVML_SUCCESS;
                let name = if named {
                    // SAFETY: NVML wrote a NUL-terminated string that fits.
                    unsafe { CStr::from_ptr(name.as_ptr()) }
                        .to_string_lossy()
                        .into_owned()
                } else {
                    "NVIDIA GPU".to_string()
                };
                let mut usage = NvmlUtilization::default();
                // SAFETY: `device` came from NVML; `usage` is a valid,
                // correctly laid out out-pointer.
                let percent = (unsafe { (self.utilization)(device, &mut usage) } == NVML_SUCCESS)
                    .then_some(f64::from(usage.gpu));
                let mut mhz: c_uint = 0;
                // SAFETY: as above, for a `c_uint`.
                let clock_mhz = (unsafe { (self.clock)(device, NVML_CLOCK_GRAPHICS, &mut mhz) }
                    == NVML_SUCCESS)
                    .then_some(mhz);
                Some(GpuReading {
                    name,
                    percent,
                    clock_mhz,
                })
            })
            .collect()
    }
}
