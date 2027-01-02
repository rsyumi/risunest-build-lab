/* Holds one instance of the guest, serves its imports and turns a trap into a result. */
#if defined(__linux__) && !defined(_GNU_SOURCE)
/* For pthread_getattr_np. */
#define _GNU_SOURCE
#endif
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

#include "guest.h"
#include "guard.h"
#include "memory.h"
#include "shim.h"
#include "wasm-rt-impl.h"
#include "wasm-rt-exceptions.h"

#ifdef _WIN32
#include <windows.h>
#else
#include <pthread.h>
#endif

/* The host side. None of these unwinds, and all numbers that come from the guest are checked there. */
uint64_t lua_box_host_serve(void* host, uint32_t id, uint32_t start, uint32_t count, uint32_t out, uint32_t room);
uint32_t lua_box_host_take(void* host, uint32_t out, uint32_t count);
uint32_t lua_box_host_aside(void* host, uint32_t start, uint32_t count, uint32_t back, uint32_t* done);
uint32_t lua_box_host_clock(void* host, uint32_t id, uint64_t* nanoseconds);
uint32_t lua_box_host_admit(void* host, size_t bytes);
void lua_box_host_refund(void* host, size_t bytes, uint32_t unused);

/* An answer that ends the engine. Every other one is a length, which has 32 bits. */
#define ENDED UINT64_MAX
#define WASI_BADF 8
#define WASI_NOSYS 52

/* No Rust frame is on the stack when one of the imports traps. */
#define END wasm_rt_trap(WASM_RT_TRAP_UNREACHABLE)

/* A range of the guest's memory, or a trap. */
static uint8_t* range(lua_box* own, uint32_t start, uint32_t count) {
  wasm_rt_memory_t* memory = &own->guest.w2c_memory;
  if (count > memory->size || start > memory->size - count) wasm_rt_trap(WASM_RT_TRAP_OOB);
  return memory->data + start;
}

u32 w2c_env_box_host(struct w2c_env* env, u32 id, u32 start, u32 count, u32 out, u32 room) {
  uint64_t length = lua_box_host_serve(env->own->host, id, start, count, out, room);
  if (length > UINT32_MAX) END;
  return (u32)length;
}

void w2c_env_box_take(struct w2c_env* env, u32 out, u32 count) {
  if (!lua_box_host_take(env->own->host, out, count)) END;
}

u32 w2c_env_box_aside(struct w2c_env* env, u32 start, u32 count, u32 back) {
  uint32_t done;
  if (!lua_box_host_aside(env->own->host, start, count, back, &done)) END;
  return done;
}

u32 w2c_wasi__snapshot__preview1_clock_time_get(struct w2c_wasi__snapshot__preview1* wasi, u32 id, u64 precision, u32 out) {
  uint64_t now;
  (void)precision;
  if (!lua_box_host_clock(wasi->own->host, id, &now)) END;
  memcpy(range(wasi->own, out, sizeof(now)), &now, sizeof(now));
  return 0;
}

/* What the guest's C library may ask for besides. It has no files, no arguments, no environment. */
#define WASI struct w2c_wasi__snapshot__preview1* wasi
u32 w2c_wasi__snapshot__preview1_fd_write(WASI, u32 file, u32 parts, u32 count, u32 written) { (void)wasi; (void)file; (void)parts; (void)count; (void)written; return WASI_BADF; }
u32 w2c_wasi__snapshot__preview1_fd_read(WASI, u32 file, u32 parts, u32 count, u32 read) { (void)wasi; (void)file; (void)parts; (void)count; (void)read; return WASI_BADF; }
u32 w2c_wasi__snapshot__preview1_fd_seek(WASI, u32 file, u64 offset, u32 from, u32 out) { (void)wasi; (void)file; (void)offset; (void)from; (void)out; return WASI_BADF; }
u32 w2c_wasi__snapshot__preview1_fd_close(WASI, u32 file) { (void)wasi; (void)file; return WASI_BADF; }
u32 w2c_wasi__snapshot__preview1_environ_get(WASI, u32 names, u32 values) { (void)wasi; (void)names; (void)values; return 0; }
u32 w2c_wasi__snapshot__preview1_environ_sizes_get(WASI, u32 count, u32 size) {
  memset(range(wasi->own, count, 4), 0, 4);
  memset(range(wasi->own, size, 4), 0, 4);
  return 0;
}
void w2c_wasi__snapshot__preview1_proc_exit(WASI, u32 code) { (void)wasi; (void)code; END; }
/* Lua's library for the system is in the guest, and no script gets it. */
#define ENV struct w2c_env* env
u32 w2c_env_0x5F_syscall_dup3(ENV, u32 from, u32 to, u32 flags) { (void)env; (void)from; (void)to; (void)flags; return (u32)-WASI_NOSYS; }
u32 w2c_env_0x5F_syscall_getcwd(ENV, u32 out, u32 count) { (void)env; (void)out; (void)count; return (u32)-WASI_NOSYS; }
u32 w2c_env_0x5F_syscall_renameat(ENV, u32 from, u32 name, u32 to, u32 other) { (void)env; (void)from; (void)name; (void)to; (void)other; return (u32)-WASI_NOSYS; }
u32 w2c_env_0x5F_syscall_rmdir(ENV, u32 name) { (void)env; (void)name; return (u32)-WASI_NOSYS; }
u32 w2c_env_0x5F_syscall_unlinkat(ENV, u32 from, u32 name, u32 flags) { (void)env; (void)from; (void)name; (void)flags; return (u32)-WASI_NOSYS; }
u32 w2c_env_0x5Femscripten_system(ENV, u32 command) { (void)env; (void)command; return (u32)-WASI_NOSYS; }
void w2c_env_emscripten_notify_memory_growth(struct w2c_env* env, u32 memory) { (void)env; (void)memory; }

static void* owner(wasm_rt_memory_t* memory) { return ((lua_box*)((char*)memory - offsetof(lua_box, guest.w2c_memory)))->host; }
bool lua_box_admit(wasm_rt_memory_t* memory, size_t bytes) { return lua_box_host_admit(owner(memory), bytes) != 0; }
void lua_box_refund(wasm_rt_memory_t* memory, size_t bytes, bool unused) { lua_box_host_refund(owner(memory), bytes, unused); }

#ifdef _WIN32
static INIT_ONCE once = INIT_ONCE_STATIC_INIT;
static BOOL CALLBACK start(PINIT_ONCE own, PVOID argument, PVOID* context) { (void)own; (void)argument; (void)context; wasm_rt_init(); return TRUE; }
static void started(void) { InitOnceExecuteOnce(&once, start, NULL, NULL); }

void lua_box_thread(uintptr_t* low, uintptr_t* high) {
  ULONG_PTR from, to;
  GetCurrentThreadStackLimits(&from, &to);
  *low = from; *high = to;
}
#else
static pthread_once_t once = PTHREAD_ONCE_INIT;
static void started(void) { pthread_once(&once, wasm_rt_init); }

#ifdef __APPLE__
void lua_box_thread(uintptr_t* low, uintptr_t* high) {
  *high = (uintptr_t)pthread_get_stackaddr_np(pthread_self());
  *low = *high - pthread_get_stacksize_np(pthread_self());
}
#else
void lua_box_thread(uintptr_t* low, uintptr_t* high) {
  pthread_attr_t attributes;
  void* from;
  size_t bytes;
  *low = *high = 0;
  if (pthread_getattr_np(pthread_self(), &attributes)) return;
  if (!pthread_attr_getstack(&attributes, &from, &bytes)) { *low = (uintptr_t)from; *high = *low + bytes; }
  pthread_attr_destroy(&attributes);
}
#endif
#endif

/* The lowest address the guest may use on this thread. The part below is for the functions of the app, which it calls from
   any depth: 2 MiB of the 8 MiB of a Lua thread, and a quarter of a smaller stack. */
static uintptr_t lowest(void) {
  static WASM_RT_THREAD_LOCAL uintptr_t known;
  if (!known) {
    uintptr_t low, high;
    lua_box_thread(&low, &high);
    size_t kept = (high - low) / 4, most = (size_t)2 << 20;
    known = high ? low + (kept < most ? kept : most) : UINTPTR_MAX;
  }
  return known;
}

/* As for a `try` of the guest, see generated.h. */
#if defined(_WIN32) && defined(_M_X64)
#define BARE(target) (((_JUMP_BUFFER*)(target).buffer)->Frame = 0)
#else
#define BARE(target) ((void)0)
#endif

/* Entries nest: a host function may enter the guest that called it, or another engine. */
#define ENTER(failed)                                                                  \
  wasm_rt_jmp_buf outer = g_wasm_rt_jmp_buf;                                           \
  wasm_rt_jmp_buf* target = own->env.guard.target;                                     \
  wasm_rt_trap_t trap = (wasm_rt_trap_t)WASM_RT_SETJMP(g_wasm_rt_jmp_buf);             \
  if (trap != WASM_RT_TRAP_NONE) { LEAVE; failed }                                     \
  BARE(g_wasm_rt_jmp_buf);                                                             \
  own->env.guard.low = lowest();                                                       \
  own->env.guard.target = &g_wasm_rt_jmp_buf;
#define LEAVE do { g_wasm_rt_jmp_buf = outer; own->env.guard.target = target; } while (0)

lua_box* lua_box_new(void* host) {
  started();
  lua_box* own = calloc(1, sizeof(lua_box));
  if (!own) return NULL;
  own->host = host;
  own->env.own = own;
  own->wasi.own = own;
  return own;
}

uint32_t lua_box_start(lua_box* own) {
  ENTER({ return (uint32_t)trap; })
  wasm2c_guest_instantiate(&own->guest, &own->env, &own->wasi);
  w2c_guest_0x5Finitialize(&own->guest);
  LEAVE;
  return 0;
}

uint32_t lua_box_alloc(lua_box* own, uint32_t count, uint32_t* start) {
  ENTER({ return (uint32_t)trap; })
  *start = w2c_guest_box_alloc(&own->guest, count);
  LEAVE;
  return 0;
}

/* The answer is its start, and its length in the upper half. */
uint32_t lua_box_call(lua_box* own, uint32_t operation, uint32_t count, uint64_t* answer) {
  ENTER({ return (uint32_t)trap; })
  *answer = w2c_guest_box_call(&own->guest, operation, count);
  LEAVE;
  return 0;
}

uint8_t* lua_box_memory(lua_box* own, size_t* bytes) {
  *bytes = (size_t)own->guest.w2c_memory.size;
  return own->guest.w2c_memory.data;
}

size_t lua_box_part(lua_box* own, size_t start, size_t count) { return lua_box_discard(&own->guest.w2c_memory, start, count); }

/* A full stack needs a number of its own. */
typedef char lua_box_distinct[WASM_RT_TRAP_EXHAUSTION != WASM_RT_TRAP_OOB ? 1 : -1];
const uint32_t lua_box_full_stack = WASM_RT_TRAP_EXHAUSTION;
const char* lua_box_reason(uint32_t trap) { return wasm_rt_strerror((wasm_rt_trap_t)trap); }

/* From any thread, as long as the engine is open. */
void lua_box_stop(lua_box* own) { own->env.guard.stop = 1; }

void lua_box_close(lua_box* own) { wasm2c_guest_free(&own->guest); free(own); }
