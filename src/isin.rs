//! Pure ISIN canonicalization and checksum validation shared across commands.

pub(crate) fn normalize(raw: &str) -> Option<String> {
    let canonical = raw.trim().to_ascii_uppercase();
    is_valid_isin(&canonical).then_some(canonical)
}

fn is_valid_isin(isin: &str) -> bool {
    let bytes = isin.as_bytes();
    if bytes.len() != 12
        || !bytes[..2].iter().all(u8::is_ascii_alphabetic)
        || !bytes[2..11].iter().all(u8::is_ascii_alphanumeric)
        || !bytes[11].is_ascii_digit()
    {
        return false;
    }

    let mut expanded = String::with_capacity(24);
    for byte in isin.bytes() {
        match byte {
            b'0'..=b'9' => expanded.push(char::from(byte)),
            b'A'..=b'Z' => expanded.push_str((u16::from(byte - b'A') + 10).to_string().as_str()),
            b'a'..=b'z' => expanded.push_str((u16::from(byte - b'a') + 10).to_string().as_str()),
            _ => return false,
        }
    }

    let mut sum = 0_u32;
    let mut should_double = false;
    for byte in expanded.bytes().rev() {
        let mut digit = u32::from(byte - b'0');
        if should_double {
            digit *= 2;
            if digit > 9 {
                digit = (digit / 10) + (digit % 10);
            }
        }
        sum += digit;
        should_double = !should_double;
    }

    sum.is_multiple_of(10)
}
