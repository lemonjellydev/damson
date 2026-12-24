use damson_core::{MAX_TEXT_BYTES, frame::Frame};
use std::io::{self, ErrorKind, Read, Write};

const ID: u128 = 0x0102_0304_0506_0708_090a_0b0c_0d0e_0f10;
const MESSAGE: &[u8] = &[
    1, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 0, 0, 0, 5, 32, 0xe7, 0x8c, 0xab, 10,
];
const RECEIPT: &[u8] = &[
    2, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 0, 0, 0, 0,
];

struct OneByte<T>(T);

impl<T: Read> Read for OneByte<T> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let end = buf.len().min(1);
        self.0.read(&mut buf[..end])
    }
}

impl<T: Write> Write for OneByte<T> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(&buf[..buf.len().min(1)])
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

#[test]
fn format_is_independent_of_stream_chunking() {
    let message = Frame::Message {
        id: ID,
        text: " 猫\n".into(),
    };
    let receipt = Frame::Receipt { id: ID };
    let mut bytes = OneByte(Vec::new());
    message.write_to(&mut bytes).unwrap();
    receipt.write_to(&mut bytes).unwrap();
    assert_eq!(bytes.0, [MESSAGE, RECEIPT].concat());

    let mut input = bytes.0.as_slice();
    assert!(Frame::read_from(&mut input).unwrap() == message);
    assert!(Frame::read_from(&mut input).unwrap() == receipt);
    assert!(input.is_empty());

    let mut split = OneByte(bytes.0.as_slice());
    assert!(Frame::read_from(&mut split).unwrap() == message);
    assert!(Frame::read_from(&mut split).unwrap() == receipt);
    assert!(split.0.is_empty());
}

#[test]
fn reject_every_truncated_prefix_and_propagate_write_failure() {
    for frame in [MESSAGE, RECEIPT] {
        let valid = Frame::read_from(&mut &frame[..]).unwrap();
        for end in 0..frame.len() {
            let error = Frame::read_from(&mut &frame[..end]).err().unwrap();
            assert_eq!(error.kind(), ErrorKind::UnexpectedEof);
            let mut short = vec![0; end];
            let error = valid.write_to(&mut short.as_mut_slice()).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::WriteZero);
        }
    }
}

#[test]
fn reject_unknown_kinds_and_bad_lengths_without_touching_the_body() {
    for (kind, len) in [
        (0, 1u32),
        (3, 1),
        (255, 0),
        (1, 0),
        (1, 65537),
        (1, u32::MAX),
        (2, 1),
    ] {
        let mut bytes = MESSAGE.to_vec();
        bytes[0] = kind;
        bytes[17..21].copy_from_slice(&len.to_be_bytes());
        let mut input = bytes.as_slice();
        let error = Frame::read_from(&mut input).err().unwrap();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
        assert_eq!(input, &MESSAGE[21..]);
    }
}

#[test]
fn reject_bad_text_without_sending_a_partial_header() {
    for body in [b"     ", b"test\xff", b"\xe2\x80\x83\r\n"] {
        let mut bytes = MESSAGE.to_vec();
        bytes[21..].copy_from_slice(body);
        let error = Frame::read_from(&mut bytes.as_slice()).err().unwrap();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
    }
    for text in [String::new(), " \n".into(), "x".repeat(MAX_TEXT_BYTES + 1)] {
        let mut bytes = Vec::new();
        let error = Frame::Message { id: ID, text }
            .write_to(&mut bytes)
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidInput);
        assert!(bytes.is_empty());
    }
}

#[test]
fn full_size_is_a_byte_limit() {
    let original = Frame::Message {
        id: u128::MAX,
        text: "é".repeat(32768),
    };
    let mut bytes = Vec::new();
    original.write_to(&mut bytes).unwrap();
    assert_eq!(&bytes[17..21], &[0, 1, 0, 0]);
    assert!(Frame::read_from(&mut bytes.as_slice()).unwrap() == original);
}
