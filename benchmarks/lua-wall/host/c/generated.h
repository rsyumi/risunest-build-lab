#if WALL_LOOP_CHECK
#define WALL_LOOP if (UNLIKELY(*(volatile u32*)instance->w2c_env_instance)) wasm_rt_trap(WASM_RT_TRAP_UNREACHABLE);
#else
#define WALL_LOOP
#endif

/* A throw skips the epilogues of the calls it leaves, so a catch restores their count. */
#if WASM_RT_STACK_DEPTH_COUNT
#define WALL_SAVE(target) (target).depth = wasm_rt_call_stack_depth
#define WALL_RESTORE(target) wasm_rt_call_stack_depth = (target).depth
#else
#define WALL_SAVE(target) (void)0
#define WALL_RESTORE(target) (void)0
#endif
/* Without a frame Windows restores the registers only, and does not unwind frames that have nothing to unwind. */
#ifdef _WIN32
#define WALL_PLAIN(target) (((_JUMP_BUFFER*)(target).buffer)->Frame = 0, 0)
#else
#define WALL_PLAIN(target) 0
#endif
#undef wasm_rt_try
#define wasm_rt_try(target) (WALL_SAVE(target), WASM_RT_SETJMP_EXN(target) ? (WALL_RESTORE(target), 1) : WALL_PLAIN(target))
