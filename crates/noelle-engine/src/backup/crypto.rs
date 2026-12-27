//! Pure-Rust SHA-1 and RC4 for decoding `WITH ENCRYPTION` module definitions
//! stored in SQL Server `sys.sysobjvalues` (`valclass = 1`).
//!
//! SQL Server obfuscates `WITH ENCRYPTION` module text with RC4 keyed by
//! `SHA1(dbi_familyGUID || objid_le32 || subobjid_le16)`.

/// Computes the 20-byte SHA-1 digest of `data` (FIPS 180-4).
pub(crate) fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [
        0x6745_2301,
        0xEFCD_AB89,
        0x98BA_DCFE,
        0x1032_5476,
        0xC3D2_E1F0,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = Vec::with_capacity(data.len() + 72);
    msg.extend_from_slice(data);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0_u32; 80];
        for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*word);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999_u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1_u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC_u32),
                _ => (b ^ c ^ d, 0xCA62_C1D6_u32),
            };
            let tmp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = tmp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }

    let mut out = [0_u8; 20];
    for (i, v) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&v.to_be_bytes());
    }
    out
}

/// Applies the RC4 keystream derived from `key` to `data` (encrypt/decrypt).
pub(crate) fn rc4_xor(key: &[u8], data: &[u8]) -> Vec<u8> {
    if key.is_empty() {
        return data.to_vec();
    }
    let mut s = [0_u8; 256];
    for (i, slot) in s.iter_mut().enumerate() {
        *slot = i as u8;
    }
    let mut j = 0_u8;
    for i in 0..256 {
        j = j.wrapping_add(s[i]).wrapping_add(key[i % key.len()]);
        s.swap(i, usize::from(j));
    }
    let mut i = 0_u8;
    j = 0;
    data.iter()
        .map(|&b| {
            i = i.wrapping_add(1);
            j = j.wrapping_add(s[usize::from(i)]);
            s.swap(usize::from(i), usize::from(j));
            let k = s[usize::from(s[usize::from(i)].wrapping_add(s[usize::from(j)]))];
            b ^ k
        })
        .collect()
}

/// Decodes a `WITH ENCRYPTION` module body from `sys.sysobjvalues`.
pub(crate) fn decrypt_module(
    family_guid: &[u8; 16],
    objid: i32,
    subobjid: u16,
    ciphertext: &[u8],
) -> Vec<u8> {
    let mut key_material = [0_u8; 22];
    key_material[..16].copy_from_slice(family_guid);
    key_material[16..20].copy_from_slice(&objid.to_le_bytes());
    key_material[20..22].copy_from_slice(&subobjid.to_le_bytes());
    let key = sha1(&key_material);
    rc4_xor(&key, ciphertext)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha1_matches_rfc3174_vectors() {
        assert_eq!(
            sha1(b"abc"),
            [
                0xa9, 0x99, 0x3e, 0x36, 0x47, 0x06, 0x81, 0x6a, 0xba, 0x3e, 0x25, 0x71, 0x78, 0x50,
                0xc2, 0x6c, 0x9c, 0xd0, 0xd8, 0x9d,
            ]
        );
        assert_eq!(
            sha1(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            [
                0x84, 0x98, 0x3e, 0x44, 0x1c, 0x3b, 0xd2, 0x6e, 0xba, 0xae, 0x4a, 0xa1, 0xf9, 0x51,
                0x29, 0xe5, 0xe5, 0x46, 0x70, 0xf1,
            ]
        );
    }

    #[test]
    fn rc4_matches_rfc6229_and_round_trips() {
        let key = b"Key";
        let plain = b"Plaintext";
        let cipher = rc4_xor(key, plain);
        assert_eq!(
            cipher,
            [0xbb, 0xf3, 0x16, 0xe8, 0xd9, 0x40, 0xaf, 0x0a, 0xd3]
        );
        assert_eq!(rc4_xor(key, &cipher), plain);
    }

    #[test]
    fn decrypt_module_is_symmetric() {
        let guid = [1_u8; 16];
        let sql = "CREATE PROCEDURE dbo.p WITH ENCRYPTION AS SELECT 1";
        let utf16: Vec<u8> = sql.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let encrypted = decrypt_module(&guid, 42, 1, &utf16);
        assert_ne!(encrypted, utf16);
        assert_eq!(decrypt_module(&guid, 42, 1, &encrypted), utf16);
    }
}
