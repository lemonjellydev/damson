use damson_core::{MAX_TEXT_BYTES, frame::Frame};
use std::io::{self, ErrorKind, Read, Write};

const ID: u128 = 0x0102_0304_0506_0708_090a_0b0c_0d0e_0f10;
const MESSAGE: &[u8] = &[
    1, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 0, 0, 0, 5, 32, 0xe7, 0x8c, 0xab, 10,
];
const RECEIPT: &[u8] = &[
    2, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 0, 0, 0, 0,
];

#[test]
fn decoder_keeps_partial_headers_and_payloads_without_replaying() {
    struct Intermittent<'a>(&'a [u8], bool);
    impl Read for Intermittent<'_> {
        fn read(&mut self, data: &mut [u8]) -> io::Result<usize> {
            self.1 = !self.1;
            if self.1 {
                return Err(ErrorKind::WouldBlock.into());
            }
            OneByte(&mut self.0).read(data)
        }
    }

    let frames = [
        Frame::read_from(&mut &MESSAGE[..]).unwrap(),
        Frame::File {
            id: ID,
            packet: damson_core::file::Packet::Chunk(vec![13; damson_core::file::CHUNK_BYTES]),
        },
        Frame::Message {
            id: ID,
            text: "x".repeat(MAX_TEXT_BYTES),
        },
        Frame::Receipt { id: ID },
    ];
    let mut bytes = Vec::new();
    for frame in &frames {
        frame.write_to(&mut bytes).unwrap();
    }
    let mut input = Intermittent(&bytes, false);
    let mut decoder = damson_core::frame::Decoder::default();
    let mut pauses = 0;
    for frame in frames {
        loop {
            match decoder.read(&mut input) {
                Err(e) if e.kind() == ErrorKind::WouldBlock => pauses += 1,
                result => {
                    assert!(result.unwrap() == frame);
                    break;
                }
            }
        }
    }
    assert!(input.0.is_empty());
    assert_eq!(pauses, bytes.len());
}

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
fn a_status_can_use_joiners_but_cannot_consist_of_joiners_alone() {
    use damson_core::frame::valid_status;
    assert!(valid_status("\u{1f9d1}\u{200d}\u{1f4bb}"));
    assert!(valid_status("\u{645}\u{6cc}\u{200c}\u{631}\u{648}\u{645}"));
    assert!(!valid_status("\u{200d} \u{200c}"));
}

#[test]
fn a_status_uses_no_message_id_and_preserves_the_next_frame() {
    for value in [
        String::new(),
        "Auf dem Weg".to_owned(),
        "\u{1f349}".repeat(128),
    ] {
        let mut bytes = Vec::new();
        let item = Frame::Status(value.clone());
        item.write_to(&mut bytes).unwrap();
        assert_eq!(bytes[0], 3);
        assert_eq!(bytes[1..17], [0; 16]);
        assert_eq!(&bytes[17..21], &(value.len() as u32).to_be_bytes());
        bytes.extend_from_slice(MESSAGE);
        let mut input = bytes.as_slice();
        assert!(Frame::read_from(&mut input).unwrap() == item);
        assert_eq!(input, MESSAGE);
    }
}

#[test]
fn status_rejects_bad_text_and_invalid_headers_before_dispatch() {
    let bad = "x".repeat(129);
    for value in [
        " leading",
        "trailing ",
        "a\nb",
        "a\u{202e}b",
        "a\u{2060}b",
        &bad,
    ] {
        let mut raw = Vec::new();
        assert_eq!(
            Frame::Status(value.into())
                .write_to(&mut raw)
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidInput
        );
        assert!(raw.is_empty());
        raw.push(3);
        raw.extend_from_slice(&0u128.to_be_bytes());
        raw.extend_from_slice(&(value.len() as u32).to_be_bytes());
        raw.extend_from_slice(value.as_bytes());
        assert_eq!(
            Frame::read_from(&mut raw.as_slice()).err().unwrap().kind(),
            ErrorKind::InvalidData
        );
    }
    let mut bytes = [0u8; 22];
    bytes[0] = 3;
    for (id, len) in [(0u128, 513u32), (5, 1), (u128::MAX, 0)] {
        bytes[1..17].copy_from_slice(&id.to_be_bytes());
        bytes[17..21].copy_from_slice(&len.to_be_bytes());
        let mut input = bytes.as_slice();
        assert_eq!(
            Frame::read_from(&mut input).err().unwrap().kind(),
            ErrorKind::InvalidData
        );
        assert_eq!(input.len(), 1);
    }
    bytes[1..17].fill(0);
    bytes[17..21].copy_from_slice(&1u32.to_be_bytes());
    bytes[21] = 0xff;
    assert!(Frame::read_from(&mut bytes.as_slice()).is_err());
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

fn file_frame(id: u128, packet: damson_core::file::Packet) -> Frame {
    Frame::File { id, packet }
}

#[test]
fn file_frames_have_distinct_kinds_and_exact_byte_counts() {
    use damson_core::file::{FileName, Packet::*};
    let mut offer = 17u64.to_be_bytes().to_vec();
    offer.extend_from_slice("猫.txt".as_bytes());
    for (kind, packet, body) in [
        (
            4,
            Offer {
                name: FileName::new("猫.txt").unwrap(),
                size: 17,
            },
            offer,
        ),
        (5, Accept, vec![]),
        (6, Chunk(vec![0, 255, 1]), vec![0, 255, 1]),
        (7, Progress(17), 17u64.to_be_bytes().to_vec()),
        (8, End([3; 32]), vec![3; 32]),
        (9, Cancel, vec![]),
        (10, Refuse, vec![]),
        (11, Saved, vec![]),
    ] {
        let frame = file_frame(ID, packet);
        let mut bytes = OneByte(Vec::new());
        frame.write_to(&mut bytes).unwrap();
        let mut expected = vec![kind];
        expected.extend_from_slice(&ID.to_be_bytes());
        expected.extend_from_slice(&(body.len() as u32).to_be_bytes());
        expected.extend_from_slice(&body);
        assert_eq!(bytes.0, expected);
        for n in 0..expected.len() {
            assert_eq!(
                Frame::read_from(&mut &expected[..n]).err().unwrap().kind(),
                ErrorKind::UnexpectedEof
            );
        }
        let mut split = OneByte(expected.as_slice());
        assert!(Frame::read_from(&mut split).unwrap() == frame);
        assert!(split.0.is_empty());
    }
}

#[test]
fn file_headers_are_checked_before_the_payload() {
    for (kind, len) in [
        (4, 8u32),
        (4, 258),
        (5, 1),
        (6, 0),
        (6, 16385),
        (7, 7),
        (7, 9),
        (8, 31),
        (8, 33),
        (9, 1),
        (10, 1),
        (11, 1),
        (12, 0),
        (6, u32::MAX),
    ] {
        let mut input = MESSAGE.to_vec();
        input[0] = kind;
        input[17..21].copy_from_slice(&len.to_be_bytes());
        let mut input = input.as_slice();
        assert_eq!(
            Frame::read_from(&mut input).err().unwrap().kind(),
            ErrorKind::InvalidData
        );
        assert_eq!(input, &MESSAGE[21..]);
    }
}

#[test]
fn invalid_file_content_cannot_be_sent_or_accepted() {
    use damson_core::file::{FileName, Packet::*};
    for packet in [
        Chunk(Vec::new()),
        Chunk(vec![1; 4097]),
        Chunk(vec![1; 16385]),
        Progress(0),
        Progress(u64::MAX),
        Offer {
            name: FileName::new("a").unwrap(),
            size: 100_000_001,
        },
    ] {
        let mut out = Vec::new();
        assert_eq!(
            file_frame(ID, packet)
                .write_to(&mut out)
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidInput
        );
        assert!(out.is_empty());
    }
    for (kind, size, name) in [
        (4, 0u64, b"../a".as_slice()),
        (4, 4, b"a\xff"),
        (4, 100_000_001, b"a"),
        (4, u64::MAX, b"b"),
        (7, 0, b""),
        (7, 100_000_001, b""),
    ] {
        let mut input = vec![kind];
        input.extend_from_slice(&ID.to_be_bytes());
        input.extend_from_slice(&(8 + name.len() as u32).to_be_bytes());
        input.extend_from_slice(&size.to_be_bytes());
        input.extend_from_slice(name);
        assert_eq!(
            Frame::read_from(&mut input.as_slice())
                .err()
                .unwrap()
                .kind(),
            ErrorKind::InvalidData
        );
    }
}

#[test]
fn screen_packets_bind_a_view_to_one_share_and_reject_invalid_lengths() {
    use damson_core::voice::{
        Packet, SAMPLES,
        screen::{PIECE_BYTES, Screen::*, View},
    };
    let view = View { share: 1, watch: 3 };
    let frame = |value| Frame::Call {
        id: ID,
        packet: Packet::Screen(value),
    };
    let piece = |last, size| Piece {
        view,
        last,
        bytes: vec![7; size],
    };
    for packet in [
        Offer {
            share: 1,
            audio: true,
        },
        Stop { share: 1 },
        Watch(view),
        Leave(view),
        Next(view),
        piece(false, PIECE_BYTES),
        piece(true, PIECE_BYTES),
        piece(true, 1),
        Sound(view, Box::new([-177; SAMPLES])),
        Got(view),
    ] {
        let expected = frame(packet);
        let mut bytes = vec![];
        expected.write_to(&mut bytes).unwrap();
        assert_eq!(bytes[0], 14);
        assert!(Frame::read_from(&mut bytes.as_slice()).unwrap() == expected);
        bytes.pop();
        assert!(Frame::read_from(&mut bytes.as_slice()).is_err());
    }
    for packet in [
        Watch(View { share: 1, watch: 0 }),
        Stop { share: 0 },
        piece(true, 0),
        piece(true, PIECE_BYTES + 1),
        piece(false, PIECE_BYTES - 1),
        piece(false, PIECE_BYTES + 1),
    ] {
        let mut bytes = vec![];
        assert!(frame(packet).write_to(&mut bytes).is_err());
        assert!(bytes.is_empty());
    }
    for payload in [
        &[0, 0, 0, 0, 1, 2][..],
        &[0, 0, 0, 0, 0, 1],
        &[1, 0, 0, 0, 1, 0],
        &[2, 0, 0, 0, 1, 0, 0, 0, 0],
        &[2, 0, 0, 0, 1, 0, 0, 0, 1, 1],
        &[5, 0, 0, 0, 1, 0, 0, 0, 1],
        &[5, 0, 0, 0, 1, 0, 0, 0, 1, 1],
        &[5, 0, 0, 0, 1, 0, 0, 0, 1, 0, 9],
        &[5, 0, 0, 0, 1, 0, 0, 0, 1, 2, 9],
        &[6, 0, 0, 0, 1, 0, 0, 0, 1, 1],
        &[7, 0, 0, 0, 1, 0, 0, 0, 1, 1],
        &[8, 0, 0, 0, 1, 0, 0, 0, 1],
    ] {
        let mut bytes = vec![14];
        bytes.extend_from_slice(&ID.to_be_bytes());
        bytes.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        bytes.extend_from_slice(payload);
        assert_eq!(
            Frame::read_from(&mut bytes.as_slice())
                .err()
                .unwrap()
                .kind(),
            ErrorKind::InvalidData
        );
    }
    let mut oversized = vec![14];
    oversized.extend_from_slice(&ID.to_be_bytes());
    oversized.extend_from_slice(&(10 + PIECE_BYTES as u32 + 1).to_be_bytes());
    assert_eq!(
        Frame::read_from(&mut oversized.as_slice())
            .err()
            .unwrap()
            .kind(),
        ErrorKind::InvalidData
    );
}
