use std::path::Path;

#[derive(Debug, thiserror::Error)]
pub enum TextFileError {
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("the file is not UTF-8 or UTF-16 text; save it as UTF-8 and try again")]
    NotText,
}

pub fn read_text_file(path: &Path) -> Result<String, TextFileError> {
    decode_text(std::fs::read(path)?)
}

pub fn decode_text(bytes: Vec<u8>) -> Result<String, TextFileError> {
    match bytes.as_slice() {
        [0xEF, 0xBB, 0xBF, rest @ ..] => {
            String::from_utf8(rest.to_vec()).map_err(|_| TextFileError::NotText)
        }
        [0xFF, 0xFE, rest @ ..] => decode_utf16(rest, u16::from_le_bytes),
        [0xFE, 0xFF, rest @ ..] => decode_utf16(rest, u16::from_be_bytes),
        _ => String::from_utf8(bytes).map_err(|_| TextFileError::NotText),
    }
}

fn decode_utf16(bytes: &[u8], unit: fn([u8; 2]) -> u16) -> Result<String, TextFileError> {
    let (pairs, []) = bytes.as_chunks::<2>() else {
        return Err(TextFileError::NotText);
    };
    let units = pairs.iter().map(|pair| unit(*pair));
    char::decode_utf16(units)
        .collect::<Result<String, _>>()
        .map_err(|_| TextFileError::NotText)
}
