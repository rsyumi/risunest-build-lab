/* Holds one instance of the guest, serves its imports and turns a trap into a result. */
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "guest.h"
#include "guard.h"
#include "wasm-rt-impl.h"
#include "wasm-rt-exceptions.h"

#ifdef _WIN32
#include <windows.h>
#else
#include <pthread.h>
#endif

#define ENDED ((size_t)-1)
#define WASI_BADF 8
#define WASI_NOSYS 52

uint32_t box_host_clock(void* host, uint64_t* nanoseconds);
size_t box_host_serve(void* host, uint32_t id, const uint8_t* arguments, size_t count, uint8_t* out, size_t room);
const uint8_t* box_host_reply(void* host, size_t* count);

struct w2c_env { box_guard guard; struct wall* wall; };
struct w2c_wasi__snapshot__preview1 { struct wall* wall; };

typedef struct wall {
  w2c_guest guest;
  struct w2c_env env;
  struct w2c_wasi__snapshot__preview1 wasi;
  void* host;
  uint32_t reply, count;
} wall;

/* A range of the guest's memory, or a trap. */
static uint8_t* range(wall* own, uint32_t start, uint64_t count) {
  wasm_rt_memory_t* memory = w2c_guest_memory(&own->guest);
  if (count > memory->size || start > memory->size - count) wasm_rt_trap(WASM_RT_TRAP_OOB);
  return memory->data + start;
}

/* No Rust frame is on the stack when one of these traps. */
u32 w2c_env_box_host(struct w2c_env* env, u32 id, u32 arguments, u32 count, u32 out, u32 room) {
  wall* own = env->wall;
  const uint8_t* from = range(own, arguments, count);
  uint8_t* to = range(own, out, room);
  size_t size = box_host_serve(own->host, id, from, count, to, room);
  if (size == ENDED || size > UINT32_MAX) wasm_rt_trap(WASM_RT_TRAP_UNREACHABLE);
  return (u32)size;
}

void w2c_env_box_take(struct w2c_env* env, u32 out) {
  wall* own = env->wall;
  size_t count;
  const uint8_t* reply = box_host_reply(own->host, &count);
  memcpy(range(own, out, count), reply, count);
}

u32 w2c_wasi__snapshot__preview1_clock_time_get(struct w2c_wasi__snapshot__preview1* wasi, u32 id, u64 precision, u32 out) {
  wall* own = wasi->wall;
  uint64_t now;
  (void)id; (void)precision;
  if (box_host_clock(own->host, &now)) wasm_rt_trap(WASM_RT_TRAP_UNREACHABLE);
  memcpy(range(own, out, 8), &now, 8);
  return 0;
}

#include "stubs.inc"

#ifdef _WIN32
static INIT_ONCE once = INIT_ONCE_STATIC_INIT;
static BOOL CALLBACK start(PINIT_ONCE own, PVOID argument, PVOID* context) { (void)own; (void)argument; (void)context; wasm_rt_init(); return TRUE; }
static void started(void) { InitOnceExecuteOnce(&once, start, NULL, NULL); }
#else
static pthread_once_t once = PTHREAD_ONCE_INIT;
static void started(void) { pthread_once(&once, wasm_rt_init); }
#endif

/* What the guest may use of the stack. The app's Lua thread has 8 MiB, and the host functions need some of it. */
#define STACK_BYTES (6 << 20)

/* Entries may nest, one engine inside a host function of another. */
#define ENTER(failed)                                       \
  wasm_rt_jmp_buf outer = g_wasm_rt_jmp_buf;                \
  box_guard before = own->env.guard;                       \
  own->env.guard.low = (uintptr_t)&before - STACK_BYTES;    \
  wasm_rt_trap_t trap = (wasm_rt_trap_t)wasm_rt_impl_try(); \
  own->env.guard.target = &g_wasm_rt_jmp_buf;               \
  if (trap != WASM_RT_TRAP_NONE) { LEAVE; failed }
#define LEAVE do { g_wasm_rt_jmp_buf = outer; own->env.guard.target = before.target; own->env.guard.low = before.low; } while (0)

wall* wall_open(void* host, uint32_t* error) {
  started();
  wall* volatile own = calloc(1, sizeof(wall));
  if (!own) { *error = 1000; return NULL; }
  own->host = host;
  own->env.wall = own;
  own->wasi.wall = own;
  ENTER({ *error = (uint32_t)trap; free(own); return NULL; })
  wasm2c_guest_instantiate(&own->guest, &own->env, &own->wasi);
  w2c_guest_0x5Finitialize(&own->guest);
  LEAVE;
  return own;
}

uint32_t wall_invoke(wall* own, uint32_t operation, const uint8_t* input, size_t count, const uint8_t** output, size_t* room) {
  ENTER({ return (uint32_t)trap; })
  if (count > INT32_MAX) wasm_rt_trap(WASM_RT_TRAP_OOB);
  u32 start = w2c_guest_box_alloc(&own->guest, (u32)count);
  memcpy(range(own, start, count), input, count);
  u64 reply = w2c_guest_box_call(&own->guest, operation, start, (u32)count);
  own->reply = (u32)reply;
  own->count = (u32)(reply >> 32);
  *room = own->count;
  *output = range(own, own->reply, own->count);
  LEAVE;
  return 0;
}

uint32_t wall_release(wall* own) {
  ENTER({ return (uint32_t)trap; })
  w2c_guest_box_free(&own->guest, own->reply, own->count);
  LEAVE;
  return 0;
}

/* From any thread, while the engine is open. */
void wall_stop(wall* own) { own->env.guard.stop = 1; }
size_t wall_bytes(wall* own) { return (size_t)w2c_guest_memory(&own->guest)->size; }
void wall_close(wall* own) { wasm2c_guest_free(&own->guest); free(own); }
