# Decisions: std

What was chosen and why, newest last. The design says how things work; this
says what was chosen and what was left open. **Proposed** marks a choice made
to keep moving that is still open to change. Numbers are the whole system's:
[the index](https://github.com/Grimlace/tesseract-meta/blob/HEAD/docs/README.md) says where each is.

## D15. Rust's std, then building on the OS (2026-11)

Building software on Tesseract needs a compiler that runs on it, and
wasmtime only compiles (Cranelift) with `std`. So the `std` port comes
first, ahead of process spawning, pipes and a builder service.

- **No compiler fork.** The target is a file (`x86_64-tesseract.json`,
  `target_os = "tesseract"`), and std is built from source
  (`-Zbuild-std`). It comes from a hard-linked copy of the pinned
  toolchain with patched sources: a small patch that picks our code in
  std's per-OS switches, plus our code as new files (the `std` repo,
  following Motor OS, the last OS added upstream).
- **std speaks the OS's own interfaces**: syscalls from the `abi` crate,
  and services over channels for files, sockets, time and processes.
  There's no libc, and the "file descriptors" are handles.
- **Steps:**
  1. The basics.
  2. Threads: per-thread variables and a futex in the kernel.
  3. Services: files, network, processes, the clock and randomness.
  4. wasmtime with Cranelift, and `kirin-pkg`, on the OS.

*Built:* steps 1 and 2.
- **Step 1.** The heap is dlmalloc over `vm_allocate`, stdout and stderr go
  to the log (one entry a line), `Instant` uses the kernel clock, and
  panics abort with code 134. For now `SystemTime` counts from boot.
- **Step 2: the kernel.** Processes have threads (`thread_create`), each
  with a thread pointer (the FS base, switched with the thread) and an exit
  word, which the kernel clears and wakes when the thread ends. Futexes
  are keyed by process and address. `process_exit` marks the process
  dying: its threads end at their next kernel entry or tick, and it ends
  with the last.
  - With threads on several CPUs, freed user pages (`vm_free`, and a memory
    object's when it goes) wait in the TLB quarantine like kernel stacks.
  - The call-reply wait queue is now per thread.
- **Step 2: std.** Threads, the futex-based locks, and native
  `thread_local!`. TLS is variant II, local-exec: each thread has a copy of
  the program's `PT_TLS` segment, found through its mapped ELF headers.
- **Step 3: services.** std talks to services itself: it has its own small
  copy of the wire encoding and protocol, since it can't depend on the OS's
  crates.
  - **Files:** namespace entries named like paths (`/data`) are mounts, the
    WebAssembly host's rule. A `File` is a path and a position, as `files`
    is path-based.
  - **Sockets** are `net`'s channels.
  - **Time and randomness:** `SystemTime` comes from `clock` (asked again
    each minute), randomness from `rng`.
  - **Starting programs:** `process_create` takes an opaque info block,
    std's arguments, environment and working directory (`process_info`
    reads it back). The namespace protocol gained `share`, a second
    connection to the same view, which `Command` hands the child.
  - **Pipes** are channels: a child's streams are startup handles, which
    the info block names. `process_kill` ends a process from outside (its
    handle needs `MANAGE`; the creator's has it).
  - **Symbolic links** are a node kind of the filesystem (an object
    holding the target). `files` resolves every path in the connection's
    view: an absolute target starts at the view, `..` stops there, and at
    most 40 links are followed in a row. So a link can't lead out of a
    jail, and one into `/store` is still read-only. Collecting keeps what
    a link in a profile names.
  - **Not yet:** a connection's local address.
- **Step 4, third part:** Kirin packages build on the OS. `kirin` (the
  CLI, with `kirin-pkg`) is built with std: sources come through `fetch`
  (and are checked by sha256); `.tar` and `.tar.gz` unpack in Rust, with a
  small reader of its own (the `tar` crate assumes Unix); steps run in a
  small runner instead of `sh`. The store is still `kirin-pkg`'s own
  layout under `$KIRIN_STORE`; writing the OS's `/store` needs a builder
  service that alone may.
- **Step 4, second part:** the WebAssembly host moved to std (`wasm/host`)
  and compiles what it isn't given precompiled. Native code is compiled
  for `x86_64-tesseract`: wasmtime runs only code compiled for its own
  host's name, which for a std build is that. `rt` gained a `std` feature
  (std's entry, heap and panic handler; std's namespace connection).
- **Step 4, first part:** wasmtime with Cranelift runs on the OS. `wasmc`,
  built with std for `x86_64-tesseract`, compiles `.wasm` and `.wat` to
  `.cwasm` byte for byte as the build machine does: 12 ms for the test
  module under KVM, a third of a second under emulation.
  - **Found on the way (step 3):** `net` reported a connection only while it was
    `Established`. A server that answers and closes at once (`CloseWait`
    by the time `net` looked) left the connect waiting until it timed out.
    That made `fetch` flaky under emulation.
