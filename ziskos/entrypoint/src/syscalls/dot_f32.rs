//! f32 dot-product system call interception (experimental)

#[cfg(zisk_guest)]
use crate::ziskos_syscall_ret_u64;

pub use zisk_definitions::{dot_f32_reference, DOT_F32_MAX_N, DOT_F32_NAN, SYSCALL_DOT_F32_ID};

#[derive(Debug)]
#[repr(C)]
pub struct SyscallDotF32Params {
    /// Address of the first vector of `f32` values, 8-byte aligned.
    pub x: *const f32,
    /// Address of the second vector, 8-byte aligned.
    pub y: *const f32,
    /// Number of values in each vector: even, at most [`DOT_F32_MAX_N`].
    pub n: u64,
    /// Must be 0.
    pub flags: u64,
    /// Must be 0.
    pub block: u64,
    /// Must be null.
    pub out: *mut u32,
}

/// Executes the experimental `DotF32` operation: `Σ x[i]·y[i]` over two vectors of `n` `f32`
/// values, computed exactly and rounded once to `f32`, to nearest, ties to even. An exact zero
/// gives +0.0, and a ±∞ or NaN input gives the canonical NaN ([`DOT_F32_NAN`]); the DotF32 state
/// machine proves only finite inputs with a finite result, at most 4096 values per call.
///
/// ### Safety
///
/// `x` and `y` must point to `n` readable `f32`, both 8-byte aligned, with the rules above met.
#[allow(unused_variables)]
#[cfg_attr(not(feature = "hints"), no_mangle)]
#[cfg_attr(feature = "hints", export_name = "hints_syscall_dot_f32")]
pub unsafe extern "C" fn syscall_dot_f32(params: &SyscallDotF32Params) -> f32 {
    #[cfg(not(zisk_guest))]
    {
        let n = params.n as usize;
        let x = unsafe { core::slice::from_raw_parts(params.x as *const u32, n) };
        let y = unsafe { core::slice::from_raw_parts(params.y as *const u32, n) };
        f32::from_bits(dot_f32_reference(x, y))
    }
    #[cfg(zisk_guest)]
    {
        f32::from_bits(ziskos_syscall_ret_u64!(SYSCALL_DOT_F32_ID, params) as u32)
    }
}
