//! Pure-Rust `#![no_std]` fallback shim for `psm` (Portable Stack Manipulation).
//!
//! Matches the exact fallback surface upstream `psm` exposes when neither
//! `cfg(asm)` nor `cfg(switchable_stack)` is enabled (such as on Miri or
//! targets without assembly files). This removes the `cc` build-script
//! dependency so `toolkit-core` can be checked for `aarch64-linux-android`
//! without requiring an external Android NDK C/assembler toolchain.

#![no_std]

/// The direction into which the stack grows as stack frames are made.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum StackDirection {
    Ascending = 1,
    Descending = 2,
}

/// Returns the current hardware stack pointer on primary architectures (or a
/// conservative stack-frame address fallback elsewhere) using pure Rust with
/// zero external C/assembler build dependencies.
#[inline(always)]
pub fn stack_pointer() -> *mut u8 {
    #[cfg(target_arch = "x86_64")]
    {
        let sp: *mut u8;
        unsafe {
            core::arch::asm!("mov {}, rsp", out(reg) sp, options(nomem, nostack, preserves_flags));
        }
        sp
    }
    #[cfg(target_arch = "aarch64")]
    {
        let sp: *mut u8;
        unsafe {
            core::arch::asm!("mov {}, sp", out(reg) sp, options(nomem, nostack, preserves_flags));
        }
        sp
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        let mut local = core::mem::MaybeUninit::<u8>::uninit();
        unsafe {
            local.as_mut_ptr().write_volatile(0);
        }
        local.as_mut_ptr()
    }
}

/// Outputs the `no` branch because assembly-backed stack manipulation is disabled.
#[macro_export]
macro_rules! psm_stack_manipulation {
    (yes { $($yes: tt)* } no { $($no: tt)* }) => { $($no)* };
}

/// Outputs the `no` branch because assembly-backed stack introspection is disabled.
#[macro_export]
macro_rules! psm_stack_information {
    (yes { $($yes: tt)* } no { $($no: tt)* }) => { $($no)* };
}
