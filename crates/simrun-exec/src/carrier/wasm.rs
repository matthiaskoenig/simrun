//! The carrier `wasm`: a unit module (`wasm32-wasip1` reactor of
//! `simrun.unit/1`) in wasmtime, one store and instance per thread.
//!
//! The host preopens `/out` (read and write), `/inputs/<port>` (read only),
//! `/scratch` (read and write, per instance) and `/task` (read and write);
//! no environment, no sockets, the standard output and error of the module
//! go to the standard error of the harness. It provides the import
//! `simrun.progress(ptr, len)`. The memory of an instance is capped (the
//! memory per worker of the plan): a module beyond it is broken (exit 137,
//! retried with more memory) as a process killed for its memory is.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::Value as Json;
use sha2::Digest;
use simrun_unit::{ABI_VERSION, Paths, Request, Response, UnitError};
use wasmtime::{
    Caller, Config, Engine, Instance, Linker, Memory, Module, ResourceLimiter, Store, Trap,
    TypedFunc,
};
use wasmtime_wasi::p1::WasiP1Ctx;
use wasmtime_wasi::{FsPerms, WasiCtxBuilder};

use super::{CallError, Carrier, Dirs, HostInstance, Interrupter, ProgressSink};

/// How the engine limits a module.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Metering {
    /// Epoch interruption only, the harness.
    #[default]
    Epochs,
    /// Fuel as well, the conformance kit (which interrupts a unit midway).
    Fuel,
}

/// An engine for unit modules.
pub fn engine(metering: Metering) -> Result<Engine, CallError> {
    let mut config = Config::new();
    config.epoch_interruption(true);
    config.consume_fuel(metering == Metering::Fuel);
    Engine::new(&config).map_err(|e| CallError::Broken(format!("the engine: {e}")))
}

/// Load a module, its sha256 checked when given.
pub fn load(engine: &Engine, path: &Path, sha256: Option<&str>) -> Result<Module, UnitError> {
    let bytes =
        std::fs::read(path).map_err(|e| UnitError::settings(format!("{}: {e}", path.display())))?;
    if let Some(expected) = sha256 {
        let actual: String =
            sha2::Sha256::digest(&bytes)
                .iter()
                .fold(String::new(), |mut hex, b| {
                    use std::fmt::Write as _;
                    let _ = write!(hex, "{b:02x}");
                    hex
                });
        if !actual.eq_ignore_ascii_case(expected) {
            return Err(UnitError::settings(format!(
                "the sha256 of {} is {actual}, not {expected}",
                path.display()
            )));
        }
    }
    Module::new(engine, &bytes).map_err(|e| UnitError::settings(format!("{}: {e}", path.display())))
}

/// The modules of the WASI preview 1 a module may import, and `simrun`.
pub const IMPORT_MODULES: &[&str] = &["wasi_snapshot_preview1", "simrun"];

/// The state of a store.
pub struct HostState {
    wasi: WasiP1Ctx,
    memory_limit: Option<usize>,
    memory_denied: bool,
    progress: ProgressSink,
    unit: Option<u64>,
}

impl ResourceLimiter for HostState {
    fn memory_growing(
        &mut self,
        _current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        let allowed = self.memory_limit.is_none_or(|limit| desired <= limit)
            && maximum.is_none_or(|max| desired <= max);
        if !allowed {
            self.memory_denied = true;
        }
        Ok(allowed)
    }

    fn table_growing(
        &mut self,
        _current: usize,
        _desired: usize,
        _maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        Ok(true)
    }
}

/// A module over the directories of a task.
pub struct WasmCarrier {
    engine: Engine,
    module: Module,
    linker: Arc<Linker<HostState>>,
    dirs: Dirs,
    memory_limit: Option<usize>,
    progress: ProgressSink,
    metering: Metering,
}

fn linker(engine: &Engine) -> Result<Linker<HostState>, CallError> {
    let mut linker: Linker<HostState> = Linker::new(engine);
    wasmtime_wasi::p1::add_to_linker_sync(&mut linker, |s: &mut HostState| &mut s.wasi)
        .map_err(|e| CallError::Broken(format!("the linker: {e}")))?;
    linker
        .func_wrap(
            "simrun",
            "progress",
            |mut caller: Caller<'_, HostState>, ptr: i32, len: i32| {
                let Some(memory) = caller
                    .get_export("memory")
                    .and_then(wasmtime::Extern::into_memory)
                else {
                    return;
                };
                let mut bytes = vec![0u8; len.max(0) as usize];
                if memory
                    .read(&caller, ptr as u32 as usize, &mut bytes)
                    .is_err()
                {
                    return;
                }
                if let Ok(value) = serde_json::from_slice::<Json>(&bytes) {
                    let state = caller.data();
                    (state.progress)(state.unit, &value);
                }
            },
        )
        .map_err(|e| CallError::Broken(format!("the linker: {e}")))?;
    Ok(linker)
}

impl WasmCarrier {
    /// The carrier of a module; an instance may grow its memory to
    /// `memory_limit` bytes. The interrupter traps the instances of the engine.
    pub fn new(
        engine: Engine,
        module: Module,
        dirs: Dirs,
        memory_limit: Option<usize>,
        progress: ProgressSink,
        interrupter: &Interrupter,
        metering: Metering,
    ) -> Result<Self, CallError> {
        interrupter.add_engine(&engine);
        Ok(Self {
            linker: Arc::new(linker(&engine)?),
            engine,
            module,
            dirs,
            memory_limit,
            progress,
            metering,
        })
    }

    /// The imports of the module which no host provides.
    pub fn unknown_imports(module: &Module) -> Vec<String> {
        module
            .imports()
            .filter(|i| {
                !(i.module() == "wasi_snapshot_preview1"
                    || (i.module() == "simrun" && i.name() == "progress"))
            })
            .map(|i| format!("{}.{}", i.module(), i.name()))
            .collect()
    }

    /// A new instance with these directories (the conformance kit runs
    /// instances on directories of its own).
    pub fn instance_in(&self, dirs: &Dirs, scratch: &Path) -> Result<WasmInstance, CallError> {
        let broken =
            |what: &str, e: &dyn std::fmt::Display| CallError::Broken(format!("{what}: {e}"));
        let mut builder = WasiCtxBuilder::new();
        builder.stdout(std::io::stderr()).stderr(std::io::stderr());
        let preopen = |builder: &mut WasiCtxBuilder, host: &Path, guest: &str, write: bool| {
            let perms = if write {
                FsPerms::ReadWrite
            } else {
                FsPerms::ReadOnly
            };
            std::fs::create_dir_all(host).map_err(|e| broken(guest, &e))?;
            builder
                .preopened_dir(host, guest, perms)
                .map(|_| ())
                .map_err(|e| broken(guest, &e))
        };
        preopen(&mut builder, &dirs.out, "/out", true)?;
        for (port, path) in &dirs.inputs {
            preopen(&mut builder, path, &format!("/inputs/{port}"), false)?;
        }
        preopen(&mut builder, scratch, "/scratch", true)?;
        preopen(&mut builder, &dirs.task, "/task", true)?;
        let state = HostState {
            wasi: builder.build_p1(),
            memory_limit: self.memory_limit,
            memory_denied: false,
            progress: Arc::clone(&self.progress),
            unit: None,
        };
        let mut store = Store::new(&self.engine, state);
        store.limiter(|s| s as &mut dyn ResourceLimiter);
        store.set_epoch_deadline(1);
        store.epoch_deadline_trap();
        if self.metering == Metering::Fuel {
            store.set_fuel(u64::MAX).map_err(|e| broken("fuel", &e))?;
        }
        let instance = self
            .linker
            .instantiate(&mut store, &self.module)
            .map_err(|e| {
                CallError::Unit(UnitError::settings(format!(
                    "the module cannot be instantiated: {e}"
                )))
            })?;
        if let Ok(init) = instance.get_typed_func::<(), ()>(&mut store, "_initialize") {
            init.call(&mut store, ()).map_err(|e| trap(&store, &e))?;
        }
        let func = |name: &str| {
            CallError::Unit(UnitError::settings(format!(
                "the module exports no {name} of the ABI"
            )))
        };
        let abi: TypedFunc<(), i32> = instance
            .get_typed_func(&mut store, "simrun_abi")
            .map_err(|_| func("simrun_abi"))?;
        let version = abi.call(&mut store, ()).map_err(|e| trap(&store, &e))?;
        if version != ABI_VERSION {
            return Err(CallError::Unit(UnitError::settings(format!(
                "the module is of the ABI version {version}, not {ABI_VERSION}"
            ))));
        }
        let memory = instance
            .get_memory(&mut store, "memory")
            .ok_or_else(|| func("memory"))?;
        Ok(WasmInstance {
            alloc: instance
                .get_typed_func(&mut store, "simrun_alloc")
                .map_err(|_| func("simrun_alloc"))?,
            free: instance
                .get_typed_func(&mut store, "simrun_free")
                .map_err(|_| func("simrun_free"))?,
            call: instance
                .get_typed_func(&mut store, "simrun_call")
                .map_err(|_| func("simrun_call"))?,
            memory,
            store,
            _instance: instance,
            paths: Paths::guest(dirs.inputs.keys().map(String::as_str)),
            poisoned: None,
        })
    }

    /// The directories of the carrier.
    pub fn dirs(&self) -> &Dirs {
        &self.dirs
    }
}

fn trap(store: &Store<HostState>, error: &wasmtime::Error) -> CallError {
    if store.data().memory_denied {
        return CallError::Broken(format!(
            "the module needs more than its memory of {} bytes: {error}",
            store.data().memory_limit.unwrap_or(0)
        ));
    }
    match error.downcast_ref::<Trap>() {
        Some(Trap::Interrupt | Trap::OutOfFuel) => CallError::Interrupted,
        _ => CallError::Unit(UnitError::failed(format!("the module trapped: {error:?}"))),
    }
}

impl Carrier for WasmCarrier {
    fn kind(&self) -> &'static str {
        "wasm"
    }

    fn instance(&self, slot: usize) -> Result<Box<dyn HostInstance>, CallError> {
        let scratch: PathBuf = self
            .dirs
            .instance_scratch(slot)
            .map_err(|e| CallError::Broken(format!("scratch: {e}")))?;
        Ok(Box::new(self.instance_in(&self.dirs, &scratch)?))
    }
}

/// An instance of a module.
pub struct WasmInstance {
    store: Store<HostState>,
    _instance: Instance,
    memory: Memory,
    alloc: TypedFunc<i32, i32>,
    free: TypedFunc<(i32, i32), ()>,
    call: TypedFunc<(i32, i32), i64>,
    paths: Paths,
    poisoned: Option<CallError>,
}

impl WasmInstance {
    /// Set the fuel of the next calls (the conformance kit).
    pub fn set_fuel(&mut self, fuel: u64) -> wasmtime::Result<()> {
        self.store.set_fuel(fuel)
    }

    /// The fuel left.
    pub fn fuel(&self) -> u64 {
        self.store.get_fuel().unwrap_or(0)
    }

    /// Send the bytes of a message and get the bytes of the answer, as they
    /// are (the conformance kit sends malformed requests).
    pub fn send_raw(&mut self, request: &[u8]) -> Result<Vec<u8>, CallError> {
        self.exchange(request)
    }

    fn exchange(&mut self, request: &[u8]) -> Result<Vec<u8>, CallError> {
        let len = i32::try_from(request.len())
            .map_err(|_| CallError::Unit(UnitError::failed("a request beyond 2 GiB")))?;
        let ptr = self
            .alloc
            .call(&mut self.store, len)
            .map_err(|e| trap(&self.store, &e))?;
        self.memory
            .write(&mut self.store, ptr as u32 as usize, request)
            .map_err(|e| {
                CallError::Unit(UnitError::failed(format!(
                    "simrun_alloc gave no buffer: {e}"
                )))
            })?;
        let packed = self
            .call
            .call(&mut self.store, (ptr, len))
            .map_err(|e| trap(&self.store, &e))? as u64;
        let (rptr, rlen) = ((packed >> 32) as u32, (packed & 0xffff_ffff) as u32);
        let mut response = vec![0u8; rlen as usize];
        self.memory
            .read(&self.store, rptr as usize, &mut response)
            .map_err(|e| {
                CallError::Unit(UnitError::failed(format!(
                    "simrun_call answered no buffer: {e}"
                )))
            })?;
        self.free
            .call(&mut self.store, (rptr as i32, rlen as i32))
            .map_err(|e| trap(&self.store, &e))?;
        Ok(response)
    }
}

impl HostInstance for WasmInstance {
    fn paths(&self) -> Paths {
        self.paths.clone()
    }

    fn send(&mut self, request: &Request, unit: Option<u64>) -> Result<Response, CallError> {
        if let Some(error) = &self.poisoned {
            return Err(error.clone());
        }
        self.store.data_mut().unit = unit;
        let bytes = serde_json::to_vec(request).expect("a request is JSON");
        let result = self.exchange(&bytes).and_then(|response| {
            serde_json::from_slice::<Response>(&response).map_err(|e| {
                CallError::Unit(UnitError::failed(format!(
                    "not a response of the ABI: {e}: {}",
                    String::from_utf8_lossy(&response)
                )))
            })
        });
        if let Err(error) = &result
            && !matches!(error, CallError::Unit(_))
        {
            // a trap leaves the instance in an unknown state
            self.poisoned = Some(error.clone());
        }
        if let Err(CallError::Unit(error)) = &result
            && error.message.starts_with("the module trapped")
        {
            self.poisoned = Some(CallError::Unit(error.clone()));
        }
        result
    }
}
