//! Valid 512x512 PNG images padded to a chosen size.
//!
//! The pixels are a black 1-bit grayscale image whose zlib stream is a few
//! hundred bytes: one literal, then length-258 matches at distance 1 in a
//! single fixed-Huffman block. A private ancillary chunk (`quIp`) of seeded
//! bytes, placed after `IHDR` as decoders expect for unknown chunks, brings
//! the file to its size and makes every image distinct.

use super::rng::SplitMix64;

/// Width and height of every generated image.
pub const IMAGE_SIDE: u32 = 512;
const SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
/// A filter byte, then one bit per pixel.
const ROW_BYTES: usize = 1 + IMAGE_SIDE as usize / 8;
const RAW_BYTES: usize = ROW_BYTES * IMAGE_SIDE as usize;
/// Ancillary (lower-case first letter), private (lower-case second letter),
/// reserved bit clear (upper-case third letter), safe to copy.
const PADDING_TYPE: &[u8; 4] = b"quIp";
/// Length, type and CRC around each chunk's data.
const CHUNK_OVERHEAD: usize = 12;

/// The smallest file [`png`] can produce.
pub fn minimum_bytes() -> usize {
    SIGNATURE.len() + CHUNK_OVERHEAD * 4 + 13 + zlib_zeros().len()
}

/// A valid PNG of exactly `total_bytes` bytes.
///
/// # Panics
///
/// If `total_bytes` is below [`minimum_bytes`].
pub fn png(total_bytes: usize, rng: &mut SplitMix64) -> Vec<u8> {
    let idat = zlib_zeros();
    let minimum = minimum_bytes();
    assert!(
        total_bytes >= minimum,
        "a PNG needs at least {minimum} bytes"
    );
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&IMAGE_SIDE.to_be_bytes());
    ihdr.extend_from_slice(&IMAGE_SIDE.to_be_bytes());
    // Bit depth 1, grayscale, deflate, adaptive filtering, no interlace.
    ihdr.extend_from_slice(&[1, 0, 0, 0, 0]);
    let mut padding = vec![0; total_bytes - minimum];
    rng.fill(&mut padding);
    let mut file = Vec::with_capacity(total_bytes);
    file.extend_from_slice(SIGNATURE);
    chunk(&mut file, b"IHDR", &ihdr);
    chunk(&mut file, PADDING_TYPE, &padding);
    chunk(&mut file, b"IDAT", &idat);
    chunk(&mut file, b"IEND", &[]);
    debug_assert_eq!(file.len(), total_bytes);
    file
}

fn chunk(file: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    let length = u32::try_from(data.len()).expect("PNG chunk below 2 GiB");
    file.extend_from_slice(&length.to_be_bytes());
    let start = file.len();
    file.extend_from_slice(kind);
    file.extend_from_slice(data);
    let crc = crc32(&file[start..]);
    file.extend_from_slice(&crc.to_be_bytes());
}

/// A zlib stream of `RAW_BYTES` zero bytes.
fn zlib_zeros() -> Vec<u8> {
    // Deflate method, 32 KiB window; the check bits make the header a
    // multiple of 31 with no preset dictionary.
    let mut stream = vec![0x78, 0x01];
    let mut bits = BitWriter::default();
    bits.put(1, 1); // final block
    bits.put(1, 2); // fixed Huffman codes
    // Literal 0 has the 8-bit code 0x30 + 0.
    bits.put_code(0x30, 8);
    let mut remaining = RAW_BYTES - 1;
    while remaining >= 258 {
        // Length 258 is symbol 285 (8-bit code 0xc0 + 5) with no extra bits;
        // distance 1 is distance code 0 (5 bits) with no extra bits.
        bits.put_code(0xc5, 8);
        bits.put_code(0, 5);
        remaining -= 258;
    }
    for _ in 0..remaining {
        bits.put_code(0x30, 8);
    }
    // End of block is symbol 256, the 7-bit code 0.
    bits.put_code(0, 7);
    stream.extend_from_slice(&bits.finish());
    stream.extend_from_slice(&adler32(&[0; RAW_BYTES]).to_be_bytes());
    stream
}

/// Packs bits least significant first, as deflate requires.
#[derive(Default)]
struct BitWriter {
    bytes: Vec<u8>,
    buffer: u32,
    count: u32,
}

impl BitWriter {
    fn put(&mut self, value: u32, bits: u32) {
        self.buffer |= value << self.count;
        self.count += bits;
        while self.count >= 8 {
            self.bytes.push(self.buffer as u8);
            self.buffer >>= 8;
            self.count -= 8;
        }
    }

    /// Huffman codes are written most significant bit first.
    fn put_code(&mut self, code: u32, bits: u32) {
        let reversed = code.reverse_bits() >> (32 - bits);
        self.put(reversed, bits);
    }

    fn finish(mut self) -> Vec<u8> {
        if self.count > 0 {
            self.bytes.push(self.buffer as u8);
        }
        self.bytes
    }
}

const CRC_TABLE: [u32; 256] = crc_table();

const fn crc_table() -> [u32; 256] {
    let mut table = [0; 256];
    let mut index = 0;
    while index < 256 {
        let mut value = index as u32;
        let mut bit = 0;
        while bit < 8 {
            value = if value & 1 == 1 {
                0xedb8_8320 ^ (value >> 1)
            } else {
                value >> 1
            };
            bit += 1;
        }
        table[index] = value;
        index += 1;
    }
    table
}

/// CRC-32 (ISO 3309), as PNG chunks use.
pub(crate) fn crc32(bytes: &[u8]) -> u32 {
    !bytes.iter().fold(!0_u32, |crc, &byte| {
        CRC_TABLE[((crc ^ u32::from(byte)) & 0xff) as usize] ^ (crc >> 8)
    })
}

pub(crate) fn adler32(bytes: &[u8]) -> u32 {
    const MODULUS: u32 = 65_521;
    let (mut low, mut high) = (1_u32, 0_u32);
    for chunk in bytes.chunks(5_552) {
        for &byte in chunk {
            low += u32::from(byte);
            high += low;
        }
        low %= MODULUS;
        high %= MODULUS;
    }
    (high << 16) | low
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn checksums_match_reference_values() {
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
        assert_eq!(adler32(b"Wikipedia"), 0x11e6_0398);
        assert_eq!(adler32(&[]), 1);
    }

    #[test]
    fn images_have_their_size_dimensions_and_type() {
        let mut rng = SplitMix64::new(9);
        for size in [minimum_bytes(), 10_000, 200_000] {
            let image = png(size, &mut rng);
            assert_eq!(image.len(), size);
            assert_eq!(quip_types::image_media_type(&image), Some("image/png"));
            let dimensions =
                quip_models::vision::read_image_dimensions(Cursor::new(&image)).unwrap();
            assert_eq!((dimensions.width, dimensions.height), (512, 512));
        }
        assert_ne!(png(10_000, &mut rng), png(10_000, &mut rng));
    }

    #[test]
    fn chunks_are_well_formed_and_the_pixels_inflate() {
        let image = png(12_345, &mut SplitMix64::new(1));
        let mut at = SIGNATURE.len();
        let mut kinds = Vec::new();
        let mut idat = Vec::new();
        while at < image.len() {
            let length = u32::from_be_bytes(image[at..at + 4].try_into().unwrap()) as usize;
            let body = &image[at + 4..at + 8 + length];
            let crc =
                u32::from_be_bytes(image[at + 8 + length..at + 12 + length].try_into().unwrap());
            assert_eq!(crc32(body), crc);
            kinds.push(String::from_utf8(body[..4].to_vec()).unwrap());
            if &body[..4] == b"IDAT" {
                idat.extend_from_slice(&body[4..]);
            }
            at += 12 + length;
        }
        assert_eq!(at, image.len());
        assert_eq!(kinds, ["IHDR", "quIp", "IDAT", "IEND"]);
        assert_eq!(inflate_zlib(&idat), vec![0; RAW_BYTES]);
    }

    /// A zlib reader for stored and fixed-Huffman blocks, written from RFC
    /// 1950 and 1951 independently of the encoder above.
    fn inflate_zlib(stream: &[u8]) -> Vec<u8> {
        assert_eq!(stream[0] & 0x0f, 8, "deflate method");
        assert_eq!((u32::from(stream[0]) << 8 | u32::from(stream[1])) % 31, 0);
        assert_eq!(stream[1] & 0x20, 0, "no preset dictionary");
        let body = &stream[2..stream.len() - 4];
        let mut reader = BitReader {
            bytes: body,
            position: 0,
        };
        let mut output = Vec::new();
        loop {
            let last = reader.bits(1) == 1;
            match reader.bits(2) {
                0 => {
                    reader.position = reader.position.div_ceil(8) * 8;
                    let length = reader.bits(16) as usize;
                    assert_eq!(reader.bits(16) as usize, !length & 0xffff);
                    for _ in 0..length {
                        output.push(reader.bits(8) as u8);
                    }
                }
                1 => loop {
                    let symbol = fixed_literal(&mut reader);
                    if symbol < 256 {
                        output.push(symbol as u8);
                    } else if symbol == 256 {
                        break;
                    } else {
                        let length = length_value(symbol, &mut reader);
                        let code = reader.code(5);
                        let distance = distance_value(code, &mut reader);
                        for _ in 0..length {
                            output.push(output[output.len() - distance]);
                        }
                    }
                },
                other => panic!("unsupported block type {other}"),
            }
            if last {
                break;
            }
        }
        assert_eq!(
            adler32(&output).to_be_bytes(),
            stream[stream.len() - 4..],
            "zlib checksum"
        );
        output
    }

    struct BitReader<'a> {
        bytes: &'a [u8],
        position: usize,
    }

    impl BitReader<'_> {
        fn bit(&mut self) -> u32 {
            let bit = (self.bytes[self.position / 8] >> (self.position % 8)) & 1;
            self.position += 1;
            u32::from(bit)
        }

        /// A value stored least significant bit first.
        fn bits(&mut self, count: u32) -> u32 {
            (0..count).fold(0, |value, index| value | self.bit() << index)
        }

        /// A Huffman code stored most significant bit first.
        fn code(&mut self, count: u32) -> u32 {
            (0..count).fold(0, |value, _| value << 1 | self.bit())
        }
    }

    fn fixed_literal(reader: &mut BitReader) -> u32 {
        let mut code = reader.code(7);
        if code <= 0b001_0111 {
            return 256 + code;
        }
        code = code << 1 | reader.bit();
        match code {
            0x30..=0xbf => code - 0x30,
            0xc0..=0xc7 => 280 + code - 0xc0,
            _ => {
                code = code << 1 | reader.bit();
                assert!((0x190..=0x1ff).contains(&code), "invalid fixed code");
                144 + code - 0x190
            }
        }
    }

    fn length_value(symbol: u32, reader: &mut BitReader) -> usize {
        const BASE: [u32; 29] = [
            3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99,
            115, 131, 163, 195, 227, 258,
        ];
        const EXTRA: [u32; 29] = [
            0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
        ];
        let index = (symbol - 257) as usize;
        (BASE[index] + reader.bits(EXTRA[index])) as usize
    }

    fn distance_value(code: u32, reader: &mut BitReader) -> usize {
        const BASE: [u32; 30] = [
            1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025,
            1537, 2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
        ];
        let extra = if code < 4 { 0 } else { code / 2 - 1 };
        (BASE[code as usize] + reader.bits(extra)) as usize
    }
}
