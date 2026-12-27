const POLY: u32 = 0x82_F6_3B_78;

const CRC_TABLES: [[u32; 256]; 8] = build_tables();

const fn build_tables() -> [[u32; 256]; 8] {
    let mut tables = [[0_u32; 256]; 8];

    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            if crc & 1 == 0 {
                crc >>= 1;
            } else {
                crc = (crc >> 1) ^ POLY;
            }
            bit += 1;
        }
        tables[0][i] = crc;
        i += 1;
    }

    let mut t = 1;
    while t < 8 {
        let mut i = 0;
        while i < 256 {
            let prev = tables[t - 1][i];
            tables[t][i] = (prev >> 8) ^ tables[0][(prev & 0xff) as usize];
            i += 1;
        }
        t += 1;
    }

    tables
}

/// Simple CRC 32 ISCSI/Castagnoli implementation using slicing-by-8.
/// This code is based on the SW fallback of <https://github.com/zowens/crc32c>.
pub struct Crc32;

impl Crc32 {
    pub fn new() -> Self {
        Self
    }

    pub fn calculate(&self, data: &[u8]) -> u32 {
        let mut crc = !0_u32;
        let (chunks, mut rem) = data.as_chunks::<8>();

        for &[b0, b1, b2, b3, b4, b5, b6, b7] in chunks {
            let low = crc ^ u32::from_le_bytes([b0, b1, b2, b3]);
            let t_high = (CRC_TABLES[3][b4 as usize] ^ CRC_TABLES[2][b5 as usize])
                ^ (CRC_TABLES[1][b6 as usize] ^ CRC_TABLES[0][b7 as usize]);
            let t_low = (CRC_TABLES[7][(low & 0xff) as usize]
                ^ CRC_TABLES[6][((low >> 8) & 0xff) as usize])
                ^ (CRC_TABLES[5][((low >> 16) & 0xff) as usize]
                    ^ CRC_TABLES[4][(low >> 24) as usize]);
            crc = t_low ^ t_high;
        }

        if let [b0, b1, b2, b3, rest @ ..] = rem {
            let word = crc ^ u32::from_le_bytes([*b0, *b1, *b2, *b3]);
            crc = (CRC_TABLES[3][(word & 0xff) as usize]
                ^ CRC_TABLES[2][((word >> 8) & 0xff) as usize])
                ^ (CRC_TABLES[1][((word >> 16) & 0xff) as usize]
                    ^ CRC_TABLES[0][(word >> 24) as usize]);
            rem = rest;
        }

        for &byte in rem {
            crc = CRC_TABLES[0][((crc ^ u32::from(byte)) & 0xff) as usize] ^ (crc >> 8);
        }

        !crc
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference_crc32c(data: &[u8]) -> u32 {
        let mut table = [0_u32; 256];
        for (i, slot) in table.iter_mut().enumerate() {
            let mut val = i as u32;
            for _ in 0..8 {
                if val & 1 == 0 {
                    val >>= 1;
                } else {
                    val = (val >> 1) ^ POLY;
                }
            }
            *slot = val;
        }
        !data.iter().fold(!0_u32, |sum, &next| {
            let index = (sum ^ next as u32) as u8;
            table[index as usize] ^ (sum >> 8)
        })
    }

    #[test]
    fn empty() {
        let data = [0_u8; 0];
        let crc = Crc32::new();
        let sum = crc.calculate(&data);
        assert_eq!(sum, 0);
    }

    #[test]
    fn single_u64() {
        let data = [123_u8; 8];
        let crc = Crc32::new();
        let sum = crc.calculate(&data);
        assert_eq!(sum, 3786498929);
    }

    #[test]
    fn full_page() {
        let mut data = [0_u8; 1024];
        for (i, slot) in data.iter_mut().enumerate() {
            *slot = (i % 256) as u8;
        }
        let crc = Crc32::new();
        let sum = crc.calculate(&data);
        assert_eq!(sum, 752840335);
    }

    #[test]
    fn standard_check_vector() {
        let crc = Crc32::new();
        assert_eq!(crc.calculate(b"123456789"), 0xE306_9283);
    }

    #[test]
    fn parity_lengths_0_to_64() {
        let crc = Crc32::new();
        let mut buf = [0_u8; 64];
        for (i, slot) in buf.iter_mut().enumerate() {
            *slot = ((i * 73 + 19) & 0xff) as u8;
        }
        for len in 0..=64 {
            let slice = &buf[..len];
            assert_eq!(
                crc.calculate(slice),
                reference_crc32c(slice),
                "mismatch at len {len}"
            );
        }
    }

    #[test]
    fn parity_page_sizes_and_unaligned_slices() {
        let crc = Crc32::new();
        let mut buf = vec![0_u8; 4128];
        let mut state: u32 = 0x1234_5678;
        for slot in &mut buf {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            *slot = (state >> 24) as u8;
        }

        for &len in &[1020_usize, 1024, 4092, 4096] {
            for offset in 0..8 {
                let slice = &buf[offset..offset + len];
                assert_eq!(
                    crc.calculate(slice),
                    reference_crc32c(slice),
                    "mismatch at len {len}, offset {offset}"
                );
            }
        }
    }
}
