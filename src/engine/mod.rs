//! Download engine: HLS playlist parsing, concurrent segment fetching with
//! resume and AES-128 support, and MP4 muxing. Nothing in here knows about
//! any particular site: it takes a direct playlist URL and writes a file.

pub mod downloader;
pub mod hls;
pub mod mp4mux;
pub mod mux;
