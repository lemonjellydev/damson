//! macOS does not enforce a data segment limit for this service. Reserve
//! memory for the entire Rust allocation before invoking the system allocator.
#![expect(
    unsafe_code,
    reason = "Implement GlobalAlloc by forwarding unchanged layouts to System"
)]
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

const HEAP: usize = 288 * 1024 * 1024;

#[global_allocator]
static ALLOCATOR: Budget = Budget(AtomicUsize::new(0));

struct Budget(AtomicUsize);

impl Budget {
    fn reserve(&self, bytes: usize) -> bool {
        let mut used = self.0.load(Ordering::Relaxed);
        loop {
            let Some(next) = used.checked_add(bytes).filter(|n| *n <= HEAP) else {
                return false;
            };
            match self
                .0
                .compare_exchange_weak(used, next, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => return true,
                Err(seen) => used = seen,
            }
        }
    }
    fn release(&self, bytes: usize) {
        self.0.fetch_sub(bytes, Ordering::Relaxed);
    }
}

// SAFETY: Each successful reservation covers one System allocation. The
// default realloc reserves the new buffer before releasing the old one.
unsafe impl GlobalAlloc for Budget {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if !self.reserve(layout.size()) {
            return std::ptr::null_mut();
        }
        // SAFETY: GlobalAlloc's caller supplies a valid nonzero layout.
        let ptr = unsafe { System.alloc(layout) };
        if ptr.is_null() {
            self.release(layout.size());
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: The pointer and layout are the original System pair.
        unsafe { System.dealloc(ptr, layout) };
        self.release(layout.size());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heap_reservations_cannot_exceed_the_budget_or_wrap() {
        let budget = Budget(AtomicUsize::new(0));
        assert!(budget.reserve(HEAP - 1));
        assert!(!budget.reserve(usize::MAX));
        assert!(budget.reserve(1));
        assert!(!budget.reserve(1));
        budget.release(2);
        assert!(budget.reserve(2));
        assert!(!budget.reserve(1));
    }
}
