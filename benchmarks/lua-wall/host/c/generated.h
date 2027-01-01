
#include "guard.h"
#define WALL_GUARD ((wall_guard*)instance->w2c_env_instance)

#if WALL_LOOP_CHECK
#define WALL_LOOP if (UNLIKELY(WALL_GUARD->stop)) wasm_rt_trap(WASM_RT_TRAP_UNREACHABLE);
#else
#define WALL_LOOP
#endif

/* The stack is measured and not counted in calls. A count would have to be restored after each throw. */
static inline uintptr_t wall_stack(void) {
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
#define FUNC_PROLOGUE if (UNLIKELY(wall_stack() < WALL_GUARD->low)) TRAP(EXHAUSTION)
#define FUNC_EPILOGUE

/* Thread-local storage is a function call on some systems, so the innermost `try` is kept with the engine. */
#define wasm_rt_get_unwind_target() (WALL_GUARD->target)
#define wasm_rt_set_unwind_target(next) (WALL_GUARD->target = (next))
#define wasm_rt_throw() do { wasm_rt_jmp_buf* to = WALL_GUARD->target; WASM_RT_LONGJMP(*to, WASM_RT_TRAP_UNCAUGHT_EXCEPTION); } while (0)

/* Without a frame Windows restores the registers only, and does not unwind frames that have nothing to unwind. */
#ifdef _WIN32
#undef wasm_rt_try
#define wasm_rt_try(target) (WASM_RT_SETJMP_EXN(target) ? 1 : (((_JUMP_BUFFER*)(target).buffer)->Frame = 0, 0))
#endif
