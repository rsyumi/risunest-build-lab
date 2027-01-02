#ifndef LUA_BOX_MEMORY_H_
#define LUA_BOX_MEMORY_H_
#include "wasm-rt.h"

/* Whether the host lets this memory take so many bytes more. */
bool lua_box_admit(wasm_rt_memory_t* memory, size_t bytes);
/* Gives bytes back, `unused` when the system had none for them. */
void lua_box_refund(wasm_rt_memory_t* memory, size_t bytes, bool unused);

#define LUA_BOX_LOST SIZE_MAX
/* Gives the whole pages in a part of the memory back to the system. What is in them is lost, and they can be used again at
   once. Returns their bytes, 0 when the system did not take them, or LUA_BOX_LOST when the memory is not there any more. */
size_t lua_box_discard(wasm_rt_memory_t* memory, size_t start, size_t count);
#endif
