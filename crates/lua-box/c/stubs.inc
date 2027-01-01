/* What the guest's C library may ask for. It has no files, no arguments, no environment. */
#define WASI struct w2c_wasi__snapshot__preview1* wasi
u32 w2c_wasi__snapshot__preview1_fd_write(WASI, u32 file, u32 parts, u32 count, u32 written) { (void)wasi; (void)file; (void)parts; (void)count; (void)written; return WASI_BADF; }
u32 w2c_wasi__snapshot__preview1_fd_read(WASI, u32 file, u32 parts, u32 count, u32 read) { (void)wasi; (void)file; (void)parts; (void)count; (void)read; return WASI_BADF; }
u32 w2c_wasi__snapshot__preview1_fd_seek(WASI, u32 file, u64 offset, u32 from, u32 out) { (void)wasi; (void)file; (void)offset; (void)from; (void)out; return WASI_BADF; }
u32 w2c_wasi__snapshot__preview1_fd_close(WASI, u32 file) { (void)wasi; (void)file; return WASI_BADF; }
u32 w2c_wasi__snapshot__preview1_environ_get(WASI, u32 names, u32 values) { (void)wasi; (void)names; (void)values; return 0; }
u32 w2c_wasi__snapshot__preview1_environ_sizes_get(WASI, u32 count, u32 size) {
  memset(range(wasi->wall, count, 4), 0, 4);
  memset(range(wasi->wall, size, 4), 0, 4);
  return 0;
}
u32 w2c_env_0x5F_syscall_dup3(struct w2c_env* env, u32 from, u32 to, u32 flags) { (void)env; (void)from; (void)to; (void)flags; return (u32)-WASI_NOSYS; }
u32 w2c_env_0x5F_syscall_getcwd(struct w2c_env* env, u32 out, u32 count) { (void)env; (void)out; (void)count; return (u32)-WASI_NOSYS; }
void w2c_env_emscripten_notify_memory_growth(struct w2c_env* env, u32 memory) { (void)env; (void)memory; }
