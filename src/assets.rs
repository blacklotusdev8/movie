//! Web assets embedded in the binary, so the executable is self-contained.

pub const INDEX: &str = include_str!("../web/index.html");
pub const STYLES: &str = include_str!("../web/styles.css");
pub const APP: &str = include_str!("../web/app.js");

pub const CAIRO: &[u8] = include_bytes!("../web/fonts/Cairo.ttf");
pub const ALMARAI_REGULAR: &[u8] = include_bytes!("../web/fonts/Almarai-Regular.ttf");
pub const ALMARAI_BOLD: &[u8] = include_bytes!("../web/fonts/Almarai-ExtraBold.ttf");

pub const HERO_LIGHT: &[u8] = include_bytes!("../web/img/hero-light.png");
pub const HERO_DARK: &[u8] = include_bytes!("../web/img/hero-dark.png");

pub fn asset(path: &str) -> Option<(u16, &'static str, &'static [u8])> {
    match path {
        "/" | "/index.html" => Some((200, "text/html; charset=utf-8", INDEX.as_bytes())),
        "/styles.css" => Some((200, "text/css; charset=utf-8", STYLES.as_bytes())),
        "/app.js" => Some((200, "text/javascript; charset=utf-8", APP.as_bytes())),
        "/fonts/Cairo.ttf" => Some((200, "font/ttf", CAIRO)),
        "/fonts/Almarai-Regular.ttf" => Some((200, "font/ttf", ALMARAI_REGULAR)),
        "/fonts/Almarai-ExtraBold.ttf" => Some((200, "font/ttf", ALMARAI_BOLD)),
        "/img/hero-light.png" => Some((200, "image/png", HERO_LIGHT)),
        "/img/hero-dark.png" => Some((200, "image/png", HERO_DARK)),
        _ => None,
    }
}
