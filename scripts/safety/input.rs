//! Local, deterministic codec and validation checks. No sockets or C calls.
use localnfs_server::{
    rpc::{parse_rpc_call, MAX_RECORD, MSG_CALL, NFS_PROGRAM, NFS_V4, RPC_VERSION},
    xdr::{XdrError, XdrReader, XdrWriter},
};
use localnfs_vfs::{validate_name, VfsError};

const CASES: usize = if cfg!(miri) { 16 } else { 4096 };
const SEED: u64 = 0x4e46_5334_5844_5201;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 32) as u32
    }
}

#[test]
fn seeded_round_trips_preserve_boundaries() {
    let mut rng = Rng(SEED);
    for i in 0..CASES {
        let len = if i < 8 { i } else { rng.next() as usize % 257 };
        let bytes: Vec<_> = (0..len).map(|_| rng.next() as u8).collect();
        let signed = i64::from(rng.next()) << 32 | i64::from(rng.next());
        let text = String::from_utf8_lossy(&bytes);
        let mut words: Vec<_> = (0..i % 65).map(|_| rng.next()).collect();
        if i % 2 == 0 {
            words.iter_mut().rev().take(3).for_each(|n| *n = 0);
        }
        let mut w = XdrWriter::new();
        w.write_opaque(&bytes);
        let padded = len.next_multiple_of(4);
        assert_eq!(&w.as_slice()[..4], &(len as u32).to_be_bytes());
        assert_eq!(w.as_slice().len(), 4 + padded);
        assert!(w.as_slice()[4 + len..].iter().all(|b| *b == 0));
        w.write_i64(signed);
        w.write_string(&text);
        w.write_bitmap(&words);
        w.write_u32(0xdead_beef);
        let mut r = XdrReader::new(w.as_slice());
        assert_eq!(r.read_opaque().unwrap(), bytes, "case {i}");
        assert_eq!(r.read_i64().unwrap(), signed);
        assert_eq!(r.read_string().unwrap(), text);
        while words.last() == Some(&0) {
            words.pop();
        }
        assert_eq!(r.read_bitmap().unwrap(), words);
        assert_eq!(r.read_u32().unwrap(), 0xdead_beef);
        assert_eq!(r.remaining(), 0);

        // A random prefix must never decode the entire first field, even
        // when the only missing bytes are alignment padding.
        let cut = rng.next() as usize % (4 + padded);
        let mut short = XdrReader::new(&w.as_slice()[..cut]);
        assert!(matches!(short.read_opaque(), Err(XdrError::UnexpectedEof)));
    }
}

#[test]
fn seeded_lengths_and_arbitrary_bytes_have_bounded_results() {
    let mut rng = Rng(SEED ^ 0x02);
    for i in 0..CASES {
        let len = rng.next() as usize % 257;
        let mut frame: Vec<_> = (0..len).map(|_| rng.next() as u8).collect();
        if len >= 4 && i % 2 == 0 {
            frame[..4].copy_from_slice(&(rng.next() % 260).to_be_bytes());
        }
        let mut r = XdrReader::new(&frame);
        let value = r.read_opaque();
        if len < 4 {
            assert!(matches!(value, Err(XdrError::UnexpectedEof)));
            continue;
        }
        let n = u32::from_be_bytes(frame[..4].try_into().unwrap()) as usize;
        if n > MAX_RECORD {
            assert!(matches!(value, Err(XdrError::LengthTooLarge(x)) if x == n));
        } else if n.next_multiple_of(4) > len - 4 {
            assert!(matches!(value, Err(XdrError::UnexpectedEof)));
        } else {
            assert_eq!(value.unwrap(), &frame[4..4 + n], "case {i}");
            assert_eq!(r.remaining(), len - 4 - n.next_multiple_of(4));
        }
        let bitmap = XdrReader::new(&frame).read_bitmap();
        assert_eq!(bitmap.is_ok(), n <= 64 && n <= (len - 4) / 4, "case {i}");
        if let Ok(words) = bitmap {
            assert_eq!(words.len(), n);
        }
        let _ = parse_rpc_call(&mut XdrReader::new(&frame));
    }
}

#[test]
fn exact_limits_and_bad_utf8() {
    let mut r = XdrReader::new(&[0; 4]);
    for n in [usize::MAX, usize::MAX - 1, usize::MAX - 2] {
        assert!(matches!(r.read_fixed_opaque(n), Err(XdrError::LengthTooLarge(x)) if x == n));
        assert_eq!(r.remaining(), 4);
    }
    for n in [MAX_RECORD, MAX_RECORD + 1, u32::MAX as usize] {
        let bytes = (n as u32).to_be_bytes();
        let value = XdrReader::new(&bytes).read_opaque();
        if n == MAX_RECORD {
            assert!(matches!(value, Err(XdrError::UnexpectedEof)));
        } else {
            assert!(matches!(value, Err(XdrError::LengthTooLarge(x)) if x == n));
        }
    }
    for n in [64, 65] {
        let mut w = XdrWriter::new();
        w.write_bitmap(&vec![1; n]);
        let result = XdrReader::new(w.as_slice()).read_bitmap();
        assert_eq!(result.is_ok(), n == 64);
    }
    let mut w = XdrWriter::new();
    w.write_opaque(&[0xff, 0x80]);
    assert!(matches!(
        XdrReader::new(w.as_slice()).read_string(),
        Err(XdrError::InvalidUtf8)
    ));
}

#[test]
fn rpc_headers_require_complete_bounded_fields() {
    // Encode local in-memory records. The parser must reject truncated
    // fields and inconsistent group counts before returning a user ID.
    for (host, declared, actual, valid) in [
        (0, 0, 0, true),
        (255, 16, 16, true),
        (256, 0, 0, false),
        (1, 17, 17, false),
        (1, 2, 1, false),
        (1, 1, 2, false),
    ] {
        let mut body = XdrWriter::new();
        body.write_u32(0);
        body.write_opaque(&vec![b'a'; host]);
        for field in [501, 20, declared] {
            body.write_u32(field);
        }
        for group in 0..actual {
            body.write_u32(group);
        }
        let mut w = XdrWriter::new();
        for field in [42, MSG_CALL, RPC_VERSION, NFS_PROGRAM, NFS_V4, 1, 1] {
            w.write_u32(field);
        }
        w.write_opaque(body.as_slice());
        w.write_u32(0);
        w.write_opaque(&[]);
        let bytes = w.as_slice();
        let mut r = XdrReader::new(bytes);
        let result = parse_rpc_call(&mut r);
        assert_eq!(result.is_ok(), valid);
        if valid {
            assert_eq!(result.unwrap().uid, Some(501));
            assert_eq!(r.remaining(), 0);
            for cut in 0..bytes.len() {
                assert!(parse_rpc_call(&mut XdrReader::new(&bytes[..cut])).is_err());
            }
        }
    }
}

#[test]
fn seeded_component_checks_count_utf16_units() {
    let check = |s: &str| {
        let units: usize = s.chars().map(char::len_utf16).sum();
        let expected = if matches!(s, "" | "." | "..") || s.bytes().any(|b| b == b'/' || b == 0) {
            Err(VfsError::InvalidArgument)
        } else if units > 255 {
            Err(VfsError::NameTooLong)
        } else {
            Ok(())
        };
        assert_eq!(validate_name(s), expected, "{s:?}");
    };
    for s in ["", ".", "..", "a/b", "a\0b", "a..", "冬e\u{301}"] {
        check(s);
    }
    for n in 254..=257 {
        check(&"x".repeat(n));
        check(&format!("{}{}", "🌱".repeat(n / 2), "a".repeat(n % 2)));
    }
    let mut rng = Rng(SEED ^ 0x03);
    let letters = ['z', '.', '林', 'é', '\u{301}', '🍂'];
    for i in 0..CASES {
        let mut s: String = (0..rng.next() % 270)
            .map(|_| letters[rng.next() as usize % letters.len()])
            .collect();
        match i % 4 {
            0 => s.push('/'),
            1 => s.push('\0'),
            _ => (),
        }
        check(&s);
    }
}
