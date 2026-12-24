//! `wasi:io/poll` for plugins: ready items answer as usual, waiting traps.
//!
//! A plugin is a pure function with nothing to wait for (no sockets, no files, closed
//! stdin), so a call that would wait fails instead.

use wasmtime::component::{HasData, Linker, Resource, ResourceTable};
use wasmtime_wasi::WasiView;
use wasmtime_wasi::p2::DynPollable;
use wasmtime_wasi::p2::bindings::sync::io::poll::{self, Host, HostPollable};

use crate::HostState;

const WAITING: &str = "plugins cannot sleep or wait";

/// Replace the waiting `wasi:io/poll` functions that the WASI linker defined.
pub(crate) fn add_to_linker(linker: &mut Linker<HostState>) -> wasmtime::Result<()> {
    linker.allow_shadowing(true);
    poll::add_to_linker::<HostState, NoWait>(linker, |state| NoWaitView(state.ctx().table))?;
    linker.allow_shadowing(false);
    Ok(())
}

struct NoWait;

impl HasData for NoWait {
    type Data<'a> = NoWaitView<'a>;
}

struct NoWaitView<'a>(&'a mut ResourceTable);

impl NoWaitView<'_> {
    /// Whether the pollable is ready now. A zero-length sleep reports ready only on its
    /// second look, so look twice.
    fn is_ready(&mut self, rep: u32) -> wasmtime::Result<bool> {
        Ok(HostPollable::ready(self.0, Resource::new_borrow(rep))?
            || HostPollable::ready(self.0, Resource::new_borrow(rep))?)
    }
}

impl Host for NoWaitView<'_> {
    fn poll(&mut self, pollables: Vec<Resource<DynPollable>>) -> wasmtime::Result<Vec<u32>> {
        let mut ready = Vec::new();
        for (index, pollable) in (0_u32..).zip(&pollables) {
            if self.is_ready(pollable.rep())? {
                ready.push(index);
            }
        }
        if ready.is_empty() {
            return Err(wasmtime::format_err!(WAITING));
        }
        Ok(ready)
    }
}

impl HostPollable for NoWaitView<'_> {
    fn ready(&mut self, pollable: Resource<DynPollable>) -> wasmtime::Result<bool> {
        HostPollable::ready(self.0, pollable)
    }

    fn block(&mut self, pollable: Resource<DynPollable>) -> wasmtime::Result<()> {
        if self.is_ready(pollable.rep())? {
            Ok(())
        } else {
            Err(wasmtime::format_err!(WAITING))
        }
    }

    fn drop(&mut self, pollable: Resource<DynPollable>) -> wasmtime::Result<()> {
        HostPollable::drop(self.0, pollable)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, mpsc};
    use std::time::Duration;

    use wasmtime::component::Component;
    use wasmtime_wasi::WasiCtxBuilder;

    use crate::{PluginHost, SandboxLimits, build_store, sandbox_store_limits};

    /// Sleeps for `ns` through `pollable.block` (what `std::thread::sleep` compiles to) or
    /// through `poll`.
    const SLEEPER: &str = r#"(component
        (import "wasi:io/poll@0.2.0" (instance $poll
            (export "pollable" (type $p (sub resource)))
            (export "[method]pollable.block" (func (param "self" (borrow $p))))
            (export "poll" (func (param "in" (list (borrow $p))) (result (list u32))))))
        (alias export $poll "pollable" (type $pollable))
        (import "wasi:clocks/monotonic-clock@0.2.0" (instance $clock
            (alias outer 1 $pollable (type $outer))
            (export "pollable" (type $p (eq $outer)))
            (export "subscribe-duration" (func (param "when" u64) (result (own $p))))))
        (core module $libc
            (memory (export "memory") 1)
            (func (export "realloc") (param i32 i32 i32 i32) (result i32) i32.const 1024))
        (core instance $libc (instantiate $libc))
        (core func $subscribe (canon lower (func $clock "subscribe-duration")))
        (core func $block (canon lower (func $poll "[method]pollable.block")))
        (core func $wait (canon lower (func $poll "poll")
            (memory (core memory $libc "memory")) (realloc (core func $libc "realloc"))))
        (core module $m
            (import "host" "memory" (memory 1))
            (import "host" "subscribe" (func $subscribe (param i64) (result i32)))
            (import "host" "block" (func $block (param i32)))
            (import "host" "poll" (func $poll (param i32 i32 i32)))
            (func (export "block") (param i64)
                (call $block (call $subscribe (local.get 0))))
            (func (export "poll") (param i64)
                (i32.store (i32.const 0) (call $subscribe (local.get 0)))
                (call $poll (i32.const 0) (i32.const 1) (i32.const 16))))
        (core instance $i (instantiate $m (with "host" (instance
            (export "memory" (memory $libc "memory"))
            (export "subscribe" (func $subscribe))
            (export "block" (func $block))
            (export "poll" (func $wait))))))
        (func (export "block") (param "ns" u64) (canon lift (core func $i "block")))
        (func (export "poll") (param "ns" u64) (canon lift (core func $i "poll"))))"#;

    fn sleep(export: &'static str, duration: Duration) -> Result<(), String> {
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let dir = tempfile::tempdir().unwrap();
            let host = PluginHost::new(dir.path()).unwrap();
            let limits = SandboxLimits::default();
            let mut store = build_store(
                &host.engine,
                WasiCtxBuilder::new().build(),
                Arc::from([]),
                Arc::clone(&host.typeset),
                sandbox_store_limits(&limits),
                (limits.fuel_per_call, limits.epoch_deadline_ticks),
                limits,
            );
            let component = Component::new(&host.engine, wat::parse_str(SLEEPER).unwrap()).unwrap();
            let instance = host.linker.instantiate(&mut store, &component).unwrap();
            let run = instance
                .get_typed_func::<(u64,), ()>(&mut store, export)
                .unwrap();
            let nanos = u64::try_from(duration.as_nanos()).unwrap();
            let result = run.call(&mut store, (nanos,));
            let _ = sender.send(result.map_err(|e| format!("{e:#}")));
        });
        receiver
            .recv_timeout(Duration::from_secs(60))
            .expect("the call holds its thread")
    }

    #[test]
    fn a_plugin_that_waits_is_stopped_at_once() {
        for export in ["block", "poll"] {
            let error = sleep(export, Duration::from_secs(3600)).unwrap_err();
            assert!(error.contains(super::WAITING), "{export}: {error}");
        }
    }

    #[test]
    fn something_that_is_ready_still_answers() {
        for export in ["block", "poll"] {
            sleep(export, Duration::ZERO).unwrap();
        }
    }
}
