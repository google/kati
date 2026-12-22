/*
Copyright 2026 Google LLC

Licensed under the Apache License, Version 2.0 (the "License");
you may not use this file except in compliance with the License.
You may obtain a copy of the License at

     https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software
distributed under the License is distributed on an "AS IS" BASIS,
WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
See the License for the specific language governing permissions and
limitations under the License.
*/

/// Returns the index of the first byte in `s` that appears in `pattern`, or `s.len()` if none do.
#[inline]
pub fn skip_until(s: &[u8], pattern: &[u8]) -> usize {
    if pattern.is_empty() || s.is_empty() {
        return s.len();
    }

    #[cfg(target_arch = "x86_64")]
    {
        if s.len() >= 32 && std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 support was just verified by `is_x86_feature_detected!("avx2")`.
            return unsafe { x86::skip_until_avx2(s, pattern) };
        }
        if s.len() >= 16 && pattern.len() <= 4 {
            // SAFETY: SSE2 is baseline on all x86_64 targets.
            return unsafe { x86::skip_until_sse2_small(s, pattern) };
        }
    }

    #[cfg(target_arch = "aarch64")]
    {
        if s.len() >= 16 {
            // SAFETY: NEON is baseline on all aarch64 targets.
            return unsafe { neon::skip_until_neon(s, pattern) };
        }
    }

    skip_until_scalar(s, pattern)
}

#[inline]
fn skip_until_scalar(s: &[u8], pattern: &[u8]) -> usize {
    match pattern {
        [] => s.len(),
        [a] => s.iter().position(|&c| c == *a).unwrap_or(s.len()),
        [a, b] => s
            .iter()
            .position(|&c| c == *a || c == *b)
            .unwrap_or(s.len()),
        [a, b, c] => s
            .iter()
            .position(|&ch| ch == *a || ch == *b || ch == *c)
            .unwrap_or(s.len()),
        [a, b, c, d] => s
            .iter()
            .position(|&ch| ch == *a || ch == *b || ch == *c || ch == *d)
            .unwrap_or(s.len()),
        _ => {
            if s.len() < 16 {
                return s
                    .iter()
                    .position(|c| pattern.contains(c))
                    .unwrap_or(s.len());
            }
            let mut table = [false; 256];
            for &b in pattern {
                table[b as usize] = true;
            }
            s.iter().position(|&c| table[c as usize]).unwrap_or(s.len())
        }
    }
}

/// Builds two 16-byte nibble lookup tables for exact 256-byte set membership:
/// - `lut0[lo]` has bit `hi` set iff `(hi << 4) | lo` is in `pattern` (for `hi in 0..8`, bytes `0x00..=0x7f`).
/// - `lut1[lo]` has bit `hi - 8` set iff `(hi << 4) | lo` is in `pattern` (for `hi in 8..16`, bytes `0x80..=0xff`).
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[inline]
fn build_nibble_luts(pattern: &[u8]) -> ([u8; 16], [u8; 16]) {
    let mut lut0 = [0u8; 16];
    let mut lut1 = [0u8; 16];
    for &b in pattern {
        let lo = (b & 0x0f) as usize;
        let hi = (b >> 4) as usize;
        if hi < 8 {
            lut0[lo] |= 1u8 << hi;
        } else {
            lut1[lo] |= 1u8 << (hi - 8);
        }
    }
    (lut0, lut1)
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
const BIT_LUT: [u8; 16] = [
    1 << 0,
    1 << 1,
    1 << 2,
    1 << 3,
    1 << 4,
    1 << 5,
    1 << 6,
    1 << 7,
    1 << 0,
    1 << 1,
    1 << 2,
    1 << 3,
    1 << 4,
    1 << 5,
    1 << 6,
    1 << 7,
];

#[cfg(target_arch = "x86_64")]
mod x86 {
    use std::arch::x86_64::*;

    use super::{BIT_LUT, build_nibble_luts, skip_until_scalar};

    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn skip_until_avx2(s: &[u8], pattern: &[u8]) -> usize {
        let len = s.len();
        let ptr = s.as_ptr();
        let mut pos = 0;

        match pattern {
            [a] => {
                let va = _mm256_set1_epi8(*a as i8);
                while pos + 32 <= len {
                    // SAFETY: `pos + 32 <= len`, so 32 bytes from `ptr.add(pos)` are in-bounds.
                    let v = unsafe { _mm256_loadu_si256(ptr.add(pos).cast::<__m256i>()) };
                    let m = _mm256_movemask_epi8(_mm256_cmpeq_epi8(v, va)) as u32;
                    if m != 0 {
                        return pos + m.trailing_zeros() as usize;
                    }
                    pos += 32;
                }
            }
            [a, b] => {
                let va = _mm256_set1_epi8(*a as i8);
                let vb = _mm256_set1_epi8(*b as i8);
                while pos + 32 <= len {
                    // SAFETY: `pos + 32 <= len`, so 32 bytes from `ptr.add(pos)` are in-bounds.
                    let v = unsafe { _mm256_loadu_si256(ptr.add(pos).cast::<__m256i>()) };
                    let eq = _mm256_or_si256(_mm256_cmpeq_epi8(v, va), _mm256_cmpeq_epi8(v, vb));
                    let m = _mm256_movemask_epi8(eq) as u32;
                    if m != 0 {
                        return pos + m.trailing_zeros() as usize;
                    }
                    pos += 32;
                }
            }
            [a, b, c] => {
                let va = _mm256_set1_epi8(*a as i8);
                let vb = _mm256_set1_epi8(*b as i8);
                let vc = _mm256_set1_epi8(*c as i8);
                while pos + 32 <= len {
                    // SAFETY: `pos + 32 <= len`, so 32 bytes from `ptr.add(pos)` are in-bounds.
                    let v = unsafe { _mm256_loadu_si256(ptr.add(pos).cast::<__m256i>()) };
                    let eq = _mm256_or_si256(
                        _mm256_or_si256(_mm256_cmpeq_epi8(v, va), _mm256_cmpeq_epi8(v, vb)),
                        _mm256_cmpeq_epi8(v, vc),
                    );
                    let m = _mm256_movemask_epi8(eq) as u32;
                    if m != 0 {
                        return pos + m.trailing_zeros() as usize;
                    }
                    pos += 32;
                }
            }
            [a, b, c, d] => {
                let va = _mm256_set1_epi8(*a as i8);
                let vb = _mm256_set1_epi8(*b as i8);
                let vc = _mm256_set1_epi8(*c as i8);
                let vd = _mm256_set1_epi8(*d as i8);
                while pos + 32 <= len {
                    // SAFETY: `pos + 32 <= len`, so 32 bytes from `ptr.add(pos)` are in-bounds.
                    let v = unsafe { _mm256_loadu_si256(ptr.add(pos).cast::<__m256i>()) };
                    let eq1 = _mm256_or_si256(_mm256_cmpeq_epi8(v, va), _mm256_cmpeq_epi8(v, vb));
                    let eq2 = _mm256_or_si256(_mm256_cmpeq_epi8(v, vc), _mm256_cmpeq_epi8(v, vd));
                    let m = _mm256_movemask_epi8(_mm256_or_si256(eq1, eq2)) as u32;
                    if m != 0 {
                        return pos + m.trailing_zeros() as usize;
                    }
                    pos += 32;
                }
            }
            _ => {
                let (lut0_arr, lut1_arr) = build_nibble_luts(pattern);
                // SAFETY: Each array is 16 bytes, valid for unaligned 128-bit load.
                let lut0_128 = unsafe { _mm_loadu_si128(lut0_arr.as_ptr().cast::<__m128i>()) };
                // SAFETY: Each array is 16 bytes, valid for unaligned 128-bit load.
                let lut1_128 = unsafe { _mm_loadu_si128(lut1_arr.as_ptr().cast::<__m128i>()) };
                // SAFETY: `BIT_LUT` is 16 bytes, valid for unaligned 128-bit load.
                let bit_lut_128 = unsafe { _mm_loadu_si128(BIT_LUT.as_ptr().cast::<__m128i>()) };

                let lut0 = _mm256_broadcastsi128_si256(lut0_128);
                let lut1 = _mm256_broadcastsi128_si256(lut1_128);
                let bit_lut = _mm256_broadcastsi128_si256(bit_lut_128);
                let nibble_mask = _mm256_set1_epi8(0x0f);
                let zero = _mm256_setzero_si256();

                while pos + 32 <= len {
                    // SAFETY: `pos + 32 <= len`, so 32 bytes from `ptr.add(pos)` are in-bounds.
                    let v = unsafe { _mm256_loadu_si256(ptr.add(pos).cast::<__m256i>()) };
                    let lo = _mm256_and_si256(v, nibble_mask);
                    let hi = _mm256_and_si256(_mm256_srli_epi16(v, 4), nibble_mask);
                    let row0 = _mm256_shuffle_epi8(lut0, lo);
                    let row1 = _mm256_shuffle_epi8(lut1, lo);
                    // Bit 7 of `v` selects `row0` (0x00..=0x7f) vs `row1` (0x80..=0xff).
                    let row = _mm256_blendv_epi8(row0, row1, v);
                    let bits = _mm256_shuffle_epi8(bit_lut, hi);
                    let matched = _mm256_and_si256(row, bits);
                    let is_zero = _mm256_cmpeq_epi8(matched, zero);
                    let m = !(_mm256_movemask_epi8(is_zero) as u32);
                    if m != 0 {
                        return pos + m.trailing_zeros() as usize;
                    }
                    pos += 32;
                }

                // Handle a 16..32 byte tail using SSSE3/SSE4.1 (implied by AVX2).
                if pos + 16 <= len {
                    let nibble_mask_128 = _mm_set1_epi8(0x0f);
                    let zero_128 = _mm_setzero_si128();
                    // SAFETY: `pos + 16 <= len`, so 16 bytes from `ptr.add(pos)` are in-bounds.
                    let v = unsafe { _mm_loadu_si128(ptr.add(pos).cast::<__m128i>()) };
                    let lo = _mm_and_si128(v, nibble_mask_128);
                    let hi = _mm_and_si128(_mm_srli_epi16(v, 4), nibble_mask_128);
                    let row0 = _mm_shuffle_epi8(lut0_128, lo);
                    let row1 = _mm_shuffle_epi8(lut1_128, lo);
                    let row = _mm_blendv_epi8(row0, row1, v);
                    let bits = _mm_shuffle_epi8(bit_lut_128, hi);
                    let matched = _mm_and_si128(row, bits);
                    let is_zero = _mm_cmpeq_epi8(matched, zero_128);
                    let m = (!(_mm_movemask_epi8(is_zero) as u32)) & 0xffff;
                    if m != 0 {
                        return pos + m.trailing_zeros() as usize;
                    }
                    pos += 16;
                }

                return pos + skip_until_scalar(&s[pos..], pattern);
            }
        }

        if pos + 16 <= len {
            return pos + skip_until_sse2_small(&s[pos..], pattern);
        }
        pos + skip_until_scalar(&s[pos..], pattern)
    }

    #[target_feature(enable = "sse2")]
    #[inline]
    pub(super) fn skip_until_sse2_small(s: &[u8], pattern: &[u8]) -> usize {
        let len = s.len();
        let ptr = s.as_ptr();
        let mut pos = 0;

        match pattern {
            [a] => {
                let va = _mm_set1_epi8(*a as i8);
                while pos + 16 <= len {
                    // SAFETY: `pos + 16 <= len`, so 16 bytes from `ptr.add(pos)` are in-bounds.
                    let v = unsafe { _mm_loadu_si128(ptr.add(pos).cast::<__m128i>()) };
                    let m = _mm_movemask_epi8(_mm_cmpeq_epi8(v, va)) as u32;
                    if m != 0 {
                        return pos + m.trailing_zeros() as usize;
                    }
                    pos += 16;
                }
            }
            [a, b] => {
                let va = _mm_set1_epi8(*a as i8);
                let vb = _mm_set1_epi8(*b as i8);
                while pos + 16 <= len {
                    // SAFETY: `pos + 16 <= len`, so 16 bytes from `ptr.add(pos)` are in-bounds.
                    let v = unsafe { _mm_loadu_si128(ptr.add(pos).cast::<__m128i>()) };
                    let eq = _mm_or_si128(_mm_cmpeq_epi8(v, va), _mm_cmpeq_epi8(v, vb));
                    let m = _mm_movemask_epi8(eq) as u32;
                    if m != 0 {
                        return pos + m.trailing_zeros() as usize;
                    }
                    pos += 16;
                }
            }
            [a, b, c] => {
                let va = _mm_set1_epi8(*a as i8);
                let vb = _mm_set1_epi8(*b as i8);
                let vc = _mm_set1_epi8(*c as i8);
                while pos + 16 <= len {
                    // SAFETY: `pos + 16 <= len`, so 16 bytes from `ptr.add(pos)` are in-bounds.
                    let v = unsafe { _mm_loadu_si128(ptr.add(pos).cast::<__m128i>()) };
                    let eq = _mm_or_si128(
                        _mm_or_si128(_mm_cmpeq_epi8(v, va), _mm_cmpeq_epi8(v, vb)),
                        _mm_cmpeq_epi8(v, vc),
                    );
                    let m = _mm_movemask_epi8(eq) as u32;
                    if m != 0 {
                        return pos + m.trailing_zeros() as usize;
                    }
                    pos += 16;
                }
            }
            [a, b, c, d] => {
                let va = _mm_set1_epi8(*a as i8);
                let vb = _mm_set1_epi8(*b as i8);
                let vc = _mm_set1_epi8(*c as i8);
                let vd = _mm_set1_epi8(*d as i8);
                while pos + 16 <= len {
                    // SAFETY: `pos + 16 <= len`, so 16 bytes from `ptr.add(pos)` are in-bounds.
                    let v = unsafe { _mm_loadu_si128(ptr.add(pos).cast::<__m128i>()) };
                    let eq1 = _mm_or_si128(_mm_cmpeq_epi8(v, va), _mm_cmpeq_epi8(v, vb));
                    let eq2 = _mm_or_si128(_mm_cmpeq_epi8(v, vc), _mm_cmpeq_epi8(v, vd));
                    let m = _mm_movemask_epi8(_mm_or_si128(eq1, eq2)) as u32;
                    if m != 0 {
                        return pos + m.trailing_zeros() as usize;
                    }
                    pos += 16;
                }
            }
            _ => unreachable!("skip_until_sse2_small called with pattern.len() > 4"),
        }

        pos + skip_until_scalar(&s[pos..], pattern)
    }
}

#[cfg(target_arch = "aarch64")]
mod neon {
    use std::arch::aarch64::*;

    use super::{BIT_LUT, build_nibble_luts, skip_until_scalar};

    const LANE_BITS: [u8; 16] = [
        0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80, 0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40,
        0x80,
    ];

    #[target_feature(enable = "neon")]
    #[inline]
    fn movemask_neon(mask: uint8x16_t) -> u32 {
        // SAFETY: `LANE_BITS` is 16 bytes, valid for NEON 128-bit load.
        let bits = unsafe { vld1q_u8(LANE_BITS.as_ptr()) };
        let masked = vandq_u8(mask, bits);
        let lo = vaddv_u8(vget_low_u8(masked)) as u32;
        let hi = vaddv_u8(vget_high_u8(masked)) as u32;
        lo | (hi << 8)
    }

    #[target_feature(enable = "neon")]
    #[inline]
    pub(super) fn skip_until_neon(s: &[u8], pattern: &[u8]) -> usize {
        let len = s.len();
        let ptr = s.as_ptr();
        let mut pos = 0;

        match pattern {
            [a] => {
                let va = vdupq_n_u8(*a);
                while pos + 16 <= len {
                    // SAFETY: `pos + 16 <= len`, so 16 bytes from `ptr.add(pos)` are in-bounds.
                    let v = unsafe { vld1q_u8(ptr.add(pos)) };
                    let m = movemask_neon(vceqq_u8(v, va));
                    if m != 0 {
                        return pos + m.trailing_zeros() as usize;
                    }
                    pos += 16;
                }
            }
            [a, b] => {
                let va = vdupq_n_u8(*a);
                let vb = vdupq_n_u8(*b);
                while pos + 16 <= len {
                    // SAFETY: `pos + 16 <= len`, so 16 bytes from `ptr.add(pos)` are in-bounds.
                    let v = unsafe { vld1q_u8(ptr.add(pos)) };
                    let eq = vorrq_u8(vceqq_u8(v, va), vceqq_u8(v, vb));
                    let m = movemask_neon(eq);
                    if m != 0 {
                        return pos + m.trailing_zeros() as usize;
                    }
                    pos += 16;
                }
            }
            [a, b, c] => {
                let va = vdupq_n_u8(*a);
                let vb = vdupq_n_u8(*b);
                let vc = vdupq_n_u8(*c);
                while pos + 16 <= len {
                    // SAFETY: `pos + 16 <= len`, so 16 bytes from `ptr.add(pos)` are in-bounds.
                    let v = unsafe { vld1q_u8(ptr.add(pos)) };
                    let eq = vorrq_u8(vorrq_u8(vceqq_u8(v, va), vceqq_u8(v, vb)), vceqq_u8(v, vc));
                    let m = movemask_neon(eq);
                    if m != 0 {
                        return pos + m.trailing_zeros() as usize;
                    }
                    pos += 16;
                }
            }
            [a, b, c, d] => {
                let va = vdupq_n_u8(*a);
                let vb = vdupq_n_u8(*b);
                let vc = vdupq_n_u8(*c);
                let vd = vdupq_n_u8(*d);
                while pos + 16 <= len {
                    // SAFETY: `pos + 16 <= len`, so 16 bytes from `ptr.add(pos)` are in-bounds.
                    let v = unsafe { vld1q_u8(ptr.add(pos)) };
                    let eq1 = vorrq_u8(vceqq_u8(v, va), vceqq_u8(v, vb));
                    let eq2 = vorrq_u8(vceqq_u8(v, vc), vceqq_u8(v, vd));
                    let m = movemask_neon(vorrq_u8(eq1, eq2));
                    if m != 0 {
                        return pos + m.trailing_zeros() as usize;
                    }
                    pos += 16;
                }
            }
            _ => {
                let (lut0_arr, lut1_arr) = build_nibble_luts(pattern);
                // SAFETY: Each array is 16 bytes, valid for NEON 128-bit load.
                let lut0 = unsafe { vld1q_u8(lut0_arr.as_ptr()) };
                // SAFETY: Each array is 16 bytes, valid for NEON 128-bit load.
                let lut1 = unsafe { vld1q_u8(lut1_arr.as_ptr()) };
                // SAFETY: `BIT_LUT` is 16 bytes, valid for NEON 128-bit load.
                let bit_lut = unsafe { vld1q_u8(BIT_LUT.as_ptr()) };
                let nibble_mask = vdupq_n_u8(0x0f);
                let high_bit_mask = vdupq_n_u8(0x80);

                while pos + 16 <= len {
                    // SAFETY: `pos + 16 <= len`, so 16 bytes from `ptr.add(pos)` are in-bounds.
                    let v = unsafe { vld1q_u8(ptr.add(pos)) };
                    let lo = vandq_u8(v, nibble_mask);
                    let hi = vshrq_n_u8::<4>(v);
                    let row0 = vqtbl1q_u8(lut0, lo);
                    let row1 = vqtbl1q_u8(lut1, lo);
                    let is_high = vtstq_u8(v, high_bit_mask);
                    let row = vbslq_u8(is_high, row1, row0);
                    let bits = vqtbl1q_u8(bit_lut, hi);
                    let matched = vtstq_u8(row, bits);
                    let m = movemask_neon(matched);
                    if m != 0 {
                        return pos + m.trailing_zeros() as usize;
                    }
                    pos += 16;
                }
            }
        }

        pos + skip_until_scalar(&s[pos..], pattern)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn skip_until_ref(s: &[u8], pattern: &[u8]) -> usize {
        s.iter()
            .position(|c| pattern.contains(c))
            .unwrap_or(s.len())
    }

    #[test]
    fn test_skip_until_empty_and_basic() {
        assert_eq!(skip_until(b"", b""), 0);
        assert_eq!(skip_until(b"", b"abc"), 0);
        assert_eq!(skip_until(b"hello", b""), 5);
        assert_eq!(skip_until(b"hello", b"xyz"), 5);
        assert_eq!(skip_until(b"hello", b"l"), 2);
        assert_eq!(skip_until(b"hello", b"ol"), 2);
    }

    #[test]
    fn test_skip_until_all_pattern_sizes_and_positions() {
        let patterns: &[&[u8]] = &[
            b"!",
            b"!?",
            b"!?$",
            b"\"$\\`",
            b"\"$\\`#",
            b" \t\n\x0b\x0c\r",
            b"0123456789",
            b"\x80\xff!@#",
            b"\x80\x81\x82\x83\xfe\xff",
        ];

        for &pat in patterns {
            // Test every match position 0..=80 plus no-match in an 80-byte buffer.
            let base = vec![b'a'; 80];
            assert_eq!(skip_until(&base, pat), skip_until_ref(&base, pat));
            assert_eq!(skip_until_scalar(&base, pat), skip_until_ref(&base, pat));

            for pos in 0..80 {
                for &needle in pat {
                    let mut buf = base.clone();
                    buf[pos] = needle;
                    assert_eq!(
                        skip_until(&buf, pat),
                        pos,
                        "mismatch for pat={pat:?} needle={needle:#x} pos={pos}"
                    );
                    assert_eq!(skip_until_scalar(&buf, pat), pos);
                    #[cfg(target_arch = "x86_64")]
                    if pat.len() <= 4 {
                        // SAFETY: SSE2 is baseline on all x86_64 targets.
                        assert_eq!(unsafe { x86::skip_until_sse2_small(&buf, pat) }, pos);
                    }
                }
            }
        }
    }

    #[test]
    fn test_skip_until_nibble_lut_all_256_bytes() {
        // Test every possible single byte (0..=255) combined with 4 dummy bytes (len = 5)
        // to force the nibble-LUT path for both low (< 0x80) and high (>= 0x80) bytes.
        let haystack: Vec<u8> = (0u8..=255).collect();
        for target in 0u8..=255 {
            // Pick 4 other bytes strictly greater than `target` (or wrapping if near 255).
            let pat = [
                target,
                target.wrapping_add(1),
                target.wrapping_add(2),
                target.wrapping_add(3),
                target.wrapping_add(4),
            ];
            let expected = skip_until_ref(&haystack, &pat);
            assert_eq!(
                skip_until(&haystack, &pat),
                expected,
                "nibble LUT mismatch for target={target:#x}"
            );
        }

        // Test buffer of length 16..=48 (hits 16-byte SSSE3/SSE4.1 tail inside AVX2 path).
        for len in 16..=48 {
            let mut buf = vec![0x7fu8; len];
            let pat = b"\x00\x01\x02\x80\xff";
            assert_eq!(skip_until(&buf, pat), len);
            buf[len - 1] = 0x80;
            assert_eq!(skip_until(&buf, pat), len - 1);
            buf[len / 2] = 0xff;
            assert_eq!(skip_until(&buf, pat), len / 2);
        }
    }
}
