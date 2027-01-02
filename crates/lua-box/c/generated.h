/* What the generated code does in its own way. Its last header includes this one. */
#include "guard.h"
#define LUA_BOX_GUARD ((lua_box_guard*)instance->w2c_env_instance)

/* Stands at every place a loop jumps back to. */
#define BOX_LOOP if (UNLIKELY(LUA_BOX_GUARD->stop)) wasm_rt_trap(WASM_RT_TRAP_UNREACHABLE);

/* The stack is measured and not counted in calls. A count would have to be restored after each throw. */
static inline uintptr_t lua_box_stack(void) {
#if defined(_MSC_VER) && !defined(__clang__)
  return (uintptr_t)_AddressOfReturnAddress();
#elif defined(__aarch64__)
  uintptr_t at; __asm__("mov %0, sp" : "=r"(at)); return at;
#elif defined(__x86_64__)
  uintptr_t at; __asm__("movq %%rsp, %0" : "=r"(at)); return at;
#else
  return (uintptr_t)__builtin_frame_address(0);
#endif
}
#undef FUNC_PROLOGUE
#undef FUNC_EPILOGUE
#define FUNC_PROLOGUE if (UNLIKELY(lua_box_stack() < LUA_BOX_GUARD->low)) TRAP(EXHAUSTION)
#define FUNC_EPILOGUE

/* Thread-local storage is a function call on some systems, so the innermost `try` is kept with the engine. */
#define wasm_rt_get_unwind_target() (LUA_BOX_GUARD->target)
#define wasm_rt_set_unwind_target(next) (LUA_BOX_GUARD->target = (next))
#define wasm_rt_throw() do { wasm_rt_jmp_buf* to = LUA_BOX_GUARD->target; WASM_RT_LONGJMP(*to, WASM_RT_TRAP_UNCAUGHT_EXCEPTION); } while (0)

/* Without a frame Windows restores the registers only, and does not unwind frames that have nothing to unwind. On ARM64 it
   always unwinds. */
#if defined(_WIN32) && defined(_M_X64)
#undef wasm_rt_try
#define wasm_rt_try(target) (WASM_RT_SETJMP_EXN(target) ? 1 : (((_JUMP_BUFFER*)(target).buffer)->Frame = 0, 0))
#endif
