#ifndef LUA_BOX_GUARD_H_
#define LUA_BOX_GUARD_H_
#include "wasm-rt.h"

/* What the host keeps beside an engine, for the generated code. It comes first in `struct w2c_env`. */
typedef struct lua_box_guard {
  volatile uint32_t stop;  /* Every loop of the guest looks at it. Any thread may set it. */
  uintptr_t low;           /* The lowest stack address the guest may use. */
  wasm_rt_jmp_buf* target; /* The innermost `try`. */
} lua_box_guard;
#endif
