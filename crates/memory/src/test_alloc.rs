//! Test-only allocation counter. Counts heap allocations made by the current thread, so parallel
//! tests do not disturb each other's numbers.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

thread_local! {
    static ALLOCS: Cell<u64> = const { Cell::new(0) };
}

struct CountingAlloc;

fn bump() {
    // `try_with`: the counter may already be gone while a thread shuts down.
    let _ = ALLOCS.try_with(|c| c.set(c.get() + 1));
}

// SAFETY: every call is forwarded unchanged to the system allocator; the counter only adds a
// thread-local increment that never allocates.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        bump();
        // SAFETY: `layout` satisfies `GlobalAlloc::alloc` preconditions from the caller;
        // `bump()` only increments a thread-local `Cell` and never allocates.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        bump();
        // SAFETY: `layout` satisfies `GlobalAlloc::alloc_zeroed` preconditions from the caller;
        // `bump()` only increments a thread-local `Cell` and never allocates.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` and `layout` satisfy `GlobalAlloc::dealloc` preconditions because
        // `alloc`/`alloc_zeroed`/`realloc` delegated directly to `System`.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        bump();
        // SAFETY: `ptr`, `layout`, and `new_size` satisfy `GlobalAlloc::realloc` preconditions
        // from the caller; `bump()` only increments a thread-local `Cell`.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static COUNTING: CountingAlloc = CountingAlloc;

/// Run `f` and return its result with the number of heap allocations (including reallocations) the
/// current thread made while it ran.
pub(crate) fn count_allocs<R>(f: impl FnOnce() -> R) -> (R, u64) {
    let before = ALLOCS.with(Cell::get);
    let out = f();
    (out, ALLOCS.with(Cell::get) - before)
}
