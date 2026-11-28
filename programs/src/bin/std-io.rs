//! std's services, checked from the inside (step 3): files under the
//! namespace's mounts, sockets through `net`, the wall clock, arguments,
//! the environment, the working directory, and `Command` (this program
//! starts itself as a child). `std-host` (userspace) runs it in a
//! namespace with `/data`, `net`, `clock` and `rng`, against the hosts
//! `cargo xtask test` puts on QEMU's network. Exits with the number of
//! failed checks.

#![feature(tesseract_os)]

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::net::{TcpListener, TcpStream, ToSocketAddrs, UdpSocket};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("child") => std::process::exit(child(&args)),
        // Pipes: echo stdin upper-cased to stdout, a line to stderr.
        Some("upper") => {
            let mut input = String::new();
            std::io::stdin().read_to_string(&mut input).unwrap();
            print!("{}", input.to_uppercase());
            eprintln!("read {} bytes", input.len());
            std::process::exit(0);
        }
        // Lots of output on both streams at once.
        Some("chatty") => {
            for i in 0..2000 {
                println!("out {i}");
                eprintln!("err {i}");
            }
            std::process::exit(0);
        }
        Some("forever") => loop {
            std::thread::sleep(Duration::from_secs(1));
        },
        _ => {}
    }
    let mut failed = 0;
    let mut check = |name: &str, ok: bool| {
        if !ok {
            eprintln!("FAILED: {name}");
            failed += 1;
        }
    };
    check("started without arguments", args.is_empty());
    environment(&mut check);
    runtime(&mut check);
    files(&mut check);
    clock(&mut check);
    network(&mut check);
    processes(&mut check);
    compiling(&mut check);
    c_compiling(&mut check);
    shell(&mut check);
    packaging(&mut check);
    println!("{failed} checks failed");
    std::process::exit(failed);
}

/// The child `processes` starts: what it got, in a file, and code 3.
fn child(args: &[String]) -> i32 {
    let var = std::env::var("CHILD_VAR").unwrap_or_default();
    let cwd = std::env::current_dir().map(|p| p.display().to_string()).unwrap_or_default();
    // Relative: in the working directory it was given.
    match fs::write(&args[2], format!("{} {var} {cwd}", args[1..].join(","))) {
        Ok(()) => 3,
        Err(_) => 4,
    }
}

/// A file's text, or "" if it can't be read.
fn text(path: &str) -> String {
    fs::read_to_string(path).unwrap_or_default()
}

fn environment(check: &mut impl FnMut(&str, bool)) {
    check("no variables to start with", std::env::vars().count() == 0);
    // SAFETY: one thread so far.
    unsafe { std::env::set_var("GREETING", "hello") };
    check("set_var and var", std::env::var("GREETING").as_deref() == Ok("hello"));
    unsafe { std::env::remove_var("GREETING") };
    check("remove_var", std::env::var("GREETING").is_err());
    check("the working directory starts at /", std::env::current_dir().is_ok_and(|d| d.as_os_str() == "/"));
    let names = std::os::tesseract::service_names().unwrap_or_default();
    check("the namespace lists its services", ["/data", "net", "clock", "rng"].iter().all(|n| names.iter().any(|m| m == n)));
    // Hash maps take their keys from `rng` now.
    let m: HashMap<u32, u32> = (0..100).map(|i| (i, i * i)).collect();
    check("a HashMap with keys from the rng service", m[&9] == 81);
}

fn files(check: &mut impl FnMut(&str, bool)) {
    let _ = fs::remove_dir_all("/data/t");
    // `/` is the whole tree, read-only; `/data` is mounted over it.
    check("/ is the tree mounted there", fs::read_dir("/").is_ok_and(|d| {
        let names: Vec<_> = d.filter_map(Result::ok).map(|e| e.file_name()).collect();
        names.iter().any(|n| n == "store") && names.iter().any(|n| n == "system")
    }));
    check("/data is the mount over it, not /'s own", fs::write("/data/where", "app data").is_ok() && fs::metadata("/home/apps/std-io/where").is_ok());
    check("/ can't be written", fs::write("/x", b"no").is_err_and(|e| e.kind() == ErrorKind::ReadOnlyFilesystem));
    check("a path outside the mounts doesn't exist", fs::metadata("/nowhere/x").is_err_and(|e| e.kind() == ErrorKind::NotFound));
    check("create_dir_all", fs::create_dir_all("/data/t/a/b").is_ok() && fs::metadata("/data/t/a/b").is_ok_and(|m| m.is_dir()));
    check("fs::write and fs::read_to_string", fs::write("/data/t/hello.txt", "hello, files").is_ok() && text("/data/t/hello.txt") == "hello, files");
    check("metadata: a file and its size", fs::metadata("/data/t/hello.txt").is_ok_and(|m| m.is_file() && m.len() == 12));

    // A file opened once: seek, overwrite, append.
    let mut f = OpenOptions::new().read(true).write(true).open("/data/t/hello.txt").unwrap();
    f.seek(SeekFrom::Start(7)).unwrap();
    f.write_all(b"FILES").unwrap();
    let mut s = String::new();
    f.seek(SeekFrom::Start(0)).unwrap();
    f.read_to_string(&mut s).unwrap();
    check("seek and write in place", s == "hello, FILES");
    drop(f);
    let mut a = OpenOptions::new().append(true).open("/data/t/hello.txt").unwrap();
    a.write_all(b"!").unwrap();
    check("append", text("/data/t/hello.txt") == "hello, FILES!");
    check("create_new refuses an existing file", File::create_new("/data/t/hello.txt").is_err_and(|e| e.kind() == ErrorKind::AlreadyExists));
    check("opening a missing file", File::open("/data/t/missing").is_err_and(|e| e.kind() == ErrorKind::NotFound));
    check("File::create truncates", File::create("/data/t/hello.txt").is_ok() && fs::metadata("/data/t/hello.txt").is_ok_and(|m| m.len() == 0));

    // Bigger than one message: written and read in chunks.
    let big: Vec<u8> = (0..300_000u32).map(|i| (i * 7 % 251) as u8).collect();
    check("a 300 KB file round trip", fs::write("/data/t/big.bin", &big).is_ok() && fs::read("/data/t/big.bin").is_ok_and(|b| b == big));
    check("fs::copy", fs::copy("/data/t/big.bin", "/data/t/a/copy.bin").is_ok_and(|n| n == big.len() as u64) && fs::read("/data/t/a/copy.bin").is_ok_and(|b| b == big));

    let mut names: Vec<String> = fs::read_dir("/data/t").map(|d| d.filter_map(Result::ok).map(|e| e.file_name().into_string().unwrap()).collect()).unwrap_or_default();
    names.sort();
    check("read_dir", names == ["a", "big.bin", "hello.txt"]);
    check("rename", fs::rename("/data/t/big.bin", "/data/t/a/b/moved.bin").is_ok() && fs::metadata("/data/t/a/b/moved.bin").is_ok() && !fs::exists("/data/t/big.bin").unwrap_or(true));
    check("remove_dir refuses a full directory", fs::remove_dir("/data/t/a").is_err());
    check("remove_file", fs::remove_file("/data/t/a/copy.bin").is_ok() && !fs::exists("/data/t/a/copy.bin").unwrap_or(true));

    // Relative paths, from the working directory.
    check("set_current_dir", std::env::set_current_dir("/data/t").is_ok() && std::env::current_dir().is_ok_and(|d| d.as_os_str() == "/data/t"));
    check("relative paths and ..", fs::write("a/../rel.txt", "relative").is_ok() && text("/data/t/rel.txt") == "relative");
    check("canonicalize", fs::canonicalize("a/b/../b").is_ok_and(|p| p.as_os_str() == "/data/t/a/b"));
    std::env::set_current_dir("/").unwrap();

    // Symbolic links: to a file, to a directory, absolute, out of reach.
    #[allow(deprecated)]
    let link = |original: &str, at: &str| fs::soft_link(original, at);
    let _ = fs::write("/data/t/target.txt", "linked");
    check("a link to a file", link("target.txt", "/data/t/rel-link").is_ok() && text("/data/t/rel-link") == "linked");
    check("…is a link, and what it names a file", fs::symlink_metadata("/data/t/rel-link").is_ok_and(|m| m.file_type().is_symlink()) && fs::metadata("/data/t/rel-link").is_ok_and(|m| m.is_file()));
    check("…read_link", fs::read_link("/data/t/rel-link").is_ok_and(|t| t.as_os_str() == "target.txt"));
    check("a link to a directory, absolute", link("/data/t/a", "/data/t/dirlink").is_ok() && fs::read_link("/data/t/dirlink").is_ok_and(|t| t.as_os_str() == "/data/t/a"));
    check("…written through", fs::write("/data/t/dirlink/via.txt", "via").is_ok() && text("/data/t/a/via.txt") == "via");
    check("…canonicalize follows it", fs::canonicalize("/data/t/dirlink/via.txt").is_ok_and(|p| p.as_os_str() == "/data/t/a/via.txt"));
    check("read_dir says which is a link", fs::read_dir("/data/t").is_ok_and(|d| d.filter_map(Result::ok).any(|e| e.file_name() == "dirlink" && e.file_type().is_ok_and(|t| t.is_symlink()))));
    check("removing a link leaves what it names", fs::remove_file("/data/t/rel-link").is_ok() && text("/data/t/target.txt") == "linked");
    // Up and up: the service stops at this program's directory, so the
    // link lands on /data itself, never above it.
    check("a link can't climb out", link("../../../../../..", "/data/t/up").is_ok() && fs::read_dir("/data/t/up").is_ok_and(|d| d.filter_map(Result::ok).any(|e| e.file_name() == "t")));
    check("a link loop is refused", link("loop", "/data/t/loop").is_ok() && fs::read("/data/t/loop").is_err());
    check("remove_dir_all", fs::remove_dir_all("/data/t").is_ok() && !fs::exists("/data/t").unwrap_or(true));
}

fn clock(check: &mut impl FnMut(&str, bool)) {
    let now = SystemTime::now();
    let secs = now.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    // 2024-01-01: the machine's clock, not the time since boot.
    check("SystemTime::now is the date", secs > 1_704_067_200);
    let later = SystemTime::now();
    check("…and moves forward", later >= now);
}

/// Retry `f` while the network isn't up yet (DHCP), up to 20 s.
fn when_up<T>(mut f: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    let start = Instant::now();
    loop {
        match f() {
            Err(e) if e.kind() == ErrorKind::NetworkDown && start.elapsed() < Duration::from_secs(20) => std::thread::sleep(Duration::from_millis(200)),
            other => return other,
        }
    }
}

fn network(check: &mut impl FnMut(&str, bool)) {
    // HTTP by hand from QEMU's host at 10.0.2.102.
    let http = when_up(|| {
        let mut s = TcpStream::connect("10.0.2.102:80")?;
        s.write_all(b"GET / HTTP/1.1\r\nHost: 10.0.2.102\r\n\r\n")?;
        let mut answer = String::new();
        s.read_to_string(&mut answer)?;
        Ok(answer)
    });
    check("TCP: an HTTP request by hand", http.as_ref().is_ok_and(|a| a.starts_with("HTTP/1.1 200") && a.ends_with("hello fetch")));
    if let Err(e) = &http {
        eprintln!("http: {e}");
    }

    // An echo (cat on the host): what goes out comes back, and a read
    // with nothing coming times out.
    let echo = TcpStream::connect("10.0.2.100:7").and_then(|mut s| {
        s.write_all(b"ping over tcp")?;
        let mut buf = [0u8; 13];
        s.read_exact(&mut buf)?;
        s.set_read_timeout(Some(Duration::from_millis(200)))?;
        let started = Instant::now();
        let timed_out = s.read(&mut [0u8; 1]).is_err_and(|e| e.kind() == ErrorKind::TimedOut) && started.elapsed() >= Duration::from_millis(200);
        Ok((buf, timed_out, s.peer_addr()?))
    });
    check("TCP: an echo", echo.as_ref().is_ok_and(|(b, _, _)| b == b"ping over tcp"));
    check("…a read timeout", echo.as_ref().is_ok_and(|(_, t, _)| *t));
    check("…peer_addr", echo.as_ref().is_ok_and(|(_, _, p)| p.to_string() == "10.0.2.100:7"));
    check("TCP: a refused connection", TcpStream::connect("10.0.2.2:1").is_err());

    check("lookup_host: an address resolves to itself", "10.0.2.102:80".to_socket_addrs().is_ok_and(|mut a| a.next().is_some_and(|a| a.to_string() == "10.0.2.102:80")));

    // UDP echo on the host (10.0.2.2:47007).
    let udp = UdpSocket::bind("0.0.0.0:0").and_then(|u| {
        u.set_read_timeout(Some(Duration::from_secs(5)))?;
        u.send_to(b"ping over udp", "10.0.2.2:47007")?;
        let mut buf = [0u8; 64];
        let (n, from) = u.recv_from(&mut buf)?;
        Ok((buf[..n].to_vec(), from, u.local_addr()?))
    });
    check("UDP: an echo", udp.as_ref().is_ok_and(|(b, from, _)| b == b"ping over udp" && from.to_string() == "10.0.2.2:47007"));
    check("…a local port was given", udp.as_ref().is_ok_and(|(_, _, local)| local.port() != 0));

    // Listening: nobody connects here; a non-blocking accept says so.
    let listener = TcpListener::bind("0.0.0.0:8090");
    check("TCP: listening", listener.is_ok());
    if let Ok(l) = listener {
        l.set_nonblocking(true).unwrap();
        check("…a non-blocking accept with nobody there", l.accept().is_err_and(|e| e.kind() == ErrorKind::WouldBlock));
        check("…the port is taken while it listens", TcpListener::bind("0.0.0.0:8090").is_err_and(|e| e.kind() == ErrorKind::AddrInUse));
    }
}

fn processes(check: &mut impl FnMut(&str, bool)) {
    let _ = fs::remove_file("/data/child.txt");
    let status = Command::new("std-io").args(["child", "child.txt"]).env("CHILD_VAR", "42").current_dir("/data").status();
    check("Command: a child runs and its exit code comes back", status.as_ref().is_ok_and(|s| s.code() == Some(3)));
    if let Err(e) = &status {
        eprintln!("command: {e}");
    }
    check("…with its arguments, a variable, its directory, and this namespace", text("/data/child.txt") == "child,child.txt 42 /data");
    let mut child = Command::new("std-io").args(["child", "/data/child2.txt"]).spawn().unwrap();
    let mut waited = false;
    for _ in 0..500 {
        if child.try_wait().is_ok_and(|s| s.is_some()) {
            waited = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    check("spawn and try_wait", waited && child.wait().is_ok_and(|s| s.code() == Some(3)));
    check("no program by that name", Command::new("no-such-program").status().is_err_and(|e| e.kind() == ErrorKind::NotFound));

    // Pipes: write to a child's stdin, read its stdout and stderr.
    let mut upper = Command::new("std-io").arg("upper").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    upper.stdin.take().unwrap().write_all(b"hello pipes\n").unwrap();
    let out = upper.wait_with_output();
    check("pipes: stdin in, stdout and stderr out", out.as_ref().is_ok_and(|o| o.stdout == b"HELLO PIPES\n" && o.stderr == b"read 12 bytes\n" && o.status.success()));
    let chatty = Command::new("std-io").arg("chatty").output();
    check("output(): both streams, all of them", chatty.as_ref().is_ok_and(|o| o.stdout.split(|&b| b == b'\n').count() == 2001 && o.stderr.split(|&b| b == b'\n').count() == 2001));
    // One child's output into another's input.
    let mut first = Command::new("std-io").arg("upper").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
    let second = Command::new("std-io").arg("upper").stdin(first.stdout.take().unwrap()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
    first.stdin.take().unwrap().write_all(b"chained").unwrap();
    let chained = second.wait_with_output();
    check("a child's stdout as another's stdin", chained.as_ref().is_ok_and(|o| o.stdout == b"CHAINED") && first.wait().is_ok_and(|s| s.success()));
    let inherited = Command::new("std-io").args(["child", "/data/inherit.txt"]).stdout(Stdio::inherit()).status();
    check("inherited streams", inherited.is_ok_and(|s| s.code() == Some(3)));

    // Killing a child that would run forever.
    let mut forever = Command::new("std-io").arg("forever").spawn().unwrap();
    std::thread::sleep(Duration::from_millis(50));
    check("kill", forever.kill().is_ok());
    let killed = forever.wait();
    check("…and it ended, killed (no exit code)", killed.is_ok_and(|s| !s.success() && s.code().is_none()));
}

/// WebAssembly compiled on the OS (`wasmc`: wasmtime with Cranelift, built
/// with this std) must be what the build machine compiled from the same
/// source, byte for byte (`std-host` put that in `/data`; boot files are
/// padded to whole pages).
fn compiling(check: &mut impl FnMut(&str, bool)) {
    let _ = fs::write("/data/add.wat", include_str!("../../../../wasm/modules/add.wat"));
    let started = Instant::now();
    let status = Command::new("wasmc").args(["/data/add.wat", "/data/add.cwasm"]).status();
    check("wasmc compiles WebAssembly on the OS", status.as_ref().is_ok_and(|s| s.success()));
    println!("wasmc: {:?} in {} ms", status.map(|s| s.code()), started.elapsed().as_millis());
    let ours = fs::read("/data/add.cwasm").unwrap_or_default();
    let theirs = fs::read("/data/expected-add.cwasm").unwrap_or_default();
    let same = !ours.is_empty() && theirs.len() >= ours.len() && theirs[..ours.len()] == ours[..] && theirs[ours.len()..].iter().all(|&b| b == 0);
    check("…exactly what the build machine compiles", same);

    // A WASI program as text: the host compiles it (Cranelift, on the OS)
    // and runs it; its output comes back through a pipe.
    let program = r#"(module
  (import "wasi_snapshot_preview1" "fd_write" (func $fd_write (param i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32)))
  (memory (export "memory") 1)
  (data (i32.const 16) "compiled on the OS, run on the OS\n")
  (func (export "_start")
    (i32.store (i32.const 0) (i32.const 16))
    (i32.store (i32.const 4) (i32.const 34))
    (drop (call $fd_write (i32.const 1) (i32.const 0) (i32.const 1) (i32.const 8)))
    (call $exit (i32.const 5))))"#;
    let _ = fs::write("/data/hello.wat", program);
    let ran = Command::new("wasm").arg("/data/hello.wat").output();
    if let Ok(o) = &ran {
        if o.status.code() != Some(5) {
            eprintln!("wasm: {}: {}{}", o.status, String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
        }
    }
    check("the WebAssembly host compiles and runs a program", ran.as_ref().is_ok_and(|o| o.status.code() == Some(5)));
    check("…and its output comes back", ran.as_ref().is_ok_and(|o| o.stdout == b"compiled on the OS, run on the OS\n"));
    // What wasmc compiled on the OS runs too.
    let ran = Command::new("wasm").arg("/data/add.cwasm").output();
    check("…as does code wasmc compiled on the OS (no _start: refused, not crashed)", ran.as_ref().is_ok_and(|o| o.status.code().is_some()));
}

/// C compiled and linked on the OS by clang (and wasm-ld), which are
/// WebAssembly (`wasm/packages/clang.kirin`, one program: the tool is its
/// first argument), then run. Their native code comes from the cache the
/// image build fills (`/system/cache/wasm`): compiling clang takes more
/// memory than the OS has. Skipped when clang isn't installed (it's built
/// on the development machine, and that takes hours).
fn c_compiling(check: &mut impl FnMut(&str, bool)) {
    let clang = "/system/profile/clang";
    let llvm = format!("{clang}/bin/llvm.wasm");
    let Some(version) = fs::read_dir(format!("{clang}/lib/clang")).ok().and_then(|mut d| d.next()).and_then(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()) else {
        println!("clang isn't installed: compiling C skipped");
        return;
    };
    let resources = format!("{clang}/lib/clang/{version}");
    let sysroot = format!("{clang}/share/wasi-sysroot");
    let _ = fs::write("/data/hello.c", "#include <stdio.h>\n#include <string.h>\nint main(int argc, char **argv) {\n    printf(\"hello from C on the OS: %d %zu\\n\", 6 * 7, strlen(argv[0]));\n    return 3;\n}\n");
    let run = |what: &str, args: &[&str]| {
        let started = Instant::now();
        // Its temporary files (the objects it links) go in /data.
        let out = Command::new("wasm").arg(&llvm).args(args).env("TMPDIR", "/data").output();
        println!("{what}: {:?} in {} ms", out.as_ref().map(|o| o.status.code()), started.elapsed().as_millis());
        if let Ok(o) = &out
            && !o.status.success()
        {
            eprintln!("{what}: {}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
        }
        out.is_ok_and(|o| o.status.success())
    };
    let clang_args = ["clang".to_string(), "--target=wasm32-wasip1".into(), format!("--sysroot={sysroot}"), format!("-resource-dir={resources}"), "-O2".into()];
    let clang = |more: &[&'static str]| clang_args.iter().map(String::as_str).chain(more.iter().copied()).collect::<Vec<&str>>();
    // Compiled and linked in one go: the driver runs cc1 and wasm-ld in
    // its own process (`wasm/packages/clang/link.patch`).
    let built = run("clang", &clang(&["/data/hello.c", "-o", "/data/hello.wasm"]));
    check("clang compiles C on the OS, and links it with wasi-libc", built);
    let ran = Command::new("wasm").arg("/data/hello.wasm").output();
    check("…and what it made runs", ran.as_ref().is_ok_and(|o| o.status.code() == Some(3) && o.stdout == b"hello from C on the OS: 42 5\n"));
    if let Ok(o) = &ran {
        println!("hello.wasm: {} {:?}", o.status, String::from_utf8_lossy(&o.stdout));
    }
}

/// The OS's own runtime (`rt`) inside std: its generated clients reach the
/// services through std's namespace, from any thread.
fn runtime(check: &mut impl FnMut(&str, bool)) {
    use rt::protocol::ChannelTransport;
    use rt::protocol::interfaces::rng::GeneratorClient;
    let ask = || -> Option<(u64, u64)> {
        let mut rng = GeneratorClient::new(ChannelTransport::new(rt::namespace::open("rng").ok()?).ok()?);
        Some((rng.next_u64().ok()?, rng.next_u64().ok()?))
    };
    check("rt's typed client for rng", ask().is_some_and(|(a, b)| a != b));
    let threads: Vec<_> = (0..4).map(|_| std::thread::spawn(ask)).collect();
    check("…from several threads at once", threads.into_iter().all(|t| t.join().unwrap().is_some()));
    check("rt's startup handles come from std", rt::startup_handle_count() == 0 && rt::startup_handle(0).is_none());
}

/// Kirin packages built on the OS (`kirin`, with `kirin-pkg`): a local
/// source compiled with `wasmc` (a WASI program) and one fetched over
/// HTTPS from the test host, checked by its sha256, by steps written in
/// Kirin; the result runs; a second build finds it built. Then a shell
/// step (the fallback runner) on an unpacked archive, and installing into
/// the system's store.
fn packaging(check: &mut impl FnMut(&str, bool)) {
    let _ = fs::remove_dir_all("/data/kirin");
    let _ = fs::create_dir_all("/data/pkg");
    let _ = fs::write("/data/pkg/greeting.wat", fs::read_to_string("/data/hello.wat").unwrap_or_default());
    let _ = fs::write(
        "/data/pkg/greeting.kirin",
        r#"{
    name: "greeting",
    version: "1.0",
    description: "a WASI program and a fetched file, built on the OS",
    sources: [
        { path: "./greeting.wat" },
        { url: "https://10.0.2.2:47443/hello.txt", sha256: "794188ae40b121c809d662121f8e5bc2eafd66c6f87d7f47e2aaf243395a32e7" },
    ],
    build: {
        mkdir $out/bin
        wasmc greeting.wat $out/bin/greeting.cwasm
        copy hello.txt $out
    },
}
"#,
    );
    let _ = fs::write("/data/pkg/build.kirin", "import \"./greeting.kirin\"\npkg:build $greeting\n");
    let kirin = || Command::new("kirin").arg("/data/pkg/build.kirin").env("KIRIN_STORE", "/data/kirin").stdin(Stdio::null()).output();
    let started = Instant::now();
    let first = kirin();
    println!("kirin: first build in {} ms", started.elapsed().as_millis());
    if let Ok(o) = &first {
        if !o.status.success() {
            eprintln!("kirin: {}\n{}{}", o.status, String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
        }
    }
    let out = first.as_ref().ok().map(|o| String::from_utf8_lossy(&o.stdout).trim().trim_matches('"').to_string()).unwrap_or_default();
    check("kirin builds a package on the OS", first.as_ref().is_ok_and(|o| o.status.success()) && out.starts_with("/data/kirin/store/") && out.ends_with("-greeting-1.0"));
    check("…with a fetched source, checked", text(&format!("{out}/hello.txt")) == "hello over TLS\n");
    let ran = Command::new("wasm").arg(format!("{out}/bin/greeting.cwasm")).output();
    check("…and what it built runs", ran.as_ref().is_ok_and(|o| o.status.code() == Some(5) && o.stdout == b"compiled on the OS, run on the OS\n"));
    let again = kirin();
    check("building it again finds it built", again.as_ref().is_ok_and(|o| o.status.success() && !String::from_utf8_lossy(&o.stderr).contains("building")));

    // An archive to unpack: one folder (whose contents become the
    // sources), a file, a link, and a name too long for a plain header.
    let long = format!("{}/deep.txt", "d".repeat(120));
    let tar = tar_of(&[
        ("tree/", None, None),
        ("tree/inner/file.txt", Some(&b"from the archive"[..]), None),
        ("tree/link", None, Some("inner/file.txt")),
        (&format!("tree/{long}"), Some(&b"long"[..]), None),
    ]);
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gz.write_all(&tar).unwrap();
    let _ = fs::write("/data/pkg/tree.tar.gz", gz.finish().unwrap());
    let _ = fs::write("/data/pkg/tree.kirin", "{ name: \"tree\", version: \"1\", sources: [{ path: \"./tree.tar.gz\" }], build: { copy $src $out } }\n");
    let _ = fs::write("/data/pkg/build-tree.kirin", "import \"./tree.kirin\"\npkg:build $tree\n");
    let built = Command::new("kirin").arg("/data/pkg/build-tree.kirin").env("KIRIN_STORE", "/data/kirin").stdin(Stdio::null()).output();
    if let Ok(o) = &built {
        if !o.status.success() {
            eprintln!("kirin: {}\n{}{}", o.status, String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
        }
    }
    let tree = built.as_ref().ok().map(|o| String::from_utf8_lossy(&o.stdout).trim().trim_matches('"').to_string()).unwrap_or_default();
    check("a .tar.gz unpacks on the OS", text(&format!("{tree}/inner/file.txt")) == "from the archive");
    check("…its links too", fs::read_link(format!("{tree}/link")).is_ok_and(|t| t.as_os_str() == "inner/file.txt") && text(&format!("{tree}/link")) == "from the archive");
    check("…and long names (GNU)", text(&format!("{tree}/{long}")) == "long");

    // A shell step: bash (brush) runs it on the OS too.
    let _ = fs::write("/data/pkg/shell.kirin", r#"{ name: "shell-step", version: "1", sources: [], build: ["n=0; for i in 1 2 3; do n=$((n + i)); done; echo \"bash says $n, $(echo nested)\" > $out"] }
"#);
    let _ = fs::write("/data/pkg/build-shell.kirin", "import \"./shell.kirin\"\npkg:build $shell\n");
    let built = Command::new("kirin").arg("/data/pkg/build-shell.kirin").env("KIRIN_STORE", "/data/kirin").stdin(Stdio::null()).output();
    let at = built.as_ref().ok().map(|o| String::from_utf8_lossy(&o.stdout).trim().trim_matches('"').to_string()).unwrap_or_default();
    check("a shell step runs with bash", text(&at) == "bash says 6, nested\n");

    // Installed into the system's store (no `KIRIN_STORE`), like a flake
    // into Nix's: this program can't change `/store`, so `kirin` hands the
    // package's folder to the builder service, which builds and installs.
    check("only the builder may change /store", fs::write("/store/mine", b"no").is_err());
    let _ = fs::write("/data/pkg/install.kirin", "import \"./greeting.kirin\"\npkg:install $greeting os\n");
    let before = fs::read_link("/system/profile").ok();
    let installed = Command::new("kirin").arg("/data/pkg/install.kirin").stdin(Stdio::null()).output();
    if let Ok(o) = &installed {
        if !o.status.success() {
            eprintln!("kirin: {}\n{}{}", o.status, String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
        }
    }
    check("pkg:install through the builder", installed.as_ref().is_ok_and(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).contains("greeting-1.0 installed in os")));
    let at = fs::canonicalize("/system/profile/greeting").map(|p| p.display().to_string()).unwrap_or_default();
    check("…it's in /store, by its hash", at.starts_with("/store/") && at.ends_with("-greeting-1.0") && text(&format!("{at}/hello.txt")) == "hello over TLS\n");
    check("…in a new generation of the profile", fs::read_link("/system/profile").ok().is_some_and(|now| Some(&now) != before.as_ref() && now.to_string_lossy().starts_with("profiles/os-")));
    check("…what was installed before stays", fs::metadata("/system/profile/wasi-hello").is_ok_and(|m| m.is_dir()));
    let ran = Command::new("wasm").arg("/system/profile/greeting/bin/greeting.cwasm").output();
    check("…and runs from there", ran.as_ref().is_ok_and(|o| o.status.code() == Some(5)));
}

/// A tar archive (ustar; GNU long names): `(path, contents, link target)`,
/// a directory when the path ends with `/`.
fn tar_of(entries: &[(&str, Option<&[u8]>, Option<&str>)]) -> Vec<u8> {
    fn header(name: &str, size: usize, kind: u8, link: &str) -> [u8; 512] {
        let mut h = [0u8; 512];
        h[..name.len().min(100)].copy_from_slice(&name.as_bytes()[..name.len().min(100)]);
        h[100..107].copy_from_slice(b"0000644");
        h[108..115].copy_from_slice(b"0000000");
        h[116..123].copy_from_slice(b"0000000");
        h[124..135].copy_from_slice(format!("{size:011o}").as_bytes());
        h[136..147].copy_from_slice(b"00000000000");
        h[156] = kind;
        h[157..157 + link.len()].copy_from_slice(link.as_bytes());
        h[257..263].copy_from_slice(b"ustar\0");
        h[263..265].copy_from_slice(b"00");
        h[148..156].copy_from_slice(b"        ");
        let sum: u32 = h.iter().map(|&b| b as u32).sum();
        h[148..155].copy_from_slice(format!("{sum:06o}\0").as_bytes());
        h
    }
    let mut out = Vec::new();
    let data = |out: &mut Vec<u8>, bytes: &[u8]| {
        out.extend_from_slice(bytes);
        out.resize(out.len().next_multiple_of(512), 0);
    };
    for (path, contents, link) in entries {
        if path.len() > 100 {
            out.extend_from_slice(&header("././@LongLink", path.len() + 1, b'L', ""));
            data(&mut out, format!("{path}\0").as_bytes());
        }
        let (kind, size) = match (contents, link) {
            (_, Some(_)) => (b'2', 0),
            (Some(c), None) => (b'0', c.len()),
            (None, None) => (b'5', 0),
        };
        out.extend_from_slice(&header(path, size, kind, link.unwrap_or("")));
        if let Some(c) = contents {
            data(&mut out, c);
        }
    }
    out.extend_from_slice(&[0u8; 1024]);
    out
}

/// bash on the OS (brush, a bash-compatible shell in Rust): scripts with
/// variables, loops, functions, redirections and pipes into programs; and
/// std's files as a child's streams.
fn shell(check: &mut impl FnMut(&str, bool)) {
    let script = r#"x=$(echo hello)
y=""
for i in 1 2 3; do y="$y$i"; done
echo "$x $y" > /data/bash.txt
read a < /data/bash.txt
echo "read: $a"
f() { echo "fn $1"; }
f arg
echo piped | std-io upper
exit 7"#;
    let ran = Command::new("bash").args(["-c", script]).current_dir("/data").output();
    if let Ok(o) = &ran {
        if o.status.code() != Some(7) {
            eprintln!("bash: {}: {}{}", o.status, String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
        }
    }
    let out = ran.as_ref().map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
    check("bash runs a script, and its exit code comes back", ran.as_ref().is_ok_and(|o| o.status.code() == Some(7)));
    check("…variables, loops, $(…), redirections, read", out.contains("read: hello 123") && text("/data/bash.txt") == "hello 123\n");
    check("…functions", out.contains("fn arg"));
    check("…a pipe into a program", out.contains("PIPED"));
    check("…a missing command is 127", Command::new("bash").args(["-c", "no-such-command"]).output().is_ok_and(|o| o.status.code() == Some(127)));

    // A file as a child's stdin and stdout.
    let _ = fs::remove_file("/data/upper.txt");
    let status = File::open("/data/bash.txt").and_then(|i| File::create("/data/upper.txt").map(|o| (i, o))).and_then(|(i, o)| Command::new("std-io").arg("upper").stdin(i).stdout(o).stderr(Stdio::null()).status());
    check("files as a child's stdin and stdout", status.is_ok_and(|s| s.success()) && text("/data/upper.txt") == "HELLO 123\n");
}
