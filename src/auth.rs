//! The two login schemes macOS Screen Sharing offers to third-party viewers.

use aes::cipher::{generic_array::GenericArray, BlockEncrypt, KeyInit};
use anyhow::{ensure, Context, Result};
use md5::{Digest, Md5};
use num_bigint::BigUint;
use zeroize::Zeroizing;

/// Security type 30: Mac account name and password, protected by Diffie-Hellman + AES-128.
///
/// Returns the bytes to send: 128 bytes of encrypted credentials, then our public key.
pub fn apple_dh_response(
    generator: u16,
    prime: &[u8],
    server_public: &[u8],
    username: &str,
    password: &str,
) -> Result<Vec<u8>> {
    let mut secret = Zeroizing::new(vec![0u8; prime.len()]);
    getrandom::fill(&mut secret).context("no secure random numbers available")?;
    let mut padding = [0u8; 128];
    getrandom::fill(&mut padding).context("no secure random numbers available")?;
    apple_dh_with(generator, prime, server_public, username, password, &secret, padding)
}

fn apple_dh_with(
    generator: u16,
    prime: &[u8],
    server_public: &[u8],
    username: &str,
    password: &str,
    secret: &[u8],
    padding: [u8; 128],
) -> Result<Vec<u8>> {
    let key_len = prime.len();
    // Each field is 64 bytes and must end with a zero byte.
    ensure!(username.len() < 64, "The username is too long for Screen Sharing (63 bytes at most).");
    ensure!(password.len() < 64, "The password is too long for Screen Sharing (63 bytes at most).");

    let p = BigUint::from_bytes_be(prime);
    let server_public = BigUint::from_bytes_be(server_public);
    let one = BigUint::from(1u8);
    ensure!(p > BigUint::from(3u8), "The Mac sent an invalid login key.");
    ensure!(
        server_public > one && server_public < &p - &one,
        "The Mac sent an invalid login key."
    );

    let secret = BigUint::from_bytes_be(secret);
    let our_public = BigUint::from(generator).modpow(&secret, &p);
    let shared = Zeroizing::new(left_pad(&server_public.modpow(&secret, &p), key_len));
    let key = Zeroizing::new(<[u8; 16]>::from(Md5::digest(shared.as_slice())));

    let mut block = Zeroizing::new(padding);
    put_field(&mut block[..64], username);
    put_field(&mut block[64..], password);

    let cipher = aes::Aes128::new(GenericArray::from_slice(key.as_slice()));
    for chunk in block.chunks_exact_mut(16) {
        cipher.encrypt_block(GenericArray::from_mut_slice(chunk));
    }

    let mut out = block.to_vec();
    out.extend(left_pad(&our_public, key_len));
    Ok(out)
}

fn put_field(field: &mut [u8], text: &str) {
    field[..text.len()].copy_from_slice(text.as_bytes());
    field[text.len()] = 0;
}

fn left_pad(n: &BigUint, len: usize) -> Vec<u8> {
    let bytes = n.to_bytes_be();
    let mut out = vec![0; len.saturating_sub(bytes.len())];
    out.extend(bytes);
    out
}

/// Security type 2: the classic VNC password. Only the first 8 bytes count.
pub fn vnc_response(challenge: &[u8; 16], password: &str) -> [u8; 16] {
    let mut key = Zeroizing::new([0u8; 8]);
    for (k, b) in key.iter_mut().zip(password.bytes()) {
        // VNC feeds DES its key with the bits of every byte reversed.
        *k = b.reverse_bits();
    }
    let cipher = des::Des::new(GenericArray::from_slice(key.as_slice()));
    let mut out = *challenge;
    for chunk in out.chunks_exact_mut(8) {
        cipher.encrypt_block(GenericArray::from_mut_slice(chunk));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use aes::cipher::BlockDecrypt;

    /// Play the Mac's side of the exchange and check it recovers the same credentials.
    #[test]
    fn server_can_decrypt_apple_login() {
        // 2^127 - 1 is prime, which is plenty for a test.
        let prime = ((BigUint::from(1u8) << 127u32) - BigUint::from(1u8)).to_bytes_be();
        let p = BigUint::from_bytes_be(&prime);
        let server_secret = BigUint::from(0x1234_5678_9abc_u64);
        let server_public = left_pad(&BigUint::from(5u8).modpow(&server_secret, &p), prime.len());

        let reply = apple_dh_response(5, &prime, &server_public, "alex", "contraseña").unwrap();
        assert_eq!(reply.len(), 128 + prime.len());

        let client_public = BigUint::from_bytes_be(&reply[128..]);
        let shared = left_pad(&client_public.modpow(&server_secret, &p), prime.len());
        let key = Md5::digest(&shared);
        let cipher = aes::Aes128::new(GenericArray::from_slice(&key));
        let mut plain = reply[..128].to_vec();
        for chunk in plain.chunks_exact_mut(16) {
            cipher.decrypt_block(GenericArray::from_mut_slice(chunk));
        }
        assert!(plain.starts_with(b"alex\0"));
        assert!(plain[64..].starts_with("contraseña\0".as_bytes()));
    }

    #[test]
    fn rejects_long_credentials_and_bad_keys() {
        let prime = ((BigUint::from(1u8) << 127u32) - BigUint::from(1u8)).to_bytes_be();
        let ok_key = [7u8; 16];
        assert!(apple_dh_response(2, &prime, &ok_key, &"x".repeat(64), "p").is_err());
        assert!(apple_dh_response(2, &prime, &ok_key, "u", &"x".repeat(64)).is_err());
        assert!(apple_dh_response(2, &prime, &[1], "u", "p").is_err());
        assert!(apple_dh_response(2, &[0; 16], &ok_key, "u", "p").is_err());
    }

    #[test]
    fn vnc_password_ignores_everything_after_eight_bytes() {
        let c = [9u8; 16];
        assert_eq!(vnc_response(&c, "12345678"), vnc_response(&c, "12345678zzz"));
        assert_ne!(vnc_response(&c, "12345678"), vnc_response(&c, "1234567"));
    }
}
