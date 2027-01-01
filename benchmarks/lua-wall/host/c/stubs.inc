/* What the guest's C library may ask for. It has no files, no arguments, no environment. */
u32 w2c_wasi__snapshot__preview1_fd__write(struct w2c_wasi__snapshot__preview1* wasi, u32 file, u32 parts, u32 count, u32 written) {
  (void)wasi; (void)file; (void)parts; (void)count; (void)written; return WASI_BADF;
}
