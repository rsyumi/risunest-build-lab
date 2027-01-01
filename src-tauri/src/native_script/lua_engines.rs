//! Which Lua engine runs the scripts. No other module of the app names one.
use risunest_lua_box::BOX;
use risunest_lua_engine::Engine;
use risunest_native_lua_experimental::NATIVE;

/// The engines this build holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// Lua with a memory of its own, which it cannot leave.
    Box,
    /// Lua in the memory of the app.
    #[cfg_attr(not(test), expect(dead_code, reason = "no platform runs it, and nobody can choose yet"))]
    Native,
}

/// The kind a platform runs. A choice of the user would come before it in [`engine`].
const DEFAULT: Kind = Kind::Native;

impl Kind {
    fn engine(self) -> &'static dyn Engine {
        match self { Self::Box => BOX, Self::Native => NATIVE }
    }
}

pub(super) fn engine() -> &'static dyn Engine { kind().engine() }

#[cfg(not(test))]
fn kind() -> Kind { DEFAULT }

/// The tests of the app run on any engine of the build. This variable names it as [`Engine::about`] does.
#[cfg(test)]
fn kind() -> Kind {
    const ALL: [Kind; 2] = [Kind::Box, Kind::Native];
    static KIND: std::sync::OnceLock<Kind> = std::sync::OnceLock::new();
    *KIND.get_or_init(|| match std::env::var("RISUNEST_TEST_LUA_ENGINE") {
        Ok(name) => ALL.into_iter().find(|kind| kind.engine().about().name == name).unwrap_or_else(|| panic!("no Lua engine is named {name}")),
        Err(_) => DEFAULT,
    })
}

/// Whether the scripts of `engine` may load what `string.dump` made, as they may in the page. Lua does not check such a
/// package, and a damaged one breaks the engine that runs it. Where that breaks the app too, nothing may allow it.
pub(super) fn packed(engine: &dyn Engine) -> bool { engine.about().isolated }
