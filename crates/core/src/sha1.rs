//! 最小 SHA-1 实现：上游 mdadm 只用它把 homehost 混进 0.90 超级块的 UUID
//! （super0.c 用 `memcmp(&sb->set_uuid2, sha1_buffer(homehost, ...), 8)` 判断
//! “local to host”），为此引入外部依赖不划算，就地实现一份定长输出的摘要。

pub const DIGEST_BYTES: usize = 20;

/// 计算 SHA-1，返回 20 字节大端序摘要，与上游 sha1_buffer() 的内存布局一致。
pub fn sha1(message: &[u8]) -> [u8; DIGEST_BYTES] {
    let mut state = [
        0x6745_2301u32,
        0xEFCD_AB89,
        0x98BADCFE,
        0x10325476,
        0xC3D2E1F0,
    ];
    let bit_len = (message.len() as u64).wrapping_mul(8);

    // 先把完整的 64 字节分组跑完，剩余不足一个分组的字节连同 padding 单独成块。
    let full = message.len() / 64;
    for index in 0..full {
        compress(&mut state, &message[index * 64..index * 64 + 64]);
    }
    let tail = &message[full * 64..];
    // padding 需要 1 字节 0x80 加 8 字节长度，塞不进当前分组时还得再加一个分组。
    let extra = if tail.len() >= 56 { 128 } else { 64 };
    let mut block = vec![0u8; extra];
    block[..tail.len()].copy_from_slice(tail);
    block[tail.len()] = 0x80;
    block[extra - 8..].copy_from_slice(&bit_len.to_be_bytes());
    for chunk in block.chunks(64) {
        compress(&mut state, chunk);
    }

    let mut digest = [0u8; DIGEST_BYTES];
    for (index, word) in state.iter().enumerate() {
        digest[index * 4..index * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    digest
}

fn compress(state: &mut [u32; 5], block: &[u8]) {
    let mut words = [0u32; 80];
    for index in 0..16 {
        words[index] = u32::from_be_bytes([
            block[index * 4],
            block[index * 4 + 1],
            block[index * 4 + 2],
            block[index * 4 + 3],
        ]);
    }
    for index in 16..80 {
        words[index] =
            (words[index - 3] ^ words[index - 8] ^ words[index - 14] ^ words[index - 16])
                .rotate_left(1);
    }

    let [mut a, mut b, mut c, mut d, mut e] = *state;
    for (index, word) in words.iter().enumerate() {
        let (f, k) = match index {
            0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
            20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
            40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
            _ => (b ^ c ^ d, 0xCA62_C1D6),
        };
        let temp = a
            .rotate_left(5)
            .wrapping_add(f)
            .wrapping_add(e)
            .wrapping_add(k)
            .wrapping_add(*word);
        e = d;
        d = c;
        c = b.rotate_left(30);
        b = a;
        a = temp;
    }

    state[0] = state[0].wrapping_add(a);
    state[1] = state[1].wrapping_add(b);
    state[2] = state[2].wrapping_add(c);
    state[3] = state[3].wrapping_add(d);
    state[4] = state[4].wrapping_add(e);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(digest: &[u8]) -> String {
        digest.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    #[test]
    fn matches_known_vectors() {
        assert_eq!(
            hex(&sha1(b"abc")),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        assert_eq!(hex(&sha1(b"")), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        // 56 字节：padding 放不下，必须多出一个分组。
        assert_eq!(
            hex(&sha1(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "84983e441c3bd26ebaae4aa1f95129e5e54670f1"
        );
        // 80 字节：整除后余 16 字节，同样要覆盖“尾块 + padding”路径。
        let eighty = b"1234567890".repeat(8);
        assert_eq!(
            hex(&sha1(&eighty)),
            "50abf5706a150990a08b2c5ea40fa0e585554732"
        );
        // homehost 实际取值，用于 0.90 的 “local to host” 判定。
        assert_eq!(
            hex(&sha1(b"raidman-native")),
            "b56fa33891f70fd8e30166290e50107f2b3f2272"
        );
    }
}
