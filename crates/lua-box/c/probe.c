/* For the tests of this crate. Nothing else refers to this file, so no program holds it. */
#include "shim.h"
#include <string.h>

uintptr_t lua_box_probe_stack(void) {
  uintptr_t low, high;
  lua_box_thread(&low, &high);
  return low;
}

/* Calls through the table no longer find a function, as after a wrong function pointer. */
void lua_box_probe_table(lua_box* own) {
  wasm_rt_funcref_table_t* table = &own->guest.w2c_0x5F_indirect_function_table;
  memset(table->data, 0, table->size * sizeof(*table->data));
}
