//! Thread-local storage, the x86_64 ELF way ("variant II", local-exec):
//! each thread's thread pointer (FS base) points just past its copy of the
//! program's TLS segment, and at itself (code reads `fs:0` to get it).
//! Variables are at fixed negative offsets from it, which the linker
//! computed from the segment's size and alignment.
//!
//! The segment (`PT_TLS`) is found in the program's own headers, which
//! the linker script maps with the code (`__ehdr_start`).

use crate::alloc::{Layout, alloc_zeroed, dealloc};
use crate::sync::atomic::{AtomicUsize, Ordering};

const PT_TLS: u32 = 7;

/// The TLS segment: initial bytes, their count, the whole size, alignment.
#[derive(Clone, Copy)]
struct Template {
    image: usize,
    file_size: usize,
    mem_size: usize,
    align: usize,
}

unsafe extern "C" {
    /// The ELF header, as mapped (the linker defines it).
    static __ehdr_start: u8;
}

fn template() -> Template {
    // Read once; 0 means not looked up yet.
    static CACHE: [AtomicUsize; 4] = [const { AtomicUsize::new(0) }; 4];
    if CACHE[3].load(Ordering::Acquire) != 0 {
        let [a, b, c, d] = &CACHE;
        return Template {
            image: a.load(Ordering::Relaxed),
            file_size: b.load(Ordering::Relaxed),
            mem_size: c.load(Ordering::Relaxed),
            align: d.load(Ordering::Relaxed),
        };
    }
    let mut t = Template { image: 0, file_size: 0, mem_size: 0, align: 1 };
    // SAFETY: the header and program headers are mapped, read-only, at
    // `__ehdr_start` (see the linker script); the offsets are the ELF64
    // layout.
    unsafe {
        let base = &raw const __ehdr_start;
        let phoff = (base.add(0x20) as *const u64).read_unaligned() as usize;
        let phentsize = (base.add(0x36) as *const u16).read_unaligned() as usize;
        let phnum = (base.add(0x38) as *const u16).read_unaligned() as usize;
        for i in 0..phnum {
            let ph = base.add(phoff + i * phentsize);
            if (ph as *const u32).read_unaligned() == PT_TLS {
                let field = |at: usize| (ph.add(at) as *const u64).read_unaligned() as usize;
                t = Template { image: field(16), file_size: field(32), mem_size: field(40), align: field(48).max(1) };
            }
        }
    }
    let [a, b, c, d] = &CACHE;
    a.store(t.image, Ordering::Relaxed);
    b.store(t.file_size, Ordering::Relaxed);
    c.store(t.mem_size, Ordering::Relaxed);
    d.store(t.align, Ordering::Release);
    t
}

/// One thread's block: its variables, then the self pointer.
pub struct Block {
    base: *mut u8,
    layout: Layout,
    /// The thread pointer for it.
    pub pointer: usize,
}

impl Block {
    /// A fresh block: the segment's initial values, zeros, the self
    /// pointer. `None` without memory.
    pub fn new() -> Option<Block> {
        let t = template();
        // The linker placed variables relative to the segment rounded up
        // to its own alignment.
        let vars = t.mem_size.next_multiple_of(t.align);
        let layout = Layout::from_size_align(vars + 8, t.align.max(8)).ok()?;
        // SAFETY: a non-zero size.
        let base = unsafe { alloc_zeroed(layout) };
        if base.is_null() {
            return None;
        }
        // SAFETY: `vars + 8` bytes at `base`; the image is the segment's
        // initial bytes in the mapped program.
        unsafe {
            crate::ptr::copy_nonoverlapping(t.image as *const u8, base, t.file_size);
            let pointer = base.add(vars);
            (pointer as *mut usize).write_unaligned(pointer as usize);
            Some(Block { base, layout, pointer: pointer as usize })
        }
    }

    /// Give the memory back; no thread may use it any more.
    pub unsafe fn free(self) {
        // SAFETY: allocated in `new` with this layout.
        unsafe { dealloc(self.base, self.layout) }
    }
}
