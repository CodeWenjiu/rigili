/// The UI font shipped with the binary, so every platform renders the same face.
pub fn bytes() -> &'static [u8] {
    include_bytes!("../assets/fonts/LXGWNeoXiHei.ttf")
}

#[cfg(test)]
mod tests {
    use super::bytes;

    #[test]
    fn ships_the_ui_font() {
        assert!(bytes().len() > 1_000_000);
    }
}
