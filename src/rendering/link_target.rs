//! Classify an interactive Markdown destination before opening anything.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LinkTarget {
    Anchor,
    LocalFile,
    External,
}

pub(crate) fn classify(destination: &str) -> LinkTarget {
    let destination = destination.trim();
    if destination.starts_with('#') {
        return LinkTarget::Anchor;
    }
    if destination.starts_with("//") {
        return LinkTarget::External;
    }
    if let Some((scheme, rest)) = destination.split_once(':')
        && scheme.starts_with(|ch: char| ch.is_ascii_alphabetic())
        && scheme
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.'))
        && !(scheme.len() == 1
            && !rest.starts_with("//")
            && (rest.starts_with(['/', '\\']) || cfg!(windows)))
    {
        LinkTarget::External
    } else {
        LinkTarget::LocalFile
    }
}

pub(crate) fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let high = (bytes[index + 1] as char).to_digit(16);
            let low = (bytes[index + 2] as char).to_digit(16);
            if let (Some(high), Some(low)) = (high, low) {
                output.push((high * 16 + low) as u8);
                index += 3;
                continue;
            }
        }
        output.push(bytes[index]);
        index += 1;
    }
    String::from_utf8(output).unwrap_or_else(|_| value.to_owned())
}
