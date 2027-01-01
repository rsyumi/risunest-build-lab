#ifndef LUA_BOX_MEMORY_H_
#define LUA_BOX_MEMORY_H_
#include "wasm-rt.h"

/* Whether the host lets this memory take so many bytes more. */
bool lua_box_admit(wasm_rt_memory_t* memory, size_t bytes);
/* Gives bytes back, `unused` when the system had none for them. */
void lua_box_refund(wasm_rt_memory_t* memory, size_t bytes, bool unused);
#endif
