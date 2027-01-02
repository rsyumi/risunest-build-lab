/* For the tests of this crate. Nothing else refers to this file, so no program holds it. */
#include "shim.h"
#include "wasm-rt-impl.h"
#include <string.h>

uintptr_t lua_box_probe_stack(void) {
  uintptr_t low, high;
  lua_box_thread(&low, &high);
  return low;
}

/* Asks for the time as the guest does, which wants it at an address. */
uint32_t lua_box_probe_clock(lua_box* own, uint32_t out) {
  wasm_rt_jmp_buf outer = g_wasm_rt_jmp_buf;
  wasm_rt_trap_t trap = (wasm_rt_trap_t)WASM_RT_SETJMP(g_wasm_rt_jmp_buf);
  if (trap == WASM_RT_TRAP_NONE) w2c_wasi__snapshot__preview1_clock_time_get(&own->wasi, 1, 0, out);
  g_wasm_rt_jmp_buf = outer;
  return (uint32_t)trap;
}

/* Calls through the table no longer find a function, as after a wrong function pointer. */
void lua_box_probe_table(lua_box* own) {
  wasm_rt_funcref_table_t* table = &own->guest.w2c_0x5F_indirect_function_table;
  memset(table->data, 0, table->size * sizeof(*table->data));
}
