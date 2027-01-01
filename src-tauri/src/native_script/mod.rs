// The scope over the store, its raw variables and their projection serve the tests of the Lua engine only.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) mod access;

mod lua_scalar_adapter;
#[cfg(test)]
mod lua_scalar_adapter_tests;

mod lua_edit;
mod lua_engines;
#[cfg(test)]
mod lua_edit_tests;

mod lua_model_call;

pub(crate) mod lua_syntax;

#[cfg_attr(not(test), allow(dead_code))]
mod lua_values;
#[cfg(test)]
mod lua_values_tests;

mod lua_view;
pub(crate) use lua_view::{apply_cbs_view, bound_elsewhere, cloned_field, lore_start, put_lore, ConversationSnapshot};
#[cfg(test)]
pub(crate) use lua_view::Assigned;
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) mod lua_variables;
pub(crate) mod lua_thread;
pub(crate) mod input;
pub(crate) mod input_host;
