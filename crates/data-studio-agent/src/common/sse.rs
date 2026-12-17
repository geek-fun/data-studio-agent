/// Find the earliest SSE block delimiter (`\n\n` or `\r\n\r\n`) and its byte length.
fn find_block_delimiter(buf: &[u8]) -> Option<(usize, usize)> {
    let lf = buf.windows(2).position(|w| w == b"\n\n").map(|p| (p, 2));
    let crlf = buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| (p, 4));
    match (lf, crlf) {
        (Some(a), Some(b)) => Some(if a.0 <= b.0 { a } else { b }),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

/// Drain complete SSE event blocks from a byte buffer.
///
/// Network chunks from `bytes_stream()` may split a multi-byte UTF-8 sequence
/// mid-character, so decoding per chunk corrupts the stream (each orphaned byte
/// becomes U+FFFD). Blocks terminated by `\n\n` or `\r\n\r\n` can never end
/// inside a multi-byte char (`0x0A`/`0x0D` are ASCII and never appear in UTF-8
/// continuation bytes), so decoding only complete blocks is always lossless.
///
/// Returns `false` when a block consumer requests to stop, `true` when the
/// buffer holds no more complete blocks.
pub fn drain_event_blocks(buf: &mut Vec<u8>, mut on_block: impl FnMut(&str) -> bool) -> bool {
    loop {
        let Some((pos, delim_len)) = find_block_delimiter(buf) else {
            return true;
        };
        let block: String = String::from_utf8_lossy(&buf[..pos]).into_owned();
        buf.drain(..pos + delim_len);
        if !on_block(&block) {
            return false;
        }
    }
}

/// Flush any non-empty trailing SSE block left in the buffer at stream EOF
/// (when a server closes the stream without a final blank line).
pub fn flush_trailing_block(buf: &mut Vec<u8>, mut on_block: impl FnMut(&str) -> bool) -> bool {
    if buf.is_empty() {
        return true;
    }
    let block: String = String::from_utf8_lossy(buf).into_owned();
    buf.clear();
    if block.trim().is_empty() {
        return true;
    }
    on_block(&block)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_blocks_split_across_chunks_preserve_multibyte_chars() {
        // 客 = E5 AE A2, 州 = E5 B7 9E — split inside both characters across feeds.
        let mut buf = Vec::new();
        buf.extend_from_slice("data: {\"x\": \"".as_bytes());
        buf.extend_from_slice(&[0xE5]); // first byte of 客
        assert!(drain_event_blocks(&mut buf, |_| panic!("no complete block yet")));
        buf.extend_from_slice(&[0xAE, 0xA2]);
        buf.extend_from_slice("测试\"}\n\ndata: {\"y\": \"杭".as_bytes());
        buf.extend_from_slice(&[0xE5, 0xB7]); // first two bytes of 州
        let mut blocks = Vec::new();
        assert!(drain_event_blocks(&mut buf, |b| {
            blocks.push(b.to_string());
            true
        }));
        assert_eq!(blocks, vec![r#"data: {"x": "客测试"}"#.to_string()]);
        let mut expected: Vec<u8> = "data: {\"y\": \"杭".as_bytes().to_vec();
        expected.extend_from_slice(&[0xE5, 0xB7]);
        assert_eq!(buf, expected);

        // Remaining partial block completes on the next chunk.
        buf.extend_from_slice(&[0x9E, b'"', b'}', b'\n', b'\n']);
        assert!(drain_event_blocks(&mut buf, |b| {
            blocks.push(b.to_string());
            true
        }));
        assert_eq!(blocks[1], r#"data: {"y": "杭州"}"#);
        assert!(buf.is_empty());
    }

    #[test]
    fn test_consumer_stop_propagates() {
        let mut buf = b"block one\n\ndata: [DONE]\n\n".to_vec();
        let mut seen = Vec::new();
        let ok = drain_event_blocks(&mut buf, |b| {
            seen.push(b.to_string());
            !b.contains("[DONE]")
        });
        assert!(!ok);
        assert_eq!(seen, vec!["block one".to_string(), "data: [DONE]".to_string()]);
        assert!(buf.is_empty());
    }

    #[test]
    fn test_crlf_delimiters_and_eof_trailing_block() {
        let mut buf = b"data: {\"a\":1}\r\n\r\ndata: {\"b\":2}\r\n\r\ndata: {\"c\":3}".to_vec();
        let mut seen = Vec::new();
        assert!(drain_event_blocks(&mut buf, |b| {
            seen.push(b.to_string());
            true
        }));
        assert_eq!(seen, vec![r#"data: {"a":1}"#, r#"data: {"b":2}"#]);
        assert!(flush_trailing_block(&mut buf, |b| {
            seen.push(b.to_string());
            true
        }));
        assert_eq!(seen, vec![r#"data: {"a":1}"#, r#"data: {"b":2}"#, r#"data: {"c":3}"#]);
        assert!(buf.is_empty());
    }
}
