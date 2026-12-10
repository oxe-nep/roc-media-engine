//! `libmxl-fabrics` (SDK v1.1.0, `mxl/fabrics.h`, API version 0), loaded at
//! run time. The MXL Rust bindings do not cover fabrics; these declarations
//! follow the header field for field.

use std::ffi::{c_char, c_int};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Result};

pub type Status = c_int;

#[repr(C)]
pub struct Opaque {
    _p: [u8; 0],
}

pub type FabricsInstance = *mut Opaque;
pub type Target = *mut Opaque;
pub type TargetInfo = *mut Opaque;
pub type Initiator = *mut Opaque;

pub const API_VERSION: c_int = 0;

pub const PROVIDER_ANY: c_int = 0;
pub const PROVIDER_TCP: c_int = 1;
pub const PROVIDER_VERBS: c_int = 2;
pub const PROVIDER_EFA: c_int = 3;
pub const PROVIDER_SHM: c_int = 4;

/// The interface supports blocking operations.
pub const CAP_BLOCKING: u64 = 1 << 0;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct EndpointAddress {
    pub node: *const c_char,
    pub service: *const c_char,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct InterfaceCaps {
    pub version: c_int,
    pub flags: u64,
    pub max_message_size: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct InterfaceConfig {
    pub version: c_int,
    pub provider: c_int,
    pub caps: InterfaceCaps,
    pub address: EndpointAddress,
    pub attr: *const c_char,
}

#[repr(C)]
pub struct InterfaceList {
    pub next: *mut InterfaceList,
    pub interface: InterfaceConfig,
}

#[repr(C)]
pub struct TargetConfig {
    pub version: c_int,
    pub interface: InterfaceConfig,
    pub writer: mxl_sys::FlowWriter,
}

#[repr(C)]
pub struct InitiatorConfig {
    pub version: c_int,
    pub interface: InterfaceConfig,
    pub reader: mxl_sys::FlowReader,
}

#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(std::mem::size_of::<InterfaceCaps>() == 24);
    assert!(std::mem::size_of::<InterfaceConfig>() == 56);
    assert!(std::mem::size_of::<InterfaceList>() == 64);
    assert!(std::mem::size_of::<TargetConfig>() == 72);
    assert!(std::mem::size_of::<InitiatorConfig>() == 72);
};

/// The library's entry points. The library stays loaded while this lives.
pub struct Fabrics {
    pub path: PathBuf,
    pub create_instance: unsafe extern "C" fn(mxl_sys::Instance, *const c_char, *mut FabricsInstance) -> Status,
    pub destroy_instance: unsafe extern "C" fn(FabricsInstance) -> Status,
    pub get_interfaces: unsafe extern "C" fn(FabricsInstance, *const InterfaceConfig, *mut *mut InterfaceList) -> Status,
    pub free_interface_list: unsafe extern "C" fn(*mut InterfaceList) -> Status,
    pub create_target: unsafe extern "C" fn(FabricsInstance, *mut Target) -> Status,
    pub destroy_target: unsafe extern "C" fn(FabricsInstance, Target) -> Status,
    pub target_setup: unsafe extern "C" fn(Target, *const TargetConfig, *const c_char, *mut TargetInfo) -> Status,
    pub target_read_grain_non_blocking: unsafe extern "C" fn(Target, *mut u64) -> Status,
    pub target_read_grain: unsafe extern "C" fn(Target, u16, *mut u64) -> Status,
    pub target_read_samples_non_blocking: unsafe extern "C" fn(Target, *mut u64, *mut usize) -> Status,
    pub target_read_samples: unsafe extern "C" fn(Target, u16, *mut u64, *mut usize) -> Status,
    pub create_initiator: unsafe extern "C" fn(FabricsInstance, *mut Initiator) -> Status,
    pub destroy_initiator: unsafe extern "C" fn(FabricsInstance, Initiator) -> Status,
    pub initiator_setup: unsafe extern "C" fn(Initiator, *const InitiatorConfig, *const c_char) -> Status,
    pub initiator_add_target: unsafe extern "C" fn(Initiator, TargetInfo) -> Status,
    pub initiator_remove_target: unsafe extern "C" fn(Initiator, TargetInfo) -> Status,
    pub initiator_transfer_grain: unsafe extern "C" fn(Initiator, u64, u16, u16) -> Status,
    pub initiator_transfer_samples: unsafe extern "C" fn(Initiator, u64, usize) -> Status,
    pub initiator_make_progress_non_blocking: unsafe extern "C" fn(Initiator) -> Status,
    pub initiator_make_progress_blocking: unsafe extern "C" fn(Initiator, u16) -> Status,
    pub provider_from_string: unsafe extern "C" fn(*const c_char, *mut c_int) -> Status,
    pub target_info_to_string: unsafe extern "C" fn(TargetInfo, *mut c_char, *mut usize) -> Status,
    pub target_info_from_string: unsafe extern "C" fn(*const c_char, *mut TargetInfo) -> Status,
    pub free_target_info: unsafe extern "C" fn(TargetInfo) -> Status,
    _lib: libloading::Library,
}

macro_rules! sym {
    ($lib:expr, $name:literal) => {
        *$lib.get(concat!($name, "\0").as_bytes()).map_err(|e| anyhow!("{}: {e}", $name))?
    };
}

impl Fabrics {
    /// Load `libmxl-fabrics.so`. Load `libmxl.so` (the MXL API) first: this
    /// library then uses that copy (same soname), so instances and flow
    /// readers/writers can be handed across.
    pub fn load(path: &Path) -> Result<Fabrics> {
        // SAFETY: loading the SDK library runs its initialisers, nothing else.
        let lib = unsafe { libloading::Library::new(path) }.map_err(|e| anyhow!("loading {}: {e}", path.display()))?;
        // SAFETY: the symbols have the signatures declared in mxl/fabrics.h (API version 0).
        unsafe {
            Ok(Fabrics {
                path: path.to_path_buf(),
                create_instance: sym!(lib, "mxlFabricsCreateInstance"),
                destroy_instance: sym!(lib, "mxlFabricsDestroyInstance"),
                get_interfaces: sym!(lib, "mxlFabricsGetInterfaces"),
                free_interface_list: sym!(lib, "mxlFabricsFreeInterfaceList"),
                create_target: sym!(lib, "mxlFabricsCreateTarget"),
                destroy_target: sym!(lib, "mxlFabricsDestroyTarget"),
                target_setup: sym!(lib, "mxlFabricsTargetSetup"),
                target_read_grain_non_blocking: sym!(lib, "mxlFabricsTargetReadGrainNonBlocking"),
                target_read_grain: sym!(lib, "mxlFabricsTargetReadGrain"),
                target_read_samples_non_blocking: sym!(lib, "mxlFabricsTargetReadSamplesNonBlocking"),
                target_read_samples: sym!(lib, "mxlFabricsTargetReadSamples"),
                create_initiator: sym!(lib, "mxlFabricsCreateInitiator"),
                destroy_initiator: sym!(lib, "mxlFabricsDestroyInitiator"),
                initiator_setup: sym!(lib, "mxlFabricsInitiatorSetup"),
                initiator_add_target: sym!(lib, "mxlFabricsInitiatorAddTarget"),
                initiator_remove_target: sym!(lib, "mxlFabricsInitiatorRemoveTarget"),
                initiator_transfer_grain: sym!(lib, "mxlFabricsInitiatorTransferGrain"),
                initiator_transfer_samples: sym!(lib, "mxlFabricsInitiatorTransferSamples"),
                initiator_make_progress_non_blocking: sym!(lib, "mxlFabricsInitiatorMakeProgressNonBlocking"),
                initiator_make_progress_blocking: sym!(lib, "mxlFabricsInitiatorMakeProgressBlocking"),
                provider_from_string: sym!(lib, "mxlFabricsProviderFromString"),
                target_info_to_string: sym!(lib, "mxlFabricsTargetInfoToString"),
                target_info_from_string: sym!(lib, "mxlFabricsTargetInfoFromString"),
                free_target_info: sym!(lib, "mxlFabricsFreeTargetInfo"),
                _lib: lib,
            })
        }
    }

    /// Where `libmxl-fabrics.so` sits next to `libmxl.so`: the same
    /// directory (installed SDK) or `fabrics/ofi/` below it (SDK build tree).
    pub fn find_next_to(libmxl: &Path) -> Option<PathBuf> {
        let dir = libmxl.parent()?;
        [dir.join("libmxl-fabrics.so"), dir.join("fabrics").join("ofi").join("libmxl-fabrics.so")]
            .into_iter()
            .find(|p| p.exists())
    }
}
