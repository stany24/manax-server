//! Query strings, read and written: for the pages and the catalog, whose lists repeat a name (`tag=1&tag=2`).

/// The pairs of a query string, in order, a key as often as it is given: `+` is a space, `%XX` a byte.
pub fn pairs(query: &str) -> Vec<(String, String)> {
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            (decode(key), decode(value))
        })
        .collect()
}

fn decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => decoded.push(b' '),
            b'%' if index + 2 < bytes.len()
                && bytes[index + 1].is_ascii_hexdigit()
                && bytes[index + 2].is_ascii_hexdigit() =>
            {
                let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).unwrap_or("00");
                decoded.push(u8::from_str_radix(hex, 16).unwrap_or(b'?'));
                index += 2;
            }
            byte => decoded.push(byte),
        }
        index += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

/// Percent-encoded for a query value.
pub fn encode(text: &str) -> String {
    let mut encoded = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_query_gives_its_pairs_decoded_and_repeated() {
        assert_eq!(
            pairs("q=a+b%20c&tag=1&tag=2&empty=&flag&bad=%zz%4"),
            [
                ("q", "a b c"),
                ("tag", "1"),
                ("tag", "2"),
                ("empty", ""),
                ("flag", ""),
                ("bad", "%zz%4")
            ]
            .map(|(key, value)| (key.to_owned(), value.to_owned()))
        );
        assert_eq!(pairs("t=%C3%A9"), [("t".to_owned(), "é".to_owned())]);
        assert!(pairs("").is_empty());
    }

    #[test]
    fn a_query_value_is_percent_encoded() {
        assert_eq!(
            encode("/web/series?page=2&q=é"),
            "%2Fweb%2Fseries%3Fpage%3D2%26q%3D%C3%A9"
        );
        assert_eq!(encode("a-b_c.d~e"), "a-b_c.d~e");
    }
}
