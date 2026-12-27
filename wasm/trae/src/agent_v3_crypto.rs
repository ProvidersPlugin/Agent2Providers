//! Trae CN Agent v3 请求体 AES-256-GCM 封装（NIST SP 800-38D）。
//!
//! 协议格式：
//! - 密钥：`BASE_KEY` 前 8 字节与 8 字节随机 `salt`（十六进制写入 `X-Request-Pin`）异或；
//! - 随机数：12 字节随机 `nonce`；
//! - AAD：`X-Requested-At`（Unix 秒级时间戳的 ASCII 字节）；
//! - 发送体：`base64(nonce || ciphertext || tag)` 的原始 ASCII 字节。
//!
//! 纯 Rust 零 `unsafe` 实现：
//! - AES-256 正向加密采用 FIPS-197 T-table（编译期生成 4 KiB `.rodata`）；
//! - GHASH 采用 8-bit Shoup 表（编译期 512 B 约化表 + 每消息 4 KiB 栈上乘法表）；
//! - 封包阶段单遍融合 GCTR 与 GHASH，只分配一次 `wire` 缓冲。
//!
//! 随机字节与时钟完全来自宿主 SDK，不使用 `getrandom` 或 OS 随机源。

use agent2api_wasm_sdk::{Error, Result};
use base64::{engine::general_purpose::STANDARD, Engine};

use super::util;

/// Trae CN 官方客户端内置基础密钥（前 8 字节按请求与 X-Request-Pin 异或）。
const BASE_KEY: [u8; 32] = [
    0x61, 0x95, 0xf2, 0x4c, 0xa4, 0xd4, 0x30, 0xf8, 0xa4, 0x83, 0x3d, 0xe7, 0xdb, 0x8d, 0xac, 0x37,
    0xd1, 0x48, 0xa0, 0x84, 0xe7, 0x46, 0x4a, 0x35, 0x1f, 0xfa, 0x68, 0x58, 0x5c, 0x16, 0xb9, 0x55,
];

/// 标准 FIPS-197 正向 S-box。
const SBOX: [u8; 256] = [
    0x63, 0x7c, 0x77, 0x7b, 0xf2, 0x6b, 0x6f, 0xc5, 0x30, 0x01, 0x67, 0x2b, 0xfe, 0xd7, 0xab, 0x76,
    0xca, 0x82, 0xc9, 0x7d, 0xfa, 0x59, 0x47, 0xf0, 0xad, 0xd4, 0xa2, 0xaf, 0x9c, 0xa4, 0x72, 0xc0,
    0xb7, 0xfd, 0x93, 0x26, 0x36, 0x3f, 0xf7, 0xcc, 0x34, 0xa5, 0xe5, 0xf1, 0x71, 0xd8, 0x31, 0x15,
    0x04, 0xc7, 0x23, 0xc3, 0x18, 0x96, 0x05, 0x9a, 0x07, 0x12, 0x80, 0xe2, 0xeb, 0x27, 0xb2, 0x75,
    0x09, 0x83, 0x2c, 0x1a, 0x1b, 0x6e, 0x5a, 0xa0, 0x52, 0x3b, 0xd6, 0xb3, 0x29, 0xe3, 0x2f, 0x84,
    0x53, 0xd1, 0x00, 0xed, 0x20, 0xfc, 0xb1, 0x5b, 0x6a, 0xcb, 0xbe, 0x39, 0x4a, 0x4c, 0x58, 0xcf,
    0xd0, 0xef, 0xaa, 0xfb, 0x43, 0x4d, 0x33, 0x85, 0x45, 0xf9, 0x02, 0x7f, 0x50, 0x3c, 0x9f, 0xa8,
    0x51, 0xa3, 0x40, 0x8f, 0x92, 0x9d, 0x38, 0xf5, 0xbc, 0xb6, 0xda, 0x21, 0x10, 0xff, 0xf3, 0xd2,
    0xcd, 0x0c, 0x13, 0xec, 0x5f, 0x97, 0x44, 0x17, 0xc4, 0xa7, 0x7e, 0x3d, 0x64, 0x5d, 0x19, 0x73,
    0x60, 0x81, 0x4f, 0xdc, 0x22, 0x2a, 0x90, 0x88, 0x46, 0xee, 0xb8, 0x14, 0xde, 0x5e, 0x0b, 0xdb,
    0xe0, 0x32, 0x3a, 0x0a, 0x49, 0x06, 0x24, 0x5c, 0xc2, 0xd3, 0xac, 0x62, 0x91, 0x95, 0xe4, 0x79,
    0xe7, 0xc8, 0x37, 0x6d, 0x8d, 0xd5, 0x4e, 0xa9, 0x6c, 0x56, 0xf4, 0xea, 0x65, 0x7a, 0xae, 0x08,
    0xba, 0x78, 0x25, 0x2e, 0x1c, 0xa6, 0xb4, 0xc6, 0xe8, 0xdd, 0x74, 0x1f, 0x4b, 0xbd, 0x8b, 0x8a,
    0x70, 0x3e, 0xb5, 0x66, 0x48, 0x03, 0xf6, 0x0e, 0x61, 0x35, 0x57, 0xb9, 0x86, 0xc1, 0x1d, 0x9e,
    0xe1, 0xf8, 0x98, 0x11, 0x69, 0xd9, 0x8e, 0x94, 0x9b, 0x1e, 0x87, 0xe9, 0xce, 0x55, 0x28, 0xdf,
    0x8c, 0xa1, 0x89, 0x0d, 0xbf, 0xe6, 0x42, 0x68, 0x41, 0x99, 0x2d, 0x0f, 0xb0, 0x54, 0xbb, 0x16,
];

/// AES-256 密钥扩展轮常数（Nk=8，7 次触发）。
const RCON: [u32; 7] = [
    0x0100_0000,
    0x0200_0000,
    0x0400_0000,
    0x0800_0000,
    0x1000_0000,
    0x2000_0000,
    0x4000_0000,
];

const fn xtime(b: u8) -> u8 {
    let shifted = (b as u16) << 1;
    if b & 0x80 != 0 {
        (shifted ^ 0x11b) as u8
    } else {
        shifted as u8
    }
}

const fn make_te(shift_bytes: u32) -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let s = SBOX[i];
        let s2 = xtime(s);
        let s3 = s2 ^ s;
        let base = u32::from_be_bytes([s2, s, s, s3]);
        table[i] = base.rotate_right(shift_bytes * 8);
        i += 1;
    }
    table
}

const TE0: [u32; 256] = make_te(0);
const TE1: [u32; 256] = make_te(1);
const TE2: [u32; 256] = make_te(2);
const TE3: [u32; 256] = make_te(3);

/// GF(2^128) MSB-first 约化常数高 64 位（R = 0xe1 || 0^120）。
const GHASH_R_HI: u64 = 0xe100_0000_0000_0000;

#[inline(always)]
const fn mul_x(hi: u64, lo: u64) -> (u64, u64) {
    let lsb = lo & 1;
    let next_lo = (lo >> 1) | (hi << 63);
    let mut next_hi = hi >> 1;
    if lsb != 0 {
        next_hi ^= GHASH_R_HI;
    }
    (next_hi, next_lo)
}

const fn make_reduce8() -> [u16; 256] {
    let mut table = [0u16; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut hi = 0u64;
        let mut lo = i as u64;
        let mut step = 0usize;
        while step < 8 {
            let (nh, nl) = mul_x(hi, lo);
            hi = nh;
            lo = nl;
            step += 1;
        }
        table[i] = (hi >> 48) as u16;
        i += 1;
    }
    table
}

/// 8-bit GHASH 约化表（512 B `.rodata`）。
const REDUCE8: [u16; 256] = make_reduce8();

#[inline(always)]
fn sub_word(w: u32) -> u32 {
    ((SBOX[((w >> 24) & 0xff) as usize] as u32) << 24)
        | ((SBOX[((w >> 16) & 0xff) as usize] as u32) << 16)
        | ((SBOX[((w >> 8) & 0xff) as usize] as u32) << 8)
        | (SBOX[(w & 0xff) as usize] as u32)
}

#[inline(always)]
fn sub_shift_word(a: u32, b: u32, c: u32, d: u32) -> u32 {
    ((SBOX[((a >> 24) & 0xff) as usize] as u32) << 24)
        | ((SBOX[((b >> 16) & 0xff) as usize] as u32) << 16)
        | ((SBOX[((c >> 8) & 0xff) as usize] as u32) << 8)
        | (SBOX[(d & 0xff) as usize] as u32)
}

struct Aes256Enc {
    rk: [u32; 60],
}

impl Aes256Enc {
    fn new(key: &[u8; 32]) -> Self {
        let mut rk = [0u32; 60];
        for (slot, chunk) in rk[..8].iter_mut().zip(key.chunks_exact(4)) {
            *slot = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        }
        let mut i = 8usize;
        for &rc in &RCON {
            rk[i] = rk[i - 8] ^ sub_word(rk[i - 1].rotate_left(8)) ^ rc;
            rk[i + 1] = rk[i - 7] ^ rk[i];
            rk[i + 2] = rk[i - 6] ^ rk[i + 1];
            rk[i + 3] = rk[i - 5] ^ rk[i + 2];
            if i + 4 == 60 {
                break;
            }
            rk[i + 4] = rk[i - 4] ^ sub_word(rk[i + 3]);
            rk[i + 5] = rk[i - 3] ^ rk[i + 4];
            rk[i + 6] = rk[i - 2] ^ rk[i + 5];
            rk[i + 7] = rk[i - 1] ^ rk[i + 6];
            i += 8;
        }
        Self { rk }
    }

    fn encrypt_block(&self, block: [u8; 16]) -> [u8; 16] {
        let mut s0 = u32::from_be_bytes([block[0], block[1], block[2], block[3]]) ^ self.rk[0];
        let mut s1 = u32::from_be_bytes([block[4], block[5], block[6], block[7]]) ^ self.rk[1];
        let mut s2 = u32::from_be_bytes([block[8], block[9], block[10], block[11]]) ^ self.rk[2];
        let mut s3 = u32::from_be_bytes([block[12], block[13], block[14], block[15]]) ^ self.rk[3];

        // Rounds 1..=12：6 次双轮乒乓循环，兼顾速度与 opt-level="s" 体积。
        for r in self.rk[4..52].chunks_exact(8) {
            let t0 = TE0[((s0 >> 24) & 0xff) as usize]
                ^ TE1[((s1 >> 16) & 0xff) as usize]
                ^ TE2[((s2 >> 8) & 0xff) as usize]
                ^ TE3[(s3 & 0xff) as usize]
                ^ r[0];
            let t1 = TE0[((s1 >> 24) & 0xff) as usize]
                ^ TE1[((s2 >> 16) & 0xff) as usize]
                ^ TE2[((s3 >> 8) & 0xff) as usize]
                ^ TE3[(s0 & 0xff) as usize]
                ^ r[1];
            let t2 = TE0[((s2 >> 24) & 0xff) as usize]
                ^ TE1[((s3 >> 16) & 0xff) as usize]
                ^ TE2[((s0 >> 8) & 0xff) as usize]
                ^ TE3[(s1 & 0xff) as usize]
                ^ r[2];
            let t3 = TE0[((s3 >> 24) & 0xff) as usize]
                ^ TE1[((s0 >> 16) & 0xff) as usize]
                ^ TE2[((s1 >> 8) & 0xff) as usize]
                ^ TE3[(s2 & 0xff) as usize]
                ^ r[3];

            s0 = TE0[((t0 >> 24) & 0xff) as usize]
                ^ TE1[((t1 >> 16) & 0xff) as usize]
                ^ TE2[((t2 >> 8) & 0xff) as usize]
                ^ TE3[(t3 & 0xff) as usize]
                ^ r[4];
            s1 = TE0[((t1 >> 24) & 0xff) as usize]
                ^ TE1[((t2 >> 16) & 0xff) as usize]
                ^ TE2[((t3 >> 8) & 0xff) as usize]
                ^ TE3[(t0 & 0xff) as usize]
                ^ r[5];
            s2 = TE0[((t2 >> 24) & 0xff) as usize]
                ^ TE1[((t3 >> 16) & 0xff) as usize]
                ^ TE2[((t0 >> 8) & 0xff) as usize]
                ^ TE3[(t1 & 0xff) as usize]
                ^ r[6];
            s3 = TE0[((t3 >> 24) & 0xff) as usize]
                ^ TE1[((t0 >> 16) & 0xff) as usize]
                ^ TE2[((t1 >> 8) & 0xff) as usize]
                ^ TE3[(t2 & 0xff) as usize]
                ^ r[7];
        }

        // Round 13：最后一次带 MixColumns 的 T-table 轮。
        let t0 = TE0[((s0 >> 24) & 0xff) as usize]
            ^ TE1[((s1 >> 16) & 0xff) as usize]
            ^ TE2[((s2 >> 8) & 0xff) as usize]
            ^ TE3[(s3 & 0xff) as usize]
            ^ self.rk[52];
        let t1 = TE0[((s1 >> 24) & 0xff) as usize]
            ^ TE1[((s2 >> 16) & 0xff) as usize]
            ^ TE2[((s3 >> 8) & 0xff) as usize]
            ^ TE3[(s0 & 0xff) as usize]
            ^ self.rk[53];
        let t2 = TE0[((s2 >> 24) & 0xff) as usize]
            ^ TE1[((s3 >> 16) & 0xff) as usize]
            ^ TE2[((s0 >> 8) & 0xff) as usize]
            ^ TE3[(s1 & 0xff) as usize]
            ^ self.rk[54];
        let t3 = TE0[((s3 >> 24) & 0xff) as usize]
            ^ TE1[((s0 >> 16) & 0xff) as usize]
            ^ TE2[((s1 >> 8) & 0xff) as usize]
            ^ TE3[(s2 & 0xff) as usize]
            ^ self.rk[55];

        // Round 14：SubBytes + ShiftRows + AddRoundKey（无 MixColumns）。
        let o0 = (sub_shift_word(t0, t1, t2, t3) ^ self.rk[56]).to_be_bytes();
        let o1 = (sub_shift_word(t1, t2, t3, t0) ^ self.rk[57]).to_be_bytes();
        let o2 = (sub_shift_word(t2, t3, t0, t1) ^ self.rk[58]).to_be_bytes();
        let o3 = (sub_shift_word(t3, t0, t1, t2) ^ self.rk[59]).to_be_bytes();
        [
            o0[0], o0[1], o0[2], o0[3], o1[0], o1[1], o1[2], o1[3], o2[0], o2[1], o2[2], o2[3],
            o3[0], o3[1], o3[2], o3[3],
        ]
    }
}

/// 8-bit Shoup 查表 GHASH 状态（4 KiB 栈上表，每条消息构建一次）。
struct Ghash {
    table: [(u64, u64); 256],
    hi: u64,
    lo: u64,
}

impl Ghash {
    fn new(h: [u8; 16]) -> Self {
        let h_hi = u64::from_be_bytes([h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]]);
        let h_lo = u64::from_be_bytes([h[8], h[9], h[10], h[11], h[12], h[13], h[14], h[15]]);
        let mut table = [(0u64, 0u64); 256];
        let mut cur = (h_hi, h_lo);
        let mut bit = 0x80usize;
        while bit != 0 {
            table[bit] = cur;
            cur = mul_x(cur.0, cur.1);
            bit >>= 1;
        }
        let mut base_idx = 2usize;
        while base_idx < 256 {
            let base = table[base_idx];
            for j in 1..base_idx {
                let other = table[j];
                table[base_idx | j] = (base.0 ^ other.0, base.1 ^ other.1);
            }
            base_idx <<= 1;
        }
        Self {
            table,
            hi: 0,
            lo: 0,
        }
    }

    /// 按 byte 15 → byte 0 执行 16 步 Horner 迭代乘法并更新状态。
    #[inline]
    fn update_block(&mut self, block: &[u8; 16]) {
        let mut x_hi = self.hi
            ^ u64::from_be_bytes([
                block[0], block[1], block[2], block[3], block[4], block[5], block[6], block[7],
            ]);
        let mut x_lo = self.lo
            ^ u64::from_be_bytes([
                block[8], block[9], block[10], block[11], block[12], block[13], block[14],
                block[15],
            ]);
        let (mut z_hi, mut z_lo) = self.table[(x_lo & 0xff) as usize];
        x_lo >>= 8;
        for _ in 0..7 {
            let r = (z_lo & 0xff) as usize;
            z_lo = (z_lo >> 8) | (z_hi << 56);
            z_hi = (z_hi >> 8) ^ ((REDUCE8[r] as u64) << 48);
            let t = self.table[(x_lo & 0xff) as usize];
            z_hi ^= t.0;
            z_lo ^= t.1;
            x_lo >>= 8;
        }
        for _ in 0..8 {
            let r = (z_lo & 0xff) as usize;
            z_lo = (z_lo >> 8) | (z_hi << 56);
            z_hi = (z_hi >> 8) ^ ((REDUCE8[r] as u64) << 48);
            let t = self.table[(x_hi & 0xff) as usize];
            z_hi ^= t.0;
            z_lo ^= t.1;
            x_hi >>= 8;
        }
        self.hi = z_hi;
        self.lo = z_lo;
    }

    fn update_padded(&mut self, data: &[u8]) {
        let mut chunks = data.chunks_exact(16);
        for chunk in &mut chunks {
            let mut block = [0u8; 16];
            block.copy_from_slice(chunk);
            self.update_block(&block);
        }
        let rem = chunks.remainder();
        if !rem.is_empty() {
            let mut block = [0u8; 16];
            block[..rem.len()].copy_from_slice(rem);
            self.update_block(&block);
        }
    }

    fn finalize_bytes(mut self, aad_len: usize, ct_len: usize) -> [u8; 16] {
        let aad_bits = (aad_len as u64).wrapping_mul(8);
        let ct_bits = (ct_len as u64).wrapping_mul(8);
        let mut len_block = [0u8; 16];
        len_block[..8].copy_from_slice(&aad_bits.to_be_bytes());
        len_block[8..16].copy_from_slice(&ct_bits.to_be_bytes());
        self.update_block(&len_block);
        let hi_b = self.hi.to_be_bytes();
        let lo_b = self.lo.to_be_bytes();
        [
            hi_b[0], hi_b[1], hi_b[2], hi_b[3], hi_b[4], hi_b[5], hi_b[6], hi_b[7], lo_b[0],
            lo_b[1], lo_b[2], lo_b[3], lo_b[4], lo_b[5], lo_b[6], lo_b[7],
        ]
    }
}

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

fn gctr_xor(cipher: &Aes256Enc, nonce: &[u8; 12], input: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; input.len()];
    let mut counter: u32 = 2; // J0 使用 counter=1；GCTR 从 inc32(J0)=2 开始
    let mut cb = [0u8; 16];
    cb[..12].copy_from_slice(nonce);
    let mut in_chunks = input.chunks_exact(16);
    let mut out_chunks = out.chunks_exact_mut(16);
    for (src, dst) in (&mut in_chunks).zip(&mut out_chunks) {
        cb[12..16].copy_from_slice(&counter.to_be_bytes());
        let ks = cipher.encrypt_block(cb);
        for ((&s, d), &k) in src.iter().zip(dst.iter_mut()).zip(ks.iter()) {
            *d = s ^ k;
        }
        counter = counter.wrapping_add(1);
    }
    let rem = in_chunks.remainder();
    if !rem.is_empty() {
        cb[12..16].copy_from_slice(&counter.to_be_bytes());
        let ks = cipher.encrypt_block(cb);
        let dst_rem = out_chunks.into_remainder();
        for ((&s, d), &k) in rem.iter().zip(dst_rem.iter_mut()).zip(ks.iter()) {
            *d = s ^ k;
        }
    }
    out
}

/// 单遍 GCTR + GHASH 融合加密，直接写入调用方预分配的 `out_ct`。
fn gcm_encrypt_into(
    key: &[u8; 32],
    nonce: &[u8; 12],
    aad: &[u8],
    plaintext: &[u8],
    out_ct: &mut [u8],
) -> [u8; 16] {
    debug_assert_eq!(out_ct.len(), plaintext.len());
    let cipher = Aes256Enc::new(key);
    let mut ghash = Ghash::new(cipher.encrypt_block([0u8; 16]));
    ghash.update_padded(aad);

    let mut j0 = [0u8; 16];
    j0[..12].copy_from_slice(nonce);
    j0[15] = 1;
    let s0 = cipher.encrypt_block(j0);

    let mut counter: u32 = 2; // J0 使用 counter=1；GCTR 从 inc32(J0)=2 开始
    let mut cb = j0;
    let mut pt_chunks = plaintext.chunks_exact(16);
    let mut ct_chunks = out_ct.chunks_exact_mut(16);
    for (pt_chunk, ct_chunk) in (&mut pt_chunks).zip(&mut ct_chunks) {
        cb[12..16].copy_from_slice(&counter.to_be_bytes());
        let ks = cipher.encrypt_block(cb);
        let mut block = [0u8; 16];
        for ((&p, &k), b) in pt_chunk.iter().zip(ks.iter()).zip(block.iter_mut()) {
            *b = p ^ k;
        }
        ct_chunk.copy_from_slice(&block);
        ghash.update_block(&block);
        counter = counter.wrapping_add(1);
    }
    let pt_rem = pt_chunks.remainder();
    if !pt_rem.is_empty() {
        cb[12..16].copy_from_slice(&counter.to_be_bytes());
        let ks = cipher.encrypt_block(cb);
        let mut block = [0u8; 16];
        let ct_rem = ct_chunks.into_remainder();
        for ((&p, c), (&k, b)) in pt_rem
            .iter()
            .zip(ct_rem.iter_mut())
            .zip(ks.iter().zip(block.iter_mut()))
        {
            let byte = p ^ k;
            *b = byte;
            *c = byte;
        }
        ghash.update_block(&block);
    }

    let ghash_bytes = ghash.finalize_bytes(aad.len(), plaintext.len());
    let mut tag = [0u8; 16];
    for i in 0..16 {
        tag[i] = ghash_bytes[i] ^ s0[i];
    }
    tag
}

/// 标准 AES-256-GCM 加密（96-bit IV，128-bit Tag）。
#[cfg_attr(not(test), allow(dead_code))]
pub fn aes_256_gcm_encrypt(
    key: &[u8; 32],
    nonce: &[u8; 12],
    aad: &[u8],
    plaintext: &[u8],
) -> (Vec<u8>, [u8; 16]) {
    let mut ciphertext = vec![0u8; plaintext.len()];
    let tag = gcm_encrypt_into(key, nonce, aad, plaintext, &mut ciphertext);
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
    let cipher = Aes256Enc::new(key);
    let mut ghash = Ghash::new(cipher.encrypt_block([0u8; 16]));
    ghash.update_padded(aad);
    ghash.update_padded(ciphertext);

    let mut j0 = [0u8; 16];
    j0[..12].copy_from_slice(nonce);
    j0[15] = 1;
    let s0 = cipher.encrypt_block(j0);

    let ghash_bytes = ghash.finalize_bytes(aad.len(), ciphertext.len());
    let mut diff: u8 = 0;
    for i in 0..16 {
        diff |= (ghash_bytes[i] ^ s0[i]) ^ expected_tag[i];
    }
    if diff != 0 {
        return Err(Error::http(500, "Trae Agent v3 密文认证标签校验失败"));
    }
    Ok(gctr_xor(&cipher, nonce, ciphertext))
}

/// 使用显式参数封包（确定性，便于单元测试与互验）。
/// 单次分配 `wire` 并在其中完成单遍 GCTR + GHASH 融合，避免额外密文缓冲与拷贝。
pub fn seal_with(
    plaintext: &[u8],
    salt: [u8; 8],
    nonce: [u8; 12],
    at_sec: i64,
    at_ms: i64,
) -> SealedBody {
    let key = derive_key(&salt);
    let at = at_sec.to_string();
    let ct_end = 12 + plaintext.len();
    let mut wire = vec![0u8; ct_end + 16];
    wire[..12].copy_from_slice(&nonce);
    let tag = gcm_encrypt_into(&key, &nonce, at.as_bytes(), plaintext, &mut wire[12..ct_end]);
    wire[ct_end..].copy_from_slice(&tag);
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

    const GHASH_R_REF: u128 = 0xe100_0000_0000_0000_0000_0000_0000_0000;

    fn hex_to_bytes(s: &str) -> Vec<u8> {
        decode_hex(s).expect("valid hex")
    }

    /// 参考逐 bit GF(2^128) 乘法（NIST SP 800-38D Algorithm 1），用于对拍 Shoup 查表实现。
    fn gf128_mul_ref(x: u128, y: u128) -> u128 {
        let mut z: u128 = 0;
        let mut v: u128 = y;
        for i in 0..128 {
            if (x >> (127 - i)) & 1 != 0 {
                z ^= v;
            }
            let lsb = v & 1;
            v >>= 1;
            if lsb != 0 {
                v ^= GHASH_R_REF;
            }
        }
        z
    }

    fn ghash_update_ref(state: &mut u128, h: u128, data: &[u8]) {
        for chunk in data.chunks(16) {
            let mut block = [0u8; 16];
            block[..chunk.len()].copy_from_slice(chunk);
            *state = gf128_mul_ref(*state ^ u128::from_be_bytes(block), h);
        }
    }

    fn ghash_compute_ref(h: [u8; 16], aad: &[u8], ciphertext: &[u8]) -> [u8; 16] {
        let h_u128 = u128::from_be_bytes(h);
        let mut y: u128 = 0;
        ghash_update_ref(&mut y, h_u128, aad);
        ghash_update_ref(&mut y, h_u128, ciphertext);
        let aad_bits = (aad.len() as u64).wrapping_mul(8);
        let ct_bits = (ciphertext.len() as u64).wrapping_mul(8);
        let len_block = ((aad_bits as u128) << 64) | (ct_bits as u128);
        y = gf128_mul_ref(y ^ len_block, h_u128);
        y.to_be_bytes()
    }

    fn pattern_bytes(len: usize, seed: u8) -> Vec<u8> {
        (0..len)
            .map(|i| seed.wrapping_add((i.wrapping_mul(37) ^ (i >> 5)) as u8))
            .collect()
    }

    #[test]
    fn fips_197_appendix_c3_aes_256_block_vector() {
        let key: [u8; 32] =
            hex_to_bytes("000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f")
                .try_into()
                .unwrap();
        let pt: [u8; 16] = hex_to_bytes("00112233445566778899aabbccddeeff")
            .try_into()
            .unwrap();
        let cipher = Aes256Enc::new(&key);
        let ct = cipher.encrypt_block(pt);
        assert_eq!(util::hex(&ct), "8ea2b7ca516745bfeafc49904b496089");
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

    #[test]
    fn unaligned_lengths_roundtrip_and_match_ref_ghash() {
        let key: [u8; 32] =
            hex_to_bytes("feffe9928665731c6d6a8f94673083080102030405060708090a0b0c0d0e0f10")
                .try_into()
                .unwrap();
        let nonce: [u8; 12] = [0xaa, 0xbb, 0xcc, 0xdd, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08];
        let cipher = Aes256Enc::new(&key);
        let h = cipher.encrypt_block([0u8; 16]);
        let mut j0 = [0u8; 16];
        j0[..12].copy_from_slice(&nonce);
        j0[15] = 1;
        let s0 = cipher.encrypt_block(j0);

        for len in [1usize, 15, 16, 17, 31, 32, 33] {
            let pt = pattern_bytes(len, len as u8);
            let aad = pattern_bytes(len, 0x55);
            let (ct, tag) = aes_256_gcm_encrypt(&key, &nonce, &aad, &pt);
            let expected_ghash = ghash_compute_ref(h, &aad, &ct);
            let expected_tag: [u8; 16] = core::array::from_fn(|i| expected_ghash[i] ^ s0[i]);
            assert_eq!(tag, expected_tag, "tag mismatch at len={len}");
            let decrypted = aes_256_gcm_decrypt(&key, &nonce, &aad, &ct, &tag).expect("decrypt ok");
            assert_eq!(decrypted, pt, "roundtrip mismatch at len={len}");

            let sealed = seal_with(&pt, [9; 8], nonce, 1_700_000_000 + len as i64, 1_700_000_000_000);
            let opened = unseal(&sealed.body, &sealed.pin, &sealed.at).expect("unseal ok");
            assert_eq!(opened, pt, "seal/unseal mismatch at len={len}");
        }
    }

    #[test]
    fn large_64k_matches_bitwise_gf128_ref_byte_for_byte() {
        let salt = [0xde, 0xad, 0xbe, 0xef, 0x10, 0x20, 0x30, 0x40];
        let nonce = [0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0x11, 0x22, 0x33, 0x44];
        let at = 1_766_724_123_i64;
        let pt = pattern_bytes(64 * 1024, 0x3c);
        let key = derive_key(&salt);
        let aad = at.to_string();

        let (ct, tag) = aes_256_gcm_encrypt(&key, &nonce, aad.as_bytes(), &pt);
        let sealed = seal_with(&pt, salt, nonce, at, at * 1000);
        let raw = STANDARD.decode(&sealed.body).expect("valid base64");
        assert_eq!(raw.len(), 12 + pt.len() + 16);
        assert_eq!(&raw[..12], &nonce);
        assert_eq!(&raw[12..12 + pt.len()], ct.as_slice());
        assert_eq!(&raw[12 + pt.len()..], &tag);

        let cipher = Aes256Enc::new(&key);
        let h = cipher.encrypt_block([0u8; 16]);
        let mut j0 = [0u8; 16];
        j0[..12].copy_from_slice(&nonce);
        j0[15] = 1;
        let s0 = cipher.encrypt_block(j0);
        let ref_ghash = ghash_compute_ref(h, aad.as_bytes(), &ct);
        let ref_tag: [u8; 16] = core::array::from_fn(|i| ref_ghash[i] ^ s0[i]);
        assert_eq!(tag, ref_tag);

        let opened = unseal(&sealed.body, &sealed.pin, &sealed.at).expect("unseal ok");
        assert_eq!(opened, pt);
    }

    #[test]
    fn counter_carry_past_256_blocks_roundtrips_and_matches_ref() {
        let key: [u8; 32] =
            hex_to_bytes("0f1e2d3c4b5a69788796a5b4c3d2e1f000112233445566778899aabbccddeeff")
                .try_into()
                .unwrap();
        let nonce: [u8; 12] = [0xfe, 0xdc, 0xba, 0x98, 0x76, 0x54, 0x32, 0x10, 0xaa, 0x55, 0xaa, 0x55];
        let aad = b"1766724999";
        // 4096 字节 = 256 个完整 16B 块，再加 37 字节确保计数器从 0x00000002 进位跨过 0x00000100。
        let pt = pattern_bytes(4096 + 37, 0x7a);

        let (ct, tag) = aes_256_gcm_encrypt(&key, &nonce, aad, &pt);
        let cipher = Aes256Enc::new(&key);
        let h = cipher.encrypt_block([0u8; 16]);
        let mut j0 = [0u8; 16];
        j0[..12].copy_from_slice(&nonce);
        j0[15] = 1;
        let s0 = cipher.encrypt_block(j0);
        let ref_ghash = ghash_compute_ref(h, aad, &ct);
        let ref_tag: [u8; 16] = core::array::from_fn(|i| ref_ghash[i] ^ s0[i]);
        assert_eq!(tag, ref_tag);

        let decrypted = aes_256_gcm_decrypt(&key, &nonce, aad, &ct, &tag).expect("decrypt ok");
        assert_eq!(decrypted, pt);
    }
}
