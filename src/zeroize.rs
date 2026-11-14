//! Securely wiping memory
//!
//! See [`zeroize_mem`].

/// Zeroize the memory pointed to by `ptr` and of size `len` bytes.
///
/// This is guarantied to be not elided by the compiler, even if the memory is not read again.
///
/// # Safety
/// The caller *must* ensure that `ptr` is valid for writes of `len` bytes, see the [`std::ptr`]
/// documentation. In particular this function is not atomic, so the memory *must not* be accessed
/// concurrently.
pub unsafe fn zeroize_mem(ptr: *mut u8, len: usize) {
    // Use a memset followed by an empty `asm!` block. The `asm!` gets the
    // pointer as input, so it could theoretically read from the just zeroized
    // memory. Thus, the writes can not be eliminated by the compiler.

    // SAFETY: the caller must uphold the safety contract of `write_bytes`
    unsafe { ptr.write_bytes(0, len) };

    // Optimisation barier, so the writes can not be optimised out
    //
    // For miri we simply omit this; it will be unoptimised and not production anyway
    #[cfg(not(miri))]
    unsafe {
        // Story: loads `len` bytes from `ptr` and writes them out (IO)
        core::arch::asm!(
            "/* {0} */",
            in(reg) ptr,
            options(nostack, readonly, preserves_flags),
        )
    };
}

#[cfg(test)]
mod tests {
    use super::zeroize_mem;

    #[test]
    fn test_b127() {
        let mut array: [u8; 127] = [0xAF; 127];
        let ptr: *mut u8 = array[..].as_mut_ptr();
        unsafe { zeroize_mem(ptr, 127) };
        assert_eq!(array, [0u8; 127]);
    }

    #[test]
    fn test_b239_lowalign() {
        // ensure we get 8 byte aligned memory
        let mut array: [u64; 30] = [0x_AFAFAFAF_AFAFAFAF; 30];

        // zeroize everything but the first byte, so the pointer to the memory will have
        // an alignment of 1 byte

        let array_ptr: *mut u64 = array[..].as_mut_ptr();
        // 1 byte aligned; SAFETY: resulting `ptr` still pointing in array
        let ptr: *mut u8 = unsafe { array_ptr.cast::<u8>().add(1) };
        // this should still be safe
        unsafe { zeroize_mem(ptr, 30 * 8 - 1) };

        let mut expected: [u64; 30] = [0; 30];
        expected[0] = u64::from_ne_bytes([0x_AF, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(&array[..], &expected[..]);
    }
}
