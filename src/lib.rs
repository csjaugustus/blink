//! The `fih` shared types and Lua API library.
//!
//! As an `rlib`, the `fih` daemon binary links against this library for wire
//! types, command definitions, and the shared Lua API (`fih.window.*`,
//! `fih.workspace.*`, `fih.mouse.*`).
//!
//! When built with `--lib --no-default-features --features module,lua54` (or
//! another Lua ABI feature such as `luajit`, `lua53`, `lua52`, `lua55`), this
//! target also produces the loadable `cdylib` (`libfih.dylib` / `fih.so`)
//! exposing `luaopen_fih` for external Lua scripts (`require("fih")`).

#![allow(
    clippy::needless_pass_by_value,
    reason = "mlua callback signatures are by-value by contract"
)]

pub mod types;

#[cfg(feature = "lua-base")]
pub mod lua {
    #[path = "client.rs"]
    pub mod client;
    #[path = "shared.rs"]
    pub mod shared;
}
