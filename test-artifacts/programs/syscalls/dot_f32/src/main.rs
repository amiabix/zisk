//! Tests the experimental dot_f32 precompile: fixed cases with their exact expected results, then
//! random vectors of GPT-2's lengths, against the reference semantics computed in the guest.

#![no_main]
ziskos::entrypoint!(main);

use ziskos::syscalls::{dot_f32_reference, syscall_dot_f32, SyscallDotF32Params};

/// Vectors must be 8-byte aligned.
#[repr(C, align(8))]
struct Aligned<const N: usize>([f32; N]);

fn dot(x: &[f32], y: &[f32]) -> u32 {
    assert_eq!(x.len(), y.len());
    assert!(x.as_ptr() as usize % 8 == 0 && y.as_ptr() as usize % 8 == 0);
    let params = SyscallDotF32Params {
        x: x.as_ptr(),
        y: y.as_ptr(),
        n: x.len() as u64,
        flags: 0,
        block: 0,
        out: core::ptr::null_mut(),
    };
    unsafe { syscall_dot_f32(&params) }.to_bits()
}

fn main() {
    let p2 = |e: i32| f32::from_bits(((127 + e) as u32) << 23);
    let cases: [([f32; 4], [f32; 4], u32); 5] = [
        ([1.0, 2.0, 3.0, 4.0], [1.0, 1.0, 1.0, 1.0], 10f32.to_bits()),
        ([3.0, -3.0, 0.0, -0.0], [2.0, 2.0, 1.0, 1.0], 0),
        // One rounding: 1 + 2^-24 + 2^-60 rounds up, where ordered f32 additions give 1
        ([1.0, p2(-24), p2(-60), 0.0], [1.0, 1.0, 1.0, 1.0], 0x3f80_0001),
        ([-1e-30, 0.0, 0.0, 0.0], [1e-30, 0.0, 0.0, 0.0], 0x8000_0000),
        ([1e20, -1e20, 1.5, 0.0], [3.0, 3.0, 2.0, 0.0], 3f32.to_bits()),
    ];
    for (x, y, want) in cases {
        let (x, y) = (Aligned(x), Aligned(y));
        assert_eq!(dot(&x.0, &y.0), want);
    }

    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        // A value in about [-4, 4) at varied scales, so products land in many buckets
        let m = (seed >> 40) as i32 - (1 << 23);
        m as f32 * f32::from_bits((((seed >> 8) & 31) as u32 + 100) << 23) / 8_388_608.0
    };
    let mut x = Aligned([0f32; 3072]);
    let mut y = Aligned([0f32; 3072]);
    let mut checked = 0u32;
    for n in [2usize, 768, 3072] {
        for _ in 0..4 {
            for i in 0..n {
                x.0[i] = next();
                y.0[i] = next();
            }
            let bits = |v: &[f32]| v.iter().map(|f| f.to_bits()).collect::<Vec<_>>();
            assert_eq!(
                dot(&x.0[..n], &y.0[..n]),
                dot_f32_reference(&bits(&x.0[..n]), &bits(&y.0[..n]))
            );
            checked += 1;
        }
    }
    ziskos::io::commit(&checked);
}
