//! An allocator designed to handle security sensitive allocations, i.e. heap
//! memory with confidential contents.
//!
//! This can be used to store e.g. passwords and secret cryptographic keys in
//! memory. It is not designed to be performant or light on system resources.
//!
//! The allocator tries to never get swapped out using `mlock` on linux. The
//! amount of memory that can be `mlock`ed is very limited for unprivileged
//! processes so use with care. Allocating too much memory using this allocator
//! (exceeding the `mlock` limit) causes the program to OOM abort using
//! [`alloc::alloc::handle_alloc_error`]. A process with `CAP_SYS_RESOURCE` can
//! change the `mlock` limit using `setrlimit` from libc (available in rust
//! through the `secmem-proc` crate).
//!
//! Various security measures are implemented:
//! - Zeroization of memory on drop.
//! - Non-swappable locked memory.
//! - Memory is not in the program break or global allocator memory pool,
//!   therefore at a less predictable address (even when the address to memory
//!   in the global allocator leaks). This *could* make some exploits harder,
//!   but not impossible.

use crate::mem;
use crate::util::{
    align_up_ptr_mut, align_up_usize, alloc_err, is_aligned_ptr, large_offset_from,
    nonnull_as_mut_ptr,
};
use crate::zeroize::zeroize_mem;
use core::alloc::{Allocator, Layout};
use core::cell::Cell;
use core::ptr::{self, NonNull};

type AllocResult = Result<NonNull<[u8]>, core::alloc::AllocError>;

/// Memory allocator for confidential memory. See the module level
/// documentation.
///
/// Memory allocator which is backed by a single page of memory. Allocation
/// works like in a bump allocator. This is very efficient for stacked
/// allocations, i.e. a latter allocation drops before an earlier allocation. If
/// allocations are deallocated in a different order, then memory can not be
/// reused until everything is deallocated.
///
/// Since the allocator is backed by a single page, only 4 KiB of memory (on
/// Linux with default configuration) can be allocated with a single. Exceeding
/// this limit causes the allocator to error on allocation requests!
///
/// This is not a zero sized type and should not be dropped before all it's
/// memory is deallocated. The same allocator instance must be used for
/// allocation and deallocation.
///
/// # Panics
/// If debug assertions are enabled, *some* of the safety requirement for using
/// the allocator are checked. In addition, memory leaks are then checked (at
/// drop). Therefore, memory allocated with this allocated should not leak!
///
/// # Errors
/// Allocation functions return errors when the requested allocation does not
/// fit what is left of the backing page of memory. In addition, zero sized
/// allocations are not allowed (but cause only an allocation error, no UB like
/// with `GlobalAlloc`).
///
/// # Memory fragmentation
/// This allocator is basically a bump allocator, and hence suffers from memory
/// fragmentation: memory can only be reused once all allocations are
/// deallocated, or if the allocator is used in a strictly (first-in last-out)
/// stack like manner with at most 8 byte aligned allocations. When
/// the allocator is used for a bunch of allocations which need to live for
/// approximately the same lifetime memory fragmentation is not an issue.
/// Otherwise, it might be a good idea to use the allocation in a filo stack
/// like manner, that is, always only deallocate, shrink or grow the
/// last created allocation, and request at most 8 byte alignment for all but
/// the first allocation.
pub struct SecStackSinglePageAlloc {
    /// The number of current non-zero allocations.
    // This could even be a `u16`. That would support up to 64Ki allocations,
    // and since each allocation is at least 8 bytes, page sizes of up to
    // 8B * 64Ki = 512KiB. However, using a smaller integer here doesn't
    // decrease the overall size of the struct, since the size has to be a
    // multiple of the alignment (= size of `usize` in bytes).
    n_allocations: Cell<usize>,
    /// Our allocated mlocked page of memory.
    page: mem::Page,
    /// Top of the stack as an offset from `self.page.as_ptr()`, i.e. offset to the first byte of
    /// available memory.
    ///
    /// Always a multiple of 8. The sum of this and `bytes_left` is the page size.
    // SAFETY INVARIANT: multiple of 8
    // SAFETY INVARIANT: `stack_offset + bytes_left` doesn't wrap and is the size of the page
    stack_offset: Cell<usize>,
    /// The number of bytes left until we exhaust our page.
    ///
    /// Always a multiple of 8. The sum of this and `stack_offset` is the page size.
    // SAFETY INVARIANT: multiple of 8
    // SAFETY INVARIANT: `stack_offset + bytes_left` doesn't wrap and is the size of the page
    bytes_left: Cell<usize>,
}

impl SecStackSinglePageAlloc {
    #[cfg(test)]
    /// Panic on inconsistent internal state.
    fn consistency_check(&self) {
        let n_allocations = self.n_allocations.get();
        let stack_offset = self.stack_offset.get();
        let bytes_left = self.bytes_left.get();
        assert!(
            is_aligned_ptr(self.page.as_ptr(), 8),
            "`page.ptr` should be 8 bytes aligned"
        );
        assert_eq!(
            stack_offset % 8,
            0,
            "`stack_offset` should be a multiple of 8"
        );
        assert_eq!(bytes_left % 8, 0, "`bytes_left` should be a multiple of 8");
        assert!(
            stack_offset.checked_add(bytes_left).is_some(),
            "`stack_offset + bytes_left` shouldn't wrap"
        );
        assert_eq!(
            stack_offset + bytes_left,
            self.page.size(),
            "`stack_offset + bytes_left` shouldn't wrap"
        );
        assert!(
            n_allocations <= stack_offset,
            "`n_allocations` should be less than `stack_offset`"
        );
    }
}

#[cfg(debug_assertions)]
impl Drop for SecStackSinglePageAlloc {
    fn drop(&mut self) {
        // check for leaks
        assert_eq!(self.n_allocations.get(), 0, "memory leak");
        // check that the entire page contains only zeroized memory
        for offset in 0..self.page.size() {
            // SAFETY: `offset` is in-bounds of the memory page
            let byte = unsafe { self.page.offset(offset).read() };
            assert!(byte == 0);
        }
    }
}

#[cfg(any(unix, windows))]
impl SecStackSinglePageAlloc {
    /// Create a new `SecStackSinglePageAlloc` allocator. This allocates one
    /// page of memory to be used by the allocator. This page is only
    /// released once the allocator is dropped.
    ///
    /// # Errors
    /// The function returns an `PageAllocError` if no page could be allocated
    /// by the system or if the page could not be locked. The second can be
    /// caused either by memory starvation of the system or the process
    /// exceeding the amount of memory it is allowed to lock.
    ///
    /// For unprivileged processes amount of memory that locked is very limited
    /// on Linux. A process with `CAP_SYS_RESOURCE` can change the `mlock`
    /// limit using `setrlimit` from libc.
    pub fn new() -> Result<Self, mem::PageAllocError> {
        let page = mem::Page::alloc_new_lock()?;
        Ok(Self {
            n_allocations: Cell::new(0),
            stack_offset: Cell::new(0),
            bytes_left: Cell::new(page.size()),
            page,
        })
    }
}

impl SecStackSinglePageAlloc {
    /// Returns `true` iff `ptr` points to the final allocation on the memory
    /// page of `self`.
    ///
    /// # SAFETY
    /// This function cannot cause UB on it's own but for the result to be
    /// correct and the function not to panic, the following statements must
    /// hold:
    /// - `ptr` must have been allocated with the allocator `self`
    /// - `rounded_size` must be a size fitting the allocation pointed to by
    ///   `ptr` and must be a multiple of 8 (note that allocation sizes are
    ///   always a multiple of 8)
    ///
    /// In addition, `rounded_size` must be the maximal value satisfying the
    /// second point. If this cannot be assured then the result can be
    /// `false` even if the allocation pointed to by `ptr` is actually the
    /// final allocation.
    fn ptr_is_last_allocation(&self, ptr: NonNull<u8>, rounded_size: usize) -> bool {
        // SAFETY: this doesn't overflow as `ptr` was returned by a previous allocation
        // request so lies in our memory page, so `ptr` is larger than the page
        // pointer
        let alloc_start_offset = unsafe { large_offset_from(ptr.as_ptr(), self.page.as_ptr()) };
        // this doesn't overflow since `rounded_size` fits the allocation pointed to by
        // `ptr`
        let alloc_end_offset = alloc_start_offset + rounded_size;
        // `alloc_end_offset` is the stack offset directly after it's allocation
        alloc_end_offset == self.stack_offset.get()
    }

    /// Update the allocators metadata to match advancing the stack pointer by `advance` bytes,
    /// and update count of allocated bytes with `alloc_size`.
    ///
    /// Internal function used in the allocation function.
    ///
    /// # Safety
    /// `advance` must be a multiple of 8, and `advance` bounded by `self.bytes_left`.
    #[inline]
    unsafe fn advance_stack(&self, advance: usize) {
        // SAFETY: we only panic if the caller didn't uphold the safety contract
        debug_assert!(advance <= self.bytes_left.get());
        debug_assert_eq!(advance % 8, 0);

        // SAFETY: doesn't wrap
        let new_stack_offset = unsafe { self.stack_offset.get().unchecked_add(advance) };
        // SAFETY: stays multiple of 8
        self.stack_offset.set(new_stack_offset);

        // SAFETY: doesn't wrap
        let new_bytes_left = unsafe { self.bytes_left.get().unchecked_sub(advance) };
        // SAFETY: stays multiple of 8
        self.bytes_left.set(new_bytes_left);
    }

    /// Update the allocators metadata to match receding the stack pointer by `advance` bytes,
    /// and update count of allocated bytes with `alloc_size`.
    ///
    /// Internal function used in the allocation function.
    ///
    /// # Safety
    /// `recess` must be a multiple of 8 and bounded by `self.stack_offset`.
    #[inline]
    unsafe fn recede_stack(&self, recess: usize) {
        // SAFETY: we only panic if the caller didn't uphold the safety contract
        debug_assert!(recess <= self.stack_offset.get());
        debug_assert_eq!(recess % 8, 0);

        // SAFETY: doesn't wrap
        let new_stack_offset = unsafe { self.stack_offset.get().unchecked_sub(recess) };
        // SAFETY: stays multiple of 8
        self.stack_offset.set(new_stack_offset);

        // SAFETY: doesn't wrap
        let new_bytes_left = unsafe { self.bytes_left.get().unchecked_add(recess) };
        // SAFETY: stays multiple of 8
        self.bytes_left.set(new_bytes_left);
    }

    /// Increment the allocation count.
    ///
    /// The allocation count keeps track of the current number of non-zero-sized
    /// allocations made with the allocator.
    fn increment_alloc_count(&self) {
        self.n_allocations.set(self.n_allocations.get() + 1);
    }

    /// Decrement the allocation count.
    ///
    /// The allocation count keeps track of the current number of non-zero-sized
    /// allocations made with the allocator.
    fn decrement_alloc_count(&self) {
        self.n_allocations.set(self.n_allocations.get() - 1);
    }

    /// Reset the allocator to its fresh state.
    ///
    /// # Safety
    /// There must be no currently allocated blocks for `self`.
    unsafe fn reset(&self) {
        self.stack_offset.set(0);
        self.n_allocations.set(0);
        self.bytes_left.set(self.page.size());
    }

    /// Create a zero-sized allocation.
    ///
    /// # Safety
    /// `align` must be a power of 2
    #[must_use]
    pub unsafe fn allocate_zerosized(align: usize) -> NonNull<[u8]> {
        // SAFETY: we only panic if the caller didn't uphold the safety contract
        debug_assert!(align.is_power_of_two());

        // SAFETY: creating a pointer is safe, using it not; `dangling` is non-null
        let dangling: *mut u8 = ptr::without_provenance_mut(align);
        let zerosized_slice: *mut [u8] = ptr::slice_from_raw_parts_mut(dangling, 0);
        // SAFETY: zerosized_slice has a non-null pointer part since `align` > 0
        unsafe { NonNull::new_unchecked(zerosized_slice) }
    }

    /// Reallocate allocation into a smaller one.
    ///
    /// This won't try to reuse the existing allocation but forces a new
    /// allocation. Useful if the existing allocation e.g. doesn't have the
    /// correct alignment.
    ///
    /// [`Self::shrink`] falls back to this function if the current allocation
    /// cannot be reused.
    ///
    /// # Safety
    /// Safety contract of this function is identical to that of [`Allocator::shrink`].
    pub unsafe fn realloc_shrink(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> AllocResult {
        // default implementation of `Allocator::shrink` from std
        // SAFETY: we only panic if the caller didn't uphold the safety contract
        debug_assert!(
            new_layout.size() <= old_layout.size(),
            "`new_layout.size()` must be smaller than or equal to `old_layout.size()`"
        );

        let new_ptr = self.allocate(new_layout)?;

        // SAFETY: because `new_layout.size()` must be lower than or equal to
        // `old_layout.size()`, both the old and new memory allocation are valid for reads and
        // writes for `new_layout.size()` bytes. Also, because the old allocation wasn't yet
        // deallocated, it cannot overlap `new_ptr`. Thus, the call to `copy_nonoverlapping` is
        // safe. The safety contract for `dealloc` must be upheld by the caller.
        unsafe {
            ptr::copy_nonoverlapping(ptr.as_ptr(), nonnull_as_mut_ptr(new_ptr), new_layout.size());
            self.deallocate(ptr, old_layout);
        }

        Ok(new_ptr)
    }

    /// Like [`Allocator::shrink`] but when the current alignment suffices.
    ///
    /// # Safety
    /// As for [`Allocator::shrink`], except that the alignment for the layouts
    /// is not passed in as an argument. In particular `new_size` must be at
    /// most `old_size`.
    pub unsafe fn shrink_in_place(
        &self,
        ptr: NonNull<u8>,
        old_size: usize,
        new_size: usize,
    ) -> AllocResult {
        // SAFETY: we only panic if the caller didn't uphold the safety contract
        debug_assert!(new_size <= old_size);

        // round size to `8` to obtain the originally allocated size
        let rounded_size: usize = align_up_usize(old_size, 8);

        // SAFETY: `new_size <= old_size` so addition stays in-bounds of the
        // page and the subtraction doesn't wrap, and the new pointer-size pair
        // is in-bounds of the page
        unsafe {
            zeroize_mem(
                ptr.add(new_size).as_ptr(),
                rounded_size.unchecked_sub(new_size),
            )
        };

        let new_rounded_size: usize = align_up_usize(new_size, 8);

        if self.ptr_is_last_allocation(ptr, rounded_size) {
            // SAFETY: doesn't wrap since `new_size <= old_size`, and rounding
            // preserves the inequality
            let size_decrease = unsafe { rounded_size.unchecked_sub(new_rounded_size) };

            // SAFETY: `size_decrease` is at most the allocation size
            unsafe { self.recede_stack(size_decrease) };
        }

        // if the allocation is not the final one then there is no point in
        // shrinking, but we have to still do it since otherwise the user might
        // write to the "excess" memory and then deallocate with the layout that
        // was passed to `shrink`, and we wouldn't zeroize the excess memory

        Ok(NonNull::slice_from_raw_parts(ptr, new_rounded_size))
    }

    /// Reallocate allocation into a larger one.
    ///
    /// This won't try to reuse the existing allocation but forces a new
    /// allocation. Useful if the existing allocation e.g. doesn't have the
    /// correct alignment, or is not the last one on the memory page.
    ///
    /// [`Self::grow`] and [`Self::grow_zeroed`] fall back to this function if
    /// the current allocation cannot be reused.
    ///
    /// # Safety
    /// Safety contract of this function is identical to that of
    /// [`Allocator::grow`].
    pub unsafe fn realloc_grow(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> AllocResult {
        // default implementation of `Allocator::grow` from std
        // SAFETY: we only panic if the caller didn't uphold the safety contract
        debug_assert!(
            new_layout.size() >= old_layout.size(),
            "`new_layout.size()` must be greater than or equal to `old_layout.size()`"
        );

        let new_ptr = self.allocate(new_layout)?;

        // SAFETY: because `new_layout.size()` must be greater than or equal to
        // `old_layout.size()`, both the old and new memory allocation are valid for reads and
        // writes for `old_layout.size()` bytes. Also, because the old allocation wasn't yet
        // deallocated, it cannot overlap `new_ptr`. Thus, the call to `copy_nonoverlapping` is
        // safe. The safety contract for `dealloc` must be upheld by the caller.
        unsafe {
            ptr::copy_nonoverlapping(ptr.as_ptr(), nonnull_as_mut_ptr(new_ptr), old_layout.size());
            self.deallocate(ptr, old_layout);
        }

        Ok(new_ptr)
    }
}

unsafe impl Allocator for SecStackSinglePageAlloc {
    // The backing memory is zeroed on deallocation and `mmap` initialises the
    // memory with zeros so every allocation has zeroed memory.
    // We always return a multiple of 8 bytes and a minimal alignment of 8. This
    // allows for fast zeroization and reduces the chance for (external) memory
    // fragmentation, at the cost of increased internal memory fragmentation.
    fn allocate_zeroed(&self, layout: Layout) -> AllocResult {
        // SAFETY: we only panic if the caller didn't uphold the safety contract
        debug_assert!(layout.align().is_power_of_two());

        // catch zero sized allocations immediately so we do not have to bother with
        // them
        if layout.size() == 0 {
            // SAFETY: `layout.align()` is a power of 2 since that is required by the
            // `Layout` type
            return Ok(unsafe { Self::allocate_zerosized(layout.align()) });
        }
        // if the request is larger than the number of bytes we have left at till the end of our
        // page, then we can't satisfy the request, so error out
        if layout.size() > self.bytes_left.get() {
            return alloc_err();
        }
        // thus `layout.size() <= self.bytes_left`, but `self.bytes_left` is a multiple of 8,
        // so we can round up to a multiple of 8, preserving the inequality
        let rounded_req_size = layout.size().wrapping_add(7usize) & !7usize;
        // thus `rounded_req_size <= self.bytes_left`

        // SAFETY: `self.stack_offset` is at most the page size so fits an `isize` and
        // the addition does not wrap.
        // SAFETY: `self.stack_offset` is at most the page size so the result of `add`
        // still points into the mapped memory page or one byte after it
        // SAFETY: hence the use of `add` is sound
        let stack_ptr = unsafe { self.page.offset(self.stack_offset.get()) };
        // also the pointer is 8 byte aligned since `self.stack_offset` is a multiple of
        // 8 and the page pointer is page aligned

        // we use a minimum alignment of 8 since this is fast for zeroizers and reduces external
        // memory fragmentation
        if layout.align() <= 8 {
            // fast path for low align

            // SAFETY: `rounded_req_size` is a multiple of 8 and bounded by `self.bytes_left`
            unsafe { self.advance_stack(rounded_req_size) };
            self.increment_alloc_count();
            Ok(NonNull::<[u8]>::slice_from_raw_parts(
                stack_ptr,
                rounded_req_size,
            ))
        } else {
            // slower path for large align

            // first pointer >= `stack_ptr` which is `layout.align()` bytes aligned
            // SAFETY: `layout.align()` is a power of 2
            let next_aligned_ptr = unsafe { align_up_ptr_mut(stack_ptr.as_ptr(), layout.align()) };
            // if this wraps the address space, then the result is null and the layout
            // doesn't fit the remaining memory of our page, so error
            let Some(next_aligned_ptr) = NonNull::new(next_aligned_ptr) else {
                return alloc_err();
            };
            // offset of `next_align_ptr` relative from the top of the stack
            // SAFETY: `next_align_ptr` is higher in the memory than `stack_ptr`
            let align_advance =
                unsafe { large_offset_from(next_aligned_ptr.as_ptr(), stack_ptr.as_ptr()) };
            // error if `next_aligned_ptr` falls outside of our page
            if align_advance > self.bytes_left.get() {
                return alloc_err();
            }

            // the offset of the end of the requested allocation, relative to `stack_ptr`
            // SAFETY: `align_advance` and `rounded_req_size` are bounded by the page size, and
            // double the page size still fits in a `usize`.
            let total_advance = unsafe { align_advance.unchecked_add(rounded_req_size) };
            // if this doesn't fit our page, error
            if total_advance > self.bytes_left.get() {
                return alloc_err();
            }

            // if we reach here then [next_aligned_ptr .. next_aligned_ptr + rounded_req_size)
            // lies entirely within our memory page

            // SAFETY: `total_advance` and `rounded_req_size` are multiples of 8, bounded by
            // `self.bytes_left`
            unsafe { self.advance_stack(total_advance) };
            self.increment_alloc_count();
            Ok(NonNull::<[u8]>::slice_from_raw_parts(
                next_aligned_ptr,
                rounded_req_size,
            ))
        }
    }

    fn allocate(&self, layout: Layout) -> AllocResult {
        // zero initialisation doesn't come at a cost, see `allocate_zeroed`
        self.allocate_zeroed(layout)
    }

    unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
        // catch zero sized allocations immediately so we do not have to bother with them
        if layout.size() == 0 {
            return;
        }

        // SAFETY: we only panic if the caller didn't uphold the safety contract
        // `ptr` must be returned by this allocator, so it lies in the currently used
        // part of the memory page
        debug_assert!(self.page.ptr() <= ptr);
        debug_assert!(ptr.as_ptr() <= self.page.as_ptr().wrapping_add(self.stack_offset.get()));

        // `layout` must fit the block returned by `allocate` so `layout.size()` now is in the
        // range `layout.size() ..= rounded_req_size`. Therefore, this `rounded_req_size` is
        // identical `rounded_req_size` in `allocate`
        let rounded_req_size = align_up_usize(layout.size(), 8);

        // The pointer we got from the caller might have provenance for only
        // `layout.size()` bytes. We reconstruct the pointer with our full page
        // provenance, so that `ptr` is valid for `rounded_req_size` byte writes.
        let ptr = self.page.ptr().with_addr(ptr.addr());

        // securely wipe the deallocated memory
        // SAFETY: `ptr` is valid for writes of `rounded_req_size` bytes since it was
        // previously successfully allocated (by the safety contract for this
        // function) and not yet deallocated
        unsafe { zeroize_mem(ptr.as_ptr(), rounded_req_size) };

        self.decrement_alloc_count();

        // if `self.bytes` is now 0 then this was the last allocation
        // hence we can reset the allocator: reset the stack offset
        if self.n_allocations.get() == 0 {
            unsafe { self.reset() };
            return;
        }

        // otherwise, if this allocation was the last one on the stack, rewind the stack
        // offset so we can reuse the memory for later allocation requests

        // offset of the start of the allocation relative to the page pointer
        // SAFETY: doesn't overflow as `ptr` lies in our memory page,
        // so `ptr` is larger than the page pointer
        let alloc_offset = unsafe { large_offset_from(ptr.as_ptr(), self.page.as_ptr()) };
        // if the allocation were the last allocation, then it would have this
        // as its starting offset
        // SAFETY: doesn't wrap since there is at least an allocation of size `rounded_req_size`
        let hyp_alloc_offset = unsafe { self.stack_offset.get().unchecked_sub(rounded_req_size) };

        if alloc_offset == hyp_alloc_offset {
            // SAFETY: `alloc_start_offset` is a multiple of 8 since `ptr` and the page
            // pointer are 8 byte aligned
            self.stack_offset.set(alloc_offset);

            // SAFETY: doesn't wrap
            let new_bytes_left = unsafe { self.bytes_left.get().unchecked_add(rounded_req_size) };
            // SAFETY: stays multiple of 8
            self.bytes_left.set(new_bytes_left);
        }
    }

    unsafe fn shrink(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> AllocResult {
        // SAFETY: we only panic if the caller didn't uphold the safety contract
        debug_assert!(
            new_layout.size() <= old_layout.size(),
            "`new_layout.size()` must be smaller than or equal to `old_layout.size()`"
        );

        // catch zero sized allocations immediately so we do not have to bother with them
        if new_layout.size() == 0 {
            // SAFETY: safety contract must be uphold by the caller
            unsafe {
                self.deallocate(ptr, old_layout);
            }
            // SAFETY: `layout.align()` is a power of 2
            return Ok(unsafe { Self::allocate_zerosized(new_layout.align()) });
        }

        // `ptr` must be returned by this allocator, so it lies in the currently used
        // part of the memory page
        debug_assert!(self.page.ptr() <= ptr);
        debug_assert!(ptr.as_ptr() <= self.page.as_ptr().wrapping_add(self.stack_offset.get()));

        // check whether the existing allocation has the requested alignment
        if is_aligned_ptr(ptr.as_ptr(), new_layout.align()) {
            // SAFETY: uphold by caller, old pointer was already aligned
            unsafe { self.shrink_in_place(ptr, old_layout.size(), new_layout.size()) }
        } else {
            // wrong alignment, we have to reallocate
            // SAFETY: safety contract must be uphold by the caller
            unsafe { self.realloc_shrink(ptr, old_layout, new_layout) }
        }
    }

    unsafe fn grow_zeroed(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> AllocResult {
        // SAFETY: we only panic if the caller didn't uphold the safety contract
        debug_assert!(
            new_layout.size() >= old_layout.size(),
            "`new_layout.size()` must be greater than or equal to `old_layout.size()`"
        );

        // catch zero sized allocations immediately so we do not have to bother with them
        if old_layout.size() == 0 {
            // old allocation was zero sized so no need for deallocation
            return self.allocate(new_layout);
        }

        // `ptr` must be returned by this allocator, so it lies in the currently used
        // part of the memory page
        debug_assert!(self.page.ptr() <= ptr);
        debug_assert!(ptr.as_ptr() <= self.page.as_ptr().wrapping_add(self.stack_offset.get()));

        // round old layout size to a multiple of 8, since allocation sizes are multiples of 8
        let rounded_size: usize = align_up_usize(old_layout.size(), 8);

        // if we are both the last allocation and have sufficient alignment, then we can grow the
        // allocation in-place, otherwise simply reallocate
        if is_aligned_ptr(ptr.as_ptr(), new_layout.align())
            && self.ptr_is_last_allocation(ptr, rounded_size)
        {
            // check whether we have enough space left for the grown allocation
            // NOTE: the RHS doesn't wrap since twice the page size fits in a `usize`
            if new_layout.size() > self.bytes_left.get() + rounded_size {
                return alloc_err();
            }

            let new_rounded_size: usize = align_up_usize(new_layout.size(), 8);

            // SAFETY: doesn't wrap since `new_layout.size() >= old_layout.size()` and this is
            // preserved under rounding
            let size_increase: usize = unsafe { new_rounded_size.unchecked_sub(rounded_size) };
            // SAFETY: we have at least `new_layout.size() - rounded_size` bytes left, but the
            // number of bytes left is a multiple of 8, so we have at least
            // `new_rounded_size - rounded_size == size_increase` bytes left; also `size_increase`
            // is a multiple of 8
            unsafe { self.advance_stack(size_increase) };

            Ok(NonNull::slice_from_raw_parts(ptr, new_rounded_size))
        } else {
            // SAFETY: uphold by caller
            unsafe { self.realloc_grow(ptr, old_layout, new_layout) }
        }
    }

    unsafe fn grow(&self, ptr: NonNull<u8>, old_layout: Layout, new_layout: Layout) -> AllocResult {
        // SAFETY: caller must uphold safety contract of `Allocator::grow_zeroed`
        unsafe { self.grow_zeroed(ptr, old_layout, new_layout) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::drop;

    #[derive(Copy, Clone, Debug, PartialEq, Eq)]
    #[repr(align(16))]
    struct Align16(u128);

    #[derive(Copy, Clone, Debug, PartialEq, Eq)]
    #[repr(align(16))]
    struct ByteAlign16(u8);

    #[test]
    fn create_consistency() {
        let allocator = SecStackSinglePageAlloc::new().expect("allocator creation failed");
        allocator.consistency_check();
    }

    #[test]
    fn box_allocation_8b() {
        let allocator = SecStackSinglePageAlloc::new().expect("allocator creation failed");
        allocator.consistency_check();
        {
            let _heap_mem = Box::new_in([1u8; 8], &allocator);
            allocator.consistency_check();
        } // drop `_heap_mem`
        allocator.consistency_check();
        // drop `allocator`
    }

    #[test]
    fn box_allocation_9b() {
        let allocator = SecStackSinglePageAlloc::new().expect("allocator creation failed");
        allocator.consistency_check();
        {
            let _heap_mem = Box::new_in([1u8; 9], &allocator);
            allocator.consistency_check();
        } // drop `_heap_mem`
        allocator.consistency_check();
        // drop `allocator`
    }

    #[test]
    fn box_allocation_zst() {
        let allocator = SecStackSinglePageAlloc::new().expect("allocator creation failed");
        allocator.consistency_check();
        {
            let _heap_mem = Box::new_in([(); 8], &allocator);
            allocator.consistency_check();
        } // drop `_heap_mem`
        allocator.consistency_check();
        // drop `allocator`
    }

    #[test]
    fn multiple_box_allocations() {
        let allocator = SecStackSinglePageAlloc::new().expect("allocator creation failed");
        allocator.consistency_check();
        {
            let _heap_mem = Box::new_in([1u8; 9], &allocator);
            allocator.consistency_check();
            {
                let _heap_mem2 = Box::new_in([1u8; 9], &allocator);
                allocator.consistency_check();
            } // drop `_heap_mem2`
            allocator.consistency_check();
            {
                let _heap_mem2prime = Box::new_in([1u8; 9], &allocator);
                allocator.consistency_check();
            } // drop `_heap_mem2prime`
            allocator.consistency_check();
        } // drop `_heap_mem`
        allocator.consistency_check();
        // drop `allocator`
    }

    #[test]
    fn multiple_box_allocations_high_align() {
        let allocator = SecStackSinglePageAlloc::new().expect("allocator creation failed");
        allocator.consistency_check();
        {
            let _heap_mem = Box::new_in([Align16(1); 5], &allocator);
            allocator.consistency_check();
            {
                let _heap_mem2 = Box::new_in([Align16(1); 9], &allocator);
                allocator.consistency_check();
            } // drop `_heap_mem2`
            allocator.consistency_check();
            {
                let _heap_mem2prime = Box::new_in([Align16(1); 2], &allocator);
                allocator.consistency_check();
            } // drop `_heap_mem2prime`
            allocator.consistency_check();
        } // drop `_heap_mem`
        allocator.consistency_check();
        // drop `allocator`
    }

    #[test]
    fn multiple_box_allocations_mixed_align() {
        let allocator = SecStackSinglePageAlloc::new().expect("allocator creation failed");
        allocator.consistency_check();
        {
            let _heap_mem = Box::new_in([1u8; 17], &allocator);
            allocator.consistency_check();
            {
                let _heap_mem2 = Box::new_in([Align16(1); 9], &allocator);
                allocator.consistency_check();
            } // drop `_heap_mem2`
            allocator.consistency_check();
            {
                let _heap_mem2prime = Box::new_in([Align16(1); 2], &allocator);
                allocator.consistency_check();
            } // drop `_heap_mem2prime`
            allocator.consistency_check();
        } // drop `_heap_mem`
        allocator.consistency_check();
        // drop `allocator`
    }

    #[test]
    fn many_box_allocations_mixed_align_nonstacked_drop() {
        let allocator = SecStackSinglePageAlloc::new().expect("allocator creation failed");
        allocator.consistency_check();
        {
            let heap_mem1 = Box::new_in([Align16(1); 11], &allocator);
            allocator.consistency_check();
            let heap_mem2 = Box::new_in([ByteAlign16(1); 51], &allocator);
            allocator.consistency_check();
            let heap_mem3 = Box::new_in([1u8; 143], &allocator);
            allocator.consistency_check();
            drop(heap_mem3);
            allocator.consistency_check();
            let heap_mem4 = Box::new_in(ByteAlign16(1), &allocator);
            allocator.consistency_check();
            let heap_mem5 = Box::new_in(Align16(1), &allocator);
            allocator.consistency_check();
            drop(heap_mem2);
            allocator.consistency_check();
            drop(heap_mem1);
            allocator.consistency_check();
            drop(heap_mem4);
            allocator.consistency_check();
            drop(heap_mem5);
            allocator.consistency_check();
        } // drop `_heap_mem`
        allocator.consistency_check();
        // drop `allocator`
    }

    #[test]
    fn vec_allocation_9b() {
        let allocator = SecStackSinglePageAlloc::new().expect("allocator creation failed");
        allocator.consistency_check();
        {
            let _heap_mem = Vec::<u8, _>::with_capacity_in(9, &allocator);
            allocator.consistency_check();
        } // drop `_heap_mem`
        allocator.consistency_check();
        // drop `allocator`
    }

    #[test]
    fn vec_allocation_grow_repeated() {
        let allocator = SecStackSinglePageAlloc::new().expect("allocator creation failed");
        allocator.consistency_check();
        {
            let mut heap_mem = Vec::<u8, _>::with_capacity_in(9, &allocator);
            allocator.consistency_check();
            heap_mem.reserve(10);
            allocator.consistency_check();
            heap_mem.reserve(17);
            allocator.consistency_check();
        } // drop `heap_mem`
        allocator.consistency_check();
        // drop `allocator`
    }

    #[test]
    fn vec_allocation_nonfinal_grow() {
        let allocator = SecStackSinglePageAlloc::new().expect("allocator creation failed");
        allocator.consistency_check();
        {
            let mut heap_mem = Vec::<u8, _>::with_capacity_in(9, &allocator);
            allocator.consistency_check();
            {
                let _heap_mem2 = Box::new_in(37_u64, &allocator);
                allocator.consistency_check();
                heap_mem.reserve(10);
                allocator.consistency_check();
                heap_mem.reserve(17);
                allocator.consistency_check();
            } // drop `_heap_mem2`
            allocator.consistency_check();
        } // drop `heap_mem`
        allocator.consistency_check();
        // drop `allocator`
    }

    #[test]
    fn vec_allocation_shrink() {
        let allocator = SecStackSinglePageAlloc::new().expect("allocator creation failed");
        allocator.consistency_check();
        {
            let mut heap_mem = Vec::<u8, _>::with_capacity_in(9, &allocator);
            allocator.consistency_check();
            heap_mem.push(255);
            allocator.consistency_check();
            heap_mem.shrink_to_fit();
            allocator.consistency_check();
        } // drop `heap_mem`
        allocator.consistency_check();
        // drop `allocator`
    }

    #[test]
    fn vec_allocation_nonfinal_shrink() {
        let allocator = SecStackSinglePageAlloc::new().expect("allocator creation failed");
        allocator.consistency_check();
        {
            let mut heap_mem = Vec::<u8, _>::with_capacity_in(9, &allocator);
            allocator.consistency_check();
            {
                let _heap_mem2 = Box::new_in(37_u64, &allocator);
                allocator.consistency_check();
                heap_mem.push(1);
                allocator.consistency_check();
                heap_mem.shrink_to_fit();
                allocator.consistency_check();
            } // drop `_heap_mem2`
            allocator.consistency_check();
        } // drop `heap_mem`
        allocator.consistency_check();
        // drop `allocator`
    }

    #[test]
    fn allocate_zeroed() {
        let allocator = SecStackSinglePageAlloc::new().expect("allocator creation failed");

        let layout = Layout::new::<[u8; 16]>();
        let ptr = allocator
            .allocate_zeroed(layout)
            .expect("allocation failed");
        for i in 0..16 {
            let val: u8 = unsafe { (ptr.as_ptr() as *const u8).add(i).read() };
            assert_eq!(val, 0_u8);
        }
        unsafe {
            allocator.deallocate(ptr.cast(), layout);
        }
    }
}
