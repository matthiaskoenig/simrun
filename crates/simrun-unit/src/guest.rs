//! The glue of a unit module: the exports of `simrun.unit/1` for a
//! [`Units`] implementation, built for `wasm32-wasip1` as a reactor.
//!
//! ```ignore
//! // src/lib.rs of a crate with `crate-type = ["cdylib", "rlib"]`
//! simrun_unit::export_units!(my_crate::MyUnits);
//! ```
//!
//! [`export_units!`](crate::export_units) defines the exports `simrun_abi`,
//! `simrun_alloc`, `simrun_free` and `simrun_call`; the module imports WASI
//! preview 1 and `simrun.progress`. The instance of the module is the
//! [`crate::Instance`] of the type, created at the first request after
//! `describe`; its files are the preopens of the host ([`StdFs`]).
#![allow(unsafe_code)]

use std::cell::RefCell;

use crate::{Context, Instance, Json, Request, Response, StdFs, UnitError, Units};

#[cfg(target_arch = "wasm32")]
#[link(wasm_import_module = "simrun")]
unsafe extern "C" {
    #[link_name = "progress"]
    fn simrun_progress(ptr: i32, len: i32);
}

/// Report progress to the host (`simrun.progress`): a JSON object.
pub fn progress(value: &Json) {
    let text = value.to_string();
    #[cfg(target_arch = "wasm32")]
    // SAFETY: the host reads `len` bytes at `ptr` of the memory of the module
    // during the call, the buffer lives until the call returns
    unsafe {
        simrun_progress(text.as_ptr() as i32, text.len() as i32);
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = text;
}

/// A buffer of `len` bytes for the host to write a request into.
pub fn alloc(len: i32) -> i32 {
    let buffer = vec![0u8; len.max(0) as usize].into_boxed_slice();
    Box::into_raw(buffer).cast::<u8>() as usize as i32
}

/// Free a buffer of [`alloc`] or of a response.
///
/// # Safety
///
/// `ptr` and `len` are a buffer this module handed out and did not free.
pub unsafe fn free(ptr: i32, len: i32) {
    let slice = std::ptr::slice_from_raw_parts_mut(ptr as usize as *mut u8, len as usize);
    // SAFETY: the buffer is a boxed slice of this length, see `alloc` and `call`
    drop(unsafe { Box::from_raw(slice) });
}

/// The state of the module: the implementation and its instance.
pub struct State<U> {
    units: U,
    instance: Option<Box<dyn Instance>>,
}

impl<U: Units + Default> Default for State<U> {
    fn default() -> Self {
        Self {
            units: U::default(),
            instance: None,
        }
    }
}

fn answer<U: Units>(state: &mut State<U>, bytes: &[u8]) -> Response {
    let request: Request = match serde_json::from_slice(bytes) {
        Ok(request) => request,
        Err(error) => {
            return Response::Error(UnitError::failed(format!("malformed request: {error}")));
        }
    };
    if request == Request::Describe {
        return Response::Ok(
            serde_json::to_value(state.units.describe()).expect("a description is JSON"),
        );
    }
    let units = &state.units;
    let instance = state.instance.get_or_insert_with(|| units.instance());
    let cx = Context {
        fs: &StdFs,
        progress: &progress,
    };
    instance.call(request, &cx)
}

/// Answer the request in the buffer `ptr`, `len` (which is freed), the
/// response as `(ptr << 32) | len`, a buffer the host frees with `simrun_free`.
///
/// # Safety
///
/// `ptr` and `len` are a buffer of [`alloc`] the host wrote the request into.
///
/// # Panics
///
/// A response which is no JSON, which does not happen.
pub unsafe fn call<U: Units>(state: &RefCell<State<U>>, ptr: i32, len: i32) -> i64 {
    let slice = std::ptr::slice_from_raw_parts_mut(ptr as usize as *mut u8, len as usize);
    // SAFETY: the buffer of the request is a boxed slice of `alloc`, owned by
    // this call from now on
    let request = unsafe { Box::from_raw(slice) };
    let response = answer(&mut state.borrow_mut(), &request);
    drop(request);
    let bytes = serde_json::to_vec(&response)
        .expect("a response is JSON")
        .into_boxed_slice();
    let len = bytes.len() as u64;
    let ptr = Box::into_raw(bytes).cast::<u8>() as usize as u64;
    ((ptr << 32) | (len & 0xffff_ffff)) as i64
}

/// The exports of a unit module for a type which implements [`Units`] and
/// [`Default`]: `simrun_abi`, `simrun_alloc`, `simrun_free`, `simrun_call`.
#[macro_export]
macro_rules! export_units {
    ($units:ty) => {
        ::std::thread_local! {
            static SIMRUN_STATE: ::std::cell::RefCell<$crate::guest::State<$units>> =
                ::std::cell::RefCell::new(::std::default::Default::default());
        }

        /// The version of the ABI, 1.
        #[unsafe(no_mangle)]
        pub extern "C" fn simrun_abi() -> i32 {
            $crate::ABI_VERSION
        }

        /// A buffer for a request.
        #[unsafe(no_mangle)]
        pub extern "C" fn simrun_alloc(len: i32) -> i32 {
            $crate::guest::alloc(len)
        }

        /// Free a buffer of a response.
        ///
        /// # Safety
        ///
        /// A buffer this module handed out.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn simrun_free(ptr: i32, len: i32) {
            // SAFETY: the host frees a buffer of a response once
            unsafe { $crate::guest::free(ptr, len) }
        }

        /// Answer a request.
        ///
        /// # Safety
        ///
        /// A buffer of `simrun_alloc` with the request.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn simrun_call(ptr: i32, len: i32) -> i64 {
            // SAFETY: the host wrote the request into a buffer of `simrun_alloc`
            SIMRUN_STATE.with(|state| unsafe { $crate::guest::call(state, ptr, len) })
        }
    };
}
