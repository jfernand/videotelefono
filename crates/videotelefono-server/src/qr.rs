//! A QR code of the join address, printed at startup so phones can scan it.

use qrcode::{QrCode, render::unicode::Dense1x2};

/// Renders `url` as a QR code of half-height block characters, light on
/// dark so it scans from terminals with a dark background. A quiet zone is
/// included, which scanners need to find the code.
pub fn render(url: &str) -> Option<String> {
    let code = QrCode::new(url.as_bytes()).ok()?;
    let image = code
        .render::<Dense1x2>()
        .dark_color(Dense1x2::Light)
        .light_color(Dense1x2::Dark)
        .quiet_zone(true)
        .build();
    Some(image)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_a_square_block_of_text() {
        let image = render("https://192.168.86.50:8443").unwrap();
        let rows: Vec<&str> = image.lines().collect();
        let width = rows[0].chars().count();
        assert!(width >= 21 + 8, "version-1 code plus quiet zone");
        assert!(rows.iter().all(|row| row.chars().count() == width));
        // Two modules per character row.
        assert_eq!(rows.len(), width.div_ceil(2));
        assert!(image.chars().all(|c| " ▀▄█\n".contains(c)));
    }
}
