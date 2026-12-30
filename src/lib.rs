#![feature(error_in_core)]
#![no_std]
#![allow(unused)]

extern crate alloc;

pub mod prelude;
pub mod utils;

pub use prelude::*;
pub use utils::*;

mod checked;
pub use checked::{CheckedError, CheckedExt4, FallibleBlockDevice, WritableBlockDevice};

mod ext4_defs;
mod ext4_impls;

pub mod fuse_interface;
pub mod simple_interface;

pub use fuse_interface::*;
pub use simple_interface::*;

#[cfg(test)]
mod disk_offset_tests;
