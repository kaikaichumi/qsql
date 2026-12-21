//! The part of Node-API this addon uses, declared here instead of taken from Node's headers,
//! and resolved when the addon is loaded from the process that loads it: Node exports these
//! functions from its executable (node.exe on Windows, where the addon is not linked against
//! node.lib; `node` on Linux and macOS, where nothing is left for the linker to resolve).
//! Node-API is a stable C ABI: these signatures are those of `js_native_api.h` and
//! `node_api.h`, unchanged since the version each function came with (all by version 6).

#![allow(non_camel_case_types)]

use std::ffi::{c_char, c_int, c_void};
use std::sync::OnceLock;

pub type napi_env = *mut c_void;
pub type napi_value = *mut c_void;
pub type napi_callback_info = *mut c_void;
pub type napi_ref = *mut c_void;
pub type napi_deferred = *mut c_void;
pub type napi_async_work = *mut c_void;
pub type napi_handle_scope = *mut c_void;
pub type napi_status = c_int;
pub type napi_callback = unsafe extern "C" fn(napi_env, napi_callback_info) -> napi_value;
pub type napi_finalize = unsafe extern "C" fn(napi_env, *mut c_void, *mut c_void);
pub type napi_async_execute_callback = unsafe extern "C" fn(napi_env, *mut c_void);
pub type napi_async_complete_callback = unsafe extern "C" fn(napi_env, napi_status, *mut c_void);

pub const NAPI_OK: napi_status = 0;
pub const NAPI_AUTO_LENGTH: usize = usize::MAX;

// napi_valuetype
pub const UNDEFINED: c_int = 0;
pub const NULL: c_int = 1;
pub const BOOLEAN: c_int = 2;
pub const NUMBER: c_int = 3;
pub const STRING: c_int = 4;
pub const OBJECT: c_int = 6;
pub const FUNCTION: c_int = 7;
pub const EXTERNAL: c_int = 8;
pub const BIGINT: c_int = 9;

// napi_typedarray_type
pub const INT8_ARRAY: c_int = 0;
pub const UINT8_ARRAY: c_int = 1;
pub const UINT8_CLAMPED_ARRAY: c_int = 2;
pub const FLOAT32_ARRAY: c_int = 7;
pub const FLOAT64_ARRAY: c_int = 8;

macro_rules! api {
    ($($name:ident($($arg:ty),*);)*) => {
        #[allow(non_snake_case)]
        pub struct Api {
            $(pub $name: unsafe extern "C" fn($($arg),*) -> napi_status,)*
        }

        impl Api {
            /// Every function, or the name of the first one the process does not have.
            unsafe fn load() -> Result<Api, &'static str> {
                Ok(Api {
                    $($name: {
                        let p = symbol(concat!(stringify!($name), "\0"));
                        if p.is_null() {
                            return Err(stringify!($name));
                        }
                        std::mem::transmute::<*mut c_void, unsafe extern "C" fn($($arg),*) -> napi_status>(p)
                    },)*
                })
            }
        }
    };
}

api! {
    napi_get_cb_info(napi_env, napi_callback_info, *mut usize, *mut napi_value, *mut napi_value, *mut *mut c_void);
    napi_create_function(napi_env, *const c_char, usize, napi_callback, *mut c_void, *mut napi_value);
    napi_set_named_property(napi_env, napi_value, *const c_char, napi_value);
    napi_get_named_property(napi_env, napi_value, *const c_char, *mut napi_value);
    napi_set_property(napi_env, napi_value, napi_value, napi_value);
    napi_create_object(napi_env, *mut napi_value);
    napi_create_array_with_length(napi_env, usize, *mut napi_value);
    napi_set_element(napi_env, napi_value, u32, napi_value);
    napi_get_element(napi_env, napi_value, u32, *mut napi_value);
    napi_get_array_length(napi_env, napi_value, *mut u32);
    napi_is_array(napi_env, napi_value, *mut bool);
    napi_typeof(napi_env, napi_value, *mut c_int);
    napi_get_value_double(napi_env, napi_value, *mut f64);
    napi_get_value_bool(napi_env, napi_value, *mut bool);
    napi_get_value_string_utf8(napi_env, napi_value, *mut c_char, usize, *mut usize);
    napi_get_value_bigint_int64(napi_env, napi_value, *mut i64, *mut bool);
    napi_create_bigint_int64(napi_env, i64, *mut napi_value);
    napi_create_double(napi_env, f64, *mut napi_value);
    napi_get_boolean(napi_env, bool, *mut napi_value);
    napi_get_null(napi_env, *mut napi_value);
    napi_get_undefined(napi_env, *mut napi_value);
    napi_create_string_utf8(napi_env, *const c_char, usize, *mut napi_value);
    napi_create_external(napi_env, *mut c_void, Option<napi_finalize>, *mut c_void, *mut napi_value);
    napi_get_value_external(napi_env, napi_value, *mut *mut c_void);
    napi_create_buffer_copy(napi_env, usize, *const c_void, *mut *mut c_void, *mut napi_value);
    napi_is_typedarray(napi_env, napi_value, *mut bool);
    napi_get_typedarray_info(napi_env, napi_value, *mut c_int, *mut usize, *mut *mut c_void, *mut napi_value, *mut usize);
    napi_create_arraybuffer(napi_env, usize, *mut *mut c_void, *mut napi_value);
    napi_create_typedarray(napi_env, c_int, usize, napi_value, usize, *mut napi_value);
    napi_is_arraybuffer(napi_env, napi_value, *mut bool);
    napi_get_arraybuffer_info(napi_env, napi_value, *mut *mut c_void, *mut usize);
    napi_throw(napi_env, napi_value);
    napi_is_exception_pending(napi_env, *mut bool);
    napi_get_and_clear_last_exception(napi_env, *mut napi_value);
    napi_create_error(napi_env, napi_value, napi_value, *mut napi_value);
    napi_create_type_error(napi_env, napi_value, napi_value, *mut napi_value);
    napi_create_range_error(napi_env, napi_value, napi_value, *mut napi_value);
    napi_create_promise(napi_env, *mut napi_deferred, *mut napi_value);
    napi_resolve_deferred(napi_env, napi_deferred, napi_value);
    napi_reject_deferred(napi_env, napi_deferred, napi_value);
    napi_create_async_work(napi_env, napi_value, napi_value, napi_async_execute_callback, napi_async_complete_callback, *mut c_void, *mut napi_async_work);
    napi_queue_async_work(napi_env, napi_async_work);
    napi_delete_async_work(napi_env, napi_async_work);
    napi_create_reference(napi_env, napi_value, u32, *mut napi_ref);
    napi_delete_reference(napi_env, napi_ref);
    napi_get_reference_value(napi_env, napi_ref, *mut napi_value);
    napi_get_global(napi_env, *mut napi_value);
    napi_call_function(napi_env, napi_value, napi_value, usize, *const napi_value, *mut napi_value);
    napi_new_instance(napi_env, napi_value, usize, *const napi_value, *mut napi_value);
    napi_set_instance_data(napi_env, *mut c_void, Option<napi_finalize>, *mut c_void);
    napi_get_instance_data(napi_env, *mut *mut c_void);
    napi_get_prototype(napi_env, napi_value, *mut napi_value);
    napi_strict_equals(napi_env, napi_value, napi_value, *mut bool);
    napi_open_handle_scope(napi_env, *mut napi_handle_scope);
    napi_close_handle_scope(napi_env, napi_handle_scope);
}

#[cfg(windows)]
unsafe fn symbol(name: &str) -> *mut c_void {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleW(name: *const u16) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const c_char) -> *mut c_void;
    }
    // node.exe exports Node-API; a host that embeds Node may export it from a library
    for library in [None, Some("node.dll"), Some("libnode.dll")] {
        let wide = library.map(|s| s.encode_utf16().chain([0]).collect::<Vec<u16>>());
        let module = GetModuleHandleW(wide.as_ref().map_or(std::ptr::null(), |w| w.as_ptr()));
        if !module.is_null() {
            let p = GetProcAddress(module, name.as_ptr() as *const c_char);
            if !p.is_null() {
                return p;
            }
        }
    }
    std::ptr::null_mut()
}

#[cfg(unix)]
unsafe fn symbol(name: &str) -> *mut c_void {
    #[cfg_attr(any(target_os = "linux", target_os = "android"), link(name = "dl"))]
    extern "C" {
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    }
    // RTLD_DEFAULT: every library of the process in load order, the executable first
    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
    let default = -2isize as *mut c_void;
    #[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "freebsd")))]
    let default = std::ptr::null_mut();
    dlsym(default, name.as_ptr() as *const c_char)
}

static API: OnceLock<Result<Api, &'static str>> = OnceLock::new();

/// The functions, resolved once for the process (every worker thread's environment shares
/// them).
pub fn load() -> Result<&'static Api, &'static str> {
    API.get_or_init(|| unsafe { Api::load() }).as_ref().map_err(|e| *e)
}

/// The functions; only called once `load` has succeeded (the module would not be there
/// otherwise).
pub fn api() -> &'static Api {
    match API.get() {
        Some(Ok(api)) => api,
        _ => unreachable!("Node-API is resolved before the module is registered"),
    }
}
