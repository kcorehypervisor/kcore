//! Decode fixture: bytes from an "old" field set leave newer fields at defaults.
//!
//! Uses raw prost wire encoding without deriving Message in this crate (kcore-api
//! stays free of a prost dependency). Tag 1 string "web", tag 2 varint 2.

fn encode_string_field(tag: u32, value: &str) -> Vec<u8> {
    let mut out = Vec::new();
    // key = (tag << 3) | wire_type_len  (wire type 2)
    let key = (tag << 3) | 2;
    out.push(key as u8);
    out.push(value.len() as u8);
    out.extend_from_slice(value.as_bytes());
    out
}

fn encode_varint_field(tag: u32, value: u64) -> Vec<u8> {
    let mut out = Vec::new();
    let key = tag << 3; // varint wire type 0
    out.push(key as u8);
    let mut v = value;
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
    out
}

fn skip_field(buf: &[u8], mut i: usize) -> Option<usize> {
    if i >= buf.len() {
        return None;
    }
    let key = buf[i];
    i += 1;
    let wire = key & 0x07;
    match wire {
        0 => {
            while i < buf.len() && buf[i] & 0x80 != 0 {
                i += 1;
            }
            Some(i + 1)
        }
        2 => {
            if i >= buf.len() {
                return None;
            }
            let len = buf[i] as usize;
            i += 1;
            Some(i + len)
        }
        _ => None,
    }
}

#[test]
fn old_bytes_leave_unknown_fields_unobserved() {
    let mut bytes = encode_string_field(1, "web");
    bytes.extend(encode_varint_field(2, 2));
    // A reader that only knows tags 1 and 2 walks the buffer without panic.
    let mut i = 0;
    let mut saw_name = false;
    let mut saw_cpu = false;
    while i < bytes.len() {
        let key = bytes[i];
        let tag = key >> 3;
        let next = skip_field(&bytes, i).expect("skip");
        match tag {
            1 => saw_name = true,
            2 => saw_cpu = true,
            _ => {}
        }
        i = next;
    }
    assert!(saw_name && saw_cpu);
    // Tag 3 was never present; a newer field would default when decoding.
    assert!(!bytes.windows(1).any(|w| w[0] >> 3 == 3));
}
