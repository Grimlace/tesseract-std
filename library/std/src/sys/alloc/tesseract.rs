//! The heap: dlmalloc over pages from `vm_allocate`.

use crate::alloc::{GlobalAlloc, Layout, System};
use crate::cell::SyncUnsafeCell;
use crate::sync::atomic::{AtomicBool, Ordering};
use crate::sys::pal::syscall::call;
use tesseract_abi::{Syscall, vm};

/// Address space for dlmalloc, in steps of at least this much.
const STEP: usize = 1 << 20;

struct Pages;

unsafe impl dlmalloc::Allocator for Pages {
    fn alloc(&self, size: usize) -> (*mut u8, usize, u32) {
        let size = size.next_multiple_of(STEP);
        // SAFETY: `vm_allocate` maps fresh pages; it touches nothing else.
        let addr = unsafe { call(Syscall::VmAllocate, [size as u64, (vm::READ | vm::WRITE) as u64, 0, 0, 0, 0]) };
        if addr <= 0 { (crate::ptr::null_mut(), 0, 0) } else { (addr as *mut u8, size, 0) }
    }

    fn remap(&self, _ptr: *mut u8, _old: usize, _new: usize, _can_move: bool) -> *mut u8 {
        crate::ptr::null_mut()
    }

    fn free_part(&self, ptr: *mut u8, old: usize, new: usize) -> bool {
        // SAFETY: dlmalloc gives back the tail of a region it got from us.
        unsafe { call(Syscall::VmFree, [ptr as u64 + new as u64, (old - new) as u64, 0, 0, 0, 0]) == 0 }
    }

    fn free(&self, ptr: *mut u8, size: usize) -> bool {
        // SAFETY: a whole region dlmalloc got from us and no longer uses.
        unsafe { call(Syscall::VmFree, [ptr as u64, size as u64, 0, 0, 0, 0]) == 0 }
    }

    fn can_release_part(&self, _flags: u32) -> bool {
        true
    }

    fn allocates_zeros(&self) -> bool {
        true
    }

    fn page_size(&self) -> usize {
        4096
    }
}

struct Heap(dlmalloc::Dlmalloc<Pages>);
// SAFETY: only reached with `LOCK` held.
unsafe impl Sync for Heap {}

static HEAP: SyncUnsafeCell<Heap> = SyncUnsafeCell::new(Heap(dlmalloc::Dlmalloc::new_with_allocator(Pages)));
static LOCK: AtomicBool = AtomicBool::new(false);

struct Locked;

fn lock() -> Locked {
    while LOCK.compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() {
        crate::hint::spin_loop();
    }
    Locked
}

impl Drop for Locked {
    fn drop(&mut self) {
        LOCK.store(false, Ordering::Release);
    }
}

#[stable(feature = "alloc_system_type", since = "1.28.0")]
unsafe impl GlobalAlloc for System {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _lock = lock();
        unsafe { (*HEAP.get()).0.malloc(layout.size(), layout.align()) }
    }

    #[inline]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let _lock = lock();
        unsafe { (*HEAP.get()).0.calloc(layout.size(), layout.align()) }
    }

    #[inline]
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        let _lock = lock();
        unsafe { (*HEAP.get()).0.free(ptr, layout.size(), layout.align()) }
    }

    #[inline]
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let _lock = lock();
        unsafe { (*HEAP.get()).0.realloc(ptr, layout.size(), layout.align(), new_size) }
    }
}
