# std

Rust's standard library for Tesseract: `target_os = "tesseract"`.

There's no compiler fork. Rust takes the OS from the target file
(`x86_64-tesseract.json`: userspace's target with `"os": "tesseract"`), and
`cargo -Zbuild-std` builds `std` from source. `cargo xtask` makes a copy of
the pinned toolchain, `os/target/tesseract-toolchain`. The copy is
hard-linked, so it costs no disk, and its library sources carry the port:

- `patches/library.patch`: the lines in std's own files that pick
  Tesseract's code (its arm in each per-OS switch). Kept small.
- `library/`: that code, as new files laid over the sources.
  - `std/src/sys/pal/tesseract`: the entry point (`_start`), exit,
    syscalls, futexes, and thread-local blocks (`tls.rs`).
  - `sys/thread/tesseract.rs`: `std::thread`.
  - `sys/alloc/tesseract.rs`: the heap, dlmalloc over `vm_allocate`.
  - `sys/stdio/tesseract.rs`: stdout and stderr go to the kernel log.
  - `sys/time`, `sys/random`, `sys/io/error`: the rest of the
    per-OS code.
  - `std/src/os/tesseract`: `std::os::tesseract`, the startup handles, the
    namespace, and raw syscalls.
- The OS's `abi` crate, copied in as `tesseract-abi`: std's syscall numbers
  and statuses.

`linker/` holds the program layout. It's userspace's, plus a `PT_TLS` segment
and the ELF headers mapped with the code, where std finds that segment.

`programs/` holds programs built with the port, its tests for now. `cargo xtask
build` puts them in the boot image, and the kernel test `std_works` runs
them.

## Status

The steps are in `docs` (decisions D15).

1. Done: hello world and the basics. The heap, collections, formatting,
   `Instant`, panics (message to the log, exit code 134), and exit codes.
2. Done: threads.
   - `std::thread`: spawn, join, detach, names, stack sizes, sleep, yield,
     park, `available_parallelism`.
   - Std's futex-based `Mutex`, `Condvar`, `RwLock` and `Once`.
   - Native `thread_local!` (the FS register), with destructors.
   - `process::exit` ends every thread, and a fault in one thread kills the
     process.
3. Services: `fs` over `files`, `net` over `net`, `Command`, stdin,
   `SystemTime` from `clock`, and randomness from `rng`.
4. wasmtime with Cranelift, and `kirin-pkg`, on the OS.

## Working on it

Edit the sources in the toolchain copy
(`os/target/tesseract-toolchain/lib/rustlib/src/rust/library`). New files
go in `library/` here. Then run `cargo xtask std-patch`, which writes the
changes to std's existing files back into the patch. A toolchain bump means
regenerating the patch against the new sources.
