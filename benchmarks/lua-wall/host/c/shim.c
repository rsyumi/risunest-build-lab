/* Holds one instance of the guest, serves its imports and turns a trap into a result. */
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "guest.h"
#include "wasm-rt-impl.h"
#include "wasm-rt-exceptions.h"

#ifdef _WIN32
#include <windows.h>
#include <psapi.h>
#else
#include <pthread.h>
#include <sys/mman.h>
#include <unistd.h>
#endif
#ifdef __APPLE__
#include <mach/mach.h>
#endif

#define ENDED ((size_t)-1)
#define WASI_BADF 8
#define WASI_NOSYS 52

uint32_t wall_host_clock(void* host, uint64_t* nanoseconds);
size_t wall_host_serve(void* host, uint32_t id, const uint8_t* arguments, size_t count, uint8_t* out, size_t room);
const uint8_t* wall_host_reply(void* host, size_t* count);

/* The generated loops look at `stop`, which comes first (WALL_LOOP). */
struct w2c_env { volatile uint32_t stop; struct wall* wall; };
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
u32 w2c_env_wall_host(struct w2c_env* env, u32 id, u32 arguments, u32 count, u32 out, u32 room) {
  wall* own = env->wall;
  const uint8_t* from = range(own, arguments, count);
  uint8_t* to = range(own, out, room);
  size_t size = wall_host_serve(own->host, id, from, count, to, room);
  if (size == ENDED || size > UINT32_MAX) wasm_rt_trap(WASM_RT_TRAP_UNREACHABLE);
  return (u32)size;
}

void w2c_env_wall_take(struct w2c_env* env, u32 out) {
  wall* own = env->wall;
  size_t count;
  const uint8_t* reply = wall_host_reply(own->host, &count);
  memcpy(range(own, out, count), reply, count);
}

u32 w2c_wasi__snapshot__preview1_clock_time_get(struct w2c_wasi__snapshot__preview1* wasi, u32 id, u64 precision, u32 out) {
  wall* own = wasi->wall;
  uint64_t now;
  (void)id; (void)precision;
  if (wall_host_clock(own->host, &now)) wasm_rt_trap(WASM_RT_TRAP_UNREACHABLE);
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

/* Entries may nest, one engine inside a host function of another. */
#define ENTER(failed)                              \
  wasm_rt_jmp_buf outer = g_wasm_rt_jmp_buf;       \
  WASM_RT_UNWIND_TARGET* target = wasm_rt_get_unwind_target(); \
  ENTER_DEPTH                                      \
  wasm_rt_trap_t trap = (wasm_rt_trap_t)wasm_rt_impl_try(); \
  if (trap != WASM_RT_TRAP_NONE) { LEAVE; failed }
#if WASM_RT_STACK_DEPTH_COUNT
#define ENTER_DEPTH uint32_t depth = wasm_rt_saved_call_stack_depth;
#define LEAVE_DEPTH wasm_rt_saved_call_stack_depth = depth;
#else
#define ENTER_DEPTH
#define LEAVE_DEPTH
#endif
#define LEAVE do { g_wasm_rt_jmp_buf = outer; wasm_rt_set_unwind_target(target); LEAVE_DEPTH } while (0)

wall* wall_open(void* host, uint32_t* error) {
  started();
#if WASM_RT_STACK_EXHAUSTION_HANDLER
  if (!wasm_rt_is_initialized()) wasm_rt_init_thread();
#endif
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
  u32 start = w2c_guest_wall_alloc(&own->guest, (u32)count);
  memcpy(range(own, start, count), input, count);
  u64 reply = w2c_guest_wall_call(&own->guest, operation, start, (u32)count);
  own->reply = (u32)reply;
  own->count = (u32)(reply >> 32);
  *room = own->count;
  *output = range(own, own->reply, own->count);
  LEAVE;
  return 0;
}

uint32_t wall_release(wall* own) {
  ENTER({ return (uint32_t)trap; })
  w2c_guest_wall_free(&own->guest, own->reply, own->count);
  LEAVE;
  return 0;
}

/* From any thread, while the engine is open. */
void wall_stop(wall* own) { own->env.stop = 1; }
size_t wall_bytes(wall* own) { return (size_t)w2c_guest_memory(&own->guest)->size; }
void wall_close(wall* own) { wasm2c_guest_free(&own->guest); free(own); }

uint32_t wall_reserve_probe(size_t bytes, uint32_t most) {
  void** blocks = calloc(most, sizeof(void*));
  uint32_t count = 0;
  if (!blocks) return 0;
  for (; count < most; count++) {
#ifdef _WIN32
    void* block = VirtualAlloc(NULL, bytes, MEM_RESERVE, PAGE_NOACCESS);
    if (!block) break;
#else
    void* block = mmap(NULL, bytes, PROT_NONE, MAP_ANONYMOUS | MAP_PRIVATE, -1, 0);
    if (block == MAP_FAILED) break;
#endif
    blocks[count] = block;
  }
  for (uint32_t i = 0; i < count; i++) {
#ifdef _WIN32
    VirtualFree(blocks[i], 0, MEM_RELEASE);
#else
    munmap(blocks[i], bytes);
#endif
  }
  free(blocks);
  return count;
}

/* The memory that counts against the process, in bytes. */
uint64_t wall_footprint(void) {
#if defined(_WIN32)
  PROCESS_MEMORY_COUNTERS_EX counters;
  return GetProcessMemoryInfo(GetCurrentProcess(), (PROCESS_MEMORY_COUNTERS*)&counters, sizeof(counters)) ? counters.PrivateUsage : 0;
#elif defined(__APPLE__)
  task_vm_info_data_t info;
  mach_msg_type_number_t count = TASK_VM_INFO_COUNT;
  return task_info(mach_task_self(), TASK_VM_INFO, (task_info_t)&info, &count) == KERN_SUCCESS ? info.phys_footprint : 0;
#else
  unsigned long long pages = 0, resident = 0, shared = 0;
  FILE* file = fopen("/proc/self/statm", "r");
  if (!file) return 0;
  if (fscanf(file, "%llu %llu %llu", &pages, &resident, &shared) != 3) resident = shared = 0;
  fclose(file);
  return (resident - shared) * (uint64_t)sysconf(_SC_PAGESIZE);
#endif
}
