//! Trae CN Agent v3 请求体 AES-256-GCM 封装（NIST SP 800-38D）。
//!
//! 协议格式：
//! - 密钥：`BASE_KEY` 前 8 字节与 8 字节随机 `salt`（十六进制写入 `X-Request-Pin`）异或；
//! - 随机数：12 字节随机 `nonce`；
//! - AAD：`X-Requested-At`（Unix 秒级时间戳的 ASCII 字节）；
//! - 发送体：`base64(nonce || ciphertext || tag)` 的原始 ASCII 字节。
//!
//! 随机字节与时钟完全来自宿主 SDK，不使用 `getrandom` 或 OS 随机源。

use aes::{
    cipher::{generic_array::GenericArray, BlockEncrypt, KeyInit},
    Aes256,
};
use agent2api_wasm_sdk::{Error, Result};
use base64::{engine::general_purpose::STANDARD, Engine};

use super::util;

/// Trae CN 官方客户端内置基础密钥（前 8 字节按请求与 X-Request-Pin 异或）。
const BASE_KEY: [u8; 32] = [
    0x61, 0x95, 0xf2, 0x4c, 0xa4, 0xd4, 0x30, 0xf8, 0xa4, 0x83, 0x3d, 0xe7, 0xdb, 0x8d, 0xac, 0x37,
    0xd1, 0x48, 0xa0, 0x84, 0xe7, 0x46, 0x4a, 0x35, 0x1f, 0xfa, 0x68, 0x58, 0x5c, 0x16, 0xb9, 0x55,
];

/// GHASH 约化多项式常数 R = 0xe1 || 0^120（NIST SP 800-38D Algorithm 1）。
const GHASH_R: u128 = 0xe100_0000_0000_0000_0000_0000_0000_0000;

pub struct SealedBody {
    pub body: String,
    pub pin: String,
    pub at: String,
    pub at_ms: String,
}

fn derive_key(salt: &[u8; 8]) -> [u8; 32] {
    let mut key = BASE_KEY;
    for i in 0..8 {
        key[i] ^= salt[i];
    }
    key
}

fn aes_encrypt_block(cipher: &Aes256, block: [u8; 16]) -> [u8; 16] {
    let mut arr = GenericArray::from(block);
    cipher.encrypt_block(&mut arr);
    arr.into()
}

/// GF(2^128) 乘法（MSB-first 表示，对应 NIST SP 800-38D Algorithm 1）。
fn gf128_mul(x: u128, y: u128) -> u128 {
    let mut z: u128 = 0;
    let mut v: u128 = y;
    for i in 0..128 {
        if (x >> (127 - i)) & 1 != 0 {
            z ^= v;
        }
        let lsb = v & 1;
        v >>= 1;
        if lsb != 0 {
            v ^= GHASH_R;
        }
    }
    z
}

fn ghash_update(state: &mut u128, h: u128, data: &[u8]) {
    for chunk in data.chunks(16) {
        let mut block = [0u8; 16];
        block[..chunk.len()].copy_from_slice(chunk);
        *state = gf128_mul(*state ^ u128::from_be_bytes(block), h);
    }
}

fn ghash_compute(h: u128, aad: &[u8], ciphertext: &[u8]) -> [u8; 16] {
    let mut y: u128 = 0;
    ghash_update(&mut y, h, aad);
    ghash_update(&mut y, h, ciphertext);
    let aad_bits = (aad.len() as u64).wrapping_mul(8);
    let ct_bits = (ciphertext.len() as u64).wrapping_mul(8);
    let len_block = ((aad_bits as u128) << 64) | (ct_bits as u128);
    y = gf128_mul(y ^ len_block, h);
    y.to_be_bytes()
}

fn gctr_xor(cipher: &Aes256, nonce: &[u8; 12], input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut counter: u32 = 2; // J0 使用 counter=1；GCTR 从 inc32(J0)=2 开始
    for chunk in input.chunks(16) {
        let mut cb = [0u8; 16];
        cb[..12].copy_from_slice(nonce);
        cb[12..16].copy_from_slice(&counter.to_be_bytes());
        let keystream = aes_encrypt_block(cipher, cb);
        for (i, &b) in chunk.iter().enumerate() {
            out.push(b ^ keystream[i]);
        }
        counter = counter.wrapping_add(1);
    }
    out
}

/// 标准 AES-256-GCM 加密（96-bit IV，128-bit Tag）。
pub fn aes_256_gcm_encrypt(
    key: &[u8; 32],
    nonce: &[u8; 12],
    aad: &[u8],
    plaintext: &[u8],
) -> (Vec<u8>, [u8; 16]) {
    let cipher = Aes256::new(GenericArray::from_slice(key));
    let h = u128::from_be_bytes(aes_encrypt_block(&cipher, [0u8; 16]));

    let mut j0 = [0u8; 16];
    j0[..12].copy_from_slice(nonce);
    j0[15] = 1;
    let s0 = aes_encrypt_block(&cipher, j0);

    let ciphertext = gctr_xor(&cipher, nonce, plaintext);
    let ghash = ghash_compute(h, aad, &ciphertext);

    let mut tag = [0u8; 16];
    for i in 0..16 {
        tag[i] = ghash[i] ^ s0[i];
    }
    (ciphertext, tag)
}

/// 标准 AES-256-GCM 解密并恒定时间校验 128-bit Tag。
#[cfg_attr(not(test), allow(dead_code))]
pub fn aes_256_gcm_decrypt(
    key: &[u8; 32],
    nonce: &[u8; 12],
    aad: &[u8],
    ciphertext: &[u8],
    expected_tag: &[u8; 16],
) -> Result<Vec<u8>> {
    let cipher = Aes256::new(GenericArray::from_slice(key));
    let h = u128::from_be_bytes(aes_encrypt_block(&cipher, [0u8; 16]));

    let mut j0 = [0u8; 16];
    j0[..12].copy_from_slice(nonce);
    j0[15] = 1;
    let s0 = aes_encrypt_block(&cipher, j0);

    let ghash = ghash_compute(h, aad, ciphertext);
    let mut diff: u8 = 0;
    for i in 0..16 {
        diff |= (ghash[i] ^ s0[i]) ^ expected_tag[i];
    }
    if diff != 0 {
        return Err(Error::http(500, "Trae Agent v3 密文认证标签校验失败"));
    }
    Ok(gctr_xor(&cipher, nonce, ciphertext))
}

/// 使用显式参数封包（确定性，便于单元测试与互验）。
pub fn seal_with(
    plaintext: &[u8],
    salt: [u8; 8],
    nonce: [u8; 12],
    at_sec: i64,
    at_ms: i64,
) -> SealedBody {
    let key = derive_key(&salt);
    let at = at_sec.to_string();
    let (ciphertext, tag) = aes_256_gcm_encrypt(&key, &nonce, at.as_bytes(), plaintext);
    let mut wire = Vec::with_capacity(12 + ciphertext.len() + 16);
    wire.extend_from_slice(&nonce);
    wire.extend_from_slice(&ciphertext);
    wire.extend_from_slice(&tag);
    SealedBody {
        body: STANDARD.encode(&wire),
        pin: util::hex(&salt),
        at,
        at_ms: at_ms.to_string(),
    }
}

/// 从宿主 SDK 取随机 salt/nonce 与当前时间并封包。
pub fn seal(plaintext: &[u8]) -> Result<SealedBody> {
    let salt_vec = util::random(8)?;
    let nonce_vec = util::random(12)?;
    let now_ms = util::now()?;
    let mut salt = [0u8; 8];
    salt.copy_from_slice(&salt_vec);
    let mut nonce = [0u8; 12];
    nonce.copy_from_slice(&nonce_vec);
    Ok(seal_with(plaintext, salt, nonce, now_ms / 1000, now_ms))
}

#[cfg_attr(not(test), allow(dead_code))]
pub fn unseal(body_b64: &str, pin_hex: &str, at: &str) -> Result<Vec<u8>> {
    let salt_vec = decode_hex(pin_hex)?;
    if salt_vec.len() != 8 {
        return Err(Error::http(400, "Trae Agent v3 pin 长度无效"));
    }
    let mut salt = [0u8; 8];
    salt.copy_from_slice(&salt_vec);
    let raw = STANDARD
        .decode(body_b64.trim())
        .map_err(|_| Error::http(400, "Trae Agent v3 密文 Base64 无效"))?;
    if raw.len() < 28 {
        return Err(Error::http(400, "Trae Agent v3 密文长度不足"));
    }
    let mut nonce = [0u8; 12];
    nonce.copy_from_slice(&raw[..12]);
    let mut tag = [0u8; 16];
    tag.copy_from_slice(&raw[raw.len() - 16..]);
    let ciphertext = &raw[12..raw.len() - 16];
    let key = derive_key(&salt);
    aes_256_gcm_decrypt(&key, &nonce, at.as_bytes(), ciphertext, &tag)
}

#[cfg_attr(not(test), allow(dead_code))]
fn decode_hex(s: &str) -> Result<Vec<u8>> {
    let bytes = s.as_bytes();
    if bytes.len() % 2 != 0 {
        return Err(Error::http(400, "十六进制长度无效"));
    }
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        let hi = hex_nibble(pair[0])?;
        let lo = hex_nibble(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

#[cfg_attr(not(test), allow(dead_code))]
fn hex_nibble(b: u8) -> Result<u8> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(Error::http(400, "十六进制字符无效")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex_to_bytes(s: &str) -> Vec<u8> {
        decode_hex(s).expect("valid hex")
    }

    #[test]
    fn nist_sp_800_38d_aes_256_gcm_vectors() {
        let vectors = [
            // Test Case 13: empty plaintext, empty AAD
            (
                "0000000000000000000000000000000000000000000000000000000000000000",
                "000000000000000000000000",
                "",
                "",
                "",
                "530f8afbc74536b9a963b4f1c4cb738b",
            ),
            // Test Case 14: 16-byte plaintext, empty AAD
            (
                "0000000000000000000000000000000000000000000000000000000000000000",
                "000000000000000000000000",
                "00000000000000000000000000000000",
                "",
                "cea7403d4d606b6e074ec5d3baf39d18",
                "d0d1c8a799996bf0265b98b5d48ab919",
            ),
            // Test Case 15: 64-byte plaintext, empty AAD
            (
                "feffe9928665731c6d6a8f9467308308feffe9928665731c6d6a8f9467308308",
                "cafebabefacedbaddecaf888",
                "d9313225f88406e5a55909c5aff5269a86a7a9531534f7da2e4c303d8a318a721c3c0c95956809532fcf0e2449a6b525b16aedf5aa0de657ba637b391aafd255",
                "",
                "522dc1f099567d07f47f37a32a84427d643a8cdcbfe5c0c97598a2bd2555d1aa8cb08e48590dbb3da7b08b1056828838c5f61e6393ba7a0abcc9f662898015ad",
                "b094dac5d93471bdec1a502270e3cc6c",
            ),
            // Test Case 16: 60-byte plaintext + 20-byte AAD
            (
                "feffe9928665731c6d6a8f9467308308feffe9928665731c6d6a8f9467308308",
                "cafebabefacedbaddecaf888",
                "d9313225f88406e5a55909c5aff5269a86a7a9531534f7da2e4c303d8a318a721c3c0c95956809532fcf0e2449a6b525b16aedf5aa0de657ba637b39",
                "feedfacedeadbeeffeedfacedeadbeefabaddad2",
                "522dc1f099567d07f47f37a32a84427d643a8cdcbfe5c0c97598a2bd2555d1aa8cb08e48590dbb3da7b08b1056828838c5f61e6393ba7a0abcc9f662",
                "76fc6ece0f4e1768cddf8853bb2d551b",
            ),
        ];

        for (key_h, iv_h, pt_h, aad_h, expected_ct_h, expected_tag_h) in vectors {
            let key: [u8; 32] = hex_to_bytes(key_h).try_into().unwrap();
            let iv: [u8; 12] = hex_to_bytes(iv_h).try_into().unwrap();
            let pt = hex_to_bytes(pt_h);
            let aad = hex_to_bytes(aad_h);
            let (ct, tag) = aes_256_gcm_encrypt(&key, &iv, &aad, &pt);
            assert_eq!(util::hex(&ct), expected_ct_h);
            assert_eq!(util::hex(&tag), expected_tag_h);
            let decrypted = aes_256_gcm_decrypt(&key, &iv, &aad, &ct, &tag).expect("decrypt ok");
            assert_eq!(decrypted, pt);
        }
    }

    #[test]
    fn matches_magpie_agentv3_seal_byte_for_byte() {
        let salt = [0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08];
        let nonce = [
            0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x1b, 0x1c,
        ];
        let at = 1_766_724_000_i64;
        let plain = r#"{"model_name":"deepseek-v3.2","query":"你好世界","conversation_id":"conv-1"}"#;
        let sealed = seal_with(plain.as_bytes(), salt, nonce, at, at * 1000);
        assert_eq!(sealed.pin, "0102030405060708");
        assert_eq!(sealed.at, "1766724000");
        assert_eq!(sealed.at_ms, "1766724000000");
        assert_eq!(
            sealed.body,
            "ERITFBUWFxgZGhscgo1Yvo+8qO5HfvEsWw9ED7xvkR6u11slw0YIw6c0ObuNQLS9Dhe+UFgdSybx8rbLlDdzTwt41H6XnpYYk6s+Xn1g4ANpAs2aD8zTw6weDEh8k5eldikviADAR3xDTqLF"
        );

        let opened = unseal(&sealed.body, &sealed.pin, &sealed.at).expect("unseal ok");
        assert_eq!(String::from_utf8(opened).unwrap(), plain);

        // 空明文向量与 Node crypto 完全一致
        let empty = seal_with(
            b"",
            [0xa1, 0xb2, 0xc3, 0xd4, 0xe5, 0xf6, 0x07, 0x18],
            [0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb],
            1_700_000_000,
            1_700_000_000_000,
        );
        assert_eq!(empty.body, "ABEiM0RVZneImaq7218KwGQUkwIKZpiOEAFHvg==");
        assert_eq!(unseal(&empty.body, &empty.pin, &empty.at).unwrap(), b"");

        // 篡改 AAD 或 pin 或 tag 必须报错
        assert!(unseal(&sealed.body, &sealed.pin, "1766724001").is_err());
        assert!(unseal(&sealed.body, "ff02030405060708", &sealed.at).is_err());
        let mut raw = STANDARD.decode(&sealed.body).unwrap();
        let last = raw.len() - 1;
        raw[last] ^= 0x01;
        assert!(unseal(&STANDARD.encode(&raw), &sealed.pin, &sealed.at).is_err());
    }
}
