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
    syscalls, futexes, thread-local blocks (`tls.rs`), and talking to
    services:
    - `ipc.rs`: handles, channels, the wire encoding and calls, written out
      by hand, since std can't depend on the OS's crates;
    - `services.rs`: the namespace and the services std uses;
    - `mounts.rs`: which mount a path is on;
    - `info.rs`: the arguments, environment and working directory a
      program starts with.
  - `sys/fs`, `sys/net/connection`, `sys/process`, `sys/args`, `sys/env`,
    `sys/paths`: files, sockets, `Command` and the rest, over those.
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
3. Done: services.
   - `fs` over `files`: namespace entries named like paths (`/data`) are the
     directories.
   - `net` over `net`: TCP, listening, UDP, name lookup.
   - `SystemTime` from `clock`, and randomness from `rng`.
   - Arguments, the environment and the working directory, from an info
     block `process_create` carries.
   - `Command`: a program by name, sharing the parent's namespace.
   - Pipes: channels. A child's standard streams are startup handles, and
     the info block says which is which. So `Stdio::piped`, `output()`,
     chaining children, `std::io::pipe`, and `kill` all work.
   - Symbolic links: the filesystem has them, and `files` follows them
     inside a connection's view, so a link never leads out of it.
   - A file as a child's stdin, stdout or stderr: a pipe to it, and a
     thread copying, which waiting for the child waits for too. Pipes can
     be cloned (a duplicate of their handle).
   - Not yet: hard links, a connection's local address, and stdin for a
     program nobody gave one.
4. Under way: wasmtime with Cranelift, and `kirin-pkg`, on the OS.
   - Done: `wasmc` (the `wasm` repo's compiler) built with this std, as the
     boot module `wasmc`. On the OS it compiles exactly what the build
     machine does, byte for byte (`std-io` checks it). wasmtime's platform
     functions are shared with the WebAssembly host (`wasm-config`'s
     `platform`).
   - Done: the WebAssembly host is a std program (`wasm/host`). It runs
     `.cwasm`, and compiles `.wasm` and `.wat` first. A WASI program's
     output is the host's own, so it goes through pipes. Everything is
     compiled for `x86_64-tesseract`, the one name wasmtime will run.
   - Done: `rt` works inside std programs (its `std` feature), so they get
     the OS's typed service clients.
   - Done: `kirin` (the CLI, with `kirin-pkg`) runs on the OS. It builds a
     package there:
     - sources fetched through `fetch` and checked by sha256;
     - `.tar`/`.tar.gz` unpacked in Rust, links and long names included;
     - steps run by a small runner, since there's no shell yet: `&&`,
       quotes, `$vars`, `cd`, `mkdir`, `cp`, `echo`, and programs by name.

     What it builds runs, and a second build finds it built.
   - Done: steps in Kirin (decisions D2), and `pkg:install … os` builds
     into `/store` and makes a generation of the profile (`/system/profile`
     links to it, decisions D3), through the files service's `builder`
     role.
   - Done: the builder service holds that role alone. `kirin` hands it a
     package's folder when it can't change `/store` itself.
   - Done: bash (brush, decisions D16) for shell steps.
   - Done: clang as WebAssembly (`wasm/packages/clang.kirin`) compiles and
     links C on the OS, and what it makes runs (`std-io` checks it when
     clang is installed). Its package ships its native code
     (`bin/llvm.cwasm`, `wasm/packages/system.kirin`).
   - Done: `kirin:build`'s `c-project` is Kirin steps (`glob`, `parallel`,
     `run`), the same on both sides.

## Working on it

Edit the sources in the toolchain copy
(`os/target/tesseract-toolchain/lib/rustlib/src/rust/library`). New files
go in `library/` here. Then run `cargo xtask std-patch`, which writes the
changes to std's existing files back into the patch. A toolchain bump means
regenerating the patch against the new sources.
