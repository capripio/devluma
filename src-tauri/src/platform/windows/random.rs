//! Random bytes from the system's generator.

use windows::Win32::Security::Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom};

pub fn fill(buf: &mut [u8]) -> std::io::Result<()> {
    // SAFETY: `buf` is a valid, writable slice for the duration of the call.
    unsafe { BCryptGenRandom(None, buf, BCRYPT_USE_SYSTEM_PREFERRED_RNG) }
        .ok()
        .map_err(|e| std::io::Error::other(e.message()))
}

#[cfg(test)]
mod tests {
    #[test]
    fn fills_the_whole_buffer() {
        let (mut a, mut b) = ([0u8; 64], [0u8; 64]);
        super::fill(&mut a).unwrap();
        super::fill(&mut b).unwrap();
        assert_ne!(a, b);
        assert_ne!(a[32..], [0u8; 32]);
    }
}
