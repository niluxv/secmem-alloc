# secmem-alloc ![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue) [![secmem-alloc on crates.io](https://img.shields.io/crates/v/secmem-alloc)](https://crates.io/crates/secmem-alloc) [![secmem-alloc on docs.rs](https://docs.rs/secmem-alloc/badge.svg)](https://docs.rs/secmem-alloc) [![Source Code Repository](https://img.shields.io/badge/Code-On%20GitHub-blue?logo=GitHub)](https://github.com/niluxv/secmem-alloc) [![Rust Version: 1.100.0](https://img.shields.io/badge/rustc-1.100.0-orange.svg)](https://github.com/rust-lang/rust/releases/tag/1.100.0)

`secmem-alloc` is a crate designed allocate private/secret memory. It is
intended to be used for storing cryptographic secrets in memory. This crate
provides custom allocators using various techniques to improve secrecy of
the memory, most notably zeroization on deallocation.

## Examples

For example, we read in a secret password from standard-in, which we want to
zeroize on drop (deallocation). Note that this code does leave the password
visible on the prompt; it is only to give an idea of how to use this crate.

```rust
use std::alloc::{Allocator, Global};
use secmem_alloc::zeroizing_alloc::ZeroizeAlloc;

fn read_password<A: Allocator>(buf: &mut Vec<u8, A>) {
    // query password from the user and put it in `buf`
}

fn main() {
    println!("Please enter your password: ");
    let mut stdin = std::io::stdin();
    let allocator = ZeroizeAlloc::new(Global);
    let mut password = Vec::new_in(allocator);
    read_password(&mut password);

    // use `password` however you like
    // you can even grow and shrink the vector `password` and if it needs to be reallocated, the
    // old allocation is immediately zeroized

    // password is automatically zeroized on drop (deallocation)
}
```

As a second example assume you have a cryptographic secret key of 256 bytes,
which should be zeroized on drop. In addition, we don’t want the key to be
written to swap.

```rust
use core::alloc::Allocator;
use secmem_alloc::SinglePageBumpAlloc;

fn get_secret_key<A: Allocator>(buf: &mut Box<[u8; 256], A>) {
    // fill `buf` with the bytes of the secret key
}

fn main() {
    let allocator = SinglePageBumpAlloc::new().expect("could not create allocator");
    let mut key = Box::new_in([0_u8; 256], &allocator);
    get_secret_key(&mut key);

    // use `key` however you like
    // `key` will not be written to swap except possibly on hibernation

    // `key` is automatically zeroized on drop (deallocation)
}
```

## Cargo features

* `std` (default): Enable functionality that requires `std`. Currently only
  required for `Error` implements and required for tests. This feature is
  enabled by default.
* `nightly` (requires nightly): Enable some small improvements that are only
  possible with nightly features. This feature requires a nightly compiler.

## MSRV Policy

We might bump the MSRV in patch version bumps. This shouldn’t be an issue
given the new MSRV aware dependency resolver in cargo. This policy might
change as more unstable features get stabilised.
