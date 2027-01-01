#ifndef WALL_GUARD_H_
#define WALL_GUARD_H_
#include "wasm-rt.h"

/* What the host keeps beside an engine, for the generated code. It comes first in `struct w2c_env`. */
typedef struct wall_guard {
  volatile uint32_t stop;  /* Every loop looks at it. */
  uintptr_t low;           /* The lowest stack address the guest may use. */
  wasm_rt_jmp_buf* target; /* The innermost `try`. */
} wall_guard;
#endif
