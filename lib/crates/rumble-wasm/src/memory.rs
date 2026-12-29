//! Grows the engine's memory in large steps.
//!
//! Rust's allocator asks for memory in pages of 64 KB. To V8 a memory that grew
//! is a new buffer, as large as the whole memory, next to the old one. With
//! many open subscriptions that came to several collections of garbage for
//! each request, a third of the server's time.

use std::alloc::{GlobalAlloc, Layout, System};
use std::arch::wasm32::memory_size;

const PAGE: usize = 64 * 1024;

/// Grows by a quarter at once.
const PART: usize = 4;

struct GrowsInSteps;

#[global_allocator]
static ALLOCATOR: GrowsInSteps = GrowsInSteps;

// SAFETY: every call goes to the system's allocator as it came.
unsafe impl GlobalAlloc for GrowsInSteps {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        in_steps(|| unsafe { System.alloc(layout) })
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        in_steps(|| unsafe { System.alloc_zeroed(layout) })
    }

    unsafe fn realloc(&self, old: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        in_steps(|| unsafe { System.realloc(old, layout, size) })
    }

    unsafe fn dealloc(&self, allocated: *mut u8, layout: Layout) {
        unsafe { System.dealloc(allocated, layout) }
    }
}

fn in_steps(allocate: impl FnOnce() -> *mut u8) -> *mut u8 {
    let before = memory_size(0);
    let allocated = allocate();
    if memory_size(0) > before {
        reserve(memory_size(0) / PART * PAGE);
    }

    allocated
}

/// Has the allocator take more memory than it needed. It keeps what it gets
/// back, for later.
#[cold]
fn reserve(size: usize) {
    let layout = Layout::array::<u8>(size.max(PAGE)).expect("a part of the memory");
    // SAFETY: the size isn't zero, and nobody uses what goes back
    unsafe {
        let reserved = System.alloc(layout);
        if !reserved.is_null() {
            System.dealloc(reserved, layout);
        }
    }
}
