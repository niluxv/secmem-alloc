//! Helper functions for allocating memory and working with memory pages.

use core::ptr::NonNull;

/// An single allocated page of memory.
pub struct Page {
    /// Pointer to the start of the page.
    page_ptr: NonNull<u8>,
    /// This type owns a page of memory as raw bytes
    _phantom_pagemem: core::marker::PhantomData<[u8]>,
}

impl Page {
    /// Get [`NonNull`] pointer to the base address of the page.
    pub fn ptr(&self) -> NonNull<u8> {
        self.page_ptr
    }

    /// Get the page size (in bytes) of the memory page.
    pub fn size(&self) -> usize {
        platform::page_size()
    }

    /// Get [`NonNull`] pointer the address at offset `offset` from the base of the page.
    ///
    /// # Safety
    /// `offset` must be inbounds of the page, i.e. `offset < self.page_size()`
    pub unsafe fn offset(&self, offset: usize) -> NonNull<u8> {
        debug_assert!(offset <= self.size());
        // SAFETY: uphold by caller
        unsafe { self.page_ptr.add(offset) }
    }

    /// Get a mutable pointer to the start of the memory page.
    pub fn as_ptr(&self) -> *mut u8 {
        self.page_ptr.as_ptr()
    }
}

cfg_select! {
    miri => {
        #[path = "miri.rs"]
        mod platform;
    },
    unix => {
        #[path = "unix.rs"]
        mod platform;
    },
    windows => {
        #[path = "windows.rs"]
        mod platform;
    },
}
pub use platform::PageAllocError;
