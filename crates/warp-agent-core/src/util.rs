//! Small pure helpers the harness transports share with the app's view model.

/// Decode a standard base64 payload, ignoring `=` padding and line breaks.
pub fn decode_base64(input: &str) -> Option<Vec<u8>> {
    const INVALID: u8 = 255;
    fn table() -> [u8; 256] {
        let mut t = [INVALID; 256];
        let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        for (i, &c) in alphabet.iter().enumerate() {
            t[c as usize] = i as u8;
        }
        t
    }
    let table = table();
    let mut out = Vec::with_capacity(input.len() / 4 * 3);
    let mut acc: u32 = 0;
    let mut bits = 0;
    for &c in input.as_bytes() {
        if c == b'=' || c == b'\n' || c == b'\r' {
            continue;
        }
        let v = table[c as usize];
        if v == INVALID {
            return None;
        }
        acc = (acc << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

/// Effort rank for the variant names opencode serves (models.dev tiers):
/// minimal/none < low < medium < high < xhigh < max; unknown names rank below
/// everything. Ties break toward the later list entry (the list is sorted).
pub fn variant_rank(v: &str) -> i32 {
    match v.to_lowercase().as_str() {
        "off" | "minimal" | "none" => 0,
        "low" => 1,
        "medium" | "mid" => 2,
        "high" => 3,
        "xhigh" => 4,
        "max" => 5,
        _ => -1,
    }
}
