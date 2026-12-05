/// Physical source lines, including their original LF, CRLF, or CR endings.
pub(super) fn lines_with_endings(mut source: &str) -> impl Iterator<Item = &str> {
    std::iter::from_fn(move || {
        if source.is_empty() {
            return None;
        }
        let end = source.find(['\r', '\n']).map_or(source.len(), |at| {
            at + if source.as_bytes()[at..].starts_with(b"\r\n") {
                2
            } else {
                1
            }
        });
        let (line, rest) = source.split_at(end);
        source = rest;
        Some(line)
    })
}
