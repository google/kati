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

use std::iter::FusedIterator;

use super::is_space_byte;

/// SIMD-accelerated iterator over whitespace-separated words in a byte slice.
///
/// Matches the whitespace definition of [`is_space_byte`]: ASCII space (`0x20`)
/// and `\t`..=`\r` (`0x09`..=`0x0d`).
#[derive(Debug, Clone)]
pub struct WordScanner<'a> {
    s: &'a [u8],
    pos: usize,
    /// Bitmask of whitespace bytes starting at `pos`.
    /// Bit `i` (0 <= i < mask_len) is 1 iff `s[pos + i]` is whitespace.
    /// Bits >= mask_len are 0.
    mask: u64,
    /// Number of valid bytes currently represented by `mask` (0..=64).
    mask_len: u32,
    #[cfg(target_arch = "x86_64")]
    has_avx2: bool,
}

impl<'a> WordScanner<'a> {
    #[inline]
    pub fn new(s: &'a [u8]) -> Self {
        Self {
            s,
            pos: 0,
            mask: 0,
            mask_len: 0,
            #[cfg(target_arch = "x86_64")]
            has_avx2: s.len() >= 32 && std::arch::is_x86_feature_detected!("avx2"),
        }
    }

    /// Skips whitespace starting at `self.pos` when `self.mask_len == 0`.
    /// Returns `true` if a non-whitespace byte was found (with `self.pos` pointing to it),
    /// or `false` if the end of `self.s` was reached.
    #[inline]
    fn skip_spaces_simd(&mut self) -> bool {
        #[cfg(target_arch = "x86_64")]
        {
            if self.has_avx2 && self.s.len() - self.pos >= 32 {
                // SAFETY: `self.has_avx2` was verified via `is_x86_feature_detected!("avx2")`.
                let (pos, mask, mask_len) = unsafe { x86::skip_spaces_avx2(self.s, self.pos) };
                self.pos = pos;
                self.mask = mask;
                self.mask_len = mask_len;
                if self.mask_len > 0 {
                    return true;
                }
            }
            if self.s.len() - self.pos >= 16 {
                // SAFETY: SSE2 is baseline on all x86_64 targets.
                let (pos, mask, mask_len) = unsafe { x86::skip_spaces_sse2(self.s, self.pos) };
                self.pos = pos;
                self.mask = mask;
                self.mask_len = mask_len;
                if self.mask_len > 0 {
                    return true;
                }
            }
        }

        #[cfg(target_arch = "aarch64")]
        {
            if self.s.len() - self.pos >= 16 {
                // SAFETY: NEON is baseline on all aarch64 targets.
                let (pos, mask, mask_len) = unsafe { neon::skip_spaces_neon(self.s, self.pos) };
                self.pos = pos;
                self.mask = mask;
                self.mask_len = mask_len;
                if self.mask_len > 0 {
                    return true;
                }
            }
        }

        while self.pos < self.s.len() && is_space_byte(&self.s[self.pos]) {
            self.pos += 1;
        }
        self.pos < self.s.len()
    }

    /// Scans forward from `self.pos` (when `self.mask_len == 0`) to find the next whitespace byte.
    /// Returns the index of the whitespace byte (or `self.s.len()` if none is found), and advances
    /// `self.pos` past that whitespace byte (caching any remaining mask bits).
    #[inline]
    fn find_space_simd(&mut self) -> usize {
        #[cfg(target_arch = "x86_64")]
        {
            if self.has_avx2 && self.s.len() - self.pos >= 32 {
                // SAFETY: `self.has_avx2` was verified via `is_x86_feature_detected!("avx2")`.
                let (pos, m, chunk_len) = unsafe { x86::find_space_avx2(self.s, self.pos) };
                if m != 0 {
                    let tz = m.trailing_zeros();
                    let end = pos + tz as usize;
                    let advance = tz + 1;
                    self.pos = end + 1;
                    if advance < chunk_len {
                        self.mask = m >> advance;
                        self.mask_len = chunk_len - advance;
                    }
                    return end;
                }
                self.pos = pos;
            }
            if self.s.len() - self.pos >= 16 {
                // SAFETY: SSE2 is baseline on all x86_64 targets.
                let (pos, m) = unsafe { x86::find_space_sse2(self.s, self.pos) };
                if m != 0 {
                    let tz = m.trailing_zeros();
                    let end = pos + tz as usize;
                    let advance = tz + 1;
                    self.pos = end + 1;
                    if advance < 16 {
                        self.mask = m >> advance;
                        self.mask_len = 16 - advance;
                    }
                    return end;
                }
                self.pos = pos;
            }
        }

        #[cfg(target_arch = "aarch64")]
        {
            if self.s.len() - self.pos >= 16 {
                // SAFETY: NEON is baseline on all aarch64 targets.
                let (pos, m) = unsafe { neon::find_space_neon(self.s, self.pos) };
                if m != 0 {
                    let tz = m.trailing_zeros();
                    let end = pos + tz as usize;
                    let advance = tz + 1;
                    self.pos = end + 1;
                    if advance < 16 {
                        self.mask = m >> advance;
                        self.mask_len = 16 - advance;
                    }
                    return end;
                }
                self.pos = pos;
            }
        }

        while self.pos < self.s.len() && !is_space_byte(&self.s[self.pos]) {
            self.pos += 1;
        }
        let end = self.pos;
        if self.pos < self.s.len() {
            self.pos += 1;
        }
        end
    }
}

impl<'a> Iterator for WordScanner<'a> {
    type Item = &'a [u8];

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.mask_len > 0 {
            let spaces = (!self.mask).trailing_zeros();
            if spaces < self.mask_len {
                self.pos += spaces as usize;
                self.mask >>= spaces;
                self.mask_len -= spaces;
            } else {
                self.pos += self.mask_len as usize;
                self.mask = 0;
                self.mask_len = 0;
            }
        }

        if self.mask_len == 0 && !self.skip_spaces_simd() {
            return None;
        }

        let start = self.pos;

        if self.mask_len > 0 {
            if self.mask != 0 {
                let word_len = self.mask.trailing_zeros();
                let end = self.pos + word_len as usize;
                let advance = word_len + 1;
                self.pos = end + 1;
                if advance < self.mask_len {
                    self.mask >>= advance;
                    self.mask_len -= advance;
                } else {
                    self.mask = 0;
                    self.mask_len = 0;
                }
                return Some(&self.s[start..end]);
            }
            self.pos += self.mask_len as usize;
            self.mask = 0;
            self.mask_len = 0;
        }

        let end = self.find_space_simd();
        Some(&self.s[start..end])
    }

    #[inline]
    fn fold<B, F>(self, mut init: B, mut f: F) -> B
    where
        F: FnMut(B, Self::Item) -> B,
    {
        #[cfg(target_arch = "x86_64")]
        if self.has_avx2 {
            // SAFETY: `self.has_avx2` was verified via `is_x86_feature_detected!("avx2")`.
            return unsafe { x86::fold_avx2(self, init, f) };
        }
        for word in self {
            init = f(init, word);
        }
        init
    }
}

impl FusedIterator for WordScanner<'_> {}

#[inline]
pub fn word_scanner(s: &[u8]) -> WordScanner<'_> {
    WordScanner::new(s)
}

#[cfg(target_arch = "x86_64")]
mod x86 {
    use std::arch::x86_64::*;

    use super::{WordScanner, is_space_byte};

    // Whitespace range 0x09..=0x0d check via signed byte comparison:
    // Adding 0x77 (119) maps 0x09..=0x0d to 0x80..=0x84 (-128..=-124 in i8),
    // which are the only bytes strictly less than -123 (0x85).
    const SPACE_RANGE_OFFSET: i8 = 0x77;
    const SPACE_RANGE_LIMIT: i8 = -123;

    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn fold_avx2<'a, B, F>(
        mut scanner: WordScanner<'a>,
        mut acc: B,
        mut f: F,
    ) -> B
    where
        F: FnMut(B, &'a [u8]) -> B,
    {
        loop {
            if scanner.mask_len > 0 {
                let spaces = (!scanner.mask).trailing_zeros();
                if spaces < scanner.mask_len {
                    scanner.pos += spaces as usize;
                    scanner.mask >>= spaces;
                    scanner.mask_len -= spaces;
                } else {
                    scanner.pos += scanner.mask_len as usize;
                    scanner.mask = 0;
                    scanner.mask_len = 0;
                }
            }

            if scanner.mask_len == 0 {
                if scanner.s.len() - scanner.pos >= 32 {
                    // SAFETY: We are inside `#[target_feature(enable = "avx2")]`.
                    let (pos, mask, mask_len) = unsafe { skip_spaces_avx2(scanner.s, scanner.pos) };
                    scanner.pos = pos;
                    scanner.mask = mask;
                    scanner.mask_len = mask_len;
                }
                if scanner.mask_len == 0 && scanner.s.len() - scanner.pos >= 16 {
                    let (pos, mask, mask_len) = skip_spaces_sse2(scanner.s, scanner.pos);
                    scanner.pos = pos;
                    scanner.mask = mask;
                    scanner.mask_len = mask_len;
                }
                if scanner.mask_len == 0 {
                    while scanner.pos < scanner.s.len() && is_space_byte(&scanner.s[scanner.pos]) {
                        scanner.pos += 1;
                    }
                    if scanner.pos >= scanner.s.len() {
                        return acc;
                    }
                }
            }

            let start = scanner.pos;

            if scanner.mask_len > 0 {
                if scanner.mask != 0 {
                    let word_len = scanner.mask.trailing_zeros();
                    let end = scanner.pos + word_len as usize;
                    let advance = word_len + 1;
                    scanner.pos = end + 1;
                    if advance < scanner.mask_len {
                        scanner.mask >>= advance;
                        scanner.mask_len -= advance;
                    } else {
                        scanner.mask = 0;
                        scanner.mask_len = 0;
                    }
                    acc = f(acc, &scanner.s[start..end]);
                    continue;
                }
                scanner.pos += scanner.mask_len as usize;
                scanner.mask = 0;
                scanner.mask_len = 0;
            }

            let end = 'find: {
                if scanner.s.len() - scanner.pos >= 32 {
                    // SAFETY: We are inside `#[target_feature(enable = "avx2")]`.
                    let (pos, m, chunk_len) = unsafe { find_space_avx2(scanner.s, scanner.pos) };
                    if m != 0 {
                        let tz = m.trailing_zeros();
                        let end = pos + tz as usize;
                        let advance = tz + 1;
                        scanner.pos = end + 1;
                        if advance < chunk_len {
                            scanner.mask = m >> advance;
                            scanner.mask_len = chunk_len - advance;
                        }
                        break 'find end;
                    }
                    scanner.pos = pos;
                }
                if scanner.s.len() - scanner.pos >= 16 {
                    let (pos, m) = find_space_sse2(scanner.s, scanner.pos);
                    if m != 0 {
                        let tz = m.trailing_zeros();
                        let end = pos + tz as usize;
                        let advance = tz + 1;
                        scanner.pos = end + 1;
                        if advance < 16 {
                            scanner.mask = m >> advance;
                            scanner.mask_len = 16 - advance;
                        }
                        break 'find end;
                    }
                    scanner.pos = pos;
                }
                while scanner.pos < scanner.s.len() && !is_space_byte(&scanner.s[scanner.pos]) {
                    scanner.pos += 1;
                }
                let end = scanner.pos;
                if scanner.pos < scanner.s.len() {
                    scanner.pos += 1;
                }
                end
            };

            acc = f(acc, &scanner.s[start..end]);
        }
    }

    #[target_feature(enable = "sse2")]
    #[inline]
    fn space_mask_sse2_vec(v: __m128i) -> u32 {
        let eq_space = _mm_cmpeq_epi8(v, _mm_set1_epi8(b' ' as i8));
        let shifted = _mm_add_epi8(v, _mm_set1_epi8(SPACE_RANGE_OFFSET));
        let in_range = _mm_cmpgt_epi8(_mm_set1_epi8(SPACE_RANGE_LIMIT), shifted);
        let is_space = _mm_or_si128(eq_space, in_range);
        _mm_movemask_epi8(is_space) as u32
    }

    #[target_feature(enable = "avx2")]
    #[inline]
    fn space_mask_avx2_vec(v: __m256i) -> u32 {
        let eq_space = _mm256_cmpeq_epi8(v, _mm256_set1_epi8(b' ' as i8));
        let shifted = _mm256_add_epi8(v, _mm256_set1_epi8(SPACE_RANGE_OFFSET));
        let in_range = _mm256_cmpgt_epi8(_mm256_set1_epi8(SPACE_RANGE_LIMIT), shifted);
        let is_space = _mm256_or_si256(eq_space, in_range);
        _mm256_movemask_epi8(is_space) as u32
    }

    #[target_feature(enable = "avx2")]
    #[inline]
    pub(super) unsafe fn skip_spaces_avx2(s: &[u8], mut pos: usize) -> (usize, u64, u32) {
        let len = s.len();
        let ptr = s.as_ptr();
        while pos + 64 <= len {
            // SAFETY: `pos + 64 <= len`, so 64 bytes from `ptr.add(pos)` are in-bounds.
            let v0 = unsafe { _mm256_loadu_si256(ptr.add(pos).cast::<__m256i>()) };
            // SAFETY: `pos + 64 <= len`, so `ptr.add(pos + 32)` has 32 bytes in-bounds.
            let v1 = unsafe { _mm256_loadu_si256(ptr.add(pos + 32).cast::<__m256i>()) };
            let m0 = space_mask_avx2_vec(v0) as u64;
            let m1 = space_mask_avx2_vec(v1) as u64;
            let m = m0 | (m1 << 32);
            if m != u64::MAX {
                let spaces = (!m).trailing_zeros();
                return (pos + spaces as usize, m >> spaces, 64 - spaces);
            }
            pos += 64;
        }
        while pos + 32 <= len {
            // SAFETY: `pos + 32 <= len`, so 32 bytes from `ptr.add(pos)` are in-bounds.
            let v = unsafe { _mm256_loadu_si256(ptr.add(pos).cast::<__m256i>()) };
            let m = space_mask_avx2_vec(v) as u64;
            if m != u32::MAX as u64 {
                let spaces = (!m).trailing_zeros();
                return (pos + spaces as usize, m >> spaces, 32 - spaces);
            }
            pos += 32;
        }
        (pos, 0, 0)
    }

    #[target_feature(enable = "avx2")]
    #[inline]
    pub(super) unsafe fn find_space_avx2(s: &[u8], mut pos: usize) -> (usize, u64, u32) {
        let len = s.len();
        let ptr = s.as_ptr();
        while pos + 64 <= len {
            // SAFETY: `pos + 64 <= len`, so 64 bytes from `ptr.add(pos)` are in-bounds.
            let v0 = unsafe { _mm256_loadu_si256(ptr.add(pos).cast::<__m256i>()) };
            // SAFETY: `pos + 64 <= len`, so `ptr.add(pos + 32)` has 32 bytes in-bounds.
            let v1 = unsafe { _mm256_loadu_si256(ptr.add(pos + 32).cast::<__m256i>()) };
            let m0 = space_mask_avx2_vec(v0) as u64;
            let m1 = space_mask_avx2_vec(v1) as u64;
            let m = m0 | (m1 << 32);
            if m != 0 {
                return (pos, m, 64);
            }
            pos += 64;
        }
        if pos + 32 <= len {
            // SAFETY: `pos + 32 <= len`, so 32 bytes from `ptr.add(pos)` are in-bounds.
            let v = unsafe { _mm256_loadu_si256(ptr.add(pos).cast::<__m256i>()) };
            let m = space_mask_avx2_vec(v) as u64;
            if m != 0 {
                return (pos, m, 32);
            }
            pos += 32;
        }
        (pos, 0, 0)
    }

    #[target_feature(enable = "sse2")]
    #[inline]
    pub(super) fn skip_spaces_sse2(s: &[u8], mut pos: usize) -> (usize, u64, u32) {
        let len = s.len();
        let ptr = s.as_ptr();
        while pos + 16 <= len {
            // SAFETY: `pos + 16 <= len`, so 16 bytes from `ptr.add(pos)` are in-bounds.
            let v = unsafe { _mm_loadu_si128(ptr.add(pos).cast::<__m128i>()) };
            let m = space_mask_sse2_vec(v) as u64;
            if m != 0xffff {
                let spaces = (!m).trailing_zeros();
                return (pos + spaces as usize, m >> spaces, 16 - spaces);
            }
            pos += 16;
        }
        (pos, 0, 0)
    }

    #[target_feature(enable = "sse2")]
    #[inline]
    pub(super) fn find_space_sse2(s: &[u8], mut pos: usize) -> (usize, u64) {
        let len = s.len();
        let ptr = s.as_ptr();
        while pos + 16 <= len {
            // SAFETY: `pos + 16 <= len`, so 16 bytes from `ptr.add(pos)` are in-bounds.
            let v = unsafe { _mm_loadu_si128(ptr.add(pos).cast::<__m128i>()) };
            let m = space_mask_sse2_vec(v) as u64;
            if m != 0 {
                return (pos, m);
            }
            pos += 16;
        }
        (pos, 0)
    }
}

#[cfg(target_arch = "aarch64")]
mod neon {
    use std::arch::aarch64::*;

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
    fn space_mask_neon_vec(v: uint8x16_t) -> u32 {
        let eq_space = vceqq_u8(v, vdupq_n_u8(b' '));
        let in_range = vcleq_u8(vsubq_u8(v, vdupq_n_u8(b'\t')), vdupq_n_u8(4));
        movemask_neon(vorrq_u8(eq_space, in_range))
    }

    #[target_feature(enable = "neon")]
    #[inline]
    pub(super) fn skip_spaces_neon(s: &[u8], mut pos: usize) -> (usize, u64, u32) {
        let len = s.len();
        let ptr = s.as_ptr();
        while pos + 16 <= len {
            // SAFETY: `pos + 16 <= len`, so 16 bytes from `ptr.add(pos)` are in-bounds.
            let v = unsafe { vld1q_u8(ptr.add(pos)) };
            let m = space_mask_neon_vec(v) as u64;
            if m != 0xffff {
                let spaces = (!m).trailing_zeros();
                return (pos + spaces as usize, m >> spaces, 16 - spaces);
            }
            pos += 16;
        }
        (pos, 0, 0)
    }

    #[target_feature(enable = "neon")]
    #[inline]
    pub(super) fn find_space_neon(s: &[u8], mut pos: usize) -> (usize, u64) {
        let len = s.len();
        let ptr = s.as_ptr();
        while pos + 16 <= len {
            // SAFETY: `pos + 16 <= len`, so 16 bytes from `ptr.add(pos)` are in-bounds.
            let v = unsafe { vld1q_u8(ptr.add(pos)) };
            let m = space_mask_neon_vec(v) as u64;
            if m != 0 {
                return (pos, m);
            }
            pos += 16;
        }
        (pos, 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn word_scanner_ref(s: &[u8]) -> Vec<&[u8]> {
        s.split(is_space_byte).filter(|w| !w.is_empty()).collect()
    }

    fn assert_word_scanner_matches(s: &[u8]) {
        let expected = word_scanner_ref(s);

        // Test Iterator::next()
        let mut iter = word_scanner(s);
        let mut via_next = Vec::new();
        for w in iter.by_ref() {
            via_next.push(w);
        }
        assert_eq!(via_next, expected, "next() mismatch for len={}", s.len());
        // Verify FusedIterator behavior.
        assert_eq!(iter.next(), None);
        assert_eq!(iter.next(), None);

        // Test Iterator::fold() / collect() / count()
        let via_fold: Vec<&[u8]> = word_scanner(s).fold(Vec::new(), |mut acc, w| {
            acc.push(w);
            acc
        });
        assert_eq!(via_fold, expected, "fold() mismatch for len={}", s.len());
        assert_eq!(word_scanner(s).count(), expected.len());

        // Test SSE2-only path on x86_64 even when AVX2 is available.
        #[cfg(target_arch = "x86_64")]
        {
            let mut sse2_iter = WordScanner::new(s);
            sse2_iter.has_avx2 = false;
            let via_sse2: Vec<&[u8]> = sse2_iter.collect();
            assert_eq!(via_sse2, expected, "SSE2 mismatch for len={}", s.len());
        }
    }

    #[test]
    fn test_word_scanner_all_byte_values() {
        // Every byte 0..=255 at every alignment offset 0..64.
        let all_bytes: Vec<u8> = (0u8..=255).collect();
        for pad in 0..64 {
            let mut buf = vec![b'x'; pad];
            buf.extend_from_slice(&all_bytes);
            assert_word_scanner_matches(&buf);
        }
    }

    #[test]
    fn test_word_scanner_boundaries_and_whitespace() {
        assert_word_scanner_matches(b"");
        for len in 1..=100 {
            // All spaces of each whitespace type.
            for &ws in b" \t\n\x0b\x0c\r" {
                assert_word_scanner_matches(&vec![ws; len]);
            }
            // Single word of length `len`.
            assert_word_scanner_matches(&vec![b'a'; len]);
            // Single word surrounded by spaces.
            let mut buf = vec![b' '; len];
            buf.push(b'z');
            buf.extend(std::iter::repeat_n(b'\t', len));
            assert_word_scanner_matches(&buf);
        }
    }

    #[test]
    fn test_word_scanner_short_and_mixed_words() {
        // Many 1-byte words separated by 1 space (exercises cached bitmask heavily).
        let mut short_words = Vec::new();
        for i in 0..200u8 {
            short_words.push(b'a' + (i % 26));
            short_words.push(b" \t\n\x0b\x0c\r"[(i as usize) % 6]);
        }
        assert_word_scanner_matches(&short_words);

        // Long realistic path list (like Make variables).
        let paths = b"frameworks/base/docs/html/tv/adt-1/index.jd ".repeat(10);
        assert_word_scanner_matches(&paths);

        // Exact boundary words ending at 15, 16, 31, 32, 63, 64.
        for boundary in [15, 16, 17, 31, 32, 33, 63, 64, 65] {
            let mut buf = vec![b'a'; boundary];
            buf.push(b' ');
            buf.extend_from_slice(b"tail");
            assert_word_scanner_matches(&buf);

            let mut buf2 = vec![b' '; boundary];
            buf2.push(b'x');
            assert_word_scanner_matches(&buf2);
        }
    }
}
